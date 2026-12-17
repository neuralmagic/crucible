use crate::dto::dto;
use crate::response::{ApiError, ApiResult, ErrorBody, FieldError, Json, ValidationErrorBody};

use crate::api::state::*;

use crate::launches::api::{Owner, Placement, missing};

use crate::launches::tracker::TrackerKind;

use crate::launches::watches::Watch;

use crate::model::Trigger;

use crate::playbooks::api::admission::{Admissible, AuthorizedLaunch, LaunchRequest, admit_pack};

use crate::playbooks::registry::PlaybookRow;

use axum::extract::{Path, State};

use axum::http::StatusCode;

use axum::response::{IntoResponse, Response};

use serde::{Deserialize, Serialize};

use utoipa::ToSchema;

dto! {
    /// One tracker watch: what it launches, what it sweeps, and how its last sweeps went.
    pub struct WatchDto: From<w: Watch> {
        pub id: String,
        pub playbook: String,
        pub adopted_repo: Option<String>,
        pub adopted_path: Option<String>,
        pub adopted_rev: Option<String>,
        /// The `tree1:` digest of the adopted pack; null for a row adopted before trees were
        /// recorded.
        pub adopted_tree_digest: Option<String>,
        /// The values every launch carries, besides the item's key.
        #[schema(value_type = Object)]
        pub params: serde_json::Value,
        pub schema_digest: String,
        #[serde(flatten)]
        pub bounds: crate::model::LaunchBoundsWire,
        /// The tracker swept (`jira`).
        pub tracker: String,
        /// The query in the tracker's native language.
        pub query: String,
        /// The playbook param a matching item's identifier is passed as.
        pub key_param: String,
        /// The update time the next sweep searches from, RFC 3339. Items updated before it never
        /// launch automatically.
        pub watermark: String,
        pub enabled: bool,
        pub last_swept_at: Option<String>,
        pub last_launched_at: Option<String>,
        /// Sweeps that did not launch since the last one that did.
        pub consecutive_failures: i64,
        pub created_by: Option<String>,
        /// The principal this watch's launches run under.
        pub owner_principal: Option<String>,
        pub dispatch_target: Option<String>,
        pub agent_provider: Option<String>,
        pub agent_model: Option<String>,
        pub created_at: String,
        pub updated_at: String,
    }
}

dto! {
    /// One item a watch launched.
    pub struct WatchHitDto: From<h: crate::launches::watches::Hit> {
        pub item_id: String,
        /// The item's update time when it was launched, RFC 3339.
        pub item_updated_at: String,
        pub launch_key: String,
        pub launched_at: String,
    }
}

/// A watch's trigger and the authorization it launches with. The same body creates a watch and
/// replaces one: a PUT is the whole watch, so an edit can never leave half the old authorization
/// behind.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct WatchBody {
    /// The principal to own it: `user:<login>` or `team:<slug>` the caller acts as; absent means
    /// the caller.
    owner: Option<String>,
    /// The registry id every launch runs. Watches target adopted revisions only.
    playbook: String,
    /// The tracker to sweep, from `GET /api/watches/trackers`.
    tracker: String,
    /// The query in the tracker's native language (JQL for Jira). Ordering is the sweep's.
    query: String,
    /// The playbook param the matching item's identifier is passed as. Must be a declared
    /// string param; it is overlaid on `params` at each launch.
    key_param: String,
    /// The remaining param values, validated against the pack's stored schema and frozen.
    #[serde(default)]
    params: std::collections::BTreeMap<String, String>,
    #[serde(flatten)]
    bounds: crate::model::LaunchBoundsWire,
    /// The schema digest the form was rendered against, refused when the pack has moved on.
    #[serde(default)]
    schema_digest: Option<String>,
    /// An explicit watermark, RFC 3339: items updated at or after it launch. Absent starts at now
    /// on create and keeps the stored watermark on replace.
    #[serde(default)]
    since: Option<String>,
    /// Absent ⇒ enabled.
    #[serde(default = "yes")]
    enabled: bool,
    /// Which cluster every launch dispatches onto, from `GET /api/dispatch-targets`. Absent
    /// selects the controller's configured default.
    #[serde(default)]
    dispatch_target: Option<String>,
    /// Which registered inference provider every launch's agent runs against. Absent resolves
    /// through the configured defaults at dispatch.
    #[serde(default)]
    provider: Option<String>,
    /// The model to ask that provider for. Free text; absent takes the provider's own default.
    #[serde(default)]
    model: Option<String>,
}

