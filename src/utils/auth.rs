use crate::utils::error::ServiceError;
use axum::http::{HeaderMap, StatusCode};
use neo4rs::{Graph, Query};

use crate::utils::capabilities::{self, Gate};
use crate::utils::jwt::{decode_session_claims, Claims};
use crate::utils::tenancy;

#[derive(Debug, Clone)]
pub struct ParentAuth {
    pub subject: String,
    pub email: Option<String>,
    /// Owned leads of `tenant` only.
    pub lead_ids: Vec<String>,
    /// The request's tenant, one of the tenants of the parent's leads.
    pub tenant: String,
}

#[derive(Debug, Clone)]
pub struct AdminAuth {
    pub email: String,
    /// Staff roles behind the grant (`["owner"]` for the legacy allowlist).
    pub roles: Vec<String>,
    /// The gate opened through a tenant-wide SIS capability (ADR 0018 slice 6),
    /// not through a role. Such a holder reaches leads like admissions staff.
    pub capability: bool,
    /// The request's tenant: one of the member's home tenants (ADR 0029).
    pub tenant: String,
}

impl AdminAuth {
    fn owner(email: String, tenant: String) -> Self {
        Self {
            email,
            roles: vec!["owner".to_string()],
            capability: false,
            tenant,
        }
    }

    fn by_role(email: String, roles: Vec<String>, tenant: String) -> Self {
        Self {
            email,
            roles,
            capability: false,
            tenant,
        }
    }

    fn by_capability(email: String, roles: Vec<String>, tenant: String) -> Self {
        Self {
            email,
            roles,
            capability: true,
            tenant,
        }
    }

    /// Marketing staff without a manager/admissions/finance/owner role: their
    /// lead reach is limited to own/claimed/team leads and the unassigned pool.
    pub fn lead_scoped(&self) -> bool {
        let wide = [
            "owner",
            "marketing_manager",
            "admissions_staff",
            "admissions_manager",
            "admissions_admin",
            "finance_admin",
            "finance_approver",
        ];
        !self.capability && !self.roles.iter().any(|role| wide.contains(&role.as_str()))
    }
}

/// Staff roles that may use the assisted payment endpoints.
const STAFF_ROLES: &[&str] = &[
    "owner",
    "marketing_staff",
    "marketing_manager",
    "admissions_staff",
    "admissions_manager",
    "admissions_admin",
    "finance_admin",
    "finance_approver",
];

fn staff_roles(roles: Vec<String>) -> Vec<String> {
    roles
        .into_iter()
        .filter(|role| STAFF_ROLES.contains(&role.as_str()))
        .collect()
}

pub async fn require_parent_auth(
    graph: &Graph,
    headers: &HeaderMap,
    jwt_secret: &str,
) -> Result<ParentAuth, (StatusCode, String)> {
    let claims = claims_from_bearer(headers, jwt_secret)?;
    let (email, owned) = resolve_owned_leads(graph, &claims)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.into_public()))?;
    let mut home: Vec<String> = owned.iter().map(|(_, t)| t.clone()).collect();
    home.sort();
    home.dedup();
    let tenant = match tenancy::current().for_member(headers, &home).await {
        Ok(tenant) => tenant,
        // No lead of this parent in the request's tenant: same answer as no lead at all.
        Err(tenancy::TenantError::Forbidden | tenancy::TenantError::Unknown) => String::new(),
        Err(e) => return Err(e.into()),
    };
    let lead_ids: Vec<String> = owned
        .into_iter()
        .filter(|(_, t)| *t == tenant)
        .map(|(id, _)| id)
        .collect();

    if lead_ids.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            "No lead found for this user".to_string(),
        ));
    }

    Ok(ParentAuth {
        subject: claims.sub,
        email,
        lead_ids,
        tenant,
    })
}

