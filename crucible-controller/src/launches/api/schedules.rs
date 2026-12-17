use crate::dto::dto;
use crate::response::{ApiError, ApiResult, ErrorBody, FieldError, Json, ValidationErrorBody};

use crate::api::state::*;

use crate::launches::api::{Owner, Placement, missing};
use crate::launches::model::TestCursor;
use crate::launches::schedules::{FireNow, Schedule, TestFireError};

use crate::clock::stamp;
use crate::launches::schedules::cron::CronSpec;

use crate::model::Trigger;
use crate::playbooks::api::admission::{
    Admissible, AuthorizedLaunch, DraftHead, LaunchPack, LaunchRequest, admit,
};

use axum::extract::{Path, State};

use axum::http::StatusCode;

use axum::response::{IntoResponse, Response};

use serde::{Deserialize, Serialize};

use utoipa::ToSchema;

dto! {
    /// One recurring schedule: what it launches, when it recurs, and how its last firings went.
    pub struct ScheduleDto: From<s: Schedule> {
        pub id: String,
        pub playbook: String,
        /// `adopted` is an immutable Git revision; `draft_head` follows successful draft saves only
        /// when the administrator enables that development policy.
        pub target_kind: String,
        pub adopted_repo: Option<String>,
        pub adopted_path: Option<String>,
        pub adopted_rev: Option<String>,
        /// The `tree1:` digest of the adopted pack; null for a draft head, or for a row adopted
        /// before trees were recorded.
        pub adopted_tree_digest: Option<String>,
        pub eligible_draft_version: Option<i64>,
        /// The values every firing launches.
        #[schema(value_type = Object)]
        pub params: serde_json::Value,
        pub schema_digest: String,
        #[serde(flatten)]
        pub bounds: crate::model::LaunchBoundsWire,
        /// Whether a firing may advance the dedupe state.
        pub advance_dedupe: bool,
        /// The recurring-input cursor, when this schedule declares one.
        pub cursor: Option<CursorDto> = s.cursor.clone().map(CursorDto::from),
        /// What the last successful firing left a result-path cursor at; null until one lands, and
        /// then the next firing passes it as `cursor.param`. Read-only: only a completed run writes
        /// it. Null on a run-file cursor, whose value is described by `cursor_file` instead.
        pub cursor_value: Option<String> = match &s.cursor {
            Some(crate::launches::model::CursorSpec::File { .. }) => None,
            _ => s.cursor_value.clone(),
        },
        /// The stored file of a run-file cursor: its size and digest, not its body. Null until a
        /// firing lands one.
        pub cursor_file: Option<CursorFileDto> = match &s.cursor {
            Some(crate::launches::model::CursorSpec::File { .. }) => {
                s.cursor_value.as_deref().map(CursorFileDto::of)
            }
            _ => None,
        },
        pub cursor_updated_at: Option<String>,
        pub cron_expr: String,
        /// The IANA zone the expression is read in.
        pub tz: String,
        pub enabled: bool,
        /// When it fires next, UTC. Null while disabled, while a sweep holds it claimed, or when the
        /// expression has no further occurrence.
        pub next_due_at: Option<String>,
        pub last_fired_at: Option<String>,
        /// Firings that did not launch since the last one that did.
        pub consecutive_failures: i64,
        pub created_by: Option<String>,
        /// The principal this schedule's firings launch under. Null on a schedule saved before
        /// ownership was recorded.
        pub owner_principal: Option<String>,
        /// The cluster every firing dispatches to; null takes the controller default.
        pub dispatch_target: Option<String>,
        /// The inference provider every firing pins on its issue; null resolves through the configured
        /// defaults at dispatch.
        pub agent_provider: Option<String>,
        /// The model pinned alongside it; null takes the resolved provider's default.
        pub agent_model: Option<String>,
        pub created_at: String,
        pub updated_at: String,
    }
}