impl WatchBody {
    fn placement(&self) -> Placement<'_> {
        Placement {
            dispatch_target: self.dispatch_target.as_deref(),
            provider: self.provider.as_deref(),
            model: self.model.as_deref(),
        }
    }

    fn watch<'a>(
        &'a self,
        authorized: &'a AuthorizedLaunch<PlaybookRow>,
        saver: &'a crate::playbooks::api::saver::Saver,
        tracker: TrackerKind,
        since: Option<&'a str>,
    ) -> crate::launches::watches::NewWatch<'a> {
        crate::launches::watches::NewWatch {
            standing: crate::launches::api::new_standing(authorized, saver, self.enabled, false),
            tracker,
            query: &self.query,
            key_param: &self.key_param,
            since,
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct WatchEnabledBody {
    enabled: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct WatchPreviewBody {
    tracker: String,
    query: String,
    /// Count items updated at or after this RFC 3339 instant; absent counts the whole query.
    #[serde(default)]
    since: Option<String>,
}

/// What a query matches right now, so a creator sees what a watch would sweep before saving it.
#[derive(Debug, Serialize, ToSchema)]
pub struct WatchPreviewDto {
    pub tracker: String,
    pub query: String,
    /// How many items match, at or after `since` when given.
    pub matched: usize,
    /// The first matching item identifiers, oldest-updated first (at most 25).
    pub sample: Vec<String>,
}

/// The trackers a watch may name here.
#[derive(Debug, Serialize, ToSchema)]
pub struct TrackersDto {
    pub trackers: Vec<String>,
}

const PREVIEW_SAMPLE: usize = 25;

fn field_error(field: &str, message: impl Into<String>) -> FieldError {
    FieldError {
        field: field.to_string(),
        message: message.into(),
    }
}

/// Resolve the tracker a body names against what this deployment has credentials for.
fn tracker_for(
    state: &ApiState,
    name: &str,
) -> ApiResult<(TrackerKind, crate::launches::jira::JiraTracker)> {
    let kind = TrackerKind::parse(name)
        .map_err(|e| ApiError::invalid_fields(vec![field_error("tracker", e.to_string())]))?;
    let trackers = state.trackers();
    match trackers.get(kind) {
        Some(tracker) => Ok((kind, tracker.clone())),
        None => Err(ApiError::invalid_fields(vec![field_error(
            "tracker",
            format!("this controller has no {name} credentials configured"),
        )])),
    }
}

fn check_since(since: Option<&str>) -> ApiResult<Option<String>> {
    let Some(raw) = since else {
        return Ok(None);
    };
    let ts: jiff::Timestamp = raw.parse().map_err(|e| {
        ApiError::invalid_fields(vec![field_error("since", format!("not RFC 3339: {e}"))])
    })?;
    Ok(Some(ts.to_string()))
}

/// The pack's schema with the key param taken off `required`, so the stored params (everything
/// but the key) validate now while the key itself is overlaid per item at launch. The key must be
/// a declared string param: a pack that does not declare it refuses the watch now rather than at
/// its first hit.
fn schema_without_key(
    schema: &serde_json::Value,
    key_param: &str,
) -> Result<serde_json::Value, FieldError> {
    let declared = schema
        .pointer(&format!("/properties/{key_param}"))
        .and_then(|p| p.get("type"))
        .and_then(|t| t.as_str());
    match declared {
        Some("string") => {}
        Some(other) => {
            return Err(field_error(
                "key_param",
                format!("{key_param} is declared as {other}, not a string"),
            ));
        }
        None => {
            return Err(field_error(
                "key_param",
                format!("the pack declares no param named {key_param}"),
            ));
        }
    }
    let mut relaxed = schema.clone();
    if let Some(required) = relaxed.get_mut("required").and_then(|r| r.as_array_mut()) {
        required.retain(|r| r.as_str() != Some(key_param));
    }
    Ok(relaxed)
}

/// Validate a watch body: the trigger half here, the launch half through the same
/// [`admit_pack`] the form POST and the schedules use.
async fn authorize_watch(
    state: &ApiState,
    caller: &crate::authz::Caller,
    body: &WatchBody,
) -> ApiResult<(AuthorizedLaunch<PlaybookRow>, TrackerKind, Option<String>)> {
    let (kind, tracker) = tracker_for(state, &body.tracker)?;
    tracker
        .check_query(&body.query)
        .map_err(|e| ApiError::invalid_fields(vec![field_error("query", e.to_string())]))?;
    let since = check_since(body.since.as_deref())?;
    if body.params.contains_key(&body.key_param) {
        return Err(ApiError::invalid_fields(vec![field_error(
            "key_param",
            "is also given a fixed value in params; the sweep overlays it per item",
        )]));
    }
    let pack = crate::playbooks::api::registry::readable_playbook(
        state,
        caller,
        &body.playbook,
        crate::authz::action::Verb::Read,
    )
    .await?;
    let (schema, bounds) = admit_pack(
        state,
        pack.target(),
        LaunchRequest {
            params: &body.params,
            bounds: &body.bounds,
            schema_digest: body.schema_digest.as_deref(),
        },
    )
    .await?;
    let relaxed = schema_without_key(&schema, &body.key_param)
        .map_err(|f| ApiError::invalid_fields(vec![f]))?;
    let params = crate::playbooks::registry::validate_params(&relaxed, &body.params)
        .map_err(ApiError::invalid_fields)?;
    Ok((
        AuthorizedLaunch {
            choice_snapshots: serde_json::json!({}),
            pack,
            params,
            bounds,
            files: Vec::new(),
        },
        kind,
        since,
    ))
}

/// Watch a tracker query: validate it now, exactly as an immediate launch is validated, and store
/// it with the query the sweep runs. Every hit inserts an ordinary launch row.
#[utoipa::path(
    post,
    path = "/api/watches",
    request_body = WatchBody,
    responses(
        (status = 201, description = "Watch stored; it sweeps on the next discovery tick", body = WatchDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No playbook with that id", body = ErrorBody),
        (status = 409, description = "The form was rendered against a schema this playbook no longer serves", body = ErrorBody),
        (status = 422, description = "Parameter values, ceilings, the tracker, or the query were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn create_watch(
    State(state): State<ApiState>,
    groups: crate::identity::auth::Groups,
    caller: crate::authz::Caller,
    Json(body): Json<WatchBody>,
) -> ApiResult<Response> {
    let (authorized, kind, since) = authorize_watch(&state, &caller, &body).await?;
    let saver = crate::launches::api::saver(
        &state,
        &caller,
        &groups,
        Owner::New {
            asked: body.owner.as_deref(),
        },
        &authorized,
        body.placement(),
    )
    .await?;
    let stored = crate::launches::watches::create(
        state.db.pool(),
        &body.watch(&authorized, &saver, kind, since.as_deref()),
        jiff::Timestamp::now(),
    )
    .await
    .map_err(crate::launches::api::save_failed)?;
    let reason = format!(
        "playbook {} watching {} {:?} from {} as {}",
        stored.playbook,
        stored.tracker,
        stored.query,
        stored.watermark,
        stored.adopted_label()
    );
    crate::launches::api::audit(
        &state,
        Trigger::Watch,
        &stored.id,
        ("new", crate::launches::api::enabled_label(stored.enabled)),
        &reason,
        saver.actor.as_deref(),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(WatchDto::from(stored))).into_response())
}

/// `GET /api/watches` — every watch, enabled first.
#[utoipa::path(
    get,
    path = "/api/watches",
    responses((status = 200, description = "Tracker watches", body = Vec<WatchDto>))
)]
pub(crate) async fn list_watches(
    State(state): State<ApiState>,
) -> Result<Json<Vec<WatchDto>>, ApiError> {
    let rows =
        crate::launches::watches::list(state.db.pool(), crate::launches::watches::LIST_LIMIT)
            .await?;
    Ok(Json(rows.into_iter().map(WatchDto::from).collect()))
}

/// `GET /api/watches/trackers` — the trackers a watch may name on this controller.
#[utoipa::path(
    get,
    path = "/api/watches/trackers",
    responses((status = 200, description = "Configured trackers", body = TrackersDto))
)]
pub(crate) async fn list_watch_trackers(State(state): State<ApiState>) -> Json<TrackersDto> {
    Json(TrackersDto {
        trackers: state
            .trackers()
            .configured()
            .into_iter()
            .map(|k| k.as_str().to_string())
            .collect(),
    })
}

