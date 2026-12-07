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
    let invoice = format!("/invoices/PINV-{}", uuid::Uuid::new_v4());
    for path in [
        "/plans",
        "/subscriptions",
        "/subscriptions/TENANT-001",
        "/subscriptions/TENANT-001/audit",
        "/seller",
        "/subscriptions/TENANT-001/invoices",
        invoice.as_str(),
        &format!("{invoice}/pdf"),
        "/export?from=2027-01-01&to=2027-01-31",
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

/// ADR 0034 §6 isolation guard: tenant credentials never open a platform route, and no module outside
/// `platform_billing` names a `Platform*` label, so no tenant-staff or Parent route can read TWSI's billing records.
#[tokio::test]
async fn tenant_credentials_never_open_platform_billing() {
    let base = serve(AppState {
        platform_billing_token: Some(TOKEN.into()),
        shop_internal_token: Some("shop-internal-token-0123456789-abcdef".into()),
        ..state()
    })
    .await;
    // A staff session signed with the service's own secret: valid for tenant routes, never for platform ones.
    let staff = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": "staff-1", "roles": ["owner"], "tenantId": "TENANT-001", "exp": 4_102_444_800i64}),
        &jsonwebtoken::EncodingKey::from_secret(b"s"),
    )
    .unwrap();
    for (name, value) in [
        ("authorization", format!("Bearer {staff}")),
        (
            "x-internal-token",
            "shop-internal-token-0123456789-abcdef".into(),
        ),
    ] {
        let res = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/payments/platform/billing/subscriptions"
            ))
            .header(name, value)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 401, "{name}");
    }

    fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![];
    sources(&root, &mut files);
    let own = root.join("platform_billing");
    let offenders: Vec<_> = files
        .iter()
        .filter(|p| !p.starts_with(&own))
        .filter(|p| std::fs::read_to_string(p).unwrap().contains(":Platform"))
        .collect();
    assert!(
        offenders.is_empty(),
        "Platform* labels outside platform_billing: {offenders:?}"
    );
}

