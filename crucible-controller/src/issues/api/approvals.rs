//! The approval queue: what is waiting on a human.

use crate::api::dto::*;
use crate::api::state::*;
use crate::response::{ApiError, Json};
use axum::extract::State;

#[utoipa::path(
    get,
    path = "/api/approvals",
    responses(
        (status = 200, description = "Approval queue: pending pack imports", body = ApprovalsDto)
    )
)]
pub(crate) async fn get_approvals(
    State(state): State<ApiState>,
) -> Result<Json<ApprovalsDto>, ApiError> {
    let imports = crate::playbooks::imports::pending(state.db.pool()).await?;
    Ok(Json(ApprovalsDto {
        pending_imports: imports.into_iter().map(PendingImportDto::from).collect(),
    }))
}
