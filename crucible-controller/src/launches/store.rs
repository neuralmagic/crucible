//! Raw SQL over playbook launches, their runs and the emission ledger.
//!
//! The tracker-emission idempotency ledger (migration 0025): one row per emitted tracker issue,
//! keyed (issue_key, artifact). Lookup-before-create is the whole contract — see
//! [`crate::launches::emission`].

#![allow(clippy::disallowed_macros)]

use crate::launches::model::{LaunchFilter, NewPlaybookLaunch, PlaybookLaunch, PlaybookRun};
use crate::model::{LaunchOrigin, Status};
use crate::playbooks::exposure::Exposure;
use crate::playbooks::registry::PackRevision;
use crate::runs::model::Run;
use crate::runs::store::RUN_COLS;
use anyhow::{Context, Result};
use crucible_contract::Tier;
use sqlx::{PgExecutor, PgPool};
use std::collections::BTreeMap;

/// Mint one playbook launch: the `issues` row, the `playbook_launches` row carrying the validated
/// values and the launcher's ceilings, and the launch's own copy of the registered pack, in one
/// transaction. The copy is what makes a launch immutable against a later re-pin of the registry
/// row, and what lets the dispatch materialize the pack through the ordinary
/// [`crate::playbooks::packs::materialize_pack`] path.
///
/// The endpoint has already validated the values against the stored schema and bounded the
/// ceilings; this is the only way a launch row is written, so the schedule sweep and the deferred
/// one-shots land the same row through the same function. `Ok(false)` when the registry id is
/// unknown (nothing is written).
///
/// A draft launch records the exposure it is passed. A registered launch passes
/// [`Extraction::Absent`](crate::playbooks::exposure::Extraction::Absent) and records the registry
/// row's exposure, read with the pack it copies.
#[tracing::instrument(name = "db.insert_playbook_launch_with", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn insert_playbook_launch_with(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: &str,
    launch: &NewPlaybookLaunch<'_>,
    exposure: &crate::playbooks::exposure::Extraction,
) -> Result<bool> {
    let (exposure_json, exposure_digest) = exposure.stored()?;
    let now = crate::clock::now_rfc3339();
    let tier = Tier::T1.as_str();
    let max_time = launch.bounds.max_time.as_str();
    let max_queue = launch
        .bounds
        .max_queue
        .as_ref()
        .map(crate::model::MaxQueue::as_str);
    let origin = launch.origin.as_str();
    let rerun_of = launch.rerun.map(|r| r.run.as_str());
    let rerun_from = serde_json::json!(launch.rerun.map(|r| r.from.as_slice()).unwrap_or_default());
    let choice_snapshots = launch
        .choice_snapshots
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    sqlx::query!(
        "INSERT INTO issues (key, repo, tier, status, priority, input_kind, title, updated_at) \
         VALUES ($1, $2, $3, 'new', 0, 'playbook', $4, $5)",
        key,
        launch.repo,
        tier,
        launch.title,
        now,
    )
    .execute(&mut **tx)
    .await
    .context("insert_playbook_launch: insert issue")?;
    crate::issues::store::set_dispatch_target(&mut **tx, key, launch.dispatch.target).await?;
    crate::issues::store::set_agent_dispatch(
        &mut **tx,
        key,
        launch.dispatch.provider,
        launch.dispatch.model,
    )
    .await?;
    sqlx::query!(
        "INSERT INTO playbook_launches (key, playbook, params, schema_digest, max_cost, max_time, \
         advance_dedupe, dedupe_schedule, origin, draft_version, created_by, launcher_groups, \
         owner, created_at, exposure, exposure_digest, rerun_of, rerun_from, choice_snapshots, \
         max_queue) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, \
         $19, $20)",
        key,
        launch.playbook,
        launch.params,
        launch.schema_digest,
        launch.bounds.max_cost,
        max_time,
        launch.advance_dedupe,
        launch.dedupe_schedule,
        origin,
        launch.draft_version,
        launch.created_by,
        launch.launcher_groups,
        launch.owner,
        now,
        exposure_json,
        exposure_digest,
        rerun_of,
        rerun_from,
        choice_snapshots,
        max_queue,
    )
    .execute(&mut **tx)
    .await
    .context("insert_playbook_launch: insert launch")?;
    let slug = crate::model::sanitize_key(key);
    match launch.draft_version {
        Some(version) => {
            crate::playbooks::drafts::copy_draft_pack_to(&mut **tx, launch.playbook, version, &slug)
                .await
        }
        None => {
            crate::playbooks::registry::copy_pack_to_launch(&mut **tx, launch.playbook, key).await
        }
    }
}

