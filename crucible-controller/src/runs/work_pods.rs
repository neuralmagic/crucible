use crate::runs::workpod::{NewWorkPod, WorkPodRow, WorkPodState};
use anyhow::{Context, Result};
use sqlx::{PgExecutor, Row};

// ---------------------------------------------------------------------------------------------
// WorkPod dispatch primitive: the controller-owned work-pod ledger (`work_pods`).
// ---------------------------------------------------------------------------------------------

/// The `work_pods` column list, in decode order. Every read builds its SELECT from this so a new
/// column is a one-line edit here plus [`decode_work_pod`]. Bare names (no table prefix) — the only
/// reader that joins ([`queued_candidates`]) projects a different shape, not [`WorkPodRow`].
const WORK_POD_COLS: &str = "pod_name, kind, issue_key, state, cost_tag, result, error, created_at, updated_at, terminal_at, cluster, pod_uid";

/// Decode one `work_pods` row into its strong [`WorkPodState`]. Shared by every `work_pods` read;
/// these use `sqlx::query` (not the `query!` macro), so a new column needs no `.sqlx` cache entry,
/// at the cost of compile-time column checks on these static reads.
fn decode_work_pod(r: &sqlx::postgres::PgRow) -> Result<WorkPodRow> {
    let state: String = r.try_get("state")?;
    Ok(WorkPodRow {
        pod_name: r.try_get("pod_name")?,
        kind: r.try_get("kind")?,
        issue_key: r.try_get("issue_key")?,
        state: WorkPodState::parse(&state)?,
        cost_tag: r.try_get("cost_tag")?,
        result: r.try_get("result")?,
        error: r.try_get("error")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
        terminal_at: r.try_get("terminal_at")?,
        cluster: r.try_get("cluster")?,
        pod_uid: r.try_get("pod_uid")?,
    })
}

/// Insert a `work_pods` row (a freshly dispatched or queued pod). `pod_name` is the PRIMARY KEY, so a
/// duplicate is a caller bug (the name is minted unique per dispatch), not an upsert.
#[tracing::instrument(name = "db.insert_work_pod", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", pod_name = %wp.pod_name, kind = %wp.kind), err)]
pub(crate) async fn insert_work_pod(ex: impl PgExecutor<'_>, wp: &NewWorkPod) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    let state = wp.state.as_str();
    let terminal_at = wp.state.is_terminal().then_some(&now);
    sqlx::query!(
        r#"
        INSERT INTO work_pods
            (pod_name, kind, issue_key, state, cost_tag, result, error, created_at, updated_at, terminal_at, cluster)
        VALUES ($1, $2, $3, $4, $5, NULL, NULL, $6, $7, $8, $9)
        -- The pod name is derived from the run id, and the row is written before the render that
        -- can fail. A retry of the same run must reach that render and report its real error, not
        -- collide here on the row its own previous attempt left.
        ON CONFLICT (pod_name) DO NOTHING
        "#,
        wp.pod_name,
        wp.kind,
        wp.issue_key,
        state,
        wp.cost_tag,
        now,
        now,
        terminal_at,
        wp.cluster,
    )
    .execute(ex)
    .await
    .with_context(|| format!("recording the work-pod ledger row for {}", wp.pod_name))?;
    Ok(())
}

/// Record the pod UID the API server returned on create. The controller observed this UID itself,
/// so it is the only pod identity a grant redemption may be checked against.
#[tracing::instrument(name = "db.set_work_pod_uid", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", pod_name = %pod_name), err)]
pub(crate) async fn set_work_pod_uid(
    ex: impl PgExecutor<'_>,
    pod_name: &str,
    pod_uid: &str,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query!(
        "UPDATE work_pods SET pod_uid = $2, updated_at = $3 WHERE pod_name = $1",
        pod_name,
        pod_uid,
        now,
    )
    .execute(ex)
    .await
    .context("set_work_pod_uid")?;
    Ok(())
}

/// Advance a `work_pods` row's state, folding in the result/error and (on a terminal transition) the
/// terminal timestamp — the GC clock a FAILED pod's retention window counts from. `terminal_at` is
/// only stamped when it isn't already set (the first terminal observation wins), so a later
/// `collected`/`swept` transition doesn't reset the retention clock.
#[tracing::instrument(name = "db.set_work_pod_state", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", pod_name = %pod_name), err)]
pub(crate) async fn set_work_pod_state(
    ex: impl PgExecutor<'_>,
    pod_name: &str,
    state: WorkPodState,
    result: Option<&str>,
    error: Option<&str>,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    // Stamp terminal_at on the first terminal transition; COALESCE keeps an earlier stamp.
    let terminal_at = state.is_terminal().then_some(&now);
    let state = state.as_str();
    sqlx::query!(
        r#"
        UPDATE work_pods
        SET state = $1,
            result = COALESCE($2, result),
            error = COALESCE($3, error),
            updated_at = $4,
            terminal_at = COALESCE(terminal_at, $5)
        WHERE pod_name = $6
        "#,
        state,
        result,
        error,
        now,
        terminal_at,
        pod_name,
    )
    .execute(ex)
    .await
    .context("set_work_pod_state")?;
    Ok(())
}

