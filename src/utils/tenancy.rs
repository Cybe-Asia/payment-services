//! ADR 0029 Decisions 3 and 10: the request decides the tenant, never the
//! deployment. The SIS tenant registry (`docs/TENANT_REGISTRY.md` in
//! sis-services) says which tenant serves a host and whether it may serve;
//! answers are cached for at most 60 s. `TENANT_ID` (comma-separated) is only
//! an allow-list that limits a silo or a staged rollout to the tenants it names.
use axum::http::{HeaderMap, StatusCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tenant of records and Staff Directory members saved before ADR 0029 (the
/// Auth T3 rule: a member without `tenantIds` belongs here).
pub const LEGACY_TENANT_ID: &str = "TENANT-001";
const TTL: Duration = Duration::from_secs(60);
const SERVING: [&str; 2] = ["trial", "active"];

#[derive(Debug, PartialEq, Eq)]
pub enum TenantError {
    /// No tenant serves this request (unknown host, unknown or archived id).
    Unknown,
    /// The tenant exists but this caller or deployment may not act in it.
    Forbidden,
    /// The registry could not answer; fail closed.
    Unavailable,
    /// The tenant's plan does not include the module of the route (ADR 0029 Decision 9).
    ModuleDisabled,
}

impl From<TenantError> for (StatusCode, String) {
    fn from(e: TenantError) -> Self {
        match e {
            TenantError::Unknown => (StatusCode::NOT_FOUND, "Unknown tenant".into()),
            TenantError::Forbidden => (StatusCode::FORBIDDEN, "Tenant not allowed".into()),
            TenantError::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Tenant registry unavailable".into(),
            ),
            TenantError::ModuleDisabled => (StatusCode::FORBIDDEN, "module_disabled".into()),
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    serving: bool,
    /// The registry answer (brand, schools; sis-services `docs/TENANT_REGISTRY.md`).
    record: serde_json::Value,
}
/// A school the registry lists under a tenant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct School {
    pub id: String,
    pub code: String,
    pub name: String,
}

impl School {
    /// True when `value` names this school by id (`SCH-IISS`) or code (`IISS`), any case.
    pub fn matches(&self, value: &str) -> bool {
        let value = value.trim();
        value.eq_ignore_ascii_case(&self.id)
            || (!self.code.is_empty() && value.eq_ignore_ascii_case(&self.code))
    }
}

/// TENANT-001 as the SIS registry migration registers it (sis-services `docs/TENANT_REGISTRY.md`).
/// shortcut: answers only while a deployment has no registry env (and in tests); delete once gitops sets TENANT_REGISTRY_URL everywhere.
fn legacy_record() -> serde_json::Value {
    serde_json::json!({
        "tenantId": LEGACY_TENANT_ID, "name": "IIEC", "status": "active",
        "brand": {"displayName": "International Islamic Education Council", "logoUrl": "/brand/iiec-logo.png", "shortName": "IIEC",
                  "primaryColor": "#0b6e4f", "secondaryColor": "#2b4162", "accentColor": "#e1c15a"},
        "schools": [
            {"schoolId": "SCH-IISS", "name": "International Islamic Secondary School", "code": "IISS",
             "gradeFrom": 7, "gradeTo": 9, "status": "active"},
            {"schoolId": "SCH-IIHS", "name": "International Islamic High School", "code": "IIHS",
             "gradeFrom": 10, "gradeTo": 12, "status": "active"}
        ]
    })
}

/// Test registry: every tenant looks like TENANT-001 (same school codes) under its own id and name.
fn fixed_record(id: &str) -> serde_json::Value {
    let mut record = legacy_record();
    if id != LEGACY_TENANT_ID {
        record["tenantId"] = id.into();
        record["name"] = id.into();
        record["brand"]["shortName"] = id.into();
        record["brand"]["logoUrl"] = serde_json::Value::Null;
    }
    record
}

enum Source {
    Registry {
        base: String,
        token: String,
        http: reqwest::Client,
    },
    /// Fixed entries `(tenant, hosts, serving)`: tests and local runs.
    Fixed(Vec<(String, Vec<String>, bool)>),
    /// No registry configured: only a single allow-listed tenant can serve.
    Off,
}

pub struct Tenancy {
    allow: Option<Vec<String>>,
    source: Source,
    cache: Mutex<HashMap<String, (Instant, Option<Entry>)>>,
    /// `entitlements` of `Source::Fixed` tenants (tests); absent = every module.
    fixed_entitlements: HashMap<String, Vec<String>>,
    /// Logo bytes by SIS path; a logo URL is immutable, so a hit never expires. A miss is retried after `TTL`.
    logos: Mutex<LogoCache>,
}

type LogoCache = HashMap<String, (Instant, Option<Arc<Vec<u8>>>)>;

/// SIS answers logos re-encoded to at most 1 MiB (sis-services `docs/TENANT_REGISTRY.md`).
const LOGO_MAX_BYTES: usize = 1 << 20;
const LOGO_CACHE_ENTRIES: usize = 256;

/// The SIS path of a tenant's uploaded logo: `https://<any host>/api/v1/sis-service/tenant-logos/{tenant}/{id}.png`.
/// Only the path is kept; the bytes are read from the registry origin, never from the host in the URL, and only
/// for the tenant's own folder.
pub fn logo_path(tenant: &str, url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let (_host, path) = rest.split_once('/')?;
    let file = path
        .strip_prefix("api/v1/sis-service/tenant-logos/")?
        .strip_prefix(tenant)?
        .strip_prefix('/')?
        .strip_suffix(".png")?;
    let tenant_ok = tenant
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    (tenant_ok && (1..=64).contains(&file.len()) && file.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| format!("/api/v1/sis-service/tenant-logos/{tenant}/{file}.png"))
}

static CURRENT: std::sync::OnceLock<Tenancy> = std::sync::OnceLock::new();

/// Install the process-wide registry view once at startup.
pub fn init(tenancy: Tenancy) {
    let _ = CURRENT.set(tenancy);
}

/// The registry view `init` installed. Tests that never call `init` get a
/// pooled registry: `TENANT-001` (`parent.a.test`), `TENANT-B`
/// (`parent.b.test`), `TENANT-NOMOD` (`parent.nomod.test`, only the
/// `messaging` module), any other id, and host `<id>.tenant.test` for it.
pub fn current() -> &'static Tenancy {
    CURRENT.get_or_init(|| {
        if cfg!(test) {
            Tenancy::fixed(
                None,
                &[
                    (LEGACY_TENANT_ID, &["parent.a.test"], true),
                    ("TENANT-B", &["parent.b.test"], true),
                    ("TENANT-NOMOD", &["parent.nomod.test"], true),
                    ("*", &[], true),
                ],
            )
            .with_entitlements("TENANT-NOMOD", &["messaging"])
        } else {
            // `init` runs first in main; fail closed if it did not.
            Tenancy {
                allow: None,
                source: Source::Off,
                cache: Mutex::default(),
                fixed_entitlements: HashMap::new(),
                logos: Mutex::default(),
            }
        }
    })
}

fn allow_list(raw: &str) -> Option<Vec<String>> {
    let list: Vec<String> = raw
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    (!list.is_empty()).then_some(list)
}

/// The host the caller reached: the first `X-Forwarded-Host`, else `Host`,
/// lower-cased without port. Public routes may trust it: it only selects
/// which tenant's public pages answer, which anyone can visit anyway.
pub fn request_host(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))?
        .to_str()
        .ok()?;
    let host = raw.split(',').next()?.trim();
    let host = host.rsplit_once(':').map_or(host, |(h, port)| {
        if port.chars().all(|c| c.is_ascii_digit()) {
            h
        } else {
            host
        }
    });
    let host = host.to_ascii_lowercase();
    // An in-cluster caller's `Host` is a bare service name (`admission-service`): not a public host, so no lookup.
    host.contains('.').then_some(host)
}

