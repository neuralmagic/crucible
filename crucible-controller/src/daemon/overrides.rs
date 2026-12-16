//! The override sink the daemon mounts under the API/UI, plus the worker-side apply step.
//!
//! An override does **not** race the reconcile worker: the API handler only builds an [`Override`]
//! and hands it here; [`QueueOverrideSink::submit`] stashes the intent by key and enqueues the key
//! through the same [`WorkQueue`] every source uses. When the single worker picks that key up, the
//! daemon's reconcile step first drains the pending override ([`apply_pending`]) and *then* runs the
//! normal [`crate::issues::reconcile::reconcile`] — so a human park/unpark/bump composes with claims
//! instead of racing them, and reconcile stays the only writer of `parked_by = human` stickiness.
//!
//! Stickiness itself is structural: a human park sets `parked_by = human`, and nothing in the
//! engine auto-unparks a human park (only the machine-park auto-unpark edge does, and it checks the
//! authority). A human *unpark* is always honoured — it's the operator explicitly taking it back.

use crate::client::Db;
use crate::daemon::queue::{
    BoxFuture, DueSource, IssueKey, Override, OverrideKind, Pass, WorkQueue,
};
use crate::event_log::Event;
use crate::model::{ParkedBy, Status};
use anyhow::{Context, Result, bail};
use sqlx::PgPool;
use std::sync::Arc;

/// The pending-override table: at most one intent per key (a later submit for the same key wins —
/// the human's latest instruction is the one that matters). Any replica may stash; only the
/// leader's worker takes.
#[derive(Clone)]
pub struct OverrideStore {
    pool: PgPool,
}

type PendingRow = (String, String, Option<String>, Option<String>);

fn pending_override(row: PendingRow) -> Result<Override> {
    let (key, kind, reason, actor) = row;
    let kind = match kind.as_str() {
        "park" => OverrideKind::Park,
        "cancel" => OverrideKind::Cancel,
        "unpark" => OverrideKind::Unpark,
        other => bail!("the pending override for {key} has unknown kind {other:?}"),
    };
    Ok(Override {
        key: IssueKey(key),
        kind,
        reason,
        actor,
    })
}

impl OverrideStore {
    pub fn new(pool: PgPool) -> Self {
        OverrideStore { pool }
    }

    pub(crate) async fn stash(&self, ov: Override) -> Result<()> {
        let kind = match &ov.kind {
            OverrideKind::Park => "park",
            OverrideKind::Cancel => "cancel",
            OverrideKind::Unpark => "unpark",
        };
        sqlx::query(
            "INSERT INTO pending_overrides (key, kind, reason, actor, submitted_at) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (key) DO UPDATE SET kind = EXCLUDED.kind, reason = EXCLUDED.reason, \
             actor = EXCLUDED.actor, submitted_at = EXCLUDED.submitted_at",
        )
        .bind(&ov.key.0)
        .bind(kind)
        .bind(&ov.reason)
        .bind(&ov.actor)
        .bind(crate::clock::now_rfc3339())
        .execute(&self.pool)
        .await
        .with_context(|| format!("stashing the {kind} override for {}", ov.key.0))?;
        Ok(())
    }

    async fn take(&self, key: &str) -> Result<Option<Override>> {
        let row: Option<PendingRow> = sqlx::query_as(
            "DELETE FROM pending_overrides WHERE key = $1 \
             RETURNING key, kind, reason, actor",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("taking the pending override for {key}"))?;
        row.map(pending_override).transpose()
    }
}

/// Where the API/UI hands an [`Override`] off: stash the intent durably, enqueue the key. Reconcile
/// is the only writer of `parked_by = human` stickiness; the sink writes only the pending table.
#[derive(Clone)]
pub struct QueueOverrideSink {
    store: Arc<OverrideStore>,
    queue: WorkQueue,
}

impl QueueOverrideSink {
    pub fn new(store: Arc<OverrideStore>, queue: WorkQueue) -> Self {
        QueueOverrideSink { store, queue }
    }

    pub async fn submit(&self, ov: Override) -> Result<()> {
        let key = ov.key.clone();
        self.store.stash(ov).await?;
        self.queue.enqueue_urgent(key);
        Ok(())
    }
}

/// Feeds the leader's queue the keys a standby stashed an override for: the standby's own queue
/// has no worker.
pub struct PendingOverrides {
    pool: PgPool,
}

impl PendingOverrides {
    pub fn new(pool: PgPool) -> Self {
        PendingOverrides { pool }
    }
}