/// `GET /api/watches/{id}` — one watch, the source an edit form prefills from.
#[utoipa::path(
    get,
    path = "/api/watches/{id}",
    params(("id" = String, Path, description = "Watch id")),
    responses(
        (status = 200, description = "The watch", body = WatchDto),
        (status = 404, description = "No watch with that id", body = ErrorBody)
    )
)]
pub(crate) async fn get_watch(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<WatchDto>> {
    let row = crate::launches::watches::get(state.db.pool(), &id)
        .await?
        .ok_or_else(|| missing(Trigger::Watch, &id))?;
    Ok(Json(WatchDto::from(row)))
}

/// Replace a watch: the values, the ceilings, the query, and whether it is enabled. The failure
/// count starts over, so re-enabling an auto-disabled watch is an ordinary PUT. The watermark stays
/// where the sweep left it unless `since` is given.
#[utoipa::path(
    put,
    path = "/api/watches/{id}",
    params(("id" = String, Path, description = "Watch id")),
    request_body = WatchBody,
    responses(
        (status = 200, description = "The watch as stored", body = WatchDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No watch (or no playbook) with that id", body = ErrorBody),
        (status = 409, description = "The form was rendered against a schema this playbook no longer serves", body = ErrorBody),
        (status = 422, description = "Parameter values, ceilings, the tracker, or the query were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn update_watch(
    State(state): State<ApiState>,
    groups: crate::identity::auth::Groups,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<WatchBody>,
) -> ApiResult<Json<WatchDto>> {
    let snapshot = crate::launches::api::authorize_standing(
        &state,
        &caller,
        Trigger::Watch,
        &id,
        crate::authz::action::Verb::Update,
    )
    .await?;
    let prior = crate::launches::watches::get(state.db.pool(), &id).await?;
    let (authorized, kind, since) = authorize_watch(&state, &caller, &body).await?;
    let saver = crate::launches::api::saver(
        &state,
        &caller,
        &groups,
        Owner::Kept {
            snapshot: &snapshot,
            prior: prior.as_ref().map(Watch::terms),
        },
        &authorized,
        body.placement(),
    )
    .await?;
    let stored = crate::launches::watches::update(
        state.db.pool(),
        &id,
        &body.watch(&authorized, &saver, kind, since.as_deref()),
    )
    .await
    .map_err(crate::launches::api::save_failed)?
    .ok_or_else(|| missing(Trigger::Watch, &id))?;
    let reason = format!(
        "playbook {} rewatching {} {:?} from {} as {}",
        stored.playbook,
        stored.tracker,
        stored.query,
        stored.watermark,
        stored.adopted_label()
    );
    crate::launches::api::audit(
        &state,
        Trigger::Watch,
        &id,
        (
            "edited",
            crate::launches::api::enabled_label(stored.enabled),
        ),
        &reason,
        saver.actor.as_deref(),
    )
    .await?;
    Ok(Json(WatchDto::from(stored)))
}

/// Delete a watch so it stops sweeping. The launches it already made are ordinary runs and stay.
#[utoipa::path(
    delete,
    path = "/api/watches/{id}",
    params(("id" = String, Path, description = "Watch id")),
    responses(
        (status = 204, description = "Deleted; it will not sweep again"),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No watch with that id", body = ErrorBody)
    )
)]
pub(crate) async fn delete_watch(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    crate::launches::api::delete(&state, &caller, &identity, Trigger::Watch, &id).await
}

/// Enable or disable a watch without re-authorizing it. Enabling clears the failure count.
#[utoipa::path(
    post,
    path = "/api/watches/{id}/enabled",
    params(("id" = String, Path, description = "Watch id")),
    request_body = WatchEnabledBody,
    responses(
        (status = 200, description = "The watch as stored", body = WatchDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No watch with that id", body = ErrorBody)
    )
)]
pub(crate) async fn set_watch_enabled(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<WatchEnabledBody>,
) -> ApiResult<Json<WatchDto>> {
    crate::launches::api::set_enabled(
        &state,
        &caller,
        &identity,
        Trigger::Watch,
        &id,
        body.enabled,
    )
    .await?;
    get_watch(State(state), Path(id)).await
}

