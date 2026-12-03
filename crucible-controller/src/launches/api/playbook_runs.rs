use crate::api::dto::*;
use crate::dto::dto;

use crate::api::state::*;

use crate::launches::model::{LaunchFilter, PlaybookRun};

use crate::launches::one_shots::{CancelOutcome, NewOneShot, OneShot};

use crate::model::{LaunchOrigin, Status};

use crate::playbooks::api::admission::{Admissible, LaunchRequest, admit, decide_launch};

use crate::wire_enum::parse_opt;

use axum::extract::{Path, Query, State};

use axum::http::StatusCode;

use axum::response::{IntoResponse, Response};

use serde::{Deserialize, Serialize};

use utoipa::ToSchema;

// --- the runs surface: every launch, whatever authorized it ------------------------------------

/// One launch: the authorization it froze (a relaunch prefills from `params` and the ceilings),
/// what the run did, and what it cost.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlaybookRunDto {
    /// The issue key the run is tracked under.
    pub key: String,
    pub playbook: String,
    /// The registry row's description; null when the playbook was deregistered since.
    pub description: Option<String>,
    /// The values exactly as launched — the prefill source.
    #[schema(value_type = Object)]
    pub params: serde_json::Value,
    /// The schema digest the values were validated against.
    pub schema_digest: String,
    /// The digest the playbook serves now; null when it is no longer registered.
    pub current_schema_digest: Option<String>,
    /// True when the pack has been re-pinned onto a different form since this launch, so a
    /// prefill of these values may no longer satisfy it.
    pub schema_drifted: bool,
    pub max_cost: f64,
    pub max_time: String,
    /// Whether this run was opted into advancing the schedule dedupe state.
    pub advance_dedupe: bool,
    /// `manual` (a form POST), `deferred` (a one-shot's `fire_at` came due), `schedule` (a
    /// firing) or `draft` (a studio test-fire).
    pub origin: String,
    /// The draft version this launch froze; null when `playbook` names a registered pack.
    pub draft_version: Option<i64>,
    /// The schedule this launch belongs to: the one that fired it, or the one whose cursor it was
    /// opted into advancing.
    pub schedule: Option<String>,
    /// The launch issue's status: the run's outcome once it is terminal.
    pub status: String,
    pub parked_reason: Option<String>,
    /// When the park was a secrets refusal, its detail: the declared name this launch's scope has
    /// no binding for, or the bound secret the launcher does not own. Null for every other park.
    pub secrets_refusal: Option<String>,
    /// The inference provider this launch pinned, from `GET /api/config/providers`; null resolves
    /// through the configured defaults at dispatch.
    pub agent_provider: Option<String>,
    /// The model pinned alongside it; null takes the provider's default.
    pub agent_model: Option<String>,
    /// Summed spend of this launch's runs; null until one books cost.
    pub cost_usd: Option<f64>,
    /// How many runs this launch has dispatched.
    pub runs: i64,
    /// Task attempts across those runs that ended `transport`: lost to infrastructure, not to a
    /// verdict. Non-zero on a `done` launch means advisory tasks never ran.
    pub transport_losses: i64,
    pub created_by: Option<String>,
    pub created_at: String,
    pub called_by: Option<crate::calls::store::CalledBy>,
}

impl From<PlaybookRun> for PlaybookRunDto {
    fn from(r: PlaybookRun) -> Self {
        let schema_drifted = r
            .current_schema_digest
            .as_deref()
            .is_some_and(|current| current != r.schema_digest);
        let secrets_refusal = r.parked_reason.as_deref().and_then(|reason| {
            crate::model::ParkReason::parse(reason)
                .secrets_refusal()
                .map(str::to_string)
        });
        PlaybookRunDto {
            key: r.key,
            playbook: r.playbook,
            description: r.description,
            params: r.params,
            schema_digest: r.schema_digest,
            current_schema_digest: r.current_schema_digest,
            schema_drifted,
            max_cost: r.max_cost,
            max_time: r.max_time,
            advance_dedupe: r.advance_dedupe,
            origin: r.origin.as_str().to_string(),
            draft_version: r.draft_version,
            schedule: r.schedule,
            status: r.status.as_str().to_string(),
            parked_reason: r.parked_reason,
            secrets_refusal,
            agent_provider: r.agent_provider,
            agent_model: r.agent_model,
            cost_usd: r.cost_usd,
            runs: r.runs,
            transport_losses: r.transport_losses,
            created_by: r.created_by,
            created_at: r.created_at,
            called_by: None,
        }
    }
}

async fn with_callers(
    pool: &sqlx::PgPool,
    rows: Vec<PlaybookRun>,
) -> anyhow::Result<Vec<PlaybookRunDto>> {
    let keys: Vec<String> = rows.iter().map(|r| r.key.clone()).collect();
    let mut callers = crate::calls::store::called_by(pool, &keys).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let called_by = callers.remove(&row.key);
            PlaybookRunDto {
                called_by,
                ..PlaybookRunDto::from(row)
            }
        })
        .collect())
}

