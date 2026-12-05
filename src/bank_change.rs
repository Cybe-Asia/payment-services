//! ADR 0029 Decision 12: a change of where money goes needs a second Owner of the same tenant (payment redirection
//! fraud). A save that changes a payment destination (the bank directory, the legacy bank fields or the QRIS image) or
//! a school's bank mapping only records a pending request; another Owner approves or rejects it, the requester never
//! approves their own, and both steps write an audit entry with the state change. Nothing applies before approval.
//! A tenant with a single Owner waits until CYBE adds a second Owner: there is no bypass.
use crate::repositories::payment_settings_repository::{
    self, sanitize_manual_bank_accounts, ManualBankAccount, PaymentSettings, UpdatePaymentSettings,
};
use crate::school_invoice::payee;
use crate::services::payment_service;
use crate::utils::auth::{self, AdminAuth};
use crate::utils::response::{fail, ok};
use crate::utils::tenancy::LEGACY_TENANT_ID;
use crate::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use neo4rs::{query, Graph, Node};
use serde::Deserialize;
use serde_json::{json, Value};

type Answer = (StatusCode, Json<Value>);

pub const PAYMENT_SETTINGS: &str = "payment_settings";
pub const SCHOOL_PAYEE: &str = "school_payee";

/// Step-up hook: ADR 0029 Decision 12 asks for a Staff SSO sign-in within the last 10 minutes before a bank change.
/// shortcut: always true until Auth issues MFA and a sign-in time in the staff credential; then check it here (request and approval both call this).
pub fn step_up_satisfied(_headers: &HeaderMap) -> bool {
    true
}

/// Where money goes, as a comparable value: the bank directory (without instructions or the on/off switch), the
/// legacy single account and the QRIS image. Anything else in the settings saves at once.
fn destination(accounts: &[ManualBankAccount], legacy: [&str; 3], qris_image: &str) -> Value {
    let accounts: Vec<Value> = accounts
        .iter()
        .map(|a| json!([a.id, a.bank_name, a.account_name, a.account_number]))
        .collect();
    json!({"accounts": accounts, "legacy": legacy, "qris": qris_image})
}

fn current_destination(s: &PaymentSettings) -> Value {
    destination(
        &s.manual_bank_accounts,
        [&s.bank_name, &s.bank_account_name, &s.bank_account_number],
        &s.qris_image_url,
    )
}

fn merged_accounts(m: &UpdatePaymentSettings) -> Vec<ManualBankAccount> {
    sanitize_manual_bank_accounts(m.manual_bank_accounts.clone().unwrap_or_default())
}

fn merged_destination(m: &UpdatePaymentSettings) -> Value {
    let field = |v: &Option<String>| v.clone().unwrap_or_default();
    let (name, holder, number) = (
        field(&m.bank_name),
        field(&m.bank_account_name),
        field(&m.bank_account_number),
    );
    destination(
        &merged_accounts(m),
        [&name, &holder, &number],
        &field(&m.qris_image_url),
    )
}

/// True when saving `merged` over `current` would change a payment destination.
pub fn changes_destination(current: &PaymentSettings, merged: &UpdatePaymentSettings) -> bool {
    current_destination(current) != merged_destination(merged)
}

/// The settings as an approval compares them: everything but who saved them last and when.
fn snapshot(s: &PaymentSettings) -> String {
    let mut v = serde_json::to_value(s).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.remove("updatedBy");
        o.remove("updatedAt");
    }
    v.to_string()
}

fn unavailable<E: std::fmt::Display>(e: E) -> Answer {
    tracing::error!("bank change store failed: {e}");
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Bank change store unavailable",
    )
}

fn accepted(change: Value) -> Answer {
    (
        StatusCode::ACCEPTED,
        Json(json!({"responseCode": 202, "responseMessage": "pending_approval", "data": change})),
    )
}

const RETURN: &str = "RETURN r";

/// The API shape of a stored request, from the caller's point of view.
fn view(r: &Node, me: &AdminAuth) -> Value {
    let text = |k: &str| r.get::<String>(k);
    let status = text("status").unwrap_or_default();
    let requested_by = text("requested_by").unwrap_or_default();
    let summary = text("summary")
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or(Value::Null);
    json!({
        "id": text("id"),
        "kind": text("kind"),
        "status": status,
        "requestedBy": requested_by,
        "requestedAt": text("requested_at_text"),
        "decidedBy": text("decided_by"),
        "decidedAt": text("decided_at_text"),
        "reason": text("reason"),
        "canApprove": status == "pending" && !requested_by.eq_ignore_ascii_case(&me.email),
        "summary": summary,
    })
}