pub async fn require_admin(
    graph: &Graph,
    headers: &HeaderMap,
    jwt_secret: &str,
) -> Result<AdminAuth, (StatusCode, String)> {
    let claims = staff_claims_from_bearer(headers, jwt_secret)?;
    let email = match claims.email.clone() {
        Some(email) if !email.trim().is_empty() => email,
        _ => resolve_email_for_subject(graph, &claims.sub)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.into_public()))?
            .ok_or_else(|| {
                (
                    StatusCode::UNAUTHORIZED,
                    "Token missing email claim".to_string(),
                )
            })?,
    };
    let tenant = staff_tenant(graph, headers, &claims.sub).await?;

    use crate::repositories::canonical_staff_repository::{resolve_admin, CanonicalAdmin};
    match resolve_admin(graph, &claims.sub)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.into_public()))?
    {
        CanonicalAdmin::Owner(id)
            if claims
                .staff_member_id
                .as_ref()
                .is_none_or(|expected| expected == &id) =>
        {
            return Ok(AdminAuth::owner(email, tenant))
        }
        CanonicalAdmin::Owner(_) => {
            return Err((StatusCode::FORBIDDEN, "Staff identity mismatch".into()))
        }
        CanonicalAdmin::Denied => {
            return Err((StatusCode::FORBIDDEN, "Admin access required".to_string()))
        }
        CanonicalAdmin::NotLinked if claims.staff_member_id.is_some() => {
            return Err((StatusCode::FORBIDDEN, "Staff identity unavailable".into()))
        }
        CanonicalAdmin::NotLinked => {}
    }

    if !is_admin_email(&email) || !in_staff_namespace(graph, &claims.sub).await? {
        return Err((StatusCode::FORBIDDEN, "Admin access required".to_string()));
    }

    Ok(AdminAuth::owner(email, tenant))
}

/// Staff gate for the marketing-assisted payment endpoints.
///
/// Accepts the ADMIN_EMAILS allowlist OR any account with an active staff
/// role on the shared graph's User node (same lookup admission-services
/// uses — suspended StaffProfiles resolve to no roles, so deactivation
/// bites here too). Marketing only *submits* evidence through these
/// endpoints; approving money stays behind `require_admin` on the
/// finance review routes.
pub async fn require_staff(
    graph: &Graph,
    headers: &HeaderMap,
    jwt_secret: &str,
) -> Result<AdminAuth, (StatusCode, String)> {
    let claims = staff_claims_from_bearer(headers, jwt_secret)?;
    let email = match claims.email.clone() {
        Some(email) if !email.trim().is_empty() => email,
        _ => resolve_email_for_subject(graph, &claims.sub)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.into_public()))?
            .ok_or_else(|| {
                (
                    StatusCode::UNAUTHORIZED,
                    "Token missing email claim".to_string(),
                )
            })?,
    };
    let tenant = staff_tenant(graph, headers, &claims.sub).await?;

    use crate::repositories::canonical_staff_repository::{resolve_staff, CanonicalStaff};
    match resolve_staff(graph, &claims.sub)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.into_public()))?
    {
        CanonicalStaff::Active { id, roles } => {
            if claims
                .staff_member_id
                .as_ref()
                .is_some_and(|expected| expected != &id)
            {
                return Err((StatusCode::FORBIDDEN, "Staff identity mismatch".into()));
            }
            let roles = staff_roles(roles);
            if !roles.is_empty() {
                return Ok(AdminAuth::by_role(email, roles, tenant));
            }
            if capability_opens(
                graph,
                headers,
                &claims,
                Gate::AssistedSubmit,
                Some(&id),
                &tenant,
            )
            .await
            {
                return Ok(AdminAuth::by_capability(email, roles, tenant));
            }
            return Err((StatusCode::FORBIDDEN, "Staff access required".into()));
        }
        CanonicalStaff::Denied => {
            if capability_opens(graph, headers, &claims, Gate::AssistedSubmit, None, &tenant).await
            {
                return Ok(AdminAuth::by_capability(email, Vec::new(), tenant));
            }
            return Err((StatusCode::FORBIDDEN, "Staff access required".into()));
        }
        CanonicalStaff::NotLinked if claims.staff_member_id.is_some() => {
            return Err((StatusCode::FORBIDDEN, "Staff identity unavailable".into()))
        }
        CanonicalStaff::NotLinked => {}
    }

    if !in_staff_namespace(graph, &claims.sub).await? {
        return Err((StatusCode::FORBIDDEN, "Staff access required".to_string()));
    }
    if is_admin_email(&email) {
        return Ok(AdminAuth::owner(email, tenant));
    }

    // Legacy accounts: only recognised staff roles count (a parent's
    // `User.roles = ['parent']` must never open staff endpoints).
    let roles = staff_roles(staff_roles_for_email(graph, &email).await?);
    if !roles.is_empty() {
        return Ok(AdminAuth::by_role(email, roles, tenant));
    }
    Err((StatusCode::FORBIDDEN, "Staff access required".to_string()))
}

