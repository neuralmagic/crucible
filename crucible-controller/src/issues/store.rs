//! Raw SQL over the issue, scope, comment and adoption tables.

use crate::issues::model::{AwaitingApproval, InputKind, Issue, NewIssue, NewScope, Scope};

use crate::model::{ParkedBy, Status};

use anyhow::{Context, Result};

use sqlx::{PgExecutor, Row};

/// Serialize a label set for the `issues.labels` TEXT column: a serde_json array string, or NULL
/// for an empty set (indistinguishable from "not yet backfilled", which is fine — both render and
/// filter as "no labels").
fn labels_to_json(labels: &[String]) -> Result<Option<String>> {
    if labels.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::to_string(labels).context("serializing issue labels")?,
    ))
}

/// Decode the `issues.labels` column back into the label set; NULL reads as empty.
pub(crate) fn labels_from_json(raw: Option<String>) -> Result<Vec<String>> {
    match raw {
        Some(s) => serde_json::from_str(&s).context("decoding issue labels"),
        None => Ok(Vec::new()),
    }
}

/// Insert an issue (entering at `new`, tier `NULL`) or, if already tracked, refresh its discovery
/// metadata — repo, evidence, title, author, body, labels, `updated_at`, `upstream_updated_at`.
/// The `ON CONFLICT` deliberately omits `status`, the park fields, `tier`, and `priority`: triage
/// is pure discovery — it never resurrects or freezes a row, never guesses or clobbers a tier the
/// ranker already set, and never resets a priority a human bumped.
#[tracing::instrument(name = "db.upsert_issue", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %iss.key), err)]
pub async fn upsert_issue(ex: impl PgExecutor<'_>, iss: &NewIssue) -> Result<()> {
    let updated_at = crate::clock::now_rfc3339();
    let labels = labels_to_json(&iss.labels)?;
    let upstream_updated_at = iss.upstream_updated_at.as_deref();
    sqlx::query!(
        r#"
        INSERT INTO issues (key, repo, status, priority, evidence_url, title, author, body, labels, updated_at, upstream_updated_at)
        VALUES ($1, $2, 'new', $3, $4, $5, $6, $7, $8, $9, $10)
        ON CONFLICT(key) DO UPDATE SET
            repo                 = excluded.repo,
            evidence_url         = excluded.evidence_url,
            title                = excluded.title,
            author               = excluded.author,
            body                 = excluded.body,
            labels               = excluded.labels,
            updated_at           = excluded.updated_at,
            upstream_updated_at  = excluded.upstream_updated_at
        "#,
        iss.key,
        iss.repo,
        iss.priority,
        iss.evidence_url,
        iss.title,
        iss.author,
        iss.body,
        labels,
        updated_at,
        upstream_updated_at,
    )
    .execute(ex)
    .await
    .context("upsert_issue")?;
    Ok(())
}

/// Atomic compare-and-set on `status`: flip `from` → `to` for `key`, only if the row is still at
/// `from`. Returns whether this call won the claim. One UPDATE, so two racers cannot both succeed
/// (a single UPDATE is atomic under Postgres row locking).
#[tracing::instrument(name = "db.claim_issue", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub async fn claim_issue(
    ex: impl PgExecutor<'_>,
    key: &str,
    from: Status,
    to: Status,
) -> Result<bool> {
    let (to_s, from_s) = (to.as_str(), from.as_str());
    let res = sqlx::query!(
        "UPDATE issues SET status = $1 WHERE key = $2 AND status = $3",
        to_s,
        key,
        from_s,
    )
    .execute(ex)
    .await
    .context("claim_issue")?;
    Ok(res.rows_affected() == 1)
}

/// Park an issue: set `status = 'parked'` with a reason and the parking authority (machine|human).
/// Stamps `pre_park_status` with the status being parked from (the UPDATE's RHS reads the old row)
/// so [`unpark_issue`] restores the issue's pipeline position instead of demoting it to `new`.
/// A re-park of an already-parked row keeps the original stamp (never overwrites it with `parked`).
#[tracing::instrument(name = "db.park_issue", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn park_issue(
    ex: impl PgExecutor<'_>,
    key: &str,
    reason: &str,
    parked_by: ParkedBy,
    updated_at: &str,
) -> Result<()> {
    let by = parked_by.as_str();
    sqlx::query!(
        "UPDATE issues SET \
         pre_park_status = CASE WHEN status = 'parked' THEN pre_park_status ELSE status END, \
         status = 'parked', parked_reason = $1, parked_by = $2, updated_at = $3 WHERE key = $4",
        reason,
        by,
        updated_at,
        key,
    )
    .execute(ex)
    .await
    .context("park_issue")?;
    Ok(())
}

