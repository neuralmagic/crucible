//! The watchdog sweep: one due watchdog per pass, one step of its loop. The step observes the
//! current run's terminal state, and either finishes the loop, relaunches the same pack after an
//! infrastructure failure, or runs one repair turn and relaunches the saved version.
//!
//! The task is spawned by the leader only ([`crate::daemon::run_led`]); it never touches a pod
//! directly. A relaunch is an ordinary draft launch row plus a queue hint, so dispatch, cost
//! booking and completion stay on the one existing path.

#![allow(clippy::disallowed_macros)]

use crate::client::Db;
use crate::config::ControllerCfg;
use crate::daemon::queue::{IssueKey, WorkQueue};
use crate::launches::model::NewPlaybookLaunch;
use crate::launches::store::{AdoptDraftOutcome, Attached};
use crate::model::LaunchOrigin;
use crate::playbooks::watchdog::evidence::{self, FailureBrief};
use crate::playbooks::watchdog::{self, Watchdog, WatchdogState};
use anyhow::{Context, Result};
use jiff::Timestamp;
use sqlx::Row;

/// How often a claimed watchdog step runs. One step per pass: a repair turn can take minutes, and
/// queueing more would race draft saves for no gain.
pub(crate) const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The lease a claimed step holds. A controller that dies mid-repair leaves the row claimed until
/// this expires; the next leader then re-reads the saved version and relaunches it.
const LEASE_SECS: i64 = 15 * 60;

/// How long an armed launch may take to produce a run row before the watchdog fails.
const DISPATCH_GRACE_SECS: i64 = 30 * 60;

/// What a terminal run means for the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunEnd {
    Passed,
    Cancelled,
    Infrastructure,
    Budget,
    Failed,
}

fn classify(status: &str) -> RunEnd {
    match status {
        "finished" | "complete" | "solved" => RunEnd::Passed,
        "cancelled" => RunEnd::Cancelled,
        "incomplete" | "no-session" | "infrastructure-error" => RunEnd::Infrastructure,
        "budget" => RunEnd::Budget,
        _ => RunEnd::Failed,
    }
}

fn next_check_after(secs: i64) -> String {
    crate::clock::stamp(Timestamp::now() + jiff::SignedDuration::from_secs(secs))
}

fn one_line(text: &str) -> String {
    let line: String = text.chars().take(400).collect();
    line.replace(['\r', '\n'], " ")
}

/// The sweep task. One pass every [`SWEEP_INTERVAL`]; a claimed step runs inline so two repairs
/// never race the same draft.
pub(crate) async fn run(db: Db, cfg: ControllerCfg, queue: WorkQueue) {
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        if let Err(e) = sweep_once(&db, &cfg, &queue).await {
            tracing::warn!(error = format!("{e:#}"), "watchdog sweep: pass failed");
        }
    }
}

/// Claim one due watchdog and take one step. Errors from the step are recorded on the row and the
/// row is rescheduled, so a transient database or provider failure never silently drops a loop.
pub(crate) async fn sweep_once(db: &Db, cfg: &ControllerCfg, queue: &WorkQueue) -> Result<()> {
    let now = Timestamp::now();
    let Some(watchdog) = watchdog::claim_due(db.pool(), now, LEASE_SECS).await? else {
        return Ok(());
    };
    match step(db, cfg, queue, &watchdog, now).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(watchdog.attempts + 1),
                "error",
                &one_line(&format!("step failed: {e:#}")),
            )
            .await;
            watchdog::reschedule(
                db.pool(),
                &watchdog.id,
                watchdog.state,
                &next_check_after(60),
            )
            .await?;
            Err(e)
        }
    }
}

struct StepRun {
    run_id: String,
    status: String,
    cost_usd: f64,
    created_at: String,
}

