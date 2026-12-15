//! Time a run spends waiting for Kueue to admit its workloads. A sweep reads the Workloads'
//! conditions and adds the wait each run newly covered to its ledger, so the run's `max_time`
//! clocks leave it out and its `max_queue` bounds it.

use crate::model::MaxQueue;
use crate::runs::workpod::{PodDispatcher, WorkPodState};
use anyhow::{Context, Result};
use crucible_kueue::queue::{Wait, covered};
use jiff::Timestamp;
use sqlx::{PgExecutor, Row};
use std::collections::BTreeMap;
use std::time::Duration;

/// How far past its last count a run still waiting is taken to keep waiting. A sweep that stops
/// reading the cluster must not stop the run's clocks for good.
const WAITING_COUNTS_FOR: Duration = Duration::from_secs(15 * 60);

/// A run's time queued for admission, and whether a workload of it still waited when counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Queued {
    pub secs: u64,
    pub waiting: bool,
}

impl Queued {
    pub fn duration(self) -> Duration {
        Duration::from_secs(self.secs)
    }

    /// What the run's clocks fixed at dispatch extend by: its time queued, never more than its
    /// `max_queue`.
    pub fn extension(self, max_queue: Option<&MaxQueue>) -> Duration {
        let secs = max_queue.map_or(self.secs, |limit| self.secs.min(limit.secs()));
        Duration::from_secs(secs)
    }

    /// Whether the run has waited longer than its `max_queue`. Unset never is.
    pub fn exceeds(self, max_queue: Option<&MaxQueue>) -> bool {
        max_queue.is_some_and(|limit| self.secs > limit.secs())
    }
}

/// The run's time queued as last counted.
pub async fn counted(ex: impl PgExecutor<'_>, run_id: &str) -> Result<Queued> {
    Ok(recorded(ex, run_id).await?.unwrap_or_default())
}

/// The run's time queued as last counted; None when nothing of it has been.
pub async fn recorded(ex: impl PgExecutor<'_>, run_id: &str) -> Result<Option<Queued>> {
    Ok(row(ex, run_id).await?.map(|(q, _)| q))
}

/// The run's time queued as of `now`: a run still waiting when last counted is taken to have
/// waited since, for at most [`WAITING_COUNTS_FOR`]. None when nothing of it has been counted.
pub async fn as_of(
    ex: impl PgExecutor<'_>,
    run_id: &str,
    now: Timestamp,
) -> Result<Option<Queued>> {
    let Some((queued, until)) = row(ex, run_id).await? else {
        return Ok(None);
    };
    if !queued.waiting {
        return Ok(Some(queued));
    }
    let since = u64::try_from(now.duration_since(until).as_secs()).unwrap_or(0);
    Ok(Some(Queued {
        secs: queued.secs + since.min(WAITING_COUNTS_FOR.as_secs()),
        waiting: true,
    }))
}

