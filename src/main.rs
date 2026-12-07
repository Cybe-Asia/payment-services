use std::sync::Arc;

use axum::{routing::get, Router};
use dotenv::{dotenv, from_filename};
use neo4rs::Graph;
use serde_json::json;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use tracing_subscriber::{fmt, EnvFilter};

mod bank_change;
mod clients;
mod config;
mod database;
mod dto;
mod handlers;
mod models;
mod platform_billing;
mod repositories;
mod routes;
mod school_billing;
mod school_invoice;
mod services;
mod shop;
mod utils;

use clients::doku::DokuClient;
use clients::minio::MinioClient;
use clients::xendit::XenditClient;
use config::config::load;
use database::neo4j::{check_configured_graph_connection, create_graph};
use repositories::payment_settings_repository::PaymentSettingsSeed;
use repositories::seed::seed_fees;
use services::document_encryption::DocumentCipher;

#[derive(Clone)]
pub struct AppState {
    pub graph: Option<Arc<Graph>>,
    pub xendit: XenditClient,
    pub doku: DokuClient,
    pub doku_client_id: String,
    pub doku_secret_key: Option<String>,
    pub legacy_parent_payments_enabled: bool,
    pub http_client: reqwest::Client,
    pub xendit_webhook_token: String,
    pub default_currency: String,
    pub default_due_hours: i64,
    pub jwt_secret: String,
    pub notification_service_url: String,
    pub notification_internal_token: Option<String>,
    pub shop_internal_token: Option<String>,
    /// `PLATFORM_BILLING_TOKEN`: the Platform Console BFF (ADR 0034); unset answers 503 on those routes.
    pub platform_billing_token: Option<String>,
    /// `NOTIFICATION_RECIPIENT_ALLOWLIST` as configured: who may receive a TWSI invoice email (ADR 0034 B2).
    pub notification_recipient_allowlist: Option<String>,
    pub frontend_url: String,
    pub minio: Option<MinioClient>,
    pub invoice_email_enabled: bool,
    pub school_billing_return_url: Option<String>,
    pub payment_settings_seed: PaymentSettingsSeed,
}

impl AppState {
    /// POST to notification-service, with `X-Internal-Token` when configured.
    pub fn notification_post(
        &self,
        client: &reqwest::Client,
        path: &str,
    ) -> reqwest::RequestBuilder {
        let request = client.post(format!(
            "{}{}",
            self.notification_service_url.trim_end_matches('/'),
            path
        ));
        match &self.notification_internal_token {
            Some(token) => request.header("X-Internal-Token", token),
            None => request,
        }
    }
}

fn load_env() {
    let app_env = std::env::var("APP_ENV").unwrap_or_else(|_| "local".to_string());
    let dotenv_file = match app_env.as_str() {
        "prod" => ".env.production".to_string(),
        other => format!(".env.{}", other),
    };
    if let Ok(custom) = std::env::var("DOTENV_FILE") {
        let _ = from_filename(custom);
        return;
    }
    if from_filename(&dotenv_file).is_err() {
        let _ = dotenv();
    }
}

fn bootstrap_enabled(value: Option<&str>) -> Result<bool, &'static str> {
    match value {
        None | Some("true") => Ok(true),
        Some("false") => Ok(false),
        _ => Err("PAYMENT_BOOTSTRAP_ENABLED must be true or false"),
    }
}

async fn health_check() -> axum::response::Json<serde_json::Value> {
    axum::response::Json(json!({ "status": "ok" }))
}