/// How many launches the runs list returns.
const RUNS_LIMIT: i64 = 200;

/// The raw `GET /api/playbook-runs` query string. Each set value narrows by exact match.
#[derive(Debug, Deserialize, Default)]
pub(crate) struct PlaybookRunsQuery {
    status: Option<String>,
    playbook: Option<String>,
    origin: Option<String>,
    schedule: Option<String>,
}

impl PlaybookRunsQuery {
    /// Parse into the store's filter, or a bad value's message (a 400). An empty value is no
    /// filter.
    fn into_filter(self) -> Result<LaunchFilter, String> {
        Ok(LaunchFilter {
            key: None,
            status: parse_opt::<Status>(self.status.as_deref())?,
            playbook: self.playbook.filter(|p| !p.is_empty()),
            origin: parse_opt::<LaunchOrigin>(self.origin.as_deref())?,
            schedule: self.schedule.filter(|s| !s.is_empty()),
        })
    }
}

/// `GET /api/playbook-runs` — every launch with its frozen snapshot, ceilings, outcome, and cost,
/// newest first, whatever authorized it.
#[utoipa::path(
    get,
    path = "/api/playbook-runs",
    params(
        ("status" = Option<String>, Query, description = "Only launches whose issue is in this status"),
        ("playbook" = Option<String>, Query, description = "Only launches of this playbook id"),
        ("origin" = Option<String>, Query, description = "Only launches from this origin (manual|deferred|schedule|draft|watch|webhook)"),
        ("schedule" = Option<String>, Query, description = "Only launches belonging to this schedule id"),
    ),
    responses(
        (status = 200, description = "Playbook launches", body = Vec<PlaybookRunDto>),
        (status = 400, description = "Invalid query parameters", body = ErrorBody)
    )
)]
pub(crate) async fn list_playbook_runs(
    State(state): State<ApiState>,
    Query(q): Query<PlaybookRunsQuery>,
) -> ApiResult<Json<Vec<PlaybookRunDto>>> {
    let filter = q.into_filter().map_err(ApiError::BadRequest)?;
    let rows =
        crate::launches::store::list_playbook_runs(state.db.pool(), &filter, RUNS_LIMIT).await?;
    Ok(Json(with_callers(state.db.pool(), rows).await?))
}

/// Where a launch's engine is. A launch is authorized, then dispatched; nothing else stands
/// between the two, so these three states are the whole lifecycle a reader needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DispatchState {
    /// Authorized, waiting for the reconcile sweep to pick it up.
    Pending,
    /// Every attempt so far failed, and no run exists.
    Failed,
    /// A run exists (or existed): the engine got started.
    Dispatched,
}

/// A launch's dispatch, first-class: whether the engine ever started and, when an attempt failed,
/// the error that stopped it. The failure survives a later success — a run that took three tries
/// to leave the ground is worth saying so.
#[derive(Debug, Serialize, ToSchema)]
pub struct LaunchDispatchDto {
    pub state: DispatchState,
    /// The newest failed attempt's error chain, or its reason when it carried no chain.
    pub failure: Option<String>,
    pub failed_at: Option<String>,
    /// How many attempts failed.
    pub failures: i64,
}

/// One run a launch dispatched.
#[derive(Debug, Serialize, ToSchema)]
pub struct LaunchRunDto {
    pub run_id: String,
    /// The name people read the run by (`benevolent-monkey`); null for a run from before names.
    #[schema(value_type = Option<String>)]
    pub name: Option<crate::runs::names::RunName>,
    pub status: String,
    /// `pod` (a work pod) or `local` (a supervised subprocess on the controller's machine).
    pub dispatch: String,
    /// The cluster the run was dispatched onto: `hub` or a spoke name.
    pub cluster: String,
    /// The namespace that cluster resolved the pod into; null for a local run or one whose
    /// location predates the columns and could not be recovered.
    pub namespace: Option<String>,
    pub pod: Option<String>,
    pub cost_usd: Option<f64>,
}

/// One launch in full: the frozen authorization, where its dispatch got to, and the runs it
/// produced. The launch view renders this; a relaunch prefills from `launch` alone.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlaybookLaunchDetailDto {
    pub launch: PlaybookRunDto,
    /// Whether the source this launch names still exists — the draft for a draft launch, the
    /// registry row otherwise. False means the origin link has nowhere to go.
    pub source_exists: bool,
    pub dispatch: LaunchDispatchDto,
    /// Every run this launch dispatched, newest first.
    pub runs: Vec<LaunchRunDto>,
    /// The finished run this launch reruns, when it is a rerun.
    pub rerun: Option<RerunOfDto>,
}