/// Lead reach for assisted actions. Mirrors admission-services
/// `can_view_lead`: lead-scoped marketing staff reach leads they are assigned
/// to, leads attributed to their marketing owner or team, and the unassigned
/// pool. Accepts a Lead id or a Student id (walked back to its Lead). A lead
/// of another tenant is never reachable, like a missing one (ADR 0030).
pub async fn staff_can_reach_lead(
    graph: &Graph,
    staff: &AdminAuth,
    lead_or_student_id: &str,
) -> Result<bool, (StatusCode, String)> {
    if !staff.lead_scoped() {
        return Ok(true);
    }
    let q = Query::new(
        "MATCH (l:Lead) WHERE (l.lead_id = $id \
            OR EXISTS { MATCH (l)-[:HAS_STUDENT]->(:Student {studentId:$id}) }) \
           AND coalesce(l.tenant_id, $legacy) = $tenant \
         WITH l LIMIT 1 \
         OPTIONAL MATCH (me:MarketingOwner) WHERE toLower(me.email) = toLower($email) \
         OPTIONAL MATCH (mu:User) WHERE toLower(mu.email) = toLower($email) \
           AND coalesce(mu.tenantId, $legacy) = $legacy \
         WITH l, head(collect(me)) AS me, head(collect(mu)) AS mu \
         WITH l, coalesce(me.owner_id, '') AS ownerId, \
              coalesce(me.team_ids, []) + coalesce(mu.staffTeamIds, []) AS teams \
         OPTIONAL MATCH (lo:MarketingOwner {owner_id: l.reference_owner_id}) \
         OPTIONAL MATCH (au:User) \
           WHERE toLower(au.email) = toLower(coalesce(l.assigned_admin_email, '')) \
             AND coalesce(au.tenantId, $legacy) = $legacy \
         RETURN max(CASE WHEN \
              toLower(coalesce(l.assigned_admin_email, '')) = toLower($email) \
              OR (ownerId <> '' AND coalesce(l.reference_owner_id, '') = ownerId) \
              OR (size(teams) > 0 AND any(t IN coalesce(lo.team_ids, []) WHERE t IN teams)) \
              OR (size(teams) > 0 AND any(t IN coalesce(au.staffTeamIds, []) WHERE t IN teams)) \
              OR (coalesce(l.reference_code, l.referral_code, '') = '' \
                  AND coalesce(l.reference_owner_id, '') = '' \
                  AND coalesce(l.assigned_admin_email, '') = '') \
              THEN 1 ELSE 0 END) = 1 AS allowed"
            .to_string(),
    )
    .param("id", lead_or_student_id.to_string())
    .param("email", staff.email.clone())
    .param("tenant", staff.tenant.clone())
    .param("legacy", tenancy::LEGACY_TENANT_ID);
    let unavailable = |e: neo4rs::Error| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            ServiceError::failed("staff scope lookup")(e).into_public(),
        )
    };
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    Ok(rows
        .next()
        .await
        .map_err(unavailable)?
        .and_then(|row| row.get::<bool>("allowed"))
        .unwrap_or(false))
}

