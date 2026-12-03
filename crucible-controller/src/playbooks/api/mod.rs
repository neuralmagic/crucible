//! The playbook slice's HTTP handlers, mounted by [`crate::api`].

pub(crate) mod admission;
pub(crate) mod blueprints;
pub(crate) mod drafts;
pub(crate) mod images;
pub(crate) mod import;
pub(crate) mod providers;
pub(crate) mod registry;
pub(crate) mod saver;
pub(crate) mod watchdog;

/// The draft row when the caller may use it at `verb`, or the refusal response.
#[allow(clippy::result_large_err)]
pub(crate) async fn readable_draft(
    state: &crate::api::state::ApiState,
    caller: &crate::authz::Caller,
    id: &str,
    verb: crate::authz::action::Verb,
) -> Result<crate::playbooks::drafts::DraftRow, axum::response::Response> {
    let row = crate::playbooks::drafts::get(state.db.pool(), id)
        .await
        .map_err(|e| {
            axum::response::IntoResponse::into_response(crate::api::state::ApiError::from(e))
        })?;
    crate::authz::owner::decide_row(
        state,
        caller,
        crate::authz::action::ResourceType::PlaybookDraft,
        id,
        verb,
        row,
        |r| r.owner.clone(),
    )
    .await
    .map_err(axum::response::IntoResponse::into_response)
}