impl Tenancy {
    /// `TENANT_REGISTRY_URL` (SIS origin) + `TENANT_REGISTRY_READ_TOKEN`, and
    /// the optional `TENANT_ID` allow-list (read in `config`).
    pub fn from_config(cfg: &crate::config::config::Config, http: reqwest::Client) -> Self {
        let var = |value: &Option<String>| {
            value
                .as_deref()
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
        };
        let allow = var(&cfg.tenant_id).and_then(|raw| allow_list(&raw));
        let source = match (
            var(&cfg.tenant_registry_url),
            var(&cfg.tenant_registry_read_token),
        ) {
            (Some(base), Some(token)) if base.starts_with("http") => {
                Source::Registry { base, token, http }
            }
            _ => {
                tracing::warn!(
                    "TENANT_REGISTRY_URL/TENANT_REGISTRY_READ_TOKEN not set; only a single allow-listed TENANT_ID can serve"
                );
                Source::Off
            }
        };
        Self {
            allow,
            source,
            cache: Mutex::default(),
            fixed_entitlements: HashMap::new(),
            logos: Mutex::default(),
        }
    }

    /// Fixed registry for tests: `(tenant, hosts, serving)`.
    pub fn fixed(allow: Option<&str>, entries: &[(&str, &[&str], bool)]) -> Self {
        Self {
            allow: allow.and_then(allow_list),
            source: Source::Fixed(
                entries
                    .iter()
                    .map(|(t, hosts, serving)| {
                        (
                            t.to_string(),
                            hosts.iter().map(|h| h.to_string()).collect(),
                            *serving,
                        )
                    })
                    .collect(),
            ),
            cache: Mutex::default(),
            fixed_entitlements: HashMap::new(),
            logos: Mutex::default(),
        }
    }