/// Whether a Lead (or a Student's Lead) of `tenant` has this id; a lead of
/// another tenant answers like a missing one (ADR 0029).
pub async fn lead_in_tenant(
    graph: &Graph,
    lead_or_student_id: &str,
    tenant: &str,
) -> Result<bool, (StatusCode, String)> {
    let q = Query::new(
        "MATCH (l:Lead) WHERE (l.lead_id = $id \
            OR EXISTS { MATCH (l)-[:HAS_STUDENT]->(:Student {studentId:$id}) }) \
           AND coalesce(l.tenant_id, $legacy) = $tenant \
         RETURN count(l) > 0 AS found"
            .to_string(),
    )
    .param("id", lead_or_student_id.to_string())
    .param("tenant", tenant.to_string())
    .param("legacy", tenancy::LEGACY_TENANT_ID);
    let unavailable = |e: neo4rs::Error| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            ServiceError::failed("lead tenant lookup")(e).into_public(),
        )
    };
    let mut rows = graph.execute(q).await.map_err(unavailable)?;
    Ok(rows
        .next()
        .await
        .map_err(unavailable)?
        .and_then(|row| row.get::<bool>("found"))
        .unwrap_or(false))
}

/// Roles allowed to APPROVE money: finance, admissions managers and owner.
/// Marketing (any level) and admissions staff can submit evidence via
/// `require_staff`, never confirm it; the reviewer must also differ from
/// whoever uploaded the proof (enforced in the review service).
const FINANCE_APPROVE_ROLES: &[&str] = &[
    "finance_admin",
    "finance_approver",
    "admissions_admin",
    "admissions_manager",
    "owner",
];

/// Roles allowed to VIEW the payment review queue/detail/proofs. Superset of
/// the approve roles.
const FINANCE_VIEW_ROLES: &[&str] = &[
    "finance_admin",
    "finance_approver",
    "owner",
    "admissions_admin",
    "admissions_manager",
];

/// Role-aware finance gate. `approve = true` for the money-mutating review
/// endpoint; `false` for read surfaces (queue, detail, proof download).
/// Accepts the ADMIN_EMAILS allowlist OR a matching active role from the
/// shared graph — so finance staff work from their role alone, without
/// needing an env-var entry per person.
pub async fn require_finance(
    graph: &Graph,
    headers: &HeaderMap,
    jwt_secret: &str,
    approve: bool,
) -> Result<AdminAuth, (StatusCode, String)> {
    let claims = staff_claims_from_bearer(headers, jwt_secret)?;
    let email = match claims.email.clone() {
        Some(email) if !email.trim().is_empty() => email,
        _ => resolve_email_for_subject(graph, &claims.sub)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.into_public()))?
            .ok_or_else(|| {
                (
                    StatusCode::UNAUTHORIZED,
                    "Token missing email claim".to_string(),
                )
            })?,
    };
    let tenant = staff_tenant(graph, headers, &claims.sub).await?;

    use crate::repositories::canonical_staff_repository::{resolve_staff, CanonicalStaff};
    match resolve_staff(graph, &claims.sub)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.into_public()))?
    {
        CanonicalStaff::Active { id, roles } => {
            if claims
                .staff_member_id
                .as_ref()
                .is_some_and(|expected| expected != &id)
            {
                return Err((StatusCode::FORBIDDEN, "Staff identity mismatch".into()));
            }
            if finance_roles_allowed(&roles, approve) {
                return Ok(AdminAuth::by_role(email, staff_roles(roles), tenant));
            }
            if capability_opens(
                graph,
                headers,
                &claims,
                Gate::finance(approve),
                Some(&id),
                &tenant,
            )
            .await
            {
                return Ok(AdminAuth::by_capability(email, staff_roles(roles), tenant));
            }
            return Err((StatusCode::FORBIDDEN, "Finance access required".into()));
        }
        CanonicalStaff::Denied => {
            if capability_opens(
                graph,
                headers,
                &claims,
                Gate::finance(approve),
                None,
                &tenant,
            )
            .await
            {
                return Ok(AdminAuth::by_capability(email, Vec::new(), tenant));
            }
            return Err((StatusCode::FORBIDDEN, "Finance access required".into()));
        }
        CanonicalStaff::NotLinked if claims.staff_member_id.is_some() => {
            return Err((StatusCode::FORBIDDEN, "Staff identity unavailable".into()))
        }
        CanonicalStaff::NotLinked => {}
    }

    if !in_staff_namespace(graph, &claims.sub).await? {
        return Err((StatusCode::FORBIDDEN, "Finance access required".to_string()));
    }
    if !approve && is_admin_email(&email) {
        return Ok(AdminAuth::owner(email, tenant));
    }

    let roles = staff_roles_for_email(graph, &email).await?;
    if finance_roles_allowed(&roles, approve) {
        return Ok(AdminAuth::by_role(email, staff_roles(roles), tenant));
    }
    Err((
        StatusCode::FORBIDDEN,
        if approve {
            "Finance approval access required".to_string()
        } else {
            "Finance access required".to_string()
        },
    ))
}