impl DueSource for PendingOverrides {
    fn next_due(&self, held: Vec<String>) -> BoxFuture<Result<Option<jiff::Timestamp>>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let earliest: Option<String> = sqlx::query_scalar(
                "SELECT MIN(submitted_at) FROM pending_overrides WHERE key <> ALL($1)",
            )
            .bind(&held)
            .fetch_one(&pool)
            .await
            .context("the oldest pending override")?;
            crate::launches::standing::due_at(earliest)
        })
    }

    fn pass(&self, queue: WorkQueue, held: Vec<String>) -> BoxFuture<Result<Pass>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let keys: Vec<String> = sqlx::query_scalar(
                "SELECT key FROM pending_overrides WHERE key <> ALL($1) ORDER BY submitted_at",
            )
            .bind(&held)
            .fetch_all(&pool)
            .await
            .context("pending override keys")?;
            for key in &keys {
                queue.enqueue_urgent(IssueKey(key.clone()));
            }
            Ok(Pass {
                claimed: 0,
                held: keys,
            })
        })
    }
}

/// Drain and apply any pending override for `key` before reconcile runs (called by the daemon's
/// reconcile step). A no-op when nothing is pending, so it's cheap on every dequeue. With
/// `records_dispatchers`, an override that dispatches records its actor as who the dispatch acts
/// for. Returns the override it applied.
pub async fn apply_pending(
    db: &Db,
    store: &OverrideStore,
    key: &str,
    records_dispatchers: bool,
) -> Result<Option<Override>> {
    let Some(ov) = store.take(key).await? else {
        return Ok(None);
    };
    apply(db, key, &ov, records_dispatchers).await?;
    Ok(Some(ov))
}

async fn apply(db: &Db, key: &str, ov: &Override, records_dispatchers: bool) -> Result<()> {
    let actor = ov.actor.as_deref();
    let requester = actor.filter(|_| records_dispatchers);
    match ov.kind {
        OverrideKind::Park => apply_park(db, key, ov.reason.as_deref(), actor).await,
        OverrideKind::Cancel => {
            let reason = ov
                .reason
                .clone()
                .unwrap_or_else(|| format!("cancelled by {}", actor.unwrap_or("an operator")));
            apply_park(db, key, Some(&reason), actor).await
        }
        OverrideKind::Unpark => {
            let unparked = crate::issues::transitions::unpark(
                db.pool(),
                db.events(),
                key,
                ov.reason.as_deref(),
                actor,
            )
            .await?;
            if unparked && let Some(requester) = requester {
                request_dispatch(db.pool(), key, requester).await?;
            }
            Ok(())
        }
    }
}

/// Record `actor` as who `key`'s next dispatch acts for, warning when the name is not a login and
/// the dispatch falls back to the run's owner.
async fn request_dispatch(ex: impl sqlx::PgExecutor<'_>, key: &str, actor: &str) -> Result<()> {
    if !crate::issues::store::request_dispatch(ex, key, actor).await? {
        tracing::warn!(
            issue_key = key,
            actor,
            "the override's actor is not a login; its dispatch acts for the run's owner"
        );
    }
    Ok(())
}

