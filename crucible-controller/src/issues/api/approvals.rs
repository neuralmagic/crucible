//! Approval-queue and scope-evidence reads: what is waiting on a human and the trail behind it.

use crate::api::dto::*;
use crate::api::state::*;
use axum::extract::State;

#[utoipa::path(
    get,
    path = "/api/approvals",
    responses(
        (status = 200, description = "Approval queue: scope packs awaiting approval, pending pack imports, and kept-candidate PRs awaiting review", body = ApprovalsDto)
    )
)]
pub(crate) async fn get_approvals(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
) -> Result<Json<ApprovalsDto>, ApiError> {
    let imports = crate::playbooks::imports::pending(state.db.pool()).await?;
    let _ = caller;
    let (awaiting, prs): (
        Vec<crate::issues::model::AwaitingApproval>,
        Vec<crate::issues::model::KeptPr>,
    ) = (Vec::new(), Vec::new());
    Ok(Json(ApprovalsDto {
        awaiting_approval: awaiting
            .into_iter()
            .map(AwaitingApprovalDto::from)
            .collect(),
        pending_imports: imports.into_iter().map(PendingImportDto::from).collect(),
        kept_prs: prs.into_iter().map(KeptPrDto::from).collect(),
    }))
}