fn finance_roles_allowed(roles: &[String], approve: bool) -> bool {
    let allowed: &[&str] = if approve {
        FINANCE_APPROVE_ROLES
    } else {
        FINANCE_VIEW_ROLES
    };
    roles.iter().any(|role| allowed.contains(&role.as_str()))
}

/// ADR 0018 slice 6, asked only after the role check denied. Only Auth's
/// `staff-api+jwt` whose User links to exactly the Staff Member it names may ask
/// SIS; `linked` is that member's id when the caller already resolved it. Off,
/// unreachable or failing SIS, and any other identity, keep today's denial.
async fn capability_opens(
    graph: &Graph,
    headers: &HeaderMap,
    claims: &Claims,
    gate: Gate,
    linked: Option<&str>,
    tenant: &str,
) -> bool {
    if !capabilities::enabled() {
        return false;
    }
    let (Some(token), Some(staff)) = (canonical_bearer(headers), claims.staff_member_id.as_deref())
    else {
        return false;
    };
    let linked = match linked {
        Some(id) => Some(id.to_string()),
        None => crate::repositories::canonical_staff_repository::sole_member(graph, &claims.sub)
            .await
            .ok()
            .flatten(),
    };
    if linked.as_deref() != Some(staff) {
        return false;
    }
    let answer = capabilities::held(&token, gate.codes()).await;
    capabilities::decide(false, Some(staff), gate, tenant, Some(&answer))
}

/// The request's tenant for a staff caller: one of its home tenants
/// (`StaffMember.tenantIds`, or `TENANT-001` for members saved before ADR 0029
/// and for legacy allowlist accounts, the Auth T3 rule). Staff hosts are shared,
/// so a host of another tenant is ignored, never followed (ADR 0030).
async fn staff_tenant(
    graph: &Graph,
    headers: &HeaderMap,
    subject: &str,
) -> Result<String, (StatusCode, String)> {
    let home = crate::repositories::canonical_staff_repository::home_tenants(graph, subject)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.into_public()))?;
    Ok(tenancy::current().for_staff(headers, &home).await?)
}

/// The module guard's up-front check (ADR 0029 Decision 9): resolve a staff caller's tenant so a disabled module is
/// refused before the handler runs. Any failure is left to the handler's own authentication.
pub async fn resolve_staff_tenant(graph: &Graph, headers: &HeaderMap, jwt_secret: &str) {
    if let Ok(claims) = staff_claims_from_bearer(headers, jwt_secret) {
        let _ = staff_tenant(graph, headers, &claims.sub).await;
    }
}

/// The bearer, only when it is Auth's typed staff credential (already verified
/// by `staff_claims_from_bearer`); legacy session tokens never ask SIS.
fn canonical_bearer(headers: &HeaderMap) -> Option<String> {
    let token = bearer_from(headers)?;
    let header = jsonwebtoken::decode_header(&token).ok()?;
    (header.typ.as_deref() == Some("staff-api+jwt")).then_some(token)
}

/// Legacy staff roles and `ADMIN_EMAILS` are keyed by email in TENANT-001's
/// namespace: a parent User of another tenant with the same email holds none of
/// them (ADR 0029 Decision 15). A sub without a User node keeps today's behaviour.
async fn in_staff_namespace(graph: &Graph, sub: &str) -> Result<bool, (StatusCode, String)> {
    let q = Query::new(
        "OPTIONAL MATCH (u:User {id: $sub}) \
         RETURN count(CASE WHEN coalesce(u.tenantId, 'TENANT-001') <> 'TENANT-001' THEN 1 END) = 0 AS ok"
            .to_string(),
    )
    .param("sub", sub.to_string());
    let failed = |e: neo4rs::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            ServiceError::failed("staff namespace lookup")(e).into_public(),
        )
    };
    let mut res = graph.execute(q).await.map_err(failed)?;
    Ok(res
        .next()
        .await
        .map_err(failed)?
        .and_then(|row| row.get::<bool>("ok"))
        .unwrap_or(false))
}