async fn current_run(db: &Db, launch_key: &str) -> Result<Option<StepRun>> {
    let row = sqlx::query(
        "SELECT run_id, status, cost_usd, created_at FROM runs WHERE issue = $1 \
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(launch_key)
    .fetch_optional(db.pool())
    .await
    .context("reading a watchdog launch's run")?;
    row.as_ref()
        .map(|row| {
            Ok(StepRun {
                run_id: row.try_get("run_id")?,
                status: row.try_get("status")?,
                cost_usd: row.try_get("cost_usd").unwrap_or(0.0),
                created_at: row.try_get("created_at")?,
            })
        })
        .transpose()
}

/// The reason a launch parked before dispatching a run, when it did. A parked launch is terminal;
/// no repair turn can change what the controller refused before the engine started.
async fn parked_reason(db: &Db, launch_key: &str) -> Result<Option<String>> {
    let row = sqlx::query("SELECT status, parked_reason FROM issues WHERE key = $1")
        .bind(launch_key)
        .fetch_optional(db.pool())
        .await
        .context("reading a watchdog launch's status")?;
    let Some(row) = row else {
        return Ok(None);
    };
    let status: String = row.try_get("status")?;
    if status != "parked" {
        return Ok(None);
    }
    let reason: Option<String> = row.try_get("parked_reason")?;
    Ok(Some(
        reason
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "the launch parked without a recorded reason".to_string()),
    ))
}

