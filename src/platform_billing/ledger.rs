//! Graph reads and writes of the seller, invoices, payments and credit notes (ADR 0034 B2). Each money write locks
//! the invoice, re-checks version and balance, and writes its audit entry in the same statement; numbers come from a
//! locked per-prefix-and-year sequence in that statement too, so a failed write leaves no gap.
use super::invoice::{Invoice, SellerRecord, SELLER_ID};
use super::repository::{unavailable, write, written, Error, Result, Stamp};
use neo4rs::{query, Graph, Query, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const PAGE: i64 = 20;
/// Cypher for the next number of sequence `c`: `{prefix}/{year}/{seq:06}`.
const NUMBER: &str = "$prefix + '/' + $year + '/' + \
    CASE WHEN c.last < 1000000 THEN right('00000' + toString(c.last), 6) ELSE toString(c.last) END";
const NEXT: &str =
    "MERGE (c:PlatformNumberSequence {key:$prefix + '/' + $year}) ON CREATE SET c.last=0 \
    SET c._lock=coalesce(c._lock,0)+1 WITH * SET c.last=c.last+1";
/// Invoice status after `credited`/`paid` changed (contract "Status").
const STATUS: &str = "CASE WHEN i.total-i.credited-i.paid=0 THEN CASE WHEN i.paid>0 THEN 'paid' ELSE 'credited' END \
    WHEN i.paid>0 THEN 'partially_paid' ELSE 'issued' END";
/// Lock an invoice and keep it only at the expected version and not void.
const LOCK: &str = "MATCH (i:PlatformInvoice {id:$id}) SET i._lock=coalesce(i._lock,0)+1 \
    WITH i WHERE i.version=$expected AND i.status<>'void'";
const AUDIT: &str = "CREATE (:PlatformBillingAudit {id:$audit, tenant_id:i.tenant_id, action:$action, target_id:$id, \
    before:null, after:$after, actor:$actor, reason:CASE WHEN $reason='' THEN null ELSE $reason END, at:$at})";

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}
fn audited(q: Query, action: &str, actor: &str, reason: Option<&str>, after: &Value) -> Query {
    q.param("audit", uuid::Uuid::new_v4().to_string())
        .param("action", action)
        .param("actor", actor)
        .param("reason", reason.unwrap_or(""))
        .param("after", after.to_string())
        .param("at", now())
}
async fn first(graph: &Graph, q: Query) -> Result<Option<Row>> {
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    rows.next().await.map_err(unavailable)
}

pub async fn seller(graph: &Graph) -> Result<Option<(SellerRecord, Stamp)>> {
    let q = query(
        "MATCH (n:PlatformSeller {seller_id:$id}) WHERE n.record IS NOT NULL \
         RETURN n.record AS record, n.version AS version, n.updated_at AS updated_at, n.updated_by AS updated_by",
    )
    .param("id", SELLER_ID);
    let Some(row) = first(graph, q).await? else {
        return Ok(None);
    };
    let record = serde_json::from_str(&row.get::<String>("record").ok_or(Error::Unavailable)?)
        .map_err(unavailable)?;
    Ok(Some((
        record,
        Stamp {
            version: row.get("version").ok_or(Error::Unavailable)?,
            updated_at: row.get("updated_at").ok_or(Error::Unavailable)?,
            updated_by: row.get("updated_by").ok_or(Error::Unavailable)?,
        },
    )))
}

pub async fn put_seller(
    graph: &Graph,
    expected: i64,
    record: &SellerRecord,
    actor: &str,
) -> Result<()> {
    let json = serde_json::to_string(record).map_err(unavailable)?;
    let q = write(
        "PlatformSeller",
        "seller_id",
        SELLER_ID,
        expected,
        &json,
        actor,
        "seller",
    );
    written(graph, q, "PlatformSeller", "seller_id", SELLER_ID).await
}

const INVOICE: &str =
    "i.record AS record, i.number AS number, i.status AS status, i.credited AS credited, \
    i.paid AS paid, i.version AS version, i.voided_at AS voided_at, i.voided_by AS voided_by, \
    i.void_reason AS void_reason, i.emailed_at AS emailed_at, i.emailed_to AS emailed_to";