/// Fetch one issue by key, decoded into strong types, or `None` if untracked.
#[tracing::instrument(name = "db.get_issue", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub async fn get_issue(ex: impl PgExecutor<'_>, key: &str) -> Result<Option<Issue>> {
    let sql = const_format::formatcp!("SELECT {ISSUE_COLS} FROM issues WHERE key = $1");
    sqlx::query(sql)
        .bind(key)
        .fetch_optional(ex)
        .await
        .context("get_issue")?
        .as_ref()
        .map(issue_from_row)
        .transpose()
}

/// The `issues` column list, in decode order. Every `issues` read that yields an [`Issue`] builds
/// its SELECT from this so a new column is a one-line edit here plus [`issue_from_row`].
pub(crate) const ISSUE_COLS: &str = "key, repo, input_kind, tier, status, priority, evidence_url, \
     parked_reason, parked_by, updated_at, ranked_content_hash, grounded_content_hash, title, \
     author, body, labels, upstream_updated_at, scope_now_justification, scope_now_max_cost, \
     redispatch_justification, git_ref, codegen_contract, affinity, dispatch_target, \
     agent_provider, agent_model";

/// Decode one `issues` row into strong types. Shared by every `issues` read; these use
/// `sqlx::query` (not the `query!` macro), so a new column needs no `.sqlx` cache entry, at the
/// cost of compile-time column checks on these static reads.
pub(crate) fn issue_from_row(row: &sqlx::postgres::PgRow) -> Result<Issue> {
    let key: String = row.try_get("key")?;
    let input_kind: String = row.try_get("input_kind")?;
    Ok(Issue {
        kind: InputKind::from_parts(&input_kind, &key),
        key,
        repo: row.try_get("repo")?,
        tier: row.try_get("tier")?,
        status: row.try_get("status")?,
        priority: row.try_get("priority")?,
        evidence_url: row.try_get("evidence_url")?,
        parked_reason: row.try_get("parked_reason")?,
        parked_by: row.try_get("parked_by")?,
        updated_at: row.try_get("updated_at")?,
        ranked_content_hash: row.try_get("ranked_content_hash")?,
        grounded_content_hash: row.try_get("grounded_content_hash")?,
        title: row.try_get("title")?,
        author: row.try_get("author")?,
        body: row.try_get("body")?,
        labels: labels_from_json(row.try_get("labels")?)?,
        upstream_updated_at: row.try_get("upstream_updated_at")?,
        scope_now_justification: row.try_get("scope_now_justification")?,
        scope_now_max_cost: row.try_get("scope_now_max_cost")?,
        redispatch_justification: row.try_get("redispatch_justification")?,
        git_ref: row.try_get("git_ref")?,
        codegen_contract: row.try_get("codegen_contract")?,
        affinity: row.try_get("affinity")?,
        dispatch_target: row.try_get("dispatch_target")?,
        agent_provider: row.try_get("agent_provider")?,
        agent_model: row.try_get("agent_model")?,
    })
}

/// Point a parked issue that was parked from `parked_from` back at `to` for its unpark: the
/// dispatch it was parked during never started.
pub(crate) async fn rewind_pre_park(
    ex: impl PgExecutor<'_>,
    key: &str,
    parked_from: Status,
    to: Status,
) -> Result<()> {
    sqlx::query(
        "UPDATE issues SET pre_park_status = $3 \
          WHERE key = $1 AND status = 'parked' AND pre_park_status = $2",
    )
    .bind(key)
    .bind(parked_from.as_str())
    .bind(to.as_str())
    .execute(ex)
    .await
    .context("rewind_pre_park")?;
    Ok(())
}

/// Record the cluster this issue's work dispatches onto. Written by the launch that chose it,
/// from the set that launcher was authorized for; NULL means the controller's configured default.
#[tracing::instrument(name = "db.set_dispatch_target", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue_key = %issue_key), err)]
pub(crate) async fn set_dispatch_target(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
    target: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE issues SET dispatch_target = $2 WHERE key = $1")
        .bind(issue_key)
        .bind(target)
        .execute(ex)
        .await
        .context("set_dispatch_target")?;
    Ok(())
}