    /// Tests: give a fixed tenant an `entitlements` list.
    pub fn with_entitlements(mut self, tenant: &str, modules: &[&str]) -> Self {
        self.fixed_entitlements.insert(
            tenant.to_string(),
            modules.iter().map(|m| m.to_string()).collect(),
        );
        self
    }

    fn fixed_entry(&self, id: &str, serving: bool) -> Entry {
        let mut record = fixed_record(id);
        if let Some(modules) = self.fixed_entitlements.get(id) {
            record["entitlements"] = serde_json::json!(modules);
        }
        Entry {
            id: id.to_string(),
            serving,
            record,
        }
    }

    /// The one tenant the allow-list names (a silo or a staged rollout).
    pub fn sole(&self) -> Option<&str> {
        match self.allow.as_deref() {
            Some([one]) => Some(one),
            _ => None,
        }
    }

    /// Tenants named by the allow-list, if any.
    pub fn allow_list(&self) -> Option<&[String]> {
        self.allow.as_deref()
    }

    fn allowed(&self, id: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|list| list.iter().any(|t| t == id))
    }

    async fn lookup(&self, key: &str) -> Result<Option<Entry>, TenantError> {
        if let Some((at, entry)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            if at.elapsed() < TTL {
                return Ok(entry.clone());
            }
        }
        let entry = match &self.source {
            Source::Off => return Ok(None),
            Source::Fixed(list) => list
                .iter()
                .find(|(id, hosts, _)| match key.split_once(':') {
                    Some(("id", v)) => id == v,
                    Some(("host", v)) => hosts.iter().any(|h| h == v),
                    _ => false,
                })
                .map(|(id, _, serving)| self.fixed_entry(id, *serving))
                .or_else(|| {
                    // A `*` entry serves any id, and host `<id>.tenant.test` (graph tests' random tenants).
                    list.iter().any(|(id, _, _)| id == "*").then_some(())?;
                    let id = match key.split_once(':')? {
                        ("id", v) => v,
                        ("host", v) => v.strip_suffix(".tenant.test")?,
                        _ => return None,
                    };
                    Some(self.fixed_entry(id, true))
                }),
            Source::Registry { base, token, http } => {
                let path = "/api/v1/sis-service/internal/tenants";
                let request = match key.split_once(':') {
                    Some(("id", v)) => http.get(format!("{base}{path}/{v}")),
                    Some(("host", v)) => http.get(format!("{base}{path}")).query(&[("host", v)]),
                    _ => return Ok(None),
                };
                let response = request
                    .header("X-Internal-Token", token)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                    .map_err(|_| TenantError::Unavailable)?;
                match response.status().as_u16() {
                    // 400: SIS refused the host value itself (not a DNS name); treat it like an unknown host.
                    404 => None,
                    400 if key.starts_with("host:") => None,
                    200 => {
                        let body: serde_json::Value = response
                            .json()
                            .await
                            .map_err(|_| TenantError::Unavailable)?;
                        let id = body["tenantId"].as_str().ok_or(TenantError::Unavailable)?;
                        let status = body["status"].as_str().unwrap_or_default();
                        Some(Entry {
                            id: id.to_string(),
                            serving: SERVING.contains(&status),
                            record: body.clone(),
                        })
                    }
                    code => {
                        tracing::warn!(status = code, "tenant registry refused a read");
                        return Err(TenantError::Unavailable);
                    }
                }
            }
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), (Instant::now(), entry.clone()));
        Ok(entry)
    }

    fn admit(&self, entry: Entry) -> Result<String, TenantError> {
        if !entry.serving {
            return Err(TenantError::Unknown);
        }
        if !self.allowed(&entry.id) {
            return Err(TenantError::Forbidden);
        }
        module_check(&entry.record)?;
        Ok(entry.id)
    }

    /// A tenant named by id (service calls, workers): must serve and be allowed.
    pub async fn by_id(&self, id: &str) -> Result<String, TenantError> {
        match self.lookup(&format!("id:{id}")).await? {
            Some(entry) => self.admit(entry),
            // shortcut: without a registry only the single allow-listed tenant serves; remove once every deployment sets TENANT_REGISTRY_READ_TOKEN.
            None if matches!(self.source, Source::Off) && self.sole() == Some(id) => {
                Ok(id.to_string())
            }
            None => Err(TenantError::Unknown),
        }
    }

    /// The registry record of a serving, allowed tenant: name, brand, schools.
    pub async fn record(&self, id: &str) -> Result<serde_json::Value, TenantError> {
        match self.lookup(&format!("id:{id}")).await? {
            Some(entry) => {
                self.admit(entry.clone())?;
                Ok(entry.record)
            }
            None if matches!(self.source, Source::Off)
                && id == LEGACY_TENANT_ID
                && self.sole() == Some(id) =>
            {
                Ok(legacy_record())
            }
            None => Err(TenantError::Unknown),
        }
    }

    /// The tenant's active schools in the registry.
    pub async fn schools(&self, id: &str) -> Result<Vec<School>, TenantError> {
        let record = self.record(id).await?;
        Ok(record["schools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["status"].as_str().is_none_or(|status| status == "active"))
            .filter_map(|s| {
                Some(School {
                    id: s["schoolId"].as_str()?.to_string(),
                    code: s["code"].as_str().unwrap_or_default().to_string(),
                    name: s["name"].as_str().unwrap_or_default().trim().to_string(),
                })
            })
            .collect())
    }

    /// The tenant's registry school named by id or code; `None` when it has no such school.
    pub async fn school(&self, id: &str, value: &str) -> Result<Option<School>, TenantError> {
        Ok(self
            .schools(id)
            .await?
            .into_iter()
            .find(|s| s.matches(value)))
    }

    /// The PNG of a tenant's uploaded logo (`logo_path`), read from the registry origin with a timeout and a size
    /// cap. `None` for any other URL, without a registry, or when SIS does not answer a PNG.
    pub async fn logo(&self, tenant: &str, url: &str) -> Option<Arc<Vec<u8>>> {
        let path = logo_path(tenant, url)?;
        let Source::Registry { base, http, .. } = &self.source else {
            return None;
        };
        if let Some((at, hit)) = self
            .logos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&path)
        {
            if hit.is_some() || at.elapsed() < TTL {
                return hit.clone();
            }
        }
        let target = format!("{base}{path}");
        let fetched = async {
            let mut response = http
                .get(&target)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .ok()?;
            // The shared client follows redirects; a logo must come from the registry origin itself.
            let png = response.status() == reqwest::StatusCode::OK
                && response.url().as_str() == target
                && response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .is_some_and(|v| v.as_bytes().starts_with(b"image/png"));
            if !png || response.content_length().unwrap_or(0) > LOGO_MAX_BYTES as u64 {
                return None;
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if bytes.len() + chunk.len() > LOGO_MAX_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            bytes
                .starts_with(b"\x89PNG\r\n\x1a\n")
                .then(|| Arc::new(bytes))
        }
        .await;
        if fetched.is_none() {
            tracing::warn!(
                tenant,
                "tenant logo unavailable; documents render without it"
            );
        }
        let mut logos = self.logos.lock().unwrap_or_else(|e| e.into_inner());
        if logos.len() >= LOGO_CACHE_ENTRIES {
            logos.clear();
        }
        logos.insert(path, (Instant::now(), fetched.clone()));
        fetched
    }

    /// Tenant of the request host; `None` when no host or an unknown one.
    async fn host_tenant(&self, headers: &HeaderMap) -> Result<Option<String>, TenantError> {
        let Some(host) = request_host(headers) else {
            return Ok(None);
        };
        match self.lookup(&format!("host:{host}")).await? {
            Some(entry) => self.admit(entry).map(Some),
            None => Ok(None),
        }
    }

    /// Public routes: the tenant serving the request host. An unknown host is
    /// refused, except in a single-tenant deployment.
    pub async fn for_public(&self, headers: &HeaderMap) -> Result<String, TenantError> {
        if let Some(tenant) = self.host_tenant(headers).await? {
            return Ok(tenant);
        }
        // shortcut: BFFs that call this service server-side do not forward the browser host yet; a single-tenant deployment answers for its tenant. Pooled deployments refuse.
        match self.sole() {
            Some(sole) => self.by_id(sole).await,
            None => Err(TenantError::Unknown),
        }
    }

    /// Signed-in callers: the tenant comes from the caller's memberships
    /// (`home`, never empty for a real caller). The request host picks among
    /// them; the tenant must be one of `home`.
    pub async fn for_member(
        &self,
        headers: &HeaderMap,
        home: &[String],
    ) -> Result<String, TenantError> {
        let tenant = match self.host_tenant(headers).await? {
            Some(tenant) => tenant,
            None => match (self.sole(), home) {
                (Some(sole), _) => self.by_id(sole).await?,
                (None, [one]) => self.by_id(one).await?,
                _ => return Err(TenantError::Unknown),
            },
        };
        if home.contains(&tenant) {
            Ok(tenant)
        } else {
            Err(TenantError::Forbidden)
        }
    }

    /// Staff routes: the tenant is one of the member's home tenants. Staff
    /// hosts (Admin, the shared API host) serve every tenant but are registered
    /// to one (Auth refuses unregistered hosts), so the host only picks among
    /// `home`; a host of another tenant is ignored, never followed (ADR 0029
    /// Decision 12, ADR 0030). Several home tenants and no host among them: refused.
    pub async fn for_staff(
        &self,
        headers: &HeaderMap,
        home: &[String],
    ) -> Result<String, TenantError> {
        let host = match request_host(headers) {
            Some(host) => self.lookup(&format!("host:{host}")).await?.map(|e| e.id),
            None => None,
        };
        let tenant = match (host, home) {
            (Some(tenant), _) if home.contains(&tenant) => tenant,
            (_, [one]) => one.clone(),
            _ => return Err(TenantError::Unknown),
        };
        self.by_id(&tenant).await
    }

    /// Service-to-service calls name the tenant in `X-Tenant-Id`.
    pub async fn for_service(&self, headers: &HeaderMap) -> Result<String, TenantError> {
        match headers.get("x-tenant-id").and_then(|v| v.to_str().ok()) {
            Some(id) if !id.trim().is_empty() => self.by_id(id.trim()).await,
            // shortcut: callers that do not send X-Tenant-Id yet keep working in a single-tenant deployment only.
            _ => match self.sole() {
                Some(sole) => self.by_id(sole).await,
                None => Err(TenantError::Unknown),
            },
        }
    }
}

