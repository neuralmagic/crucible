//! Recurring playbook launches. A schedule is a cron expression, the zone it is read in, and the
//! dedupe cursor; the authorization every firing launches with is its [`crate::launches::standing`] row,
//! and the sweep turns a due row into an ordinary `playbook_launches` row, so downstream a
//! scheduled run is a run like any other.
//!
//! The firing is [`ScheduleTrigger`] on the generic sweep beside the one-shot and watch triggers. It claims a due
//! row with a single `UPDATE ... WHERE next_due_at <= now RETURNING` — the claim nulls
//! `next_due_at`, so a second sweep (or a second daemon racing the advisory lock) has nothing left
//! to take — recomputes the next firing from *now*, and mints the launch in the same transaction.
//! Windows the controller slept through are counted and recorded, never replayed: a schedule that
//! was due six times while the process was down fires once.

#![allow(clippy::disallowed_macros)]

pub mod cron;

use crate::client::Db;
use crate::clock::stamp;
use crate::event_log::Event;
use crate::launches::model::{CursorSpec, TestCursor};
use crate::launches::standing::{
    self, Claim, Claimed, Failed, FireError, LaunchTrigger, NewStanding, Recorded, Standing,
    SweepCfg, TriggerFuture,
};
use crate::model::{Status, Trigger};
use crate::response::FieldError;
use anyhow::{Context, Result};
use cron::CronSpec;
use jiff::Timestamp;

/// How many due schedules one sweep fires. A deeper backlog is a controller that was down for a
/// while; the rest fire on the next pass rather than holding the loop.
const FIRE_CAP: i64 = 32;

/// How far the missed-window count walks before it stops counting. Bounds the walk for a
/// once-a-minute schedule that slept through a long outage; the number is only ever reported.
const MISSED_CAP: usize = 100_000;

/// How many schedules the list surface returns.
pub(crate) const LIST_LIMIT: i64 = 200;

/// The schedule persistence adapter. It owns the controller state needed by schedule reads,
/// writes, cursor updates, and transition events, so callers do not thread a pool and event log
/// through every operation separately.
#[derive(Clone)]
pub(crate) struct ScheduleStore {
    db: Db,
}

impl ScheduleStore {
    pub(crate) fn new(db: Db) -> Self {
        Self { db }
    }

    /// When a schedule in this state fires next: nothing while disabled, otherwise the first
    /// occurrence after `now`.
    fn due_after(&self, spec: &CronSpec, enabled: bool, now: Timestamp) -> Option<String> {
        if !enabled {
            return None;
        }
        spec.next_after(now).map(stamp)
    }

    fn spec_of(&self, claim: &Claim) -> Result<CronSpec> {
        let expr = claim
            .payload
            .get("cron_expr")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let tz = claim
            .payload
            .get("tz")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        CronSpec::parse(expr, tz)
            .map_err(|e: FieldError| anyhow::anyhow!("schedule {}: {}", claim.id, e.message))
    }

    /// Move a schedule's cursor onto what a finished run produced: the named result field, or the
    /// named captured file out of the run's stored bundle.
    pub(crate) async fn advance_cursor(
        &self,
        key: &str,
        run_id: &str,
        result: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<()> {
        let target = sqlx::query_as::<_, CursorTarget>(
            "SELECT s.id, s.cursor_from, s.cursor_param, s.cursor_path
             FROM playbook_launches pl
             JOIN playbook_schedules s ON s.id = pl.dedupe_schedule
             WHERE pl.key = $1 AND pl.advance_dedupe",
        )
        .bind(key)
        .fetch_optional(self.db.pool())
        .await
        .context("read the launch's cursor target")?;
        let Some(target) = target else {
            return Ok(());
        };
        let Some(cursor) = CursorSpec::from_columns(
            target.cursor_from.as_deref(),
            target.cursor_param.as_deref(),
            target.cursor_path.as_deref(),
        ) else {
            return Ok(());
        };
        let schedule_key = Trigger::Schedule.event_key(&target.id);
        let (value, note) = match &cursor {
            CursorSpec::Field { from, param } => {
                let doc = serde_json::Value::Object(result.clone());
                match from.extract(&doc) {
                    Some(value) => {
                        let note = format!(
                            "{} = {value:?}; the next firing passes it as {param}",
                            from.as_str()
                        );
                        (value, note)
                    }
                    None => {
                        let note = format!(
                            "no scalar at {} in the run result; cursor unchanged",
                            from.as_str()
                        );
                        return self.leave_cursor(&schedule_key, key, &note).await;
                    }
                }
            }
            CursorSpec::File { from, path } => {
                let bundle = crate::runs::blob_store::get_run_bundle(
                    self.db.blobs(),
                    run_id,
                    crucible_contract::ArtifactKind::RunFiles,
                )
                .await?;
                let found = match bundle {
                    Some(bundle) => crate::runs::run_files::read_bundle(&bundle, from.as_str())?,
                    None => None,
                };
                let Some(bytes) = found else {
                    let note = format!(
                        "{} is not among the run's captured files; cursor unchanged",
                        from.as_str()
                    );
                    return self.leave_cursor(&schedule_key, key, &note).await;
                };
                if bytes.len() > CURSOR_FILE_MAX_BYTES {
                    let note = format!(
                        "{} is {} bytes, over the {CURSOR_FILE_MAX_BYTES} byte cursor cap; cursor unchanged",
                        from.as_str(),
                        bytes.len()
                    );
                    return self.leave_cursor(&schedule_key, key, &note).await;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    let note = format!("{} is not UTF-8 text; cursor unchanged", from.as_str());
                    return self.leave_cursor(&schedule_key, key, &note).await;
                };
                let note = format!(
                    "{} ({} bytes, {}); the next firing writes it to {}",
                    from.as_str(),
                    text.len(),
                    content_digest(text.as_bytes()),
                    path.as_str()
                );
                (text, note)
            }
        };
        let now = crate::clock::now_rfc3339();
        sqlx::query(
            "UPDATE playbook_schedules SET cursor_value = $2, cursor_updated_at = $3 WHERE id = $1",
        )
        .bind(&target.id)
        .bind(&value)
        .bind(&now)
        .execute(self.db.pool())
        .await
        .context("advance the schedule cursor")?;
        let event = Event::now(&schedule_key, "cursor", "advanced", Some(&note), Some(key));
        crate::event_log::insert(self.db.pool(), &event).await?;
        self.db.events().publish(&event);
        tracing::info!(schedule = %target.id, issue_key = %key, from = cursor.source(), "schedules: cursor advanced");
        Ok(())
    }

    async fn leave_cursor(&self, schedule_key: &str, key: &str, note: &str) -> Result<()> {
        let event = Event::now(schedule_key, "cursor", "unchanged", Some(note), Some(key));
        crate::event_log::insert(self.db.pool(), &event).await?;
        self.db.events().publish(&event);
        tracing::warn!(schedule = %schedule_key, issue_key = %key, note, "schedules: cursor unchanged");
        Ok(())
    }

    /// The cursor file of the schedule that fired `issue_key`: the pack-relative path the run
    /// receives it at, where the pack's own `[[workspace.inject]]` picks it up, and its body. The
    /// body is the schedule's stored value, or what a test firing was given in its place. `None`
    /// when the launch is not a firing of a file-cursor schedule with a value to deliver, in which
    /// case the pack's own copy stands.
    pub(crate) async fn cursor_file(
        &self,
        issue_key: &str,
    ) -> Result<Option<(crucible_contract::pack_tree::PackFilePath, Vec<u8>)>> {
        let row = sqlx::query_as::<_, (Option<String>, Option<String>, Option<serde_json::Value>)>(
            "SELECT s.cursor_path, s.cursor_value, pl.test_cursor
             FROM playbook_launches pl
             JOIN playbook_schedules s ON s.id = pl.dedupe_schedule
             WHERE pl.key = $1 AND pl.origin = 'schedule'",
        )
        .bind(issue_key)
        .fetch_optional(self.db.pool())
        .await
        .context("read the launch's cursor file")?;
        let Some((Some(path), stored, test)) = row else {
            return Ok(None);
        };
        let value = match test {
            Some(test) => serde_json::from_value::<TestCursor>(test)
                .with_context(|| format!("stored test cursor of {issue_key}"))?
                .resolve(stored),
            None => stored,
        };
        let Some(value) = value else {
            return Ok(None);
        };
        let path = path
            .parse()
            .with_context(|| format!("stored cursor path for {issue_key}"))?;
        Ok(Some((path, value.into_bytes())))
    }
}

/// The most a file cursor may hold. One bounded blob per schedule, not a database: a pack that
/// lets its state grow past this stops advancing and is told so in the event log.
pub(crate) const CURSOR_FILE_MAX_BYTES: usize = 256 * 1024;

/// `sha256:<hex>` of `bytes`, for an event note that names a file without printing it.
pub(crate) fn content_digest(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{:x}", sha2::Sha256::digest(bytes))
}

#[derive(sqlx::FromRow)]
struct CursorTarget {
    id: String,
    cursor_from: Option<String>,
    cursor_param: Option<String>,
    cursor_path: Option<String>,
}

#[derive(sqlx::FromRow)]
struct StoredCursor {
    cursor_from: Option<String>,
    cursor_param: Option<String>,
    cursor_path: Option<String>,
    cursor_value: Option<String>,
}

/// The statuses a launch can still finish a run from, and so still advance a cursor from.
const IN_FLIGHT: [Status; 2] = [Status::New, Status::Running];

/// What [`ScheduleStore::fire_now`] did with a schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FireNow {
    /// Due at once; the next sweep fires it.
    Due,
    Disabled,
    /// Left alone: this launch may still advance the cursor, and a second firing would start
    /// from the value it started from.
    InFlight(String),
    Missing,
}

/// Why a test firing did not launch.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TestFireError {
    #[error("no schedule {0:?}")]
    Missing(String),
    #[error("schedule {0:?} declares no cursor to stand in for; test-fire it with `stored`")]
    NoCursor(String),
    #[error("the cursor value is {bytes} bytes, over the {CURSOR_FILE_MAX_BYTES} byte cursor cap")]
    TooLarge { bytes: usize },
    #[error("{}", .0.message)]
    Refused(FireError),
    #[error(transparent)]
    Store(#[from] anyhow::Error),
}

/// What to schedule: the authorization every firing launches with, plus when it recurs.
#[derive(Debug, Clone)]
pub(crate) struct NewSchedule<'a> {
    pub standing: NewStanding<'a>,
    /// The recurring-input cursor. `None` leaves every firing launching the stored values and
    /// the pack's own files unchanged.
    pub cursor: Option<&'a CursorSpec>,
    pub spec: &'a CronSpec,
}

/// One schedule: its standing authorization and its recurrence, flattened.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Schedule {
    pub id: String,
    pub playbook: String,
    pub target_kind: String,
    pub adopted_repo: Option<String>,
    pub adopted_path: Option<String>,
    pub adopted_rev: Option<String>,
    pub adopted_tree_digest: Option<String>,
    pub eligible_draft_version: Option<i64>,
    pub params: serde_json::Value,
    pub schema_digest: String,
    pub bounds: crate::model::LaunchBoundsWire,
    pub advance_dedupe: bool,
    pub cron_expr: String,
    pub tz: String,
    pub enabled: bool,
    /// The cursor as stored, or `None` when this schedule declares none (or stored a path this
    /// binary can no longer parse).
    pub cursor: Option<CursorSpec>,
    /// The value the last successful firing left behind, `None` until one does. Read-only on the
    /// wire: only a completed run writes it.
    pub cursor_value: Option<String>,
    pub cursor_updated_at: Option<String>,
    /// When it fires next; `None` while disabled, while a sweep holds it claimed, or when the
    /// expression has no further occurrence.
    pub next_due_at: Option<String>,
    pub last_fired_at: Option<String>,
    pub consecutive_failures: i64,
    pub created_by: Option<String>,
    pub owner_principal: Option<String>,
    pub owner_groups: Option<serde_json::Value>,
    pub dispatch_target: Option<String>,
    pub agent_provider: Option<String>,
    pub agent_model: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Schedule {
    /// How an audit line names what this schedule adopted.
    pub(crate) fn adopted_label(&self) -> String {
        crate::launches::standing::adopted_label(
            self.adopted_rev.as_deref(),
            self.adopted_tree_digest.as_deref(),
        )
    }

    pub(crate) fn terms(&self) -> standing::FiringTerms<'_> {
        standing::FiringTerms {
            playbook: &self.playbook,
            params: &self.params,
            dispatch_target: self.dispatch_target.as_deref(),
            provider: self.agent_provider.as_deref(),
            model: self.agent_model.as_deref(),
        }
    }
}

/// The column set every read projects: the core row beside the sidecar.
#[derive(sqlx::FromRow)]
struct ScheduleRow {
    #[sqlx(flatten)]
    core: Standing,
    cron_expr: String,
    tz: String,
    cursor_from: Option<String>,
    cursor_param: Option<String>,
    cursor_path: Option<String>,
    cursor_value: Option<String>,
    cursor_updated_at: Option<String>,
    next_due_at: Option<String>,
    last_fired_at: Option<String>,
}