/// The stored content with the node's live fields laid over it.
fn invoice(row: &Row) -> Result<Invoice> {
    let mut inv: Invoice =
        serde_json::from_str(&row.get::<String>("record").ok_or(Error::Unavailable)?)
            .map_err(unavailable)?;
    inv.number = row.get("number");
    inv.status = row.get("status").ok_or(Error::Unavailable)?;
    inv.credited = row.get("credited").ok_or(Error::Unavailable)?;
    inv.paid = row.get("paid").ok_or(Error::Unavailable)?;
    inv.balance = inv.total - inv.credited - inv.paid;
    inv.version = row.get("version").ok_or(Error::Unavailable)?;
    inv.voided = match (
        row.get::<String>("voided_at"),
        row.get::<String>("voided_by"),
    ) {
        (Some(at), Some(by)) => Some(super::invoice::Voided {
            at,
            by,
            reason: row.get("void_reason").unwrap_or_default(),
        }),
        _ => None,
    };
    inv.emailed = row
        .get::<String>("emailed_at")
        .map(|at| super::invoice::Emailed {
            at,
            to: row.get("emailed_to").unwrap_or_default(),
        });
    Ok(inv)
}

pub async fn invoice_by_id(graph: &Graph, id: &str) -> Result<Option<Invoice>> {
    let q = query(&format!(
        "MATCH (i:PlatformInvoice {{id:$id}}) RETURN {INVOICE}"
    ))
    .param("id", id);
    first(graph, q).await?.as_ref().map(invoice).transpose()
}

pub async fn invoice_by_issue_key(
    graph: &Graph,
    tenant: &str,
    key: &str,
) -> Result<Option<Invoice>> {
    let q = query(&format!(
        "MATCH (i:PlatformInvoice {{issue_key:$key}}) WHERE i.tenant_id=$tenant RETURN {INVOICE}"
    ))
    .param("key", key)
    .param("tenant", tenant);
    first(graph, q).await?.as_ref().map(invoice).transpose()
}

/// Issue a computed draft (id and reference set, number empty). `None` when the subscription moved past
/// `subscription_version`, or when an invoice that is not void already covers the same period and `duplicate` (the
/// operator's audited reason) is empty. A constraint failure (the same issue key twice at once) is an error the
/// caller resolves by reading the key again.
pub async fn issue(
    graph: &Graph,
    draft: &Invoice,
    subscription_version: i64,
    prefix: &str,
    issue_key: &str,
    duplicate: &str,
    actor: &str,
) -> Result<Option<String>> {
    let id = draft.id.as_deref().ok_or(Error::Unavailable)?;
    let record = serde_json::to_string(draft).map_err(unavailable)?;
    let q = format!(
        "MATCH (s:PlatformSubscription {{tenant_id:$tenant}}) WHERE s.version=$sub_version \
         SET s._lock=coalesce(s._lock,0)+1 WITH s \
         OPTIONAL MATCH (d:PlatformInvoice {{tenant_id:$tenant, period_start:$period_start, period_end:$period_end}}) \
           WHERE d.status<>'void' \
         WITH s, collect(d.number) AS existing WHERE size(existing)=0 OR $duplicate<>'' \
         {NEXT} WITH c, existing, {NUMBER} AS number \
         CREATE (i:PlatformInvoice {{id:$id, tenant_id:$tenant, number:number, issue_key:$key, issued_at:$issued_at, \
           issue_date:$issue_date, due_date:$due_date, period_start:$period_start, period_end:$period_end, \
           currency:$currency, total:$total, credited:0, paid:0, status:'issued', version:1, record:$record}}) \
         CREATE (:PlatformBillingAudit {{id:$audit, tenant_id:$tenant, action:'invoice.issued', target_id:$id, \
           before:null, after:'{{\"number\":\"' + number + '\",\"currency\":\"' + $currency + '\",\"total\":' + \
           toString($total) + '}}', actor:$actor, reason:null, at:$issued_at}}) \
         FOREACH (_ IN CASE WHEN $override='' THEN [] ELSE [1] END | \
           CREATE (:PlatformBillingAudit {{id:$audit2, tenant_id:$tenant, action:'student_count.overridden', \
             target_id:$id, before:null, after:$students, actor:$actor, reason:$override, at:$issued_at}})) \
         FOREACH (_ IN CASE WHEN size(existing)=0 THEN [] ELSE [1] END | \
           CREATE (:PlatformBillingAudit {{id:$audit3, tenant_id:$tenant, action:'invoice.same_period_allowed', \
             target_id:$id, before:null, after:'{{\"existing\":[\"' + \
               reduce(a='', n IN existing | a + CASE WHEN a='' THEN '' ELSE '\",\"' END + n) + '\"]}}', \
             actor:$actor, reason:$duplicate, at:$issued_at}})) \
         RETURN number"
    );
    let q = query(&q)
        .param("tenant", draft.tenant_id.as_str())
        .param("sub_version", subscription_version)
        .param("prefix", prefix)
        .param("year", super::invoice::year(&draft.issue_date).to_string())
        .param("id", id)
        .param("key", issue_key)
        .param("issued_at", draft.issued_at.clone().unwrap_or_else(now))
        .param("issue_date", draft.issue_date.as_str())
        .param("due_date", draft.due_date.as_str())
        .param("currency", draft.currency.as_str())
        .param("total", draft.total)
        .param("record", record)
        .param("audit", uuid::Uuid::new_v4().to_string())
        .param("audit2", uuid::Uuid::new_v4().to_string())
        .param("audit3", uuid::Uuid::new_v4().to_string())
        .param("period_start", draft.period_start.as_str())
        .param("period_end", draft.period_end.as_str())
        .param("duplicate", duplicate)
        .param(
            "override",
            draft.students.override_reason.clone().unwrap_or_default(),
        )
        .param("students", json!(draft.students).to_string())
        .param("actor", actor);
    Ok(first(graph, q).await?.and_then(|r| r.get("number")))
}