dto! {
    /// A schedule's cursor: what a finished firing leaves behind and how the next firing receives
    /// it. A `$.task.field` result path is passed as `param`; the pack opts in by declaring that
    /// param with an empty default. A `task/file` run-file key is written into the pack at `path`
    /// before the run starts; the pack ships its own default at that path and declares it as a
    /// `[[workspace.inject]]`. A pack that ignores either behaves exactly as it does with no cursor.
    #[derive(Clone, Deserialize)]
    pub struct CursorDto: From<c: crate::launches::model::CursorSpec> {
        /// A dotted path into the run result (`$.scan.newest_created_at`), or the key of a captured
        /// file as `GET /api/runs/{run_id}/files` lists it (`rollup/STATE.json`).
        pub from: String = c.source().to_string(),
        /// The param a result-path cursor is passed as. Refused on a run-file cursor.
        #[serde(default)]
        pub param: Option<String> = c.param().map(str::to_string),
        /// The pack-relative path a run-file cursor is written to. Refused on a result-path cursor.
        #[serde(default)]
        pub path: Option<String> = c.path().map(str::to_string),
    }
}

/// The stored file of a run-file cursor, described without its body.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CursorFileDto {
    pub bytes: u64,
    /// `sha256:<hex>` of the stored bytes.
    pub digest: String,
}

impl CursorFileDto {
    fn of(value: &str) -> Self {
        CursorFileDto {
            bytes: value.len() as u64,
            digest: crate::launches::schedules::content_digest(value.as_bytes()),
        }
    }
}

/// A schedule's recurrence and the authorization it launches with. The same body creates a
/// schedule and replaces one: a PUT is the whole schedule, so an edit can never leave half the
/// old authorization behind.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct ScheduleBody {
    /// The principal to own it: `user:<login>` or `team:<slug>` the caller acts as; absent means
    /// the caller.
    owner: Option<String>,
    /// The registry id every firing launches.
    playbook: String,
    /// `adopted` freezes the registered Git revision; `draft_head` is the development lane and
    /// resolves the latest successful save at each firing.
    #[serde(default = "adopted_target")]
    target_kind: String,
    /// The param values, validated against the pack's stored schema and frozen.
    #[serde(default)]
    params: std::collections::BTreeMap<String, String>,
    #[serde(flatten)]
    bounds: crate::model::LaunchBoundsWire,
    /// A five-field cron expression (`0 6 * * MON-FRI`).
    cron_expr: String,
    /// The IANA zone the expression is read in. Absent ⇒ `UTC`.
    #[serde(default = "utc")]
    tz: String,
    /// The schema digest the form was rendered against, refused when the pack has moved on.
    #[serde(default)]
    schema_digest: Option<String>,
    /// Whether a firing advances the dedupe state. Absent ⇒ true: a schedule is the surface that
    /// state belongs to.
    #[serde(default = "yes")]
    advance_dedupe: bool,
    /// Absent ⇒ enabled.
    #[serde(default = "yes")]
    enabled: bool,
    /// Which cluster every firing dispatches onto, from `GET /api/dispatch-targets`. Absent
    /// selects the controller's configured default.
    #[serde(default)]
    dispatch_target: Option<String>,
    /// Which registered inference provider every firing's agent runs against, from
    /// `GET /api/config/providers`. Absent resolves through the configured defaults at dispatch.
    #[serde(default)]
    provider: Option<String>,
    /// The model to ask that provider for. Free text; absent takes the provider's own default.
    #[serde(default)]
    model: Option<String>,
    /// The recurring-input cursor. Absent leaves every firing launching `params` unchanged;
    /// changing it clears the stored value, since a different field is a different cursor.
    #[serde(default)]
    cursor: Option<CursorDto>,
}

impl ScheduleBody {
    fn placement(&self) -> Placement<'_> {
        Placement {
            dispatch_target: self.dispatch_target.as_deref(),
            provider: self.provider.as_deref(),
            model: self.model.as_deref(),
        }
    }

    fn standing<'a>(
        &self,
        authorized: &'a AuthorizedLaunch<LaunchPack>,
        saver: &'a crate::playbooks::api::saver::Saver,
    ) -> crate::launches::standing::NewStanding<'a> {
        crate::launches::api::new_standing(authorized, saver, self.enabled, self.advance_dedupe)
    }
}

async fn recurring_policy_read(state: &ApiState) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
    match state.config.as_ref() {
        Some(store) => Some(store.recurring_policy_read().await),
        None => None,
    }
}

fn draft_heads_allowed(state: &ApiState) -> bool {
    state
        .config
        .as_ref()
        .is_some_and(|store| store.effective().allow_draft_head_schedules)
}