/// Read back what a launch was authorized to run with. `None` when the key names no launch — a
/// row whose launch went missing parks rather than dispatching on guessed values.
#[tracing::instrument(name = "db.get_playbook_launch", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn get_playbook_launch(
    pool: &PgPool,
    key: &str,
) -> Result<Option<PlaybookLaunch>> {
    let row = sqlx::query!(
        "SELECT playbook, params, schema_digest, max_cost, max_time, max_queue, created_by, \
         launcher_groups, created_at, draft_version, exposure, rerun_of, rerun_from, variant \
         FROM playbook_launches WHERE key = $1",
        key,
    )
    .fetch_optional(pool)
    .await
    .context("get_playbook_launch")?;
    let Some(row) = row else {
        return Ok(None);
    };
    let max_time = crate::model::MaxTime::parse(&row.max_time)
        .map_err(|e| anyhow::anyhow!("stored max_time for {key}: {e}"))?;
    let max_queue = row
        .max_queue
        .as_deref()
        .map(crate::model::MaxQueue::parse)
        .transpose()
        .map_err(|e| anyhow::anyhow!("stored max_queue for {key}: {e}"))?;
    Ok(Some(PlaybookLaunch {
        playbook: row.playbook,
        params: decode_params(&row.params),
        schema_digest: row.schema_digest,
        bounds: crate::model::LaunchBounds {
            max_cost: row.max_cost,
            max_time,
            max_queue,
        },
        created_by: row.created_by,
        launcher_groups: decode_groups(row.launcher_groups.as_ref()),
        created_at: row.created_at,
        draft_version: row.draft_version,
        exposure: row
            .exposure
            .map(crate::playbooks::exposure::Exposure::from_value)
            .transpose()?,
        rerun: row.rerun_of.map(|run| crate::launches::model::RerunOf {
            run,
            from: serde_json::from_value(row.rerun_from).unwrap_or_default(),
        }),
        variant: row
            .variant
            .map(|v| crucible::manifest::variant::VariantName::parse(&v))
            .transpose()
            .with_context(|| format!("stored manifest variant for {key}"))?,
    }))
}

/// The manifest variant the launch under `key` runs. `None` for the base manifest, and for a key
/// that names no playbook launch.
pub(crate) async fn launch_variant(
    pool: &PgPool,
    key: &str,
) -> Result<Option<crucible::manifest::variant::VariantName>> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT variant FROM playbook_launches WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .context("reading a launch's manifest variant")?;
    stored
        .flatten()
        .map(|v| crucible::manifest::variant::VariantName::parse(&v))
        .transpose()
        .with_context(|| format!("stored manifest variant for {key}"))
}

/// The stored group snapshot as plain strings. A row written before the snapshot existed, or one
/// holding anything but an array of strings, reads back as no groups — which refuses a
/// group-owned secret rather than guessing at a membership.
fn decode_groups(groups: Option<&serde_json::Value>) -> Vec<String> {
    groups
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|g| g.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The stored `{name: value}` object as the string map validation takes. A non-string value
/// (nothing any launch surface writes) carries as its JSON so it is refused by name rather than
/// silently dropped.
pub(crate) fn stored_params(params: &serde_json::Value) -> BTreeMap<String, String> {
    params
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), stored_value(v)))
                .collect()
        })
        .unwrap_or_default()
}

/// One param value in the string form a launch stores: a string as itself, anything else as its
/// JSON.
pub(crate) fn stored_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The stored `{name: value}` object as ordered pairs. Sorted by name so a launch always renders
/// the same argv; a non-string value (nothing the launch endpoint writes) renders as its JSON.
fn decode_params(params: &serde_json::Value) -> Vec<(String, String)> {
    stored_params(params).into_iter().collect()
}