/// The cluster an issue's work was pinned to at launch, or `None` for the controller's configured
/// default. Read at each dispatch rather than carried on the spec: every dispatch site already has
/// the issue key, and late resolution is what lets an operator repoint the default.
#[tracing::instrument(name = "db.dispatch_target", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue_key = %issue_key), err)]
pub(crate) async fn dispatch_target(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
) -> Result<DispatchRouting> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT dispatch_target, codegen_contract FROM issues WHERE key = $1")
            .bind(issue_key)
            .fetch_optional(ex)
            .await
            .context("dispatch_target")?;
    let (target, contract) = row.unwrap_or((None, None));
    Ok(DispatchRouting { target, contract })
}

/// Record the model provider and model this issue's dispatches run against. Written by the launch
/// that chose them; NULL is "resolve the defaults at dispatch time", which an empty provider
/// registry answers with nothing at all. A model without a provider is refused at the API, so the
/// pair is written together.
#[tracing::instrument(name = "db.set_agent_dispatch", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue_key = %issue_key), err)]
pub(crate) async fn set_agent_dispatch(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE issues SET agent_provider = $2, agent_model = $3 WHERE key = $1")
        .bind(issue_key)
        .bind(provider)
        .bind(model)
        .execute(ex)
        .await
        .context("set_agent_dispatch")?;
    Ok(())
}

/// What an issue offers the dispatch-cluster decision: the target its launch pinned, and the
/// contract it is measured under. Both `None` is an issue that never chose and is not GPU-measured,
/// which takes the controller's configured default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DispatchRouting {
    pub(crate) target: Option<String>,
    pub(crate) contract: Option<String>,
}

/// The `scopes` column list, in decode order. Every `scopes` read builds its SELECT from this so a
/// new column is a one-line edit here plus [`decode_scope`].
const SCOPE_COLS: &str = "id, issue, pack_digest, check_outcome, stale, approval_pr, approved_by, \
     approved_at, frozen_issue_hash, stale_comment_id, exposure, exposure_digest, \
     approved_exposure_digest, tree_digest";

/// Decode one `scopes` row. Shared by every `scopes` read; these use `sqlx::query` (not the
/// `query!` macro), so a new column needs no `.sqlx` cache entry, at the cost of compile-time
/// column checks on these static reads.
fn decode_scope(r: &sqlx::postgres::PgRow) -> Result<Scope> {
    Ok(Scope {
        id: r.try_get("id")?,
        issue: r.try_get("issue")?,
        pack_digest: r.try_get("pack_digest")?,
        check_outcome: r.try_get("check_outcome")?,
        stale: r.try_get("stale")?,
        approval_pr: r.try_get("approval_pr")?,
        approved_by: r.try_get("approved_by")?,
        approved_at: r.try_get("approved_at")?,
        frozen_issue_hash: r.try_get("frozen_issue_hash")?,
        stale_comment_id: r.try_get("stale_comment_id")?,
        exposure: r
            .try_get::<Option<serde_json::Value>, _>("exposure")?
            .map(crate::playbooks::exposure::Exposure::from_value)
            .transpose()?,
        exposure_digest: r.try_get("exposure_digest")?,
        approved_exposure_digest: r.try_get("approved_exposure_digest")?,
        tree_digest: r
            .try_get::<Option<String>, _>("tree_digest")?
            .map(|d| d.parse())
            .transpose()
            .map_err(anyhow::Error::msg)?,
    })
}

/// One `scopes` row by id, or `None` if unknown — the approval evidence endpoint's lookup
/// (`GET /api/approvals/{scope_id}/evidence`) needs the owning issue key to reconstruct the pack path.
#[tracing::instrument(name = "db.get_scope_by_id", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", id = id), err)]
pub(crate) async fn get_scope_by_id(ex: impl PgExecutor<'_>, id: i64) -> Result<Option<Scope>> {
    let sql = const_format::formatcp!("SELECT {SCOPE_COLS} FROM scopes WHERE id = $1");
    sqlx::query(sql)
        .bind(id)
        .fetch_optional(ex)
        .await
        .context("get_scope_by_id")?
        .as_ref()
        .map(decode_scope)
        .transpose()
}