async fn single(graph: &Graph, q: neo4rs::Query) -> Result<Option<Node>, Answer> {
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let row = rows.next().await.map_err(unavailable)?;
    Ok(row.and_then(|row| row.get::<Node>("r")))
}

/// Stores a pending request and its audit entry in one statement.
async fn record(
    graph: &Graph,
    me: &AdminAuth,
    kind: &str,
    payload: Value,
    base: String,
    summary: Value,
) -> Result<Value, Answer> {
    let id = format!("BCR-{}", uuid::Uuid::new_v4());
    let q = query(&format!(
        "CREATE (r:BankChangeRequest {{id:$id, tenant_id:$tenant, kind:$kind, status:'pending', payload:$payload, \
           base:$base, summary:$summary, requested_by:$email, requested_at:datetime()}}) \
         SET r.requested_at_text = toString(r.requested_at) \
         CREATE (:AuditEvent {{event_id:$audit, tenant_id:$tenant, actor_lead_id:'', actor_email:$email, \
           action:'payment.bank_change.requested', target_type:'bank_change', target_id:$id, diff:$summary, \
           created_at:datetime()}}) {RETURN}"
    ))
    .param("id", id)
    .param("tenant", me.tenant.clone())
    .param("kind", kind.to_string())
    .param("payload", payload.to_string())
    .param("base", base)
    .param("summary", summary.to_string())
    .param("email", me.email.clone())
    .param("audit", format!("AUDIT-{}", uuid::Uuid::new_v4()));
    let node = single(graph, q)
        .await?
        .ok_or_else(|| unavailable("no row"))?;
    Ok(view(&node, me))
}

/// A settings save that changes a payment destination: record it, answer 202, change nothing.
pub async fn request_settings(
    graph: &Graph,
    headers: &HeaderMap,
    me: &AdminAuth,
    current: &PaymentSettings,
    merged: UpdatePaymentSettings,
) -> Answer {
    if !step_up_satisfied(headers) {
        return fail(StatusCode::FORBIDDEN, "step_up_required");
    }
    let summary = json!({
        "before": current.manual_bank_accounts,
        "after": merged_accounts(&merged),
        "qrisImageChanged": merged.qris_image_url.as_deref().unwrap_or_default() != current.qris_image_url,
    });
    let payload = serde_json::to_value(&merged).unwrap_or(Value::Null);
    match record(
        graph,
        me,
        PAYMENT_SETTINGS,
        payload,
        snapshot(current),
        summary,
    )
    .await
    {
        Ok(change) => accepted(change),
        Err(answer) => answer,
    }
}

/// A school bank mapping: record it, answer 202, change nothing. The account must be an enabled one of the tenant's
/// directory; school and version are checked again when the approving Owner applies it.
pub async fn request_payee(
    state: &AppState,
    headers: &HeaderMap,
    graph: &Graph,
    input: &payee::Configure,
) -> Answer {
    let me = match auth::require_admin(graph, headers, &state.jwt_secret).await {
        Ok(me) => me,
        Err((status, msg)) => return fail(status, &msg),
    };
    if input.tenant_id != me.tenant {
        return fail(StatusCode::FORBIDDEN, "Tenant not allowed");
    }
    if !step_up_satisfied(headers) {
        return fail(StatusCode::FORBIDDEN, "step_up_required");
    }
    let seed = state.payment_settings_seed.for_tenant(&me.tenant);
    let settings = match payment_service::get_payment_settings(graph, &seed).await {
        Ok(s) => s,
        Err(e) => return unavailable(e.into_public()),
    };
    let Some(bank) = settings
        .manual_bank_accounts
        .iter()
        .find(|b| b.id == input.bank_account_id && b.enabled)
        .cloned()
    else {
        return fail(StatusCode::BAD_REQUEST, "Unknown bank account");
    };
    let summary =
        json!({"schoolId": input.school_id, "bankAccountId": input.bank_account_id, "bank": bank});
    let payload = serde_json::to_value(input).unwrap_or(Value::Null);
    match record(graph, &me, SCHOOL_PAYEE, payload, String::new(), summary).await {
        Ok(change) => accepted(change),
        Err(answer) => answer,
    }
}