/// The runs surface: launches with the authorization they froze, what the run did, and what it
/// cost, newest first.
///
/// A launch's runs are the `runs` rows carrying its key as `issue`.
#[tracing::instrument(name = "db.list_playbook_runs", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn list_playbook_runs(
    pool: &PgPool,
    filter: &LaunchFilter,
    limit: i64,
) -> Result<Vec<PlaybookRun>> {
    let rows = sqlx::query!(
        r#"
        SELECT page.key AS "key!", page.playbook AS "playbook!", p.description AS "description?",
               page.params AS "params!", page.schema_digest AS "schema_digest!",
               p.schema_digest AS "current_schema_digest?", page.max_cost AS "max_cost!",
               page.max_time AS "max_time!", page.max_queue AS "max_queue?",
               page.advance_dedupe AS "advance_dedupe!",
               page.origin AS "origin!", page.draft_version AS "draft_version?",
               page.draft_ref AS "draft_ref?", page.commit_oid AS "commit_oid?",
               page.dedupe_schedule AS "dedupe_schedule?",
               page.status AS "status!", page.parked_reason AS "parked_reason?",
               page.agent_provider AS "agent_provider?", page.agent_model AS "agent_model?",
               c.cost_usd AS "cost_usd?", c.runs AS "runs!: i64",
               c.transport_losses AS "transport_losses!: i64",
               c.queued_secs AS "queued_secs!: i64", c.waiting AS "waiting_for_admission!: bool",
               page.created_by AS "created_by?", page.created_at AS "created_at!"
        FROM (
            SELECT pl.key, pl.playbook, pl.params, pl.schema_digest, pl.max_cost, pl.max_time, pl.max_queue,
                   pl.advance_dedupe, pl.origin, pl.draft_version, pl.draft_ref, pl.commit_oid, pl.dedupe_schedule,
                   pl.created_by, pl.created_at,
                   i.status, i.parked_reason, i.agent_provider, i.agent_model
            FROM playbook_launches pl
            JOIN issues i ON i.key = pl.key
            WHERE ($1::text IS NULL OR pl.key = $1)
              AND ($2::text IS NULL OR i.status = $2)
              AND ($3::text IS NULL OR pl.playbook = $3)
              AND ($4::text IS NULL OR pl.origin = $4)
              AND ($5::text IS NULL OR pl.dedupe_schedule = $5)
            ORDER BY pl.created_at DESC, pl.key DESC
            LIMIT $6
        ) page
        LEFT JOIN playbooks p ON p.id = page.playbook
        LEFT JOIN LATERAL (
            SELECT SUM(r.cost_usd) AS cost_usd, COUNT(*) AS runs,
                   COALESCE(SUM((SELECT COUNT(*) FROM run_task_results t
                                 WHERE t.run_id = r.run_id AND t.status = 'transport')), 0)::bigint
                       AS transport_losses,
                   COALESCE(SUM(q.queued_secs), 0)::bigint AS queued_secs,
                   COALESCE(BOOL_OR(r.status = 'running' AND q.waiting), false) AS waiting
            FROM runs r
            LEFT JOIN run_queue q ON q.run_id = r.run_id
            WHERE r.issue = page.key
        ) c ON TRUE
        ORDER BY page.created_at DESC, page.key DESC
        "#,
        filter.key.as_deref(),
        filter.status.map(Status::as_str),
        filter.playbook.as_deref(),
        filter.origin.map(LaunchOrigin::as_str),
        filter.schedule.as_deref(),
        limit,
    )
    .fetch_all(pool)
    .await
    .context("list_playbook_runs")?;
    rows.into_iter()
        .map(|r| {
            Ok(PlaybookRun {
                key: r.key,
                playbook: r.playbook,
                description: r.description,
                params: r.params,
                schema_digest: r.schema_digest,
                current_schema_digest: r.current_schema_digest,
                bounds: crate::model::LaunchBoundsWire {
                    max_cost: r.max_cost,
                    max_time: r.max_time,
                    max_queue: r.max_queue,
                },
                advance_dedupe: r.advance_dedupe,
                origin: LaunchOrigin::parse(&r.origin)?,
                draft_version: r.draft_version,
                draft_ref: r.draft_ref,
                commit_oid: r.commit_oid,
                schedule: r.dedupe_schedule,
                status: Status::parse(&r.status)?,
                parked_reason: r.parked_reason,
                agent_provider: r.agent_provider,
                agent_model: r.agent_model,
                cost_usd: r.cost_usd,
                runs: r.runs,
                transport_losses: r.transport_losses,
                queued_secs: r.queued_secs,
                waiting_for_admission: r.waiting_for_admission,
                created_by: r.created_by,
                created_at: r.created_at,
            })
        })
        .collect()
}

/// Every run one launch dispatched, newest first.
#[tracing::instrument(name = "db.list_runs_for_launch", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn list_runs_for_launch(ex: impl PgExecutor<'_>, key: &str) -> Result<Vec<Run>> {
    let sql = const_format::formatcp!(
        "SELECT {RUN_COLS} FROM runs WHERE issue = $1 ORDER BY created_at DESC, seq DESC"
    );
    sqlx::query_as::<_, crate::runs::model::Run>(sql)
        .bind(key)
        .fetch_all(ex)
        .await
        .context("list_runs_for_launch")
}