impl From<ScheduleRow> for Schedule {
    fn from(row: ScheduleRow) -> Schedule {
        let c = row.core;
        Schedule {
            id: c.id,
            playbook: c.playbook,
            target_kind: c.target_kind,
            adopted_repo: c.adopted_repo,
            adopted_path: c.adopted_path,
            adopted_rev: c.adopted_rev,
            adopted_tree_digest: c.adopted_tree_digest,
            eligible_draft_version: c.eligible_draft_version,
            params: c.params,
            schema_digest: c.schema_digest,
            bounds: c.bounds,
            advance_dedupe: c.advance_dedupe,
            cron_expr: row.cron_expr,
            tz: row.tz,
            enabled: c.enabled,
            cursor: CursorSpec::from_columns(
                row.cursor_from.as_deref(),
                row.cursor_param.as_deref(),
                row.cursor_path.as_deref(),
            ),
            cursor_value: row.cursor_value,
            cursor_updated_at: row.cursor_updated_at,
            next_due_at: row.next_due_at,
            last_fired_at: row.last_fired_at,
            consecutive_failures: c.consecutive_failures,
            created_by: c.created_by,
            owner_principal: c.owner_principal,
            owner_groups: c.owner_groups,
            dispatch_target: c.dispatch_target,
            agent_provider: c.agent_provider,
            agent_model: c.agent_model,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

const SELECT: &str = const_format::concatcp!(
    "SELECT ",
    standing::COLUMNS,
    ", s.cron_expr, s.tz, s.cursor_from, s.cursor_param, \
    s.cursor_path, s.cursor_value, s.cursor_updated_at, s.next_due_at, s.last_fired_at \
    FROM playbook_standing_launches c JOIN playbook_schedules s USING (id)"
);

impl ScheduleStore {
    /// Store a schedule. The values were validated against the pack's stored schema and the
    /// ceilings bounded by the admin caps at the endpoint, exactly as for an immediate launch.
    pub(crate) async fn create(&self, new: &NewSchedule<'_>, now: Timestamp) -> Result<Schedule> {
        let id = uuid::Uuid::now_v7().to_string();
        let created_at = crate::clock::now_rfc3339();
        let mut tx = self
            .db
            .pool()
            .begin()
            .await
            .context("create schedule: begin")?;
        standing::insert(&mut tx, &id, Trigger::Schedule, &new.standing, &created_at).await?;
        sqlx::query(
            "INSERT INTO playbook_schedules
                 (id, cron_expr, tz, next_due_at, cursor_from, cursor_param, cursor_path)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&id)
        .bind(new.spec.expr())
        .bind(new.spec.tz_name())
        .bind(self.due_after(new.spec, new.standing.enabled, now))
        .bind(new.cursor.map(|c| c.source()))
        .bind(new.cursor.and_then(|c| c.param()))
        .bind(new.cursor.and_then(|c| c.path()))
        .execute(&mut *tx)
        .await
        .context("create schedule")?;
        tx.commit().await.context("create schedule: commit")?;
        self.get(&id)
            .await?
            .context("the schedule just stored is gone")
    }

    /// Replace a schedule's authorization and recurrence. The next firing is recomputed from `now`
    /// and the failure count starts over: an edited schedule is not still N failures deep into the
    /// run it used to be. Repointing the cursor or the playbook drops the stored value: it was
    /// collected from a different pack's result, and no other pack's schema is bound to accept it.
    pub(crate) async fn update(
        &self,
        id: &str,
        new: &NewSchedule<'_>,
        now: Timestamp,
    ) -> Result<Option<Schedule>> {
        let updated_at = crate::clock::now_rfc3339();
        let mut tx = self
            .db
            .pool()
            .begin()
            .await
            .context("update schedule: begin")?;
        let prior_playbook: Option<String> = sqlx::query_scalar(
            "SELECT playbook FROM playbook_standing_launches WHERE id = $1 AND trigger = $2",
        )
        .bind(id)
        .bind(Trigger::Schedule.as_str())
        .fetch_optional(&mut *tx)
        .await
        .context("update schedule: prior playbook")?;
        let Some(prior_playbook) = prior_playbook else {
            return Ok(None);
        };
        if !standing::replace(&mut tx, Trigger::Schedule, id, &new.standing, &updated_at).await? {
            return Ok(None);
        }
        let cursor_from = new.cursor.map(|c| c.source());
        let cursor_param = new.cursor.and_then(|c| c.param());
        let cursor_path = new.cursor.and_then(|c| c.path());
        let repointed = prior_playbook != new.standing.playbook;
        sqlx::query(
            "UPDATE playbook_schedules
             SET cron_expr = $2, tz = $3, next_due_at = $4,
                 cursor_from = $5, cursor_param = $6, cursor_path = $7,
                 cursor_value = CASE WHEN $8 OR cursor_from IS DISTINCT FROM $5
                                       OR cursor_param IS DISTINCT FROM $6
                                       OR cursor_path IS DISTINCT FROM $7
                                     THEN NULL ELSE cursor_value END,
                 cursor_updated_at = CASE WHEN $8 OR cursor_from IS DISTINCT FROM $5
                                            OR cursor_param IS DISTINCT FROM $6
                                            OR cursor_path IS DISTINCT FROM $7
                                          THEN NULL ELSE cursor_updated_at END
             WHERE id = $1",
        )
        .bind(id)
        .bind(new.spec.expr())
        .bind(new.spec.tz_name())
        .bind(self.due_after(new.spec, new.standing.enabled, now))
        .bind(cursor_from)
        .bind(cursor_param)
        .bind(cursor_path)
        .bind(repointed)
        .execute(&mut *tx)
        .await
        .context("update schedule")?;
        tx.commit().await.context("update schedule: commit")?;
        self.get(id).await
    }

    /// Every schedule, soonest-due first among the enabled ones.
    pub(crate) async fn list(&self, limit: i64) -> Result<Vec<Schedule>> {
        let sql = const_format::concatcp!(
            SELECT,
            " ORDER BY c.enabled DESC, s.next_due_at NULLS LAST, c.id LIMIT $1"
        );
        let rows = sqlx::query_as::<_, ScheduleRow>(sql)
            .bind(limit)
            .fetch_all(self.db.pool())
            .await
            .context("list schedules")?;
        Ok(rows.into_iter().map(Schedule::from).collect())
    }

    /// One schedule by id, or `None`.
    pub(crate) async fn get(&self, id: &str) -> Result<Option<Schedule>> {
        let sql = const_format::concatcp!(SELECT, " WHERE c.id = $1");
        let row = sqlx::query_as::<_, ScheduleRow>(sql)
            .bind(id)
            .fetch_optional(self.db.pool())
            .await
            .context("get schedule")?;
        Ok(row.map(Schedule::from))
    }

    /// Delete a schedule. `false` when there was none under that id. The launches it already fired
    /// are ordinary runs and stay.
    /// Make an enabled schedule due at `now`, so the next sweep fires it as it would a cron
    /// window. A window already overdue keeps its own time. Refused while a launch that may
    /// advance its cursor is in flight: the last run to finish writes the cursor, so two firings
    /// from one value can move it backwards.
    pub(crate) async fn fire_now(&self, id: &str, now: Timestamp) -> Result<FireNow> {
        let mut tx = self.db.pool().begin().await.context("fire now: begin")?;
        // The sweep mints a firing under this same row lock, so a firing it is committing is
        // visible to the in-flight read below.
        let enabled: Option<bool> = sqlx::query_scalar(
            "SELECT c.enabled FROM playbook_schedules s
             JOIN playbook_standing_launches c USING (id)
             WHERE s.id = $1 FOR UPDATE OF s",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .context("fire now: lock the schedule")?;
        match enabled {
            None => return Ok(FireNow::Missing),
            Some(false) => return Ok(FireNow::Disabled),
            Some(true) => {}
        }
        let statuses: Vec<&str> = IN_FLIGHT.iter().map(|s| s.as_str()).collect();
        let in_flight: Option<String> = sqlx::query_scalar(
            "SELECT pl.key FROM playbook_launches pl JOIN issues i ON i.key = pl.key
             WHERE pl.dedupe_schedule = $1 AND pl.advance_dedupe AND i.status = ANY($2)
             ORDER BY pl.created_at, pl.key LIMIT 1",
        )
        .bind(id)
        .bind(&statuses)
        .fetch_optional(&mut *tx)
        .await
        .context("fire now: the schedule's launches in flight")?;
        if let Some(key) = in_flight {
            return Ok(FireNow::InFlight(key));
        }
        sqlx::query(
            "UPDATE playbook_schedules SET next_due_at = LEAST(next_due_at, $2) WHERE id = $1",
        )
        .bind(id)
        .bind(stamp(now))
        .execute(&mut *tx)
        .await
        .context("make the schedule due now")?;
        tx.commit().await.context("fire now: commit")?;
        Ok(FireNow::Due)
    }

    /// Mint one launch of schedule `id` that receives `cursor` and cannot move the schedule: not
    /// its cursor, its due window, or its failure count. Enabled or not. Returns the launch key.
    pub(crate) async fn test_fire(
        &self,
        id: &str,
        cursor: &TestCursor,
        actor: Option<&str>,
        policy: Option<&crate::authz::policy::ActivePolicy>,
        now: Timestamp,
    ) -> Result<String, TestFireError> {
        let mut tx = self.db.pool().begin().await.context("test fire: begin")?;
        let stored = sqlx::query_as::<_, StoredCursor>(
            "SELECT cursor_from, cursor_param, cursor_path, cursor_value
             FROM playbook_schedules WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .context("test fire: read the schedule's cursor")?
        .ok_or_else(|| TestFireError::Missing(id.to_string()))?;
        let spec = CursorSpec::from_columns(
            stored.cursor_from.as_deref(),
            stored.cursor_param.as_deref(),
            stored.cursor_path.as_deref(),
        );
        let mut claim = Claim::new(id, format!("schedule {id} test-fired"));
        claim.dedupe_schedule = Some(id.to_string());
        claim.subject = Some("test fire".to_string());
        claim.actor = actor.map(str::to_string);
        match (&spec, cursor) {
            (None, TestCursor::Stored) => {}
            (None, _) => return Err(TestFireError::NoCursor(id.to_string())),
            (Some(CursorSpec::Field { param, .. }), _) => {
                if let Some(value) = cursor.resolve(stored.cursor_value) {
                    claim
                        .overlay
                        .insert(param.clone(), serde_json::Value::String(value));
                }
            }
            (Some(CursorSpec::File { .. }), TestCursor::Value { value })
                if value.len() > CURSOR_FILE_MAX_BYTES =>
            {
                return Err(TestFireError::TooLarge { bytes: value.len() });
            }
            (Some(CursorSpec::File { .. }), _) => {}
        }
        let fired = standing::mint(
            &mut tx,
            self.db.pool(),
            Trigger::Schedule,
            &claim,
            now,
            policy,
        )
        .await
        .map_err(TestFireError::Refused)?;
        let given = serde_json::to_value(cursor).context("test fire: encode the cursor")?;
        sqlx::query(
            "UPDATE playbook_launches SET advance_dedupe = FALSE, test_cursor = $2 WHERE key = $1",
        )
        .bind(&fired.key)
        .bind(given)
        .execute(&mut *tx)
        .await
        .context("test fire: mark the launch a test firing")?;
        for event in &fired.events {
            crate::event_log::insert(&mut *tx, &event.event()).await?;
        }
        tx.commit().await.context("test fire: commit")?;
        for event in &fired.events {
            self.db.events().publish(&event.event());
        }
        tracing::info!(schedule = %id, issue_key = %fired.key, "schedules: test firing launched");
        Ok(fired.key)
    }

    /// Disable every mutable recurring target when the administrator restores adopted-only policy.
    pub(crate) async fn disable_draft_head_schedules(&self, reason: &str) -> Result<u64> {
        let now = crate::clock::now_rfc3339();
        let mut tx = self
            .db
            .pool()
            .begin()
            .await
            .context("begin policy disable")?;
        let ids: Vec<String> = sqlx::query_scalar(
            "WITH off AS (
                 UPDATE playbook_standing_launches SET enabled = false, updated_at = $1
                 WHERE trigger = 'schedule' AND target_kind = 'draft_head' AND enabled RETURNING id
             )
             UPDATE playbook_schedules s SET next_due_at = NULL FROM off WHERE s.id = off.id
             RETURNING s.id",
        )
        .bind(&now)
        .fetch_all(&mut *tx)
        .await
        .context("disable draft-head schedules")?;
        for id in &ids {
            let key = Trigger::Schedule.event_key(id);
            let event = Event::now(&key, "enabled", "disabled", Some(reason), Some(id));
            crate::event_log::insert(&mut *tx, &event).await?;
        }
        tx.commit().await.context("commit policy disable")?;
        for id in &ids {
            let key = Trigger::Schedule.event_key(id);
            self.db.events().publish(&Event::now(
                &key,
                "enabled",
                "disabled",
                Some(reason),
                Some(id),
            ));
        }
        Ok(ids.len() as u64)
    }

    async fn due_rows(&self, now: Timestamp, held: &[String]) -> Result<Vec<DueRow>> {
        sqlx::query_as::<_, DueRow>(
            r#"
            SELECT s.id, s.cron_expr, s.tz, s.cursor_param, s.cursor_value
            FROM playbook_schedules s
            JOIN playbook_standing_launches c USING (id)
            WHERE c.enabled AND s.next_due_at IS NOT NULL AND s.next_due_at <= $1
              AND s.id <> ALL($3)
            ORDER BY s.next_due_at, s.id LIMIT $2
            "#,
        )
        .bind(stamp(now))
        .bind(FIRE_CAP)
        .bind(held)
        .fetch_all(self.db.pool())
        .await
        .context("the due schedules")
    }

    async fn next_due(&self, held: &[String]) -> Result<Option<Timestamp>> {
        let earliest: Option<String> = sqlx::query_scalar(
            "SELECT MIN(s.next_due_at) FROM playbook_schedules s
             JOIN playbook_standing_launches c USING (id)
             WHERE c.enabled AND s.next_due_at IS NOT NULL AND s.id <> ALL($1)",
        )
        .bind(held)
        .fetch_one(self.db.pool())
        .await
        .context("the next due schedule")?;
        standing::due_at(earliest)
    }

    async fn claim_due(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &mut Claim,
        now: Timestamp,
    ) -> Result<Claimed> {
        // The window being fired is read under the row lock before the claim nulls it; a
        // second sweep re-checks the predicate after the lock and finds nothing.
        let due_at: Option<String> = sqlx::query_scalar(
            "WITH prior AS (
                 SELECT id, next_due_at FROM playbook_schedules
                 WHERE id = $1 AND next_due_at IS NOT NULL AND next_due_at <= $2
                 FOR UPDATE
             )
             UPDATE playbook_schedules s SET next_due_at = NULL, last_fired_at = $2
             FROM prior WHERE s.id = prior.id
             RETURNING prior.next_due_at",
        )
        .bind(&claim.id)
        .bind(stamp(now))
        .fetch_optional(&mut **tx)
        .await
        .context("claim due schedule")?;
        let Some(due_at) = due_at else {
            return Ok(Claimed::Lost);
        };
        claim.payload["due_at"] = serde_json::Value::String(due_at);
        Ok(Claimed::Taken)
    }

    async fn settle(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &Claim,
        key: &str,
        now: Timestamp,
    ) -> Result<Vec<Recorded>> {
        let spec = self.spec_of(claim)?;
        let next_due_at = spec.next_after(now);
        let due_at: Timestamp = claim
            .payload
            .get("due_at")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .parse()
            .with_context(|| format!("schedule {} stored next_due_at", claim.id))?;
        let missed = spec.firings_between(due_at, now, MISSED_CAP);
        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(&claim.id)
            .bind(next_due_at.map(stamp))
            .execute(&mut **tx)
            .await
            .context("recompute the next window")?;
        tracing::info!(
            schedule = %claim.id,
            missed_windows = missed,
            next_due_at = ?next_due_at.map(stamp),
            "schedules: firing launched"
        );
        let mut events = Vec::new();
        if missed > 0 {
            events.push(Recorded {
                key: Trigger::Schedule.event_key(&claim.id),
                from: "due",
                to: "skipped",
                reason: Some(format!(
                    "skipped {missed} missed window(s) between {} and {}",
                    stamp(due_at),
                    stamp(now)
                )),
                evidence: Some(key.to_string()),
                actor: None,
            });
        }
        Ok(events)
    }

    async fn fail(&self, claim: &Claim, now: Timestamp) -> Result<Failed> {
        // The schedule waits at its next window; a spec with none left has nothing to wait for.
        let next_due_at = self
            .spec_of(claim)
            .ok()
            .and_then(|spec| spec.next_after(now));
        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(&claim.id)
            .bind(next_due_at.map(stamp))
            .execute(self.db.pool())
            .await
            .context("record schedule failure")?;
        Ok(Failed {
            counts: true,
            force_disable: next_due_at.is_none(),
            announced: false,
        })
    }

    async fn retire(&self, claim: &Claim) -> Result<()> {
        sqlx::query("UPDATE playbook_schedules SET next_due_at = NULL WHERE id = $1")
            .bind(&claim.id)
            .execute(self.db.pool())
            .await
            .context("retire the disabled schedule")?;
        Ok(())
    }
}

/// The cron trigger: a due window is a firing. The claim nulls `next_due_at`, so the row is
/// invisible to every other sweep until this transaction either commits the recomputed firing or
/// rolls the claim back; windows the controller slept through are counted, never replayed.
pub struct ScheduleTrigger {
    store: ScheduleStore,
    config: Option<crate::daemon::overrides_store::ConfigStore>,
    /// Whether a pass enforces the recurring-playbook policy first. The daemon's trigger does; a
    /// test driving firings directly does not, exactly as the sweep it replaced did not.
    enforce_policy: bool,
}

impl ScheduleTrigger {
    pub fn new(db: Db, config: Option<crate::daemon::overrides_store::ConfigStore>) -> Self {
        ScheduleTrigger {
            store: ScheduleStore::new(db),
            config,
            enforce_policy: true,
        }
    }

    #[cfg(test)]
    fn unpoliced(db: Db) -> Self {
        ScheduleTrigger {
            store: ScheduleStore::new(db),
            config: None,
            enforce_policy: false,
        }
    }

    #[cfg(test)]
    fn sweep_cfg(auto_disable_after: i64) -> SweepCfg {
        SweepCfg { auto_disable_after }
    }
}

#[derive(sqlx::FromRow)]
struct DueRow {
    id: String,
    cron_expr: String,
    tz: String,
    cursor_param: Option<String>,
    cursor_value: Option<String>,
}

impl LaunchTrigger for ScheduleTrigger {
    fn trigger(&self) -> Trigger {
        Trigger::Schedule
    }

    fn due<'a>(
        &'a self,
        _db: &'a Db,
        _cfg: SweepCfg,
        now: Timestamp,
        held: &'a [String],
    ) -> TriggerFuture<'a, Result<Vec<Claim>>> {
        let store = self.store.clone();
        let config = self.config.clone();
        let enforce_policy = self.enforce_policy;
        Box::pin(async move {
            let _policy_operation = match config.as_ref() {
                Some(store) => Some(store.recurring_policy_read().await),
                None => None,
            };
            if enforce_policy
                && !config
                    .as_ref()
                    .is_some_and(|store| store.effective().allow_draft_head_schedules)
            {
                store
                    .disable_draft_head_schedules(
                        "disabled by adopted-only recurring-playbook policy",
                    )
                    .await?;
            }
            let rows = store.due_rows(now, held).await?;
            Ok(rows
                .into_iter()
                .map(|row| {
                    let mut claim = Claim::new(&row.id, format!("schedule {} fired", row.id));
                    claim.dedupe_schedule = Some(row.id.clone());
                    if let (Some(param), Some(value)) = (row.cursor_param, row.cursor_value) {
                        claim
                            .overlay
                            .insert(param, serde_json::Value::String(value));
                    }
                    claim.payload = serde_json::json!({"cron_expr": row.cron_expr, "tz": row.tz});
                    claim
                })
                .collect())
        })
    }

    fn next_due<'a>(
        &'a self,
        _db: &'a Db,
        held: &'a [String],
    ) -> TriggerFuture<'a, Result<Option<Timestamp>>> {
        Box::pin(async move { self.store.next_due(held).await })
    }

    fn claim<'a, 'c>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'c, sqlx::Postgres>,
        claim: &'a mut Claim,
        now: Timestamp,
    ) -> TriggerFuture<'a, Result<Claimed>> {
        Box::pin(async move { self.store.claim_due(tx, claim, now).await })
    }

    fn settle<'a, 'c>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'c, sqlx::Postgres>,
        claim: &'a Claim,
        key: &'a str,
        now: Timestamp,
    ) -> TriggerFuture<'a, Result<Vec<Recorded>>> {
        Box::pin(async move { self.store.settle(tx, claim, key, now).await })
    }

    fn fail<'a>(
        &'a self,
        _db: &'a Db,
        claim: &'a Claim,
        _error: &'a FireError,
        now: Timestamp,
    ) -> TriggerFuture<'a, Result<Failed>> {
        Box::pin(async move { self.store.fail(claim, now).await })
    }

    fn retire<'a>(&'a self, _db: &'a Db, claim: &'a Claim) -> TriggerFuture<'a, Result<()>> {
        Box::pin(async move { self.store.retire(claim).await })
    }
}