/// A queued work pod considered for draining onto a freed slot: its reserved pod name, the issue to
/// re-drive, and whether that issue has since PARKED (a `LEFT JOIN issues`). A parked candidate is
/// future spend the park explicitly rejected — the drain purges it (row → `swept`) instead of
/// re-driving. A candidate whose issue row is missing entirely reads `parked = false` (there's
/// nothing to reject); the drain re-drives it and the reconcile pass no-ops if the key is untracked.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedCandidate {
    pub(crate) pod_name: String,
    pub(crate) issue_key: Option<String>,
    pub(crate) parked: bool,
}

/// Delete every QUEUED work pod of an issue — the park purge. A park rejects the future spend those
/// rows represent, so they must never later promote into a paid turn. A queued row never created a
/// pod (only a spawn does), so there is nothing on the cluster to GC and no cost to unwind: the row
/// is deleted outright rather than marked terminal, which also keeps it out of the daily-turn budget
/// count (a purged row never ran). No ledger entry (a park moves no money). Returns how many rows it
/// deleted (for the debug log / test).
#[tracing::instrument(name = "db.purge_queued_work_pods", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue_key = %issue_key), err)]
pub(crate) async fn purge_queued_work_pods(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
) -> Result<u64> {
    let affected = sqlx::query!(
        "DELETE FROM work_pods WHERE issue_key = $1 AND state = 'queued'",
        issue_key,
    )
    .execute(ex)
    .await
    .context("purge_queued_work_pods")?
    .rows_affected();
    Ok(affected)
}

/// Every work pod in one of `states` — startup re-adoption (`running`) and orphan/GC sweeps
/// (`succeeded`/`failed` uncollected) both read this. `states` is an internal whitelist of
/// [`WorkPodState`] spellings, never caller input, so interpolating it into the `IN (…)` is safe.
#[tracing::instrument(name = "db.work_pods_in_states", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub async fn work_pods_in_states(
    ex: impl PgExecutor<'_>,
    states: &[WorkPodState],
) -> Result<Vec<WorkPodRow>> {
    if states.is_empty() {
        return Ok(Vec::new());
    }
    let states: Vec<&str> = states.iter().map(|s| s.as_str()).collect();
    let sql = const_format::formatcp!(
        "SELECT {WORK_POD_COLS} FROM work_pods WHERE state = ANY($1) ORDER BY created_at ASC"
    );
    let rows = sqlx::query(sql)
        .bind(states)
        .fetch_all(ex)
        .await
        .context("work_pods_in_states")?;
    rows.iter().map(decode_work_pod).collect()
}

/// Every cluster a work pod has been dispatched onto.
pub async fn work_pod_clusters(ex: impl PgExecutor<'_>) -> Result<Vec<String>> {
    sqlx::query_scalar("SELECT DISTINCT cluster FROM work_pods ORDER BY cluster")
        .fetch_all(ex)
        .await
        .context("work_pod_clusters")
}

/// The `running` run pod rows of `issue_key` whose run already left `running`, as
/// `(pod_name, run status)`.
#[tracing::instrument(name = "db.terminal_runs_with_running_pods", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue_key = %issue_key), err)]
pub(crate) async fn terminal_runs_with_running_pods(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
) -> Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT w.pod_name, r.status FROM work_pods w JOIN runs r ON r.pod = w.pod_name \
         WHERE w.issue_key = $1 AND w.kind = $2 AND w.state = $3 AND r.status <> 'running' \
         ORDER BY w.created_at ASC",
    )
    .bind(issue_key)
    .bind(crate::runs::workpod::WorkKind::Run.label_value())
    .bind(WorkPodState::Running.as_str())
    .fetch_all(ex)
    .await
    .context("terminal_runs_with_running_pods")?;
    rows.iter()
        .map(|r| Ok((r.try_get("pod_name")?, r.try_get("status")?)))
        .collect()
}

/// Fetch one work pod by name, or `None` if untracked.
#[tracing::instrument(name = "db.get_work_pod", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", pod_name = %pod_name), err)]
pub(crate) async fn get_work_pod(
    ex: impl PgExecutor<'_>,
    pod_name: &str,
) -> Result<Option<WorkPodRow>> {
    let sql = const_format::formatcp!("SELECT {WORK_POD_COLS} FROM work_pods WHERE pod_name = $1");
    sqlx::query(sql)
        .bind(pod_name)
        .fetch_optional(ex)
        .await
        .context("get_work_pod")?
        .map(|r| decode_work_pod(&r))
        .transpose()
}