/// The tracker-local id previously emitted for this artifact, or `None` if never emitted.
#[tracing::instrument(name = "db.emission_for", skip(ex), fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn emission_for(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
    artifact: &str,
) -> Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT tracker_issue_id FROM emissions WHERE issue_key = $1 AND artifact = $2",
    )
    .bind(issue_key)
    .bind(artifact)
    .fetch_optional(ex)
    .await?;
    Ok(row.map(|(id,)| id))
}

/// Record an emitted tracker issue. A duplicate (issue_key, artifact) is an error — the caller
/// must have checked [`emission_for`] first; failing loud here beats silently shadowing a filed
/// issue.
#[tracing::instrument(name = "db.record_emission", skip(ex), fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn record_emission(
    ex: impl PgExecutor<'_>,
    issue_key: &str,
    artifact: &str,
    tracker_issue_id: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO emissions (issue_key, artifact, tracker_issue_id) VALUES ($1, $2, $3)",
    )
    .bind(issue_key)
    .bind(artifact)
    .bind(tracker_issue_id)
    .execute(ex)
    .await?;
    Ok(())
}

/// What a launch carries beside its row, written in the transaction that mints it, so nothing
/// dispatches the launch without it.
#[derive(Default)]
pub(crate) struct Attached<'a> {
    pub call: Option<crate::calls::store::ChildLink<'a>>,
    pub files: &'a [crate::launches::param_files::ParamFile],
}

async fn attach(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: &str,
    attached: &Attached<'_>,
) -> Result<()> {
    if let Some(call) = &attached.call {
        crate::calls::store::link_child(&mut **tx, key, call).await?;
    }
    crate::launches::param_files::own(tx, key, attached.files).await
}

/// What adopting a registered playbook launch did, decided under a share lock on the registry row.
pub(crate) enum AdoptPlaybookOutcome {
    Adopted,
    UnknownPlaybook,
    /// The registry row's schema moved between the endpoint's validation and this transaction;
    /// the values were validated against a schema the pack no longer declares.
    SchemaDrifted {
        current: String,
    },
    /// The registry row was repinned to another revision between the endpoint's authorization and
    /// this transaction.
    Repinned {
        rev: String,
    },
}

/// What adopting a draft launch did, decided under a share lock on the draft version.
pub(crate) enum AdoptDraftOutcome {
    Adopted,
    UnknownDraft,
    /// The draft was saved between the endpoint's validation and this transaction: `current` is
    /// the version's schema digest, or the newer version that superseded it.
    Saved {
        current: String,
    },
}

/// Mint one draft launch. The registry foreign key cannot cover a draft, so this is where the
/// integrity lives: the draft version the endpoint authorized against is re-read `FOR SHARE`, and
/// a save that landed in between is the same drift refusal the registered path answers with.
#[tracing::instrument(name = "db.adopt_draft_launch", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn adopt_draft_launch(
    pool: &PgPool,
    key: &str,
    launch: &NewPlaybookLaunch<'_>,
    exposure: &crate::playbooks::exposure::Extraction,
    attached: &Attached<'_>,
) -> Result<AdoptDraftOutcome> {
    let version = launch
        .draft_version
        .context("adopt_draft_launch: a draft launch names its version")?;
    let mut tx = pool.begin().await.context("adopt_draft_launch: begin")?;
    let current = sqlx::query_scalar!(
        "SELECT schema_digest FROM playbook_draft_versions WHERE draft_id = $1 AND version = $2          FOR SHARE",
        launch.playbook,
        version,
    )
    .fetch_optional(&mut *tx)
    .await
    .context("adopt_draft_launch: re-read the draft version")?;
    let newest = sqlx::query_scalar!(
        "SELECT max(version) FROM playbook_draft_versions WHERE draft_id = $1",
        launch.playbook,
    )
    .fetch_one(&mut *tx)
    .await
    .context("adopt_draft_launch: re-read the newest version")?;
    let outcome = match current {
        None => AdoptDraftOutcome::UnknownDraft,
        Some(stored) if stored.as_deref() != Some(launch.schema_digest) => {
            AdoptDraftOutcome::Saved {
                current: stored.unwrap_or_default(),
            }
        }
        Some(_) if newest != Some(version) => AdoptDraftOutcome::Saved {
            current: format!("version {}", newest.unwrap_or_default()),
        },
        Some(_) => {
            if insert_playbook_launch_with(&mut tx, key, launch, exposure).await? {
                attach(&mut tx, key, attached).await?;
                tx.commit().await.context("adopt_draft_launch: commit")?;
                return Ok(AdoptDraftOutcome::Adopted);
            }
            AdoptDraftOutcome::UnknownDraft
        }
    };
    tx.rollback()
        .await
        .context("adopt_draft_launch: rollback")?;
    Ok(outcome)
}

