//! The development watchdog: a draft launch the controller keeps watching, repairing and
//! relaunching until the playbook passes or a cap stops it.
//!
//! A watchdog is armed by a draft launch with a [`WatchdogRequest`](crate::playbooks::api::watchdog)
//! and inherits that launch's authorization: the same params, per-run ceilings, owner and group
//! snapshot, provider pin and dispatch target. It never widens any of them. Each attempt mints an
//! ordinary draft launch row, so a watchdog run is a run downstream of the one launch path.
//!
//! The loop is a controller task, not a run pod, so it survives the launcher's laptop closing.
//! A repair turn is one bounded chat call over the draft's current files and the failed run's
//! task evidence; the controller writes the result as a new draft save (which compiles it) and
//! relaunches only a save that compiled. The caps are the armed launch's: attempts, total spend
//! and a deadline. A stop request is terminal and takes effect before the next save or launch.

#![allow(clippy::disallowed_macros)]

use anyhow::{Context, Result, bail};
use sqlx::{PgPool, Row};
#[cfg(feature = "autoresearch")]
use std::collections::BTreeMap;

#[cfg(feature = "autoresearch")]
pub(crate) mod author;
#[cfg(feature = "autoresearch")]
pub(crate) mod evidence;
#[cfg(feature = "autoresearch")]
pub(crate) mod sweep;

use crate::wire_enum::wire_enum;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchdogState {
    Watching,
    Authoring,
    Passed,
    Exhausted,
    Stopped,
    Failed,
}

wire_enum!(WatchdogState, "watchdog state", both, {
    WatchdogState::Watching => "watching",
    WatchdogState::Authoring => "authoring",
    WatchdogState::Passed => "passed",
    WatchdogState::Exhausted => "exhausted",
    WatchdogState::Stopped => "stopped",
    WatchdogState::Failed => "failed",
});

impl WatchdogState {
    /// A state no sweep looks at again.
    pub(crate) fn is_terminal(self) -> bool {
        matches!(
            self,
            WatchdogState::Passed
                | WatchdogState::Exhausted
                | WatchdogState::Stopped
                | WatchdogState::Failed
        )
    }
}

/// One `playbook_watchdogs` row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Watchdog {
    pub id: String,
    pub draft_id: String,
    pub origin_key: String,
    pub owner: Option<String>,
    pub created_by: Option<String>,
    pub launcher_groups: Vec<String>,
    pub state: WatchdogState,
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
    pub provider: Option<String>,
    pub model: Option<String>,
    pub dispatch_target: Option<String>,
    /// The launcher's repair guidance, shown to every repair turn.
    pub prompt: Option<String>,
    pub last_outcome: Option<String>,
    pub last_failure: Option<serde_json::Value>,
    pub next_check_at: String,
    pub lease_until: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Watchdog {
    /// Whether the caps still allow another relaunch at `now`.
    #[cfg(feature = "autoresearch")]
    pub(crate) fn may_continue(&self, now: jiff::Timestamp) -> Result<(), String> {
        if self.stop_requested {
            return Err("stopped by an operator".to_string());
        }
        if self.attempts >= self.max_attempts {
            return Err(format!(
                "attempt cap reached: {} of {}",
                self.attempts, self.max_attempts
            ));
        }
        let deadline: jiff::Timestamp = self
            .deadline_at
            .parse()
            .map_err(|e| format!("deadline {} is not an instant: {e}", self.deadline_at))?;
        if now >= deadline {
            return Err(format!("deadline {} passed", self.deadline_at));
        }
        if self.spent_usd >= self.max_cost {
            return Err(format!(
                "cost cap reached: ${:.2} of ${:.2}",
                self.spent_usd, self.max_cost
            ));
        }
        Ok(())
    }

    /// The per-run ceiling the next relaunch may ask for: the armed launch's own ceiling, cut to
    /// what the loop has left so one run cannot overrun the watchdog's total.
    #[cfg(feature = "autoresearch")]
    pub(crate) fn next_run_ceiling(&self, armed_max_cost: f64) -> f64 {
        let remaining = (self.max_cost - self.spent_usd).max(0.0);
        armed_max_cost.min(remaining)
    }
}

