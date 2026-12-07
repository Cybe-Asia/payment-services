//! ADR 0034 B2 routes: seller, invoice drafts and issue, payments with proof, credit notes, void, email and the
//! finance CSV. Contract: `docs/platform-billing.md` "Slice B2".
use super::invoice::{self, Invoice, InvoiceInput, SellerInput};
use super::ledger::{self, CreditNote, Event, Payment, Proof};
use super::{
    actor, coded, failed, graph, invalid, platform, repository, unavailable, Answer, Failure,
};
use crate::AppState;
use axum::{
    extract::{rejection::JsonRejection, Multipart, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use neo4rs::Graph;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const MAX_PROOF: usize = 10 * 1024 * 1024;

fn conflict(code: &str) -> Failure {
    coded(StatusCode::CONFLICT, code)
}
fn version_conflict(version: i64) -> Failure {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": {"code": "VERSION_CONFLICT", "version": version}})),
    )
}
fn prefixed_uuid(v: &str, prefix: &str) -> bool {
    v.strip_prefix(prefix)
        .is_some_and(|u| u.len() == 36 && uuid::Uuid::parse_str(u).is_ok())
}
fn invoice_id(id: &str) -> Result<(), Failure> {
    prefixed_uuid(id, "PINV-").then_some(()).ok_or_else(invalid)
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub async fn get_seller(State(s): State<AppState>, h: HeaderMap) -> Answer {
    platform(&s, &h)?;
    let (seller, st) = ledger::seller(graph(&s)?)
        .await
        .map_err(failed)?
        .ok_or_else(|| coded(StatusCode::NOT_FOUND, "SELLER_NOT_SET"))?;
    Ok(Json(json!({"data": super::with_stamp(json!(seller), &st)})))
}

pub async fn put_seller(
    State(s): State<AppState>,
    h: HeaderMap,
    body: Result<Json<SellerInput>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    let Json(input) = body.map_err(|_| invalid())?;
    let record = input
        .record
        .validated()
        .filter(|_| input.expected_version >= 0)
        .ok_or_else(invalid)?;
    let g = graph(&s)?;
    ledger::put_seller(g, input.expected_version, &record, &actor)
        .await
        .map_err(failed)?;
    get_seller(State(s), h).await
}

/// The draft of `tenant`'s next invoice, and the seller's prefix for its number.
async fn prepared(
    g: &Graph,
    tenant: &str,
    input: &InvoiceInput,
) -> Result<(Invoice, String), Failure> {
    let (_, sub, st) = repository::subscriptions(g, Some(tenant))
        .await
        .map_err(failed)?
        .into_iter()
        .next()
        .ok_or_else(|| coded(StatusCode::NOT_FOUND, "SUBSCRIPTION_NOT_FOUND"))?;
    if sub.kind != "billed" {
        return Err(conflict("NOT_BILLED"));
    }
    if st.version != input.subscription_version {
        return Err(version_conflict(st.version));
    }
    let plan_id = sub.plan_id.clone().ok_or_else(unavailable)?;
    let (plan, _) = repository::plan(g, &plan_id)
        .await
        .map_err(failed)?
        .ok_or_else(|| coded(StatusCode::NOT_FOUND, "PLAN_NOT_FOUND"))?;
    let (seller, _) = ledger::seller(g)
        .await
        .map_err(failed)?
        .ok_or_else(|| conflict("SELLER_NOT_SET"))?;
    let draft = invoice::draft(
        tenant,
        &sub,
        &plan_id,
        &plan,
        &seller,
        input,
        invoice::today(),
    )
    .map_err(|e| match e {
        invoice::DraftError::Invalid => invalid(),
        invoice::DraftError::NotBilled => conflict("NOT_BILLED"),
        invoice::DraftError::CurrencyNotPriced => conflict("CURRENCY_NOT_PRICED"),
        invoice::DraftError::InstructionsMissing => conflict("PAYMENT_INSTRUCTIONS_MISSING"),
    })?;
    Ok((draft, seller.invoice_prefix))
}

pub async fn draft(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(t): Path<String>,
    body: Result<Json<InvoiceInput>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    super::tenant(&t)?;
    let Json(input) = body.map_err(|_| invalid())?;
    if input.issue_key.is_some() {
        return Err(invalid());
    }
    let (draft, _) = prepared(graph(&s)?, &t, &input).await?;
    Ok(Json(json!({"data": draft})))
}

pub async fn issue(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(t): Path<String>,
    body: Result<Json<InvoiceInput>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    super::tenant(&t)?;
    let Json(input) = body.map_err(|_| invalid())?;
    let key = input
        .issue_key
        .clone()
        .filter(|k| invoice::issue_key(k))
        .ok_or_else(invalid)?;
    let duplicate = input
        .duplicate_period_reason
        .as_deref()
        .unwrap_or("")
        .trim();
    if input.duplicate_period_reason.is_some() && !invoice::reason(duplicate) {
        return Err(invalid());
    }
    let g = graph(&s)?;
    // The same draft issued twice (a double click, a retry) answers the first invoice.
    if let Some(inv) = ledger::invoice_by_issue_key(g, &t, &key)
        .await
        .map_err(failed)?
    {
        return Ok(Json(json!({"data": inv})));
    }
    let (mut d, prefix) = prepared(g, &t, &input).await?;
    let id = format!("PINV-{}", uuid::Uuid::new_v4());
    d.reference = Some(format!("TWSI-{}", id[5..13].to_uppercase()));
    d.id = Some(id.clone());
    d.status = "issued".into();
    d.version = 1;
    d.issued_at = Some(now());
    d.issued_by = Some(actor.clone());
    match ledger::issue(
        g,
        &d,
        input.subscription_version,
        &prefix,
        &key,
        duplicate,
        &actor,
    )
    .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            let existing = ledger::same_period(g, &t, &d.period_start, &d.period_end)
                .await
                .map_err(failed)?;
            if !existing.is_empty() && duplicate.is_empty() {
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        json!({"error": {"code": "PERIOD_ALREADY_INVOICED", "invoices": existing}}),
                    ),
                ));
            }
            let current = repository::subscriptions(g, Some(&t))
                .await
                .map_err(failed)?;
            return Err(version_conflict(
                current.first().map_or(0, |(_, _, st)| st.version),
            ));
        }
        Err(e) => {
            // A concurrent issue with the same key won the constraint: answer its invoice.
            if let Some(inv) = ledger::invoice_by_issue_key(g, &t, &key)
                .await
                .map_err(failed)?
            {
                return Ok(Json(json!({"data": inv})));
            }
            return Err(failed(e));
        }
    }
    let inv = ledger::invoice_by_id(g, &id)
        .await
        .map_err(failed)?
        .ok_or_else(unavailable)?;
    Ok(Json(json!({"data": inv})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    cursor: Option<String>,
}

fn cursor(v: &str) -> Option<(String, String)> {
    if v.len() > 200 {
        return None;
    }
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(v).ok()?).ok()?;
    let (at, id) = raw.split_once('|')?;
    (prefixed_uuid(id, "PINV-") && chrono::DateTime::parse_from_rfc3339(at).is_ok())
        .then(|| (at.to_owned(), id.to_owned()))
}