/// Branch, commit, and `tree1:` digest pinned by a branch-targeted draft launch.
pub(crate) struct DraftBranchPin<'a> {
    pub(crate) branch: &'a str,
    pub(crate) commit_oid: &'a str,
    pub(crate) tree_digest: &'a crucible_contract::pack_tree::TreeDigest,
}

#[allow(clippy::disallowed_macros)]
pub(crate) async fn adopt_draft_branch_launch(
    pool: &PgPool,
    key: &str,
    launch: &NewPlaybookLaunch<'_>,
    pin: &DraftBranchPin<'_>,
    exposure: &crate::playbooks::exposure::Extraction,
    attached: &Attached<'_>,
) -> Result<AdoptDraftOutcome> {
    let branch = pin.branch;
    let commit_oid = pin.commit_oid;
    let tree_digest = pin.tree_digest;
    let ref_name = format!("refs/heads/{branch}");
    let mut tx = pool
        .begin()
        .await
        .context("adopt_draft_branch_launch: begin")?;
    let current: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT r.commit_oid, c.schema_digest
         FROM draft_refs r
         JOIN draft_commits c
           ON c.draft_id = r.draft_id AND c.commit_oid = r.commit_oid
         WHERE r.draft_id = $1 AND r.ref_name = $2
         FOR SHARE",
    )
    .bind(launch.playbook)
    .bind(&ref_name)
    .fetch_optional(&mut *tx)
    .await
    .context("adopt_draft_branch_launch: re-read branch head")?;
    match current {
        None => {
            tx.rollback().await.ok();
            return Ok(AdoptDraftOutcome::UnknownDraft);
        }
        Some((stored_oid, stored_schema))
            if stored_oid != commit_oid
                || stored_schema.as_deref() != Some(launch.schema_digest) =>
        {
            tx.rollback().await.ok();
            return Ok(AdoptDraftOutcome::Saved {
                current: format!(
                    "branch {branch} @ {}",
                    &stored_oid[..stored_oid.len().min(7)]
                ),
            });
        }
        Some(_) => {}
    }

    let Some(tree) = crate::playbooks::pack_trees::get_tree(&mut *tx, tree_digest).await? else {
        tx.rollback().await.ok();
        return Ok(AdoptDraftOutcome::UnknownDraft);
    };
    let encoded = crate::playbooks::pack_trees::EncodedPack::new(tree)
        .context("adopt_draft_branch_launch: encoding pack tarball")?;

    let (exposure_json, exposure_digest) = exposure.stored()?;
    let now = crate::clock::now_rfc3339();
    let tier = Tier::T1.as_str();
    let max_time = launch.bounds.max_time.as_str();
    let max_queue = launch
        .bounds
        .max_queue
        .as_ref()
        .map(crate::model::MaxQueue::as_str);
    let origin = launch.origin.as_str();
    let rerun_of = launch.rerun.map(|r| r.run.as_str());
    let rerun_from = serde_json::json!(launch.rerun.map(|r| r.from.as_slice()).unwrap_or_default());
    let choice_snapshots = launch
        .choice_snapshots
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    sqlx::query(
        "INSERT INTO issues (key, repo, tier, status, priority, input_kind, title, updated_at)
         VALUES ($1, $2, $3, 'new', 0, 'playbook', $4, $5)",
    )
    .bind(key)
    .bind(launch.repo)
    .bind(tier)
    .bind(launch.title)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .context("adopt_draft_branch_launch: insert issue")?;
    crate::issues::store::set_dispatch_target(&mut *tx, key, launch.dispatch.target).await?;
    crate::issues::store::set_agent_dispatch(
        &mut *tx,
        key,
        launch.dispatch.provider,
        launch.dispatch.model,
    )
    .await?;

    sqlx::query(
        "INSERT INTO playbook_launches
             (key, playbook, params, schema_digest, max_cost, max_time,
              advance_dedupe, dedupe_schedule, origin, draft_version, created_by, launcher_groups,
              owner, created_at, exposure, exposure_digest, rerun_of, rerun_from, choice_snapshots,
              draft_ref, commit_oid, max_queue)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
                 $19, $20, $21, $22)",
    )
    .bind(key)
    .bind(launch.playbook)
    .bind(launch.params)
    .bind(launch.schema_digest)
    .bind(launch.bounds.max_cost)
    .bind(max_time)
    .bind(launch.advance_dedupe)
    .bind(launch.dedupe_schedule)
    .bind(origin)
    .bind(launch.draft_version)
    .bind(launch.created_by)
    .bind(launch.launcher_groups)
    .bind(launch.owner)
    .bind(&now)
    .bind(&exposure_json)
    .bind(&exposure_digest)
    .bind(rerun_of)
    .bind(&rerun_from)
    .bind(&choice_snapshots)
    .bind(branch)
    .bind(commit_oid)
    .bind(max_queue)
    .execute(&mut *tx)
    .await
    .context("adopt_draft_branch_launch: insert launch")?;

    let slug = crate::model::sanitize_key(key);
    sqlx::query(
        "INSERT INTO pack_tarballs (issue_slug, tar_gz, digest, bytes, created_at, tree_digest)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (issue_slug) DO UPDATE SET
             tar_gz = excluded.tar_gz, digest = excluded.digest, bytes = excluded.bytes,
             created_at = excluded.created_at, tree_digest = excluded.tree_digest",
    )
    .bind(&slug)
    .bind(encoded.tarball())
    .bind(encoded.tarball_digest())
    .bind(i64::try_from(encoded.tarball().len()).context("branch pack size")?)
    .bind(&now)
    .bind(tree_digest.as_str())
    .execute(&mut *tx)
    .await
    .context("adopt_draft_branch_launch: copy branch pack")?;

    attach(&mut tx, key, attached).await?;
    tx.commit()
        .await
        .context("adopt_draft_branch_launch: commit")?;
    Ok(AdoptDraftOutcome::Adopted)
}