/// Every non-terminal issue key (`status <> 'done'`), for the daemon's startup re-enqueue.
#[tracing::instrument(name = "db.non_terminal_keys", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub async fn non_terminal_keys(ex: impl PgExecutor<'_>) -> Result<Vec<String>> {
    let rows =
        sqlx::query!(r#"SELECT key AS "key!" FROM issues WHERE status <> 'done' ORDER BY key"#)
            .fetch_all(ex)
            .await
            .context("non_terminal_keys")?;
    Ok(rows.into_iter().map(|r| r.key).collect())
}

/// Claim `from` → `parked` and set the reason + authority in one atomic UPDATE (the claim-and-park
/// primitive `reconcile` uses when a proposal dies in check/selftest). Returns whether this call
/// won the claim — only the winning racer parks, and only if the row is still at `from`. Stamps `pre_park_status`
/// with `from` so [`unpark_issue`] restores the issue's pipeline position.
#[tracing::instrument(name = "db.claim_park", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn claim_park(
    ex: impl PgExecutor<'_>,
    key: &str,
    from: Status,
    reason: &str,
    parked_by: ParkedBy,
    updated_at: &str,
) -> Result<bool> {
    let (from_s, by) = (from.as_str(), parked_by.as_str());
    let res = sqlx::query!(
        "UPDATE issues SET pre_park_status = status, status = 'parked', parked_reason = $1, \
         parked_by = $2, updated_at = $3 \
         WHERE key = $4 AND status = $5",
        reason,
        by,
        updated_at,
        key,
        from_s,
    )
    .execute(ex)
    .await
    .context("claim_park")?;
    Ok(res.rows_affected() == 1)
}

/// Insert a surviving pack's `scopes` row and return its autoincrement id (the run row references
/// it, closing the issue → scope → run provenance chain).
#[tracing::instrument(name = "db.insert_scope", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue = %s.issue), err)]
pub async fn insert_scope(ex: impl PgExecutor<'_>, s: &NewScope) -> Result<i64> {
    let row = sqlx::query!(
        r#"INSERT INTO scopes (issue, pack_digest, check_outcome) VALUES ($1, $2, $3)
           RETURNING id AS "id!""#,
        s.issue,
        s.pack_digest,
        s.check_outcome,
    )
    .fetch_one(ex)
    .await
    .context("insert_scope")?;
    Ok(row.id)
}

/// The most recent `scopes` row for an issue (the pack currently at the approval), or `None` if the
/// issue was never scoped.
#[tracing::instrument(name = "db.latest_scope_for_issue", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", issue = %issue), err)]
pub async fn latest_scope_for_issue(ex: impl PgExecutor<'_>, issue: &str) -> Result<Option<Scope>> {
    let sql = const_format::formatcp!(
        "SELECT {SCOPE_COLS} FROM scopes WHERE issue = $1 ORDER BY id DESC LIMIT 1"
    );
    sqlx::query(sql)
        .bind(issue)
        .fetch_optional(ex)
        .await
        .context("latest_scope_for_issue")?
        .as_ref()
        .map(decode_scope)
        .transpose()
}

/// Every `awaiting-approval` issue whose latest scope carries an open, not-yet-approved approval PR
/// — the working set the approval poll checks each PR against for the approval signal.
#[tracing::instrument(name = "db.awaiting_approval_scopes", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn awaiting_approval_scopes(
    ex: impl PgExecutor<'_>,
) -> Result<Vec<AwaitingApproval>> {
    let rows = sqlx::query!(
        r#"
        SELECT i.key AS "key!", i.repo AS "repo!", s.id AS "scope_id!",
               s.approval_pr AS "approval_pr!", s.stale AS "stale!",
               s.exposure_digest
        FROM issues i
        JOIN scopes s ON s.id = (
            SELECT id FROM scopes WHERE issue = i.key ORDER BY id DESC LIMIT 1
        )
        WHERE i.status = 'awaiting-approval'
          AND s.approval_pr IS NOT NULL
          AND s.approved_at IS NULL
        ORDER BY i.key
        "#,
    )
    .fetch_all(ex)
    .await
    .context("awaiting_approval_scopes")?;
    Ok(rows
        .into_iter()
        .map(|r| AwaitingApproval {
            key: r.key,
            repo: r.repo,
            scope_id: r.scope_id,
            approval_pr: r.approval_pr,
            stale: r.stale,
            exposure_digest: r.exposure_digest,
        })
        .collect())
}

