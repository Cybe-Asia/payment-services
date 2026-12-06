use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use tracing::error;
use uuid::Uuid;

use crate::dto::update_fee_request::UpdateFeeRequest;
use crate::repositories::school_repository::SchoolLookupError;
use crate::repositories::{fee_structure_repository, school_repository};
use crate::utils::response::{fail, ok};
use crate::utils::{auth, tenancy};
use crate::AppState;

#[derive(Deserialize)]
pub struct FeeQuery {
    #[serde(default = "default_app_fee")]
    pub payment_type: String,
}

fn default_app_fee() -> String {
    "application_fee".to_string()
}

/// GET /api/v1/payments/fees/:school_code — returns the *current* fee for
/// a given school + payment_type (default: application_fee).
pub async fn get_fee_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(school_code): Path<String>,
    Query(q): Query<FeeQuery>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(graph) = state.graph.clone() else {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
    };
    // Signed-in staff read their own tenant's fee (the Admin AI tool calls in-cluster with no host); anyone else, a
    // parent bearer included, gets the fee of the host's tenant.
    let tenant = match auth::require_staff(&graph, &headers, &state.jwt_secret).await {
        Ok(staff) => staff.tenant,
        Err(_) => match tenancy::current().for_public(&headers).await {
            Ok(tenant) => tenant,
            Err(e) => {
                let (status, msg): (StatusCode, String) = e.into();
                return fail(status, &msg);
            }
        },
    };
    let school_id =
        match school_repository::find_school_id_by_code(&graph, &tenant, &school_code).await {
            Ok(Some(id)) => id,
            Ok(None) => return fail(StatusCode::NOT_FOUND, "School not found"),
            Err(e @ SchoolLookupError::Ambiguous { .. }) => {
                error!("school lookup: {e}");
                return fail(StatusCode::CONFLICT, "School code is ambiguous");
            }
            Err(e) => {
                error!("school lookup: {e}");
                return fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
            }
        };
    match fee_structure_repository::find_active(&graph, &tenant, &school_id, &q.payment_type).await
    {
        Ok(Some(fs)) => ok(fs),
        Ok(None) => fail(
            StatusCode::NOT_FOUND,
            "No active fee structure for this school and payment type",
        ),
        Err(e) => {
            error!("fee lookup: {e}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
        }
    }
}

/// PUT /api/v1/payments/fees — admin updates a fee amount. Creates a new
/// active FeeStructure version, supersedes the previous one (audit trail).
pub async fn update_fee_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<UpdateFeeRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(graph) = state.graph.clone() else {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
    };
    let admin = match auth::require_admin(&graph, &headers, &state.jwt_secret).await {
        Ok(admin) => admin,
        Err((status, msg)) => return fail(status, &msg),
    };
    let school_id = match school_repository::find_school_id_by_code(
        &graph,
        &admin.tenant,
        &payload.school_code,
    )
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "School not found"),
        Err(e @ SchoolLookupError::Ambiguous { .. }) => {
            error!("school lookup: {e}");
            return fail(StatusCode::CONFLICT, "School code is ambiguous");
        }
        Err(e) => {
            error!("school lookup: {e}");
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    let new_id = format!(
        "FEE-{}-{}-{}",
        payload.school_code,
        payload.payment_type.to_uppercase(),
        Uuid::new_v4()
    );
    match fee_structure_repository::supersede_amount(
        &graph,
        &admin.tenant,
        &school_id,
        &payload.payment_type,
        payload.amount,
        &payload.currency,
        &new_id,
    )
    .await
    {
        Ok(()) => {
            crate::handlers::payment_handler::emit_staff_audit(
                graph.clone(),
                admin.tenant.clone(),
                admin.email,
                "payment.fee.updated",
                "fee_structure",
                new_id.clone(),
            );
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "responseCode": 200,
                    "responseMessage": "success",
                    "data": {
                        "feeStructureId": new_id,
                        "schoolCode": payload.school_code,
                        "paymentType": payload.payment_type,
                        "amount": payload.amount,
                        "currency": payload.currency,
                        "status": "active"
                    }
                })),
            )
        }
        Err(e) => {
            error!("fee update: {e}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
        }
    }
}