/// Mint one registered launch. The registry row is re-read `FOR SHARE`, and the launch is refused
/// unless it still serves the schema and holds the revision the endpoint authorized, so the pack
/// copied to the launch is the one its values were validated against.
#[tracing::instrument(name = "db.adopt_playbook_launch", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", key = %key), err)]
pub(crate) async fn adopt_playbook_launch(
    pool: &PgPool,
    key: &str,
    launch: &NewPlaybookLaunch<'_>,
    authorized: PackRevision<'_>,
    attached: &Attached<'_>,
) -> Result<AdoptPlaybookOutcome> {
    let mut tx = pool.begin().await.context("adopt_playbook_launch: begin")?;
    let current = crate::playbooks::registry::lock_revision(&mut tx, launch.playbook).await?;
    let outcome = match current {
        None => AdoptPlaybookOutcome::UnknownPlaybook,
        Some(current) if current.schema_digest != launch.schema_digest => {
            AdoptPlaybookOutcome::SchemaDrifted {
                current: current.schema_digest,
            }
        }
        Some(current) if !current.holds(authorized) => {
            AdoptPlaybookOutcome::Repinned { rev: current.rev }
        }
        Some(_) => {
            if insert_playbook_launch_with(
                &mut tx,
                key,
                launch,
                &crate::playbooks::exposure::Extraction::Absent,
            )
            .await?
            {
                attach(&mut tx, key, attached).await?;
                tx.commit().await.context("adopt_playbook_launch: commit")?;
                return Ok(AdoptPlaybookOutcome::Adopted);
            }
            AdoptPlaybookOutcome::UnknownPlaybook
        }
    };
    tx.rollback()
        .await
        .context("adopt_playbook_launch: rollback")?;
    Ok(outcome)
}

/// A launch's own pack whose exposure the engine refuses to extract.
#[derive(Debug, thiserror::Error)]
#[error("extracting the exposure of launch {key}'s pack: {message}")]
pub struct ExposureRefused {
    key: String,
    message: String,
}

/// The exposure a run of `issue_key` executes under: the launch's ([`launch_exposure`]), else the
/// frozen scope pack's. `None` is absent-legacy or an issue with neither a launch nor a scope.
pub async fn exposure_for_issue(
    pool: &PgPool,
    issue_key: &str,
) -> Result<Result<Option<Exposure>, ExposureRefused>> {
    if let Some(launch) = get_playbook_launch(pool, issue_key).await? {
        return launch_exposure(pool, issue_key, &launch).await;
    }
    Ok(Ok(crate::issues::store::latest_scope_for_issue(
        pool, issue_key,
    )
    .await?
    .and_then(|s| s.exposure)))
}