async fn authorize_image(
    state: &ApiState,
    authorized: &AuthorizedLaunch<LaunchPack>,
    saver: &crate::playbooks::api::saver::Saver,
) -> ApiResult<()> {
    let target = authorized.pack.target();
    crate::playbooks::api::registry::authorize_image(
        state,
        target.agent(),
        saver.provider.as_deref(),
        target.repo(),
    )
    .await?;
    Ok(())
}

fn utc() -> String {
    "UTC".to_string()
}

fn adopted_target() -> String {
    "adopted".to_string()
}

fn yes() -> bool {
    true
}

/// How many firings a preview returns by default, and the most it will return.
const PREVIEW_DEFAULT: usize = 5;

const PREVIEW_MAX: usize = 25;

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct SchedulePreviewBody {
    cron_expr: String,
    #[serde(default = "utc")]
    tz: String,
    /// How many firings to return (default 5, capped at 25).
    #[serde(default)]
    count: Option<usize>,
}

/// The next firings of an expression, as UTC instants.
#[derive(Debug, Serialize, ToSchema)]
pub struct SchedulePreviewDto {
    pub cron_expr: String,
    pub tz: String,
    /// The next firings, UTC, soonest first. Empty when the expression matches nothing ahead.
    pub firings: Vec<String>,
}

/// Validate a schedule body: the cron half here, the launch half through the same [`admit`] the
/// form POST and the one-shots use.
async fn authorize_schedule(
    state: &ApiState,
    caller: &crate::authz::Caller,
    body: &ScheduleBody,
) -> ApiResult<(
    AuthorizedLaunch<LaunchPack>,
    CronSpec,
    Option<crate::launches::model::CursorSpec>,
)> {
    let spec = CronSpec::parse(&body.cron_expr, &body.tz)
        .map_err(|e| ApiError::invalid_fields(vec![e]))?;
    let cursor = body
        .cursor
        .as_ref()
        .map(|c| {
            crate::launches::model::CursorSpec::parse(
                &c.from,
                c.param.as_deref(),
                c.path.as_deref(),
            )
        })
        .transpose()
        .map_err(|(field, message)| {
            ApiError::invalid_fields(vec![FieldError {
                field: field.to_string(),
                message,
            }])
        })?;
    let pack = match body.target_kind.as_str() {
        "adopted" => LaunchPack::Registered(
            crate::playbooks::api::registry::readable_playbook(
                state,
                caller,
                &body.playbook,
                crate::authz::action::Verb::Read,
            )
            .await?,
        ),
        "draft_head" => LaunchPack::Draft(draft_head(state, &body.playbook).await?),
        _ => {
            return Err(ApiError::invalid_fields(vec![FieldError {
                field: "target_kind".to_string(),
                message: "must be adopted or draft_head".to_string(),
            }]));
        }
    };
    let authorized = admit(
        state,
        pack,
        LaunchRequest {
            params: &body.params,
            bounds: &body.bounds,
            schema_digest: body.schema_digest.as_deref(),
        },
    )
    .await?;
    Ok((authorized, spec, cursor))
}

/// The draft head a `draft_head` schedule of `id` targets, when policy allows one.
async fn draft_head(state: &ApiState, id: &str) -> ApiResult<DraftHead> {
    if !draft_heads_allowed(state) {
        return Err(ApiError::invalid_fields(vec![FieldError {
            field: "target_kind".to_string(),
            message: "draft-head schedules are disabled by administrator policy".to_string(),
        }]));
    }
    let draft = match crate::playbooks::drafts::get(state.db.pool(), id).await? {
        Some(d) if d.retired_at.is_none() => d,
        Some(_) => {
            return Err(ApiError::Conflict(
                "the draft retired after graduation".to_string(),
            ));
        }
        None => return Err(ApiError::NotFound(format!("no draft {id:?}"))),
    };
    let latest = crate::playbooks::drafts::latest(state.db.pool(), id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("no draft {id:?}")))?;
    let version = latest.version;
    DraftHead::compiled(draft, latest).ok_or_else(|| {
        ApiError::invalid_fields(vec![FieldError {
            field: "playbook".to_string(),
            message: format!("draft version {version} did not compile"),
        }])
    })
}

