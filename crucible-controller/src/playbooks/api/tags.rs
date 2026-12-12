use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::dto::unprocessable;
use crate::api::state::{ApiError, ApiResult, ApiState, ErrorBody, Json};
use crate::authz::Caller;
use crate::authz::action::Verb;
use crate::identity::session::Identity;
use crate::playbooks::tags::Tags;

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetPlaybookTags {
    pub tags: Vec<String>,
    pub expected_tags: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct PlaybookTags {
    pub tags: Vec<String>,
}

enum Target {
    Registered(String),
    Draft(String),
}

#[utoipa::path(
    put, path = "/api/playbooks/{id}/tags",
    params(("id" = String, Path)), request_body = SetPlaybookTags,
    responses(
        (status = 200, description = "Tags saved", body = PlaybookTags),
        (status = 403, description = "Update permission required", body = ErrorBody),
        (status = 404, description = "Playbook not found", body = ErrorBody),
        (status = 409, description = "Tags or ownership changed; reload before saving", body = ErrorBody),
        (status = 422, description = "Invalid tags", body = ErrorBody)
    )
)]
pub(crate) async fn set_playbook_tags(
    State(state): State<ApiState>,
    identity: Identity,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<SetPlaybookTags>,
) -> ApiResult<Response> {
    save(&state, &caller, &identity, Target::Registered(id), body).await
}

#[utoipa::path(
    put, path = "/api/playbook-drafts/{id}/tags",
    params(("id" = String, Path)), request_body = SetPlaybookTags,
    responses(
        (status = 200, description = "Tags saved", body = PlaybookTags),
        (status = 403, description = "Update permission required", body = ErrorBody),
        (status = 404, description = "Draft not found", body = ErrorBody),
        (status = 409, description = "Draft retired, or tags or ownership changed", body = ErrorBody),
        (status = 422, description = "Invalid tags", body = ErrorBody)
    )
)]
pub(crate) async fn set_draft_tags(
    State(state): State<ApiState>,
    identity: Identity,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<SetPlaybookTags>,
) -> ApiResult<Response> {
    save(&state, &caller, &identity, Target::Draft(id), body).await
}

async fn save(
    state: &ApiState,
    caller: &Caller,
    identity: &Identity,
    target: Target,
    body: SetPlaybookTags,
) -> ApiResult<Response> {
    let (id, owner, query, kind) = match target {
        Target::Registered(id) => {
            let row = match crate::playbooks::api::registry::readable_playbook(
                state,
                caller,
                &id,
                Verb::Update,
            )
            .await
            {
                Ok(row) => row,
                Err(refused) => return Ok(refused),
            };
            (
                id,
                row.owner,
                "UPDATE playbooks SET tags = $2, updated_at = $4 WHERE id = $1 AND tags = $3 AND owner = $5",
                "playbook",
            )
        }
        Target::Draft(id) => {
            let row = match crate::playbooks::api::drafts::readable_draft(
                state,
                caller,
                &id,
                Verb::Update,
            )
            .await
            {
                Ok(row) => row,
                Err(refused) => return Ok(refused),
            };
            if row.retired_at.is_some() {
                return Ok((
                    StatusCode::CONFLICT,
                    Json(ErrorBody::new(format!(
                        "draft {id} is retired; its tags are read-only"
                    ))),
                )
                    .into_response());
            }
            (
                id,
                row.owner,
                "UPDATE playbook_drafts SET tags = $2, updated_at = $4 WHERE id = $1 AND tags = $3 AND owner = $5 AND retired_at IS NULL",
                "draft",
            )
        }
    };
    let tags = match Tags::parse(body.tags) {
        Ok(tags) => tags,
        Err(error) => return Ok(unprocessable(error.to_string())),
    };
    let expected = match Tags::parse(body.expected_tags) {
        Ok(tags) => tags,
        Err(error) => return Ok(unprocessable(error.to_string())),
    };
    let updated = sqlx::query(query)
        .bind(&id)
        .bind(tags.values())
        .bind(expected.values())
        .bind(crate::clock::now_rfc3339())
        .bind(owner.to_string())
        .execute(state.db.pool())
        .await
        .context("saving playbook tags")
        .map_err(ApiError::from)?;
    if updated.rows_affected() == 0 {
        return Ok((
            StatusCode::CONFLICT,
            Json(ErrorBody::new(format!(
                "{kind} {id} changed; reload its tags before saving"
            ))),
        )
            .into_response());
    }
    state
        .audit(
            crate::event_log::Event::now(
                &format!("{kind}:{id}"),
                "tags",
                "updated",
                Some("tags updated"),
                None,
            )
            .by(identity.as_deref()),
            "set_playbook_tags",
        )
        .await;
    Ok(Json(PlaybookTags {
        tags: tags.values().to_vec(),
    })
    .into_response())
}
