pub mod payment_routes;

use crate::utils::{auth, tenancy};
use crate::AppState;
use axum::{extract::Request, middleware::Next, response::Response};

/// Runs a route of `module` behind the tenant's entitlements (ADR 0029 Decision 9). Staff routes (`/admin/`) resolve
/// the staff member's tenant before the handler and every other route the request host's tenant, because the school
/// billing statements scope by graph and never ask tenancy themselves. A caller whose tenant cannot be told here is
/// left to the handler, whose own tenant resolution is checked as well.
pub async fn module_guard(
    state: AppState,
    module: &'static str,
    req: Request,
    next: Next,
) -> Response {
    let headers = req.headers().clone();
    let staff = req.uri().path().starts_with("/api/v1/payments/admin/");
    let before = async {
        if !staff {
            let _ = tenancy::current().for_public(&headers).await;
        } else if let Some(graph) = state.graph.as_deref() {
            auth::resolve_staff_tenant(graph, &headers, &state.jwt_secret).await;
        }
    };
    tenancy::guarded(module, before, next.run(req)).await
}