/// Schedule a playbook: validate it now, exactly as an immediate launch is validated, and store it
/// with the expression the sweep fires it on. Every firing inserts an ordinary launch row.
#[utoipa::path(
    post,
    path = "/api/schedules",
    request_body = ScheduleBody,
    responses(
        (status = 201, description = "Schedule stored; it fires on its next due window", body = ScheduleDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No playbook with that id", body = ErrorBody),
        (status = 409, description = "The form was rendered against a schema this playbook no longer serves", body = ErrorBody),
        (status = 422, description = "Parameter values, ceilings, or the cron expression were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn create_schedule(
    State(state): State<ApiState>,
    groups: crate::identity::auth::Groups,
    caller: crate::authz::Caller,
    Json(body): Json<ScheduleBody>,
) -> ApiResult<Response> {
    let _policy_operation = recurring_policy_read(&state).await;
    let (authorized, spec, cursor) = authorize_schedule(&state, &caller, &body).await?;
    // The target is resolved against the saver, for the same reason the groups are snapshotted: a
    // firing has no session, so this save is the only authorization its dispatch will ever have.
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
    authorize_image(&state, &authorized, &saver).await?;
    let stored = state
        .schedules
        .create(
            &crate::launches::schedules::NewSchedule {
                standing: body.standing(&authorized, &saver),
                cursor: cursor.as_ref(),
                spec: &spec,
            },
            jiff::Timestamp::now(),
        )
        .await
        .map_err(crate::launches::api::save_failed)?;
    let reason = format!(
        "playbook {} scheduled on {:?} ({}) as {}",
        stored.playbook,
        stored.cron_expr,
        stored.tz,
        stored.adopted_label()
    );
    crate::launches::api::audit(
        &state,
        Trigger::Schedule,
        &stored.id,
        ("new", crate::launches::api::enabled_label(stored.enabled)),
        &reason,
        saver.actor.as_deref(),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(ScheduleDto::from(stored))).into_response())
}

/// `GET /api/schedules` — every schedule, enabled and soonest-due first.
#[utoipa::path(
    get,
    path = "/api/schedules",
    responses((status = 200, description = "Playbook schedules", body = Vec<ScheduleDto>))
)]
pub(crate) async fn list_schedules(
    State(state): State<ApiState>,
) -> Result<Json<Vec<ScheduleDto>>, ApiError> {
    let rows = state
        .schedules
        .list(crate::launches::schedules::LIST_LIMIT)
        .await?;
    Ok(Json(rows.into_iter().map(ScheduleDto::from).collect()))
}