async fn row(ex: impl PgExecutor<'_>, run_id: &str) -> Result<Option<(Queued, Timestamp)>> {
    let row =
        sqlx::query("SELECT queued_secs, counted_until, waiting FROM run_queue WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(ex)
            .await
            .context("reading the run's time queued")?;
    row.map(|r| {
        let secs: i64 = r.try_get("queued_secs")?;
        let until: String = r.try_get("counted_until")?;
        Ok((
            Queued {
                secs: u64::try_from(secs).unwrap_or(0),
                waiting: r.try_get("waiting")?,
            },
            until
                .parse()
                .context("parsing the run queue's counted_until")?,
        ))
    })
    .transpose()
}

/// Add to the running run in `pod` the wall time its `waits` covered since it was last counted,
/// up to `now`.
pub(crate) async fn count(
    pool: &sqlx::PgPool,
    pod: &str,
    waits: &[Wait],
    now: Timestamp,
) -> Result<()> {
    let now = Timestamp::from_second(now.as_second()).context("truncating the count's instant")?;
    let mut tx = pool.begin().await?;
    let Some(run) = sqlx::query(
        "SELECT r.run_id, q.queued_secs, q.counted_until FROM runs r \
         LEFT JOIN run_queue q ON q.run_id = r.run_id \
         WHERE r.pod = $1 AND r.status = 'running' FOR UPDATE OF r",
    )
    .bind(pod)
    .fetch_optional(&mut *tx)
    .await
    .context("reading the run in the pod")?
    else {
        return Ok(());
    };
    let run_id: String = run.try_get("run_id")?;
    let secs: Option<i64> = run.try_get("queued_secs")?;
    let since = match run.try_get::<Option<String>, _>("counted_until")? {
        Some(at) => at
            .parse()
            .context("parsing the run queue's counted_until")?,
        None => Timestamp::UNIX_EPOCH,
    };
    if now <= since {
        return Ok(());
    }
    let added = covered(waits, since, now).as_secs();
    sqlx::query(
        "INSERT INTO run_queue (run_id, queued_secs, counted_until, waiting) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (run_id) DO UPDATE SET queued_secs = EXCLUDED.queued_secs, \
         counted_until = EXCLUDED.counted_until, waiting = EXCLUDED.waiting",
    )
    .bind(&run_id)
    .bind(secs.unwrap_or(0) + added)
    .bind(crate::clock::stamp(now))
    .bind(waits.iter().any(|w| w.until.is_none()))
    .execute(&mut *tx)
    .await
    .context("recording the run's time queued")?;
    tx.commit().await?;
    Ok(())
}

/// Count every running run's time queued from the Workloads in the deploy profile's Kueue
/// namespaces. A namespace that cannot be read skips the whole count, so no run's wait there is
/// passed over.
pub(crate) async fn sweep(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    targets: &[(String, String)],
) -> Result<()> {
    let mut waits: BTreeMap<String, Vec<Wait>> = BTreeMap::new();
    for (cluster, namespace) in targets {
        if !dispatcher.reaches(cluster) {
            continue;
        }
        for (pod, found) in dispatcher
            .kueue_run_waits(cluster, namespace)
            .await
            .with_context(|| format!("reading run workloads' waits in {cluster}/{namespace}"))?
        {
            waits.entry(pod).or_default().extend(found);
        }
    }
    let now = Timestamp::now();
    let running =
        crate::runs::work_pods::work_pods_in_states(db.pool(), &[WorkPodState::Running]).await?;
    for pod in running {
        let found = waits.get(&pod.pod_name).map_or(&[][..], Vec::as_slice);
        count(db.pool(), &pod.pod_name, found, now).await?;
    }
    Ok(())
}

/// The discovery-tick source that keeps running runs' time queued counted.
pub(crate) struct QueueSweep {
    db: crate::client::Db,
    cfg: crate::config::ControllerCfg,
}

impl QueueSweep {
    pub(crate) fn new(db: crate::client::Db, cfg: crate::config::ControllerCfg) -> Self {
        Self { db, cfg }
    }
}

impl crate::daemon::queue::DiscoverySource for QueueSweep {
    fn poll(
        &self,
        _queue: crate::daemon::queue::WorkQueue,
    ) -> crate::daemon::queue::BoxFuture<Result<()>> {
        let db = self.db.clone();
        let cfg = self.cfg.clone();
        Box::pin(async move {
            let Some(profile) = cfg.profile().await? else {
                return Ok(());
            };
            let targets = crate::runs::workpod::environments::kueue_targets(&profile);
            if let Err(e) = sweep(&db, cfg.runtime.dispatcher.as_ref(), &targets).await {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "counting runs' time queued failed"
                );
            }
            if let Err(e) = crate::runs::workpod::gateway::renew(
                &db,
                &cfg,
                cfg.runtime.dispatcher.as_ref(),
                jiff::Timestamp::now(),
            )
            .await
            {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "renewing runs' gateway certificates failed"
                );
            }
            Ok(())
        })
    }
}

