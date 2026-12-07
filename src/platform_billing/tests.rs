//! ADR 0034 B1 over real HTTP through the service's own router.
use crate::module_guard_tests::state;
use crate::AppState;
use neo4rs::{query, Graph};
use serde_json::{json, Value};

const TOKEN: &str = "platform-billing-token-for-tests-0123456789";

async fn serve(s: AppState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, crate::app(s)).await.unwrap() });
    base
}
async fn send(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    actor: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let mut r = reqwest::Client::new()
        .request(
            method.parse().unwrap(),
            format!("{base}/api/v1/payments/platform/billing{path}"),
        )
        // A tenant whose modules are all off: the platform routes never ask the module guard.
        .header("x-forwarded-host", "nomod.example.test");
    if let Some(t) = token {
        r = r.header("x-internal-token", t);
    }
    if let Some(a) = actor {
        r = r.header("x-platform-actor", a);
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    let res = r.send().await.unwrap();
    (
        res.status().as_u16(),
        res.json().await.unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn only_the_platform_token_opens_the_routes() {
    let unset = serve(state()).await;
    assert_eq!(
        send(&unset, "GET", "/plans", Some(TOKEN), None, None)
            .await
            .0,
        503,
        "no token configured: closed"
    );
    let base = serve(AppState {
        platform_billing_token: Some(TOKEN.into()),
        ..state()
    })
    .await;
    for path in [
        "/plans",
        "/subscriptions",
        "/subscriptions/TENANT-001",
        "/subscriptions/TENANT-001/audit",
    ] {
        assert_eq!(
            send(&base, "GET", path, None, None, None).await.0,
            401,
            "{path} without a token"
        );
        assert_eq!(
            send(
                &base,
                "GET",
                path,
                Some("wrong-token-wrong-token-wrong-token"),
                None,
                None
            )
            .await
            .0,
            401
        );
        // Past the token, the graph is missing here: 503, never module_disabled.
        assert_eq!(
            send(&base, "GET", path, Some(TOKEN), None, None).await.0,
            503,
            "{path}"
        );
    }
    let plan = json!({"expectedVersion": 0, "name": "Core", "modules": ["admissions"], "pricingBasis": "per_school",
                      "billingPeriod": "annual", "prices": [{"currency": "IDR", "perStudent": null, "perSchool": 100}],
                      "active": true});
    let (status, body) = send(
        &base,
        "PUT",
        "/plans/core",
        Some(TOKEN),
        None,
        Some(plan.clone()),
    )
    .await;
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (400, Some("INVALID_INPUT")),
        "a write names its operator"
    );
    assert_eq!(
        send(
            &base,
            "PUT",
            "/plans/Core!",
            Some(TOKEN),
            Some("op@twsi.school"),
            Some(plan)
        )
        .await
        .0,
        400
    );
    assert_eq!(
        send(
            &base,
            "GET",
            "/subscriptions/bad%20id",
            Some(TOKEN),
            None,
            None
        )
        .await
        .0,
        400
    );
}

/// Plans and subscriptions on a disposable graph: versions, plan checks, the audit per tenant and the TENANT-001
/// internal record.
#[tokio::test]
#[ignore = "requires disposable ADMISSIONS_TEST_NEO4J_URI"]
async fn plans_and_subscriptions_keep_versions_checks_and_audit() {
    let env = |k: &str| std::env::var(k).unwrap();
    let g = std::sync::Arc::new(
        Graph::new(
            env("ADMISSIONS_TEST_NEO4J_URI").as_str(),
            env("ADMISSIONS_TEST_NEO4J_USER").as_str(),
            env("ADMISSIONS_TEST_NEO4J_PASSWORD").as_str(),
        )
        .await
        .unwrap(),
    );
    super::repository::init(&g).await.unwrap();
    let base = serve(AppState {
        platform_billing_token: Some(TOKEN.into()),
        graph: Some(g.clone()),
        ..state()
    })
    .await;
    let k = uuid::Uuid::new_v4().simple().to_string()[..10].to_owned();
    let (plan, other) = (format!("core-{k}"), format!("old-{k}"));
    let (x, y) = (
        format!("TENANT-X{}", k.to_uppercase()),
        format!("TENANT-Y{}", k.to_uppercase()),
    );
    let op = Some("operator@twsi.school");
    let put = |path: String, body: Value| {
        let base = base.clone();
        async move { send(&base, "PUT", &path, Some(TOKEN), op, Some(body)).await }
    };
    let plan_body = |version: i64, active: bool| {
        json!({"expectedVersion": version, "name": "Core", "modules": ["shop", "admissions"],
               "pricingBasis": "per_student", "billingPeriod": "annual",
               "prices": [{"currency": "IDR", "perStudent": 100000, "perSchool": null},
                          {"currency": "CAD", "perStudent": 1000, "perSchool": 50000}], "active": active})
    };

    // TENANT-001: internal, every module; a second init changes nothing.
    let internal = send(
        &base,
        "GET",
        "/subscriptions/TENANT-001",
        Some(TOKEN),
        None,
        None,
    )
    .await
    .1;
    assert_eq!(
        (
            internal["data"]["kind"].as_str(),
            &internal["data"]["effectiveModules"]
        ),
        (Some("internal"), &json!([]))
    );
    super::repository::init(&g).await.unwrap();
    let again = send(
        &base,
        "GET",
        "/subscriptions/TENANT-001",
        Some(TOKEN),
        None,
        None,
    )
    .await
    .1;
    assert_eq!(again["data"]["version"], internal["data"]["version"]);

    // Plans: create, a stale write is refused with the stored version, an update moves it on.
    let (status, created) = put(format!("/plans/{plan}"), plan_body(0, true)).await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(
        (
            created["data"]["version"].as_i64(),
            &created["data"]["modules"]
        ),
        (Some(1), &json!(["admissions", "shop"]))
    );
    let (status, stale) = put(format!("/plans/{plan}"), plan_body(0, true)).await;
    assert_eq!(
        (
            status,
            stale["error"]["code"].as_str(),
            stale["error"]["version"].as_i64()
        ),
        (409, Some("VERSION_CONFLICT"), Some(1))
    );
    assert_eq!(
        put(format!("/plans/{other}"), plan_body(0, true)).await.0,
        200
    );

    // Subscriptions: plan and currency checks, then a billed subscription with an add-on.
    let sub = |version: i64, plan_id: &str, currency: &str, add_ons: Value| {
        json!({"expectedVersion": version, "kind": "billed", "planId": plan_id, "addOns": add_ons, "currency": currency,
               "committedStudents": 250, "termStart": "2027-01-01", "termEnd": "2027-12-31", "trialEndsAt": null,
               "status": "active", "billingProfile": {"legalName": "Yayasan Contoh", "addressLines": ["Jakarta"],
               "taxId": null, "emails": ["finance@contoh.example"]}})
    };
    let code = |r: (u16, Value)| (r.0, r.1["error"]["code"].as_str().unwrap_or("").to_owned());
    assert_eq!(
        code(
            put(
                format!("/subscriptions/{x}"),
                sub(0, &format!("none-{k}"), "IDR", json!([]))
            )
            .await
        ),
        (404, "PLAN_NOT_FOUND".into())
    );
    assert_eq!(
        code(
            put(
                format!("/subscriptions/{x}"),
                sub(0, &plan, "USD", json!([]))
            )
            .await
        ),
        (409, "CURRENCY_NOT_PRICED".into())
    );
    assert_eq!(
        code(
            put(
                format!("/subscriptions/{x}"),
                sub(0, &plan, "IDR", json!(["shop"]))
            )
            .await
        ),
        (400, "INVALID_INPUT".into()),
        "a plan module is no add-on"
    );
    let (status, saved) = put(
        format!("/subscriptions/{x}"),
        sub(0, &plan, "IDR", json!(["learning"])),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(
        saved["data"]["effectiveModules"],
        json!(["admissions", "learning", "shop"])
    );
    assert_eq!(
        (
            saved["data"]["version"].as_i64(),
            saved["data"]["updatedBy"].as_str()
        ),
        (Some(1), op)
    );

    // An inactive plan: kept by the tenant already on it, refused to a tenant that newly chooses it.
    assert_eq!(
        put(format!("/plans/{plan}"), plan_body(1, false)).await.0,
        200
    );
    assert_eq!(
        code(
            put(
                format!("/subscriptions/{y}"),
                sub(0, &plan, "CAD", json!([]))
            )
            .await
        ),
        (409, "PLAN_INACTIVE".into())
    );
    assert_eq!(
        put(
            format!("/subscriptions/{x}"),
            sub(1, &plan, "IDR", json!([]))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        put(
            format!("/subscriptions/{y}"),
            sub(0, &other, "CAD", json!([]))
        )
        .await
        .0,
        200
    );

    // Audit: X's two entries newest first with operator and before/after; Y sees only its own.
    let audit = send(
        &base,
        "GET",
        &format!("/subscriptions/{x}/audit"),
        Some(TOKEN),
        None,
        None,
    )
    .await
    .1;
    let items = audit["data"]["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i["action"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["subscription.updated", "subscription.created"]
    );
    assert_eq!(items[0]["before"]["addOns"], json!(["learning"]));
    assert_eq!(items[0]["actor"], "operator@twsi.school");
    let y_audit = send(
        &base,
        "GET",
        &format!("/subscriptions/{y}/audit"),
        Some(TOKEN),
        None,
        None,
    )
    .await
    .1;
    assert!(y_audit["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["tenantId"] == y.as_str()));
    let list = send(&base, "GET", "/subscriptions", Some(TOKEN), None, None)
        .await
        .1;
    let ids: Vec<&str> = list["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["tenantId"].as_str())
        .collect();
    assert!(ids.contains(&x.as_str()) && ids.contains(&y.as_str()) && ids.contains(&"TENANT-001"));

    g.run(
        query(
            "MATCH (n) WHERE (n:PlatformPlan AND n.plan_id IN $plans) OR (n:PlatformSubscription AND n.tenant_id IN $tenants) \
             OR (n:PlatformBillingAudit AND (n.target_id IN $plans OR n.tenant_id IN $tenants)) DETACH DELETE n",
        )
        .param("plans", vec![plan.clone(), other.clone()])
        .param("tenants", vec![x.clone(), y.clone()]),
    )
    .await
    .unwrap();
}