/// The revision registered launch `issue_key` runs: the pack its `pack_tarballs` row froze, with
/// the registry's source rev only while the registry row still holds that pack. A launch with no
/// frozen pack runs the registry row as it stands.
pub(crate) async fn launch_revision(
    pool: &PgPool,
    issue_key: &str,
    playbook: &str,
) -> Result<crate::secrets::launch::OwnedRevision> {
    let frozen: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT CASE WHEN COALESCE(t.tree_digest = p.tree_digest, t.digest = p.tar_digest)
                     THEN p.rev END,
                COALESCE(t.tree_digest, t.digest)
         FROM pack_tarballs t LEFT JOIN playbooks p ON p.id = $2
         WHERE t.issue_slug = $1",
    )
    .bind(crate::model::sanitize_key(issue_key))
    .bind(playbook)
    .fetch_optional(pool)
    .await
    .context("reading the pack a launch froze")?;
    let (rev, pack) = match frozen {
        Some(frozen) => frozen,
        None => crate::playbooks::registry::get(pool, playbook)
            .await?
            .map(|p| (Some(p.rev), p.tree_digest.map(|t| t.to_string())))
            .unwrap_or_default(),
    };
    Ok(crate::secrets::launch::OwnedRevision::Published { rev, pack })
}

/// The exposure launch `issue_key` runs under: the one its row records, else the registry row's
/// while that row still holds the launch's pack, else the one extracted from the launch's own
/// pack, which is then recorded on the launch row.
pub(crate) async fn launch_exposure(
    pool: &PgPool,
    issue_key: &str,
    launch: &PlaybookLaunch,
) -> Result<Result<Option<Exposure>, ExposureRefused>> {
    use sqlx::Row as _;
    if launch.exposure.is_some() {
        return Ok(Ok(launch.exposure.clone()));
    }
    let row = sqlx::query(
        "SELECT p.exposure,
                COALESCE(t.tree_digest = p.tree_digest, t.digest = p.tar_digest) AS registered
         FROM pack_tarballs t LEFT JOIN playbooks p ON p.id = $2
         WHERE t.issue_slug = $1",
    )
    .bind(crate::model::sanitize_key(issue_key))
    .bind(&launch.playbook)
    .fetch_optional(pool)
    .await
    .context("comparing a launch's pack with its registry row")?;
    let Some(row) = row else {
        return Ok(Ok(crate::playbooks::exposure::registered(
            pool,
            &launch.playbook,
        )
        .await?
        .flatten()));
    };
    if row.try_get::<Option<bool>, _>("registered")? == Some(true) {
        return row
            .try_get::<Option<serde_json::Value>, _>("exposure")?
            .map(Exposure::from_value)
            .transpose()
            .map(Ok);
    }
    let pack = crate::playbooks::packs::materialize_pack(pool, issue_key)
        .await?
        .with_context(|| format!("no stored pack for launch {issue_key}"))?;
    let variant = launch.variant.clone();
    let extracted = tokio::task::spawn_blocking(move || {
        crate::playbooks::exposure::extract(pack.path(), None, variant.as_ref())
    })
    .await
    .context("joining the launch exposure worker")?;
    let exposure = match extracted {
        Ok(exposure) => exposure,
        Err(crate::playbooks::exposure::ExtractError::Refused(message)) => {
            return Ok(Err(ExposureRefused {
                key: issue_key.to_string(),
                message,
            }));
        }
        Err(crate::playbooks::exposure::ExtractError::Internal(e)) => return Err(e),
    };
    sqlx::query(
        "UPDATE playbook_launches SET exposure = $2, exposure_digest = $3
         WHERE key = $1 AND exposure IS NULL",
    )
    .bind(issue_key)
    .bind(exposure.to_value()?)
    .bind(exposure.digest()?)
    .execute(pool)
    .await
    .context("recording a launch's extracted exposure")?;
    Ok(Ok(Some(exposure)))
}

#[cfg(test)]
mod tests {
    use crate::launches::store::*;
    use crate::testing::{launch_playbook as launch, pin_playbook as pin};
    use crucible_contract::pack_tree::PackTree;

    use anyhow::Result;
    use sqlx::PgPool;

    fn exposure_doc(marker: &str) -> serde_json::Value {
        serde_json::json!({"version": 1, "outputs": [{"kind": marker, "count": 1}]})
    }