#[tokio::main]
async fn main() {
    load_env();
    fmt()
        .with_env_filter(
            EnvFilter::from_default_env()
                .add_directive("info".parse().expect("static log directive")),
        )
        .init();

    // Read-only connection diagnosis takes precedence over every other run mode.
    if std::env::args().any(|arg| arg == "--check-graph-connection") {
        match check_configured_graph_connection().await {
            Ok(()) => info!("payment graph connection check complete"),
            Err(error) => {
                tracing::error!(
                    stage = error.stage,
                    category = error.category,
                    io_kind = ?error.io_kind,
                    "payment graph connection check failed"
                );
                std::process::exit(1);
            }
        }
        return;
    }
    let cfg = load();
    utils::tenancy::init(utils::tenancy::Tenancy::from_config(
        &cfg,
        clients::outbound_http_client(),
    ));
    let bootstrap = bootstrap_enabled(std::env::var("PAYMENT_BOOTSTRAP_ENABLED").ok().as_deref())
        .expect("invalid payment bootstrap configuration");

    // Read-only audit exits before graph initialization, seeding or notification workers.
    if std::env::args().any(|arg| arg == "--audit-document-encryption") {
        assert!(
            !cfg.minio_endpoint.is_empty()
                && !cfg.minio_bucket.is_empty()
                && !cfg.minio_access_key.is_empty()
                && !cfg.minio_secret_key.is_empty(),
            "payment evidence storage is not configured"
        );
        let cipher = DocumentCipher::from_hex_keyring(
            &cfg.document_encryption_primary_key_id,
            &cfg.document_encryption_keyring,
            false,
        )
        .expect("invalid encryption configuration");
        let client = MinioClient::new(
            &cfg.minio_endpoint,
            &cfg.minio_region,
            &cfg.minio_access_key,
            &cfg.minio_secret_key,
            &cfg.minio_bucket,
            cipher,
        )
        .await;
        let (verified, _) = client
            .audit_documents(false)
            .await
            .expect("payment evidence audit failed");
        info!(verified, "payment evidence audit complete");
        return;
    }

    // Explicit, additive schema migration; no fee seed, provider or worker startup.
    if std::env::args().any(|arg| arg == "--migrate-school-invoices") {
        let graph = create_graph(&cfg.neo4j_uri, &cfg.neo4j_user, &cfg.neo4j_password)
            .await
            .expect("school invoice graph unavailable");
        school_invoice::repository::init(&graph)
            .await
            .expect("school invoice schema migration failed");
        school_billing::repository::init(&graph)
            .await
            .expect("school billing schema migration failed");
        shop::init(&graph)
            .await
            .expect("shop schema migration failed");
        platform_billing::repository::init(&graph)
            .await
            .expect("platform billing schema migration failed");
        info!("school invoice schema migration complete");
        return;
    }

    let graph = match create_graph(&cfg.neo4j_uri, &cfg.neo4j_user, &cfg.neo4j_password).await {
        Ok(g) => {
            let arc = Arc::new(g);
            if bootstrap {
                // Seed data belongs to the one tenant a single-tenant deployment names.
                if let Some(tenant) = utils::tenancy::current().sole() {
                    if let Err(e) = seed_fees(&arc, tenant).await {
                        warn!("seed failed (continuing): {e}");
                    }
                }
                if let Err(e) = repositories::payment_repository::init_doku_indexes(&arc).await {
                    warn!("DOKU idempotency index initialization failed (continuing): {e}");
                }
            } else {
                info!("payment startup bootstrap disabled; existing graph retained");
            }
            Some(arc)
        }
        Err(e) => {
            warn!("neo4j connection failed: {e}");
            None
        }
    };

    let xendit = XenditClient::new(
        &cfg.xendit_api_url,
        &cfg.xendit_api_key,
        &cfg.xendit_success_redirect_url,
        &cfg.xendit_failure_redirect_url,
    );
    let doku = DokuClient::new(
        &cfg.doku_api_url,
        &cfg.doku_client_id,
        cfg.doku_secret_key.as_deref(),
        &cfg.doku_return_url,
        &cfg.doku_notification_url,
        cfg.doku_payment_method_types.clone(),
    );

    let minio = match (
        cfg.minio_endpoint.as_str(),
        cfg.minio_bucket.as_str(),
        cfg.minio_access_key.as_str(),
        cfg.minio_secret_key.as_str(),
    ) {
        (endpoint, bucket, access, secret)
            if !endpoint.is_empty()
                && !bucket.is_empty()
                && !access.is_empty()
                && !secret.is_empty() =>
        {
            let document_cipher = DocumentCipher::from_hex_keyring(
                &cfg.document_encryption_primary_key_id,
                &cfg.document_encryption_keyring,
                cfg.document_legacy_plaintext_reads_allowed,
            )
            .unwrap_or_else(|error| {
                panic!("MinIO is configured but document encryption is invalid: {error}")
            });
            info!(endpoint=%endpoint, bucket=%bucket, "minio client configured for payment proofs");
            let client = MinioClient::new(
                endpoint,
                &cfg.minio_region,
                access,
                secret,
                bucket,
                document_cipher,
            )
            .await;
            if cfg.document_encryption_migrate_on_startup {
                let (verified, migrated) = client
                    .audit_documents(true)
                    .await
                    .expect("payment evidence encryption migration failed");
                info!(verified, migrated, "legacy payment evidence encrypted");
            }
            Some(client)
        }
        _ => {
            info!("minio client NOT configured (manual proof upload returns 503)");
            None
        }
    };

    let payment_settings_seed = PaymentSettingsSeed {
        tenant_id: utils::tenancy::current()
            .sole()
            .unwrap_or_default()
            .to_string(),
        bank_name: cfg.manual_transfer_bank_name.clone(),
        bank_account_name: cfg.manual_transfer_account_name.clone(),
        bank_account_number: cfg.manual_transfer_account_number.clone(),
        instructions: cfg.manual_transfer_instructions.clone(),
    };

    let state = AppState {
        graph,
        xendit,
        doku,
        doku_client_id: cfg.doku_client_id.clone(),
        doku_secret_key: cfg.doku_secret_key.clone(),
        legacy_parent_payments_enabled: cfg.legacy_parent_payments_enabled,
        http_client: clients::outbound_http_client(),
        xendit_webhook_token: cfg.xendit_webhook_token.clone(),
        default_currency: cfg.default_fee_currency.clone(),
        default_due_hours: cfg.default_fee_due_hours,
        jwt_secret: cfg.jwt_secret.clone(),
        notification_service_url: cfg.notification_service_url.clone(),
        notification_internal_token: cfg.notification_internal_token.clone(),
        shop_internal_token: cfg.shop_internal_token.clone(),
        platform_billing_token: cfg.platform_billing_token.clone(),
        notification_recipient_allowlist: cfg.notification_recipient_allowlist.clone(),
        frontend_url: cfg.frontend_url.clone(),
        minio,
        invoice_email_enabled: cfg.invoice_email_enabled,
        school_billing_return_url: cfg.school_billing_return_url.clone(),
        payment_settings_seed,
    };

    if cfg.invoice_email_enabled {
        // Fail closed: without an explicit activation instant and recipient scope,
        // queued backlog would be sent on first enable, so no worker starts.
        match services::notification_guard::ActivationGuard::parse(
            cfg.notification_activated_at.as_deref(),
            cfg.notification_recipient_allowlist.as_deref(),
        ) {
            Ok(guard) => {
                info!(
                    activated_at = %guard.activated_at,
                    all_recipients = guard.all_recipients(),
                    allowlisted = guard.recipient_list().len(),
                    "payment notification workers enabled"
                );
                if cfg.admissions_automation_enabled {
                    services::automatic_offer_invoice::start_worker(state.clone(), guard.clone());
                }
                services::invoice_notification::start_worker(state.clone(), guard.clone());
                services::receipt_notification::start_worker(state.clone(), guard);
            }
            Err(reason) => tracing::error!(reason, "payment notification workers not started"),
        }
    }

    if cfg.school_billing_worker_enabled {
        match state.graph.clone() {
            Some(graph) => {
                info!("school billing worker enabled");
                school_billing::worker::start(graph);
            }
            None => tracing::error!("school billing worker not started without a graph"),
        }
    }

    let app: Router = app(state).layer(TraceLayer::new_for_http());

    let server_host = std::env::var("SERVER_HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let addr = format!("{}:{}", server_host, cfg.server_port);
    info!("starting payment-service on {}", addr);
    let listener = TcpListener::bind(addr)
        .await
        .expect("payment-service could not bind its listen address");
    axum::serve(listener, app)
        .await
        .expect("payment-service server stopped");
}

/// Every route, with each module's routes behind the tenant's entitlements (ADR 0029 Decision 9).
fn app(state: AppState) -> Router {
    let module = |name: &'static str| {
        axum::middleware::from_fn_with_state(
            state.clone(),
            move |axum::extract::State(s): axum::extract::State<AppState>,
                  req: axum::extract::Request,
                  next: axum::middleware::Next| {
                routes::module_guard(s, name, req, next)
            },
        )
    };
    Router::new()
        .route("/api/v1/payments/health", get(health_check))
        .merge(routes::payment_routes::open_routes())
        .merge(routes::payment_routes::routes().route_layer(module("admissions")))
        .merge(
            school_invoice::router()
                .merge(school_billing::router())
                .route_layer(module("school_billing")),
        )
        .merge(school_billing::credit_router().route_layer(module("shop")))
        // Internal shop ledger: called by shop-services, open whatever the tenant's modules (data integrity).
        .merge(shop::router())
        // TWSI billing its tenants (ADR 0034): Platform Console only, billed whatever the tenant's modules.
        .merge(platform_billing::router())
        .with_state(state)
}