/// `GET /api/watches/{id}/hits` — the items a watch has launched, newest first.
#[utoipa::path(
    get,
    path = "/api/watches/{id}/hits",
    params(("id" = String, Path, description = "Watch id")),
    responses(
        (status = 200, description = "Launched items", body = Vec<WatchHitDto>),
        (status = 404, description = "No watch with that id", body = ErrorBody)
    )
)]
pub(crate) async fn list_watch_hits(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<WatchHitDto>>> {
    if crate::launches::watches::get(state.db.pool(), &id)
        .await?
        .is_none()
    {
        return Err(missing(Trigger::Watch, &id));
    }
    let hits =
        crate::launches::watches::hits(state.db.pool(), &id, crate::launches::watches::LIST_LIMIT)
            .await?;
    Ok(Json(hits.into_iter().map(WatchHitDto::from).collect()))
}

/// Forget that a watch launched an item, so the next sweep that finds it launches it again. This
/// is the needs-info round trip: amend the item, reset it here, and the watch picks it up.
#[utoipa::path(
    delete,
    path = "/api/watches/{id}/hits/{item}",
    params(
        ("id" = String, Path, description = "Watch id"),
        ("item" = String, Path, description = "The tracker's item identifier (`PROJ-123`)")
    ),
    responses(
        (status = 204, description = "Reset; the item is unseen again"),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No watch with that id, or it never launched that item", body = ErrorBody)
    )
)]
pub(crate) async fn reset_watch_hit(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path((id, item)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    crate::launches::api::authorize_standing(
        &state,
        &caller,
        Trigger::Watch,
        &id,
        crate::authz::action::Verb::Update,
    )
    .await?;
    if !crate::launches::watches::reset_hit(state.db.pool(), &id, &item).await? {
        return Err(ApiError::NotFound(format!(
            "watch {id:?} never launched {item:?}"
        )));
    }
    let note = format!("{item} reset; the next sweep may launch it again");
    state
        .audit(
            crate::event_log::Event::now(
                &Trigger::Watch.event_key(&id),
                "hit",
                "reset",
                Some(&note),
                Some(&item),
            )
            .by(identity.as_deref()),
            "reset_watch_hit",
        )
        .await;
    Ok(StatusCode::NO_CONTENT)
}

/// What a query matches right now, computed against the real tracker, so a creator sees what the
/// watch would sweep before saving it.
#[utoipa::path(
    post,
    path = "/api/watches/preview",
    request_body = WatchPreviewBody,
    responses(
        (status = 200, description = "The matching items", body = WatchPreviewDto),
        (status = 422, description = "The tracker or the query was refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn preview_watch(
    State(state): State<ApiState>,
    Json(body): Json<WatchPreviewBody>,
) -> ApiResult<Json<WatchPreviewDto>> {
    let (kind, tracker) = tracker_for(&state, &body.tracker)?;
    tracker
        .check_query(&body.query)
        .map_err(|e| ApiError::invalid_fields(vec![field_error("query", e.to_string())]))?;
    let since = check_since(body.since.as_deref())?;
    let hits = tracker
        .search(&body.query, since.as_deref())
        .await
        .map_err(|e| ApiError::invalid_fields(vec![field_error("query", format!("{e:#}"))]))?;
    Ok(Json(WatchPreviewDto {
        tracker: kind.as_str().to_string(),
        query: body.query,
        matched: hits.len(),
        sample: hits
            .iter()
            .take(PREVIEW_SAMPLE)
            .map(|h| h.id.clone())
            .collect(),
    }))
}