pub async fn list(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(t): Path<String>,
    q: Result<Query<Page>, axum::extract::rejection::QueryRejection>,
) -> Answer {
    platform(&s, &h)?;
    super::tenant(&t)?;
    let Query(page) = q.map_err(|_| invalid())?;
    let after = match page.cursor.as_deref() {
        Some(c) => Some(cursor(c).ok_or_else(invalid)?),
        None => None,
    };
    let (items, next) = ledger::invoices(graph(&s)?, &t, after)
        .await
        .map_err(failed)?;
    let next = next.map(|(at, id)| URL_SAFE_NO_PAD.encode(format!("{at}|{id}")));
    Ok(Json(json!({"data": {"items": items, "nextCursor": next}})))
}

async fn found(g: &Graph, id: &str) -> Result<Invoice, Failure> {
    ledger::invoice_by_id(g, id)
        .await
        .map_err(failed)?
        .ok_or_else(|| coded(StatusCode::NOT_FOUND, "INVOICE_NOT_FOUND"))
}
async fn detail(g: &Graph, id: &str) -> Answer {
    let inv = found(g, id).await?;
    let payments = ledger::payments(g, id).await.map_err(failed)?;
    let notes = ledger::credit_notes(g, id).await.map_err(failed)?;
    Ok(Json(
        json!({"data": {"invoice": inv, "payments": payments, "creditNotes": notes}}),
    ))
}
/// Refuse a change to a void invoice or one that moved since the operator saw it.
fn movable(inv: &Invoice, expected: i64) -> Result<(), Failure> {
    if inv.status == "void" {
        return Err(conflict("INVOICE_VOID"));
    }
    if inv.version != expected {
        return Err(version_conflict(inv.version));
    }
    Ok(())
}
/// A write that found the invoice changed in between: the refusal it would get now.
async fn raced(g: &Graph, id: &str, expected: i64) -> Failure {
    match found(g, id).await {
        Ok(inv) => movable(&inv, expected)
            .err()
            .unwrap_or_else(|| version_conflict(inv.version)),
        Err(f) => f,
    }
}