/// The run-facing route: the run's own pod token reads its time queued, which its engine leaves
/// out of its wall-clock ceiling.
pub(crate) fn run_routes(db: crate::Db) -> axum::Router {
    axum::Router::new()
        .route("/api/runs/{run_id}/queue", axum::routing::get(get_queue))
        .layer(axum::middleware::from_fn_with_state(
            db.clone(),
            crate::decisions::require_run_token,
        ))
        .with_state(db)
}

async fn get_queue(
    axum::Extension(grant): axum::Extension<crate::runs::pod_token::Grant>,
    axum::extract::State(db): axum::extract::State<crate::Db>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !grant.may_write_run(&run_id) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(crate::api::state::ErrorBody::new(
                "this pod token reads only its own run's time queued",
            )),
        )
            .into_response();
    }
    match as_of(db.pool(), &run_id, Timestamp::now()).await {
        Ok(queued) => {
            let queued = queued.unwrap_or_default();
            axum::Json(crucible_contract::queue::RunQueue {
                queued_secs: queued.secs as f64,
                waiting: queued.waiting,
            })
            .into_response()
        }
        Err(e) => crate::api::state::ApiError::from(e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use crate::model::MaxQueue;
    use crate::runs::queue::{Queued, as_of, count, counted};
    use crucible_kueue::queue::Wait;
    use jiff::{SignedDuration, Timestamp};
    use sqlx::PgPool;

    fn at(minute: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_mins(minute)
    }

    async fn running(pool: &PgPool, run_id: &str, pod: &str) {
        sqlx::query("INSERT INTO runs (run_id, status, pod) VALUES ($1, 'running', $2)")
            .bind(run_id)
            .bind(pod)
            .execute(pool)
            .await
            .unwrap();
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn overlapping_waits_count_once_across_counts(pool: PgPool) {
        running(&pool, "run-1", "pod-1").await;
        let first = [
            Wait {
                from: at(0),
                until: Some(at(30)),
            },
            Wait {
                from: at(10),
                until: None,
            },
        ];
        count(&pool, "pod-1", &first, at(40)).await.unwrap();
        assert_eq!(
            counted(&pool, "run-1").await.unwrap(),
            Queued {
                secs: 40 * 60,
                waiting: true
            }
        );
        let later = [
            Wait {
                from: at(0),
                until: Some(at(30)),
            },
            Wait {
                from: at(10),
                until: Some(at(50)),
            },
        ];
        count(&pool, "pod-1", &later, at(70)).await.unwrap();
        assert_eq!(
            counted(&pool, "run-1").await.unwrap(),
            Queued {
                secs: 50 * 60,
                waiting: false
            },
            "only the wait after the last count is added"
        );
        assert_eq!(
            as_of(&pool, "run-1", at(90)).await.unwrap().unwrap().secs,
            50 * 60
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_run_still_waiting_keeps_counting_for_a_bounded_time(pool: PgPool) {
        running(&pool, "run-1", "pod-1").await;
        count(
            &pool,
            "pod-1",
            &[Wait {
                from: at(0),
                until: None,
            }],
            at(10),
        )
        .await
        .unwrap();
        assert_eq!(
            as_of(&pool, "run-1", at(15)).await.unwrap().unwrap().secs,
            15 * 60
        );
        assert_eq!(
            as_of(&pool, "run-1", at(600)).await.unwrap().unwrap().secs,
            25 * 60
        );
    }

    #[test]
    fn max_queue_bounds_the_extension_and_unset_is_never_exceeded() {
        let queued = Queued {
            secs: 7200,
            waiting: false,
        };
        let hour = MaxQueue::parse("1h").unwrap();
        assert!(queued.exceeds(Some(&hour)));
        assert!(!queued.exceeds(None));
        assert_eq!(queued.extension(Some(&hour)).as_secs(), 3600);
        assert_eq!(queued.extension(None).as_secs(), 7200);
    }
}