/// A notification-services stand-in that records every email request.
async fn notifications() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::{routing::post, Json, Router};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let keep = seen.clone();
    let app = Router::new().route(
        "/api/email/v1/send",
        post(move |Json(v): Json<Value>| {
            let keep = keep.clone();
            async move {
                keep.lock().unwrap().push(v);
                Json(json!({"status": "SENT"}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

/// B2 on a disposable graph: seller, IDR and CAD invoices with gap-free numbers, idempotent issue, payments,
/// a credit note, void, email through the allow-list, the PDF, the CSV and the receivables of the tenants list.
#[tokio::test]
#[ignore = "requires disposable ADMISSIONS_TEST_NEO4J_URI"]
async fn invoices_are_numbered_paid_credited_voided_emailed_and_exported() {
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
    let (mail, sent) = notifications().await;
    let base = serve(AppState {
        platform_billing_token: Some(TOKEN.into()),
        graph: Some(g.clone()),
        notification_service_url: mail,
        notification_recipient_allowlist: Some("ops@twsi.example".into()),
        ..state()
    })
    .await;
    let k = uuid::Uuid::new_v4().simple().to_string()[..8].to_uppercase();
    let (x, y, plan) = (
        format!("TENANT-X{k}"),
        format!("TENANT-Y{k}"),
        format!("core-{}", k.to_lowercase()),
    );
    let (inv_prefix, cn_prefix) = (format!("T{k}/INV"), format!("T{k}/CN"));
    let op = Some("operator@twsi.example");
    let call = |method: &'static str, path: String, body: Option<Value>| {
        let base = base.clone();
        async move { send(&base, method, &path, Some(TOKEN), op, body).await }
    };
    let code = |r: &(u16, Value)| (r.0, r.1["error"]["code"].as_str().unwrap_or("").to_owned());

    // Seller: issuing before it exists is refused; then TWSI enters its details.
    let seller_version = call("GET", "/seller".into(), None).await.1["data"]["version"]
        .as_i64()
        .unwrap_or(0);
    let seller = json!({"expectedVersion": seller_version, "legalName": "PT Contoh Penjual", "addressLines": ["Jakarta"],
        "taxId": "01.234.567.8-901.000", "invoicePrefix": inv_prefix, "creditNotePrefix": cn_prefix,
        "paymentInstructions": [{"currency": "IDR", "lines": ["Bank Contoh 123"]},
                                {"currency": "CAD", "lines": ["Wire to 456, SWIFT CONTOH"]}]});
    let r = call("PUT", "/seller".into(), Some(seller)).await;
    assert_eq!(r.0, 200, "{}", r.1);

    let plan_body = json!({"expectedVersion": 0, "name": "Core", "modules": ["admissions"], "pricingBasis": "per_student",
        "billingPeriod": "annual", "prices": [{"currency": "IDR", "perStudent": 15_000_000, "perSchool": 200_000_000},
                                              {"currency": "CAD", "perStudent": 12_000, "perSchool": null}], "active": true});
    assert_eq!(
        call("PUT", format!("/plans/{plan}"), Some(plan_body))
            .await
            .0,
        200
    );
    let sub = |currency: &str, emails: Value| {
        json!({"expectedVersion": 0, "kind": "billed", "planId": plan, "addOns": [],
        "currency": currency, "committedStudents": 100, "termStart": "2027-01-01", "termEnd": "2027-12-31",
        "trialEndsAt": null, "status": "active", "billingProfile": {"legalName": "Yayasan, \"Contoh\"",
        "addressLines": [], "taxId": null, "emails": emails}})
    };
    assert_eq!(
        call(
            "PUT",
            format!("/subscriptions/{x}"),
            Some(sub("IDR", json!(["finance@x.example"])))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        call(
            "PUT",
            format!("/subscriptions/{y}"),
            Some(sub("CAD", json!(["finance@y.example", "ops@twsi.example"])))
        )
        .await
        .0,
        200
    );

    let today = super::invoice::today();
    let due = (today + chrono::Days::new(30))
        .format("%Y-%m-%d")
        .to_string();
    let input = |key: Option<String>| {
        let mut v = json!({"subscriptionVersion": 1, "periodStart": "2027-01-01", "periodEnd": "2027-12-31",
            "dueDate": due, "countedStudents": 120, "studentsOverride": null,
            "tax": {"code": "PPN", "rateBasisPoints": 1100}, "extraLines": []});
        if let Some(k) = key {
            v["issueKey"] = k.into();
        }
        v
    };
    assert_eq!(
        code(
            &call(
                "POST",
                "/subscriptions/TENANT-001/invoice-draft".into(),
                Some(input(None))
            )
            .await
        ),
        (409, "NOT_BILLED".into())
    );
    let (status, draft) = call(
        "POST",
        format!("/subscriptions/{x}/invoice-draft"),
        Some(input(None)),
    )
    .await;
    assert_eq!(status, 200, "{draft}");
    assert_eq!(
        (
            draft["data"]["status"].as_str(),
            draft["data"]["number"].as_str(),
            draft["data"]["students"]["used"].as_i64()
        ),
        (Some("draft"), None, Some(120))
    );
    let mut stale = input(Some(format!("key-{k}-stale")));
    stale["subscriptionVersion"] = json!(7);
    assert_eq!(
        code(&call("POST", format!("/subscriptions/{x}/invoices"), Some(stale)).await),
        (409, "VERSION_CONFLICT".into())
    );

    // Issue: gap-free numbers per prefix and year; the same key twice answers the same invoice.
    let year = today.format("%Y");
    let key = format!("key-{k}-one");
    let (status, first) = call(
        "POST",
        format!("/subscriptions/{x}/invoices"),
        Some(input(Some(key.clone()))),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    let first = first["data"].clone();
    assert_eq!(first["number"], format!("{inv_prefix}/{year}/000001"));
    assert_eq!(first["total"], draft["data"]["total"]);
    let again = call(
        "POST",
        format!("/subscriptions/{x}/invoices"),
        Some(input(Some(key))),
    )
    .await
    .1;
    assert_eq!(again["data"]["id"], first["id"], "idempotent issue");

    // A second invoice for the same period is refused unless the operator gives a reason, which is audited.
    let (status, refused) = call(
        "POST",
        format!("/subscriptions/{x}/invoices"),
        Some(input(Some(format!("key-{k}-two")))),
    )
    .await;
    assert_eq!(
        (status, &refused["error"]["code"], &refused["error"]["invoices"]),
        (409, &json!("PERIOD_ALREADY_INVOICED"), &json!([first["number"]]))
    );
    let mut too_short = input(Some(format!("key-{k}-two")));
    too_short["duplicatePeriodReason"] = json!("again");
    assert_eq!(
        call("POST", format!("/subscriptions/{x}/invoices"), Some(too_short))
            .await
            .0,
        400
    );
    let mut deliberate = input(Some(format!("key-{k}-two")));
    deliberate["duplicatePeriodReason"] = json!("Supplement for the second campus");
    let second = call(
        "POST",
        format!("/subscriptions/{x}/invoices"),
        Some(deliberate),
    )
    .await
    .1["data"]
        .clone();
    assert_eq!(second["number"], format!("{inv_prefix}/{year}/000002"));
    let list = call("GET", format!("/subscriptions/{x}/invoices"), None)
        .await
        .1;
    assert_eq!(list["data"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(list["data"]["nextCursor"], Value::Null);

    // Payments (multipart): too much, a proof without storage, then a part payment.
    let id = first["id"].as_str().unwrap().to_owned();
    let pay = |version: i64, amount: i64, file: bool| {
        let base = base.clone();
        let id = id.clone();
        let today = today.format("%Y-%m-%d").to_string();
        async move {
            // multipart/form-data by hand (reqwest's multipart feature is not enabled in this service).
            let b = "b2-boundary-7f3c";
            let mut body = Vec::new();
            for (k, v) in [
                ("expectedVersion", version.to_string()),
                ("paidOn", today),
                ("amount", amount.to_string()),
                ("bankReference", "BCA 0001".into()),
            ] {
                body.extend(
                    format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                        .bytes(),
                );
            }
            if file {
                body.extend(format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"proof.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.4\n\r\n").bytes());
            }
            body.extend(format!("--{b}--\r\n").bytes());
            let res = reqwest::Client::new()
                .post(format!(
                    "{base}/api/v1/payments/platform/billing/invoices/{id}/payments"
                ))
                .header("x-internal-token", TOKEN)
                .header("x-platform-actor", "operator@twsi.example")
                .header("content-type", format!("multipart/form-data; boundary={b}"))
                .body(body)
                .send()
                .await
                .unwrap();
            (
                res.status().as_u16(),
                res.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let total = first["total"].as_i64().unwrap();
    assert_eq!(
        code(&pay(1, total + 1, false).await),
        (409, "AMOUNT_EXCEEDS_BALANCE".into())
    );
    assert_eq!(
        code(&pay(1, 100, true).await),
        (503, "PROOF_STORAGE_UNAVAILABLE".into())
    );
    let (status, paid) = pay(1, total - 1_000_000, false).await;
    assert_eq!(status, 200, "{paid}");
    assert_eq!(
        (
            paid["data"]["invoice"]["status"].as_str(),
            paid["data"]["invoice"]["balance"].as_i64(),
            paid["data"]["payments"][0]["amount"].as_i64()
        ),
        (
            Some("partially_paid"),
            Some(1_000_000),
            Some(total - 1_000_000)
        )
    );
    assert_eq!(
        code(&pay(1, 1, false).await),
        (409, "VERSION_CONFLICT".into())
    );

    // The rest as a credit note: paid with a numbered credit note; void refused once money moved.
    let r = call("POST", format!("/invoices/{id}/credit-notes"), Some(json!({"expectedVersion": 2, "amount": 1_000_000, "reason": "Goodwill discount agreed"}))).await;
    assert_eq!(r.0, 200, "{}", r.1);
    assert_eq!(r.1["data"]["invoice"]["status"], "paid");
    assert_eq!(
        r.1["data"]["creditNotes"][0]["number"],
        format!("{cn_prefix}/{year}/000001")
    );
    assert_eq!(
        code(
            &call(
                "POST",
                format!("/invoices/{id}/void"),
                Some(json!({"expectedVersion": 3, "reason": "Issued by mistake"}))
            )
            .await
        ),
        (409, "INVOICE_HAS_PAYMENTS".into())
    );
    let second_id = second["id"].as_str().unwrap();
    let r = call(
        "POST",
        format!("/invoices/{second_id}/void"),
        Some(json!({"expectedVersion": 1, "reason": "Issued by mistake"})),
    )
    .await;
    assert_eq!(
        (r.0, r.1["data"]["invoice"]["status"].as_str()),
        (200, Some("void"))
    );
    assert_eq!(
        code(
            &call(
                "POST",
                format!("/invoices/{second_id}/credit-notes"),
                Some(json!({"expectedVersion": 2, "amount": 1, "reason": "after the void"}))
            )
            .await
        ),
        (409, "INVOICE_VOID".into())
    );

    // CAD: issued, emailed through the allow-list with the PDF, still open in the tenants list.
    let mut cad = input(Some(format!("key-{k}-cad")));
    cad["tax"] = Value::Null;
    let cad = call("POST", format!("/subscriptions/{y}/invoices"), Some(cad))
        .await
        .1["data"]
        .clone();
    assert_eq!(
        (cad["currency"].as_str(), cad["total"].as_i64()),
        (Some("CAD"), Some(120 * 12_000))
    );
    assert_eq!(
        cad["number"],
        format!("{inv_prefix}/{year}/000003"),
        "one sequence per prefix and year"
    );
    let cad_id = cad["id"].as_str().unwrap();
    let r = call(
        "POST",
        format!("/invoices/{cad_id}/email"),
        Some(json!({"expectedVersion": 1})),
    )
    .await;
    assert_eq!(r.0, 200, "{}", r.1);
    assert_eq!(
        (&r.1["data"]["sentTo"], &r.1["data"]["skipped"]),
        (&json!(["ops@twsi.example"]), &json!(["finance@y.example"]))
    );
    let mail = sent.lock().unwrap().clone();
    assert_eq!(mail.len(), 1);
    assert_eq!(
        (mail[0]["tenantId"].as_str(), mail[0]["email"].as_str()),
        (Some("TENANT-001"), Some("ops@twsi.example"))
    );
    let pdf = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        mail[0]["attachments"][0]["contentBase64"].as_str().unwrap(),
    )
    .unwrap();
    assert!(pdf.starts_with(b"%PDF-"));
    assert_eq!(
        code(
            &call(
                "POST",
                format!("/invoices/{id}/email"),
                Some(json!({"expectedVersion": 3}))
            )
            .await
        ),
        (409, "NO_ALLOWED_RECIPIENT".into()),
        "X's only contact is not on the staging allow-list"
    );
    let subs = call("GET", "/subscriptions".into(), None).await.1;
    let y_row = subs["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["tenantId"] == y.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        y_row["receivables"],
        json!([{"currency": "CAD", "balance": 120 * 12_000, "openInvoices": 1, "oldestDueDate": due}])
    );
    let x_row = subs["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["tenantId"] == x.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        x_row["receivables"],
        json!([]),
        "paid and void invoices are not open"
    );

    // PDF and CSV.
    let res = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/payments/platform/billing/invoices/{id}/pdf"
        ))
        .header("x-internal-token", TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()["content-type"], "application/pdf");
    assert!(res.bytes().await.unwrap().starts_with(b"%PDF-"));
    let day = today.format("%Y-%m-%d");
    let csv = reqwest::Client::new()
        .get(format!(
            "{base}/api/v1/payments/platform/billing/export?from={day}&to={day}"
        ))
        .header("x-internal-token", TOKEN)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let ours: Vec<&str> = csv.lines().filter(|l| l.contains(&k)).collect();
    let kinds = |kind: &str| {
        ours.iter()
            .filter(|l| l.split(',').nth(1) == Some(kind))
            .count()
    };
    assert_eq!(
        (
            kinds("invoice"),
            kinds("payment"),
            kinds("credit_note"),
            kinds("void")
        ),
        (3, 1, 1, 1),
        "{csv}"
    );
    assert!(
        csv.contains("\"Yayasan, \"\"Contoh\"\"\""),
        "quoted buyer name"
    );

    // Audit for X: every money step with its operator, the void with its reason.
    let audit = call("GET", format!("/subscriptions/{x}/audit"), None)
        .await
        .1;
    let actions: Vec<&str> = audit["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["action"].as_str().unwrap())
        .collect();
    for a in [
        "invoice.issued",
        "payment.recorded",
        "credit_note.issued",
        "invoice.voided",
    ] {
        assert!(actions.contains(&a), "{a} in {actions:?}");
    }
    let voided = audit["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["action"] == "invoice.voided")
        .unwrap();
    assert_eq!(voided["reason"], "Issued by mistake");
    let allowed = audit["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["action"] == "invoice.same_period_allowed")
        .unwrap();
    assert_eq!(
        (&allowed["reason"], &allowed["targetId"], &allowed["after"]),
        (
            &json!("Supplement for the second campus"),
            &second["id"],
            &json!({"existing": [first["number"]]})
        )
    );

    g.run(
        query(
            "MATCH (n) WHERE (n:PlatformInvoice OR n:PlatformPayment OR n:PlatformCreditNote OR n:PlatformSubscription \
               OR n:PlatformBillingAudit) AND n.tenant_id IN $tenants DETACH DELETE n",
        )
        .param("tenants", vec![x.clone(), y.clone()]),
    )
    .await
    .unwrap();
    g.run(
        query("MATCH (n) WHERE (n:PlatformPlan AND n.plan_id=$plan) OR (n:PlatformNumberSequence AND n.key STARTS WITH $p) DETACH DELETE n")
            .param("plan", plan.clone())
            .param("p", format!("T{k}/")),
    )
    .await
    .unwrap();
}