pub async fn get_invoice(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Answer {
    platform(&s, &h)?;
    invoice_id(&id)?;
    detail(graph(&s)?, &id).await
}

fn file(mime: &str, name: &str, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, mime.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        bytes,
    )
        .into_response()
}
/// `TWSI/INV/2027/000001` → `TWSI-INV-2027-000001.pdf` (notification-services' attachment names).
fn pdf_name(inv: &Invoice) -> String {
    format!(
        "{}.pdf",
        inv.number.as_deref().unwrap_or("invoice").replace('/', "-")
    )
}

pub async fn pdf(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Failure> {
    platform(&s, &h)?;
    invoice_id(&id)?;
    let inv = found(graph(&s)?, &id).await?;
    Ok(file(
        "application/pdf",
        &pdf_name(&inv),
        super::document::render(&inv),
    ))
}

/// The text fields and the optional `(mime, file name, bytes)` of a payment form.
type Form = (BTreeMap<String, String>, Option<(String, String, Vec<u8>)>);

/// Multipart `expectedVersion`, `paidOn`, `amount`, `bankReference` and an optional `file`.
async fn payment_form(mut m: Multipart) -> Result<Form, Failure> {
    let mut fields = BTreeMap::new();
    let mut proof = None;
    while let Some(mut f) = m.next_field().await.map_err(|_| invalid())? {
        let name = f.name().ok_or_else(invalid)?.to_owned();
        let is_file = name == "file";
        if (is_file && proof.is_some())
            || (!is_file
                && (!["expectedVersion", "paidOn", "amount", "bankReference"]
                    .contains(&name.as_str())
                    || fields.contains_key(&name)))
        {
            return Err(invalid());
        }
        let limit = if is_file { MAX_PROOF } else { 256 };
        let mut bytes = Vec::new();
        while let Some(chunk) = f.chunk().await.map_err(|_| invalid())? {
            if bytes.len() + chunk.len() > limit {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        if is_file {
            let mime = f.content_type().unwrap_or("").to_owned();
            if !crate::school_invoice::proof::allowed(&mime, &bytes) {
                return Err(invalid());
            }
            let name: String = f
                .file_name()
                .unwrap_or("proof")
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || "-_. ".contains(*c))
                .take(120)
                .collect();
            proof = Some((
                mime,
                if name.trim().is_empty() {
                    "proof".into()
                } else {
                    name
                },
                bytes,
            ));
        } else {
            fields.insert(name, String::from_utf8(bytes).map_err(|_| invalid())?);
        }
    }
    Ok((fields, proof))
}

pub async fn record_payment(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
    m: Multipart,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    invoice_id(&id)?;
    let (fields, proof) = payment_form(m).await?;
    let field = |k: &str| {
        fields
            .get(k)
            .map(|v| v.trim().to_owned())
            .ok_or_else(invalid)
    };
    let expected: i64 = field("expectedVersion")?.parse().map_err(|_| invalid())?;
    let amount: i64 = field("amount")?.parse().map_err(|_| invalid())?;
    let paid_on = field("paidOn")?;
    let reference = field("bankReference")?;
    if amount < 1
        || super::model::date(&paid_on).is_none_or(|d| d > invoice::today())
        || !super::model::text(&reference, 80)
    {
        return Err(invalid());
    }
    let g = graph(&s)?;
    let inv = found(g, &id).await?;
    movable(&inv, expected)?;
    if amount > inv.balance {
        return Err(conflict("AMOUNT_EXCEEDS_BALANCE"));
    }
    let payment_id = format!("PPAY-{}", uuid::Uuid::new_v4());
    let mut object = None;
    let mut proof_record = None;
    if let Some((mime, name, bytes)) = proof {
        let minio = s
            .minio
            .as_ref()
            .ok_or_else(|| coded(StatusCode::SERVICE_UNAVAILABLE, "PROOF_STORAGE_UNAVAILABLE"))?;
        proof_record = Some(Proof {
            file_name: name,
            mime_type: mime,
            size_bytes: bytes.len() as i64,
            sha256: hex::encode(Sha256::digest(&bytes)),
        });
        let key = format!("platform-billing/{}/{id}/{payment_id}", inv.tenant_id);
        minio
            .put_encrypted_document(&key, bytes.into())
            .await
            .map_err(|_| coded(StatusCode::SERVICE_UNAVAILABLE, "PROOF_STORAGE_UNAVAILABLE"))?;
        object = Some(key);
    }
    let p = Payment {
        id: payment_id,
        invoice_id: id.clone(),
        amount,
        currency: inv.currency.clone(),
        paid_on,
        bank_reference: reference,
        proof: proof_record,
        recorded_at: now(),
        recorded_by: actor.clone(),
    };
    let written = ledger::record_payment(g, expected, &p, object.as_deref(), &actor).await;
    if !matches!(written, Ok(true)) {
        if let (Some(key), Some(minio)) = (&object, &s.minio) {
            let _ = minio.delete_object(key).await;
        }
        return Err(match written {
            Err(e) => failed(e),
            _ => raced(g, &id, expected).await,
        });
    }
    detail(g, &id).await
}

pub async fn proof(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, payment)): Path<(String, String)>,
) -> Result<Response, Failure> {
    platform(&s, &h)?;
    invoice_id(&id)?;
    if !prefixed_uuid(&payment, "PPAY-") {
        return Err(invalid());
    }
    let not_found = || coded(StatusCode::NOT_FOUND, "PROOF_NOT_FOUND");
    let (object, record) = ledger::proof(graph(&s)?, &id, &payment)
        .await
        .map_err(failed)?
        .ok_or_else(not_found)?;
    let proof = record.proof.ok_or_else(not_found)?;
    let minio = s
        .minio
        .as_ref()
        .ok_or_else(|| coded(StatusCode::SERVICE_UNAVAILABLE, "PROOF_STORAGE_UNAVAILABLE"))?;
    let bytes = minio
        .get_decrypted_document(&object)
        .await
        .map_err(|_| coded(StatusCode::SERVICE_UNAVAILABLE, "PROOF_STORAGE_UNAVAILABLE"))?;
    Ok(file(&proof.mime_type, &proof.file_name, bytes.to_vec()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AmountReason {
    expected_version: i64,
    amount: i64,
    reason: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionReason {
    expected_version: i64,
    reason: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Version {
    expected_version: i64,
}

pub async fn credit(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<AmountReason>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    invoice_id(&id)?;
    let Json(b) = body.map_err(|_| invalid())?;
    if b.amount < 1 || !invoice::reason(&b.reason) {
        return Err(invalid());
    }
    let g = graph(&s)?;
    let inv = found(g, &id).await?;
    movable(&inv, b.expected_version)?;
    if b.amount > inv.balance {
        return Err(conflict("AMOUNT_EXCEEDS_BALANCE"));
    }
    let (seller, _) = ledger::seller(g)
        .await
        .map_err(failed)?
        .ok_or_else(|| conflict("SELLER_NOT_SET"))?;
    let note = CreditNote {
        id: format!("PCN-{}", uuid::Uuid::new_v4()),
        invoice_id: id.clone(),
        number: String::new(),
        amount: b.amount,
        currency: inv.currency.clone(),
        reason: b.reason.trim().to_owned(),
        issued_at: now(),
        issued_by: actor,
    };
    let today = invoice::today().format("%Y-%m-%d").to_string();
    match ledger::credit(
        g,
        b.expected_version,
        &note,
        &seller.credit_note_prefix,
        &today,
    )
    .await
    {
        Ok(true) => detail(g, &id).await,
        Ok(false) => Err(raced(g, &id, b.expected_version).await),
        Err(e) => Err(failed(e)),
    }
}

pub async fn void(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<VersionReason>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    invoice_id(&id)?;
    let Json(b) = body.map_err(|_| invalid())?;
    if !invoice::reason(&b.reason) {
        return Err(invalid());
    }
    let g = graph(&s)?;
    let inv = found(g, &id).await?;
    movable(&inv, b.expected_version)?;
    if inv.paid > 0 || inv.credited > 0 {
        return Err(conflict("INVOICE_HAS_PAYMENTS"));
    }
    let today = invoice::today().format("%Y-%m-%d").to_string();
    match ledger::void(g, &id, b.expected_version, &today, b.reason.trim(), &actor).await {
        Ok(true) => detail(g, &id).await,
        Ok(false) => Err(raced(g, &id, b.expected_version).await),
        Err(e) => Err(failed(e)),
    }
}

/// Who may receive a platform invoice under `NOTIFICATION_RECIPIENT_ALLOWLIST`: `None` when the list is unset
/// (email off); otherwise `(allowed, skipped)`, `*` allowing everyone.
pub fn recipients(list: Option<&str>, emails: &[String]) -> Option<(Vec<String>, Vec<String>)> {
    let list = list.map(str::trim).filter(|l| !l.is_empty())?;
    let listed: Vec<String> = list
        .split(',')
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    Some(
        emails
            .iter()
            .cloned()
            .partition(|e| list == "*" || listed.contains(&e.to_lowercase())),
    )
}

fn email_text(inv: &Invoice) -> (String, String) {
    let number = inv.number.as_deref().unwrap_or("");
    let reference = inv.reference.as_deref().unwrap_or("");
    let body = format!(
        "Invoice {number} from {seller}\n\nAmount due: {due}\nDue date: {date}\nTransfer reference: {reference}\n\n{how}\n\n\
         The invoice is attached as a PDF. Please write the reference on your transfer.\n\n\
         Tagihan {number} dari {seller} terlampir (PDF). Mohon cantumkan referensi {reference} pada transfer Anda.\n",
        seller = inv.seller.legal_name,
        due = invoice::money(inv.balance, &inv.currency),
        date = inv.due_date,
        how = inv.seller.payment_instructions.join("\n"),
    );
    (format!("Invoice {number}"), body)
}

pub async fn email(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Version>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    invoice_id(&id)?;
    let Json(b) = body.map_err(|_| invalid())?;
    let g = graph(&s)?;
    let inv = found(g, &id).await?;
    movable(&inv, b.expected_version)?;
    let unavailable_email = || coded(StatusCode::SERVICE_UNAVAILABLE, "EMAIL_UNAVAILABLE");
    let (allowed, skipped) = recipients(
        s.notification_recipient_allowlist.as_deref(),
        &inv.buyer.emails,
    )
    .ok_or_else(unavailable_email)?;
    if allowed.is_empty() {
        return Err(conflict("NO_ALLOWED_RECIPIENT"));
    }
    let (subject, text) = email_text(&inv);
    let pdf = base64::engine::general_purpose::STANDARD.encode(super::document::render(&inv));
    let client = &s.http_client;
    let mut sent = Vec::new();
    for to in allowed {
        // TWSI's own sender: the TENANT-001 env sender (ADR 0034 §4), never the billed tenant's.
        let request = json!({"tenantId": crate::utils::tenancy::LEGACY_TENANT_ID,
            "idempotencyKey": format!("platform-invoice:{}", uuid::Uuid::new_v4()),
            "email": to, "subject": subject, "body": text,
            "attachments": [{"filename": pdf_name(&inv), "contentType": "application/pdf", "contentBase64": pdf}]});
        let ok = s
            .notification_post(client, "/api/email/v1/send")
            .json(&request)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ok {
            sent.push(to);
        } else {
            tracing::warn!(invoice = %id, "platform invoice email not sent");
        }
    }
    if sent.is_empty() {
        return Err(unavailable_email());
    }
    ledger::emailed(g, &id, &sent, &actor)
        .await
        .map_err(failed)?;
    let inv = found(g, &id).await?;
    Ok(Json(
        json!({"data": {"invoice": inv, "sentTo": sent, "skipped": skipped}}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    from: String,
    to: String,
}

const CSV_HEADER: &str =
    "date,type,document_number,invoice_number,tenant_id,buyer_legal_name,buyer_tax_id,currency,\
subtotal,tax_code,tax_rate_percent,tax_amount,amount,bank_reference,period_start,period_end,actor";

/// One CSV row for a finance event.
pub fn csv_row(date: &str, inv: &Invoice, event: &Event) -> String {
    let number = inv.number.clone().unwrap_or_default();
    let blank = String::new;
    let (kind, document, subtotal, tax, amount, reference, actor) = match event {
        Event::Issued => (
            "invoice",
            number.clone(),
            invoice::decimal(inv.subtotal),
            inv.tax.as_ref(),
            inv.total,
            blank(),
            inv.issued_by.clone().unwrap_or_default(),
        ),
        Event::Credit(n) => (
            "credit_note",
            n.number.clone(),
            blank(),
            None,
            n.amount,
            blank(),
            n.issued_by.clone(),
        ),
        Event::Paid(p) => (
            "payment",
            p.id.clone(),
            blank(),
            None,
            p.amount,
            p.bank_reference.clone(),
            p.recorded_by.clone(),
        ),
        Event::Voided(by) => (
            "void",
            number.clone(),
            blank(),
            None,
            inv.total,
            blank(),
            by.clone(),
        ),
    };
    let cells = [
        date.to_owned(),
        kind.to_owned(),
        document,
        number,
        inv.tenant_id.clone(),
        inv.buyer.legal_name.clone(),
        inv.buyer.tax_id.clone().unwrap_or_default(),
        inv.currency.clone(),
        subtotal,
        tax.map(|t| t.code.clone()).unwrap_or_default(),
        tax.map(|t| super::document::percent(t.rate_basis_points))
            .unwrap_or_default(),
        tax.map(|t| invoice::decimal(t.amount)).unwrap_or_default(),
        invoice::decimal(amount),
        reference,
        inv.period_start.clone(),
        inv.period_end.clone(),
        actor,
    ];
    cells
        .iter()
        .map(|c| invoice::csv_cell(c))
        .collect::<Vec<_>>()
        .join(",")
}

pub async fn export(
    State(s): State<AppState>,
    h: HeaderMap,
    q: Result<Query<Range>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Failure> {
    platform(&s, &h)?;
    let Query(r) = q.map_err(|_| invalid())?;
    let (from, to) = (
        super::model::date(&r.from).ok_or_else(invalid)?,
        super::model::date(&r.to).ok_or_else(invalid)?,
    );
    if from > to || (to - from).num_days() > 366 {
        return Err(invalid());
    }
    let events = ledger::events(graph(&s)?, &r.from, &r.to)
        .await
        .map_err(failed)?;
    let mut csv = String::from(CSV_HEADER);
    csv.push('\n');
    for (date, inv, event) in &events {
        csv.push_str(&csv_row(date, inv, event));
        csv.push('\n');
    }
    Ok(file(
        "text/csv; charset=utf-8",
        &format!("twsi-billing-{}-{}.csv", r.from, r.to),
        csv.into_bytes(),
    ))
}

/// The receivables per tenant for the subscriptions list.
pub async fn receivables(g: &Graph) -> Result<BTreeMap<String, Vec<Value>>, Failure> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (tenant, r) in ledger::receivables(g).await.map_err(failed)? {
        out.entry(tenant).or_default().push(json!(r));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_allow_list_decides_who_receives_an_invoice() {
        let emails = vec![
            "finance@school.example".to_owned(),
            "ops@twsi.example".to_owned(),
        ];
        assert_eq!(recipients(None, &emails), None, "unset: email off");
        assert_eq!(recipients(Some(" "), &emails), None);
        assert_eq!(
            recipients(Some("*"), &emails),
            Some((emails.clone(), vec![]))
        );
        assert_eq!(
            recipients(Some("OPS@twsi.example, other@x.example"), &emails),
            Some((
                vec!["ops@twsi.example".to_owned()],
                vec!["finance@school.example".to_owned()]
            ))
        );
    }

    #[test]
    fn cursors_round_trip_and_refuse_junk() {
        let id = format!("PINV-{}", uuid::Uuid::new_v4());
        let c = URL_SAFE_NO_PAD.encode(format!("2027-01-01T00:00:00+00:00|{id}"));
        assert_eq!(cursor(&c), Some(("2027-01-01T00:00:00+00:00".into(), id)));
        assert_eq!(cursor("not base64!"), None);
        assert_eq!(cursor(&URL_SAFE_NO_PAD.encode("x|PINV-1")), None);
    }
}