    /// A registered launch records the registry row's exposure with the pack it copies, so a
    /// later repin moves neither.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_registered_launch_records_its_revisions_exposure(pool: PgPool) -> Result<()> {
        let first = exposure_doc("first-row");
        pin(
            &pool,
            PackTree::from_pairs(&[("crucible.toml", b"a")])?,
            &first,
        )
        .await;
        let launched = launch(&pool, "survey-1").await;
        assert_eq!(
            launched.exposure,
            Some(Exposure::from_value(first.clone())?)
        );

        pin(
            &pool,
            PackTree::from_pairs(&[("crucible.toml", b"b")])?,
            &exposure_doc("second-row"),
        )
        .await;
        let launched = get_playbook_launch(&pool, "survey-1")
            .await?
            .expect("launch");
        assert_eq!(
            launch_exposure(&pool, "survey-1", &launched).await??,
            Some(Exposure::from_value(first)?)
        );
        Ok(())
    }

    /// A launch that records no exposure and whose registry row moved on is read off its own
    /// pack. A pack the engine refuses is a refusal the caller can tell from a failure, and the
    /// launch row stays without an exposure.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_repinned_launch_whose_pack_is_refused_reports_the_refusal(
        pool: PgPool,
    ) -> Result<()> {
        pin(
            &pool,
            PackTree::from_pairs(&[("SCOPE.md", b"no manifest")])?,
            &exposure_doc("first-row"),
        )
        .await;
        launch(&pool, "survey-1").await;
        sqlx::query("UPDATE playbook_launches SET exposure = NULL, exposure_digest = NULL")
            .execute(&pool)
            .await?;
        pin(
            &pool,
            PackTree::from_pairs(&[("crucible.toml", b"b")])?,
            &exposure_doc("second-row"),
        )
        .await;

        let launched = get_playbook_launch(&pool, "survey-1")
            .await?
            .expect("launch");
        assert_eq!(launched.exposure, None);
        let refused = launch_exposure(&pool, "survey-1", &launched)
            .await?
            .expect_err("refused");
        assert!(refused.to_string().contains("survey-1"), "{refused}");
        assert!(
            exposure_for_issue(&pool, "survey-1").await?.is_err(),
            "the issue read reports the same refusal"
        );
        Ok(())
    }

    /// The exposure extracted from a launch's own pack is recorded on the launch row, so the
    /// next read does not extract again.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_extracted_launch_exposure_is_recorded(pool: PgPool) -> Result<()> {
        use crate::testing::fixtures::{PLAYBOOK_PACK_MANIFEST, WORKFLOW_TOPIC_DEPTH};
        pin(
            &pool,
            PackTree::from_pairs(&[
                ("crucible.toml", PLAYBOOK_PACK_MANIFEST.as_bytes()),
                ("workflow.star", WORKFLOW_TOPIC_DEPTH.as_bytes()),
            ])?,
            &exposure_doc("first-row"),
        )
        .await;
        launch(&pool, "survey-1").await;
        sqlx::query("UPDATE playbook_launches SET exposure = NULL, exposure_digest = NULL")
            .execute(&pool)
            .await?;
        pin(
            &pool,
            PackTree::from_pairs(&[("crucible.toml", b"b")])?,
            &exposure_doc("second-row"),
        )
        .await;

        let launched = get_playbook_launch(&pool, "survey-1")
            .await?
            .expect("launch");
        let extracted = launch_exposure(&pool, "survey-1", &launched)
            .await??
            .expect("extracted");
        assert_ne!(extracted, Exposure::from_value(exposure_doc("first-row"))?);
        let recorded = get_playbook_launch(&pool, "survey-1")
            .await?
            .expect("launch");
        assert_eq!(recorded.exposure, Some(extracted));
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn ledger_round_trips_and_rejects_duplicates(pool: PgPool) -> Result<()> {
        assert_eq!(emission_for(&pool, "k", "epic:sha").await?, None);
        record_emission(&pool, "k", "epic:sha", "PROJ-1").await?;
        assert_eq!(
            emission_for(&pool, "k", "epic:sha").await?.as_deref(),
            Some("PROJ-1")
        );
        // Same artifact, different issue key: independent.
        assert_eq!(emission_for(&pool, "other", "epic:sha").await?, None);
        assert!(
            record_emission(&pool, "k", "epic:sha", "PROJ-2")
                .await
                .is_err(),
            "double-record must fail loud"
        );
        Ok(())
    }
}