/// Fire every schedule due at `now`, up to `cap`, through the generic sweep. Returns the keys the
/// launches landed under.
#[cfg(test)]
pub(crate) async fn fire_due(
    db: &Db,
    now: Timestamp,
    cap: usize,
    auto_disable_after: i64,
) -> Result<Vec<String>> {
    let trigger = ScheduleTrigger::unpoliced(db.clone());
    let mut keys = standing::sweep(
        db,
        &trigger,
        ScheduleTrigger::sweep_cfg(auto_disable_after),
        now,
        None,
        &[],
    )
    .await?
    .fired;
    keys.truncate(cap);
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use crate::daemon::queue::{DiscoverySource, WorkQueue};
    use crate::launches::model::{LaunchFilter, NewPlaybookLaunch};
    use crate::launches::schedules::*;
    use crate::launches::standing::{StandingTarget, Unadoptable};
    use crate::model::LaunchOrigin;
    use crate::model::MaxTime;
    use crate::model::Status;
    use crate::playbooks::registry::PackRevision;
    use crucible_contract::pack_tree::{PackTree, TreeDigest};
    use sqlx::PgPool;
    use std::sync::Arc;

    /// A registry row without the clone-and-extract dance: a firing only reads `repo`,
    /// `description`, and the stored tarball it copies to the launch.
    async fn register_row(pool: &PgPool, id: &str) {
        sqlx::query(
            r#"INSERT INTO playbooks (id, description, repo, git_ref, rev, path, tar_gz,
                                      tar_digest, tar_bytes, params_schema, schema_digest,
                                      core_rev, created_by, created_at, updated_at)
               VALUES ($1, 'reads a paper', 'owner/packs', 'main', 'abc123', '', $2,
                       'sha256:tar', 3, '{"type":"object"}'::jsonb, 'sha256:schema', 'core1',
                       'wren', '2026-08-23T00:00:00Z', '2026-08-23T00:00:00Z')"#,
        )
        .bind(id)
        .bind(vec![1u8, 2, 3])
        .execute(pool)
        .await
        .expect("register");
    }

    fn params() -> serde_json::Value {
        serde_json::json!({"topic": "attention sinks"})
    }

    fn ts(raw: &str) -> Timestamp {
        raw.parse().expect(raw)
    }

    /// A schedule created "now", then backdated to a due window — the sweep only ever reads
    /// `next_due_at`, so this is how a test puts a row in the past without waiting for one.
    async fn schedule_due_at(pool: &PgPool, expr: &str, due: Option<&str>) -> Schedule {
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse(expr, "UTC").expect("expr");
        let params = params();
        let stored = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &adopted(
                    PackRevision::Bytes("sha256:tar"),
                    &params,
                    &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    &spec,
                ),
                Timestamp::now(),
            )
            .await
            .expect("create");
        set_due(pool, &stored.id, due).await;
        ScheduleStore::new(Db::new(pool.clone()))
            .get(&stored.id)
            .await
            .expect("get")
            .expect("row")
    }

    async fn set_due(pool: &PgPool, id: &str, due: Option<&str>) {
        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(id)
            .bind(due)
            .execute(pool)
            .await
            .expect("backdate");
    }

    /// An hourly schedule of `survey` adopting `pin`.
    fn adopted<'a>(
        pin: PackRevision<'a>,
        params: &'a serde_json::Value,
        bounds: &'a crate::model::LaunchBounds,
        spec: &'a CronSpec,
    ) -> NewSchedule<'a> {
        NewSchedule {
            standing: NewStanding {
                playbook: "survey",
                target: StandingTarget::Adopted(pin),
                eligible_draft_version: None,
                params,
                schema_digest: "sha256:schema",
                bounds,
                advance_dedupe: true,
                enabled: true,
                created_by: Some("wren"),
                owner_principal: None,
                owner_groups: None,
                dispatch_target: None,
                agent_provider: None,
                agent_model: None,
            },
            cursor: None,
            spec,
        }
    }

    /// Point registry row `id` at `tree` the way registration stores it: the tree, its tarball as
    /// the legacy bytes, and the tree column. Inserts the row when it is not registered yet.
    async fn pin_tree(pool: &PgPool, id: &str, rev: &str, tree: &PackTree) -> TreeDigest {
        let encoded = crate::playbooks::pack_trees::EncodedPack::new(tree.clone()).expect("encode");
        let digest = crate::playbooks::pack_trees::put_tree(
            &mut pool.acquire().await.expect("conn"),
            &encoded,
        )
        .await
        .expect("put tree");
        let tarball = encoded.tarball();
        sqlx::query(
            r#"INSERT INTO playbooks (id, description, repo, git_ref, rev, path, tar_gz,
                                      tar_digest, tar_bytes, params_schema, schema_digest,
                                      core_rev, created_by, created_at, updated_at, tree_digest)
               VALUES ($1, 'reads a paper', 'owner/packs', 'main', $2, '', $3, $4, $5,
                       '{"type":"object"}'::jsonb, 'sha256:schema', 'core1', 'wren',
                       '2026-08-23T00:00:00Z', '2026-08-23T00:00:00Z', $6)
               ON CONFLICT (id) DO UPDATE SET rev = excluded.rev, tar_gz = excluded.tar_gz,
                   tar_digest = excluded.tar_digest, tar_bytes = excluded.tar_bytes,
                   tree_digest = excluded.tree_digest"#,
        )
        .bind(id)
        .bind(rev)
        .bind(tarball)
        .bind(crucible_contract::content_digest(tarball))
        .bind(i64::try_from(tarball.len()).expect("size"))
        .bind(digest.as_str())
        .execute(pool)
        .await
        .expect("pin");
        digest
    }

    fn tree(body: &[u8]) -> PackTree {
        PackTree::from_pairs(&[("crucible.toml", b"m"), ("workflow.star", body)]).expect("tree")
    }

    async fn launch_tree(pool: &PgPool, key: &str) -> (Option<String>, String) {
        sqlx::query_as("SELECT tree_digest, digest FROM pack_tarballs WHERE issue_slug = $1")
            .bind(crate::model::sanitize_key(key))
            .fetch_one(pool)
            .await
            .expect("the launch's pack")
    }

    /// A schedule adopts a tree once. Moving the registry pin afterward affects new schedules, not
    /// the launch this existing recurrence materializes: the firing records the adopted tree and
    /// copies its bytes.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_schedule_fires_the_revision_it_adopted_before_a_repin(pool: PgPool) -> Result<()> {
        let first = tree(b"v1");
        let adopted_tree = pin_tree(&pool, "survey", "abc123", &first).await;
        let (max_time, spec, params) = (
            MaxTime::parse("30m").expect("duration"),
            CronSpec::parse("0 * * * *", "UTC").expect("expr"),
            params(),
        );
        let scheduled = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &adopted(
                    PackRevision::Tree(&adopted_tree),
                    &params,
                    &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    &spec,
                ),
                Timestamp::now(),
            )
            .await?;
        assert_eq!(scheduled.adopted_rev.as_deref(), Some("abc123"));
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT adopted_tree_digest FROM playbook_standing_launches WHERE id = $1",
        )
        .bind(&scheduled.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored.as_deref(), Some(adopted_tree.as_str()));
        set_due(&pool, &scheduled.id, Some("2026-08-23T12:00:00Z")).await;
        pin_tree(&pool, "survey", "def456", &tree(b"v2")).await;

        let db = Db::new(pool.clone());
        let keys = fire_due(&db, ts("2026-08-23T12:01:00Z"), 1, 5).await?;
        assert_eq!(keys.len(), 1);
        let (recorded, digest) = launch_tree(&pool, &keys[0]).await;
        assert_eq!(recorded.as_deref(), Some(adopted_tree.as_str()));
        assert_eq!(digest, crucible_contract::content_digest(&first.tarball()?));
        Ok(())
    }

    /// A schedule adopts the registration's manifest variant with its tree, so a repin onto
    /// another variant does not change what the existing recurrence runs.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_schedule_fires_the_variant_it_adopted_before_a_repin(pool: PgPool) -> Result<()> {
        let adopted_tree = pin_tree(&pool, "survey", "abc123", &tree(b"v1")).await;
        sqlx::query("UPDATE playbooks SET variant = 'offline' WHERE id = 'survey'")
            .execute(&pool)
            .await?;
        let (max_time, spec, params) = (
            MaxTime::parse("30m").expect("duration"),
            CronSpec::parse("0 * * * *", "UTC").expect("expr"),
            params(),
        );
        let scheduled = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &adopted(
                    PackRevision::Tree(&adopted_tree),
                    &params,
                    &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    &spec,
                ),
                Timestamp::now(),
            )
            .await?;
        set_due(&pool, &scheduled.id, Some("2026-08-23T12:00:00Z")).await;
        pin_tree(&pool, "survey", "def456", &tree(b"v2")).await;
        sqlx::query("UPDATE playbooks SET variant = NULL WHERE id = 'survey'")
            .execute(&pool)
            .await?;

        let keys = fire_due(&Db::new(pool.clone()), ts("2026-08-23T12:01:00Z"), 1, 5).await?;
        assert_eq!(keys.len(), 1);
        assert_eq!(
            crate::launches::store::launch_variant(&pool, &keys[0])
                .await?
                .map(String::from),
            Some("offline".to_string())
        );
        Ok(())
    }

    /// A launch reports the exposure of the pack it runs. While the registry row still holds the
    /// adopted tree, that is the row's stored exposure. Once a repin moves the row on, every launch
    /// of the old tree, including one fired after the repin, reports the exposure extracted from
    /// the tree it copied, never the new row's.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_adopted_launch_fired_after_a_repin_reports_the_adopted_trees_exposure(
        pool: PgPool,
    ) -> Result<()> {
        use crate::playbooks::exposure::Exposure;
        use crate::testing::fixtures::{PLAYBOOK_PACK_MANIFEST, WORKFLOW_TOPIC_DEPTH};
        let first = PackTree::from_pairs(&[
            ("crucible.toml", PLAYBOOK_PACK_MANIFEST.as_bytes()),
            ("workflow.star", WORKFLOW_TOPIC_DEPTH.as_bytes()),
        ])?;
        let set_exposure = |marker: &'static str| {
            let pool = pool.clone();
            async move {
                let stored = serde_json::json!({
                    "version": 1,
                    "outputs": [{"kind": marker, "count": 1}],
                });
                sqlx::query("UPDATE playbooks SET exposure = $1 WHERE id = 'survey'")
                    .bind(&stored)
                    .execute(&pool)
                    .await
                    .expect("set exposure");
                Exposure::from_value(stored).expect("exposure")
            }
        };
        let adopted_tree = pin_tree(&pool, "survey", "abc123", &first).await;
        let registered_first = set_exposure("first-row").await;
        let (max_time, spec, params) = (
            MaxTime::parse("30m").expect("duration"),
            CronSpec::parse("0 * * * *", "UTC").expect("expr"),
            params(),
        );
        let db = Db::new(pool.clone());
        let scheduled = ScheduleStore::new(db.clone())
            .create(
                &adopted(
                    PackRevision::Tree(&adopted_tree),
                    &params,
                    &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    &spec,
                ),
                Timestamp::now(),
            )
            .await?;
        let fire = |due: &'static str, at: &'static str| {
            let (db, pool, id) = (db.clone(), pool.clone(), scheduled.id.clone());
            async move {
                set_due(&pool, &id, Some(due)).await;
                let keys = fire_due(&db, ts(at), 1, 5).await.expect("fire");
                assert_eq!(keys.len(), 1);
                keys[0].clone()
            }
        };

        let before = fire("2026-08-23T12:00:00Z", "2026-08-23T12:01:00Z").await;
        assert_eq!(
            crate::launches::store::exposure_for_issue(&pool, &before).await??,
            Some(registered_first)
        );

        pin_tree(&pool, "survey", "def456", &tree(b"v2")).await;
        let registered_second = set_exposure("second-row").await;
        let after = fire("2026-08-23T13:00:00Z", "2026-08-23T13:01:00Z").await;
        let extracted = {
            let pack = crate::playbooks::packs::materialize_tree(&first)?;
            crate::playbooks::exposure::extract(pack.path(), None, None)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
        };
        for key in [&before, &after] {
            let reported = crate::launches::store::exposure_for_issue(&pool, key).await??;
            assert_eq!(reported.as_ref(), Some(&extracted), "{key}");
            assert_ne!(reported, Some(registered_second.clone()), "{key}");
        }
        Ok(())
    }

    /// A schedule saved before tree storage holds its adopted bytes in the old encoding, and
    /// conversion keeps them. Firing it after a repin copies those bytes over the registry copy and
    /// still records the adopted tree.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_converted_schedule_fires_its_adopted_tree_after_a_repin(pool: PgPool) -> Result<()> {
        use std::io::{Read as _, Write as _};
        let first = tree(b"v1");
        let adopted_tree = pin_tree(&pool, "survey", "abc123", &first).await;
        let (max_time, spec, params) = (
            MaxTime::parse("30m").expect("duration"),
            CronSpec::parse("0 * * * *", "UTC").expect("expr"),
            params(),
        );
        let scheduled = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &adopted(
                    PackRevision::Tree(&adopted_tree),
                    &params,
                    &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    &spec,
                ),
                Timestamp::now(),
            )
            .await?;
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(&first.tarball()?[..]).read_to_end(&mut tar)?;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(&tar)?;
        let legacy = gz.finish()?;
        assert_ne!(
            legacy,
            first.tarball()?,
            "an encoding other than the tree's own"
        );
        sqlx::query(
            "UPDATE playbook_standing_launches
             SET adopted_tar_gz = $2, adopted_tar_digest = $3, adopted_tar_bytes = $4,
                 adopted_tree_digest = NULL
             WHERE id = $1",
        )
        .bind(&scheduled.id)
        .bind(&legacy)
        .bind(crucible_contract::content_digest(&legacy))
        .bind(i64::try_from(legacy.len())?)
        .execute(&pool)
        .await?;
        crate::playbooks::pack_migration::convert_pack_trees(&pool).await?;
        let converted: Option<String> = sqlx::query_scalar(
            "SELECT adopted_tree_digest FROM playbook_standing_launches WHERE id = $1",
        )
        .bind(&scheduled.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(converted.as_deref(), Some(adopted_tree.as_str()));
        set_due(&pool, &scheduled.id, Some("2026-08-23T12:00:00Z")).await;
        pin_tree(&pool, "survey", "def456", &tree(b"v2")).await;

        let keys = fire_due(&Db::new(pool.clone()), ts("2026-08-23T12:01:00Z"), 1, 5).await?;
        assert_eq!(keys.len(), 1);
        assert_eq!(
            launch_tree(&pool, &keys[0]).await,
            (
                Some(adopted_tree.to_string()),
                crucible_contract::content_digest(&legacy)
            )
        );
        Ok(())
    }

    /// The endpoint authorizes against the registry row it read; a repin that lands before the
    /// save commits refuses the save instead of adopting a revision nobody validated, and a
    /// deregistration refuses it as gone. Nothing is written either way.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_repin_between_authorize_and_save_is_refused(pool: PgPool) -> Result<()> {
        let authorized = pin_tree(&pool, "survey", "abc123", &tree(b"v1")).await;
        let (max_time, spec, params) = (
            MaxTime::parse("30m").expect("duration"),
            CronSpec::parse("0 * * * *", "UTC").expect("expr"),
            params(),
        );
        let bounds = crate::model::LaunchBounds {
            max_cost: 3.5,
            max_time,
            max_queue: None,
        };
        let new = adopted(PackRevision::Tree(&authorized), &params, &bounds, &spec);
        let store = ScheduleStore::new(Db::new(pool.clone()));
        let kept = store.create(&new, Timestamp::now()).await?;
        let repinned = pin_tree(&pool, "survey", "def456", &tree(b"v2")).await;

        let refused = store
            .create(&new, Timestamp::now())
            .await
            .expect_err("a repinned registry row refuses the save");
        assert_eq!(
            refused.downcast_ref::<Unadoptable>(),
            Some(&Unadoptable::Repinned {
                playbook: "survey".to_string(),
                rev: format!("revision def456 (tree {repinned})")
            })
        );
        let refused = store
            .update(&kept.id, &new, Timestamp::now())
            .await
            .expect_err("a repinned registry row refuses the edit");
        assert!(matches!(
            refused.downcast_ref::<Unadoptable>(),
            Some(Unadoptable::Repinned { .. })
        ));
        let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT adopted_rev, adopted_tree_digest FROM playbook_standing_launches",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            rows,
            vec![(Some("abc123".to_string()), Some(authorized.to_string()))],
            "the refused create wrote nothing and the refused edit kept the adopted tree"
        );

        sqlx::query("DELETE FROM playbook_standing_launches")
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM playbooks").execute(&pool).await?;
        let refused = store
            .create(&new, Timestamp::now())
            .await
            .expect_err("a deregistered playbook refuses the save");
        assert!(matches!(
            refused.downcast_ref::<Unadoptable>(),
            Some(Unadoptable::Gone { .. })
        ));
        Ok(())
    }

    /// A save authorized against a row with no tree pins its bytes, and still lands when startup
    /// conversion records the tree in between: the bytes did not move.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_bytes_pin_survives_conversion_but_not_a_repin(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        let (max_time, spec, params) = (
            MaxTime::parse("30m").expect("duration"),
            CronSpec::parse("0 * * * *", "UTC").expect("expr"),
            params(),
        );
        let bounds = crate::model::LaunchBounds {
            max_cost: 3.5,
            max_time,
            max_queue: None,
        };
        let new = adopted(PackRevision::Bytes("sha256:tar"), &params, &bounds, &spec);
        let converted = crate::playbooks::pack_trees::put_tree(
            &mut *pool.acquire().await?,
            &crate::playbooks::pack_trees::EncodedPack::new(tree(b"v1"))?,
        )
        .await?;
        sqlx::query("UPDATE playbooks SET tree_digest = $1")
            .bind(converted.as_str())
            .execute(&pool)
            .await?;
        let store = ScheduleStore::new(Db::new(pool.clone()));
        store.create(&new, Timestamp::now()).await?;

        sqlx::query("UPDATE playbooks SET tar_gz = 'moved', tar_digest = 'sha256:moved'")
            .execute(&pool)
            .await?;
        let refused = store
            .create(&new, Timestamp::now())
            .await
            .expect_err("moved bytes refuse a bytes pin");
        assert!(matches!(
            refused.downcast_ref::<Unadoptable>(),
            Some(Unadoptable::Repinned { .. })
        ));
        Ok(())
    }

    /// An immediate launch copies the registered pack and records its tree, and refuses when the
    /// registry row moved off the revision the endpoint authorized.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launch_records_the_tree_it_was_authorized_against(pool: PgPool) -> Result<()> {
        let first = tree(b"v1");
        let authorized = pin_tree(&pool, "survey", "abc123", &first).await;
        let max_time = MaxTime::parse("30m").expect("duration");
        let params = params();
        let launch = NewPlaybookLaunch {
            choice_snapshots: None,
            playbook: "survey",
            repo: "owner/packs",
            title: "reads a paper",
            params: &params,
            schema_digest: "sha256:schema",
            bounds: &crate::model::LaunchBounds {
                max_cost: 1.0,
                max_time: max_time.clone(),
                max_queue: None,
            },
            advance_dedupe: false,
            dedupe_schedule: None,
            origin: LaunchOrigin::Manual,
            draft_version: None,
            created_by: Some("wren"),
            owner: None,
            launcher_groups: None,
            rerun: None,
            dispatch: Default::default(),
        };
        let key = "playbook:survey:0199c0de-7c2c-71a5-8000-a";
        assert!(matches!(
            crate::launches::store::adopt_playbook_launch(
                &pool,
                key,
                &launch,
                PackRevision::Tree(&authorized),
                &Default::default()
            )
            .await?,
            crate::launches::store::AdoptPlaybookOutcome::Adopted
        ));
        let (recorded, digest) = launch_tree(&pool, key).await;
        assert_eq!(recorded.as_deref(), Some(authorized.as_str()));
        assert_eq!(digest, crucible_contract::content_digest(&first.tarball()?));

        pin_tree(&pool, "survey", "def456", &tree(b"v2")).await;
        let stale = "playbook:survey:0199c0de-7c2c-71a5-8000-b";
        assert!(matches!(
            crate::launches::store::adopt_playbook_launch(
                &pool,
                stale,
                &launch,
                PackRevision::Tree(&authorized),
                &Default::default()
            )
            .await?,
            crate::launches::store::AdoptPlaybookOutcome::Repinned { ref rev } if rev == "def456"
        ));
        let launches: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launches, 1, "the refused launch wrote nothing");
        Ok(())
    }

    /// A firing carries the dispatch choice the save made onto the issue it mints: a schedule
    /// fires long after its author is gone, so the pair travels on the row rather than being
    /// resolved against nobody. Stored through create/update and read back off the minted issue,
    /// which is the whole chain a dropped column in the claim SELECT would break.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_firing_pins_the_pair_the_save_chose(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let mut new = NewSchedule {
            standing: NewStanding {
                playbook: "survey",
                target: crate::launches::standing::StandingTarget::Adopted(
                    crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                ),
                eligible_draft_version: None,
                params: &params(),
                schema_digest: "sha256:schema",
                bounds: &crate::model::LaunchBounds {
                    max_cost: 3.5,
                    max_time: max_time.clone(),
                    max_queue: None,
                },
                advance_dedupe: true,
                enabled: true,
                created_by: Some("wren"),
                owner_principal: None,
                owner_groups: None,
                dispatch_target: None,
                agent_provider: Some("plat-openai"),
                agent_model: Some("gpt-5.6-sol"),
            },
            cursor: None,
            spec: &spec,
        };
        let stored = ScheduleStore::new(Db::new(pool.clone()))
            .create(&new, Timestamp::now())
            .await?;
        assert_eq!(stored.agent_provider.as_deref(), Some("plat-openai"));
        assert_eq!(stored.agent_model.as_deref(), Some("gpt-5.6-sol"));

        new.standing.agent_model = Some("gpt-5.6-luna");
        let edited = ScheduleStore::new(Db::new(pool.clone()))
            .update(&stored.id, &new, Timestamp::now())
            .await?
            .expect("the row");
        assert_eq!(edited.agent_model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(
            ScheduleStore::new(Db::new(pool.clone()))
                .get(&stored.id)
                .await?
                .expect("row")
                .agent_model,
            Some("gpt-5.6-luna".to_string()),
            "the read-back SELECT carries the pair, not just the write"
        );

        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(&stored.id)
            .bind("2026-08-23T12:00:00Z")
            .execute(&pool)
            .await?;
        let db = Db::new(pool.clone());
        let keys = fire_due(&db, ts("2026-08-23T12:01:00Z"), 1, 5).await?;
        assert_eq!(keys.len(), 1);
        let issue = crate::issues::store::get_issue(&pool, &keys[0])
            .await?
            .expect("the minted issue");
        assert_eq!(issue.agent_provider.as_deref(), Some("plat-openai"));
        assert_eq!(issue.agent_model.as_deref(), Some("gpt-5.6-luna"));
        Ok(())
    }

    /// A draft-head firing freezes the draft version it claimed, and records that version's
    /// recomputed exposure on the launch row, the way a manual draft launch does: a draft has no
    /// registry row for the dispatch to fall back to, so a launch without one can never resolve a
    /// secret the pack declares.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_draft_head_firing_freezes_the_version_it_claimed(pool: PgPool) -> Result<()> {
        let saved = crate::playbooks::drafts::create(
            &pool,
            "studio",
            "iterative pack",
            crate::playbooks::drafts::DraftSeed::Skeleton,
            Some("wren"),
            &crate::authz::model::Principal::platform(),
        )
        .await
        .expect("draft");
        let schema_digest = saved.schema_digest.clone().expect("the skeleton compiles");
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let schedule = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &NewSchedule {
                    standing: NewStanding {
                        playbook: "studio",
                        target: crate::launches::standing::StandingTarget::DraftHead,
                        eligible_draft_version: Some(saved.version),
                        params: &serde_json::json!({}),
                        schema_digest: &schema_digest,
                        bounds: &crate::model::LaunchBounds {
                            max_cost: 1.0,
                            max_time: max_time.clone(),
                            max_queue: None,
                        },
                        advance_dedupe: false,
                        enabled: true,
                        created_by: Some("wren"),
                        owner_principal: None,
                        owner_groups: None,
                        dispatch_target: None,
                        agent_provider: None,
                        agent_model: None,
                    },
                    cursor: None,
                    spec: &spec,
                },
                ts("2026-08-23T11:00:00Z"),
            )
            .await?;
        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(&schedule.id)
            .bind("2026-08-23T12:00:00Z")
            .execute(&pool)
            .await?;

        let db = Db::new(pool.clone());
        let keys = fire_due(&db, ts("2026-08-23T12:01:00Z"), 1, 5).await?;
        let launch = crate::launches::store::get_playbook_launch(&pool, &keys[0])
            .await?
            .expect("the minted launch");
        assert_eq!(launch.draft_version, Some(saved.version));
        assert!(
            launch.exposure.is_some(),
            "a draft-head launch carries its version's exposure"
        );
        Ok(())
    }

    /// A draft-head row records no tree. Each firing records the tree of the draft's latest saved
    /// version that compiles at that firing, so a later save moves the next firing and a save
    /// that does not compile does not.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_draft_head_firing_records_the_latest_compiled_tree(pool: PgPool) -> Result<()> {
        let saved = crate::playbooks::drafts::create(
            &pool,
            "studio",
            "iterative pack",
            crate::playbooks::drafts::DraftSeed::Skeleton,
            Some("wren"),
            &crate::authz::model::Principal::platform(),
        )
        .await
        .expect("draft");
        let schema_digest = saved.schema_digest.clone().expect("the skeleton compiles");
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let params = serde_json::json!({});
        let schedule = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &NewSchedule {
                    standing: NewStanding {
                        playbook: "studio",
                        target: StandingTarget::DraftHead,
                        eligible_draft_version: Some(saved.version),
                        params: &params,
                        schema_digest: &schema_digest,
                        bounds: &crate::model::LaunchBounds {
                            max_cost: 1.0,
                            max_time: max_time.clone(),
                            max_queue: None,
                        },
                        advance_dedupe: false,
                        enabled: true,
                        created_by: Some("wren"),
                        owner_principal: None,
                        owner_groups: None,
                        dispatch_target: None,
                        agent_provider: None,
                        agent_model: None,
                    },
                    cursor: None,
                    spec: &spec,
                },
                ts("2026-08-23T11:00:00Z"),
            )
            .await?;
        let adopted: (Option<String>, Option<Vec<u8>>) = sqlx::query_as(
            "SELECT adopted_tree_digest, adopted_tar_gz FROM playbook_standing_launches WHERE id = $1",
        )
        .bind(&schedule.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(adopted, (None, None), "a draft-head row adopts nothing");

        let version_tree = |version: i64| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT tree_digest FROM playbook_draft_versions \
                     WHERE draft_id = 'studio' AND version = $1",
                )
                .bind(version)
                .fetch_one(&pool)
                .await
                .expect("version tree")
                .expect("a saved version records its tree")
            }
        };
        let db = Db::new(pool.clone());
        let fire_at = |due: &'static str, now: &'static str| {
            let (db, pool, id) = (db.clone(), pool.clone(), schedule.id.clone());
            async move {
                set_due(&pool, &id, Some(due)).await;
                let keys = fire_due(&db, ts(now), 1, 5).await.expect("fire");
                assert_eq!(keys.len(), 1, "one firing at {now}");
                launch_tree(&pool, &keys[0]).await.0
            }
        };

        let first = fire_at("2026-08-23T12:00:00Z", "2026-08-23T12:01:00Z").await;
        assert_eq!(first, Some(version_tree(saved.version).await));

        let mut files = crate::playbooks::drafts::files(&pool, "studio", None)
            .await
            .expect("files")
            .expect("the draft")
            .files;
        files.insert("NOTES.md".to_string(), "second save".to_string());
        let second =
            crate::playbooks::drafts::save_version(&pool, "studio", files.clone(), None, None)
                .await
                .expect("second save");
        assert!(second.schema_digest.is_some(), "the second save compiles");
        files.insert(
            "workflow.star".to_string(),
            "this is not starlark(".to_string(),
        );
        let broken = crate::playbooks::drafts::save_version(&pool, "studio", files, None, None)
            .await
            .expect("third save");
        assert!(
            broken.schema_digest.is_none(),
            "the third save does not compile"
        );

        let next = fire_at("2026-08-23T13:00:00Z", "2026-08-23T13:01:00Z").await;
        assert_eq!(next, Some(version_tree(second.version).await));
        assert_ne!(next, first, "the later save moved the next firing");
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn adopted_only_policy_disables_mutable_schedules(pool: PgPool) -> Result<()> {
        sqlx::query(
            "INSERT INTO playbook_standing_launches \
             (id, trigger, playbook, params, schema_digest, max_cost, max_time, advance_dedupe, \
              enabled, target_kind, created_at, updated_at) VALUES \
             ('mutable', 'schedule', 'studio', '{}'::jsonb, 'sha256:schema', 1, '5m', false, \
              true, 'draft_head', $1, $1)",
        )
        .bind("2026-08-23T00:00:00Z")
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO playbook_schedules (id, cron_expr, tz, next_due_at) \
             VALUES ('mutable', '* * * * *', 'UTC', $1)",
        )
        .bind("2026-08-23T00:00:00Z")
        .execute(&pool)
        .await?;
        let db = Db::new(pool.clone());
        assert_eq!(
            ScheduleStore::new(db.clone())
                .disable_draft_head_schedules("policy tightened")
                .await?,
            1
        );
        let enabled: bool = sqlx::query_scalar(
            "SELECT enabled FROM playbook_standing_launches WHERE id = 'mutable'",
        )
        .fetch_one(&pool)
        .await?;
        assert!(!enabled);
        Ok(())
    }

    /// Bind a secret to the playbook scope, so a firing needs an owner snapshot to launch under.
    async fn bind_playbook_secret(pool: &PgPool, playbook: &str) {
        use crate::authz::model::Principal;
        use crate::secrets::store::{NewBinding, NewSecret};
        use crate::secrets::{
            ConsumerClass, ProjectionKind, ScopeKind, SecretKind, SecretMode, SecretName,
            Visibility,
        };
        let owner = Principal::parse("user:wren").expect("owner");
        let name = SecretName::parse("pr_token").expect("name");
        let id = uuid::Uuid::now_v7().to_string();
        let mut conn = pool.acquire().await.expect("conn");
        crate::secrets::store::insert(
            &mut conn,
            &NewSecret {
                id: &id,
                name: &name,
                owner: &owner,
                kind: SecretKind::Opaque,
                visibility: Visibility::BrokerOnly,
                consumer: ConsumerClass::Run,
                mode: SecretMode::Managed,
                vault_path: "user:wren/pr-token",
                current_version: Some(1),
                created_by: Some("wren"),
            },
        )
        .await
        .expect("register");
        crate::secrets::store::insert_binding(
            &mut conn,
            &NewBinding {
                id: &uuid::Uuid::now_v7().to_string(),
                secret_id: &id,
                scope_kind: ScopeKind::Playbook,
                scope_id: playbook,
                projection_kind: ProjectionKind::Env,
                projection: "AUTORESEARCH_PR_TOKEN",
                declared_name: &name,
                pack_rev: None,
                schema_digest: None,
                created_by: Some("wren"),
            },
        )
        .await
        .expect("bind");
    }

    /// Own a stored schedule to `principal` with `groups`.
    async fn own_schedule(pool: &PgPool, id: &str, principal: &str, groups: &[&str]) {
        let groups = serde_json::Value::from(groups.to_vec());
        sqlx::query(
            "UPDATE playbook_standing_launches
             SET owner_principal = $2, owner_groups = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(principal)
        .bind(&groups)
        .execute(pool)
        .await
        .expect("own");
    }

    /// A firing's launch carries the snapshot the save took, so the dispatch has the memberships it
    /// needs long after that session is gone.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_fresh_owner_snapshot_rides_onto_the_launch(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        bind_playbook_secret(&pool, "survey").await;
        let row = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;
        own_schedule(&pool, &row.id, "user:wren", &["/groups/team-x"]).await;
        let db = Db::new(pool.clone());
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1, "the firing launched");
        let launch = crate::launches::store::get_playbook_launch(&pool, &fired[0])
            .await?
            .expect("a launch row");
        assert_eq!(launch.created_by.as_deref(), Some("wren"));
        assert_eq!(launch.launcher_groups, vec!["/groups/team-x".to_string()]);
        Ok(())
    }

    /// A transferred schedule launches with its owner's login and groups.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_transferred_schedule_launches_as_its_owner(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        bind_playbook_secret(&pool, "survey").await;
        let row = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;
        own_schedule(&pool, &row.id, "user:bob", &["/groups/team-y"]).await;
        let db = Db::new(pool.clone());
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1, "the firing launched");
        let launch = crate::launches::store::get_playbook_launch(&pool, &fired[0])
            .await?
            .expect("a launch row");
        assert_eq!(launch.created_by.as_deref(), Some("bob"));
        assert_eq!(launch.launcher_groups, vec!["/groups/team-y".to_string()]);
        let owner: Option<String> =
            sqlx::query_scalar("SELECT owner FROM playbook_launches WHERE key = $1")
                .bind(&fired[0])
                .fetch_one(&pool)
                .await?;
        assert_eq!(owner.as_deref(), Some("user:bob"));
        Ok(())
    }

    /// A schedule on a bound scope keeps firing however long ago it was saved: its authorization
    /// does not age out.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_bound_schedule_fires_months_after_its_save(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        bind_playbook_secret(&pool, "survey").await;
        let row = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;
        own_schedule(&pool, &row.id, "user:wren", &["/groups/team-x"]).await;
        let db = Db::new(pool.clone());
        let fired = fire_due(&db, ts("2026-11-23T12:00:30Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1, "the firing launched");
        let parked: i64 = sqlx::query_scalar("SELECT count(*) FROM issues WHERE status = 'parked'")
            .fetch_one(&pool)
            .await?;
        assert_eq!(parked, 0, "nothing parked");
        Ok(())
    }

    /// A scope that binds nothing fires with no snapshot at all.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_schedule_on_an_unbound_scope_fires_without_a_snapshot(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;
        let db = Db::new(pool.clone());
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1);
        Ok(())
    }

    /// A save owns the schedule to the saver; a save by somebody else re-owns it.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_save_owns_the_schedule_to_the_saver(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let alice_groups = serde_json::Value::from(vec!["/groups/team-x"]);
        let mut new = NewSchedule {
            standing: NewStanding {
                playbook: "survey",
                target: crate::launches::standing::StandingTarget::Adopted(
                    crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                ),
                eligible_draft_version: None,
                params: &params(),
                schema_digest: "sha256:schema",
                bounds: &crate::model::LaunchBounds {
                    max_cost: 3.5,
                    max_time: max_time.clone(),
                    max_queue: None,
                },
                advance_dedupe: true,
                enabled: true,
                created_by: Some("alice"),
                owner_principal: Some("user:alice"),
                owner_groups: Some(&alice_groups),
                dispatch_target: None,
                agent_provider: None,
                agent_model: None,
            },
            cursor: None,
            spec: &spec,
        };
        let stored = ScheduleStore::new(Db::new(pool.clone()))
            .create(&new, Timestamp::now())
            .await?;
        assert_eq!(stored.owner_principal.as_deref(), Some("user:alice"));
        assert_eq!(stored.owner_groups, Some(alice_groups.clone()));

        let bob_groups = serde_json::Value::from(vec!["/groups/team-y"]);
        new.standing.created_by = Some("bob");
        new.standing.owner_principal = Some("user:bob");
        new.standing.owner_groups = Some(&bob_groups);
        let resaved = ScheduleStore::new(Db::new(pool.clone()))
            .update(&stored.id, &new, Timestamp::now())
            .await?
            .expect("the row");
        assert_eq!(resaved.owner_principal.as_deref(), Some("user:bob"));
        assert_eq!(resaved.owner_groups, Some(bob_groups));
        Ok(())
    }

    async fn events_for(pool: &PgPool, key: &str) -> Vec<(String, String, Option<String>)> {
        sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT from_status, to_status, reason FROM events WHERE key = $1 ORDER BY id",
        )
        .bind(key)
        .fetch_all(pool)
        .await
        .expect("events")
    }

    /// A schedule with a cursor, backdated to a due window. The value is written the way a
    /// completed run writes it, since nothing else may.
    async fn schedule_with_cursor(
        pool: &PgPool,
        cursor: &CursorSpec,
        value: Option<&str>,
    ) -> Schedule {
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let stored = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &NewSchedule {
                    standing: NewStanding {
                        playbook: "survey",
                        target: crate::launches::standing::StandingTarget::Adopted(
                            crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                        ),
                        eligible_draft_version: None,
                        params: &params(),
                        schema_digest: "sha256:schema",
                        bounds: &crate::model::LaunchBounds {
                            max_cost: 3.5,
                            max_time: max_time.clone(),
                            max_queue: None,
                        },
                        advance_dedupe: true,
                        enabled: true,
                        created_by: Some("wren"),
                        owner_principal: None,
                        owner_groups: None,
                        dispatch_target: None,
                        agent_provider: None,
                        agent_model: None,
                    },
                    cursor: Some(cursor),
                    spec: &spec,
                },
                Timestamp::now(),
            )
            .await
            .expect("create");
        sqlx::query(
            "UPDATE playbook_schedules SET next_due_at = $2, cursor_value = $3 WHERE id = $1",
        )
        .bind(&stored.id)
        .bind("2026-08-23T12:00:00Z")
        .bind(value)
        .execute(pool)
        .await
        .expect("backdate");
        ScheduleStore::new(Db::new(pool.clone()))
            .get(&stored.id)
            .await
            .expect("get")
            .expect("row")
    }

    fn cursor() -> CursorSpec {
        CursorSpec::parse("$.scan.newest_created_at", Some("since"), None).expect("cursor")
    }

    /// A stored cursor value is passed to the next firing as an ordinary param, overlaid onto the
    /// values the schedule froze. The pack sees one more `--param`; nothing else changes.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_stored_cursor_value_rides_the_next_firing_as_a_param(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-23T00:00:00Z")).await;
        assert_eq!(scheduled.cursor.as_ref(), Some(&cursor()));

        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1, "{fired:?}");
        let launched =
            crate::launches::store::list_playbook_runs(&pool, &LaunchFilter::key(&fired[0]), 10)
                .await?;
        assert_eq!(
            launched[0].params,
            serde_json::json!({
                "topic": "attention sinks",
                "since": "2026-08-23T00:00:00Z",
            }),
            "the cursor value overlays the frozen params"
        );
        let target: Option<String> =
            sqlx::query_scalar("SELECT dedupe_schedule FROM playbook_launches WHERE key = $1")
                .bind(&fired[0])
                .fetch_one(&pool)
                .await?;
        assert_eq!(target.as_deref(), Some(scheduled.id.as_str()));
        Ok(())
    }

    /// The first firing has nothing to pass, so it omits the param entirely and the pack's own
    /// declared default stands. That default is how a pack opts into the cursor at all.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn the_first_firing_omits_the_cursor_param(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        schedule_with_cursor(&pool, &cursor(), None).await;

        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        let launched =
            crate::launches::store::list_playbook_runs(&pool, &LaunchFilter::key(&fired[0]), 10)
                .await?;
        assert_eq!(launched[0].params, params(), "no value, no param");
        Ok(())
    }

    /// The overlaid value is validated like a launcher's typed one. A pack re-pinned onto a form
    /// that refuses it fails the firing — which counts toward auto-disable — rather than
    /// dispatching a launch the pack will reject.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_cursor_value_the_schema_refuses_fails_the_firing(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        sqlx::query("UPDATE playbooks SET params_schema = $2::jsonb WHERE id = $1")
            .bind("survey")
            .bind(
                r#"{"type":"object","properties":{"topic":{"type":"string"}},
                    "additionalProperties":false}"#,
            )
            .execute(&pool)
            .await?;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-23T00:00:00Z")).await;

        assert!(
            fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5,)
                .await?
                .is_empty(),
            "a value the pack refuses launches nothing"
        );
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 0);
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.consecutive_failures, 1);
        assert_eq!(
            row.next_due_at.as_deref(),
            Some("2026-08-23T13:00:00Z"),
            "it waits for its next window instead of retrying every tick"
        );
        Ok(())
    }

    fn scan_result(value: &str) -> serde_json::Map<String, serde_json::Value> {
        let doc = serde_json::json!({"scan": {"newest_created_at": value, "seen": 3}});
        doc.as_object().expect("object").clone()
    }

    /// The cursor moves behind a run that finished, and the value it moves to is the field the
    /// schedule named. The next firing then passes it as the param.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_successful_run_advances_the_cursor(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), None).await;
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;

        ScheduleStore::new(db.clone())
            .advance_cursor(&fired[0], "run-1", &scan_result("2026-08-23T11:59:00Z"))
            .await?;
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.cursor_value.as_deref(), Some("2026-08-23T11:59:00Z"));
        assert!(row.cursor_updated_at.is_some());
        let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
        assert_eq!(events.last().map(|e| e.1.as_str()), Some("advanced"));

        // The next window fires with the value the run left behind.
        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(&scheduled.id)
            .bind("2026-08-23T13:00:00Z")
            .execute(&pool)
            .await?;
        let again = fire_due(&db, ts("2026-08-23T13:00:30Z"), 8, 5).await?;
        let launched =
            crate::launches::store::list_playbook_runs(&pool, &LaunchFilter::key(&again[0]), 10)
                .await?;
        assert_eq!(launched[0].params["since"], "2026-08-23T11:59:00Z");
        Ok(())
    }

    /// A result that carries no scalar where the cursor points leaves the value alone and says so.
    /// The next firing re-reads the same window: dedupe degrades, runs do not.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_result_without_the_field_leaves_the_cursor_alone(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-01T00:00:00Z")).await;
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;

        let empty = serde_json::Map::new();
        ScheduleStore::new(db.clone())
            .advance_cursor(&fired[0], "run-1", &empty)
            .await?;
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.cursor_value.as_deref(), Some("2026-08-01T00:00:00Z"));
        let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
        assert_eq!(events.last().map(|e| e.1.as_str()), Some("unchanged"));
        Ok(())
    }

    /// A run that was not opted into advancing dedupe state moves nothing, however successful it
    /// was. That is what keeps an ad-hoc launch from eating the next scheduled firing's inputs.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_run_that_did_not_opt_in_moves_no_cursor(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), None).await;
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        sqlx::query("UPDATE playbook_launches SET advance_dedupe = FALSE WHERE key = $1")
            .bind(&fired[0])
            .execute(&pool)
            .await?;

        ScheduleStore::new(db.clone())
            .advance_cursor(&fired[0], "run-1", &scan_result("2026-08-23T11:59:00Z"))
            .await?;
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.cursor_value, None);
        assert!(
            events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id))
                .await
                .is_empty()
        );
        Ok(())
    }

    /// A launch naming no schedule has no cursor to advance, which is the default for every ad-hoc
    /// run and every deferred one-shot.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launch_naming_no_schedule_advances_nothing(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), None).await;
        let max_time = MaxTime::parse("30m").expect("duration");
        let key = "playbook:survey:0199c0de-7c2c-71a5-8000-9";
        assert!(matches!(
            crate::launches::store::adopt_playbook_launch(
                &pool,
                key,
                &NewPlaybookLaunch {
                    choice_snapshots: None,
                    playbook: "survey",
                    repo: "owner/packs",
                    title: "reads a paper",
                    params: &params(),
                    schema_digest: "sha256:schema",
                    bounds: &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    advance_dedupe: true,
                    dedupe_schedule: None,
                    origin: LaunchOrigin::Manual,
                    draft_version: None,
                    created_by: Some("wren"),
                    owner: None,
                    launcher_groups: None,
                    rerun: None,
                    dispatch: Default::default(),
                },
                crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                &Default::default()
            )
            .await?,
            crate::launches::store::AdoptPlaybookOutcome::Adopted
        ));

        ScheduleStore::new(db.clone())
            .advance_cursor(key, "run-1", &scan_result("2026-08-23T11:59:00Z"))
            .await?;
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.cursor_value, None, "opted in, but pointed at nothing");
        Ok(())
    }

    /// The claim is what makes a firing exactly-once: one launch row, one `schedule fired` event,
    /// and a `next_due_at` that has moved past the window just fired.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_due_schedule_fires_one_launch_and_advances(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;

        let now = ts("2026-08-23T12:00:30Z");
        let fired = fire_due(&db, now, 8, 5).await?;
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(
            fire_due(&db, now, 8, 5).await?.is_empty(),
            "the window it just fired is not due again"
        );

        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.next_due_at.as_deref(), Some("2026-08-23T13:00:00Z"));
        assert_eq!(row.last_fired_at.as_deref(), Some("2026-08-23T12:00:30Z"));
        assert_eq!(row.consecutive_failures, 0);
        assert!(row.enabled);

        let launched =
            crate::launches::store::list_playbook_runs(&pool, &LaunchFilter::key(&fired[0]), 10)
                .await?;
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].origin, LaunchOrigin::Schedule);
        assert_eq!(launched[0].params, params(), "the stored values launched");
        assert!(launched[0].advance_dedupe);
        assert_eq!(launched[0].status, Status::New);
        assert_eq!(launched[0].created_by.as_deref(), Some("wren"));

        let events = events_for(&pool, &fired[0]).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            events[0].2.as_deref(),
            Some(format!("schedule {} fired", scheduled.id).as_str())
        );
        Ok(())
    }

    /// Two sweeps racing the same due row: the claim nulls `next_due_at` inside the transaction,
    /// so one wins and the other finds nothing — one launch, no deadlock.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn concurrent_sweeps_fire_one_launch(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;

        let a = Db::new(pool.clone());
        let b = Db::new(pool.clone());
        let now = ts("2026-08-23T12:00:30Z");
        let (first, second) = tokio::join!(
            tokio::spawn(async move { fire_due(&a, now, 8, 5).await }),
            tokio::spawn(async move { fire_due(&b, now, 8, 5).await }),
        );
        assert_eq!(
            first??.len() + second??.len(),
            1,
            "one sweep wins the claim"
        );
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 1);
        Ok(())
    }

    /// A schedule that slept through six windows fires once for the window it was claimed on, and
    /// records the rest as skipped. There is no catch-up.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn missed_windows_are_recorded_and_never_replayed(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T06:00:00Z")).await;

        let now = ts("2026-08-23T12:30:00Z");
        let fired = fire_due(&db, now, 8, 5).await?;
        assert_eq!(fired.len(), 1, "one launch, not seven: {fired:?}");
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 1);

        let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].0, "due");
        assert_eq!(events[0].1, "skipped");
        let reason = events[0].2.clone().expect("reason");
        assert!(reason.starts_with("skipped 6 missed window(s)"), "{reason}");

        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(
            row.next_due_at.as_deref(),
            Some("2026-08-23T13:00:00Z"),
            "the next window is computed from now, not from the window it was behind on"
        );
        Ok(())
    }

    /// A firing on the window it is due for skips nothing.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_on_time_firing_records_no_missed_windows(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;

        fire_due(&db, ts("2026-08-23T12:00:05Z"), 8, 5).await?;
        assert!(
            events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id))
                .await
                .is_empty()
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_schedule_that_is_not_due_or_not_enabled_is_left_alone(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let later = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T13:00:00Z")).await;
        let disabled = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T01:00:00Z")).await;
        sqlx::query("UPDATE playbook_standing_launches SET enabled = FALSE WHERE id = $1")
            .bind(&disabled.id)
            .execute(&pool)
            .await?;

        assert!(
            fire_due(&db, ts("2026-08-23T12:00:00Z"), 8, 5,)
                .await?
                .is_empty()
        );
        assert_eq!(
            ScheduleStore::new(Db::new(pool.clone()))
                .get(&later.id)
                .await?,
            Some(later.clone()),
            "an undue row is untouched"
        );
        Ok(())
    }

    /// Firing now is a firing: the sweep launches it ahead of its window with the stored cursor,
    /// as the schedule's own launch, and the cron window it was waiting on still stands.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_schedule_fired_now_launches_ahead_of_its_window(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        let store = ScheduleStore::new(db.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-23T00:00:00Z")).await;
        set_due(&pool, &scheduled.id, Some("2026-08-23T13:00:00Z")).await;

        let now = ts("2026-08-23T12:20:00Z");
        assert!(fire_due(&db, now, 8, 5).await?.is_empty(), "not due yet");
        assert_eq!(store.fire_now(&scheduled.id, now).await?, FireNow::Due);
        let fired = fire_due(&db, ts("2026-08-23T12:20:02Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1, "{fired:?}");

        let launched =
            crate::launches::store::list_playbook_runs(&pool, &LaunchFilter::key(&fired[0]), 10)
                .await?;
        assert_eq!(launched[0].origin, LaunchOrigin::Schedule);
        assert!(launched[0].advance_dedupe);
        assert_eq!(
            launched[0].params,
            serde_json::json!({
                "topic": "attention sinks",
                "since": "2026-08-23T00:00:00Z",
            }),
            "the stored cursor rides in"
        );

        store
            .advance_cursor(&fired[0], "run-1", &scan_result("2026-08-23T12:19:00Z"))
            .await?;
        let row = store.get(&scheduled.id).await?.expect("row");
        assert_eq!(row.cursor_value.as_deref(), Some("2026-08-23T12:19:00Z"));
        assert_eq!(row.last_fired_at.as_deref(), Some("2026-08-23T12:20:02Z"));
        assert_eq!(
            row.next_due_at.as_deref(),
            Some("2026-08-23T13:00:00Z"),
            "the window it was waiting on still fires"
        );
        assert!(
            events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id))
                .await
                .iter()
                .all(|(_, to, _)| to != "skipped"),
            "no window was missed"
        );
        Ok(())
    }

    /// A disabled schedule is not made due, and neither is an id that names nothing.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn firing_now_refuses_a_disabled_or_missing_schedule(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        let store = ScheduleStore::new(db.clone());
        register_row(&pool, "survey").await;
        let disabled = schedule_due_at(&pool, "0 * * * *", None).await;
        sqlx::query("UPDATE playbook_standing_launches SET enabled = FALSE WHERE id = $1")
            .bind(&disabled.id)
            .execute(&pool)
            .await?;

        let now = ts("2026-08-23T12:20:00Z");
        assert_eq!(store.fire_now(&disabled.id, now).await?, FireNow::Disabled);
        assert_eq!(
            store.fire_now("no-such-schedule", now).await?,
            FireNow::Missing
        );
        let row = store.get(&disabled.id).await?.expect("row");
        assert_eq!(row.next_due_at, None);
        assert!(fire_due(&db, now, 8, 5).await?.is_empty());
        Ok(())
    }

    /// A window the controller is already behind on keeps its own time, so the windows it slept
    /// through are still counted from there.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn firing_now_keeps_an_overdue_window(pool: PgPool) -> Result<()> {
        let store = ScheduleStore::new(Db::new(pool.clone()));
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T06:00:00Z")).await;

        assert_eq!(
            store
                .fire_now(&scheduled.id, ts("2026-08-23T12:20:00Z"))
                .await?,
            FireNow::Due
        );
        let row = store.get(&scheduled.id).await?.expect("row");
        assert_eq!(row.next_due_at.as_deref(), Some("2026-08-23T06:00:00Z"));
        Ok(())
    }

    async fn set_status(pool: &PgPool, key: &str, status: Status) {
        sqlx::query("UPDATE issues SET status = $2 WHERE key = $1")
            .bind(key)
            .bind(status.as_str())
            .execute(pool)
            .await
            .expect("status");
    }

    async fn launch_of(pool: &PgPool, key: &str) -> crate::launches::model::PlaybookRun {
        crate::launches::store::list_playbook_runs(pool, &LaunchFilter::key(key), 10)
            .await
            .expect("launches")
            .into_iter()
            .next()
            .expect("launch")
    }

    /// Two firings started from one cursor value can move it backwards, so a firing whose run may
    /// still write the cursor holds the next one off until it lands. A test firing writes
    /// nothing and holds nothing off.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn firing_now_waits_for_a_launch_that_may_still_advance_the_cursor(
        pool: PgPool,
    ) -> Result<()> {
        let db = Db::new(pool.clone());
        let store = ScheduleStore::new(db.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-23T00:00:00Z")).await;
        let now = ts("2026-08-23T12:20:00Z");

        let test = store
            .test_fire(&scheduled.id, &TestCursor::Stored, None, None, now)
            .await?;
        assert_eq!(launch_of(&pool, &test).await.status, Status::New);
        assert_eq!(store.fire_now(&scheduled.id, now).await?, FireNow::Due);

        let fired = fire_due(&db, now, 8, 5).await?;
        for status in IN_FLIGHT {
            set_status(&pool, &fired[0], status).await;
            assert_eq!(
                store.fire_now(&scheduled.id, now).await?,
                FireNow::InFlight(fired[0].clone()),
                "{status:?}"
            );
        }
        let row = store.get(&scheduled.id).await?.expect("row");
        assert_eq!(
            row.next_due_at.as_deref(),
            Some("2026-08-23T13:00:00Z"),
            "a refused firing leaves the window alone"
        );

        for status in [Status::Done, Status::Parked] {
            set_status(&pool, &fired[0], status).await;
            set_due(&pool, &scheduled.id, Some("2026-08-23T13:00:00Z")).await;
            assert_eq!(
                store.fire_now(&scheduled.id, now).await?,
                FireNow::Due,
                "{status:?}"
            );
        }
        Ok(())
    }

    /// A test firing launches what a firing would, with the stored cursor, and leaves the schedule
    /// exactly as it was: its cursor (even once the run finishes), its window, its last firing
    /// and its failure count.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_test_firing_receives_the_stored_cursor_and_moves_nothing(
        pool: PgPool,
    ) -> Result<()> {
        let db = Db::new(pool.clone());
        let store = ScheduleStore::new(db.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-23T00:00:00Z")).await;
        set_due(&pool, &scheduled.id, Some("2026-08-23T13:00:00Z")).await;
        sqlx::query("UPDATE playbook_standing_launches SET consecutive_failures = 2 WHERE id = $1")
            .bind(&scheduled.id)
            .execute(&pool)
            .await?;
        let before = store.get(&scheduled.id).await?.expect("row");

        let key = store
            .test_fire(
                &scheduled.id,
                &TestCursor::Stored,
                Some("finch"),
                None,
                ts("2026-08-23T12:20:00Z"),
            )
            .await?;
        let launched = launch_of(&pool, &key).await;
        assert_eq!(launched.origin, LaunchOrigin::Schedule);
        assert_eq!(launched.schedule.as_deref(), Some(scheduled.id.as_str()));
        assert!(!launched.advance_dedupe);
        assert_eq!(
            launched.params,
            serde_json::json!({
                "topic": "attention sinks",
                "since": "2026-08-23T00:00:00Z",
            })
        );
        let events: Vec<(Option<String>, Option<String>)> =
            sqlx::query_as("SELECT reason, actor FROM events WHERE key = $1 ORDER BY id")
                .bind(&key)
                .fetch_all(&pool)
                .await?;
        assert_eq!(
            events,
            [(
                Some(format!("schedule {} test-fired", scheduled.id)),
                Some("finch".to_string())
            )]
        );

        store
            .advance_cursor(&key, "run-1", &scan_result("2026-08-23T12:19:00Z"))
            .await?;
        assert_eq!(
            store.get(&scheduled.id).await?.expect("row"),
            before,
            "the schedule is untouched"
        );
        assert!(
            fire_due(&db, ts("2026-08-23T12:20:30Z"), 8, 5)
                .await?
                .is_empty(),
            "and still waits for its window"
        );
        Ok(())
    }

    /// A given value stands in for the stored cursor, and `none` launches as a first firing does:
    /// without the param, so the pack's own default stands. A disabled schedule test-fires too.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_test_firing_takes_a_given_cursor_or_none(pool: PgPool) -> Result<()> {
        let store = ScheduleStore::new(Db::new(pool.clone()));
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), Some("2026-08-23T00:00:00Z")).await;
        sqlx::query("UPDATE playbook_standing_launches SET enabled = FALSE WHERE id = $1")
            .bind(&scheduled.id)
            .execute(&pool)
            .await?;
        let now = ts("2026-08-23T12:20:00Z");

        let given = TestCursor::Value {
            value: "2026-01-01T00:00:00Z".to_string(),
        };
        let key = store
            .test_fire(&scheduled.id, &given, None, None, now)
            .await?;
        assert_eq!(
            launch_of(&pool, &key).await.params,
            serde_json::json!({"topic": "attention sinks", "since": "2026-01-01T00:00:00Z"})
        );

        let key = store
            .test_fire(&scheduled.id, &TestCursor::None, None, None, now)
            .await?;
        assert_eq!(launch_of(&pool, &key).await.params, params());

        let row = store.get(&scheduled.id).await?.expect("row");
        assert_eq!(row.cursor_value.as_deref(), Some("2026-08-23T00:00:00Z"));
        assert!(!row.enabled);
        Ok(())
    }

    /// A file cursor's test firing receives the stored body, the given one, or nothing at the
    /// path the schedule named, and the stored body is still what the next real firing gets.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_test_firing_of_a_file_cursor_delivers_what_it_was_given(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        let store = ScheduleStore::new(db.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &file_cursor(), Some("{\"seen\": [1]}")).await;
        let now = ts("2026-08-23T12:20:00Z");
        let path: crucible_contract::pack_tree::PackFilePath = "state/cursor.json".parse()?;

        let stored = store
            .test_fire(&scheduled.id, &TestCursor::Stored, None, None, now)
            .await?;
        assert_eq!(
            store.cursor_file(&stored).await?,
            Some((path.clone(), b"{\"seen\": [1]}".to_vec()))
        );

        let given = TestCursor::Value {
            value: "{\"seen\": []}".to_string(),
        };
        let given = store
            .test_fire(&scheduled.id, &given, None, None, now)
            .await?;
        assert_eq!(
            store.cursor_file(&given).await?,
            Some((path.clone(), b"{\"seen\": []}".to_vec()))
        );

        let none = store
            .test_fire(&scheduled.id, &TestCursor::None, None, None, now)
            .await?;
        assert_eq!(store.cursor_file(&none).await?, None);

        let real = fire_due(&db, ts("2026-08-23T12:20:30Z"), 8, 5).await?;
        assert_eq!(
            store.cursor_file(&real[0]).await?,
            Some((path, b"{\"seen\": [1]}".to_vec()))
        );
        Ok(())
    }

    /// A cursor the schedule cannot take is refused before anything launches, and the refusal
    /// costs the schedule nothing.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_test_firing_refuses_a_cursor_the_schedule_cannot_take(pool: PgPool) -> Result<()> {
        let store = ScheduleStore::new(Db::new(pool.clone()));
        register_row(&pool, "survey").await;
        let now = ts("2026-08-23T12:20:00Z");
        let value = |value: &str| TestCursor::Value {
            value: value.to_string(),
        };

        assert!(matches!(
            store
                .test_fire("no-such-schedule", &TestCursor::Stored, None, None, now)
                .await,
            Err(TestFireError::Missing(_))
        ));

        let plain = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T13:00:00Z")).await;
        for cursor in [value("x"), TestCursor::None] {
            assert!(matches!(
                store.test_fire(&plain.id, &cursor, None, None, now).await,
                Err(TestFireError::NoCursor(_))
            ));
        }
        store
            .test_fire(&plain.id, &TestCursor::Stored, None, None, now)
            .await?;

        let file = schedule_with_cursor(&pool, &file_cursor(), None).await;
        let oversize = value(&"x".repeat(CURSOR_FILE_MAX_BYTES + 1));
        assert!(matches!(
            store.test_fire(&file.id, &oversize, None, None, now).await,
            Err(TestFireError::TooLarge { bytes }) if bytes == CURSOR_FILE_MAX_BYTES + 1
        ));

        let field = schedule_with_cursor(&pool, &cursor(), None).await;
        sqlx::query(
            "UPDATE playbook_standing_launches SET adopted_params_schema = $2::jsonb WHERE id = $1",
        )
        .bind(&field.id)
        .bind(
            r#"{"type":"object","properties":{"topic":{"type":"string"},
                "since":{"type":"string","maxLength":4}}}"#,
        )
        .execute(&pool)
        .await?;
        let refused = store
            .test_fire(&field.id, &value("2026-01-01T00:00:00Z"), None, None, now)
            .await;
        assert!(
            matches!(
                &refused,
                Err(TestFireError::Refused(e)) if e.cause == standing::FailureCause::Overlay
            ),
            "{refused:?}"
        );

        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 1, "only the plain schedule's stored test firing");
        let row = store.get(&field.id).await?.expect("row");
        assert_eq!(row.consecutive_failures, 0);
        assert!(row.enabled);
        Ok(())
    }

    /// The row itself holds a test firing to never advancing: it cannot be flipped back.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_test_firing_cannot_be_made_to_advance(pool: PgPool) -> Result<()> {
        let store = ScheduleStore::new(Db::new(pool.clone()));
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &cursor(), None).await;
        let key = store
            .test_fire(
                &scheduled.id,
                &TestCursor::Stored,
                None,
                None,
                ts("2026-08-23T12:20:00Z"),
            )
            .await?;
        let flipped =
            sqlx::query("UPDATE playbook_launches SET advance_dedupe = TRUE WHERE key = $1")
                .bind(&key)
                .execute(&pool)
                .await;
        assert!(flipped.is_err(), "the check constraint refuses it");
        Ok(())
    }

    /// A schedule whose adopted pack is unconvertible refuses every firing naming the reason,
    /// launches nothing, and is auto-disabled at the threshold like any other failing firing.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_unconvertible_adopted_pack_fails_each_firing_until_disabled(
        pool: PgPool,
    ) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "* * * * *", Some("2026-08-23T12:00:00Z")).await;
        crate::testing::make_unconvertible(
            &pool,
            "playbook_standing_launches",
            &format!("id = '{}'", scheduled.id),
        )
        .await;

        for (attempt, now) in [
            (1, "2026-08-23T12:00:30Z"),
            (2, "2026-08-23T12:01:30Z"),
            (3, "2026-08-23T12:02:30Z"),
        ] {
            let fired = fire_due(&db, ts(now), 8, 3).await?;
            assert!(fired.is_empty(), "attempt {attempt}: {fired:?}");
            let row = ScheduleStore::new(Db::new(pool.clone()))
                .get(&scheduled.id)
                .await?
                .expect("row");
            assert_eq!(row.consecutive_failures, attempt);
            assert_eq!(row.enabled, attempt < 3, "attempt {attempt}");
        }

        let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
        assert_eq!(events.len(), 1, "{events:?}");
        let reason = events[0].2.clone().expect("reason");
        assert!(
            reason.starts_with("auto-disabled after 3 consecutive firing failures")
                && reason.contains(crate::testing::SYMLINK_REASON),
            "{reason}"
        );
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 0);
        Ok(())
    }

    /// A draft-head firing whose newest compiling version is unconvertible is refused naming the
    /// reason, launches nothing, and counts toward auto-disable.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_unconvertible_draft_head_fails_its_firing(pool: PgPool) -> Result<()> {
        let saved = crate::playbooks::drafts::create(
            &pool,
            "studio",
            "iterative pack",
            crate::playbooks::drafts::DraftSeed::Skeleton,
            Some("wren"),
            &crate::authz::model::Principal::platform(),
        )
        .await
        .expect("draft");
        let schema_digest = saved.schema_digest.clone().expect("the skeleton compiles");
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let schedule = ScheduleStore::new(Db::new(pool.clone()))
            .create(
                &NewSchedule {
                    standing: NewStanding {
                        playbook: "studio",
                        target: crate::launches::standing::StandingTarget::DraftHead,
                        eligible_draft_version: Some(saved.version),
                        params: &serde_json::json!({}),
                        schema_digest: &schema_digest,
                        bounds: &crate::model::LaunchBounds {
                            max_cost: 1.0,
                            max_time: max_time.clone(),
                            max_queue: None,
                        },
                        advance_dedupe: false,
                        enabled: true,
                        created_by: Some("wren"),
                        owner_principal: None,
                        owner_groups: None,
                        dispatch_target: None,
                        agent_provider: None,
                        agent_model: None,
                    },
                    cursor: None,
                    spec: &spec,
                },
                ts("2026-08-23T11:00:00Z"),
            )
            .await?;
        set_due(&pool, &schedule.id, Some("2026-08-23T12:00:00Z")).await;
        crate::testing::make_unconvertible(&pool, "playbook_draft_versions", "draft_id = 'studio'")
            .await;

        let db = Db::new(pool.clone());
        let fired = fire_due(&db, ts("2026-08-23T12:01:00Z"), 1, 1).await?;

        assert!(fired.is_empty(), "{fired:?}");
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&schedule.id)
            .await?
            .expect("row");
        assert_eq!(row.consecutive_failures, 1);
        assert!(
            !row.enabled,
            "a threshold of one disables on the first failure"
        );
        let events = events_for(&pool, &Trigger::Schedule.event_key(&schedule.id)).await;
        let reason = events
            .last()
            .and_then(|e| e.2.clone())
            .expect("the disable names the failure");
        assert!(reason.contains(crate::testing::SYMLINK_REASON), "{reason}");
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 0);
        Ok(())
    }

    /// A draft-head schedule follows the draft's head, so a save that adds a `[dispatch]` pin
    /// after the schedule was authorized must not fire it onto the target it was saved with: the
    /// firing is refused naming both, and a schedule saved onto the pin fires there.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_draft_head_firing_refuses_a_target_its_draft_now_pins_away_from(
        pool: PgPool,
    ) -> Result<()> {
        let saved = crate::playbooks::drafts::create(
            &pool,
            "studio",
            "iterative pack",
            crate::playbooks::drafts::DraftSeed::Skeleton,
            Some("wren"),
            &crate::authz::model::Principal::platform(),
        )
        .await
        .expect("draft");
        let schema_digest = saved.schema_digest.clone().expect("the skeleton compiles");
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let store = ScheduleStore::new(Db::new(pool.clone()));
        let params = serde_json::json!({});
        let bounds = crate::model::LaunchBounds {
            max_cost: 1.0,
            max_time,
            max_queue: None,
        };
        let saved_onto = |target: &'static str| NewSchedule {
            standing: NewStanding {
                playbook: "studio",
                target: crate::launches::standing::StandingTarget::DraftHead,
                eligible_draft_version: Some(saved.version),
                params: &params,
                schema_digest: &schema_digest,
                bounds: &bounds,
                advance_dedupe: false,
                enabled: true,
                created_by: Some("wren"),
                owner_principal: None,
                owner_groups: None,
                dispatch_target: Some(target),
                agent_provider: None,
                agent_model: None,
            },
            cursor: None,
            spec: &spec,
        };
        let stale = store
            .create(&saved_onto("hub"), ts("2026-08-23T11:00:00Z"))
            .await?;

        let files = std::collections::BTreeMap::from([
            (
                "crucible.toml".to_string(),
                format!(
                    "{}\n[dispatch]\ntarget = \"cluster-a\"\n",
                    crate::playbooks::drafts::SKELETON_MANIFEST
                ),
            ),
            (
                "workflow.star".to_string(),
                crate::playbooks::drafts::SKELETON_WORKFLOW.to_string(),
            ),
        ]);
        let pinned = crate::playbooks::drafts::save_version(&pool, "studio", files, None, None)
            .await
            .expect("save");
        assert!(pinned.schema_digest.is_some(), "{:?}", pinned.diagnostics);
        set_due(&pool, &stale.id, Some("2026-08-23T12:00:00Z")).await;

        let db = Db::new(pool.clone());
        let fired = fire_due(&db, ts("2026-08-23T12:01:00Z"), 1, 1).await?;
        assert!(fired.is_empty(), "{fired:?}");
        let row = store.get(&stale.id).await?.expect("row");
        assert_eq!(row.consecutive_failures, 1);
        let events = events_for(&pool, &Trigger::Schedule.event_key(&stale.id)).await;
        let reason = events
            .last()
            .and_then(|e| e.2.clone())
            .expect("the disable names the failure");
        assert!(reason.contains("saved to dispatch to hub"), "{reason}");
        assert!(
            reason.contains(&format!(
                "draft studio version {} pins [dispatch] target \"cluster-a\"",
                pinned.version
            )),
            "{reason}"
        );
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 0, "the refused firing minted nothing");

        let resaved = store
            .create(&saved_onto("cluster-a"), ts("2026-08-23T12:02:00Z"))
            .await?;
        set_due(&pool, &resaved.id, Some("2026-08-23T13:00:00Z")).await;
        let keys = fire_due(&db, ts("2026-08-23T13:01:00Z"), 1, 1).await?;
        let [key] = keys.as_slice() else {
            panic!("expected one firing, got {keys:?}");
        };
        let issue = crate::issues::store::get_issue(&pool, key)
            .await?
            .expect("the minted issue");
        assert_eq!(issue.dispatch_target.as_deref(), Some("cluster-a"));
        Ok(())
    }

    /// A firing that cannot launch leaves no half-written launch, counts against the schedule, and
    /// at the threshold takes it out of the rotation with the transition on the event log.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn consecutive_failures_auto_disable_the_schedule(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "* * * * *", Some("2026-08-23T12:00:00Z")).await;
        // A ceiling no launch can render: the failure lands after the claim, which is exactly the
        // window the claim's transaction has to cover.
        sqlx::query("UPDATE playbook_standing_launches SET max_time = 'forever' WHERE id = $1")
            .bind(&scheduled.id)
            .execute(&pool)
            .await?;

        for (attempt, now, waits_for) in [
            (1, "2026-08-23T12:00:30Z", "2026-08-23T12:01:00Z"),
            (2, "2026-08-23T12:01:30Z", "2026-08-23T12:02:00Z"),
        ] {
            let fired = fire_due(&db, ts(now), 8, 3).await?;
            assert!(fired.is_empty(), "attempt {attempt}: {fired:?}");
            let row = ScheduleStore::new(Db::new(pool.clone()))
                .get(&scheduled.id)
                .await?
                .expect("row");
            assert_eq!(row.consecutive_failures, attempt);
            assert!(row.enabled, "attempt {attempt} is below the threshold");
            assert_eq!(
                row.next_due_at.as_deref(),
                Some(waits_for),
                "it waits for its next window instead of retrying this tick"
            );
        }

        assert!(
            fire_due(&db, ts("2026-08-23T12:02:30Z"), 8, 3,)
                .await?
                .is_empty(),
            "the third failure is the threshold"
        );
        let row = ScheduleStore::new(Db::new(pool.clone()))
            .get(&scheduled.id)
            .await?
            .expect("row");
        assert_eq!(row.consecutive_failures, 3);
        assert!(!row.enabled, "auto-disabled");
        assert_eq!(row.next_due_at, None);

        let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            (events[0].0.as_str(), events[0].1.as_str()),
            ("enabled", "disabled")
        );
        let reason = events[0].2.clone().expect("reason");
        assert!(
            reason.starts_with("auto-disabled after 3 consecutive firing failures"),
            "{reason}"
        );
        let launched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(launched, 0, "no half-written launch");

        assert!(
            fire_due(&db, ts("2026-08-23T13:00:00Z"), 8, 3,)
                .await?
                .is_empty(),
            "a disabled schedule is never claimed again"
        );
        Ok(())
    }

    /// One firing that launches wipes the failure count: the threshold counts consecutive
    /// failures, not lifetime ones.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launch_resets_the_failure_count(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_due_at(&pool, "* * * * *", Some("2026-08-23T12:00:00Z")).await;
        sqlx::query("UPDATE playbook_standing_launches SET max_time = 'forever' WHERE id = $1")
            .bind(&scheduled.id)
            .execute(&pool)
            .await?;
        assert!(
            fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5,)
                .await?
                .is_empty()
        );
        assert_eq!(
            ScheduleStore::new(Db::new(pool.clone()))
                .get(&scheduled.id)
                .await?
                .expect("row")
                .consecutive_failures,
            1
        );

        sqlx::query("UPDATE playbook_standing_launches SET max_time = '30m' WHERE id = $1")
            .bind(&scheduled.id)
            .execute(&pool)
            .await?;
        assert_eq!(
            fire_due(&db, ts("2026-08-23T12:01:30Z"), 8, 5,)
                .await?
                .len(),
            1
        );
        assert_eq!(
            ScheduleStore::new(Db::new(pool.clone()))
                .get(&scheduled.id)
                .await?
                .expect("row")
                .consecutive_failures,
            0
        );
        Ok(())
    }

    /// One broken schedule does not starve the rest of the sweep.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_failing_schedule_does_not_block_the_others(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let broken = schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T11:00:00Z")).await;
        sqlx::query("UPDATE playbook_standing_launches SET max_time = 'forever' WHERE id = $1")
            .bind(&broken.id)
            .execute(&pool)
            .await?;
        schedule_due_at(&pool, "0 * * * *", Some("2026-08-23T12:00:00Z")).await;

        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        assert_eq!(fired.len(), 1, "the healthy one still fired: {fired:?}");
        assert_eq!(
            ScheduleStore::new(Db::new(pool.clone()))
                .get(&broken.id)
                .await?
                .expect("row")
                .consecutive_failures,
            1
        );
        Ok(())
    }

    /// The sweep is a discovery source: what it launches is enqueued, so an ordinary reconcile
    /// dispatches a scheduled run exactly like a manual one.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn the_sweep_enqueues_every_launch_it_fires(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        schedule_due_at(&pool, "0 * * * *", Some("2020-01-01T00:00:00Z")).await;
        schedule_due_at(&pool, "0 * * * *", Some("2020-01-02T00:00:00Z")).await;

        let queue = WorkQueue::new();
        standing::TriggerSweep::new(
            db.clone(),
            vec![Arc::new(ScheduleTrigger::new(db, None))],
            5,
            None,
        )
        .poll(queue.clone())
        .await?;

        let keys = queue.pending().urgent;
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(
            keys.iter().all(|k| k.starts_with("playbook:survey:")),
            "{keys:?}"
        );
        Ok(())
    }

    /// Repointing a schedule at another pack drops the cursor value even when the cursor spec is
    /// unchanged. The old pack's value is not the new pack's window, and an in-flight run of the
    /// old pack must not write one back either.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn repointing_the_playbook_drops_the_cursor_value(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        register_row(&pool, "digest").await;
        let cursor = cursor();
        let scheduled = schedule_with_cursor(&pool, &cursor, Some("2026-08-23T00:00:00Z")).await;
        assert_eq!(
            scheduled.cursor_value.as_deref(),
            Some("2026-08-23T00:00:00Z")
        );
        sqlx::query("UPDATE playbook_schedules SET cursor_updated_at = $2 WHERE id = $1")
            .bind(&scheduled.id)
            .bind("2026-08-23T12:00:00Z")
            .execute(&pool)
            .await?;
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let mut new = NewSchedule {
            standing: NewStanding {
                playbook: "survey",
                target: crate::launches::standing::StandingTarget::Adopted(
                    crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                ),
                eligible_draft_version: None,
                params: &params(),
                schema_digest: "sha256:schema",
                bounds: &crate::model::LaunchBounds {
                    max_cost: 3.5,
                    max_time: max_time.clone(),
                    max_queue: None,
                },
                advance_dedupe: true,
                enabled: true,
                created_by: Some("wren"),
                owner_principal: None,
                owner_groups: None,
                dispatch_target: None,
                agent_provider: None,
                agent_model: None,
            },
            cursor: Some(&cursor),
            spec: &spec,
        };
        let now = ts("2026-08-23T12:30:00Z");

        let same = ScheduleStore::new(Db::new(pool.clone()))
            .update(&scheduled.id, &new, now)
            .await?
            .expect("row");
        assert_eq!(
            same.cursor_value.as_deref(),
            Some("2026-08-23T00:00:00Z"),
            "an edit that changes neither the pack nor the cursor keeps the value"
        );
        assert!(same.cursor_updated_at.is_some());

        new.standing.playbook = "digest";
        let repointed = ScheduleStore::new(Db::new(pool.clone()))
            .update(&scheduled.id, &new, now)
            .await?
            .expect("row");
        assert_eq!(repointed.playbook, "digest");
        assert_eq!(repointed.cursor.as_ref(), Some(&cursor));
        assert_eq!(repointed.cursor_value, None, "another pack, another window");
        assert_eq!(repointed.cursor_updated_at, None);
        Ok(())
    }

    /// A disabled schedule stores no due window, and enabling one through an update computes the
    /// next window from now.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn enabling_and_disabling_moves_the_due_window(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        let max_time = MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let mut new = NewSchedule {
            standing: NewStanding {
                playbook: "survey",
                target: crate::launches::standing::StandingTarget::Adopted(
                    crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                ),
                eligible_draft_version: None,
                params: &params(),
                schema_digest: "sha256:schema",
                bounds: &crate::model::LaunchBounds {
                    max_cost: 3.5,
                    max_time: max_time.clone(),
                    max_queue: None,
                },
                advance_dedupe: true,
                enabled: false,
                created_by: Some("wren"),
                owner_principal: None,
                owner_groups: None,
                dispatch_target: None,
                agent_provider: None,
                agent_model: None,
            },
            cursor: None,
            spec: &spec,
        };
        let now = ts("2026-08-23T12:30:00Z");
        let stored = ScheduleStore::new(Db::new(pool.clone()))
            .create(&new, now)
            .await?;
        assert_eq!(stored.next_due_at, None, "a disabled schedule is not due");

        new.standing.enabled = true;
        let updated = ScheduleStore::new(Db::new(pool.clone()))
            .update(&stored.id, &new, now)
            .await?
            .expect("updated");
        assert_eq!(updated.next_due_at.as_deref(), Some("2026-08-23T13:00:00Z"));
        assert_eq!(updated.consecutive_failures, 0);

        let store = ScheduleStore::new(Db::new(pool.clone()));
        assert!(standing::delete(&pool, Trigger::Schedule, &stored.id).await?);
        assert!(!standing::delete(&pool, Trigger::Schedule, &stored.id).await?);
        assert!(store.get(&stored.id).await?.is_none());
        Ok(())
    }

    fn file_cursor() -> CursorSpec {
        CursorSpec::parse("rollup/STATE.json", None, Some("state/cursor.json")).expect("cursor")
    }

    /// A run-files bundle the way a run pod uploads it: one gzipped tar keyed
    /// `<task>/<declared path>`.
    fn run_files(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, *body)
                .expect("append");
        }
        let tar = builder.into_inner().expect("tar");
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, &tar).expect("gzip");
        enc.finish().expect("gzip")
    }

    async fn refire(db: &Db, pool: &PgPool, id: &str) -> Result<String> {
        sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
            .bind(id)
            .bind("2026-08-23T13:00:00Z")
            .execute(pool)
            .await?;
        let again = fire_due(db, ts("2026-08-23T13:00:30Z"), 8, 5).await?;
        Ok(again[0].clone())
    }

    /// A file cursor advances off the run's captured files, the event names the file by size and
    /// digest rather than printing it, and the next firing receives the body at the path the
    /// schedule named. A firing before any value landed receives nothing, so the
    /// pack's own file stands.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_finished_run_advances_a_file_cursor_and_the_next_firing_receives_it(
        pool: PgPool,
    ) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &file_cursor(), None).await;
        assert_eq!(scheduled.cursor.as_ref(), Some(&file_cursor()));
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        let launched =
            crate::launches::store::list_playbook_runs(&pool, &LaunchFilter::key(&fired[0]), 10)
                .await?;
        assert_eq!(
            launched[0].params.get("since"),
            None,
            "a file cursor overlays no param"
        );

        let store = ScheduleStore::new(db.clone());
        assert_eq!(store.cursor_file(&fired[0]).await?, None);

        let body = br#"{"seen": [{"pr": 12345, "head_sha": "ab12"}]}"#;
        crate::runs::blob_store::put_run_bundle(
            &crate::runs::blob_store::BlobStore::new(pool.clone()),
            "run-1",
            crucible_contract::ArtifactKind::RunFiles,
            run_files(&[("rollup/STATE.json", body), ("rollup/REPORT.md", b"# hi")]),
        )
        .await?;
        store
            .advance_cursor(&fired[0], "run-1", &serde_json::Map::new())
            .await?;
        let row = store.get(&scheduled.id).await?.expect("row");
        assert_eq!(
            row.cursor_value.as_deref(),
            Some(std::str::from_utf8(body)?)
        );
        assert!(row.cursor_updated_at.is_some());
        let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
        let (_, to, note) = events.last().expect("event");
        assert_eq!(to, "advanced");
        let note = note.as_deref().expect("note");
        assert!(note.contains("rollup/STATE.json"), "{note}");
        assert!(note.contains(&format!("{} bytes", body.len())), "{note}");
        assert!(note.contains("sha256:"), "{note}");
        assert!(note.contains("state/cursor.json"), "{note}");
        assert!(
            !note.contains("seen"),
            "the note describes the file, it does not print it: {note}"
        );

        let key = refire(&db, &pool, &scheduled.id).await?;
        assert_eq!(
            store.cursor_file(&key).await?,
            Some(("state/cursor.json".parse()?, body.to_vec()))
        );
        Ok(())
    }

    /// A run that captured no such file, one whose file is over the cap, and one whose file is
    /// not text all leave the stored value alone and say why.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_missing_oversize_or_binary_file_leaves_the_cursor_alone(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &file_cursor(), Some("{\"seen\": []}")).await;
        let store = ScheduleStore::new(db.clone());
        let mut fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        let huge = vec![b'x'; CURSOR_FILE_MAX_BYTES + 1];
        let cases: Vec<(&str, Option<Vec<u8>>, &str)> = vec![
            ("run-none", None, "not among the run's captured files"),
            (
                "run-other",
                Some(run_files(&[("rollup/REPORT.md", b"# hi")])),
                "not among the run's captured files",
            ),
            (
                "run-huge",
                Some(run_files(&[("rollup/STATE.json", &huge)])),
                "over the 262144 byte cursor cap",
            ),
            (
                "run-binary",
                Some(run_files(&[("rollup/STATE.json", &[0xff, 0xfe, 0x00])])),
                "not UTF-8 text",
            ),
        ];
        for (run_id, bundle, expected) in cases {
            if let Some(bundle) = bundle {
                crate::runs::blob_store::put_run_bundle(
                    &crate::runs::blob_store::BlobStore::new(pool.clone()),
                    run_id,
                    crucible_contract::ArtifactKind::RunFiles,
                    bundle,
                )
                .await?;
            }
            let key = fired.remove(0);
            store
                .advance_cursor(&key, run_id, &serde_json::Map::new())
                .await?;
            let row = store.get(&scheduled.id).await?.expect("row");
            assert_eq!(
                row.cursor_value.as_deref(),
                Some("{\"seen\": []}"),
                "{run_id}"
            );
            let events = events_for(&pool, &Trigger::Schedule.event_key(&scheduled.id)).await;
            let (_, to, note) = events.last().expect("event");
            assert_eq!(to, "unchanged", "{run_id}");
            let note = note.as_deref().expect("note");
            assert!(note.contains(expected), "{run_id}: {note}");
            fired.push(refire(&db, &pool, &scheduled.id).await?);
        }
        Ok(())
    }

    /// The cursor file is a scheduled firing's input. A launch of the same schedule that arrived
    /// any other way receives nothing, exactly as it is passed no cursor param.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn only_a_scheduled_firing_receives_the_cursor_file(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        schedule_with_cursor(&pool, &file_cursor(), Some("{\"seen\": []}")).await;
        let fired = fire_due(&db, ts("2026-08-23T12:00:30Z"), 8, 5).await?;
        sqlx::query("UPDATE playbook_launches SET origin = 'manual' WHERE key = $1")
            .bind(&fired[0])
            .execute(&pool)
            .await?;
        assert_eq!(ScheduleStore::new(db).cursor_file(&fired[0]).await?, None);
        Ok(())
    }

    /// Repointing a file cursor, to another file or to a param, drops the stored body the old one
    /// collected, the same rule a field cursor follows.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn repointing_a_file_cursor_drops_its_stored_body(pool: PgPool) -> Result<()> {
        register_row(&pool, "survey").await;
        let scheduled = schedule_with_cursor(&pool, &file_cursor(), Some("{\"seen\": []}")).await;
        let max_time = crate::model::MaxTime::parse("30m").expect("duration");
        let spec = CronSpec::parse("0 * * * *", "UTC").expect("expr");
        let store = ScheduleStore::new(Db::new(pool.clone()));
        let mut new = NewSchedule {
            standing: NewStanding {
                playbook: "survey",
                target: crate::launches::standing::StandingTarget::Adopted(
                    crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                ),
                eligible_draft_version: None,
                params: &params(),
                schema_digest: "sha256:schema",
                bounds: &crate::model::LaunchBounds {
                    max_cost: 3.5,
                    max_time: max_time.clone(),
                    max_queue: None,
                },
                advance_dedupe: true,
                enabled: true,
                created_by: Some("wren"),
                owner_principal: None,
                owner_groups: None,
                dispatch_target: None,
                agent_provider: None,
                agent_model: None,
            },
            cursor: Some(&file_cursor()),
            spec: &spec,
        };
        let same = store
            .update(&scheduled.id, &new, Timestamp::now())
            .await?
            .expect("row");
        assert_eq!(same.cursor_value.as_deref(), Some("{\"seen\": []}"));

        let moved =
            CursorSpec::parse("rollup/STATE.json", None, Some("elsewhere.json")).expect("cursor");
        new.cursor = Some(&moved);
        let repointed = store
            .update(&scheduled.id, &new, Timestamp::now())
            .await?
            .expect("row");
        assert_eq!(repointed.cursor.as_ref(), Some(&moved));
        assert_eq!(repointed.cursor_value, None);
        assert_eq!(repointed.cursor_updated_at, None);
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn next_due_is_the_earliest_window_of_an_enabled_unheld_schedule(
        pool: PgPool,
    ) -> Result<()> {
        use crate::launches::standing::LaunchTrigger;
        let db = Db::new(pool.clone());
        let trigger = ScheduleTrigger::unpoliced(db.clone());
        let at = |s: &str| Some(s.parse::<Timestamp>().expect("stamp"));
        register_row(&pool, "survey").await;
        assert_eq!(trigger.next_due(&db, &[]).await?, None);

        let parked = schedule_due_at(&pool, "0 * * * *", None).await;
        assert_eq!(
            trigger.next_due(&db, &[]).await?,
            None,
            "a schedule with no next window is not due"
        );
        let later = schedule_due_at(&pool, "0 * * * *", Some("2031-01-02T00:00:00Z")).await;
        let earlier = schedule_due_at(&pool, "0 * * * *", Some("2031-01-01T00:00:00Z")).await;
        assert_eq!(
            trigger.next_due(&db, &[]).await?,
            at("2031-01-01T00:00:00Z")
        );
        assert_eq!(
            trigger
                .next_due(&db, &[earlier.id.clone(), parked.id.clone()])
                .await?,
            at("2031-01-02T00:00:00Z"),
            "a held schedule is left out"
        );

        standing::set_enabled(&pool, Trigger::Schedule, &later.id, false).await?;
        assert_eq!(
            trigger
                .next_due(&db, std::slice::from_ref(&earlier.id))
                .await?,
            None,
            "a disabled standing launch is not due"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_held_schedule_is_left_out_of_the_sweep(pool: PgPool) -> Result<()> {
        let db = Db::new(pool.clone());
        register_row(&pool, "survey").await;
        let held = schedule_due_at(&pool, "0 * * * *", Some("2020-01-01T00:00:00Z")).await;
        let free = schedule_due_at(&pool, "0 * * * *", Some("2020-01-01T00:00:00Z")).await;

        let swept = standing::sweep(
            &db,
            &ScheduleTrigger::unpoliced(db.clone()),
            ScheduleTrigger::sweep_cfg(5),
            Timestamp::now(),
            None,
            std::slice::from_ref(&held.id),
        )
        .await?;
        assert_eq!(swept.claimed, 1);
        assert_eq!(swept.fired.len(), 1);
        let store = ScheduleStore::new(db.clone());
        assert_eq!(
            store.get(&held.id).await?.unwrap().next_due_at.as_deref(),
            Some("2020-01-01T00:00:00Z"),
            "the held schedule was not claimed"
        );
        assert_ne!(
            store.get(&free.id).await?.unwrap().next_due_at.as_deref(),
            Some("2020-01-01T00:00:00Z"),
            "the free schedule advanced"
        );
        Ok(())
    }
}