/// Active staff roles for an email from the shared graph (empty when the
/// StaffProfile is suspended — deactivation bites here too).
async fn staff_roles_for_email(
    graph: &Graph,
    email: &str,
) -> Result<Vec<String>, (StatusCode, String)> {
    let q = Query::new(
        "MATCH (u:User) WHERE toLower(u.email) = toLower($email) AND coalesce(u.tenantId, 'TENANT-001') = 'TENANT-001' \
         OPTIONAL MATCH (u)-[:STAFF_PROFILE]->(s:StaffProfile) \
         RETURN CASE WHEN s IS NOT NULL AND s.status = 'suspended' THEN [] \
                     ELSE coalesce(u.marketingRoles, u.roles, []) END AS roles LIMIT 1"
            .to_string(),
    )
    .param("email", email.to_string());
    let mut res = graph.execute(q).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            ServiceError::failed("staff role lookup")(e).into_public(),
        )
    })?;
    Ok(res
        .next()
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ServiceError::failed("staff role row")(e).into_public(),
            )
        })?
        .and_then(|row| row.get::<Vec<String>>("roles"))
        .unwrap_or_default())
}

/// Resolve legacy Lead or Student request identifiers before any payment mutation.
pub async fn owns_admission(
    graph: &Graph,
    parent: &ParentAuth,
    id: &str,
    tenant_id: &str,
) -> Result<bool, ServiceError> {
    let mut rows = graph
        .execute(
            Query::new(
                "MATCH (l:Lead {tenant_id:$tenant_id}) WHERE l.lead_id IN $owned \
         OPTIONAL MATCH (l)-[:HAS_STUDENT]->(s:Student) \
         WITH l, collect(s.studentId) AS children \
         WHERE l.lead_id = $id OR $id IN children RETURN l.lead_id AS id LIMIT 2"
                    .into(),
            )
            .param("owned", parent.lead_ids.clone())
            .param("tenant_id", tenant_id.to_string())
            .param("id", id.to_string()),
        )
        .await
        .map_err(|_| "Payment authorization unavailable".to_string())?;
    let found = rows
        .next()
        .await
        .map_err(|_| "Payment authorization unavailable".to_string())?
        .is_some();
    let duplicate = rows
        .next()
        .await
        .map_err(|_| "Payment authorization unavailable".to_string())?
        .is_some();
    Ok(found && !duplicate)
}

pub fn owns_lead(auth: &ParentAuth, lead_id: Option<&str>) -> bool {
    let Some(lead_id) = lead_id else {
        return false;
    };
    auth.lead_ids.iter().any(|id| id == lead_id)
}

fn staff_claims_from_bearer(
    headers: &HeaderMap,
    parent_secret: &str,
) -> Result<Claims, (StatusCode, String)> {
    let token = bearer_from(headers).ok_or((StatusCode::UNAUTHORIZED, "Missing bearer".into()))?;
    let header = jsonwebtoken::decode_header(&token)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid bearer".into()))?;
    if header.typ.as_deref() != Some("staff-api+jwt") {
        let claims = claims_from_bearer(headers, parent_secret)?;
        // A lead session is an applicant: its Lead.email is typed and
        // unproven, so it never reaches the email allowlist or staff roles.
        if claims.sub.starts_with("LEAD-") {
            return Err((StatusCode::FORBIDDEN, "Staff access required".into()));
        }
        return Ok(claims);
    }
    let (key, issuer) = crate::config::config::staff_downstream_settings(parent_secret)
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.into_public()))?;
    let typed = crate::utils::jwt::decode_staff_api_claims(&token, &key, &issuer)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid staff credential".into()))?;
    Ok(Claims {
        sub: typed.sub,
        staff_member_id: Some(typed.staff_member_id),
        _exp: typed.exp as usize,
        email: None,
        scope: Some(typed.scope),
        admission_id: None,
    })
}

