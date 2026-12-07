//! Graph reads and writes of plans, subscriptions and their audit (ADR 0034 B1). Records are stored as JSON next
//! to their key; each write locks its node, checks the version and writes its audit entry in the same statement.
use super::model::{PlanRecord, SubscriptionRecord};
use neo4rs::{query, Graph, Query, Row};
use serde_json::{json, Value};

#[derive(Debug, PartialEq)]
pub enum Error {
    Unavailable,
    /// The stored version differs from the expected one; the stored version (0 = none yet).
    Conflict(i64),
}
pub type Result<T> = std::result::Result<T, Error>;

pub(super) fn unavailable(e: impl std::fmt::Debug) -> Error {
    tracing::error!(error = ?e, "platform billing graph call failed");
    Error::Unavailable
}

pub const LEGACY_TENANT: &str = "TENANT-001";

pub async fn init(graph: &Graph) -> Result<()> {
    for (name, label, prop) in [
        ("platform_plan_id", "PlatformPlan", "plan_id"),
        (
            "platform_subscription_tenant",
            "PlatformSubscription",
            "tenant_id",
        ),
        ("platform_billing_audit_id", "PlatformBillingAudit", "id"),
        ("platform_seller_id", "PlatformSeller", "seller_id"),
        ("platform_invoice_id", "PlatformInvoice", "id"),
        ("platform_invoice_number", "PlatformInvoice", "number"),
        ("platform_invoice_issue_key", "PlatformInvoice", "issue_key"),
        ("platform_payment_id", "PlatformPayment", "id"),
        ("platform_credit_note_id", "PlatformCreditNote", "id"),
        (
            "platform_credit_note_number",
            "PlatformCreditNote",
            "number",
        ),
        (
            "platform_number_sequence_key",
            "PlatformNumberSequence",
            "key",
        ),
    ] {
        graph
            .run(query(&format!(
                "CREATE CONSTRAINT {name} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} IS UNIQUE"
            )))
            .await
            .map_err(unavailable)?;
    }
    for (name, label) in [
        ("platform_billing_audit_tenant", "PlatformBillingAudit"),
        ("platform_invoice_tenant", "PlatformInvoice"),
    ] {
        graph
            .run(query(&format!(
                "CREATE INDEX {name} IF NOT EXISTS FOR (n:{label}) ON (n.tenant_id)"
            )))
            .await
            .map_err(unavailable)?;
    }
    // TENANT-001 keeps every module: an internal subscription, created once (ADR 0034 §9).
    let record = serde_json::to_string(&SubscriptionRecord::internal()).map_err(unavailable)?;
    graph
        .run(subscription_write(LEGACY_TENANT, 0, &record, "system"))
        .await
        .map_err(unavailable)
}

/// Lock, compare the version, write the record and its audit entry; returns a row only when written.
pub(super) fn write(
    label: &str,
    key: &str,
    id: &str,
    expected: i64,
    record: &str,
    actor: &str,
    kind: &str,
) -> Query {
    let tenant = if kind == "subscription" {
        "tenant_id:$id,"
    } else {
        ""
    };
    query(&format!(
        "MERGE (n:{label} {{{key}:$id}}) ON CREATE SET n.version=0 \
         SET n._lock=coalesce(n._lock,0)+1 \
         WITH n, n.record AS before, n.version AS current WHERE current=$expected \
         SET n.version=current+1, n.record=$record, n.updated_at=toString(datetime()), n.updated_by=$actor \
         CREATE (:PlatformBillingAudit {{id:$audit,{tenant}action:CASE WHEN before IS NULL THEN '{kind}.created' ELSE '{kind}.updated' END, \
           target_id:$id,before:before,after:$record,actor:$actor,at:n.updated_at}}) \
         RETURN n.version AS version"
    ))
    .param("id", id)
    .param("expected", expected)
    .param("record", record)
    .param("actor", actor)
    .param("audit", uuid::Uuid::new_v4().to_string())
}
fn subscription_write(tenant: &str, expected: i64, record: &str, actor: &str) -> Query {
    write(
        "PlatformSubscription",
        "tenant_id",
        tenant,
        expected,
        record,
        actor,
        "subscription",
    )
}

async fn stored_version(graph: &Graph, label: &str, key: &str, id: &str) -> Result<i64> {
    let mut rows = graph
        .execute(
            query(&format!(
                "MATCH (n:{label} {{{key}:$id}}) RETURN n.version AS version"
            ))
            .param("id", id),
        )
        .await
        .map_err(unavailable)?;
    Ok(match rows.next().await.map_err(unavailable)? {
        Some(row) => row.get::<i64>("version").unwrap_or(0),
        None => 0,
    })
}

pub(super) async fn written(
    graph: &Graph,
    q: Query,
    label: &str,
    key: &str,
    id: &str,
) -> Result<()> {
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    match rows.next().await.map_err(unavailable)? {
        Some(_) => Ok(()),
        None => Err(Error::Conflict(
            stored_version(graph, label, key, id).await?,
        )),
    }
}