/// Unpark an issue (human override or machine stale-revival): `parked` → its pre-park status
/// (`pre_park_status`, stamped by the park writers; a legacy NULL row falls back to `new`),
/// clearing the park reason + authority + stamp. Guarded by `status = 'parked'` so it never
/// resurrects a live row. Returns the restored status when the unpark took (`None` = no-op), so
/// the caller's event line reports the real transition — reconcile re-converges from wherever the
/// issue actually was (a restored `awaiting-approval` re-reads its standing approval, a restored
/// `running` re-adopts or re-drives; that's the level-triggered contract).
#[tracing::instrument(name = "db.unpark_issue", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn unpark_issue(
    ex: impl PgExecutor<'_>,
    key: &str,
    updated_at: &str,
) -> Result<Option<String>> {
    let row = sqlx::query!(
        r#"UPDATE issues SET status = COALESCE(pre_park_status, 'new'), pre_park_status = NULL,
         parked_reason = NULL, parked_by = NULL, updated_at = $1
         WHERE key = $2 AND status = 'parked'
         RETURNING status AS "status!""#,
        updated_at,
        key,
    )
    .fetch_optional(ex)
    .await
    .context("unpark_issue")?;
    Ok(row.map(|r| r.status))
}

/// Set an issue's scheduling priority (a human bump). Priority is orthogonal to status,
/// so this touches no lifecycle column — it just re-weights the `ORDER BY tier, priority` pick.
#[tracing::instrument(name = "db.set_priority", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn set_priority(
    ex: impl PgExecutor<'_>,
    key: &str,
    priority: i64,
) -> Result<bool> {
    let updated_at = crate::clock::now_rfc3339();
    let res = sqlx::query!(
        "UPDATE issues SET priority = $1, updated_at = $2 WHERE key = $3",
        priority,
        updated_at,
        key,
    )
    .execute(ex)
    .await
    .context("set_priority")?;
    Ok(res.rows_affected() >= 1)
}

/// Record the approval PR opened for a pack (the approval gate's evidence pointer). The
/// approval watch later stamps `approved_by`/`approved_at` on the same row.
#[tracing::instrument(name = "db.set_scope_approval_pr", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub async fn set_scope_approval_pr(
    ex: impl PgExecutor<'_>,
    scope_id: i64,
    pr_url: &str,
) -> Result<()> {
    sqlx::query!(
        "UPDATE scopes SET approval_pr = $1 WHERE id = $2",
        pr_url,
        scope_id,
    )
    .execute(ex)
    .await
    .context("set_scope_approval_pr")?;
    Ok(())
}

/// Count scope turns ledgered on a UTC day (`YYYY-MM-DD`) — the `max_scopes_per_day` cap. Every
/// scope appends one `kind = 'scope'` ledger row, so the cap is a COUNT over the ledger.
#[tracing::instrument(name = "db.count_scopes_on_day", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", day = %day), err)]
pub(crate) async fn count_scopes_on_day(ex: impl PgExecutor<'_>, day: &str) -> Result<i64> {
    let row = sqlx::query!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM ledger WHERE kind = 'scope' AND substr(ts, 1, 10) = $1"#,
        day,
    )
    .fetch_one(ex)
    .await
    .context("count_scopes_on_day")?;
    Ok(row.n)
}

/// Count issues by status, returned as (status_str, count) pairs.
#[tracing::instrument(name = "db.status_counts", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn status_counts(ex: impl PgExecutor<'_>) -> Result<Vec<(String, i64)>> {
    let rows = sqlx::query("SELECT status, COUNT(*) AS n FROM issues GROUP BY status")
        .fetch_all(ex)
        .await
        .context("status_counts")?;
    rows.into_iter()
        .map(|r| {
            let status: String = r.try_get("status")?;
            let count: i64 = r.try_get("n")?;
            Ok((status, count))
        })
        .collect()
}

/// Count non-terminal issues by tier (NULL tier → "unranked"), returned as (tier, count) pairs.
#[tracing::instrument(name = "db.tier_counts", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn tier_counts(ex: impl PgExecutor<'_>) -> Result<Vec<(String, i64)>> {
    let rows = sqlx::query(
        "SELECT COALESCE(tier, 'unranked') AS tier, COUNT(*) AS n \
         FROM issues WHERE status NOT IN ('done') GROUP BY tier",
    )
    .fetch_all(ex)
    .await
    .context("tier_counts")?;
    rows.into_iter()
        .map(|r| {
            let tier: String = r.try_get("tier")?;
            let count: i64 = r.try_get("n")?;
            Ok((tier, count))
        })
        .collect()
}