/// What arming a watchdog needs. Built from the launch the watchdog rides on.
#[derive(Debug, Clone)]
pub(crate) struct NewWatchdog {
    pub id: String,
    pub draft_id: String,
    pub origin_key: String,
    pub owner: Option<String>,
    pub created_by: Option<String>,
    pub launcher_groups: Vec<String>,
    pub max_attempts: i64,
    pub max_cost: f64,
    pub max_time: String,
    pub deadline_at: String,
    pub base_version: Option<i64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub dispatch_target: Option<String>,
    /// The launcher's repair guidance, shown to every repair turn.
    pub prompt: Option<String>,
}

/// One attempt row, as the timeline shows it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attempt {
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

/// One activity line, oldest first by `seq`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Event {
    pub seq: i64,
    pub at: String,
    pub attempt: Option<i64>,
    pub kind: String,
    pub line: String,
}

const COLS: &str = "id, draft_id, origin_key, owner, created_by, launcher_groups, state, \
     max_attempts, attempts, max_cost, spent_usd, max_time, deadline_at, current_launch_key, \
     current_run_id, base_version, produced_version, stop_requested, stop_reason, provider, model, \
     dispatch_target, prompt, last_outcome, last_failure, next_check_at, lease_until, created_at, \
     updated_at";

fn row_to_watchdog(row: &sqlx::postgres::PgRow) -> Result<Watchdog> {
    let groups: serde_json::Value = row.try_get("launcher_groups")?;
    let launcher_groups = serde_json::from_value::<Vec<String>>(groups)
        .context("decoding a watchdog's launcher groups")?;
    Ok(Watchdog {
        id: row.try_get("id")?,
        draft_id: row.try_get("draft_id")?,
        origin_key: row.try_get("origin_key")?,
        owner: row.try_get("owner")?,
        created_by: row.try_get("created_by")?,
        launcher_groups,
        state: WatchdogState::parse(row.try_get::<String, _>("state")?.as_str())?,
        max_attempts: row.try_get("max_attempts")?,
        attempts: row.try_get("attempts")?,
        max_cost: row.try_get("max_cost")?,
        spent_usd: row.try_get("spent_usd")?,
        max_time: row.try_get("max_time")?,
        deadline_at: row.try_get("deadline_at")?,
        current_launch_key: row.try_get("current_launch_key")?,
        current_run_id: row.try_get("current_run_id")?,
        base_version: row.try_get("base_version")?,
        produced_version: row.try_get("produced_version")?,
        stop_requested: row.try_get("stop_requested")?,
        stop_reason: row.try_get("stop_reason")?,
        provider: row.try_get("provider")?,
        model: row.try_get("model")?,
        dispatch_target: row.try_get("dispatch_target")?,
        prompt: row.try_get("prompt")?,
        last_outcome: row.try_get("last_outcome")?,
        last_failure: row.try_get("last_failure")?,
        next_check_at: row.try_get("next_check_at")?,
        lease_until: row.try_get("lease_until")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// Arm a watchdog for an already-minted launch. Refused when the draft already has an active
/// loop: two loops would race each other's draft saves.
pub(crate) async fn arm(pool: &PgPool, new: &NewWatchdog) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    let groups = serde_json::to_value(&new.launcher_groups).context("encoding launcher groups")?;
    let result = sqlx::query(
        "INSERT INTO playbook_watchdogs \
         (id, draft_id, origin_key, owner, created_by, launcher_groups, state, max_attempts, \
          attempts, max_cost, spent_usd, max_time, deadline_at, current_launch_key, base_version, \
          provider, model, dispatch_target, next_check_at, created_at, updated_at, prompt) \
         VALUES ($1, $2, $3, $4, $5, $6, 'watching', $7, 0, $8, 0, $9, $10, $3, $11, $12, $13, \
                 $14, $15, $15, $15, $16)",
    )
    .bind(&new.id)
    .bind(&new.draft_id)
    .bind(&new.origin_key)
    .bind(&new.owner)
    .bind(&new.created_by)
    .bind(&groups)
    .bind(new.max_attempts)
    .bind(new.max_cost)
    .bind(&new.max_time)
    .bind(&new.deadline_at)
    .bind(new.base_version)
    .bind(&new.provider)
    .bind(&new.model)
    .bind(&new.dispatch_target)
    .bind(&now)
    .bind(&new.prompt)
    .execute(pool)
    .await;
    match result {
        Ok(_) => {
            event(
                pool,
                &new.id,
                None,
                "state",
                &format!("watching the armed launch {}", new.origin_key),
            )
            .await?;
            Ok(())
        }
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_unique_violation()) =>
        {
            bail!(
                "draft {} already has an active watchdog; stop it before arming another",
                new.draft_id
            )
        }
        Err(e) => Err(e).context("arming a playbook watchdog"),
    }
}

/// Remove a watchdog armed for a launch that was never adopted. Only an untouched, watching row
/// can be disarmed, so a racing sweep's progress is never discarded.
pub(crate) async fn disarm(pool: &PgPool, id: &str) -> Result<()> {
    sqlx::query(
        "DELETE FROM playbook_watchdogs WHERE id = $1 AND state = 'watching' AND attempts = 0",
    )
    .bind(id)
    .execute(pool)
    .await
    .context("disarming a playbook watchdog")?;
    Ok(())
}

/// Read one watchdog.
pub(crate) async fn get(pool: &PgPool, id: &str) -> Result<Option<Watchdog>> {
    let sql = const_format::formatcp!("SELECT {COLS} FROM playbook_watchdogs WHERE id = $1");
    let row = sqlx::query(sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .context("reading a playbook watchdog")?;
    row.as_ref().map(row_to_watchdog).transpose()
}

/// The newest watchdog of a draft, live or terminal.
pub(crate) async fn latest_for_draft(pool: &PgPool, draft_id: &str) -> Result<Option<Watchdog>> {
    let sql = const_format::formatcp!(
        "SELECT {COLS} FROM playbook_watchdogs WHERE draft_id = $1 \
         ORDER BY created_at DESC, id DESC LIMIT 1"
    );
    let row = sqlx::query(sql)
        .bind(draft_id)
        .fetch_optional(pool)
        .await
        .context("reading a draft's watchdog")?;
    row.as_ref().map(row_to_watchdog).transpose()
}

/// The newest watchdog armed for a launch, live or terminal. A launch's watchdog is identified by
/// the launch it was armed against; a relaunch mints a new launch row inside the same loop.
pub(crate) async fn latest_for_launch(pool: &PgPool, launch_key: &str) -> Result<Option<Watchdog>> {
    let sql = const_format::formatcp!(
        "SELECT {COLS} FROM playbook_watchdogs WHERE origin_key = $1 \
         ORDER BY created_at DESC, id DESC LIMIT 1"
    );
    let row = sqlx::query(sql)
        .bind(launch_key)
        .fetch_optional(pool)
        .await
        .context("reading a launch's watchdog")?;
    row.as_ref().map(row_to_watchdog).transpose()
}

/// Claim one due watchdog for this sweep, leasing it so a crashed step is retried after the
/// lease, not held forever.
#[cfg(feature = "autoresearch")]
pub(crate) async fn claim_due(
    pool: &PgPool,
    now: jiff::Timestamp,
    lease_secs: i64,
) -> Result<Option<Watchdog>> {
    let now_s = crate::clock::stamp(now);
    let lease_until = crate::clock::stamp(now + jiff::SignedDuration::from_secs(lease_secs));
    let sql = const_format::formatcp!(
        "UPDATE playbook_watchdogs SET lease_until = $2, updated_at = $1 \
         WHERE id = ( \
             SELECT id FROM playbook_watchdogs \
             WHERE state IN ('watching', 'authoring') AND next_check_at <= $1 \
               AND (lease_until IS NULL OR lease_until < $1) \
             ORDER BY next_check_at, id LIMIT 1 FOR UPDATE SKIP LOCKED) \
         RETURNING {COLS}"
    );
    let row = sqlx::query(sql)
        .bind(&now_s)
        .bind(&lease_until)
        .fetch_optional(pool)
        .await
        .context("claiming a due playbook watchdog")?;
    row.as_ref().map(row_to_watchdog).transpose()
}

/// Release a claim and schedule the next look.
#[cfg(feature = "autoresearch")]
pub(crate) async fn reschedule(
    pool: &PgPool,
    id: &str,
    state: WatchdogState,
    next_check_at: &str,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        "UPDATE playbook_watchdogs SET state = $2, next_check_at = $3, lease_until = NULL, \
         updated_at = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(state.as_str())
    .bind(next_check_at)
    .bind(&now)
    .execute(pool)
    .await
    .context("rescheduling a playbook watchdog")?;
    Ok(())
}

/// A terminal state: no further sweep looks at the row.
#[cfg(feature = "autoresearch")]
pub(crate) async fn finish(
    pool: &PgPool,
    id: &str,
    state: WatchdogState,
    reason: Option<&str>,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        "UPDATE playbook_watchdogs SET state = $2, stop_reason = COALESCE($3, stop_reason), \
         lease_until = NULL, next_check_at = $4, updated_at = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(state.as_str())
    .bind(reason)
    .bind(&now)
    .execute(pool)
    .await
    .context("finishing a playbook watchdog")?;
    Ok(())
}

/// Record the terminal run the sweep just observed: the run id (once, for cost booking), its
/// status, and the failure brief the next prompt uses.
#[cfg(feature = "autoresearch")]
pub(crate) async fn observe_terminal(
    pool: &PgPool,
    watchdog: &Watchdog,
    run_id: &str,
    run_status: &str,
    run_cost: f64,
    failure: Option<&serde_json::Value>,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    let add_cost = watchdog.current_run_id.as_deref() != Some(run_id);
    let failure = failure
        .map(serde_json::to_value)
        .transpose()
        .context("encoding a watchdog failure brief")?;
    sqlx::query(
        "UPDATE playbook_watchdogs SET current_run_id = $2, last_outcome = $3, \
         spent_usd = spent_usd + CASE WHEN $4 THEN $5 ELSE 0 END, \
         last_failure = COALESCE($6, last_failure), updated_at = $7 WHERE id = $1",
    )
    .bind(&watchdog.id)
    .bind(run_id)
    .bind(run_status)
    .bind(add_cost)
    .bind(run_cost)
    .bind(failure)
    .bind(&now)
    .execute(pool)
    .await
    .context("recording a terminal run on a playbook watchdog")?;
    Ok(())
}

/// Move a claimed watchdog into the authoring phase and name the version the repair extends.
#[cfg(feature = "autoresearch")]
pub(crate) async fn begin_authoring(pool: &PgPool, id: &str, base_version: i64) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        "UPDATE playbook_watchdogs SET state = 'authoring', base_version = $2, \
         produced_version = NULL, updated_at = $3 WHERE id = $1 AND state IN ('watching', 'authoring')",
    )
    .bind(id)
    .bind(base_version)
    .bind(&now)
    .execute(pool)
    .await
    .context("moving a playbook watchdog into authoring")?;
    Ok(())
}

