//! The watchdog's HTTP surface: the launch toggle's validation, the panel's read, and the stop
//! button. Every handler decides against the draft the watchdog belongs to, so a watchdog cannot
//! be a way around a draft's ownership.

#![allow(clippy::disallowed_macros)]

use crate::api::state::{ApiError, ApiState, Json};
use crate::playbooks::watchdog::{Attempt, Event, Watchdog};
use anyhow::Result;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What a draft launch asks the watchdog to do. Every field is optional: the deployment defaults
/// bound each one, and the launcher's value is checked against the deployment's caps.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct WatchdogRequestDto {
    /// Relaunches the loop may make, 1 to the deployment's cap. Defaults to 3.
    pub max_attempts: Option<u32>,
    /// Total the loop may spend, repair turns and relaunch runs together, in USD.
    /// Defaults to the smaller of $10 and the deployment's cap.
    pub max_cost: Option<f64>,
    /// The loop's wall-clock budget, in the engine's duration grammar (`90m`, `2h`).
    /// Defaults to the smaller of 2h and the deployment's cap.
    pub max_time: Option<String>,
    /// Repair guidance shown to every repair turn: what to preserve, what the failure is known to
    /// be, or what not to try. Optional, at most 4096 characters.
    pub prompt: Option<String>,
}

/// A validated watchdog request: what the launch handler arms.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WatchdogPlan {
    pub max_attempts: i64,
    pub max_cost: f64,
    pub max_time: crate::model::MaxTime,
    pub deadline_at: String,
    /// The launcher's repair guidance, trimmed; empty is absent.
    pub prompt: Option<String>,
}

fn field(name: &str, message: impl Into<String>) -> crate::playbooks::registry::FieldError {
    crate::playbooks::registry::FieldError {
        field: name.to_string(),
        message: message.into(),
    }
}

/// Validate a launch's watchdog request against the deployment caps and turn it into the loop's
/// bounds. A value outside a cap is refused like a launch ceiling is: the form can suggest, the
/// controller enforces.
pub(crate) fn plan(
    caps: &crate::config::WatchdogCaps,
    request: &WatchdogRequestDto,
) -> Result<WatchdogPlan, Vec<crate::playbooks::registry::FieldError>> {
    let max_attempts = request.max_attempts.unwrap_or(3);
    if max_attempts == 0 || max_attempts > caps.max_attempts {
        return Err(vec![field(
            "watchdog.max_attempts",
            format!(
                "{max_attempts} is outside 1..={}; the deployment caps a watchdog at {} attempts",
                caps.max_attempts, caps.max_attempts
            ),
        )]);
    }
    let default_cost = 10.0_f64.min(caps.max_cost);
    let max_cost = request.max_cost.unwrap_or(default_cost);
    if !max_cost.is_finite() || max_cost <= 0.0 || max_cost > caps.max_cost {
        return Err(vec![field(
            "watchdog.max_cost",
            format!(
                "{max_cost} is outside 0..={}; the deployment caps a watchdog at ${:.2}",
                caps.max_cost, caps.max_cost
            ),
        )]);
    }
    let default_time = crate::model::MaxTime::hours(2);
    let max_time = match request.max_time.as_deref() {
        Some(raw) => {
            crate::model::MaxTime::parse(raw).map_err(|e| vec![field("watchdog.max_time", e)])?
        }
        None => default_time,
    };
    if max_time.secs() > caps.max_time.secs() {
        return Err(vec![field(
            "watchdog.max_time",
            format!(
                "{max_time} is longer than the deployment's {} watchdog budget",
                caps.max_time
            ),
        )]);
    }
    let prompt = request
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_string);
    if let Some(prompt) = &prompt
        && prompt.chars().count() > 4096
    {
        return Err(vec![field(
            "watchdog.prompt",
            format!(
                "the repair guidance is {} characters; the limit is 4096",
                prompt.chars().count()
            ),
        )]);
    }
    let deadline_at = crate::clock::stamp(
        jiff::Timestamp::now() + jiff::SignedDuration::from_secs(max_time.secs() as i64),
    );
    Ok(WatchdogPlan {
        max_attempts: i64::from(max_attempts),
        max_cost,
        max_time,
        deadline_at,
        prompt,
    })
}

/// Whether this build can run a watchdog at all. The feature is the scored lane's build: its
/// model-call dependency is what a repair turn uses, and a controller without it cannot repair.
pub(crate) fn supported() -> bool {
    cfg!(feature = "autoresearch")
}

/// One attempt in the panel's timeline.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct WatchdogAttemptDto {
    pub attempt: i64,
    pub launch_key: Option<String>,
    pub run_id: Option<String>,
    pub run_status: Option<String>,
    pub run_cost_usd: Option<f64>,
    pub base_version: Option<i64>,
    pub saved_version: Option<i64>,
    pub outcome: String,
    pub diagnosis: String,
    pub changed_files: Vec<String>,
    pub failed_tasks: Vec<serde_json::Value>,
    pub author_model: Option<String>,
    pub author_cost_usd: Option<f64>,
    pub compile_diagnostics: Vec<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
}

