//! TWSI's billing of its tenants (ADR 0034), slice B1: plans and subscriptions. Platform Console only, behind
//! `PLATFORM_BILLING_TOKEN`; outside the tenant module guard. Contract: `docs/platform-billing.md`.
mod document;
pub mod invoice;
mod invoices;
pub mod ledger;
pub mod model;
pub mod repository;

use crate::AppState;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use model::{PlanInput, PlanRecord, SubscriptionInput, SubscriptionRecord};
use neo4rs::Graph;
use repository::{Error, Stamp};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

type Failure = (StatusCode, Json<Value>);
type Answer = std::result::Result<Json<Value>, Failure>;

fn coded(status: StatusCode, code: &str) -> Failure {
    (status, Json(json!({"error": {"code": code}})))
}
fn invalid() -> Failure {
    coded(StatusCode::BAD_REQUEST, "INVALID_INPUT")
}
fn unavailable() -> Failure {
    coded(
        StatusCode::SERVICE_UNAVAILABLE,
        "PLATFORM_BILLING_UNAVAILABLE",
    )
}
fn failed(e: Error) -> Failure {
    match e {
        Error::Conflict(version) => (
            StatusCode::CONFLICT,
            Json(json!({"error": {"code": "VERSION_CONFLICT", "version": version}})),
        ),
        Error::Unavailable => unavailable(),
    }
}

/// `X-Internal-Token: PLATFORM_BILLING_TOKEN`; unset answers 503, anything else 401.
fn platform(s: &AppState, h: &HeaderMap) -> std::result::Result<(), Failure> {
    let expected = s
        .platform_billing_token
        .as_deref()
        .ok_or_else(unavailable)?;
    let given = h
        .get("x-internal-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if bool::from(given.as_bytes().ct_eq(expected.as_bytes())) {
        Ok(())
    } else {
        Err(coded(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))
    }
}
/// The operator the Console names for the audit: 1–200 characters, no control characters.
fn actor(h: &HeaderMap) -> std::result::Result<String, Failure> {
    h.get("x-platform-actor")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|a| !a.is_empty() && a.chars().count() <= 200 && !a.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(invalid)
}
fn graph(s: &AppState) -> std::result::Result<&Graph, Failure> {
    s.graph.as_deref().ok_or_else(unavailable)
}

fn with_stamp(mut v: Value, st: &Stamp) -> Value {
    v["version"] = json!(st.version);
    v["updatedAt"] = json!(st.updated_at);
    v["updatedBy"] = json!(st.updated_by);
    v
}
fn plan_json(id: &str, plan: &PlanRecord, st: &Stamp) -> Value {
    let mut v = with_stamp(json!(plan), st);
    v["planId"] = json!(id);
    v
}
fn subscription_json(
    tenant: &str,
    sub: &SubscriptionRecord,
    plan: Option<&PlanRecord>,
    st: &Stamp,
) -> Value {
    let mut v = with_stamp(json!(sub), st);
    v["tenantId"] = json!(tenant);
    v["effectiveModules"] = json!(sub.effective_modules(plan));
    v
}

async fn list_plans(State(s): State<AppState>, h: HeaderMap) -> Answer {
    platform(&s, &h)?;
    let plans = repository::plans(graph(&s)?).await.map_err(failed)?;
    let items: Vec<Value> = plans
        .iter()
        .map(|(id, p, st)| plan_json(id, p, st))
        .collect();
    Ok(Json(json!({"data": {"items": items}})))
}

async fn put_plan(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: std::result::Result<Json<PlanInput>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    let Json(input) = body.map_err(|_| invalid())?;
    let record = input
        .record
        .validated()
        .filter(|_| model::plan_id(&id) && input.expected_version >= 0);
    let record = record.ok_or_else(invalid)?;
    let g = graph(&s)?;
    repository::put_plan(g, &id, input.expected_version, &record, &actor)
        .await
        .map_err(failed)?;
    let (plan, st) = repository::plan(g, &id)
        .await
        .map_err(failed)?
        .ok_or_else(unavailable)?;
    Ok(Json(json!({"data": plan_json(&id, &plan, &st)})))
}

/// Every subscription with its plan's modules folded in.
async fn subscriptions_of(
    g: &Graph,
    tenant: Option<&str>,
) -> std::result::Result<Vec<Value>, Failure> {
    let plans = repository::plans(g).await.map_err(failed)?;
    let subs = repository::subscriptions(g, tenant).await.map_err(failed)?;
    let mut receivables = invoices::receivables(g).await?;
    Ok(subs
        .iter()
        .map(|(t, sub, st)| {
            let plan = sub
                .plan_id
                .as_deref()
                .and_then(|id| plans.iter().find(|(p, ..)| p == id))
                .map(|(_, p, _)| p);
            let mut v = subscription_json(t, sub, plan, st);
            v["receivables"] = json!(receivables.remove(t).unwrap_or_default());
            v
        })
        .collect())
}