/// Numbers of the tenant's invoices for exactly this period that are not void.
pub async fn same_period(
    graph: &Graph,
    tenant: &str,
    start: &str,
    end: &str,
) -> Result<Vec<String>> {
    let q = query(
        "MATCH (i:PlatformInvoice {tenant_id:$tenant, period_start:$start, period_end:$end}) \
         WHERE i.status<>'void' RETURN i.number AS number ORDER BY number",
    )
    .param("tenant", tenant)
    .param("start", start)
    .param("end", end);
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        out.extend(row.get::<String>("number"));
    }
    Ok(out)
}

/// A tenant's invoices, newest issue first; the cursor is `issued_at|id` of the last one shown.
pub async fn invoices(
    graph: &Graph,
    tenant: &str,
    after: Option<(String, String)>,
) -> Result<(Vec<Invoice>, Option<(String, String)>)> {
    let (at, id) = after.unwrap_or_default();
    let q = query(&format!(
        "MATCH (i:PlatformInvoice {{tenant_id:$tenant}}) \
         WHERE $at='' OR i.issued_at<$at OR (i.issued_at=$at AND i.id<$after_id) \
         RETURN {INVOICE}, i.issued_at AS issued_at, i.id AS id ORDER BY i.issued_at DESC, i.id DESC LIMIT $limit"
    ))
    .param("tenant", tenant)
    .param("at", at)
    .param("after_id", id)
    .param("limit", PAGE + 1);
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let mut items = Vec::new();
    let mut keys = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        keys.push((
            row.get::<String>("issued_at").ok_or(Error::Unavailable)?,
            row.get::<String>("id").ok_or(Error::Unavailable)?,
        ));
        items.push(invoice(&row)?);
    }
    let next = (items.len() as i64 > PAGE).then(|| {
        items.truncate(PAGE as usize);
        keys[PAGE as usize - 1].clone()
    });
    Ok((items, next))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Proof {
    pub file_name: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Payment {
    pub id: String,
    pub invoice_id: String,
    pub amount: i64,
    pub currency: String,
    pub paid_on: String,
    pub bank_reference: String,
    pub proof: Option<Proof>,
    pub recorded_at: String,
    pub recorded_by: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreditNote {
    pub id: String,
    pub invoice_id: String,
    pub number: String,
    pub amount: i64,
    pub currency: String,
    pub reason: String,
    pub issued_at: String,
    pub issued_by: String,
}

async fn records<T: serde::de::DeserializeOwned>(graph: &Graph, q: Query) -> Result<Vec<T>> {
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        let mut v: Value =
            serde_json::from_str(&row.get::<String>("record").ok_or(Error::Unavailable)?)
                .map_err(unavailable)?;
        if let Some(n) = row.get::<String>("number") {
            v["number"] = n.into();
        }
        out.push(serde_json::from_value(v).map_err(unavailable)?);
    }
    Ok(out)
}

pub async fn payments(graph: &Graph, invoice: &str) -> Result<Vec<Payment>> {
    let q = query(
        "MATCH (p:PlatformPayment {invoice_id:$id}) RETURN p.record AS record, null AS number \
         ORDER BY p.paid_on, p.id",
    )
    .param("id", invoice);
    records(graph, q).await
}

pub async fn credit_notes(graph: &Graph, invoice: &str) -> Result<Vec<CreditNote>> {
    let q = query(
        "MATCH (n:PlatformCreditNote {invoice_id:$id}) RETURN n.record AS record, n.number AS number \
         ORDER BY n.number",
    )
    .param("id", invoice);
    records(graph, q).await
}

/// The encrypted proof object of a payment of `invoice`, with its record.
pub async fn proof(
    graph: &Graph,
    invoice: &str,
    payment: &str,
) -> Result<Option<(String, Payment)>> {
    let q = query(
        "MATCH (p:PlatformPayment {id:$payment, invoice_id:$invoice}) WHERE p.proof_object IS NOT NULL \
         RETURN p.proof_object AS object, p.record AS record",
    )
    .param("payment", payment)
    .param("invoice", invoice);
    let Some(row) = first(graph, q).await? else {
        return Ok(None);
    };
    let payment = serde_json::from_str(&row.get::<String>("record").ok_or(Error::Unavailable)?)
        .map_err(unavailable)?;
    Ok(Some((
        row.get("object").ok_or(Error::Unavailable)?,
        payment,
    )))
}

/// `true` when written; `false` when the invoice moved (version, void, balance) since the caller read it.
async fn applied(graph: &Graph, q: Query) -> Result<bool> {
    Ok(first(graph, q).await?.is_some())
}

pub async fn record_payment(
    graph: &Graph,
    expected: i64,
    p: &Payment,
    proof_object: Option<&str>,
    actor: &str,
) -> Result<bool> {
    let record = serde_json::to_string(p).map_err(unavailable)?;
    let q = query(&format!(
        "{LOCK} AND $amount <= i.total-i.credited-i.paid \
         SET i.paid=i.paid+$amount, i.version=i.version+1 SET i.status={STATUS} \
         CREATE (:PlatformPayment {{id:$pid, tenant_id:i.tenant_id, invoice_id:$id, paid_on:$paid_on, record:$record, \
           proof_object:CASE WHEN $object='' THEN null ELSE $object END}}) \
         {AUDIT} RETURN i.version AS version"
    ))
    .param("id", p.invoice_id.as_str())
    .param("expected", expected)
    .param("amount", p.amount)
    .param("pid", p.id.as_str())
    .param("paid_on", p.paid_on.as_str())
    .param("record", record)
    .param("object", proof_object.unwrap_or(""));
    let after = json!({"paymentId": p.id, "amount": p.amount, "currency": p.currency, "paidOn": p.paid_on,
                       "bankReference": p.bank_reference});
    applied(graph, audited(q, "payment.recorded", actor, None, &after)).await
}

pub async fn credit(
    graph: &Graph,
    expected: i64,
    note: &CreditNote,
    prefix: &str,
    on: &str,
) -> Result<bool> {
    let record = serde_json::to_string(note).map_err(unavailable)?;
    let q = query(&format!(
        "{LOCK} AND $amount <= i.total-i.credited-i.paid {NEXT} WITH i, c, {NUMBER} AS number \
         SET i.credited=i.credited+$amount, i.version=i.version+1 SET i.status={STATUS} \
         CREATE (:PlatformCreditNote {{id:$nid, tenant_id:i.tenant_id, invoice_id:$id, number:number, \
           issued_on:$issued_on, record:$record}}) \
         CREATE (:PlatformBillingAudit {{id:$audit, tenant_id:i.tenant_id, action:'credit_note.issued', target_id:$id, \
           before:null, after:'{{\"creditNote\":\"' + number + '\",\"amount\":' + toString($amount) + '}}', \
           actor:$actor, reason:$reason, at:$at}}) \
         RETURN i.version AS version"
    ))
    .param("id", note.invoice_id.as_str())
    .param("expected", expected)
    .param("amount", note.amount)
    .param("prefix", prefix)
    .param("year", super::invoice::year(on).to_string())
    .param("nid", note.id.as_str())
    .param("issued_on", on)
    .param("record", record)
    .param("audit", uuid::Uuid::new_v4().to_string())
    .param("actor", note.issued_by.as_str())
    .param("reason", note.reason.as_str())
    .param("at", note.issued_at.as_str());
    applied(graph, q).await
}

pub async fn void(
    graph: &Graph,
    id: &str,
    expected: i64,
    on: &str,
    reason: &str,
    actor: &str,
) -> Result<bool> {
    let q = query(&format!(
        "{LOCK} AND i.paid=0 AND i.credited=0 \
         SET i.status='void', i.version=i.version+1, i.voided_at=$at, i.voided_on=$on, i.voided_by=$actor, \
           i.void_reason=$reason \
         {AUDIT} RETURN i.version AS version"
    ))
    .param("id", id)
    .param("expected", expected)
    .param("on", on);
    applied(
        graph,
        audited(
            q,
            "invoice.voided",
            actor,
            Some(reason),
            &json!({"status": "void"}),
        ),
    )
    .await
}

/// Stamp the last email; after the send, so it never refuses (the version check ran before sending).
pub async fn emailed(graph: &Graph, id: &str, to: &[String], actor: &str) -> Result<()> {
    let q = query(&format!(
        "MATCH (i:PlatformInvoice {{id:$id}}) SET i._lock=coalesce(i._lock,0)+1 \
         SET i.emailed_at=$at, i.emailed_to=$to, i.version=i.version+1 {AUDIT} RETURN i.version AS version"
    ))
    .param("id", id)
    .param("to", to.to_vec());
    applied(
        graph,
        audited(q, "invoice.emailed", actor, None, &json!({"to": to})),
    )
    .await?;
    Ok(())
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Receivable {
    pub currency: String,
    pub balance: i64,
    pub open_invoices: i64,
    pub oldest_due_date: String,
}

/// Open balances per tenant and currency (issued or partially paid invoices).
pub async fn receivables(graph: &Graph) -> Result<Vec<(String, Receivable)>> {
    let q = query(
        "MATCH (i:PlatformInvoice) WHERE i.status IN ['issued','partially_paid'] \
         RETURN i.tenant_id AS tenant, i.currency AS currency, sum(i.total-i.credited-i.paid) AS balance, \
                count(i) AS open, min(i.due_date) AS oldest ORDER BY tenant, currency",
    );
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        out.push((
            row.get("tenant").ok_or(Error::Unavailable)?,
            Receivable {
                currency: row.get("currency").ok_or(Error::Unavailable)?,
                balance: row.get("balance").ok_or(Error::Unavailable)?,
                open_invoices: row.get("open").ok_or(Error::Unavailable)?,
                oldest_due_date: row.get("oldest").ok_or(Error::Unavailable)?,
            },
        ));
    }
    Ok(out)
}

/// One finance event: the invoice it belongs to and what happened.
pub enum Event {
    Issued,
    Credit(CreditNote),
    Paid(Payment),
    Voided(String),
}

/// Every invoice, credit note, payment and void dated within `from..=to` (YYYY-MM-DD), with its invoice.
pub async fn events(graph: &Graph, from: &str, to: &str) -> Result<Vec<(String, Invoice, Event)>> {
    let q = query(&format!(
        "CALL {{ MATCH (i:PlatformInvoice) WHERE i.issue_date >= $from AND i.issue_date <= $to \
                 RETURN i, i.issue_date AS date, 'invoice' AS kind, null AS item, null AS item_no \
          UNION ALL MATCH (n:PlatformCreditNote) WHERE n.issued_on >= $from AND n.issued_on <= $to \
                 MATCH (i:PlatformInvoice {{id:n.invoice_id}}) \
                 RETURN i, n.issued_on AS date, 'credit_note' AS kind, n.record AS item, n.number AS item_no \
          UNION ALL MATCH (p:PlatformPayment) WHERE p.paid_on >= $from AND p.paid_on <= $to \
                 MATCH (i:PlatformInvoice {{id:p.invoice_id}}) \
                 RETURN i, p.paid_on AS date, 'payment' AS kind, p.record AS item, null AS item_no \
          UNION ALL MATCH (i:PlatformInvoice) WHERE i.voided_on >= $from AND i.voided_on <= $to \
                 RETURN i, i.voided_on AS date, 'void' AS kind, null AS item, null AS item_no }} \
         RETURN {INVOICE}, date, kind, item, item_no AS item_number ORDER BY date, i.number, kind"
    ))
    .param("from", from)
    .param("to", to);
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        let inv = invoice(&row)?;
        let item = || -> Result<Value> {
            let mut v: Value =
                serde_json::from_str(&row.get::<String>("item").ok_or(Error::Unavailable)?)
                    .map_err(unavailable)?;
            if let Some(n) = row.get::<String>("item_number") {
                v["number"] = n.into();
            }
            Ok(v)
        };
        let event = match row
            .get::<String>("kind")
            .ok_or(Error::Unavailable)?
            .as_str()
        {
            "invoice" => Event::Issued,
            "credit_note" => Event::Credit(serde_json::from_value(item()?).map_err(unavailable)?),
            "payment" => Event::Paid(serde_json::from_value(item()?).map_err(unavailable)?),
            _ => Event::Voided(
                inv.voided
                    .as_ref()
                    .map(|v| v.by.clone())
                    .unwrap_or_default(),
            ),
        };
        out.push((row.get("date").ok_or(Error::Unavailable)?, inv, event));
    }
    Ok(out)
}