/// The run a rerun launch reruns, and the tasks it dispatched again.
#[derive(Debug, Serialize, ToSchema)]
pub struct RerunOfDto {
    pub run_id: String,
    pub from: Vec<String>,
}

/// `GET /api/playbook-runs/{key}` — one launch: its frozen snapshot (the source a relaunch
/// prefills the launch form from), its dispatch state, and its runs. Reads a launch of any origin:
/// relaunching a scheduled firing as an ad-hoc run is a legitimate thing to want.
#[utoipa::path(
    get,
    path = "/api/playbook-runs/{key}",
    params(("key" = String, Path, description = "The launch's issue key")),
    responses(
        (status = 200, description = "The launch, its dispatch and its runs", body = PlaybookLaunchDetailDto),
        (status = 404, description = "No launch under that key", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_run(
    State(state): State<ApiState>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let rows =
        crate::launches::store::list_playbook_runs(state.db.pool(), &LaunchFilter::key(&key), 1)
            .await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(not_found(format!("no playbook launch {key:?}")));
    };
    let called_by = crate::calls::store::called_by(state.db.pool(), std::slice::from_ref(&key))
        .await?
        .remove(&key);
    let (source_exists, launch, runs, events) = tokio::try_join!(
        async {
            anyhow::Ok(match row.draft_version {
                Some(_) => crate::playbooks::drafts::get(state.db.pool(), &row.playbook)
                    .await?
                    .is_some(),
                None => crate::playbooks::registry::get(state.db.pool(), &row.playbook)
                    .await?
                    .is_some(),
            })
        },
        crate::launches::store::get_playbook_launch(state.db.pool(), &key),
        crate::launches::store::list_runs_for_launch(state.db.pool(), &key),
        state.db.events().read_for_key(&key),
    )?;
    let rerun = launch
        .and_then(|launch| launch.rerun)
        .map(|rerun| RerunOfDto {
            run_id: rerun.run,
            from: rerun.from,
        });
    let dispatch = dispatch_state(&events, &runs);
    let runs = runs
        .into_iter()
        .map(|r| LaunchRunDto {
            run_id: r.run_id,
            name: r.name,
            status: r.status,
            dispatch: r.dispatch.as_str().to_string(),
            cluster: r.location.cluster,
            namespace: r.location.namespace,
            pod: r.pod,
            cost_usd: r.cost_usd,
        })
        .collect();
    Ok(Json(PlaybookLaunchDetailDto {
        launch: PlaybookRunDto {
            called_by,
            ..PlaybookRunDto::from(row)
        },
        source_exists,
        dispatch,
        runs,
        rerun,
    })
    .into_response())
}

/// How `update` on a playbook launch was decided.
pub(crate) enum LaunchUpdate {
    /// No launch is under the key.
    NoLaunch,
    Allowed,
    Refused(crate::authz::owner::Refused),
}

/// Decide `update` on playbook launch `key` against the launch's owner. Every route that stops a
/// launch decides here.
pub(crate) async fn decide_launch_update(
    state: &ApiState,
    caller: &crate::authz::Caller,
    key: &str,
) -> ApiResult<LaunchUpdate> {
    let owner: Option<Option<String>> =
        sqlx::query_scalar("SELECT owner FROM playbook_launches WHERE key = $1")
            .bind(key)
            .fetch_optional(state.db.pool())
            .await
            .map_err(anyhow::Error::from)?;
    let Some(owner) = owner else {
        return Ok(LaunchUpdate::NoLaunch);
    };
    let launch = crate::authz::decision::Resource::new(
        crate::authz::action::ResourceType::Run,
        key,
        crate::authz::model::Principal::stored(owner.as_deref()),
    );
    Ok(
        match crate::authz::owner::decide_on(
            state,
            caller,
            &launch,
            crate::authz::action::Verb::Update,
        )
        .await
        {
            Ok(_) => LaunchUpdate::Allowed,
            Err(refusal) => LaunchUpdate::Refused(refusal),
        },
    )
}

/// What a cancel queued: the launch, who asked, and the reason it is parked under.
#[derive(Debug, Serialize, ToSchema)]
pub struct CancelAck {
    pub key: String,
    pub actor: Option<String>,
    pub reason: String,
}

/// `POST /api/playbook-runs/{key}/cancel` — stop a launch: park it as a human would, so nothing
/// dispatches it again, then delete its running runs' pods on the clusters they run on and mark
/// those runs `cancelled`. The daemon applies it on its next pass of the key. Who may is the
/// policy's call on updating the run.
#[utoipa::path(
    post,
    path = "/api/playbook-runs/{key}/cancel",
    params(("key" = String, Path, description = "The launch's issue key")),
    responses(
        (status = 202, description = "The cancel is queued", body = CancelAck),
        (status = 403, description = "The caller may not update the run", body = ErrorBody),
        (status = 404, description = "No launch under that key", body = ErrorBody)
    )
)]
pub(crate) async fn cancel_playbook_run(
    State(state): State<ApiState>,
    Path(key): Path<String>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
) -> ApiResult<Response> {
    match decide_launch_update(&state, &caller, &key).await? {
        LaunchUpdate::NoLaunch => return Ok(not_found(format!("no playbook launch {key:?}"))),
        LaunchUpdate::Refused(refusal) => return Ok(refusal.into_response()),
        LaunchUpdate::Allowed => {}
    }
    let reason = format!(
        "cancelled by {}",
        identity.0.as_deref().unwrap_or("an operator")
    );
    state
        .sink
        .submit(crate::daemon::queue::Override {
            key: crate::daemon::queue::IssueKey(key.clone()),
            kind: crate::daemon::queue::OverrideKind::Cancel,
            reason: Some(reason.clone()),
            priority: None,
            actor: identity.0.clone(),
        })
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(CancelAck {
            key,
            actor: identity.0,
            reason,
        }),
    )
        .into_response())
}