fn claims_from_bearer(
    headers: &HeaderMap,
    jwt_secret: &str,
) -> Result<Claims, (StatusCode, String)> {
    let Some(token) = bearer_from(headers) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Missing or invalid Authorization header".to_string(),
        ));
    };
    decode_session_claims(&token, jwt_secret).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            "Invalid or expired token".to_string(),
        )
    })
}

fn bearer_from(headers: &HeaderMap) -> Option<String> {
    headers
        .get("Authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_admin_email(email: &str) -> bool {
    let allowed = crate::config::config::admin_emails();
    let requester = email.to_lowercase();
    allowed
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .any(|e| !e.is_empty() && e == requester)
}

/// The parent's leads as `(lead id, tenant)`; a lead saved before ADR 0029
/// without `tenant_id` belongs to `TENANT-001`.
async fn resolve_owned_leads(
    graph: &Graph,
    claims: &Claims,
) -> Result<(Option<String>, Vec<(String, String)>), ServiceError> {
    let (cypher, key) = if claims.sub.starts_with("LEAD-") {
        (
            "MATCH (seed:Lead {lead_id: $seed}) \
             OPTIONAL MATCH (u:User)-[:HAS_APPLICATION]->(seed) \
               WHERE coalesce(u.tenantId, $legacy) = coalesce(seed.tenant_id, $legacy) \
             OPTIONAL MATCH (u)-[:HAS_APPLICATION]->(l:Lead) \
               WHERE coalesce(u.tenantId, $legacy) = coalesce(l.tenant_id, $legacy) \
             WITH seed, collect(DISTINCT l) AS linked \
             WITH seed.email AS email, CASE WHEN size(linked) = 0 THEN [seed] ELSE linked END AS leads \
             RETURN email, [x IN leads | x.lead_id] AS ids, \
                    [x IN leads | coalesce(x.tenant_id, $legacy)] AS tenants",
            "seed",
        )
    } else {
        (
            "MATCH (u:User {id: $seed}) \
             OPTIONAL MATCH (u)-[:HAS_APPLICATION]->(l:Lead) \
               WHERE coalesce(u.tenantId, $legacy) = coalesce(l.tenant_id, $legacy) \
             WITH u.email AS email, collect(DISTINCT l) AS leads \
             RETURN email, [x IN leads | x.lead_id] AS ids, \
                    [x IN leads | coalesce(x.tenant_id, $legacy)] AS tenants",
            "user",
        )
    };
    let q = Query::new(cypher.to_string())
        .param("seed", claims.sub.clone())
        .param("legacy", tenancy::LEGACY_TENANT_ID);
    let mut res = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed(if key == "seed" {
            "lead auth lookup"
        } else {
            "user auth lookup"
        }))?;
    let Some(row) = res
        .next()
        .await
        .map_err(ServiceError::failed("lead auth row"))?
    else {
        return Ok((claims.email.clone(), Vec::new()));
    };
    let email = row.get::<String>("email");
    let email = if key == "seed" {
        email
    } else {
        email.or_else(|| claims.email.clone())
    };
    let ids = row.get::<Vec<String>>("ids").unwrap_or_default();
    let tenants = row.get::<Vec<String>>("tenants").unwrap_or_default();
    Ok((email, ids.into_iter().zip(tenants).collect()))
}

async fn resolve_email_for_subject(
    graph: &Graph,
    subject: &str,
) -> Result<Option<String>, ServiceError> {
    if subject.starts_with("LEAD-") {
        let q =
            Query::new("MATCH (l:Lead {lead_id: $id}) RETURN l.email AS email LIMIT 1".to_string())
                .param("id", subject.to_string());
        let mut res = graph
            .execute(q)
            .await
            .map_err(ServiceError::failed("lead email lookup"))?;
        return Ok(res
            .next()
            .await
            .map_err(ServiceError::failed("lead email row"))?
            .and_then(|row| row.get::<String>("email")));
    }

    let q = Query::new("MATCH (u:User {id: $id}) RETURN u.email AS email LIMIT 1".to_string())
        .param("id", subject.to_string());
    let mut res = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("user email lookup"))?;
    Ok(res
        .next()
        .await
        .map_err(ServiceError::failed("user email row"))?
        .and_then(|row| row.get::<String>("email")))
}