/// A human park: force `status → parked` with `parked_by = human` from
/// whatever the row is now, logging the transition. Untracked key → nothing to park.
async fn apply_park(db: &Db, key: &str, reason: Option<&str>, actor: Option<&str>) -> Result<()> {
    let Some(issue) = crate::issues::store::get_issue(db.pool(), key).await? else {
        return Ok(());
    };
    if issue.status == Status::Parked && issue.parked_by == Some(ParkedBy::Human) {
        return Ok(()); // already a human park — nothing to change, no duplicate event
    }
    let reason = reason.unwrap_or("parked by human override");
    let now = crate::clock::now_rfc3339();
    let mut tx = db.pool().begin().await?;
    crate::issues::store::park_issue(&mut *tx, key, reason, ParkedBy::Human, &now).await?;
    let purged = crate::runs::work_pods::purge_queued_work_pods(&mut *tx, key).await?;
    let ev = Event::now(
        key,
        issue.status.as_str(),
        Status::Parked.as_str(),
        Some(reason),
        None,
    )
    .by(actor);
    crate::event_log::insert(&mut *tx, &ev).await?;
    tx.commit().await?;
    db.events().publish(&ev);
    if purged > 0 {
        tracing::debug!(issue_key = %key, purged, "park deleted queued work pods");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::queue::IssueKey;
    use crate::issues::model::NewIssue;
    use crate::model::ParkReason;
    use sqlx::PgPool;

    fn db_with(pool: PgPool) -> (Db, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        (Db::new(pool), dir)
    }

    fn issue(key: &str) -> NewIssue {
        NewIssue {
            key: key.to_string(),
            repo: "owner/repo".to_string(),
            priority: 0,
            evidence_url: None,
            title: None,
            author: None,
            body: None,
            labels: Vec::new(),
            upstream_updated_at: None,
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_override_submitted_on_a_standby_is_applied_by_the_leader(
        pool: PgPool,
    ) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        let standby_queue = WorkQueue::new();
        let standby = QueueOverrideSink::new(
            Arc::new(OverrideStore::new(db.pool().clone())),
            standby_queue.clone(),
        );
        standby
            .submit(Override {
                key: IssueKey("owner/repo#1".into()),
                kind: OverrideKind::Cancel,
                reason: Some("cancelled by wren".into()),
                actor: Some("wren".into()),
            })
            .await?;
        assert_eq!(
            standby_queue.pending().urgent,
            vec!["owner/repo#1".to_string()]
        );

        let leader_queue = WorkQueue::new();
        let source = PendingOverrides::new(db.pool().clone());
        assert!(source.next_due(vec![]).await?.is_some());
        let pass = source.pass(leader_queue.clone(), vec![]).await?;
        assert_eq!(pass.held, vec!["owner/repo#1".to_string()]);
        assert_eq!(
            leader_queue.pending().urgent,
            vec!["owner/repo#1".to_string()]
        );

        let leader_store = OverrideStore::new(db.pool().clone());
        let applied = apply_pending(&db, &leader_store, "owner/repo#1", false)
            .await?
            .expect("the standby's cancel is pending");
        assert_eq!(applied.kind, OverrideKind::Cancel);
        let got = crate::issues::store::get_issue(db.pool(), "owner/repo#1")
            .await?
            .expect("issue");
        assert_eq!(got.status, Status::Parked);
        assert_eq!(got.parked_reason.as_deref(), Some("cancelled by wren"));
        assert!(
            source.next_due(vec![]).await?.is_none(),
            "applying consumes it"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_pending_override_round_trips_every_kind_and_the_latest_submit_wins(
        pool: PgPool,
    ) -> Result<()> {
        let (db, _d) = db_with(pool);
        let store = OverrideStore::new(db.pool().clone());
        let kinds = [
            OverrideKind::Park,
            OverrideKind::Cancel,
            OverrideKind::Unpark,
        ];
        for kind in kinds {
            let ov = Override {
                key: IssueKey("owner/repo#1".into()),
                kind,
                reason: Some("why".into()),
                actor: Some("wren".into()),
            };
            store.stash(ov.clone()).await?;
            assert_eq!(store.take("owner/repo#1").await?, Some(ov));
        }

        let park = |reason: &str| Override {
            key: IssueKey("owner/repo#1".into()),
            kind: OverrideKind::Park,
            reason: Some(reason.into()),
            actor: None,
        };
        store.stash(park("first")).await?;
        store.stash(park("second")).await?;
        assert_eq!(store.take("owner/repo#1").await?, Some(park("second")));
        assert_eq!(store.take("owner/repo#1").await?, None);
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn park_override_sets_human_authority_and_logs(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        let store = OverrideStore::new(db.pool().clone());
        store
            .stash(Override {
                key: IssueKey("owner/repo#1".into()),
                kind: OverrideKind::Park,
                reason: Some("don't touch this".into()),
                actor: None,
            })
            .await?;

        apply_pending(&db, &store, "owner/repo#1", false).await?;

        let got = crate::issues::store::get_issue(db.pool(), "owner/repo#1")
            .await?
            .expect("issue");
        assert_eq!(got.status, Status::Parked);
        assert_eq!(got.parked_by, Some(ParkedBy::Human));
        assert_eq!(got.parked_reason.as_deref(), Some("don't touch this"));
        let events = crate::event_log::export_string(db.pool()).await?;
        assert_eq!(events.lines().count(), 1, "one park event logged");
        // Draining is one-shot: a second apply finds nothing pending.
        apply_pending(&db, &store, "owner/repo#1", false).await?;
        assert_eq!(
            crate::event_log::export_string(db.pool())
                .await?
                .lines()
                .count(),
            1
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn park_override_attributes_the_event_to_the_actor(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        let store = OverrideStore::new(db.pool().clone());
        store
            .stash(Override {
                key: IssueKey("owner/repo#1".into()),
                kind: OverrideKind::Park,
                reason: Some("not worth a run".into()),
                actor: Some("wren".into()),
            })
            .await?;

        apply_pending(&db, &store, "owner/repo#1", false).await?;

        let events = db.events().read_for_key("owner/repo#1").await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor.as_deref(), Some("wren"));
        Ok(())
    }

    async fn requested_by(db: &Db, key: &str) -> Option<String> {
        sqlx::query_scalar("SELECT dispatch_requested_by FROM issues WHERE key = $1")
            .bind(key)
            .fetch_one(db.pool())
            .await
            .expect("issue row")
    }

    /// An override that takes effect records its actor as who the next run is dispatched for;
    /// one that changes nothing records nobody.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_applied_override_records_who_asked_for_the_dispatch(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        let store = OverrideStore::new(db.pool().clone());
        let unpark = |actor: &str| Override {
            key: IssueKey("owner/repo#1".into()),
            kind: OverrideKind::Unpark,
            reason: None,
            actor: Some(actor.into()),
        };
        store.stash(unpark("mallory")).await?;
        apply_pending(&db, &store, "owner/repo#1", true).await?;
        assert_eq!(
            requested_by(&db, "owner/repo#1").await,
            None,
            "unparking an issue that is not parked dispatches nothing"
        );

        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "sticky",
            ParkedBy::Human,
        )
        .await?;
        store.stash(unpark(" Bob ")).await?;
        apply_pending(&db, &store, "owner/repo#1", true).await?;
        assert_eq!(
            requested_by(&db, "owner/repo#1").await.as_deref(),
            Some("user:bob")
        );

        store
            .stash(Override {
                key: IssueKey("owner/repo#1".into()),
                kind: OverrideKind::Park,
                reason: Some("hold".into()),
                actor: Some("carol".into()),
            })
            .await?;
        apply_pending(&db, &store, "owner/repo#1", true).await?;
        assert_eq!(
            requested_by(&db, "owner/repo#1").await.as_deref(),
            Some("user:bob"),
            "a park causes no dispatch, so it records nobody"
        );

        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "again",
            ParkedBy::Human,
        )
        .await?;
        store
            .stash(unpark("system:serviceaccount:ops:release-bot"))
            .await?;
        apply_pending(&db, &store, "owner/repo#1", true).await?;
        assert_eq!(
            requested_by(&db, "owner/repo#1").await,
            None,
            "a name that is not a login clears the earlier request, so the dispatch acts for the \
             owner rather than for bob"
        );
        Ok(())
    }

    /// Without the agent token issuer no override records a dispatcher.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn without_the_issuer_an_override_records_nobody(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "sticky",
            ParkedBy::Human,
        )
        .await?;
        let store = OverrideStore::new(db.pool().clone());
        store
            .stash(Override {
                key: IssueKey("owner/repo#1".into()),
                kind: OverrideKind::Unpark,
                reason: None,
                actor: Some("bob".into()),
            })
            .await?;
        apply_pending(&db, &store, "owner/repo#1", false).await?;
        assert_eq!(requested_by(&db, "owner/repo#1").await, None);
        Ok(())
    }

    /// Insert a run of `key` attributed to `owner` and stamp its dispatcher, as a launch does.
    async fn stamped_run(db: &Db, key: &str, run_id: &str, owner: &str) -> Result<Option<String>> {
        crate::runs::store::insert_run(
            db.pool(),
            &crate::NewRun {
                run_id: run_id.into(),
                scope: None,
                issue: Some(key.into()),
                identity_digest: None,
                status: "running".into(),
                pod: None,
                session_uri: None,
                best_score: None,
                cost_usd: None,
            },
        )
        .await?;
        sqlx::query("UPDATE runs SET attributed_to = $2 WHERE run_id = $1")
            .bind(run_id)
            .bind(owner)
            .execute(db.pool())
            .await?;
        crate::runs::store::stamp_dispatcher(db.pool(), run_id).await?;
        Ok(
            sqlx::query_scalar("SELECT dispatched_by FROM runs WHERE run_id = $1")
                .bind(run_id)
                .fetch_one(db.pool())
                .await?,
        )
    }

    /// A request applies to exactly the dispatch it asked for: the run it gets acts for the
    /// requester and consumes it, and the next run (a schedule firing, an auto-dispatch) acts
    /// for its owner again.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_dispatch_request_is_consumed_by_the_run_it_gets(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        assert_eq!(
            stamped_run(&db, "owner/repo#1", "run-1", "user:owner")
                .await?
                .as_deref(),
            Some("user:owner"),
            "with nobody asking, a run acts for its owner"
        );
        crate::issues::store::request_dispatch(db.pool(), "owner/repo#1", "Bob").await?;
        assert_eq!(
            stamped_run(&db, "owner/repo#1", "run-2", "user:owner")
                .await?
                .as_deref(),
            Some("user:bob")
        );
        assert_eq!(
            requested_by(&db, "owner/repo#1").await,
            None,
            "the stamp consumed the request"
        );
        assert_eq!(
            stamped_run(&db, "owner/repo#1", "run-3", "user:owner")
                .await?
                .as_deref(),
            Some("user:owner"),
            "a later schedule-fired run acts for the owner, not for bob"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn unpark_override_returns_a_human_park_to_new(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "sticky",
            ParkedBy::Human,
        )
        .await?;

        let store = OverrideStore::new(db.pool().clone());
        store
            .stash(Override {
                key: IssueKey("owner/repo#1".into()),
                kind: OverrideKind::Unpark,
                reason: Some("operator revived it".into()),
                actor: None,
            })
            .await?;
        apply_pending(&db, &store, "owner/repo#1", false).await?;

        let got = crate::issues::store::get_issue(db.pool(), "owner/repo#1")
            .await?
            .expect("issue");
        assert_eq!(got.status, Status::New);
        assert!(got.parked_by.is_none());
        assert!(got.parked_reason.is_none());
        Ok(())
    }

    /// Park/unpark round-trips the issue's pipeline position: a dispatch-failure park from
    /// `awaiting-approval` must not demote the issue to `new` on unpark (live failure: an approved
    /// pack was orphaned because unpark hard-coded `new`). The event line reports the real
    /// transition.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn unpark_restores_the_pre_park_status(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        crate::issues::store::claim_issue(
            db.pool(),
            "owner/repo#1",
            Status::New,
            Status::AwaitingApproval,
        )
        .await?;
        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "dispatching the loop run",
            ParkedBy::Machine,
        )
        .await?;
        // A re-park while already parked must not overwrite the original stamp.
        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "parked again",
            ParkedBy::Machine,
        )
        .await?;

        assert!(
            crate::issues::transitions::unpark(
                db.pool(),
                db.events(),
                "owner/repo#1",
                Some("retry dispatch"),
                None
            )
            .await?
        );
        let got = crate::issues::store::get_issue(db.pool(), "owner/repo#1")
            .await?
            .expect("issue");
        assert_eq!(
            got.status,
            Status::AwaitingApproval,
            "unpark restores the pre-park status"
        );
        let events = db.events().read_for_key("owner/repo#1").await?;
        let last = events.last().expect("unpark event");
        assert_eq!(last.from, "parked");
        assert_eq!(
            last.to, "awaiting-approval",
            "the event reports the real transition"
        );
        Ok(())
    }

    /// The CAS park verb stamps the pre-park status too, and a legacy row (parked before the
    /// column existed, stamp NULL) still unparks to `new`.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn claim_park_stamps_and_legacy_null_falls_back_to_new(pool: PgPool) -> Result<()> {
        let (db, _d) = db_with(pool);
        crate::issues::store::upsert_issue(db.pool(), &issue("owner/repo#1")).await?;
        crate::issues::store::claim_issue(db.pool(), "owner/repo#1", Status::New, Status::Scoped)
            .await?;
        assert!(
            crate::issues::transitions::park(
                db.pool(),
                db.events(),
                "owner/repo#1",
                Status::Scoped,
                &ParkReason::Legacy("proposal died".to_string()),
                ParkedBy::Machine
            )
            .await?
        );
        assert!(
            crate::issues::transitions::unpark(db.pool(), db.events(), "owner/repo#1", None, None)
                .await?
        );
        assert_eq!(
            crate::issues::store::get_issue(db.pool(), "owner/repo#1")
                .await?
                .expect("issue")
                .status,
            Status::Scoped,
            "the CAS park verb round-trips too"
        );

        // Legacy shape: force the stamp NULL under an active park, as pre-migration rows have.
        crate::issues::transitions::park_and_purge(
            db.pool(),
            "owner/repo#1",
            "old park",
            ParkedBy::Machine,
        )
        .await?;
        sqlx::query("UPDATE issues SET pre_park_status = NULL WHERE key = 'owner/repo#1'")
            .execute(db.pool())
            .await?;
        assert!(
            crate::issues::transitions::unpark(db.pool(), db.events(), "owner/repo#1", None, None)
                .await?
        );
        assert_eq!(
            crate::issues::store::get_issue(db.pool(), "owner/repo#1")
                .await?
                .expect("issue")
                .status,
            Status::New,
            "a legacy NULL stamp falls back to new"
        );
        Ok(())
    }
}