/// `GET /api/schedules/{id}` — one schedule, the source an edit form prefills from.
#[utoipa::path(
    get,
    path = "/api/schedules/{id}",
    params(("id" = String, Path, description = "Schedule id")),
    responses(
        (status = 200, description = "The schedule", body = ScheduleDto),
        (status = 404, description = "No schedule with that id", body = ErrorBody)
    )
)]
pub(crate) async fn get_schedule(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<ScheduleDto>> {
    let row = state
        .schedules
        .get(&id)
        .await?
        .ok_or_else(|| missing(Trigger::Schedule, &id))?;
    Ok(Json(ScheduleDto::from(row)))
}

/// Replace a schedule: the values, the ceilings, the expression, and whether it is enabled. The
/// next firing is recomputed from now and the failure count starts over, so re-enabling an
/// auto-disabled schedule is an ordinary PUT.
#[utoipa::path(
    put,
    path = "/api/schedules/{id}",
    params(("id" = String, Path, description = "Schedule id")),
    request_body = ScheduleBody,
    responses(
        (status = 200, description = "The schedule as stored", body = ScheduleDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No schedule (or no playbook) with that id", body = ErrorBody),
        (status = 409, description = "The form was rendered against a schema this playbook no longer serves", body = ErrorBody),
        (status = 422, description = "Parameter values, ceilings, or the cron expression were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn update_schedule(
    State(state): State<ApiState>,
    groups: crate::identity::auth::Groups,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<ScheduleBody>,
) -> ApiResult<Json<ScheduleDto>> {
    let _policy_operation = recurring_policy_read(&state).await;
    let snapshot = crate::launches::api::authorize_standing(
        &state,
        &caller,
        Trigger::Schedule,
        &id,
        crate::authz::action::Verb::Update,
    )
    .await?;
    let prior = state.schedules.get(&id).await?;
    if body.target_kind == "draft_head"
        && body.enabled
        && !draft_heads_allowed(&state)
        && prior
            .as_ref()
            .is_some_and(|p| p.target_kind == "draft_head")
    {
        return Err(ApiError::Conflict(
            "cannot enable a draft-head schedule while adopted-only policy is active".to_string(),
        ));
    }
    let (authorized, spec, cursor) = authorize_schedule(&state, &caller, &body).await?;
    // The target is resolved against the saver, for the same reason the groups are snapshotted: a
    // firing has no session, so this save is the only authorization its dispatch will ever have.
    let saver = crate::launches::api::saver(
        &state,
        &caller,
        &groups,
        Owner::Kept {
            snapshot: &snapshot,
            prior: prior.as_ref().map(Schedule::terms),
        },
        &authorized,
        body.placement(),
    )
    .await?;
    authorize_image(&state, &authorized, &saver).await?;
    let stored = state
        .schedules
        .update(
            &id,
            &crate::launches::schedules::NewSchedule {
                standing: body.standing(&authorized, &saver),
                cursor: cursor.as_ref(),
                spec: &spec,
            },
            jiff::Timestamp::now(),
        )
        .await
        .map_err(crate::launches::api::save_failed)?
        .ok_or_else(|| missing(Trigger::Schedule, &id))?;
    let reason = format!(
        "playbook {} rescheduled on {:?} ({}) from {} to {}",
        stored.playbook,
        stored.cron_expr,
        stored.tz,
        prior
            .as_ref()
            .map_or_else(|| "draft head".to_string(), Schedule::adopted_label),
        stored.adopted_label()
    );
    crate::launches::api::audit(
        &state,
        Trigger::Schedule,
        &id,
        (
            "edited",
            crate::launches::api::enabled_label(stored.enabled),
        ),
        &reason,
        saver.actor.as_deref(),
    )
    .await?;
    Ok(Json(ScheduleDto::from(stored)))
}

/// Delete a schedule so it stops firing. The launches it already fired are ordinary runs and stay.
#[utoipa::path(
    delete,
    path = "/api/schedules/{id}",
    params(("id" = String, Path, description = "Schedule id")),
    responses(
        (status = 204, description = "Deleted; it will not fire again"),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No schedule with that id", body = ErrorBody)
    )
)]
pub(crate) async fn delete_schedule(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    crate::launches::api::delete(&state, &caller, &identity, Trigger::Schedule, &id).await
}

/// Fire a schedule now instead of at its next window. The schedule is made due and the launch
/// loop fires it as it does a cron window: the stored cursor rides in, and the run advances it.
#[utoipa::path(
    post,
    path = "/api/schedules/{id}/fire",
    params(("id" = String, Path, description = "Schedule id")),
    responses(
        (status = 202, description = "Due now; the launch loop fires it on its next pass", body = ScheduleDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No schedule with that id", body = ErrorBody),
        (status = 409, description = "The schedule is disabled, or a launch that may still advance its cursor is in flight", body = ErrorBody)
    )
)]
pub(crate) async fn fire_schedule(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    crate::launches::api::authorize_standing(
        &state,
        &caller,
        Trigger::Schedule,
        &id,
        crate::authz::action::Verb::Launch,
    )
    .await?;
    match state
        .schedules
        .fire_now(&id, jiff::Timestamp::now())
        .await?
    {
        FireNow::Due => {}
        FireNow::Missing => return Err(missing(Trigger::Schedule, &id)),
        FireNow::Disabled => {
            return Err(ApiError::Conflict(format!(
                "schedule {id:?} is disabled; enable it to fire it, or test-fire it"
            )));
        }
        FireNow::InFlight(key) => {
            return Err(ApiError::Conflict(format!(
                "schedule {id:?} still has launch {key} in flight, which may advance its cursor; \
                 fire it once that finishes, or test-fire it"
            )));
        }
    }
    let schedule = state
        .schedules
        .get(&id)
        .await?
        .ok_or_else(|| missing(Trigger::Schedule, &id))?;
    state
        .audit(
            crate::event_log::Event::now(
                &Trigger::Schedule.event_key(&id),
                "waiting",
                "due",
                Some("fired now, ahead of its window"),
                None,
            )
            .by(identity.as_deref()),
            "fire_schedule",
        )
        .await;
    state.reconcile_now.notify_one();
    Ok((StatusCode::ACCEPTED, Json(ScheduleDto::from(schedule))).into_response())
}