/// Version, update time and operator of a stored record.
pub struct Stamp {
    pub version: i64,
    pub updated_at: String,
    pub updated_by: String,
}
fn stamp(row: &Row) -> Result<Stamp> {
    Ok(Stamp {
        version: row.get("version").ok_or(Error::Unavailable)?,
        updated_at: row.get("updated_at").ok_or(Error::Unavailable)?,
        updated_by: row.get("updated_by").ok_or(Error::Unavailable)?,
    })
}
fn parsed<T: serde::de::DeserializeOwned>(row: &Row) -> Result<T> {
    serde_json::from_str(&row.get::<String>("record").ok_or(Error::Unavailable)?)
        .map_err(unavailable)
}

const STAMPS: &str = "n.record AS record, n.version AS version, n.updated_at AS updated_at, n.updated_by AS updated_by";

pub async fn plans(graph: &Graph) -> Result<Vec<(String, PlanRecord, Stamp)>> {
    let q = format!("MATCH (n:PlatformPlan) WHERE n.record IS NOT NULL RETURN n.plan_id AS id, {STAMPS} ORDER BY id");
    let mut rows = graph.execute(query(&q)).await.map_err(unavailable)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        out.push((
            row.get("id").ok_or(Error::Unavailable)?,
            parsed(&row)?,
            stamp(&row)?,
        ));
    }
    Ok(out)
}

pub async fn plan(graph: &Graph, id: &str) -> Result<Option<(PlanRecord, Stamp)>> {
    let q = format!(
        "MATCH (n:PlatformPlan {{plan_id:$id}}) WHERE n.record IS NOT NULL RETURN {STAMPS}"
    );
    let mut rows = graph
        .execute(query(&q).param("id", id))
        .await
        .map_err(unavailable)?;
    match rows.next().await.map_err(unavailable)? {
        Some(row) => Ok(Some((parsed(&row)?, stamp(&row)?))),
        None => Ok(None),
    }
}

pub async fn put_plan(
    graph: &Graph,
    id: &str,
    expected: i64,
    record: &PlanRecord,
    actor: &str,
) -> Result<()> {
    let json = serde_json::to_string(record).map_err(unavailable)?;
    let q = write(
        "PlatformPlan",
        "plan_id",
        id,
        expected,
        &json,
        actor,
        "plan",
    );
    written(graph, q, "PlatformPlan", "plan_id", id).await
}

pub async fn subscriptions(
    graph: &Graph,
    tenant: Option<&str>,
) -> Result<Vec<(String, SubscriptionRecord, Stamp)>> {
    let q = format!(
        "MATCH (n:PlatformSubscription) WHERE n.record IS NOT NULL AND ($tenant = '' OR n.tenant_id = $tenant) \
         RETURN n.tenant_id AS id, {STAMPS} ORDER BY id"
    );
    let mut rows = graph
        .execute(query(&q).param("tenant", tenant.unwrap_or("")))
        .await
        .map_err(unavailable)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        out.push((
            row.get("id").ok_or(Error::Unavailable)?,
            parsed(&row)?,
            stamp(&row)?,
        ));
    }
    Ok(out)
}

pub async fn put_subscription(
    graph: &Graph,
    tenant: &str,
    expected: i64,
    record: &SubscriptionRecord,
    actor: &str,
) -> Result<()> {
    let json = serde_json::to_string(record).map_err(unavailable)?;
    let q = subscription_write(tenant, expected, &json, actor);
    written(graph, q, "PlatformSubscription", "tenant_id", tenant).await
}

/// The tenant's subscription entries, newest first, at most 50.
pub async fn audit(graph: &Graph, tenant: &str) -> Result<Vec<Value>> {
    let q = query(
        "MATCH (a:PlatformBillingAudit {tenant_id:$tenant}) \
         RETURN a.id AS id, a.action AS action, a.target_id AS target, a.before AS before, a.after AS after, \
                a.actor AS actor, a.reason AS reason, a.at AS at ORDER BY a.at DESC, a.id LIMIT 50",
    )
    .param("tenant", tenant);
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    let mut out = Vec::new();
    let json_of = |row: &Row, k: &str| -> Value {
        row.get::<String>(k)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null)
    };
    while let Some(row) = rows.next().await.map_err(unavailable)? {
        out.push(json!({
            "id": row.get::<String>("id"),
            "tenantId": tenant,
            "action": row.get::<String>("action"),
            "targetId": row.get::<String>("target"),
            "before": json_of(&row, "before"),
            "after": json_of(&row, "after"),
            "actor": row.get::<String>("actor"),
            "reason": row.get::<String>("reason"),
            "at": row.get::<String>("at"),
        }));
    }
    Ok(out)
}