/// Active tenant-wide Owners of the tenant (Auth T3 rule: no `tenantIds` = TENANT-001). Legacy allowlist Owners are
/// not counted.
async fn owner_count(graph: &Graph, tenant: &str) -> Result<i64, Answer> {
    let q = query(
        "MATCH (m:StaffMember) WHERE m.membershipStatus = 'ACTIVE' AND 'owner' IN coalesce(m.roles, []) \
           AND size(coalesce(m.schoolIds, [])) = 0 \
           AND $tenant IN (CASE WHEN size(coalesce(m.tenantIds, [])) = 0 THEN [$legacy] ELSE m.tenantIds END) \
         RETURN count(m) AS owners",
    )
    .param("tenant", tenant.to_string())
    .param("legacy", LEGACY_TENANT_ID);
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    Ok(rows
        .next()
        .await
        .map_err(unavailable)?
        .and_then(|row| row.get::<i64>("owners"))
        .unwrap_or(0))
}

async fn owner(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(std::sync::Arc<Graph>, AdminAuth), Answer> {
    let graph = state
        .graph
        .clone()
        .ok_or_else(|| fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))?;
    let me = auth::require_admin(&graph, headers, &state.jwt_secret)
        .await
        .map_err(|(status, msg)| fail(status, &msg))?;
    Ok((graph, me))
}

/// `GET /admin/bank-changes`: the tenant's last 50 requests and how many Owners can decide them.
pub async fn list_handler(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let (graph, me) = match owner(&state, &headers).await {
        Ok(v) => v,
        Err(answer) => return answer,
    };
    let owners = match owner_count(&graph, &me.tenant).await {
        Ok(n) => n,
        Err(answer) => return answer,
    };
    let q = query(
        "MATCH (r:BankChangeRequest {tenant_id:$tenant}) RETURN r ORDER BY r.requested_at DESC LIMIT 50",
    )
    .param("tenant", me.tenant.clone());
    let mut rows = match graph.execute(q).await {
        Ok(rows) => rows,
        Err(e) => return unavailable(e),
    };
    let mut requests = Vec::new();
    loop {
        match rows.next().await {
            Ok(Some(row)) => {
                if let Some(node) = row.get::<Node>("r") {
                    requests.push(view(&node, &me));
                }
            }
            Ok(None) => break,
            Err(e) => return unavailable(e),
        }
    }
    ok(json!({"ownerCount": owners, "requests": requests}))
}

/// Moves a pending request of the caller's tenant to `status` with its audit entry; `None` when it was not pending
/// any more (another Owner decided first) or, for an approval, the caller is the requester.
async fn decide(
    graph: &Graph,
    me: &AdminAuth,
    id: &str,
    status: &str,
    reason: Option<String>,
) -> Result<Option<Node>, Answer> {
    let q = query(&format!(
        "MATCH (r:BankChangeRequest {{id:$id, tenant_id:$tenant}}) \
         WHERE r.status = 'pending' AND ($status <> 'approved' OR toLower(r.requested_by) <> toLower($email)) \
         SET r.status = $status, r.decided_by = $email, r.decided_at = datetime(), \
             r.reason = CASE WHEN $reason = '' THEN null ELSE $reason END \
         SET r.decided_at_text = toString(r.decided_at) \
         CREATE (:AuditEvent {{event_id:$audit, tenant_id:$tenant, actor_lead_id:'', actor_email:$email, \
           action:'payment.bank_change.' + $status, target_type:'bank_change', target_id:r.id, \
           diff:$reason, created_at:datetime()}}) {RETURN}"
    ))
    .param("id", id.to_string())
    .param("tenant", me.tenant.clone())
    .param("status", status.to_string())
    .param("email", me.email.clone())
    .param("reason", reason.unwrap_or_default())
    .param("audit", format!("AUDIT-{}", uuid::Uuid::new_v4()));
    single(graph, q).await
}