async fn list_subscriptions(State(s): State<AppState>, h: HeaderMap) -> Answer {
    platform(&s, &h)?;
    Ok(Json(
        json!({"data": {"items": subscriptions_of(graph(&s)?, None).await?}}),
    ))
}

fn tenant(id: &str) -> std::result::Result<(), Failure> {
    model::tenant_id(id).then_some(()).ok_or_else(invalid)
}

async fn get_subscription(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(t): Path<String>,
) -> Answer {
    platform(&s, &h)?;
    tenant(&t)?;
    let found = subscriptions_of(graph(&s)?, Some(&t))
        .await?
        .into_iter()
        .next();
    let sub = found.ok_or_else(|| coded(StatusCode::NOT_FOUND, "SUBSCRIPTION_NOT_FOUND"))?;
    Ok(Json(json!({"data": sub})))
}

async fn put_subscription(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(t): Path<String>,
    body: std::result::Result<Json<SubscriptionInput>, JsonRejection>,
) -> Answer {
    platform(&s, &h)?;
    let actor = actor(&h)?;
    tenant(&t)?;
    let Json(input) = body.map_err(|_| invalid())?;
    let record = input
        .record
        .validated()
        .filter(|_| input.expected_version >= 0)
        .ok_or_else(invalid)?;
    let g = graph(&s)?;
    if let Some(plan_id) = record.plan_id.as_deref() {
        let (plan, _) = repository::plan(g, plan_id)
            .await
            .map_err(failed)?
            .ok_or_else(|| coded(StatusCode::NOT_FOUND, "PLAN_NOT_FOUND"))?;
        // Add-ons are modules outside the plan; a plan module listed again is a mistake, not an add-on.
        if record.add_ons.iter().any(|m| plan.modules.contains(m)) {
            return Err(invalid());
        }
        if !record
            .currency
            .as_deref()
            .is_some_and(|c| plan.prices_currency(c))
        {
            return Err(coded(StatusCode::CONFLICT, "CURRENCY_NOT_PRICED"));
        }
        let stored = repository::subscriptions(g, Some(&t))
            .await
            .map_err(failed)?;
        let kept = stored
            .first()
            .is_some_and(|(_, sub, _)| sub.plan_id.as_deref() == Some(plan_id));
        if !plan.active && !kept {
            return Err(coded(StatusCode::CONFLICT, "PLAN_INACTIVE"));
        }
    }
    repository::put_subscription(g, &t, input.expected_version, &record, &actor)
        .await
        .map_err(failed)?;
    get_subscription(State(s), h, Path(t)).await
}

async fn get_audit(State(s): State<AppState>, h: HeaderMap, Path(t): Path<String>) -> Answer {
    platform(&s, &h)?;
    tenant(&t)?;
    let items = repository::audit(graph(&s)?, &t).await.map_err(failed)?;
    Ok(Json(json!({"data": {"items": items}})))
}

pub fn router() -> Router<AppState> {
    const P: &str = "/api/v1/payments/platform/billing";
    Router::new()
        .route(&format!("{P}/plans"), get(list_plans))
        .route(&format!("{P}/plans/:plan_id"), axum::routing::put(put_plan))
        .route(&format!("{P}/subscriptions"), get(list_subscriptions))
        .route(
            &format!("{P}/subscriptions/:tenant_id"),
            get(get_subscription).put(put_subscription),
        )
        .route(
            &format!("{P}/subscriptions/:tenant_id/audit"),
            get(get_audit),
        )
        .route(
            &format!("{P}/seller"),
            get(invoices::get_seller).put(invoices::put_seller),
        )
        .route(
            &format!("{P}/subscriptions/:tenant_id/invoice-draft"),
            post(invoices::draft),
        )
        .route(
            &format!("{P}/subscriptions/:tenant_id/invoices"),
            get(invoices::list).post(invoices::issue),
        )
        .route(&format!("{P}/invoices/:id"), get(invoices::get_invoice))
        .route(&format!("{P}/invoices/:id/pdf"), get(invoices::pdf))
        .route(
            &format!("{P}/invoices/:id/payments/:payment_id/proof"),
            get(invoices::proof),
        )
        .route(
            &format!("{P}/invoices/:id/credit-notes"),
            post(invoices::credit),
        )
        .route(&format!("{P}/invoices/:id/void"), post(invoices::void))
        .route(&format!("{P}/invoices/:id/email"), post(invoices::email))
        .route(&format!("{P}/export"), get(invoices::export))
        .layer(DefaultBodyLimit::max(16 * 1024))
        // After the 16 KB default, so the proof upload's own limit is the one the handler sees.
        .route(
            &format!("{P}/invoices/:id/payments"),
            post(invoices::record_payment).layer(DefaultBodyLimit::max(11 * 1024 * 1024)),
        )
}

#[cfg(test)]
mod tests;
