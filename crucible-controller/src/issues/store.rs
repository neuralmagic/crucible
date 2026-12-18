//! Raw SQL over the issue, scope, comment and adoption tables.

use crate::issues::model::{InputKind, Issue};

use crate::model::{ParkedBy, Status};

use anyhow::{Context, Result};

use sqlx::{PgExecutor, Row};

#[cfg(test)]
pub async fn upsert_issue(
    ex: impl PgExecutor<'_>,
    iss: &crate::issues::model::NewIssue,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO issues (key, repo, status, updated_at) VALUES ($1, $2, 'new', $3)
         ON CONFLICT(key) DO UPDATE SET repo = excluded.repo, updated_at = excluded.updated_at",
    )
    .bind(&iss.key)
    .bind(&iss.repo)
    .bind(crate::clock::now_rfc3339())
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
pub(crate) const ISSUE_COLS: &str = "key, repo, input_kind, status, parked_reason, parked_by, \
     updated_at, dispatch_target, agent_provider, agent_model";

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
        status: row.try_get("status")?,
        parked_reason: row.try_get("parked_reason")?,
        parked_by: row.try_get("parked_by")?,
        updated_at: row.try_get("updated_at")?,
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

pub(crate) async fn set_traceparent(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
    traceparent: &str,
) -> Result<()> {
    sqlx::query("UPDATE issues SET traceparent = $2 WHERE key = $1 AND traceparent IS NULL")
        .bind(issue_key)
        .bind(traceparent)
        .execute(ex)
        .await
        .context("set_traceparent")?;
    Ok(())
}

pub(crate) async fn get_traceparent(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
) -> Result<Option<String>> {
    let tp: Option<Option<String>> =
        sqlx::query_scalar("SELECT traceparent FROM issues WHERE key = $1")
            .bind(issue_key)
            .fetch_optional(ex)
            .await
            .context("get_traceparent")?;
    Ok(tp.flatten().filter(|s| !s.trim().is_empty()))
}

/// What an issue offers the dispatch-cluster decision: the target its launch pinned, and the
/// contract it is measured under. Both `None` is an issue that never chose and is not GPU-measured,
/// which takes the controller's configured default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DispatchRouting {
    pub(crate) target: Option<String>,
    pub(crate) contract: Option<String>,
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
        upsert_issue(&pool, &seed("owner/repo#1", "owner/repo")).await?;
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

    fn seed(key: &str, repo: &str) -> crate::issues::model::NewIssue {
        crate::issues::model::NewIssue {
            key: key.to_string(),
            repo: repo.to_string(),
        }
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
}