/// Puts a claimed approval back to pending when applying it failed for a reason other than a stale request.
async fn release(graph: &Graph, me: &AdminAuth, id: &str) {
    let q = query(
        "MATCH (r:BankChangeRequest {id:$id, tenant_id:$tenant, status:'approved'}) \
         SET r.status = 'pending', r.decided_by = null, r.decided_at = null, r.decided_at_text = null",
    )
    .param("id", id.to_string())
    .param("tenant", me.tenant.clone());
    if let Err(e) = graph.run(q).await {
        tracing::error!("bank change release failed: {e}");
    }
}

async fn load(graph: &Graph, me: &AdminAuth, id: &str) -> Result<Node, Answer> {
    let q = query(&format!(
        "MATCH (r:BankChangeRequest {{id:$id, tenant_id:$tenant}}) {RETURN}"
    ))
    .param("id", id.to_string())
    .param("tenant", me.tenant.clone());
    single(graph, q)
        .await?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Bank change not found"))
}

/// `POST /admin/bank-changes/{id}/approve`: another Owner of the tenant applies the request as themselves.
pub async fn approve_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Answer {
    let (graph, me) = match owner(&state, &headers).await {
        Ok(v) => v,
        Err(answer) => return answer,
    };
    let node = match load(&graph, &me, &id).await {
        Ok(node) => node,
        Err(answer) => return answer,
    };
    let field = |k: &str| node.get::<String>(k).unwrap_or_default();
    if field("status") != "pending" {
        return fail(StatusCode::CONFLICT, "not_pending");
    }
    if field("requested_by").eq_ignore_ascii_case(&me.email) {
        return fail(StatusCode::FORBIDDEN, "own_request");
    }
    if !step_up_satisfied(&headers) {
        return fail(StatusCode::FORBIDDEN, "step_up_required");
    }
    let payload: Value = serde_json::from_str(&field("payload")).unwrap_or(Value::Null);
    let seed = state.payment_settings_seed.for_tenant(&me.tenant);
    let kind = field("kind");
    // Settings: the request was made against a snapshot; any save since then makes it stale.
    let merged = if kind == PAYMENT_SETTINGS {
        let Ok(merged) = serde_json::from_value::<UpdatePaymentSettings>(payload.clone()) else {
            return unavailable("stored payload unreadable");
        };
        let current = match payment_service::get_payment_settings(&graph, &seed).await {
            Ok(s) => s,
            Err(e) => return unavailable(e.into_public()),
        };
        if snapshot(&current) != field("base") {
            let _ = decide(&graph, &me, &id, "stale", None).await;
            return fail(StatusCode::CONFLICT, "stale_request");
        }
        Some(merged)
    } else {
        None
    };
    let claimed = match decide(&graph, &me, &id, "approved", None).await {
        Ok(Some(node)) => node,
        Ok(None) => return fail(StatusCode::CONFLICT, "not_pending"),
        Err(answer) => return answer,
    };
    let applied = match merged {
        Some(merged) => payment_settings_repository::update(&graph, &me.tenant, merged, &me.email)
            .await
            .map(|_| ())
            .map_err(unavailable),
        None => apply_payee(&state, &headers, &graph, &me, &id, payload).await,
    };
    match applied {
        Ok(()) => ok(view(&claimed, &me)),
        Err(answer) => {
            if answer.0 != StatusCode::CONFLICT {
                release(&graph, &me, &id).await;
            }
            answer
        }
    }
}

/// Applies a school mapping as the approving Owner; a changed mapping (version) marks the request stale.
async fn apply_payee(
    state: &AppState,
    headers: &HeaderMap,
    graph: &Graph,
    me: &AdminAuth,
    id: &str,
    payload: Value,
) -> Result<(), Answer> {
    let input: payee::Configure =
        serde_json::from_value(payload).map_err(|_| unavailable("stored payload unreadable"))?;
    let staff = crate::school_invoice::auth::staff(headers, &state.jwt_secret)
        .map_err(|(status, _)| fail(status, "Staff credential required"))?;
    match payee::configure(graph, &staff, &input).await {
        Ok(_) => Ok(()),
        Err(crate::school_invoice::repository::Error::Conflict) => {
            // The claim already wrote `approved`; record that it did not apply.
            let q = query(
                "MATCH (r:BankChangeRequest {id:$id, tenant_id:$tenant}) SET r.status = 'stale' \
                 CREATE (:AuditEvent {event_id:$audit, tenant_id:$tenant, actor_lead_id:'', actor_email:$email, \
                   action:'payment.bank_change.stale', target_type:'bank_change', target_id:r.id, diff:'', \
                   created_at:datetime()})",
            )
            .param("id", id.to_string())
            .param("tenant", me.tenant.clone())
            .param("email", me.email.clone())
            .param("audit", format!("AUDIT-{}", uuid::Uuid::new_v4()));
            if let Err(e) = graph.run(q).await {
                tracing::error!("bank change stale mark failed: {e}");
            }
            Err(fail(StatusCode::CONFLICT, "stale_request"))
        }
        Err(crate::school_invoice::repository::Error::Denied) => {
            Err(fail(StatusCode::FORBIDDEN, "Admin access required"))
        }
        Err(_) => Err(unavailable("school payee apply failed")),
    }
}