/// Record the version the repair saved, so a sweep that dies after the save can relaunch it
/// instead of spending another repair turn.
#[cfg(feature = "autoresearch")]
pub(crate) async fn set_produced_version(
    pool: &PgPool,
    id: &str,
    version: i64,
    author_cost: f64,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        "UPDATE playbook_watchdogs SET produced_version = $2, \
         spent_usd = spent_usd + CASE WHEN $3 > 0 THEN $3 ELSE 0 END, updated_at = $4 \
         WHERE id = $1",
    )
    .bind(id)
    .bind(version)
    .bind(author_cost)
    .bind(&now)
    .execute(pool)
    .await
    .context("recording a repair turn's saved version")?;
    Ok(())
}

/// Point the watchdog at the launch a relaunch minted.
#[cfg(feature = "autoresearch")]
pub(crate) async fn follow_launch(
    pool: &PgPool,
    id: &str,
    launch_key: &str,
    base_version: i64,
    next_check_at: &str,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        "UPDATE playbook_watchdogs SET current_launch_key = $2, current_run_id = NULL, \
         base_version = $3, produced_version = NULL, attempts = attempts + 1, state = 'watching', \
         next_check_at = $4, lease_until = NULL, updated_at = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(launch_key)
    .bind(base_version)
    .bind(next_check_at)
    .bind(&now)
    .execute(pool)
    .await
    .context("pointing a playbook watchdog at its relaunch")?;
    Ok(())
}