#[cfg(test)]
mod tests {
    use super::{finance_roles_allowed, staff_roles, AdminAuth};

    fn roles(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    /// Matrix 2026-10-06: finance, admissions managers and owner approve
    /// money; marketing and admissions staff never do.
    #[test]
    fn money_approval_follows_the_role_matrix() {
        for role in [
            "finance_approver",
            "finance_admin",
            "admissions_manager",
            "admissions_admin",
            "owner",
        ] {
            assert!(finance_roles_allowed(&roles(&[role]), true), "{role}");
            assert!(finance_roles_allowed(&roles(&[role]), false), "{role}");
        }
        for role in [
            "admissions_staff",
            "marketing_staff",
            "marketing_manager",
            "parent",
        ] {
            assert!(!finance_roles_allowed(&roles(&[role]), true), "{role}");
            assert!(!finance_roles_allowed(&roles(&[role]), false), "{role}");
        }
    }

    #[test]
    fn only_staff_roles_survive_and_marketing_staff_are_lead_scoped() {
        assert!(staff_roles(roles(&["parent", "student", " "])).is_empty());
        assert_eq!(
            staff_roles(roles(&["parent", "marketing_staff"])),
            roles(&["marketing_staff"])
        );
        let auth = |values: &[&str]| {
            AdminAuth::by_role("staff@example.test".into(), roles(values), "T".into())
        };
        assert!(auth(&["marketing_staff"]).lead_scoped());
        assert!(!auth(&["marketing_staff", "finance_approver"]).lead_scoped());
        assert!(!auth(&["marketing_manager"]).lead_scoped());
        assert!(!AdminAuth::owner("o@example.test".into(), "T".into()).lead_scoped());
        // A tenant-wide capability holder reaches leads like admissions staff.
        assert!(
            !AdminAuth::by_capability("c@example.test".into(), vec![], "T".into()).lead_scoped()
        );
        assert!(!AdminAuth::by_capability(
            "c@example.test".into(),
            roles(&["marketing_staff"]),
            "T".into()
        )
        .lead_scoped());
    }

    /// ADR 0018 slice 6 day-one equality: without a held capability (not asked,
    /// empty answer, SIS off or failing) every role gets exactly today's answer
    /// from the finance and assisted-submit gates.
    #[test]
    fn without_held_capabilities_every_role_keeps_todays_answer() {
        use crate::utils::capabilities::{decide, Gate, Held, Unavailable};
        let answers = [
            None,
            Some(Ok(Held {
                staff_member_id: "staff-1".into(),
                capabilities: Default::default(),
            })),
            Some(Err(Unavailable::Off)),
            Some(Err(Unavailable::Failed)),
        ];
        let all = [
            "owner",
            "school_admin",
            "principal",
            "teacher",
            "finance_admin",
            "finance_approver",
            "admissions_staff",
            "admissions_manager",
            "admissions_admin",
            "marketing_staff",
            "marketing_manager",
            "parent",
            "",
        ];
        for role in all {
            let held = roles(&[role]);
            for answer in &answers {
                for approve in [false, true] {
                    let today = finance_roles_allowed(&held, approve);
                    assert_eq!(
                        decide(
                            today,
                            Some("staff-1"),
                            Gate::finance(approve),
                            "TENANT-001",
                            answer.as_ref()
                        ),
                        today,
                        "{role} approve={approve}"
                    );
                }
                let today = !staff_roles(held.clone()).is_empty();
                assert_eq!(
                    decide(
                        today,
                        Some("staff-1"),
                        Gate::AssistedSubmit,
                        "TENANT-001",
                        answer.as_ref()
                    ),
                    today,
                    "{role} assisted"
                );
            }
        }
    }
}
