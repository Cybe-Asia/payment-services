//! ADR 0029 Decision 11 (T8): a caller of tenant A gets 403/404 on every
//! tenant-B id it can name, in reads and writes. Opt-in real HTTP + Neo4j; it
//! creates only UUID-scoped synthetic records. Tenant A is `TENANT-001` (where
//! unscoped legacy staff live); tenant B is a fresh id from the test registry.
//! ADR 0030: tenant-wide staff of tenant B work in tenant B from Admin's shared
//! host (registered to TENANT-001, `parent.a.test` here) and never see tenant A.
use crate::AppState;
use neo4rs::{query, Graph};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
#[ignore = "requires disposable ADMISSIONS_TEST_NEO4J_URI"]
async fn tenant_a_callers_cannot_name_tenant_b_records() {
    let env = |k: &str| std::env::var(k).unwrap();
    let graph = Arc::new(
        Graph::new(
            env("ADMISSIONS_TEST_NEO4J_URI").as_str(),
            env("ADMISSIONS_TEST_NEO4J_USER").as_str(),
            env("ADMISSIONS_TEST_NEO4J_PASSWORD").as_str(),
        )
        .await
        .unwrap(),
    );
    let k = uuid::Uuid::new_v4().simple().to_string();
    let a = crate::utils::tenancy::LEGACY_TENANT_ID;
    let b = format!("tenant-b-{k}");
    let id = |p: &str| format!("{p}-{k}");
    graph.run(query("
        CREATE (pa:User {id:$parent_a,email:'parent-a@example.test',qa_key:$k})-[:HAS_APPLICATION]->(la:Lead {lead_id:$lead_a,tenant_id:$a,email:'parent-a@example.test',qa_key:$k})
        CREATE (la)-[:MADE_PAYMENT]->(:Payment {payment_id:$pay_a,tenant_id:$a,lead_id:$lead_a,payment_type:'application_fee',payment_method:'manual_transfer',status:'pending_review',amount:100,currency:'IDR',created_at:datetime(),qa_key:$k})
        CREATE (:User {id:$owner_b,email:'owner-b@example.test',qa_key:$k})-[:STAFF_MEMBER]->(:StaffMember {id:$owner_b,membershipStatus:'ACTIVE',roles:['owner'],tenantIds:[$b],schoolIds:[],teamIds:[],qa_key:$k})
        CREATE (:User {id:$finance_b,email:'finance-b@example.test',qa_key:$k})-[:STAFF_MEMBER]->(:StaffMember {id:$finance_b,membershipStatus:'ACTIVE',roles:['finance_approver'],tenantIds:[$b],schoolIds:[],teamIds:[],qa_key:$k})
        CREATE (:User {id:$school_staff_b,email:'school-b@example.test',qa_key:$k})-[:STAFF_MEMBER]->(:StaffMember {id:$school_staff_b,membershipStatus:'ACTIVE',roles:['owner'],tenantIds:[$b],schoolIds:[$school_b],teamIds:[],qa_key:$k})
        CREATE (sa:User {id:$staff_a,email:'owner-a@example.test',qa_key:$k})-[:STAFF_MEMBER]->(:StaffMember {id:$staff_a,membershipStatus:'ACTIVE',roles:['owner'],tenantIds:[],schoolIds:[],teamIds:[],qa_key:$k})
        CREATE (lb:Lead {lead_id:$lead_b,tenant_id:$b,email:'parent-b@example.test',target_school_preference:$school_b,qa_key:$k})-[:HAS_STUDENT]->(st:Student {studentId:$student_b,qa_key:$k})
        CREATE (st)-[:HAS_OFFER]->(:Offer {offer_id:$offer_b,tenant_id:$b,status:'accepted',target_school_id:$school_b,qa_key:$k})
        CREATE (lb)-[:MADE_PAYMENT]->(:Payment {payment_id:$pay_b,tenant_id:$b,lead_id:$lead_b,payment_type:'application_fee',payment_method:'manual_transfer',status:'pending_review',amount:100,currency:'IDR',created_at:datetime(),qa_key:$k})
        CREATE (:School {school_id:$school_b,school_code:$code_b,tenant_id:$b,qa_key:$k})-[:HAS_FEE_STRUCTURE]->(:FeeStructure {fee_structure_id:$fee_b,tenant_id:$b,school_id:$school_b,payment_type:'application_fee',status:'active',amount:100,currency:'IDR',effective_from:datetime(),qa_key:$k})
        CREATE (st)-[:ENROLLED_AS]->(:EnrolledStudent {student_id:$enrolled_b,tenant_id:$b,school_id:$school_b,qa_key:$k})
        CREATE (:ShopLedgerEntry {id:$entry_b,key:$entry_b,tenant_id:$b,enrolled_student_id:$enrolled_b,kind:'purchase',amount:-1,qa_key:$k})")
        .param("k", k.clone()).param("a", a).param("b", b.clone())
        .param("parent_a", id("parent-a")).param("staff_a", id("staff-a")).param("lead_a", id("LEAD-a"))
        .param("pay_a", id("PAY-a")).param("owner_b", id("owner-b")).param("finance_b", id("finance-b")).param("school_staff_b", id("school-b"))
        .param("lead_b", id("LEAD-b")).param("student_b", id("STU-b")).param("offer_b", id("OFR-b"))
        .param("pay_b", id("PAY-b")).param("school_b", id("SCH-B").to_uppercase()).param("code_b", id("CB").to_uppercase())
        .param("enrolled_b", id("se-b")).param("entry_b", id("shop-b")).param("fee_b", id("FEE-b"))).await.unwrap();

    let secret = uuid::Uuid::new_v4().to_string();
    let token = |sub: &str| {
        jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &json!({"sub":sub,"exp":chrono::Utc::now().timestamp()+600}),
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    };
    let (parent, staff) = (token(&id("parent-a")), token(&id("staff-a")));
    let state = AppState {
        graph: Some(graph.clone()),
        xendit: crate::clients::xendit::XenditClient::new("http://127.0.0.1:1", "", "", ""),
        doku: crate::clients::doku::DokuClient::new("http://127.0.0.1:1", "", None, "", "", vec![]),
        doku_client_id: String::new(),
        doku_secret_key: None,
        legacy_parent_payments_enabled: true,
        http_client: reqwest::Client::new(),
        xendit_webhook_token: String::new(),
        default_currency: "IDR".into(),
        default_due_hours: 24,
        jwt_secret: secret.clone(),
        notification_service_url: "http://127.0.0.1:1".into(),
        notification_internal_token: None,
        shop_internal_token: Some("shop-internal-token-for-isolation-test".into()),
        platform_billing_token: None,
        notification_recipient_allowlist: None,
        frontend_url: "http://127.0.0.1".into(),
        minio: None,
        invoice_email_enabled: false,
        school_billing_return_url: None,
        payment_settings_seed:
            crate::repositories::payment_settings_repository::PaymentSettingsSeed {
                tenant_id: a.into(),
                bank_name: String::new(),
                bank_account_name: String::new(),
                bank_account_number: String::new(),
                instructions: String::new(),
            },
    };
    // The production router: module guards included (every tenant here has every module).
    let app = crate::app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1/payments", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let (pay_b, lead_b, offer_b) = (id("PAY-b"), id("LEAD-b"), id("OFR-b"));
    let code_b = id("CB").to_uppercase();

    // Positive control: tenant A's own staff and parent reach their tenant.
    let own = http
        .get(format!("{base}/admin/reviews"))
        .bearer_auth(&staff)
        .send()
        .await
        .unwrap();
    assert_eq!(own.status(), 200, "staff A reads its own review queue");
    let own = http
        .get(format!("{base}/preview?admissionId={}", id("LEAD-a")))
        .bearer_auth(&parent)
        .send()
        .await
        .unwrap();
    assert_ne!(own.status(), 403, "parent A is admitted to its own lead");

    let refused = |label: &str, status: reqwest::StatusCode| {
        assert!(
            status == 403 || status == 404,
            "{label}: tenant A caller got {status} on a tenant-B id"
        );
    };
    // Parent of tenant A.
    for (label, req) in [
        ("payment read", http.get(format!("{base}/{pay_b}"))),
        (
            "invoice pdf",
            http.get(format!("{base}/{pay_b}/invoice.pdf")),
        ),
        (
            "receipt pdf",
            http.get(format!("{base}/{pay_b}/receipt.pdf")),
        ),
        (
            "preview",
            http.get(format!("{base}/preview?admissionId={lead_b}")),
        ),
        (
            "offer methods",
            http.get(format!("{base}/offers/{offer_b}/methods")),
        ),
        (
            "offer manual methods",
            http.get(format!("{base}/offers/{offer_b}/manual/methods")),
        ),
        (
            "offer manual payment",
            http.post(format!("{base}/offers/{offer_b}/manual"))
                .json(&json!({})),
        ),
        (
            "manual payment",
            http.post(format!("{base}/manual"))
                .json(&json!({"admissionId":lead_b,"paymentType":"application_fee"})),
        ),
        (
            "invoice",
            http.post(format!("{base}/invoice"))
                .json(&json!({"admissionId":lead_b,"paymentType":"application_fee"})),
        ),
    ] {
        refused(
            &format!("parent {label}"),
            req.bearer_auth(&parent).send().await.unwrap().status(),
        );
    }
    // Unscoped (legacy) Owner of tenant A.
    for (label, req) in [
        ("review detail", http.get(format!("{base}/admin/reviews/{pay_b}"))),
        ("review", http.post(format!("{base}/admin/reviews/{pay_b}/review")).json(&json!({"decision":"approve"}))),
        ("doku reconcile", http.post(format!("{base}/admin/payments/{pay_b}/reconcile/doku"))),
        ("payable offers", http.get(format!("{base}/admin/leads/{lead_b}/payable-offers"))),
        ("assisted manual", http.post(format!("{base}/admin/leads/{lead_b}/manual")).json(&json!({"paymentType":"application_fee"}))),
        ("assisted offer", http.post(format!("{base}/admin/offers/{offer_b}/manual")).json(&json!({}))),
        ("fee update", http.put(format!("{base}/fees")).json(&json!({"schoolCode":code_b,"paymentType":"application_fee","amount":1,"currency":"IDR"}))),
    ] {
        refused(&format!("staff {label}"), req.bearer_auth(&staff).send().await.unwrap().status());
    }
    // Staff A on tenant B's host stays in tenant A: the host never moves a
    // member out of its home tenants (ADR 0030 `for_staff`).
    let host_b = format!("{b}.tenant.test");
    let queue = |bearer: &str, host: &str| {
        http.get(format!(
            "{base}/admin/reviews?status=pending_review&search={k}"
        ))
        .bearer_auth(bearer)
        .header("x-forwarded-host", host)
        .send()
    };
    let via_b = queue(&staff, &host_b).await.unwrap();
    assert_eq!(via_b.status(), 200, "staff A via tenant B host");
    let via_b = via_b.text().await.unwrap();
    assert!(
        via_b.contains(&id("PAY-a")) && !via_b.contains(&pay_b),
        "{via_b}"
    );

    // Tenant-wide staff of tenant B on Admin's host (registered to TENANT-001)
    // work in tenant B: queue, detail, settings, payable offers.
    let admin_host = "parent.a.test";
    let (owner_b, finance_b) = (token(&id("owner-b")), token(&id("finance-b")));
    for (label, bearer) in [("owner B", &owner_b), ("finance B", &finance_b)] {
        let own = queue(bearer, admin_host).await.unwrap();
        assert_eq!(own.status(), 200, "{label} reads tenant B's queue");
        let own = own.text().await.unwrap();
        assert!(
            own.contains(&pay_b) && !own.contains(&id("PAY-a")),
            "{label}: {own}"
        );
        let detail = http
            .get(format!("{base}/admin/reviews/{pay_b}"))
            .bearer_auth(bearer)
            .header("x-forwarded-host", admin_host)
            .send()
            .await
            .unwrap();
        assert_eq!(detail.status(), 200, "{label} opens a tenant B review");
    }
    let settings: serde_json::Value = http
        .get(format!("{base}/admin/methods"))
        .bearer_auth(&owner_b)
        .header("x-forwarded-host", admin_host)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(settings["data"]["tenantId"], b.as_str(), "owner B settings");
    // Its audit event carries tenant B, so tenant A's audit log never lists it.
    let put = http
        .put(format!("{base}/admin/methods"))
        .bearer_auth(&owner_b)
        .header("x-forwarded-host", admin_host)
        .json(&json!({
            "manualTransferEnabled": settings["data"]["manualTransferEnabled"],
            "dokuEnabled": settings["data"]["dokuEnabled"],
            "instructions": "isolation test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 200, "owner B updates its settings");
    let mut stamped = false;
    for _ in 0..20 {
        let mut rows = graph
            .execute(
                query("MATCH (e:AuditEvent {action:'payment.settings.updated', actor_email:'owner-b@example.test', tenant_id:$b}) SET e.qa_key=$k RETURN e.event_id AS id")
                    .param("b", b.clone())
                    .param("k", k.clone()),
            )
            .await
            .unwrap();
        if rows.next().await.unwrap().is_some() {
            stamped = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(stamped, "owner B's settings audit event carries tenant B");
    let offers = http
        .get(format!("{base}/admin/leads/{lead_b}/payable-offers"))
        .bearer_auth(&owner_b)
        .header("x-forwarded-host", admin_host)
        .send()
        .await
        .unwrap();
    assert_eq!(offers.status(), 200, "owner B payable offers");
    // ... and never reach tenant A's records, whichever host they call.
    let (pay_a, lead_a) = (id("PAY-a"), id("LEAD-a"));
    for host in [admin_host, host_b.as_str()] {
        for (label, req) in [
            (
                "review detail",
                http.get(format!("{base}/admin/reviews/{pay_a}")),
            ),
            (
                "review",
                http.post(format!("{base}/admin/reviews/{pay_a}/review"))
                    .json(&json!({"decision":"approve"})),
            ),
            (
                "doku reconcile",
                http.post(format!("{base}/admin/payments/{pay_a}/reconcile/doku")),
            ),
            (
                "payable offers",
                http.get(format!("{base}/admin/leads/{lead_a}/payable-offers")),
            ),
            (
                "assisted manual",
                http.post(format!("{base}/admin/leads/{lead_a}/manual"))
                    .json(&json!({"paymentType":"application_fee"})),
            ),
        ] {
            refused(
                &format!("owner B {label} via {host}"),
                req.bearer_auth(&owner_b)
                    .header("x-forwarded-host", host)
                    .send()
                    .await
                    .unwrap()
                    .status(),
            );
        }
    }
    // A school-scoped member of tenant B keeps no role (SIS capability only).
    assert_eq!(
        queue(&token(&id("school-b")), admin_host)
            .await
            .unwrap()
            .status(),
        403,
        "school-scoped staff B"
    );
    // Public fee read on tenant A's host does not see tenant B's school.
    refused(
        "public fee",
        http.get(format!("{base}/fees/{code_b}"))
            .header("x-forwarded-host", "parent.a.test")
            .send()
            .await
            .unwrap()
            .status(),
    );
    // Staff fee reads without a host (the Admin AI tool, in-cluster) follow the session; a parent bearer follows the host.
    let fee = |bearer: &str, host: Option<&str>| {
        let req = http
            .get(format!("{base}/fees/{code_b}"))
            .bearer_auth(bearer);
        match host {
            Some(host) => req.header("x-forwarded-host", host),
            None => req,
        }
        .send()
    };
    assert_eq!(
        fee(&owner_b, None).await.unwrap().status(),
        200,
        "owner B reads its fee with no host"
    );
    refused(
        "staff A fee with no host",
        fee(&staff, None).await.unwrap().status(),
    );
    assert_eq!(
        fee(&parent, Some(host_b.as_str())).await.unwrap().status(),
        200,
        "parent bearer on B's host"
    );
    // Shop service acting for tenant A.
    let shop = |r: reqwest::RequestBuilder| {
        r.header("x-internal-token", "shop-internal-token-for-isolation-test")
            .header("x-tenant-id", a)
    };
    refused(
        "shop wallet",
        shop(http.get(format!("{base}/internal/shop/wallets/{}", id("se-b"))))
            .send()
            .await
            .unwrap()
            .status(),
    );
    let movement = |tenant: &str| json!({"key":id("shop-new"),"tenantId":tenant,"schoolId":id("SCH-B").to_uppercase(),"enrolledStudentId":id("se-b"),"kind":"purchase","amount":1,"refId":"order-1","actorId":"actor-1"});
    for tenant in [b.as_str(), a] {
        refused(
            &format!("shop movement as {tenant}"),
            shop(
                http.post(format!("{base}/internal/shop/movements"))
                    .json(&movement(tenant)),
            )
            .send()
            .await
            .unwrap()
            .status(),
        );
    }
    let recorded: serde_json::Value =
        shop(http.get(format!("{base}/internal/shop/movements/{}", id("shop-b"))))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(
        recorded["data"]["recorded"], false,
        "a tenant-B ledger key reads as never recorded"
    );

    // Nothing of tenant B changed.
    let mut rows = graph
        .execute(query("MATCH (p:Payment {payment_id:$p}) OPTIONAL MATCH (n {qa_key:$k}) WHERE n:Payment OR n:ShopLedgerEntry RETURN p.status AS status, count(n) AS n").param("p", pay_b.clone()).param("k", k.clone()))
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    assert_eq!(row.get::<String>("status").unwrap(), "pending_review");
    assert_eq!(row.get::<i64>("n").unwrap(), 3);
    let mut rows = graph
        .execute(
            query("MATCH (p:Payment {payment_id:$p}) RETURN p.status AS status")
                .param("p", id("PAY-a")),
        )
        .await
        .unwrap();
    assert_eq!(
        rows.next()
            .await
            .unwrap()
            .unwrap()
            .get::<String>("status")
            .unwrap(),
        "pending_review"
    );
    // ADR 0029 Decision 15: a tenant-B parent with the email of a legacy TENANT-001 staff
    // account holds none of that account's email-keyed roles; the staff account still does.
    graph
        .run(query("CREATE (:User {id:$legacy,email:'legacy-owner@example.test',marketingRoles:['owner'],qa_key:$k}) \
                    CREATE (:User {id:$twin,email:'legacy-owner@example.test',parentEmail:'legacy-owner@example.test',tenantId:$b,role:'parent',qa_key:$k})")
            .param("legacy", id("legacy-owner")).param("twin", id("twin-b")).param("k", k.clone()).param("b", b.clone()))
        .await
        .unwrap();
    let reviews_as = |sub: String| {
        let bearer = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &json!({"sub":sub,"email":"legacy-owner@example.test","exp":chrono::Utc::now().timestamp()+600}),
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap();
        http.get(format!("{base}/admin/reviews"))
            .bearer_auth(bearer)
            .send()
    };
    assert_eq!(reviews_as(id("legacy-owner")).await.unwrap().status(), 200);
    assert_eq!(reviews_as(id("twin-b")).await.unwrap().status(), 403);

    graph
        .run(query("MATCH (n) WHERE n.qa_key=$k OR (n:PaymentSettings AND n.tenant_id=$b) DETACH DELETE n").param("k", k).param("b", b.clone()))
        .await
        .unwrap();
}

/// ADR 0035 ownership gap (2026-12-07): a Shop wallet carries its tenant and school. The same enrolled
/// student id in tenant A and tenant B: A's wallet, balance and entries never include B's rows, B moves
/// nothing through A's wallet, and the prepared backfill gives a keyless wallet the tenant of its ledger.
#[tokio::test]
#[ignore = "requires disposable ADMISSIONS_TEST_NEO4J_URI"]
async fn shop_wallets_stay_in_their_tenant() {
    use crate::shop::{post, wallet, Kind, Movement, Posting};
    let env = |k: &str| std::env::var(k).unwrap();
    let uri = env("ADMISSIONS_TEST_NEO4J_URI");
    assert!(
        uri.starts_with("bolt://127.0.0.1:"),
        "a disposable local graph only"
    );
    let graph = Arc::new(
        Graph::new(
            uri.as_str(),
            env("ADMISSIONS_TEST_NEO4J_USER").as_str(),
            env("ADMISSIONS_TEST_NEO4J_PASSWORD").as_str(),
        )
        .await
        .unwrap(),
    );
    let k = uuid::Uuid::new_v4().simple().to_string();
    let a = crate::utils::tenancy::LEGACY_TENANT_ID;
    let b = format!("tenant-b-{k}");
    let enrolled = format!("se-{k}");
    // A paid credit top-up of the same child id in each tenant, and one tenant-B purchase.
    graph
        .run(query("UNWIND [[$a,50000],[$b,70000]] AS t CREATE (:SchoolInvoice {id:$k+t[0],tenant_id:t[0],enrolled_student_id:$enrolled,status:'paid',qa_key:$k})-[:BILLED_AS]->(:SchoolBillingLine {invoice_id:$k+t[0],category:'student_credit',amount:t[1],qa_key:$k}) \
                    WITH count(*) AS made CREATE (:ShopLedgerEntry {id:$k+'-b-buy',key:$k+'-b-buy',tenant_id:$b,school_id:'SCH-B',enrolled_student_id:$enrolled,kind:'purchase',amount:-1000,ref_id:'order-b',created_at:datetime(),qa_key:$k})")
            .param("a", a).param("b", b.clone()).param("k", k.clone()).param("enrolled", enrolled.clone()))
        .await
        .unwrap();
    let ka = format!("{k}-a-buy");
    let posted = post(
        &graph,
        &Movement {
            key: &ka,
            tenant_id: a,
            school_id: "SCH-A",
            enrolled_student_id: &enrolled,
            kind: Kind::Purchase,
            amount: 3000,
            ref_id: "order-a",
            actor_id: "actor-a",
            purchase_key: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        posted,
        Posting::Done { balance: 47_000 },
        "B's top-up and purchase never count for A"
    );
    let mut rows = graph
        .execute(query("MATCH (w:ShopWallet {enrolled_student_id:$e}) RETURN w.tenant_id AS tenant,w.school_id AS school").param("e", enrolled.clone()))
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    assert_eq!(
        (
            row.get::<String>("tenant").unwrap(),
            row.get::<String>("school").unwrap()
        ),
        (a.to_string(), "SCH-A".to_string())
    );
    drop(rows);

    let (balance_a, entries_a) = wallet(&graph, a, &enrolled).await.unwrap();
    assert_eq!(
        (
            balance_a,
            entries_a
                .iter()
                .map(|e| e.ref_id.as_str())
                .collect::<Vec<_>>()
        ),
        (47_000, vec!["order-a"])
    );
    let (balance_b, entries_b) = wallet(&graph, &b, &enrolled).await.unwrap();
    assert_eq!(
        (
            balance_b,
            entries_b
                .iter()
                .map(|e| e.ref_id.as_str())
                .collect::<Vec<_>>()
        ),
        (69_000, vec!["order-b"])
    );

    // Tenant B moves nothing through A's wallet: refused, and no entry is written.
    let kb = format!("{k}-b-second");
    assert!(post(
        &graph,
        &Movement {
            key: &kb,
            tenant_id: &b,
            school_id: "SCH-B",
            enrolled_student_id: &enrolled,
            kind: Kind::Purchase,
            amount: 1,
            ref_id: "order-b2",
            actor_id: "actor-b",
            purchase_key: None
        }
    )
    .await
    .is_err());
    let count = |cypher: &'static str| {
        let graph = graph.clone();
        let k = k.clone();
        async move {
            let mut rows = graph.execute(query(cypher).param("k", k)).await.unwrap();
            rows.next().await.unwrap().unwrap().get::<i64>("n").unwrap()
        }
    };
    assert_eq!(
        count("MATCH (e:ShopLedgerEntry) WHERE e.key STARTS WITH $k RETURN count(e) AS n").await,
        2
    );

    // A wallet written before the fix has no tenant: the prepared backfill gives it the tenant of its
    // ledger (here only A's entry is left, so the ledger names one tenant).
    graph
        .run(
            query("MATCH (w:ShopWallet {enrolled_student_id:$e}) REMOVE w.tenant_id,w.school_id")
                .param("e", enrolled.clone()),
        )
        .await
        .unwrap();
    graph
        .run(
            query("MATCH (e:ShopLedgerEntry {key:$k+'-b-buy'}) DETACH DELETE e")
                .param("k", k.clone()),
        )
        .await
        .unwrap();
    let backfill = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/docs/tenant-backfill/20261207-shop-wallet-tenant.apply.cypher"
    ))
    .unwrap();
    let statement: String = backfill
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for _ in 0..2 {
        graph
            .run(query(statement.trim().trim_end_matches(';')))
            .await
            .unwrap();
    }
    assert_eq!(count("MATCH (w:ShopWallet {enrolled_student_id:'se-'+$k,tenant_id:'TENANT-001',school_id:'SCH-A'}) RETURN count(w) AS n").await, 1);

    graph
        .run(query("MATCH (n) WHERE n.qa_key=$k OR (n:ShopLedgerEntry AND n.key STARTS WITH $k) OR (n:ShopWallet AND n.enrolled_student_id=$e) DETACH DELETE n").param("k", k.clone()).param("e", enrolled))
        .await
        .unwrap();
}