impl From<Attempt> for WatchdogAttemptDto {
    fn from(attempt: Attempt) -> Self {
        WatchdogAttemptDto {
            attempt: attempt.attempt,
            launch_key: attempt.launch_key,
            run_id: attempt.run_id,
            run_status: attempt.run_status,
            run_cost_usd: attempt.run_cost_usd,
            base_version: attempt.base_version,
            saved_version: attempt.saved_version,
            outcome: attempt.outcome,
            diagnosis: attempt.diagnosis,
            changed_files: attempt.changed_files,
            failed_tasks: attempt.failed_tasks,
            author_model: attempt.author_model,
            author_cost_usd: attempt.author_cost_usd,
            compile_diagnostics: attempt.compile_diagnostics,
            started_at: attempt.started_at,
            ended_at: attempt.ended_at,
        }
    }
}

/// One line of the repair turn's narration.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct WatchdogEventDto {
    pub seq: i64,
    pub at: String,
    pub attempt: Option<i64>,
    pub kind: String,
    pub line: String,
}

impl From<Event> for WatchdogEventDto {
    fn from(event: Event) -> Self {
        WatchdogEventDto {
            seq: event.seq,
            at: event.at,
            attempt: event.attempt,
            kind: event.kind,
            line: event.line,
        }
    }
}

/// What the studio's watchdog panel renders.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct WatchdogDto {
    pub id: String,
    pub draft_id: String,
    pub state: String,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub max_attempts: i64,
    pub attempts: i64,
    pub max_cost: f64,
    pub spent_usd: f64,
    pub max_time: String,
    pub deadline_at: String,
    pub current_launch_key: Option<String>,
    pub current_run_id: Option<String>,
    pub base_version: Option<i64>,
    pub produced_version: Option<i64>,
    pub stop_requested: bool,
    pub stop_reason: Option<String>,
    /// The launcher's repair guidance, if one was given.
    pub prompt: Option<String>,
    /// False once the loop reached a terminal state; the panel hides the stop button on it.
    pub active: bool,
    pub last_outcome: Option<String>,
    pub turns: Vec<WatchdogAttemptDto>,
    pub activity: Vec<WatchdogEventDto>,
}

/// How many activity lines the panel receives. The table keeps more; the panel shows a tail.
const ACTIVITY_LINES: i64 = 200;

pub(crate) async fn dto(db: &crate::client::Db, watchdog: Watchdog) -> Result<WatchdogDto> {
    let turns = crate::playbooks::watchdog::attempts(db.pool(), &watchdog.id).await?;
    let activity =
        crate::playbooks::watchdog::events(db.pool(), &watchdog.id, ACTIVITY_LINES).await?;
    Ok(WatchdogDto {
        id: watchdog.id,
        draft_id: watchdog.draft_id,
        state: watchdog.state.as_str().to_string(),
        created_by: watchdog.created_by,
        created_at: watchdog.created_at,
        updated_at: watchdog.updated_at,
        max_attempts: watchdog.max_attempts,
        attempts: watchdog.attempts,
        max_cost: watchdog.max_cost,
        spent_usd: watchdog.spent_usd,
        max_time: watchdog.max_time,
        deadline_at: watchdog.deadline_at,
        current_launch_key: watchdog.current_launch_key,
        current_run_id: watchdog.current_run_id,
        base_version: watchdog.base_version,
        produced_version: watchdog.produced_version,
        stop_requested: watchdog.stop_requested,
        stop_reason: watchdog.stop_reason,
        prompt: watchdog.prompt,
        active: !watchdog.state.is_terminal(),
        last_outcome: watchdog.last_outcome,
        turns: turns.into_iter().map(WatchdogAttemptDto::from).collect(),
        activity: activity.into_iter().map(WatchdogEventDto::from).collect(),
    })
}