/// Tenants the background workers serve: the `TENANT_ID` allow-list, else
/// every serving `Tenant` the SIS registry wrote to the shared graph.
pub async fn worker_tenants(graph: &neo4rs::Graph) -> Vec<String> {
    if let Some(list) = current().allow_list() {
        return list.to_vec();
    }
    let mut tenants = Vec::new();
    if let Ok(mut rows) = graph
        .execute(neo4rs::query(
            "MATCH (t:Tenant) WHERE t.status IN ['trial','active'] RETURN t.tenant_id AS id",
        ))
        .await
    {
        while let Ok(Some(row)) = rows.next().await {
            if let Some(id) = row.get::<String>("id") {
                tenants.push(id);
            }
        }
    }
    tenants
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_path_keeps_only_the_tenants_own_sis_logo() {
        let ok = "https://api-staging.twsi.school/api/v1/sis-service/tenant-logos/TENANT-002/0123abcdef.png";
        assert_eq!(
            logo_path("TENANT-002", ok).as_deref(),
            Some("/api/v1/sis-service/tenant-logos/TENANT-002/0123abcdef.png")
        );
        for bad in [
            "http://api-staging.twsi.school/api/v1/sis-service/tenant-logos/TENANT-002/0123abcdef.png",
            "https://api-staging.twsi.school/api/v1/sis-service/tenant-logos/TENANT-001/0123abcdef.png",
            "https://api-staging.twsi.school/api/v1/sis-service/tenant-logos/TENANT-002/../x.png",
            "https://api-staging.twsi.school/api/v1/sis-service/tenant-logos/TENANT-002/a.png?x=1",
            "https://api-staging.twsi.school/api/v1/sis-service/tenant-logos/TENANT-002/a.svg",
            "https://api-staging.twsi.school/other/tenant-logos/TENANT-002/a.png",
            "https://cdn.contoh.id/logo.png",
            "/brand/iiec-logo.png",
            "//evil.test/api/v1/sis-service/tenant-logos/TENANT-002/a.png",
        ] {
            assert_eq!(logo_path("TENANT-002", bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn logo_is_read_from_the_registry_origin_with_a_cap_and_cached() {
        use axum::{http::header, response::IntoResponse, routing::get, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static HITS: AtomicUsize = AtomicUsize::new(0);
        let png = |body: Vec<u8>| ([(header::CONTENT_TYPE, "image/png")], body).into_response();
        let app = Router::new()
            .route(
                "/api/v1/sis-service/tenant-logos/T2/ok.png",
                get(move || async move {
                    HITS.fetch_add(1, Ordering::SeqCst);
                    png(b"\x89PNG\r\n\x1a\nrest".to_vec())
                }),
            )
            .route(
                "/api/v1/sis-service/tenant-logos/T2/big.png",
                get(move || async move {
                    png([b"\x89PNG\r\n\x1a\n".to_vec(), vec![0; LOGO_MAX_BYTES]].concat())
                }),
            )
            .route(
                "/api/v1/sis-service/tenant-logos/T2/html.png",
                get(|| async { "<svg/>" }),
            )
            .route(
                "/api/v1/sis-service/tenant-logos/T2/moved.png",
                get(|| async {
                    axum::response::Redirect::temporary(
                        "/api/v1/sis-service/tenant-logos/T2/ok.png",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let t = Tenancy {
            allow: None,
            source: Source::Registry {
                base,
                token: "t".into(),
                http: reqwest::Client::new(),
            },
            cache: Mutex::default(),
            fixed_entitlements: HashMap::new(),
            logos: Mutex::default(),
        };
        let url = |file: &str| {
            format!("https://elsewhere.test/api/v1/sis-service/tenant-logos/T2/{file}.png")
        };
        assert!(t
            .logo("T2", &url("ok"))
            .await
            .unwrap()
            .starts_with(b"\x89PNG"));
        assert!(t.logo("T2", &url("ok")).await.is_some());
        assert_eq!(HITS.load(Ordering::SeqCst), 1);
        for refused in ["big", "html", "moved", "missing"] {
            assert!(t.logo("T2", &url(refused)).await.is_none(), "{refused}");
        }
        assert!(t.logo("T3", &url("ok")).await.is_none());
    }

    #[tokio::test]
    async fn invoice_school_resolves_from_the_registry() {
        let t = current();
        let iiss = t.school(LEGACY_TENANT_ID, "IISS").await.unwrap().unwrap();
        assert_eq!(iiss.id, "SCH-IISS");
        assert_eq!(
            t.school(LEGACY_TENANT_ID, "sch-iihs")
                .await
                .unwrap()
                .unwrap()
                .id,
            "SCH-IIHS"
        );
        assert_eq!(t.school(LEGACY_TENANT_ID, "").await.unwrap(), None);
        assert_eq!(t.school(LEGACY_TENANT_ID, "IIBS").await.unwrap(), None);
        assert_eq!(t.record("TENANT-B").await.unwrap()["name"], "TENANT-B");
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    fn two(allow: Option<&str>) -> Tenancy {
        Tenancy::fixed(
            allow,
            &[
                ("TENANT-001", &["parent.a.test"], true),
                ("TENANT-002", &["parent.b.test"], true),
                ("TENANT-003", &["parent.c.test"], false),
            ],
        )
    }

    #[test]
    fn host_is_forwarded_first_lowercase_without_port() {
        assert_eq!(
            request_host(&headers(&[
                ("host", "payment-service:8080"),
                ("x-forwarded-host", "Parent.B.test:443, proxy")
            ])),
            Some("parent.b.test".into())
        );
        assert_eq!(
            request_host(&headers(&[("host", "parent.a.test")])),
            Some("parent.a.test".into())
        );
        assert_eq!(request_host(&HeaderMap::new()), None);
        // In-cluster callers: a bare service name is no public host.
        assert_eq!(
            request_host(&headers(&[("host", "admission-service")])),
            None
        );
    }

    #[tokio::test]
    async fn public_routes_take_the_host_and_refuse_unknown_hosts_when_pooled() {
        let t = two(None);
        let at = |h: &'static str| headers(&[("host", h)]);
        assert_eq!(
            t.for_public(&at("parent.b.test")).await,
            Ok("TENANT-002".into())
        );
        assert_eq!(
            t.for_public(&at("evil.test")).await,
            Err(TenantError::Unknown)
        );
        assert_eq!(
            t.for_public(&HeaderMap::new()).await,
            Err(TenantError::Unknown)
        );
        // A suspended tenant does not serve.
        assert_eq!(
            t.for_public(&at("parent.c.test")).await,
            Err(TenantError::Unknown)
        );
    }

    #[tokio::test]
    async fn the_allow_list_limits_and_a_single_tenant_answers_internal_hosts() {
        let t = two(Some("TENANT-001"));
        let at = |h: &'static str| headers(&[("host", h)]);
        assert_eq!(
            t.for_public(&at("payment-service")).await,
            Ok("TENANT-001".into())
        );
        assert_eq!(
            t.for_public(&at("parent.b.test")).await,
            Err(TenantError::Forbidden)
        );
        assert_eq!(t.by_id("TENANT-002").await, Err(TenantError::Forbidden));
    }

    #[tokio::test]
    async fn members_act_only_in_their_own_tenant() {
        let t = two(None);
        let a = vec!["TENANT-001".to_string()];
        let at = |h: &'static str| headers(&[("host", h)]);
        assert_eq!(t.for_member(&at("svc"), &a).await, Ok("TENANT-001".into()));
        assert_eq!(
            t.for_member(&at("parent.a.test"), &a).await,
            Ok("TENANT-001".into())
        );
        assert_eq!(
            t.for_member(&at("parent.b.test"), &a).await,
            Err(TenantError::Forbidden)
        );
        let both = vec!["TENANT-001".to_string(), "TENANT-002".to_string()];
        assert_eq!(
            t.for_member(&at("svc"), &both).await,
            Err(TenantError::Unknown)
        );
        assert_eq!(
            t.for_member(&at("parent.b.test"), &both).await,
            Ok("TENANT-002".into())
        );
        assert_eq!(
            t.for_member(&at("svc"), &[]).await,
            Err(TenantError::Unknown)
        );
    }

    #[tokio::test]
    async fn staff_hosts_never_move_a_member_out_of_its_tenants() {
        let t = two(None);
        let at = |h: &'static str| headers(&[("host", h)]);
        let a = vec!["TENANT-001".to_string()];
        let b = vec!["TENANT-002".to_string()];
        // The shared staff host (Admin) is registered to TENANT-001 (parent.a.test here).
        assert_eq!(
            t.for_staff(&at("parent.a.test"), &b).await,
            Ok("TENANT-002".into())
        );
        assert_eq!(
            t.for_staff(&at("parent.b.test"), &a).await,
            Ok("TENANT-001".into())
        );
        assert_eq!(
            t.for_staff(&at("parent.a.test"), &a).await,
            Ok("TENANT-001".into())
        );
        assert_eq!(t.for_staff(&at("svc"), &b).await, Ok("TENANT-002".into()));
        let both = vec!["TENANT-001".to_string(), "TENANT-002".to_string()];
        assert_eq!(
            t.for_staff(&at("parent.b.test"), &both).await,
            Ok("TENANT-002".into())
        );
        assert_eq!(
            t.for_staff(&at("svc"), &both).await,
            Err(TenantError::Unknown)
        );
        assert_eq!(
            t.for_staff(&at("svc"), &[]).await,
            Err(TenantError::Unknown)
        );
        // A suspended home tenant does not serve, whatever the host.
        let c = vec!["TENANT-003".to_string()];
        assert_eq!(
            t.for_staff(&at("parent.a.test"), &c).await,
            Err(TenantError::Unknown)
        );
        // The allow-list still decides: a silo of TENANT-001 refuses TENANT-002 staff.
        let silo = two(Some("TENANT-001"));
        assert_eq!(
            silo.for_staff(&at("parent.a.test"), &b).await,
            Err(TenantError::Forbidden)
        );
        assert_eq!(
            silo.for_staff(&at("svc"), &a).await,
            Ok("TENANT-001".into())
        );
    }

    #[tokio::test]
    async fn services_name_the_tenant() {
        let t = two(None);
        assert_eq!(
            t.for_service(&headers(&[("x-tenant-id", "TENANT-002")]))
                .await,
            Ok("TENANT-002".into())
        );
        assert_eq!(
            t.for_service(&HeaderMap::new()).await,
            Err(TenantError::Unknown)
        );
        assert_eq!(
            t.for_service(&headers(&[("x-tenant-id", "TENANT-404")]))
                .await,
            Err(TenantError::Unknown)
        );
    }

    #[tokio::test]
    async fn without_a_registry_only_the_sole_tenant_serves() {
        let off = |allow: Option<&str>| Tenancy {
            allow: allow.and_then(allow_list),
            source: Source::Off,
            cache: Mutex::default(),
            fixed_entitlements: HashMap::new(),
            logos: Mutex::default(),
        };
        let any = headers(&[("host", "parent.a.test")]);
        assert_eq!(
            off(Some("TENANT-001")).for_public(&any).await,
            Ok("TENANT-001".into())
        );
        assert_eq!(off(None).for_public(&any).await, Err(TenantError::Unknown));
        assert_eq!(
            off(Some("TENANT-001,TENANT-002")).for_public(&any).await,
            Err(TenantError::Unknown)
        );
    }

    #[tokio::test]
    async fn registry_answers_are_read_over_http_and_cached() {
        use axum::{extract::Query, routing::get, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/api/v1/sis-service/internal/tenants",
            get(
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        if headers.get("x-internal-token").map(|v| v.as_bytes())
                            != Some(b"read-token")
                        {
                            return (StatusCode::UNAUTHORIZED, String::new());
                        }
                        match q.get("host").map(String::as_str) {
                            Some("parent.b.test") => (
                                StatusCode::OK,
                                r#"{"tenantId":"TENANT-002","status":"active"}"#.into(),
                            ),
                            _ => (StatusCode::NOT_FOUND, String::new()),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let t = Tenancy {
            allow: None,
            source: Source::Registry {
                base: format!("http://{addr}"),
                token: "read-token".into(),
                http: reqwest::Client::new(),
            },
            cache: Mutex::default(),
            fixed_entitlements: HashMap::new(),
            logos: Mutex::default(),
        };
        let b = headers(&[("host", "parent.b.test")]);
        assert_eq!(t.for_public(&b).await, Ok("TENANT-002".into()));
        assert_eq!(t.for_public(&b).await, Ok("TENANT-002".into()));
        assert_eq!(
            t.for_public(&headers(&[("host", "x.test")])).await,
            Err(TenantError::Unknown)
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "second read came from the cache"
        );
    }
}

/// ADR 0029 Decision 9: a route of a module runs inside `guarded`; every tenant the request resolves for a caller
/// (`for_public`, `for_member`, `for_staff`, `by_id`) must then have the module, else the request is refused with
/// `403 {"error":{"code":"module_disabled"}}` whatever the handler did with the error. Workers, internal routes and
/// webhooks run outside a guard and are never refused.
struct ModuleGuard {
    module: &'static str,
    refused: std::sync::atomic::AtomicBool,
}

tokio::task_local! {
    static MODULE: std::sync::Arc<ModuleGuard>;
}

/// True when the registry record enables `module`: an empty or missing `entitlements` list enables every module.
pub fn entitled(record: &serde_json::Value, module: &str) -> bool {
    match record["entitlements"].as_array() {
        Some(list) if !list.is_empty() => list.iter().any(|m| m.as_str() == Some(module)),
        _ => true,
    }
}

fn module_check(record: &serde_json::Value) -> Result<(), TenantError> {
    MODULE
        .try_with(|guard| {
            if entitled(record, guard.module) {
                Ok(())
            } else {
                guard
                    .refused
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Err(TenantError::ModuleDisabled)
            }
        })
        .unwrap_or(Ok(()))
}

/// The `module_disabled` answer.
pub fn module_disabled(module: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({"error": {"code": "module_disabled", "module": module}})),
    )
        .into_response()
}

/// Runs `before` (an optional up-front tenant resolution), then the handler, inside the module guard.
pub async fn guarded<B, H>(module: &'static str, before: B, handler: H) -> axum::response::Response
where
    B: std::future::Future<Output = ()>,
    H: std::future::Future<Output = axum::response::Response>,
{
    let guard = std::sync::Arc::new(ModuleGuard {
        module,
        refused: std::sync::atomic::AtomicBool::new(false),
    });
    let refused = |g: &ModuleGuard| g.refused.load(std::sync::atomic::Ordering::SeqCst);
    MODULE
        .scope(guard.clone(), async {
            before.await;
            if refused(&guard) {
                return module_disabled(module);
            }
            let response = handler.await;
            if refused(&guard) {
                module_disabled(module)
            } else {
                response
            }
        })
        .await
}