/// A test firing's request.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub(crate) struct TestFireBody {
    /// What the firing receives as the schedule's cursor. Absent ⇒ the stored value.
    #[serde(default)]
    cursor: TestCursor,
}

/// The launch a test firing minted.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct TestFireAck {
    /// The launch's issue key.
    key: String,
    schedule: String,
    cursor: TestCursor,
}

/// Launch a schedule once without moving it: the firing receives the stored cursor, a value given
/// in its place, or none, and its run never writes the cursor back. The due window and the
/// failure count stay as they were, and a disabled schedule test-fires like an enabled one.
#[utoipa::path(
    post,
    path = "/api/schedules/{id}/test-fire",
    params(("id" = String, Path, description = "Schedule id")),
    request_body = TestFireBody,
    responses(
        (status = 201, description = "Launched; the schedule is unchanged", body = TestFireAck),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No schedule with that id", body = ErrorBody),
        (status = 409, description = "The schedule's stored authorization no longer launches", body = ErrorBody),
        (status = 422, description = "The cursor was refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn test_fire_schedule(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<TestFireBody>,
) -> ApiResult<Response> {
    let _policy_operation = recurring_policy_read(&state).await;
    crate::launches::api::authorize_standing(
        &state,
        &caller,
        Trigger::Schedule,
        &id,
        crate::authz::action::Verb::Launch,
    )
    .await?;
    let schedule = state
        .schedules
        .get(&id)
        .await?
        .ok_or_else(|| missing(Trigger::Schedule, &id))?;
    if schedule.target_kind == "draft_head" && !draft_heads_allowed(&state) {
        return Err(ApiError::Conflict(
            "draft-head schedules are disabled by administrator policy".to_string(),
        ));
    }
    let refused = |message: String| {
        ApiError::invalid_fields(vec![FieldError {
            field: "cursor".to_string(),
            message,
        }])
    };
    let fired = state
        .schedules
        .test_fire(
            &id,
            &body.cursor,
            identity.as_deref(),
            Some(&state.policy),
            jiff::Timestamp::now(),
        )
        .await;
    let key = match fired {
        Ok(key) => key,
        Err(TestFireError::Missing(_)) => return Err(missing(Trigger::Schedule, &id)),
        Err(e @ (TestFireError::NoCursor(_) | TestFireError::TooLarge { .. })) => {
            return Err(refused(e.to_string()));
        }
        Err(TestFireError::Refused(e)) => {
            return Err(match e.cause {
                crate::launches::standing::FailureCause::Overlay => refused(e.message),
                crate::launches::standing::FailureCause::Firing => ApiError::Conflict(e.message),
            });
        }
        Err(TestFireError::Store(e)) => return Err(e.into()),
    };
    state
        .queue
        .enqueue_urgent(crate::daemon::queue::IssueKey(key.clone()));
    Ok((
        StatusCode::CREATED,
        Json(TestFireAck {
            key,
            schedule: id,
            cursor: body.cursor,
        }),
    )
        .into_response())
}

/// What an expression fires at next, computed server-side. The launch form's schedule toggle
/// renders this, so the timezone a launcher sees is the timezone the sweep will use — there is no
/// second interpretation in the browser.
#[utoipa::path(
    post,
    path = "/api/schedules/preview",
    request_body = SchedulePreviewBody,
    responses(
        (status = 200, description = "The next firings, UTC", body = SchedulePreviewDto),
        (status = 422, description = "The expression or the zone was refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn preview_schedule(
    Json(body): Json<SchedulePreviewBody>,
) -> ApiResult<Json<SchedulePreviewDto>> {
    let spec = CronSpec::parse(&body.cron_expr, &body.tz)
        .map_err(|field| ApiError::invalid_fields(vec![field]))?;
    let count = body.count.unwrap_or(PREVIEW_DEFAULT).min(PREVIEW_MAX);
    let firings = spec
        .next_firings(jiff::Timestamp::now(), count)
        .into_iter()
        .map(stamp)
        .collect();
    Ok(Json(SchedulePreviewDto {
        cron_expr: spec.expr().to_string(),
        tz: spec.tz_name().to_string(),
        firings,
    }))
}