// --- the run watchdog: attach to a running launch, read it, stop it ---------------------------

/// The launch's newest watchdog, or null when it has never been watched. The panel also polls
/// this while a loop is live.
#[utoipa::path(
    get,
    path = "/api/playbook-runs/{key}/watchdog",
    params(("key" = String, Path, description = "The launch's issue key")),
    responses(
        (status = 200, description = "The launch's newest watchdog, or null", body = Option<crate::playbooks::api::watchdog::WatchdogDto>),
        (status = 404, description = "No launch under that key", body = ErrorBody)
    )
)]
pub(crate) async fn get_launch_watchdog(
    State(state): State<ApiState>,
    Path(key): Path<String>,
) -> Response {
    let exists: Option<i64> =
        match sqlx::query_scalar("SELECT 1::bigint FROM playbook_launches WHERE key = $1")
            .bind(&key)
            .fetch_optional(state.db.pool())
            .await
        {
            Ok(found) => found,
            Err(e) => return ApiError::from(anyhow::Error::from(e)).into_response(),
        };
    if exists.is_none() {
        return not_found(format!("no playbook launch {key:?}"));
    }
    match crate::playbooks::watchdog::latest_for_launch(state.db.pool(), &key).await {
        Ok(Some(watchdog)) => match crate::playbooks::api::watchdog::dto(&state.db, watchdog).await
        {
            Ok(dto) => Json(Some(dto)).into_response(),
            Err(e) => ApiError::from(e).into_response(),
        },
        Ok(None) => Json(None::<crate::playbooks::api::watchdog::WatchdogDto>).into_response(),
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// Attach a watchdog to a launch that is already running (or already finished). The loop inherits
/// this launch's authorization and watches it from wherever it is now; a launch that has already
/// failed starts its repair on the next sweep.
#[utoipa::path(
    post,
    path = "/api/playbook-runs/{key}/watchdog",
    params(("key" = String, Path, description = "The launch's issue key")),
    request_body = crate::playbooks::api::watchdog::WatchdogRequestDto,
    responses(
        (status = 201, description = "The watchdog is watching the launch", body = crate::playbooks::api::watchdog::WatchdogDto),
        (status = 200, description = "The launch already has an active watchdog", body = crate::playbooks::api::watchdog::WatchdogDto),
        (status = 403, description = "The caller may not update the launch", body = ErrorBody),
        (status = 404, description = "No launch under that key", body = ErrorBody),
        (status = 409, description = "The launch's draft is retired", body = ErrorBody),
        (status = 422, description = "The launch has no editable draft, or the caps were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn attach_launch_watchdog(
    State(state): State<ApiState>,
    Path(key): Path<String>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Json(request): Json<crate::playbooks::api::watchdog::WatchdogRequestDto>,
) -> Response {
    match decide_launch_update(&state, &caller, &key).await {
        Ok(LaunchUpdate::NoLaunch) => return not_found(format!("no playbook launch {key:?}")),
        Ok(LaunchUpdate::Refused(refusal)) => return refusal.into_response(),
        Ok(LaunchUpdate::Allowed) => {}
        Err(e) => return e.into_response(),
    }
    if !crate::playbooks::api::watchdog::supported() {
        return ApiError::invalid_fields(vec![crate::playbooks::registry::FieldError {
            field: "watchdog".to_string(),
            message:
                "this controller build cannot run a watchdog (the autoresearch feature is off)"
                    .to_string(),
        }])
        .into_response();
    }
    if let Ok(Some(existing)) =
        crate::playbooks::watchdog::latest_for_launch(state.db.pool(), &key).await
        && !existing.state.is_terminal()
    {
        return match crate::playbooks::api::watchdog::dto(&state.db, existing).await {
            Ok(dto) => (StatusCode::OK, Json(dto)).into_response(),
            Err(e) => ApiError::from(e).into_response(),
        };
    }
    let plan = match crate::playbooks::api::watchdog::plan(&state.playbook_caps.watchdog, &request)
    {
        Ok(plan) => plan,
        Err(fields) => return ApiError::invalid_fields(fields).into_response(),
    };
    let launch = match crate::launches::store::get_playbook_launch(state.db.pool(), &key).await {
        Ok(Some(launch)) => launch,
        Ok(None) => return not_found(format!("no playbook launch {key:?}")),
        Err(e) => return ApiError::from(e).into_response(),
    };
    let actor = identity.0.clone();
    // A draft launch's watchdog edits that draft. A registry-pinned launch has no editable pack,
    // so the controller copies the pack the launch froze into a new draft and the loop repairs
    // that copy; the registered pack itself is untouched.
    let (draft_id, base_version) = match launch.draft_version {
        Some(version) => {
            let draft = match crate::playbooks::drafts::get(state.db.pool(), &launch.playbook).await
            {
                Ok(Some(draft)) => draft,
                Ok(None) => {
                    return ApiError::NotFound(format!("draft {:?} is gone", launch.playbook))
                        .into_response();
                }
                Err(e) => return ApiError::from(e).into_response(),
            };
            if draft.retired_at.is_some() {
                return ApiError::Conflict(format!(
                    "draft {} retired when its pack graduated; watch a new draft instead",
                    draft.id
                ))
                .into_response();
            }
            (draft.id, version)
        }
        None => {
            let draft_owner = match crate::authz::owner::owner_for_create(
                &state,
                &caller,
                None,
                crate::authz::action::ResourceType::PlaybookDraft,
            )
            .await
            {
                Ok(owner) => owner,
                Err(refused) => return refused.into_response(),
            };
            let id = format!("watchdog-{}", &uuid::Uuid::now_v7().to_string()[..8]);
            let description = format!("watchdog copy of launch {key}");
            match crate::playbooks::drafts::create(
                state.db.pool(),
                &id,
                &description,
                crate::playbooks::drafts::DraftSeed::Launch { key: &key },
                actor.as_deref(),
                &draft_owner,
            )
            .await
            {
                Ok(saved) => (id, saved.version),
                Err(e) => return crate::playbooks::api::drafts::draft_refusal(e).into_response(),
            }
        }
    };
    let launch_owner: Option<String> =
        match sqlx::query_scalar("SELECT owner FROM playbook_launches WHERE key = $1")
            .bind(&key)
            .fetch_one(state.db.pool())
            .await
        {
            Ok(owner) => owner,
            Err(e) => return ApiError::from(anyhow::Error::from(e)).into_response(),
        };
    let issue = crate::issues::store::get_issue(state.db.pool(), &key)
        .await
        .ok()
        .flatten();
    let (dispatch_target, provider, model) = match &issue {
        Some(issue) => (
            issue.dispatch_target.clone(),
            issue.agent_provider.clone(),
            issue.agent_model.clone(),
        ),
        None => (None, None, None),
    };
    let watchdog_id = format!("wd_{}", uuid::Uuid::now_v7());
    let new = crate::playbooks::watchdog::NewWatchdog {
        id: watchdog_id.clone(),
        draft_id,
        origin_key: key.clone(),
        owner: launch_owner,
        created_by: launch.created_by.clone(),
        launcher_groups: launch.launcher_groups.clone(),
        max_attempts: plan.max_attempts,
        max_cost: plan.max_cost,
        max_time: plan.max_time.as_str().to_string(),
        deadline_at: plan.deadline_at,
        base_version: Some(base_version),
        provider,
        model,
        dispatch_target,
        prompt: plan.prompt.clone(),
    };
    if let Err(e) = crate::playbooks::watchdog::arm(state.db.pool(), &new).await {
        return ApiError::from(e).into_response();
    }
    state
        .audit(
            crate::event_log::Event::now(
                &key,
                "running",
                "running",
                Some(&format!(
                    "watchdog {watchdog_id} attached by {}",
                    actor.as_deref().unwrap_or("an operator")
                )),
                None,
            )
            .by(actor.as_deref()),
            "attach_playbook_watchdog",
        )
        .await;
    match crate::playbooks::watchdog::get(state.db.pool(), &watchdog_id).await {
        Ok(Some(watchdog)) => match crate::playbooks::api::watchdog::dto(&state.db, watchdog).await
        {
            Ok(dto) => (StatusCode::CREATED, Json(dto)).into_response(),
            Err(e) => ApiError::from(e).into_response(),
        },
        Ok(None) => ApiError::NotFound(format!("watchdog {watchdog_id} vanished")).into_response(),
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// Stop the launch's active watchdog. The launch's own run keeps running; the loop saves and
/// launches nothing further.
#[utoipa::path(
    post,
    path = "/api/playbook-runs/{key}/watchdog/stop",
    params(("key" = String, Path, description = "The launch's issue key")),
    responses(
        (status = 200, description = "The stopped watchdog", body = crate::playbooks::api::watchdog::WatchdogDto),
        (status = 403, description = "The caller may not update the launch", body = ErrorBody),
        (status = 404, description = "No launch or watchdog under that key", body = ErrorBody),
        (status = 409, description = "The launch's watchdog is not active", body = ErrorBody)
    )
)]
pub(crate) async fn stop_launch_watchdog(
    State(state): State<ApiState>,
    Path(key): Path<String>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
) -> Response {
    match decide_launch_update(&state, &caller, &key).await {
        Ok(LaunchUpdate::NoLaunch) => return not_found(format!("no playbook launch {key:?}")),
        Ok(LaunchUpdate::Refused(refusal)) => return refusal.into_response(),
        Ok(LaunchUpdate::Allowed) => {}
        Err(e) => return e.into_response(),
    }
    let Some(watchdog) =
        (match crate::playbooks::watchdog::latest_for_launch(state.db.pool(), &key).await {
            Ok(found) => found,
            Err(e) => return ApiError::from(e).into_response(),
        })
    else {
        return ApiError::NotFound(format!("launch {key} has no watchdog")).into_response();
    };
    let actor = identity.0.clone();
    let reason = format!("stopped by {}", actor.as_deref().unwrap_or("an operator"));
    match crate::playbooks::watchdog::stop(state.db.pool(), &watchdog.id, &reason).await {
        Ok(true) => {}
        Ok(false) => {
            return ApiError::Conflict(format!(
                "launch {key}'s watchdog is already {}",
                watchdog.state.as_str()
            ))
            .into_response();
        }
        Err(e) => return ApiError::from(e).into_response(),
    }
    state
        .audit(
            crate::event_log::Event::now(&key, "running", "stopped", Some(&reason), None)
                .by(actor.as_deref()),
            "stop_playbook_watchdog",
        )
        .await;
    let Some(watchdog) = (match crate::playbooks::watchdog::get(state.db.pool(), &watchdog.id).await
    {
        Ok(found) => found,
        Err(e) => return ApiError::from(e).into_response(),
    }) else {
        return ApiError::NotFound(format!("watchdog {} vanished", watchdog.id)).into_response();
    };
    match crate::playbooks::api::watchdog::dto(&state.db, watchdog).await {
        Ok(dto) => Json(dto).into_response(),
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// Fold the launch's history into its dispatch state: a run means the engine started, and the
/// failed attempts are the events [`crate::runs::claim::PLAYBOOK_DISPATCH_FAILED`] stamps.
fn dispatch_state(
    events: &[crate::event_log::EventRecord],
    runs: &[crate::runs::model::Run],
) -> LaunchDispatchDto {
    let failed: Vec<&crate::event_log::EventRecord> = events
        .iter()
        .filter(|e| e.reason.as_deref() == Some(crate::runs::claim::PLAYBOOK_DISPATCH_FAILED))
        .collect();
    let last = failed.last();
    let state = if !runs.is_empty() {
        DispatchState::Dispatched
    } else if last.is_some() {
        DispatchState::Failed
    } else {
        DispatchState::Pending
    };
    LaunchDispatchDto {
        state,
        failure: last.and_then(|e| e.evidence.clone().or_else(|| e.reason.clone())),
        failed_at: last.map(|e| e.ts.clone()),
        failures: i64::try_from(failed.len()).unwrap_or(i64::MAX),
    }
}

dto! {
    // --- deferred one-shots (run once at a time; not a degenerate schedule) ------------------------

    /// One deferred one-shot: what it will launch, when, and what it launched if it already has.
    pub struct OneShotDto: From<r: OneShot> {
        pub id: String,
        pub playbook: String,
        #[schema(value_type = Object)]
        pub params: serde_json::Value,
        pub schema_digest: String,
        pub max_cost: f64,
        pub max_time: String,
        pub advance_dedupe: bool,
        /// The schedule whose dedupe state the firing may advance; null when none was named.
        pub dedupe_schedule: Option<String>,
        /// The instant it fires, normalized to UTC.
        pub fire_at: String,
        /// `pending`, `fired`, or `canceled`.
        pub status: String = r.status.as_str().to_string(),
        /// The launch the firing minted; null until it fires.
        pub fired_key: Option<String>,
        pub fired_at: Option<String>,
        pub created_by: Option<String>,
        /// The principal the firing launches under.
        pub owner_principal: Option<String>,
        pub dispatch_target: Option<String>,
        pub agent_provider: Option<String>,
        pub agent_model: Option<String>,
        pub created_at: String,
    }
}

/// A one-shot as the list serves it: the row, and what the caller may do with it.
#[derive(Debug, Serialize, ToSchema)]
pub struct OneShotView {
    #[serde(flatten)]
    pub one_shot: OneShotDto,
    pub actions: Vec<crate::authz::action::Verb>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct CreateOneShotBody {
    /// The principal to own it: `user:<login>` or `team:<slug>` the caller acts as; absent means
    /// the caller.
    owner: Option<String>,
    /// The registry id to launch when the time comes.
    playbook: String,
    /// The param values, validated now against the pack's stored schema and frozen.
    #[serde(default)]
    params: std::collections::BTreeMap<String, String>,
    max_cost: f64,
    max_time: String,
    /// When to fire, as an RFC3339 instant. Any offset is accepted and stored as UTC.
    fire_at: String,
    /// The schema digest the form was rendered against, refused when the pack has moved on.
    #[serde(default)]
    schema_digest: Option<String>,
    /// Opt the firing into advancing the schedule dedupe state. Absent = false.
    #[serde(default)]
    advance_dedupe: bool,
    /// The schedule whose dedupe state the firing may advance, which must run the same playbook.
    /// Absent advances nothing, so `advance_dedupe` alone is inert.
    #[serde(default)]
    dedupe_schedule: Option<String>,
    /// Which cluster the firing dispatches onto, from `GET /api/dispatch-targets`. Absent selects
    /// the controller's configured default.
    #[serde(default)]
    dispatch_target: Option<String>,
    /// Which registered inference provider the firing's agent runs against. Absent resolves
    /// through the configured defaults at dispatch.
    #[serde(default)]
    provider: Option<String>,
    /// The model to ask that provider for. Free text; absent takes the provider's own default.
    #[serde(default)]
    model: Option<String>,
}

/// Defer a launch: validate it now, exactly as an immediate launch is validated, and store it to
/// fire once at `fire_at`. Nothing is adopted until the sweep claims the row, and the values it
/// launches are the ones frozen here.
#[utoipa::path(
    post,
    path = "/api/one-shots",
    request_body = CreateOneShotBody,
    responses(
        (status = 201, description = "One-shot scheduled to fire once", body = OneShotDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No playbook with that id", body = ErrorBody),
        (status = 409, description = "The form was rendered against a schema this playbook no longer serves", body = ErrorBody),
        (status = 422, description = "Parameter values, ceilings, or fire_at were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn create_one_shot(
    State(state): State<ApiState>,
    groups: crate::identity::auth::Groups,
    caller: crate::authz::Caller,
    Json(body): Json<CreateOneShotBody>,
) -> Response {
    let fire_at = match crate::launches::one_shots::normalize_fire_at(&body.fire_at) {
        Ok(t) => t,
        Err(message) => {
            return invalid_fields(vec![crate::playbooks::registry::FieldError {
                field: "fire_at".to_string(),
                message,
            }]);
        }
    };
    if fire_at <= crate::clock::now_rfc3339() {
        return invalid_fields(vec![crate::playbooks::registry::FieldError {
            field: "fire_at".to_string(),
            message: format!("fire_at {fire_at} is in the past; launch it now instead"),
        }]);
    }
    let pack = match crate::playbooks::api::registry::readable_playbook(
        &state,
        &caller,
        &body.playbook,
        crate::authz::action::Verb::Read,
    )
    .await
    {
        Ok(pack) => pack,
        Err(refusal) => return refusal,
    };
    let authorized = match admit(
        &state,
        pack,
        LaunchRequest {
            params: &body.params,
            max_cost: body.max_cost,
            max_time: &body.max_time,
            schema_digest: body.schema_digest.as_deref(),
        },
    )
    .await
    {
        Ok(a) => a,
        Err(refusal) => return refusal,
    };

    let dedupe_schedule = match crate::playbooks::api::registry::dedupe_target(
        &state,
        &authorized.pack.id,
        body.dedupe_schedule.as_deref(),
    )
    .await
    {
        Ok(target) => target,
        Err(refusal) => return refusal,
    };

    // A one-shot fires with no session, so this save owns it to the saver and snapshots their
    // groups, exactly as a schedule save does.
    let saver = match crate::playbooks::api::saver::resolve_saver(
        &state,
        &caller,
        &groups,
        crate::playbooks::api::saver::Ownership::Snapshot {
            asked: body.owner.as_deref(),
        },
        crate::playbooks::api::saver::SaverRequest {
            agent: authorized.pack.agent.clone(),
            dispatch_target: body.dispatch_target.as_deref(),
            provider: body.provider.as_deref(),
            model: body.model.as_deref(),
        },
    )
    .await
    {
        Ok(s) => s,
        Err(refusal) => return refusal.into_response(),
    };
    if let Err(denied) = crate::authz::owner::decide_create(
        &state,
        &caller,
        crate::authz::action::ResourceType::StandingLaunch,
        &crate::authz::model::Principal::stored(saver.owner_principal.as_deref()),
    )
    .await
    {
        return denied.into_response();
    }
    if let Err(denied) = decide_launch(&state, &caller, authorized.pack.target()).await {
        return denied;
    }
    let actor = saver.actor.as_deref();
    let stored = crate::launches::one_shots::create(
        state.db.pool(),
        &NewOneShot {
            standing: crate::launches::standing::NewStanding {
                playbook: &authorized.pack.id,
                target: crate::launches::standing::StandingTarget::Adopted(
                    authorized.pack.revision(),
                ),
                eligible_draft_version: None,
                params: &authorized.params,
                schema_digest: &authorized.pack.schema_digest,
                max_cost: authorized.max_cost,
                max_time: &authorized.max_time,
                advance_dedupe: body.advance_dedupe,
                enabled: true,
                created_by: actor,
                owner_principal: saver.owner_principal.as_deref(),
                owner_groups: Some(&saver.groups),
                dispatch_target: Some(&saver.dispatch_target),
                agent_provider: saver.provider.as_deref(),
                agent_model: saver.model.as_deref(),
            },
            dedupe_schedule: dedupe_schedule.as_deref(),
            fire_at: &fire_at,
        },
    )
    .await;
    let stored = match stored {
        Ok(s) => s,
        Err(e) => return crate::launches::api::save_failed(e),
    };

    state
        .audit(
            crate::event_log::Event::now(
                &format!("playbook:{}", authorized.pack.id),
                "one-shot",
                "one-shot",
                Some(&format!("one-shot {} deferred to {fire_at}", stored.id)),
                None,
            )
            .by(actor),
            "create_one_shot",
        )
        .await;

    (StatusCode::CREATED, Json(OneShotDto::from(stored))).into_response()
}

/// `GET /api/one-shots` — pending one-shots first (soonest due first), then the fired and canceled
/// ones with the launch each produced.
#[utoipa::path(
    get,
    path = "/api/one-shots",
    responses((status = 200, description = "The deferred one-shots the caller may read", body = Vec<OneShotView>))
)]
pub(crate) async fn list_one_shots(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
) -> Result<Json<Vec<OneShotView>>, ApiError> {
    let rows =
        crate::launches::one_shots::list(state.db.pool(), crate::launches::one_shots::LIST_LIMIT)
            .await?;
    let rows = crate::authz::owner::readable_with_actions(
        &state,
        &caller,
        crate::authz::action::ResourceType::StandingLaunch,
        rows,
        |r| {
            crate::authz::decision::Resource::new(
                crate::authz::action::ResourceType::StandingLaunch,
                &r.id,
                crate::authz::model::Principal::stored(r.owner_principal.as_deref()),
            )
        },
    )
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(row, actions)| OneShotView {
                one_shot: OneShotDto::from(row),
                actions,
            })
            .collect(),
    ))
}

/// Cancel a pending one-shot so it never fires. A one-shot the sweep already claimed is a run in
/// flight — 409, and the row keeps saying `fired`.
#[utoipa::path(
    delete,
    path = "/api/one-shots/{id}",
    params(("id" = String, Path, description = "One-shot id")),
    responses(
        (status = 200, description = "Canceled; it will not fire", body = OneShotDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No one-shot with that id", body = ErrorBody),
        (status = 409, description = "It already fired (or was already canceled)", body = ErrorBody)
    )
)]
pub(crate) async fn cancel_one_shot(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> Response {
    if let Err(refusal) = crate::launches::api::authorize_standing(
        &state,
        &caller,
        &id,
        crate::authz::action::Verb::Delete,
        &format!("no one-shot {id:?}"),
    )
    .await
    {
        return refusal;
    }
    match crate::launches::one_shots::cancel(state.db.pool(), &id).await {
        Ok(CancelOutcome::Canceled) => {}
        Ok(CancelOutcome::NotPending(status)) => {
            return (
                StatusCode::CONFLICT,
                Json(ErrorBody::new(format!(
                    "one-shot {id} is {}, not pending",
                    status.as_str()
                ))),
            )
                .into_response();
        }
        Ok(CancelOutcome::Unknown) => return not_found(format!("no one-shot {id:?}")),
        Err(e) => return ApiError::from(e).into_response(),
    }
    let canceled = match crate::launches::one_shots::get(state.db.pool(), &id).await {
        Ok(Some(row)) => row,
        Ok(None) => return not_found(format!("no one-shot {id:?}")),
        Err(e) => return ApiError::from(e).into_response(),
    };

    state
        .audit(
            crate::event_log::Event::now(
                &format!("playbook:{}", canceled.playbook),
                "one-shot",
                "one-shot",
                Some(&format!("one-shot {id} canceled")),
                None,
            )
            .by(identity.as_deref()),
            "cancel_one_shot",
        )
        .await;

    Json(OneShotDto::from(canceled)).into_response()
}