async fn step(
    db: &Db,
    cfg: &ControllerCfg,
    queue: &WorkQueue,
    watchdog: &Watchdog,
    now: Timestamp,
) -> Result<()> {
    if watchdog.stop_requested {
        watchdog::finish(
            db.pool(),
            &watchdog.id,
            WatchdogState::Stopped,
            watchdog.stop_reason.as_deref(),
        )
        .await?;
        return Ok(());
    }
    // A repair turn that saved a compiling version just before the controller died: relaunch it
    // rather than spending another turn.
    if watchdog.state == WatchdogState::Authoring
        && let Some(version) = watchdog.produced_version
    {
        let _ = relaunch_terminal(db, queue, watchdog, version).await?;
        return Ok(());
    }
    let Some(launch_key) = watchdog.current_launch_key.as_deref() else {
        watchdog::finish(
            db.pool(),
            &watchdog.id,
            WatchdogState::Failed,
            Some("the watchdog has no launch to watch"),
        )
        .await?;
        return Ok(());
    };
    let Some(run) = current_run(db, launch_key).await? else {
        if let Some(reason) = parked_reason(db, launch_key).await? {
            let failure = format!("the launch parked before dispatching a run: {reason}");
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(watchdog.attempts + 1),
                "error",
                &one_line(&failure),
            )
            .await?;
            watchdog::finish(
                db.pool(),
                &watchdog.id,
                WatchdogState::Failed,
                Some(failure.as_str()),
            )
            .await?;
            return Ok(());
        }
        let armed: Timestamp = watchdog.created_at.parse().map_err(|e| {
            anyhow::anyhow!(
                "watchdog created_at {} is not an instant: {e}",
                watchdog.created_at
            )
        })?;
        if now.duration_since(armed) > jiff::SignedDuration::from_secs(DISPATCH_GRACE_SECS) {
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(watchdog.attempts + 1),
                "error",
                "the armed launch never dispatched a run",
            )
            .await?;
            watchdog::finish(
                db.pool(),
                &watchdog.id,
                WatchdogState::Failed,
                Some("the armed launch never dispatched a run"),
            )
            .await?;
            return Ok(());
        }
        watchdog::reschedule(
            db.pool(),
            &watchdog.id,
            watchdog.state,
            &next_check_after(15),
        )
        .await?;
        return Ok(());
    };
    if run.status == "running" {
        watchdog::reschedule(
            db.pool(),
            &watchdog.id,
            watchdog.state,
            &next_check_after(15),
        )
        .await?;
        return Ok(());
    }

    let end = classify(&run.status);
    let brief = if matches!(
        end,
        RunEnd::Passed | RunEnd::Cancelled | RunEnd::Infrastructure
    ) {
        None
    } else {
        // A run that never wrote a session is infrastructure, not a pack failure, even when its
        // status token is unrecognized: the evidence decides.
        match evidence::collect(db, &run.run_id).await {
            Ok(brief) if !brief.failed.is_empty() => Some(brief),
            Ok(_) if end == RunEnd::Failed => {
                watchdog::event(
                    db.pool(),
                    &watchdog.id,
                    Some(watchdog.attempts + 1),
                    "run",
                    "the run failed without a failing task; retrying it unchanged",
                )
                .await?;
                None
            }
            Ok(_) => None,
            Err(e) => {
                watchdog::event(
                    db.pool(),
                    &watchdog.id,
                    Some(watchdog.attempts + 1),
                    "error",
                    &one_line(&format!("reading the failed run's evidence: {e:#}")),
                )
                .await?;
                None
            }
        }
    };
    let failure_json = brief
        .as_ref()
        .and_then(|brief| serde_json::to_value(brief).ok());
    watchdog::observe_terminal(
        db.pool(),
        watchdog,
        &run.run_id,
        &run.status,
        run.cost_usd,
        failure_json.as_ref(),
    )
    .await?;
    let attempt = watchdog.attempts + 1;
    watchdog::event(
        db.pool(),
        &watchdog.id,
        Some(attempt),
        "run",
        &one_line(&format!(
            "run {} ended {} (${:.2})",
            run.run_id, run.status, run.cost_usd
        )),
    )
    .await?;
    let failed_tasks = brief
        .as_ref()
        .map(|brief| {
            brief
                .failed
                .iter()
                .filter_map(|task| serde_json::to_value(task).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    match end {
        RunEnd::Passed => {
            watchdog::record_attempt(
                db.pool(),
                &watchdog.id,
                attempt,
                Some(launch_key),
                Some(&run.run_id),
                Some(&run.status),
                Some(run.cost_usd),
                watchdog.base_version,
                None,
                "passed",
                "",
                &[],
                &failed_tasks,
                None,
                None,
                &[],
                &run.created_at,
            )
            .await?;
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(attempt),
                "state",
                "playbook passed",
            )
            .await?;
            watchdog::finish(db.pool(), &watchdog.id, WatchdogState::Passed, None).await?;
            Ok(())
        }
        RunEnd::Cancelled => {
            watchdog::record_attempt(
                db.pool(),
                &watchdog.id,
                attempt,
                Some(launch_key),
                Some(&run.run_id),
                Some(&run.status),
                Some(run.cost_usd),
                watchdog.base_version,
                None,
                "stopped",
                "the run was cancelled",
                &[],
                &failed_tasks,
                None,
                None,
                &[],
                &run.created_at,
            )
            .await?;
            watchdog::finish(
                db.pool(),
                &watchdog.id,
                WatchdogState::Stopped,
                Some("the run was cancelled"),
            )
            .await?;
            Ok(())
        }
        RunEnd::Infrastructure => {
            if let Err(cap) = watchdog.may_continue(now) {
                watchdog::record_attempt(
                    db.pool(),
                    &watchdog.id,
                    attempt,
                    Some(launch_key),
                    Some(&run.run_id),
                    Some(&run.status),
                    Some(run.cost_usd),
                    watchdog.base_version,
                    None,
                    "exhausted",
                    &cap,
                    &[],
                    &failed_tasks,
                    None,
                    None,
                    &[],
                    &run.created_at,
                )
                .await?;
                watchdog::finish(
                    db.pool(),
                    &watchdog.id,
                    WatchdogState::Exhausted,
                    Some(&cap),
                )
                .await?;
                return Ok(());
            }
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(attempt),
                "run",
                "infrastructure failure; relaunching the same pack without a repair",
            )
            .await?;
            let version = watchdog
                .base_version
                .unwrap_or_else(|| watchdog.produced_version.unwrap_or_default());
            let outcome = relaunch_terminal(db, queue, watchdog, version).await?;
            let (launch_key, label, diagnosis) = match outcome {
                RelaunchOutcome::Launched(key) => (
                    Some(key),
                    "infrastructure",
                    "relaunched unchanged".to_string(),
                ),
                RelaunchOutcome::Refused(reason) => (None, "relaunch-failed", reason),
            };
            watchdog::record_attempt(
                db.pool(),
                &watchdog.id,
                attempt,
                launch_key.as_deref(),
                Some(&run.run_id),
                Some(&run.status),
                Some(run.cost_usd),
                watchdog.base_version,
                None,
                label,
                &diagnosis,
                &[],
                &failed_tasks,
                None,
                None,
                &[],
                &run.created_at,
            )
            .await?;
            Ok(())
        }
        RunEnd::Budget | RunEnd::Failed => {
            if let Err(cap) = watchdog.may_continue(now) {
                watchdog::record_attempt(
                    db.pool(),
                    &watchdog.id,
                    attempt,
                    Some(launch_key),
                    Some(&run.run_id),
                    Some(&run.status),
                    Some(run.cost_usd),
                    watchdog.base_version,
                    None,
                    "exhausted",
                    &cap,
                    &[],
                    &failed_tasks,
                    None,
                    None,
                    &[],
                    &run.created_at,
                )
                .await?;
                watchdog::event(
                    db.pool(),
                    &watchdog.id,
                    Some(attempt),
                    "state",
                    &one_line(&format!("stopping: {cap}")),
                )
                .await?;
                watchdog::finish(
                    db.pool(),
                    &watchdog.id,
                    WatchdogState::Exhausted,
                    Some(&cap),
                )
                .await?;
                return Ok(());
            }
            let Some(brief) = brief else {
                // No failing task to repair: relaunch the same version within the caps.
                watchdog::event(
                    db.pool(),
                    &watchdog.id,
                    Some(attempt),
                    "run",
                    "no task evidence; relaunching unchanged",
                )
                .await?;
                let version = watchdog.base_version.unwrap_or_default();
                let outcome = relaunch_terminal(db, queue, watchdog, version).await?;
                let (launch_key, label, diagnosis) = match outcome {
                    RelaunchOutcome::Launched(key) => {
                        (Some(key), "relaunched", "no task evidence".to_string())
                    }
                    RelaunchOutcome::Refused(reason) => (None, "relaunch-failed", reason),
                };
                watchdog::record_attempt(
                    db.pool(),
                    &watchdog.id,
                    attempt,
                    launch_key.as_deref(),
                    Some(&run.run_id),
                    Some(&run.status),
                    Some(run.cost_usd),
                    watchdog.base_version,
                    None,
                    label,
                    &diagnosis,
                    &[],
                    &failed_tasks,
                    None,
                    None,
                    &[],
                    &run.created_at,
                )
                .await?;
                return Ok(());
            };
            repair_and_relaunch(
                db,
                cfg,
                queue,
                watchdog,
                attempt,
                &run,
                launch_key,
                brief,
                failed_tasks,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn repair_and_relaunch(
    db: &Db,
    cfg: &ControllerCfg,
    queue: &WorkQueue,
    watchdog: &Watchdog,
    attempt: i64,
    run: &StepRun,
    launch_key: &str,
    brief: FailureBrief,
    failed_tasks: Vec<serde_json::Value>,
) -> Result<()> {
    let Some((base_version, _)) = watchdog::draft_files(db.pool(), &watchdog.draft_id).await?
    else {
        watchdog::finish(
            db.pool(),
            &watchdog.id,
            WatchdogState::Failed,
            Some("the draft has no saved version to repair"),
        )
        .await?;
        return Ok(());
    };
    watchdog::begin_authoring(db.pool(), &watchdog.id, base_version).await?;
    watchdog::event(
        db.pool(),
        &watchdog.id,
        Some(attempt),
        "author",
        &one_line(&format!(
            "repairing version {base_version} from {} failed task(s)",
            brief.failed.len()
        )),
    )
    .await?;
    match watchdog::author::repair(db, cfg, watchdog, &brief).await {
        Ok(repair) => {
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(attempt),
                "author",
                &one_line(&format!(
                    "{} saved version {} via {} (${:.2}): {}",
                    repair.model,
                    repair.saved_version,
                    repair.changed_files.join(", "),
                    repair.cost_usd,
                    repair.diagnosis
                )),
            )
            .await?;
            let outcome = relaunch_terminal(db, queue, watchdog, repair.saved_version).await?;
            let (launch_key, label, diagnosis) = match outcome {
                RelaunchOutcome::Launched(key) => {
                    (Some(key), "relaunched", repair.diagnosis.clone())
                }
                RelaunchOutcome::Refused(reason) => (
                    None,
                    "relaunch-failed",
                    format!("{}; the relaunch was refused: {reason}", repair.diagnosis),
                ),
            };
            watchdog::record_attempt(
                db.pool(),
                &watchdog.id,
                attempt,
                launch_key.as_deref(),
                Some(&run.run_id),
                Some(&run.status),
                Some(run.cost_usd),
                Some(base_version),
                Some(repair.saved_version),
                label,
                &diagnosis,
                &repair.changed_files,
                &failed_tasks,
                Some(&repair.model),
                Some(repair.cost_usd),
                &repair.diagnostics,
                &run.created_at,
            )
            .await?;
            Ok(())
        }
        Err(watchdog::author::RepairError::Stopped(reason)) => {
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(attempt),
                "state",
                &one_line(&format!("stopped: {reason}")),
            )
            .await?;
            watchdog::finish(
                db.pool(),
                &watchdog.id,
                WatchdogState::Stopped,
                Some(&reason),
            )
            .await?;
            Ok(())
        }
        Err(watchdog::author::RepairError::Failed(reason)) => {
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(attempt),
                "error",
                &one_line(&reason),
            )
            .await?;
            watchdog::record_attempt(
                db.pool(),
                &watchdog.id,
                attempt,
                Some(launch_key),
                Some(&run.run_id),
                Some(&run.status),
                Some(run.cost_usd),
                Some(base_version),
                None,
                "author-failed",
                &reason,
                &[],
                &failed_tasks,
                None,
                None,
                &[],
                &run.created_at,
            )
            .await?;
            watchdog::finish(
                db.pool(),
                &watchdog.id,
                WatchdogState::Failed,
                Some(&reason),
            )
            .await?;
            Ok(())
        }
    }
}

/// The launch row a relaunch copies from: the armed launch's authorization, read once per
/// attempt.
struct ArmedLaunch {
    params: Vec<(String, String)>,
    max_cost: f64,
    max_time: crate::model::MaxTime,
    created_by: Option<String>,
    owner: Option<String>,
    launcher_groups: Vec<String>,
    choice_snapshots: serde_json::Value,
}

async fn armed_launch(db: &Db, key: &str) -> Result<ArmedLaunch, String> {
    let row = sqlx::query(
        "SELECT params, max_cost, max_time, created_by, owner, launcher_groups, choice_snapshots \
         FROM playbook_launches WHERE key = $1",
    )
    .bind(key)
    .fetch_optional(db.pool())
    .await
    .map_err(|e| format!("reading the armed launch: {e}"))?
    .ok_or_else(|| format!("the armed launch {key} is gone"))?;
    let params: serde_json::Value = row.try_get("params").map_err(|e| e.to_string())?;
    let params = crate::launches::store::decode_params(&params);
    let max_time: String = row.try_get("max_time").map_err(|e| e.to_string())?;
    let max_time = crate::model::MaxTime::parse(&max_time)?;
    let groups: serde_json::Value = row.try_get("launcher_groups").map_err(|e| e.to_string())?;
    let launcher_groups = serde_json::from_value(groups).unwrap_or_default();
    let choice_snapshots: serde_json::Value =
        row.try_get("choice_snapshots").map_err(|e| e.to_string())?;
    Ok(ArmedLaunch {
        params,
        max_cost: row.try_get("max_cost").map_err(|e| e.to_string())?,
        max_time,
        created_by: row.try_get("created_by").map_err(|e| e.to_string())?,
        owner: row.try_get("owner").map_err(|e| e.to_string())?,
        launcher_groups,
        choice_snapshots,
    })
}

/// The result of a relaunch that may have refused: a launched key, or the reason the loop is now
/// terminal.
enum RelaunchOutcome {
    Launched(String),
    Refused(String),
}

/// Relaunch, and on any refusal end the loop rather than retry it forever: a draft that moved, a
/// pack that no longer compiles, invalid params, or a stop all mean the next sweep must not launch.
async fn relaunch_terminal(
    db: &Db,
    queue: &WorkQueue,
    watchdog: &Watchdog,
    version: i64,
) -> Result<RelaunchOutcome> {
    match relaunch_saved(db, queue, watchdog, version).await {
        Ok(key) => Ok(RelaunchOutcome::Launched(key)),
        Err(e) => {
            let reason = format!("{e:#}");
            let stopping = watchdog::stop_requested(db.pool(), &watchdog.id)
                .await
                .unwrap_or(false);
            let state = if stopping {
                WatchdogState::Stopped
            } else {
                WatchdogState::Failed
            };
            watchdog::event(
                db.pool(),
                &watchdog.id,
                Some(watchdog.attempts + 1),
                "error",
                &one_line(&format!("the relaunch was refused: {reason}")),
            )
            .await?;
            watchdog::finish(db.pool(), &watchdog.id, state, Some(&reason)).await?;
            Ok(RelaunchOutcome::Refused(reason))
        }
    }
}

/// Mint the next launch of the draft at `version`, under the armed launch's authorization, and
/// point the watchdog at it.
async fn relaunch_saved(
    db: &Db,
    queue: &WorkQueue,
    watchdog: &Watchdog,
    version: i64,
) -> Result<String> {
    let latest = crate::playbooks::drafts::latest(db.pool(), &watchdog.draft_id)
        .await
        .map_err(|e| anyhow::anyhow!("reading the draft: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("draft {} is gone", watchdog.draft_id))?;
    if latest.version != version {
        anyhow::bail!(
            "the draft moved to version {} after the repair saved {version}; the watchdog stops \
             instead of launching an unvetted save",
            latest.version
        );
    }
    let (Some(schema), Some(schema_digest)) = (latest.params_schema, latest.schema_digest) else {
        anyhow::bail!(
            "version {version} of draft {} did not compile, so it cannot be relaunched",
            watchdog.draft_id
        );
    };
    let armed = armed_launch(db, &watchdog.origin_key)
        .await
        .map_err(anyhow::Error::msg)?;
    let params = crate::playbooks::registry::validate_params(
        &schema,
        &armed.params.iter().cloned().collect(),
    )
    .map_err(|fields| {
        anyhow::anyhow!(
            "the repair changed the launch params schema; the watchdog stops: {}",
            fields
                .into_iter()
                .map(|f| format!("{}: {}", f.field, f.message))
                .collect::<Vec<_>>()
                .join("; ")
        )
    })?;
    let draft = crate::playbooks::drafts::get(db.pool(), &watchdog.draft_id)
        .await
        .map_err(|e| anyhow::anyhow!("reading the draft: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("draft {} is gone", watchdog.draft_id))?;
    let remaining_secs = (watchdog.deadline_at.parse::<Timestamp>().ok())
        .map(|deadline| deadline.duration_since(Timestamp::now()).as_secs().max(60) as u64)
        .unwrap_or(armed.max_time.secs());
    let max_time =
        crate::model::MaxTime::parse(&format!("{}s", armed.max_time.secs().min(remaining_secs)))
            .map_err(anyhow::Error::msg)?;
    let max_cost = watchdog.next_run_ceiling(armed.max_cost);
    if max_cost <= 0.0 {
        anyhow::bail!(
            "the watchdog has spent ${:.2} of its ${:.2} budget",
            watchdog.spent_usd,
            watchdog.max_cost
        );
    }
    let exposure = crate::playbooks::drafts::exposure_of(db.pool(), &watchdog.draft_id, version)
        .await
        .map_err(|e| anyhow::anyhow!("computing the launch's exposure: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("no exposure for draft version {version}"))?;
    let issue = crate::issues::store::get_issue(db.pool(), &watchdog.origin_key).await?;
    let (dispatch_target, provider, model) = match &issue {
        Some(issue) => (
            issue.dispatch_target.clone(),
            issue.agent_provider.clone(),
            issue.agent_model.clone(),
        ),
        None => (None, None, None),
    };
    let repo = draft
        .graduation_repo
        .as_deref()
        .unwrap_or(crate::playbooks::registry::DRAFT_LAUNCH_REPO);
    let title = format!("draft {}: {}", watchdog.draft_id, draft.description);
    let key = format!("playbook:{}:{}", watchdog.draft_id, uuid::Uuid::now_v7());
    let groups_json = serde_json::to_value(&armed.launcher_groups)?;
    let launch = NewPlaybookLaunch {
        choice_snapshots: Some(&armed.choice_snapshots),
        playbook: &watchdog.draft_id,
        repo,
        title: &title,
        params: &params,
        schema_digest: &schema_digest,
        max_cost,
        max_time: &max_time,
        advance_dedupe: false,
        dedupe_schedule: None,
        origin: LaunchOrigin::Draft,
        draft_version: Some(version),
        created_by: armed.created_by.as_deref(),
        owner: armed.owner.as_deref(),
        launcher_groups: Some(&groups_json),
        rerun: None,
        dispatch: crate::launches::model::DispatchPin {
            target: dispatch_target.as_deref(),
            provider: provider.as_deref(),
            model: model.as_deref(),
        },
    };
    if watchdog::stop_requested(db.pool(), &watchdog.id)
        .await
        .unwrap_or(false)
    {
        anyhow::bail!("an operator stopped the watchdog before the relaunch");
    }
    let outcome = crate::launches::store::adopt_draft_launch(
        db.pool(),
        &key,
        &launch,
        &exposure,
        &Attached {
            call: None,
            files: &[],
        },
    )
    .await?;
    match outcome {
        AdoptDraftOutcome::Adopted => {}
        AdoptDraftOutcome::UnknownDraft => {
            anyhow::bail!("draft {} vanished during the relaunch", watchdog.draft_id)
        }
        AdoptDraftOutcome::Saved { current } => {
            anyhow::bail!(
                "draft {} was saved during the relaunch (now {current}); the watchdog stops",
                watchdog.draft_id
            )
        }
    }
    watchdog::follow_launch(
        db.pool(),
        &watchdog.id,
        &key,
        version,
        &next_check_after(20),
    )
    .await?;
    watchdog::event(
        db.pool(),
        &watchdog.id,
        Some(watchdog.attempts + 1),
        "state",
        &one_line(&format!(
            "launched {key} at version {version} (max_cost {max_cost}, max_time {max_time})"
        )),
    )
    .await?;
    queue.enqueue_urgent(IssueKey(key.clone()));
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_run_passes_and_an_errored_one_is_repaired() {
        assert_eq!(classify("finished"), RunEnd::Passed);
        assert_eq!(classify("error"), RunEnd::Failed);
        assert_eq!(classify("budget"), RunEnd::Budget);
    }

    #[test]
    fn a_run_that_never_wrote_a_session_is_infrastructure() {
        assert_eq!(classify("incomplete"), RunEnd::Infrastructure);
        assert_eq!(classify("no-session"), RunEnd::Infrastructure);
        assert_eq!(classify("infrastructure-error"), RunEnd::Infrastructure);
    }

    #[test]
    fn a_cancelled_run_stops_the_loop() {
        assert_eq!(classify("cancelled"), RunEnd::Cancelled);
    }

    #[test]
    fn an_unknown_terminal_status_is_treated_as_a_failure() {
        assert_eq!(classify("something-new"), RunEnd::Failed);
    }
}