#[cfg(test)]
mod startup_tests {
    use super::bootstrap_enabled;

    #[test]
    fn bootstrap_requires_explicit_valid_opt_out() {
        assert_eq!(bootstrap_enabled(None), Ok(true));
        assert_eq!(bootstrap_enabled(Some("true")), Ok(true));
        assert_eq!(bootstrap_enabled(Some("false")), Ok(false));
        assert!(bootstrap_enabled(Some("flase")).is_err());
        assert!(bootstrap_enabled(Some("")).is_err());
    }
}

/// ADR 0029 Decision 9, two tenants: `TENANT-001` has every module (no list), `TENANT-NOMOD` only `messaging`
/// (test registry in `utils::tenancy::current`). No graph: the guard answers before any handler needs one.
#[cfg(test)]
pub(crate) mod module_guard_tests {
    use super::*;
    use axum::http::StatusCode;

    pub(crate) fn state() -> AppState {
        AppState {
            graph: None,
            xendit: crate::clients::xendit::XenditClient::new("http://127.0.0.1:1", "", "", ""),
            doku: crate::clients::doku::DokuClient::new(
                "http://127.0.0.1:1",
                "",
                None,
                "",
                "",
                vec![],
            ),
            doku_client_id: String::new(),
            doku_secret_key: None,
            legacy_parent_payments_enabled: true,
            http_client: reqwest::Client::new(),
            xendit_webhook_token: "t".into(),
            default_currency: "IDR".into(),
            default_due_hours: 24,
            jwt_secret: "s".into(),
            notification_service_url: "http://127.0.0.1:1".into(),
            notification_internal_token: None,
            shop_internal_token: None,
            platform_billing_token: None,
            notification_recipient_allowlist: None,
            frontend_url: "http://127.0.0.1".into(),
            minio: None,
            invoice_email_enabled: false,
            school_billing_return_url: None,
            payment_settings_seed:
                crate::repositories::payment_settings_repository::PaymentSettingsSeed {
                    tenant_id: "TENANT-001".into(),
                    bank_name: String::new(),
                    bank_account_name: String::new(),
                    bank_account_number: String::new(),
                    instructions: String::new(),
                },
        }
    }