/// Request a stop. The state flips at once; a repair turn in flight polls this before saving or
/// relaunching, so a stop never lets one more attempt through.
pub(crate) async fn stop(pool: &PgPool, id: &str, reason: &str) -> Result<bool> {
    let now = crate::clock::now_rfc3339();
    let changed = sqlx::query(
        "UPDATE playbook_watchdogs SET stop_requested = TRUE, stop_reason = $2, state = 'stopped', \
         lease_until = NULL, next_check_at = $3, updated_at = $3 \
         WHERE id = $1 AND state IN ('watching', 'authoring')",
    )
    .bind(id)
    .bind(reason)
    .bind(&now)
    .execute(pool)
    .await
    .context("stopping a playbook watchdog")?
    .rows_affected();
    Ok(changed > 0)
}

/// Whether a stop landed while a repair turn was in flight.
#[cfg(feature = "autoresearch")]
pub(crate) async fn stop_requested(pool: &PgPool, id: &str) -> Result<bool> {
    let row = sqlx::query("SELECT stop_requested FROM playbook_watchdogs WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .context("reading a playbook watchdog's stop flag")?;
    Ok(row
        .as_ref()
        .and_then(|r| r.try_get::<bool, _>("stop_requested").ok())
        .unwrap_or(false))
}

/// Append one activity line.
pub(crate) async fn event(
    pool: &PgPool,
    id: &str,
    attempt: Option<i64>,
    kind: &str,
    line: &str,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        "INSERT INTO playbook_watchdog_events (watchdog_id, at, attempt, kind, line) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(&now)
    .bind(attempt)
    .bind(kind)
    .bind(line)
    .execute(pool)
    .await
    .context("appending a playbook watchdog event")?;
    Ok(())
}

/// Insert or update one attempt row.
#[allow(clippy::too_many_arguments)]
#[cfg(feature = "autoresearch")]
pub(crate) async fn record_attempt(
    pool: &PgPool,
    watchdog_id: &str,
    attempt: i64,
    launch_key: Option<&str>,
    run_id: Option<&str>,
    run_status: Option<&str>,
    run_cost: Option<f64>,
    base_version: Option<i64>,
    saved_version: Option<i64>,
    outcome: &str,
    diagnosis: &str,
    changed_files: &[String],
    failed_tasks: &[serde_json::Value],
    author_model: Option<&str>,
    author_cost: Option<f64>,
    diagnostics: &[String],
    started_at: &str,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    let changed = serde_json::to_value(changed_files).context("encoding changed files")?;
    let failed = serde_json::to_value(failed_tasks).context("encoding failed tasks")?;
    let diagnostics = serde_json::to_value(diagnostics).context("encoding diagnostics")?;
    sqlx::query(
        "INSERT INTO playbook_watchdog_attempts \
         (watchdog_id, attempt, launch_key, run_id, run_status, run_cost_usd, base_version, \
          saved_version, outcome, diagnosis, changed_files, failed_tasks, author_model, \
          author_cost_usd, compile_diagnostics, started_at, ended_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) \
         ON CONFLICT (watchdog_id, attempt) DO UPDATE SET launch_key = EXCLUDED.launch_key, \
          run_id = EXCLUDED.run_id, run_status = EXCLUDED.run_status, \
          run_cost_usd = EXCLUDED.run_cost_usd, base_version = EXCLUDED.base_version, \
          saved_version = EXCLUDED.saved_version, outcome = EXCLUDED.outcome, \
          diagnosis = EXCLUDED.diagnosis, changed_files = EXCLUDED.changed_files, \
          failed_tasks = EXCLUDED.failed_tasks, author_model = EXCLUDED.author_model, \
          author_cost_usd = EXCLUDED.author_cost_usd, \
          compile_diagnostics = EXCLUDED.compile_diagnostics, ended_at = EXCLUDED.ended_at",
    )
    .bind(watchdog_id)
    .bind(attempt)
    .bind(launch_key)
    .bind(run_id)
    .bind(run_status)
    .bind(run_cost)
    .bind(base_version)
    .bind(saved_version)
    .bind(outcome)
    .bind(diagnosis)
    .bind(changed)
    .bind(failed)
    .bind(author_model)
    .bind(author_cost)
    .bind(diagnostics)
    .bind(started_at)
    .bind(&now)
    .execute(pool)
    .await
    .context("recording a playbook watchdog attempt")?;
    Ok(())
}

fn row_to_attempt(row: &sqlx::postgres::PgRow) -> Result<Attempt> {
    let changed: serde_json::Value = row.try_get("changed_files")?;
    let failed: serde_json::Value = row.try_get("failed_tasks")?;
    let diagnostics: serde_json::Value = row.try_get("compile_diagnostics")?;
    Ok(Attempt {
        attempt: row.try_get("attempt")?,
        launch_key: row.try_get("launch_key")?,
        run_id: row.try_get("run_id")?,
        run_status: row.try_get("run_status")?,
        run_cost_usd: row.try_get("run_cost_usd")?,
        base_version: row.try_get("base_version")?,
        saved_version: row.try_get("saved_version")?,
        outcome: row.try_get("outcome")?,
        diagnosis: row.try_get("diagnosis")?,
        changed_files: serde_json::from_value(changed).unwrap_or_default(),
        failed_tasks: serde_json::from_value(failed).unwrap_or_default(),
        author_model: row.try_get("author_model")?,
        author_cost_usd: row.try_get("author_cost_usd")?,
        compile_diagnostics: serde_json::from_value(diagnostics).unwrap_or_default(),
        started_at: row.try_get("started_at")?,
        ended_at: row.try_get("ended_at")?,
    })
}

/// A watchdog's attempts, oldest first.
pub(crate) async fn attempts(pool: &PgPool, id: &str) -> Result<Vec<Attempt>> {
    let rows = sqlx::query(
        "SELECT attempt, launch_key, run_id, run_status, run_cost_usd, base_version, \
                saved_version, outcome, diagnosis, changed_files, failed_tasks, author_model, \
                author_cost_usd, compile_diagnostics, started_at, ended_at \
         FROM playbook_watchdog_attempts WHERE watchdog_id = $1 ORDER BY attempt",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .context("reading a watchdog's attempts")?;
    rows.iter().map(row_to_attempt).collect()
}

/// A watchdog's activity, oldest first, at most `limit` lines.
pub(crate) async fn events(pool: &PgPool, id: &str, limit: i64) -> Result<Vec<Event>> {
    let rows = sqlx::query(
        "SELECT seq, at, attempt, kind, line FROM playbook_watchdog_events \
         WHERE watchdog_id = $1 ORDER BY seq DESC LIMIT $2",
    )
    .bind(id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("reading a watchdog's activity")?;
    let mut events: Vec<Event> = rows
        .iter()
        .map(|row| {
            Ok(Event {
                seq: row.try_get("seq")?,
                at: row.try_get("at")?,
                attempt: row.try_get("attempt")?,
                kind: row.try_get("kind")?,
                line: row.try_get("line")?,
            })
        })
        .collect::<Result<_>>()?;
    events.reverse();
    Ok(events)
}

/// Read a draft's newest version and its files, for a repair turn's context. `None` when the
/// draft has no save at all.
#[cfg(feature = "autoresearch")]
pub(crate) async fn draft_files(
    pool: &PgPool,
    draft_id: &str,
) -> Result<Option<(i64, BTreeMap<String, String>)>> {
    let Some(files) = crate::playbooks::drafts::files(pool, draft_id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    else {
        return Ok(None);
    };
    Ok(Some((files.version, files.files)))
}

#[cfg(all(test, feature = "autoresearch"))]
mod tests {
    use super::*;

    fn watchdog() -> Watchdog {
        Watchdog {
            id: "wd_1".to_string(),
            draft_id: "studio".to_string(),
            origin_key: "playbook:studio:1".to_string(),
            owner: None,
            created_by: Some("wren".to_string()),
            launcher_groups: Vec::new(),
            state: WatchdogState::Watching,
            max_attempts: 3,
            attempts: 0,
            max_cost: 10.0,
            spent_usd: 0.0,
            max_time: "2h".to_string(),
            deadline_at: "2999-01-01T00:00:00Z".to_string(),
            current_launch_key: Some("playbook:studio:1".to_string()),
            current_run_id: None,
            base_version: Some(1),
            produced_version: None,
            stop_requested: false,
            stop_reason: None,
            provider: None,
            model: None,
            dispatch_target: None,
            prompt: None,
            last_outcome: None,
            last_failure: None,
            next_check_at: "2026-01-01T00:00:00Z".to_string(),
            lease_until: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[cfg(feature = "autoresearch")]
    #[test]
    fn a_loop_inside_every_cap_may_continue() {
        let wd = watchdog();
        let now: jiff::Timestamp = "2026-01-01T00:00:00Z".parse().expect("now");
        assert!(wd.may_continue(now).is_ok());
    }

    #[cfg(feature = "autoresearch")]
    #[test]
    fn each_cap_stops_the_loop_and_names_itself() {
        let now: jiff::Timestamp = "2026-01-01T00:00:00Z".parse().expect("now");
        let mut wd = watchdog();
        wd.attempts = 3;
        assert!(wd.may_continue(now).unwrap_err().contains("attempt cap"));
        let mut wd = watchdog();
        wd.spent_usd = 10.0;
        assert!(wd.may_continue(now).unwrap_err().contains("cost cap"));
        let mut wd = watchdog();
        wd.deadline_at = "2025-01-01T00:00:00Z".to_string();
        assert!(wd.may_continue(now).unwrap_err().contains("deadline"));
        let mut wd = watchdog();
        wd.stop_requested = true;
        assert!(wd.may_continue(now).unwrap_err().contains("stopped"));
    }

    #[cfg(feature = "autoresearch")]
    #[test]
    fn the_next_run_ceiling_is_the_smaller_of_the_armed_ceiling_and_what_is_left() {
        let mut wd = watchdog();
        wd.max_cost = 10.0;
        wd.spent_usd = 7.5;
        assert_eq!(wd.next_run_ceiling(5.0), 2.5);
        assert_eq!(wd.next_run_ceiling(1.0), 1.0);
        wd.spent_usd = 10.0;
        assert_eq!(wd.next_run_ceiling(5.0), 0.0);
    }
}