/// Raw stage counts for the fleet-wide pipeline funnel (`GET /api/funnel`), one row for the
/// whole fleet (no `GROUP BY`). Every issue lands in exactly one of the six in-band buckets
/// (`discovered`..`done`); `parked`/`stale` are an out-of-band call-out over the same `parked`
/// status issues (`stale` is the subset of `parked` whose `parked_reason` starts with `stale`,
/// per the grounded ranker's "already implemented" disposition — see `journey.rs`'s `Ranked`
/// step doc). `scoped` has no separate DTO stage: a `scoped` row is definitionally already
/// tiered, so it folds into `ranked` alongside tiered `new` rows rather than vanishing from the
/// funnel.
pub(crate) struct FunnelCounts {
    pub(crate) discovered: i64,
    pub(crate) ranked: i64,
    pub(crate) awaiting_approval: i64,
    pub(crate) running: i64,
    pub(crate) pr_open: i64,
    pub(crate) done: i64,
    pub(crate) parked: i64,
    pub(crate) stale: i64,
}

/// Compute [`FunnelCounts`] over the whole `issues` table in one aggregate query. The `stale`
/// bucket's `parked_reason LIKE 'stale%'` counts exactly [`crate::model::ParkReason::StaleRankHorizon`]
/// and [`crate::model::ParkReason::StaleAlreadyImplemented`] rows — both variants' `Display`
/// renderings start with `"stale"` (guarded by a unit test in `model.rs`, since a whole-table
/// aggregate isn't worth a Rust-side parse loop over every row for one COUNT).
#[tracing::instrument(name = "db.funnel_counts", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn funnel_counts(ex: impl PgExecutor<'_>) -> Result<FunnelCounts> {
    let row = sqlx::query(
        r#"
        SELECT
            COALESCE(SUM(CASE WHEN status = 'new' AND tier IS NULL THEN 1 ELSE 0 END), 0)
                AS discovered,
            COALESCE(SUM(CASE WHEN (status = 'new' AND tier IS NOT NULL) OR status = 'scoped'
                     THEN 1 ELSE 0 END), 0) AS ranked,
            COALESCE(SUM(CASE WHEN status = 'awaiting-approval' THEN 1 ELSE 0 END), 0)
                AS awaiting_approval,
            COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0) AS running,
            COALESCE(SUM(CASE WHEN status = 'pr-open' THEN 1 ELSE 0 END), 0) AS pr_open,
            COALESCE(SUM(CASE WHEN status = 'done' THEN 1 ELSE 0 END), 0) AS done,
            COALESCE(SUM(CASE WHEN status = 'parked' THEN 1 ELSE 0 END), 0) AS parked,
            COALESCE(SUM(CASE WHEN status = 'parked' AND parked_reason LIKE 'stale%'
                     THEN 1 ELSE 0 END), 0) AS stale
        FROM issues
        "#,
    )
    .fetch_one(ex)
    .await
    .context("funnel_counts")?;
    Ok(FunnelCounts {
        discovered: row.try_get("discovered")?,
        ranked: row.try_get("ranked")?,
        awaiting_approval: row.try_get("awaiting_approval")?,
        running: row.try_get("running")?,
        pr_open: row.try_get("pr_open")?,
        done: row.try_get("done")?,
        parked: row.try_get("parked")?,
        stale: row.try_get("stale")?,
    })
}