#[derive(Deserialize, Default)]
pub struct RejectBody {
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /admin/bank-changes/{id}/reject`: any Owner of the tenant, the requester included (a withdrawal).
pub async fn reject_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<RejectBody>>,
) -> Answer {
    let (graph, me) = match owner(&state, &headers).await {
        Ok(v) => v,
        Err(answer) => return answer,
    };
    let reason = body
        .and_then(|Json(b)| b.reason)
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty());
    if reason
        .as_deref()
        .is_some_and(|r| r.chars().count() > 500 || r.chars().any(char::is_control))
    {
        return fail(StatusCode::BAD_REQUEST, "Reason too long");
    }
    if let Err(answer) = load(&graph, &me, &id).await {
        return answer;
    }
    match decide(&graph, &me, &id, "rejected", reason).await {
        Ok(Some(node)) => ok(view(&node, &me)),
        Ok(None) => fail(StatusCode::CONFLICT, "not_pending"),
        Err(answer) => answer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str, number: &str) -> ManualBankAccount {
        ManualBankAccount {
            id: id.into(),
            bank_name: "BSI".into(),
            account_name: "Yayasan".into(),
            account_number: number.into(),
            instructions: String::new(),
            enabled: true,
        }
    }

    fn settings(accounts: Vec<ManualBankAccount>) -> PaymentSettings {
        PaymentSettings {
            tenant_id: "TENANT-001".into(),
            xendit_enabled: false,
            doku_enabled: false,
            manual_transfer_enabled: true,
            qris_enabled: false,
            qris_image_url: String::new(),
            qris_label: "QRIS".into(),
            qris_instructions: String::new(),
            bank_name: String::new(),
            bank_account_name: String::new(),
            bank_account_number: String::new(),
            instructions: String::new(),
            manual_bank_accounts: accounts,
            updated_by: None,
            updated_at: None,
        }
    }

    fn save(
        current: &PaymentSettings,
        edit: impl FnOnce(&mut UpdatePaymentSettings),
    ) -> UpdatePaymentSettings {
        let mut payload: UpdatePaymentSettings =
            serde_json::from_value(json!({"manualTransferEnabled": true})).unwrap();
        edit(&mut payload);
        payment_service::merge_payment_settings(current.clone(), payload)
    }

    #[test]
    fn only_a_destination_change_needs_a_second_owner() {
        let current = settings(vec![account("a", "111")]);
        // Instructions, switches and labels save at once.
        let text = save(&current, |p| {
            p.instructions = Some("Transfer before the 10th".into());
            p.doku_enabled = true;
            p.qris_label = Some("QRIS Sekolah".into());
        });
        assert!(!changes_destination(&current, &text));
        let mut renamed = account("a", "111");
        renamed.instructions = "new text".into();
        renamed.enabled = false;
        assert!(!changes_destination(
            &current,
            &save(&current, |p| p.manual_bank_accounts = Some(vec![renamed]))
        ));
        // A new number, a new account, a removed account, the legacy number or the QRIS image need approval.
        for edit in [
            Box::new(|p: &mut UpdatePaymentSettings| {
                p.manual_bank_accounts = Some(vec![account("a", "999")])
            }) as Box<dyn FnOnce(&mut UpdatePaymentSettings)>,
            Box::new(|p| {
                p.manual_bank_accounts = Some(vec![account("a", "111"), account("b", "222")])
            }),
            Box::new(|p| p.manual_bank_accounts = Some(vec![])),
            Box::new(|p| p.bank_account_number = Some("123".into())),
            Box::new(|p| p.qris_image_url = Some("https://evil.example/qr.png".into())),
        ] {
            assert!(changes_destination(&current, &save(&current, edit)));
        }
    }

    #[test]
    fn the_snapshot_ignores_who_saved_last() {
        let a = settings(vec![account("a", "111")]);
        let mut b = a.clone();
        b.updated_by = Some("x@iiec.school".into());
        b.updated_at = Some("2026-12-05T00:00:00Z".into());
        assert_eq!(snapshot(&a), snapshot(&b));
        b.instructions = "changed".into();
        assert_ne!(snapshot(&a), snapshot(&b));
    }

    /// Two Owners of one tenant and an Owner of another, over real HTTP and Neo4j: the requester cannot approve, the
    /// other Owner applies it, another tenant cannot see it, a stale request is refused, a withdrawal ends it, and
    /// nothing changes before approval.
    #[tokio::test]
    #[ignore = "requires disposable ADMISSIONS_TEST_NEO4J_URI"]
    async fn a_bank_change_needs_another_owner_of_the_same_tenant() {
        let env = |k: &str| std::env::var(k).unwrap();
        let graph = std::sync::Arc::new(
            Graph::new(
                env("ADMISSIONS_TEST_NEO4J_URI").as_str(),
                env("ADMISSIONS_TEST_NEO4J_USER").as_str(),
                env("ADMISSIONS_TEST_NEO4J_PASSWORD").as_str(),
            )
            .await
            .unwrap(),
        );
        let k = uuid::Uuid::new_v4().simple().to_string();
        let (x, y) = (
            format!("TENANT-X{k}").to_uppercase(),
            format!("TENANT-Y{k}").to_uppercase(),
        );
        let id = |p: &str| format!("{p}-{k}");
        graph
            .run(
                query(
                    "UNWIND $owners AS o CREATE (:User {id:o[0], email:o[0] + '@example.test', qa_key:$k})-[:STAFF_MEMBER]->\
                     (:StaffMember {id:o[0], membershipStatus:'ACTIVE', roles:['owner'], tenantIds:[o[1]], schoolIds:[], teamIds:[], qa_key:$k})",
                )
                .param("k", k.clone())
                .param(
                    "owners",
                    vec![
                        vec![id("owner1"), x.clone()],
                        vec![id("owner2"), x.clone()],
                        vec![id("ownery"), y.clone()],
                    ],
                ),
            )
            .await
            .unwrap();
        let secret = uuid::Uuid::new_v4().to_string();
        let token = |sub: String| {
            jsonwebtoken::encode(
                &jsonwebtoken::Header::default(),
                &json!({"sub": sub, "exp": chrono::Utc::now().timestamp() + 600}),
                &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
            )
            .unwrap()
        };
        let (one, two, other) = (
            token(id("owner1")),
            token(id("owner2")),
            token(id("ownery")),
        );
        let mut state = crate::module_guard_tests::state();
        state.graph = Some(graph.clone());
        state.jwt_secret = secret.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!(
            "http://{}/api/v1/payments/admin",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, crate::app(state)).await.unwrap() });
        let http = reqwest::Client::new();
        let send = |method: reqwest::Method, path: String, who: &str, body: Value| {
            let request = http
                .request(method, format!("{base}{path}"))
                .bearer_auth(who)
                .json(&body);
            async move {
                let response = request.send().await.unwrap();
                let status = response.status().as_u16();
                (
                    status,
                    response.json::<Value>().await.unwrap_or(Value::Null),
                )
            }
        };
        let accounts = |number: &str| {
            json!({"manualTransferEnabled": true, "manualBankAccounts": [
                {"id": "acc1", "bankName": "BSI", "accountName": "Yayasan X", "accountNumber": number}
            ]})
        };
        let put = reqwest::Method::PUT;
        let post = reqwest::Method::POST;
        let get = reqwest::Method::GET;
        let numbers = |v: &Value| {
            v["data"]["manualBankAccounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["accountNumber"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };

        // 1. A new account: pending, nothing saved, the requester cannot approve it.
        let (status, first) = send(put.clone(), "/methods".into(), &one, accounts("123")).await;
        assert_eq!(status, 202, "{first}");
        assert_eq!(first["data"]["status"], "pending");
        assert_eq!(first["data"]["canApprove"], false);
        let first = first["data"]["id"].as_str().unwrap().to_string();
        let (_, settings) = send(get.clone(), "/methods".into(), &one, Value::Null).await;
        assert!(
            numbers(&settings).is_empty(),
            "nothing applies before approval"
        );
        let approve = |change: &str| format!("/bank-changes/{change}/approve");
        let (status, body) = send(post.clone(), approve(&first), &one, Value::Null).await;
        assert_eq!(
            (status, body["responseError"].as_str()),
            (403, Some("own_request"))
        );
        // 2. Another tenant's Owner cannot see or decide it.
        let (status, _) = send(post.clone(), approve(&first), &other, Value::Null).await;
        assert_eq!(status, 404);
        let (_, list) = send(get.clone(), "/bank-changes".into(), &other, Value::Null).await;
        assert_eq!(list["data"]["requests"].as_array().unwrap().len(), 0);
        // 3. The second Owner sees it, approves it, and it applies.
        let (_, list) = send(get.clone(), "/bank-changes".into(), &two, Value::Null).await;
        assert_eq!(list["data"]["ownerCount"], 2);
        assert_eq!(list["data"]["requests"][0]["canApprove"], true);
        let (status, body) = send(post.clone(), approve(&first), &two, Value::Null).await;
        assert_eq!(
            (status, body["data"]["status"].as_str()),
            (200, Some("approved")),
            "{body}"
        );
        let (_, settings) = send(get.clone(), "/methods".into(), &one, Value::Null).await;
        assert_eq!(numbers(&settings), vec!["123"]);
        let (status, _) = send(post.clone(), approve(&first), &two, Value::Null).await;
        assert_eq!(status, 409, "decided once");
        // 4. Text changes save at once.
        let mut text = accounts("123");
        text["instructions"] = json!("Transfer before the 10th");
        let (status, _) = send(put.clone(), "/methods".into(), &one, text).await;
        assert_eq!(status, 200);
        // 5. Two competing requests: the first approved makes the other stale.
        let (_, a) = send(put.clone(), "/methods".into(), &one, accounts("999")).await;
        let (_, b) = send(put.clone(), "/methods".into(), &two, accounts("777")).await;
        let (a, b) = (
            a["data"]["id"].as_str().unwrap(),
            b["data"]["id"].as_str().unwrap(),
        );
        let (status, _) = send(post.clone(), approve(b), &one, Value::Null).await;
        assert_eq!(status, 200);
        let (status, body) = send(post.clone(), approve(a), &two, Value::Null).await;
        assert_eq!(
            (status, body["responseError"].as_str()),
            (409, Some("stale_request"))
        );
        let (_, settings) = send(get.clone(), "/methods".into(), &one, Value::Null).await;
        assert_eq!(numbers(&settings), vec!["777"]);
        // 6. The requester withdraws; it can no longer be approved.
        let (_, c) = send(put.clone(), "/methods".into(), &one, accounts("555")).await;
        let c = c["data"]["id"].as_str().unwrap().to_string();
        let (status, body) = send(
            post.clone(),
            format!("/bank-changes/{c}/reject"),
            &one,
            json!({"reason": "typo"}),
        )
        .await;
        assert_eq!(
            (status, body["data"]["status"].as_str()),
            (200, Some("rejected"))
        );
        let (status, _) = send(post.clone(), approve(&c), &two, Value::Null).await;
        assert_eq!(status, 409);
        // 7. Every step is audited in the tenant.
        let mut rows = graph
            .execute(
                query("MATCH (e:AuditEvent {tenant_id:$x}) WHERE e.action STARTS WITH 'payment.bank_change.' RETURN e.action AS a")
                    .param("x", x.clone()),
            )
            .await
            .unwrap();
        let mut actions = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            actions.push(row.get::<String>("a").unwrap());
        }
        actions.sort();
        assert_eq!(
            actions,
            [
                "payment.bank_change.approved",
                "payment.bank_change.approved",
                "payment.bank_change.rejected",
                "payment.bank_change.requested",
                "payment.bank_change.requested",
                "payment.bank_change.requested",
                "payment.bank_change.requested",
                "payment.bank_change.stale",
            ]
        );
        graph
            .run(
                query("MATCH (n) WHERE n.qa_key = $k OR n.tenant_id IN [$x, $y] DETACH DELETE n")
                    .param("k", k)
                    .param("x", x)
                    .param("y", y),
            )
            .await
            .unwrap();
    }
}