/// Stash a ScopeNow override on the issue row so reconcile_new can detect and honor it.
#[tracing::instrument(name = "db.set_scope_now", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn set_scope_now(
    ex: impl PgExecutor<'_>,
    key: &str,
    justification: &str,
    max_cost: Option<f64>,
) -> Result<()> {
    sqlx::query!(
        "UPDATE issues SET scope_now_justification = $1, scope_now_max_cost = $2 WHERE key = $3",
        justification,
        max_cost,
        key,
    )
    .execute(ex)
    .await
    .context("set_scope_now")?;
    Ok(())
}

/// Record (or dedup) a turn upload's pointer (`pod_artifacts`). Content-addressed: a re-POST of
/// the same (pod, kind) with the same digest is idempotent (`INSERT OR REPLACE` with an identical
/// row), so the caller can treat the pre-existing digest as the dedup signal. Runtime query (not
/// the `query!` macro) so a fresh migration needs no `.sqlx` offline-cache entry.
#[tracing::instrument(name = "db.record_pod_artifact", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn record_pod_artifact(
    ex: impl PgExecutor<'_>,
    a: &crate::runs::model::NewPodArtifact,
) -> Result<()> {
    let now = crate::clock::now_rfc3339();
    sqlx::query(
        r#"
        INSERT INTO pod_artifacts (pod, kind, digest, bytes, created_at)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT(pod, kind) DO UPDATE SET
            digest = excluded.digest, bytes = excluded.bytes,
            created_at = excluded.created_at
        "#,
    )
    .bind(&a.pod)
    .bind(&a.kind)
    .bind(&a.digest)
    .bind(a.bytes)
    .bind(now)
    .execute(ex)
    .await
    .context("record_pod_artifact")?;
    Ok(())
}

/// The upload pointer for one (pod, kind), or `None`.
#[cfg(test)]
#[tracing::instrument(name = "db.pod_artifact", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", pod = %pod, kind = %kind), err)]
pub(crate) async fn pod_artifact(
    ex: impl PgExecutor<'_>,
    pod: &str,
    kind: &str,
) -> Result<Option<crate::runs::model::PodArtifactRow>> {
    let row = sqlx::query(
        r#"SELECT pod, kind, digest, bytes, created_at
           FROM pod_artifacts WHERE pod = $1 AND kind = $2"#,
    )
    .bind(pod)
    .bind(kind)
    .fetch_optional(ex)
    .await
    .context("pod_artifact")?;
    Ok(row.map(|r| crate::runs::model::PodArtifactRow {
        pod: r.get("pod"),
        kind: r.get("kind"),
        digest: r.get("digest"),
        bytes: r.get("bytes"),
        created_at: r.get("created_at"),
    }))
}

/// Stash a redispatch justification on the issue row so the awaiting-approval reconcile detects the
/// human-authorized re-run and honors it past the autopilot pause.
#[tracing::instrument(name = "db.set_redispatch", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn set_redispatch(
    ex: impl PgExecutor<'_>,
    key: &str,
    justification: &str,
) -> Result<()> {
    sqlx::query!(
        "UPDATE issues SET redispatch_justification = $1 WHERE key = $2",
        justification,
        key,
    )
    .execute(ex)
    .await
    .context("set_redispatch")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::runs::work_pods::*;
    use sqlx::PgPool;

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn pod_artifact_record_get_and_overwrite(pool: PgPool) -> Result<()> {
        use crate::runs::model::NewPodArtifact;
        let a = NewPodArtifact {
            pod: "crucible-turn-x".into(),
            kind: "scope-pack".into(),
            digest: "sha256:aaaa".into(),
            bytes: 100,
        };
        record_pod_artifact(&pool, &a).await?;
        let got = pod_artifact(&pool, "crucible-turn-x", "scope-pack")
            .await?
            .expect("row");
        assert_eq!(got.digest, "sha256:aaaa");
        assert_eq!(got.bytes, 100);

        // A different kind for the same pod is a distinct (absent) row (PK is (pod, kind)).
        assert!(
            pod_artifact(&pool, "crucible-turn-x", "scope-transcript")
                .await?
                .is_none()
        );

        // Re-recording the same (pod, kind) with a new digest overwrites in place — no duplicate row.
        let b = NewPodArtifact {
            digest: "sha256:bbbb".into(),
            bytes: 200,
            ..a.clone()
        };
        record_pod_artifact(&pool, &b).await?;
        let got = pod_artifact(&pool, "crucible-turn-x", "scope-pack")
            .await?
            .expect("row");
        assert_eq!(got.digest, "sha256:bbbb");
        assert_eq!(got.bytes, 200);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pod_artifacts")
            .fetch_one(&pool)
            .await?;
        assert_eq!(n, 1, "overwrite, not insert");
        Ok(())
    }
}