/// `GET /api/playbook-drafts/{id}/watchdog` — the draft's newest watchdog, live or finished, or
/// null when the draft has never been watched.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/watchdog",
    params(("id" = String, Path, description = "Draft id")),
    responses(
        (status = 200, description = "The draft's newest watchdog, or null", body = Option<WatchdogDto>),
        (status = 404, description = "No draft with that id", body = crate::api::state::ErrorBody)
    )
)]
pub(crate) async fn get_draft_watchdog(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> Response {
    if let Err(refused) = crate::playbooks::api::drafts::readable_draft(
        &state,
        &caller,
        &id,
        crate::authz::action::Verb::Read,
    )
    .await
    {
        return refused;
    }
    match crate::playbooks::watchdog::latest_for_draft(state.db.pool(), &id).await {
        Ok(Some(watchdog)) => match dto(&state.db, watchdog).await {
            Ok(dto) => Json(Some(dto)).into_response(),
            Err(e) => ApiError::from(e).into_response(),
        },
        Ok(None) => Json(None::<WatchdogDto>).into_response(),
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// `POST /api/playbook-drafts/{id}/watchdog/stop` — stop the draft's active watchdog. The current
/// run keeps running; the loop saves nothing further and launches nothing further.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/watchdog/stop",
    params(("id" = String, Path, description = "Draft id")),
    responses(
        (status = 200, description = "The stopped watchdog", body = WatchdogDto),
        (status = 403, description = "The caller may not launch this draft", body = crate::api::state::ErrorBody),
        (status = 404, description = "No draft with that id", body = crate::api::state::ErrorBody),
        (status = 409, description = "The draft has no active watchdog", body = crate::api::state::ErrorBody)
    )
)]
pub(crate) async fn stop_draft_watchdog(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> Response {
    if let Err(refused) = crate::playbooks::api::drafts::readable_draft(
        &state,
        &caller,
        &id,
        crate::authz::action::Verb::Launch,
    )
    .await
    {
        return refused;
    }
    let Some(watchdog) =
        (match crate::playbooks::watchdog::latest_for_draft(state.db.pool(), &id).await {
            Ok(found) => found,
            Err(e) => return ApiError::from(e).into_response(),
        })
    else {
        return ApiError::NotFound(format!("draft {id} has no watchdog")).into_response();
    };
    let actor = caller.subject_principal().map(|p| p.to_string());
    let reason = format!("stopped by {}", actor.as_deref().unwrap_or("an operator"));
    match crate::playbooks::watchdog::stop(state.db.pool(), &watchdog.id, &reason).await {
        Ok(true) => {}
        Ok(false) => {
            return ApiError::Conflict(format!(
                "draft {id}'s watchdog is already {}",
                watchdog.state.as_str()
            ))
            .into_response();
        }
        Err(e) => return ApiError::from(e).into_response(),
    }
    state
        .audit(
            crate::event_log::Event::now(
                &watchdog.origin_key,
                "watching",
                "stopped",
                Some(&reason),
                None,
            )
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
    match dto(&state.db, watchdog).await {
        Ok(dto) => Json(dto).into_response(),
        Err(e) => ApiError::from(e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> crate::config::WatchdogCaps {
        crate::config::WatchdogCaps {
            max_attempts: 5,
            max_cost: 25.0,
            max_time: crate::model::MaxTime::hours(12),
        }
    }

    fn request() -> WatchdogRequestDto {
        WatchdogRequestDto {
            max_attempts: None,
            max_cost: None,
            max_time: None,
            prompt: None,
        }
    }

    #[test]
    fn an_empty_request_takes_the_small_development_defaults() {
        let plan = plan(&caps(), &request()).expect("plan");
        assert_eq!(plan.max_attempts, 3);
        assert_eq!(plan.max_cost, 10.0);
        assert_eq!(plan.max_time.as_str(), "2h");
    }

    #[test]
    fn a_value_over_a_cap_is_refused_and_names_the_cap() {
        let over = WatchdogRequestDto {
            max_attempts: Some(9),
            max_cost: None,
            max_time: None,
            prompt: None,
        };
        let errors = plan(&caps(), &over).expect_err("capped");
        assert_eq!(errors[0].field, "watchdog.max_attempts");
        assert!(errors[0].message.contains("1..=5"), "{}", errors[0].message);
    }

    #[test]
    fn a_non_positive_cost_is_refused() {
        for cost in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let over = WatchdogRequestDto {
                max_attempts: None,
                max_cost: Some(cost),
                max_time: None,
                prompt: None,
            };
            assert!(plan(&caps(), &over).is_err(), "{cost} must be refused");
        }
    }

    #[test]
    fn the_repair_guidance_is_trimmed_and_capped() {
        let with = WatchdogRequestDto {
            max_attempts: None,
            max_cost: None,
            max_time: None,
            prompt: Some("  keep the graph  ".to_string()),
        };
        assert_eq!(
            plan(&caps(), &with).expect("plan").prompt.as_deref(),
            Some("keep the graph")
        );
        let long = WatchdogRequestDto {
            max_attempts: None,
            max_cost: None,
            max_time: None,
            prompt: Some("x".repeat(4097)),
        };
        let errors = plan(&caps(), &long).expect_err("capped");
        assert_eq!(errors[0].field, "watchdog.prompt");
        let empty = WatchdogRequestDto {
            max_attempts: None,
            max_cost: None,
            max_time: None,
            prompt: Some("   ".to_string()),
        };
        assert_eq!(plan(&caps(), &empty).expect("plan").prompt, None);
    }

    #[test]
    fn a_loop_time_longer_than_the_cap_is_refused() {
        let over = WatchdogRequestDto {
            max_attempts: None,
            max_cost: None,
            max_time: Some("48h".to_string()),
            prompt: None,
        };
        let errors = plan(&caps(), &over).expect_err("capped");
        assert_eq!(errors[0].field, "watchdog.max_time");
    }
}