    async fn call(method: &str, path: &str, host: &str) -> (StatusCode, serde_json::Value) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app(state())).await.unwrap() });
        let response = reqwest::Client::new()
            .request(method.parse().unwrap(), format!("{base}{path}"))
            .header("x-forwarded-host", host)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
        (
            status,
            response.json().await.unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn a_disabled_module_is_refused_and_an_enabled_one_is_not() {
        let routes = [
            ("GET", "/api/v1/payments/school-invoices", "school_billing"),
            (
                "GET",
                "/api/v1/payments/school-billing/students",
                "school_billing",
            ),
            ("GET", "/api/v1/payments/fees/IISS", "admissions"),
            (
                "GET",
                "/api/v1/payments/preview?admissionId=LEAD-1",
                "admissions",
            ),
            (
                "POST",
                "/api/v1/payments/school-billing/students/STU-1/credit/top-ups",
                "shop",
            ),
        ];
        for (method, path, module) in routes {
            let (status, body) = call(method, path, "parent.nomod.test").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(body["error"]["code"], "module_disabled", "{path}");
            assert_eq!(body["error"]["module"], module, "{path}");
            let (status, body) = call(method, path, "parent.a.test").await;
            assert_ne!(
                body["error"]["code"], "module_disabled",
                "{path} for TENANT-001 ({status})"
            );
        }
    }

    #[tokio::test]
    async fn health_webhooks_and_bank_settings_stay_open() {
        for (method, path) in [
            ("GET", "/api/v1/payments/health"),
            ("POST", "/api/v1/payments/webhook/xendit"),
            ("POST", "/api/v1/payments/webhook/doku"),
            ("GET", "/api/v1/payments/methods"),
            ("GET", "/api/v1/payments/admin/methods"),
            ("GET", "/api/v1/payments/admin/bank-changes"),
            ("GET", "/api/v1/payments/internal/shop/balance"),
        ] {
            let (status, body) = call(method, path, "parent.nomod.test").await;
            assert_ne!(
                body["error"]["code"], "module_disabled",
                "{path} ({status})"
            );
        }
    }

    #[tokio::test]
    async fn a_staff_tenant_without_the_module_is_refused() {
        let tenancy = utils::tenancy::current();
        let refused = utils::tenancy::guarded(
            "admissions",
            async {
                let _ = tenancy
                    .for_staff(&axum::http::HeaderMap::new(), &["TENANT-NOMOD".into()])
                    .await;
            },
            async { axum::response::IntoResponse::into_response(StatusCode::OK) },
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let served = utils::tenancy::guarded(
            "admissions",
            async {
                let _ = tenancy
                    .for_staff(&axum::http::HeaderMap::new(), &["TENANT-001".into()])
                    .await;
            },
            async { axum::response::IntoResponse::into_response(StatusCode::OK) },
        )
        .await;
        assert_eq!(served.status(), StatusCode::OK);
    }
}