/// Record that `actor` (a login) asked for `key`'s next dispatch, so the run it gets is dispatched
/// for them; [`crate::runs::store::stamp_dispatcher`] consumes it. A name that is not
/// login-shaped (a service account, a free-text label) clears any earlier request instead, so that
/// dispatch acts for the run's owner rather than for whoever asked before. Returns whether a person
/// was recorded.
pub async fn request_dispatch(ex: impl PgExecutor<'_>, key: &str, actor: &str) -> Result<bool> {
    let recorded: Option<bool> = sqlx::query_scalar(
        "UPDATE issues SET dispatch_requested_by =
             CASE WHEN trim($2) ~ '^[A-Za-z0-9._@-]+$' THEN 'user:' || lower(trim($2)) END
          WHERE key = $1
          RETURNING dispatch_requested_by IS NOT NULL",
    )
    .bind(key)
    .bind(actor)
    .fetch_optional(ex)
    .await
    .context("recording who asked for a dispatch")?;
    Ok(recorded.unwrap_or(false))
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::issues::store::*;
    use crate::launches::model::NewPlaybookLaunch;
    use crate::launches::store::{AdoptPlaybookOutcome, adopt_playbook_launch};

    use anyhow::Result;
    use sqlx::PgPool;

    /// The target is pinned on the issue, so every pod its lifecycle dispatches reads one answer.
    /// NULL is the compatibility path: it means the controller's configured default, resolved late.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn an_issues_dispatch_target_is_pinned_and_read_back(pool: PgPool) -> anyhow::Result<()> {
        upsert_issue(&pool, &seed("owner/repo#1", "owner/repo", 5)).await?;
        assert_eq!(
            dispatch_target(&pool, "owner/repo#1").await?.target,
            None,
            "an issue that never chose reads as the configured default"
        );

        set_dispatch_target(&pool, "owner/repo#1", Some("wharf")).await?;
        assert_eq!(
            dispatch_target(&pool, "owner/repo#1")
                .await?
                .target
                .as_deref(),
            Some("wharf")
        );
        assert_eq!(
            get_issue(&pool, "owner/repo#1")
                .await?
                .expect("row")
                .dispatch_target
                .as_deref(),
            Some("wharf"),
            "the issue read projects it too"
        );

        // A scheduled firing pins NULL explicitly when its schedule named no target.
        set_dispatch_target(&pool, "owner/repo#1", None).await?;
        assert_eq!(dispatch_target(&pool, "owner/repo#1").await?.target, None);

        assert_eq!(
            dispatch_target(&pool, "owner/repo#404").await?,
            DispatchRouting {
                target: None,
                contract: None
            },
            "an unknown issue is not an error"
        );
        Ok(())
    }

    fn seed(key: &str, repo: &str, priority: i64) -> NewIssue {
        NewIssue {
            key: key.to_string(),
            repo: repo.to_string(),
            priority,
            evidence_url: None,
            title: Some(format!("title for {key}")),
            author: Some("octocat".to_string()),
            body: None,
            labels: Vec::new(),
            upstream_updated_at: None,
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn upsert_does_not_clobber_human_bumped_priority(pool: PgPool) -> Result<()> {
        let iss = seed("owner/repo#99", "owner/repo", 0);
        upsert_issue(&pool, &iss).await?;

        let row = get_issue(&pool, "owner/repo#99").await?.expect("inserted");
        assert_eq!(row.priority, 0, "initial insert sets priority 0");

        set_priority(&pool, "owner/repo#99", 9).await?;
        let row = get_issue(&pool, "owner/repo#99").await?.expect("bumped");
        assert_eq!(row.priority, 9, "human bump took effect");

        let iss_again = seed("owner/repo#99", "owner/repo", 0);
        upsert_issue(&pool, &iss_again).await?;
        let row = get_issue(&pool, "owner/repo#99")
            .await?
            .expect("re-upserted");
        assert_eq!(
            row.priority, 9,
            "triage re-upsert must NOT clobber the human-bumped priority"
        );
        Ok(())
    }

    /// The adopt transaction re-reads the registry digest, so a re-register between the
    /// endpoint's validation and the insert is a refusal, not a launch carrying values
    /// validated against a schema the pack no longer declares.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn adopting_against_a_moved_schema_is_refused(pool: PgPool) -> Result<()> {
        sqlx::query(
            r#"INSERT INTO playbooks (id, description, repo, git_ref, rev, path, tar_gz,
                                      tar_digest, tar_bytes, params_schema, schema_digest,
                                      core_rev, created_by, created_at, updated_at)
               VALUES ('survey', 'reads a paper', 'owner/packs', 'main', 'abc123', '', $1,
                       'sha256:tar', 3, '{"type":"object"}'::jsonb, 'sha256:after', 'core1',
                       'wren', '2026-08-23T00:00:00Z', '2026-08-23T00:00:00Z')"#,
        )
        .bind(vec![1u8, 2, 3])
        .execute(&pool)
        .await?;
        let max_time = crate::model::MaxTime::parse("30m").expect("duration");
        let params = serde_json::json!({});
        let launch = NewPlaybookLaunch {
            choice_snapshots: None,
            playbook: "survey",
            repo: "owner/packs",
            title: "reads a paper",
            params: &params,
            schema_digest: "sha256:before",
            bounds: &crate::model::LaunchBounds {
                max_cost: 1.0,
                max_time: max_time.clone(),
                max_queue: None,
            },
            advance_dedupe: false,
            dedupe_schedule: None,
            origin: crate::model::LaunchOrigin::Manual,
            draft_version: None,
            created_by: Some("wren"),
            owner: None,
            launcher_groups: None,
            rerun: None,
            dispatch: Default::default(),
        };
        let key = "playbook:survey:0199c0de-7c2c-71a5-8000-2";
        assert!(matches!(
            adopt_playbook_launch(&pool, key, &launch, crate::playbooks::registry::PackRevision::Bytes("sha256:tar"), &Default::default()).await?,
            AdoptPlaybookOutcome::SchemaDrifted { ref current } if current == "sha256:after"
        ));
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_launches")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 0, "nothing was written");
        assert!(matches!(
            adopt_playbook_launch(
                &pool,
                "playbook:gone:0199c0de-7c2c-71a5-8000-3",
                &{
                    NewPlaybookLaunch {
                        choice_snapshots: None,
                        playbook: "gone",
                        ..launch
                    }
                },
                crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                &Default::default()
            )
            .await?,
            AdoptPlaybookOutcome::UnknownPlaybook
        ));
        Ok(())
    }

    /// The launch's issue is dispatchable from the adopt's commit on, so the cluster and model it
    /// was launched with are written in that same transaction: no dispatch can read the row
    /// without them and fall back to the configured default.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_adopted_launch_carries_its_dispatch_pin_from_its_first_commit(
        pool: PgPool,
    ) -> Result<()> {
        sqlx::query(
            r#"INSERT INTO playbooks (id, description, repo, git_ref, rev, path, tar_gz,
                                      tar_digest, tar_bytes, params_schema, schema_digest,
                                      core_rev, created_by, created_at, updated_at)
               VALUES ('survey', 'reads a paper', 'owner/packs', 'main', 'abc123', '', $1,
                       'sha256:tar', 3, '{"type":"object"}'::jsonb, 'sha256:form', 'core1',
                       'wren', '2026-08-23T00:00:00Z', '2026-08-23T00:00:00Z')"#,
        )
        .bind(vec![1u8, 2, 3])
        .execute(&pool)
        .await?;
        let max_time = crate::model::MaxTime::parse("30m").expect("duration");
        let params = serde_json::json!({});
        let key = "playbook:survey:0199c0de-7c2c-71a5-8000-4";
        assert!(matches!(
            adopt_playbook_launch(
                &pool,
                key,
                &NewPlaybookLaunch {
                    choice_snapshots: None,
                    playbook: "survey",
                    repo: "owner/packs",
                    title: "reads a paper",
                    params: &params,
                    schema_digest: "sha256:form",
                    bounds: &crate::model::LaunchBounds {
                        max_cost: 1.0,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    advance_dedupe: false,
                    dedupe_schedule: None,
                    origin: crate::model::LaunchOrigin::Manual,
                    draft_version: None,
                    created_by: Some("wren"),
                    owner: None,
                    launcher_groups: None,
                    rerun: None,
                    dispatch: crate::launches::model::DispatchPin {
                        target: Some("wharf"),
                        provider: Some("openai"),
                        model: Some("gpt-5"),
                    },
                },
                crate::playbooks::registry::PackRevision::Bytes("sha256:tar"),
                &Default::default(),
            )
            .await?,
            AdoptPlaybookOutcome::Adopted
        ));
        let issue = get_issue(&pool, key).await?.expect("row");
        assert_eq!(issue.status, Status::New);
        assert_eq!(issue.dispatch_target.as_deref(), Some("wharf"));
        assert_eq!(issue.agent_provider.as_deref(), Some("openai"));
        assert_eq!(issue.agent_model.as_deref(), Some("gpt-5"));
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn funnel_counts_is_zero_on_an_empty_fleet(pool: PgPool) -> Result<()> {
        let counts = funnel_counts(&pool).await?;
        assert_eq!(counts.discovered, 0);
        assert_eq!(counts.ranked, 0);
        assert_eq!(counts.awaiting_approval, 0);
        assert_eq!(counts.running, 0);
        assert_eq!(counts.pr_open, 0);
        assert_eq!(counts.done, 0);
        assert_eq!(counts.parked, 0);
        assert_eq!(counts.stale, 0);
        Ok(())
    }
}
