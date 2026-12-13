//! Draft Git object persistence and snapshot backfill within the caller's transaction.

use crate::playbooks::pack_trees::{self, PACK_COLS};
use crate::playbooks::packs::Deliverable;
use anyhow::{Context, Result};
use crucible_contract::pack_tree::TreeDigest;
use crucible_vcs::bare_store::{BareRepo, CommitSpec, GitObject, GitObjectKind};
use sqlx::{PgConnection, PgPool, Row};
use std::collections::{BTreeMap, HashSet};

pub const DEFAULT_BRANCH: &str = "main";
pub const DEFAULT_REF: &str = "refs/heads/main";

pub(crate) struct CommitCompilation {
    pub(crate) params_schema: Option<serde_json::Value>,
    pub(crate) schema_digest: Option<String>,
    pub(crate) graph: Option<serde_json::Value>,
    pub(crate) diagnostics: serde_json::Value,
    pub(crate) agent: Option<crate::playbooks::dispatch::PackAgent>,
}

pub(crate) async fn load_repo_state(
    conn: &mut PgConnection,
    draft_id: &str,
) -> Result<(Vec<GitObject>, Vec<(String, String)>)> {
    let obj_rows = sqlx::query(
        "SELECT oid, kind, content FROM draft_git_objects WHERE draft_id = $1 ORDER BY oid",
    )
    .bind(draft_id)
    .fetch_all(&mut *conn)
    .await
    .context("reading draft git objects")?;
    let mut objects = Vec::with_capacity(obj_rows.len());
    for row in obj_rows {
        let oid: String = row.try_get("oid")?;
        let kind_str: String = row.try_get("kind")?;
        let content: Vec<u8> = row.try_get("content")?;
        objects.push(GitObject {
            oid,
            kind: GitObjectKind::try_from(kind_str.as_str())?,
            content,
        });
    }
    let ref_rows = sqlx::query(
        "SELECT ref_name, commit_oid FROM draft_refs WHERE draft_id = $1 ORDER BY ref_name",
    )
    .bind(draft_id)
    .fetch_all(&mut *conn)
    .await
    .context("reading draft git refs")?;
    let mut refs = Vec::with_capacity(ref_rows.len());
    for row in ref_rows {
        refs.push((row.try_get("ref_name")?, row.try_get("commit_oid")?));
    }
    Ok((objects, refs))
}

pub(crate) async fn ensure_initialized(tx: &mut PgConnection, draft_id: &str) -> Result<()> {
    let existing: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM draft_refs WHERE draft_id = $1 LIMIT 1")
            .bind(draft_id)
            .fetch_optional(&mut *tx)
            .await
            .context("checking draft git initialization")?;
    if existing.is_some() {
        return Ok(());
    }

    let rows = sqlx::query(const_format::formatcp!(
        "SELECT version, {PACK_COLS}, params_schema, schema_digest, graph, diagnostics,
                agent_backend, agent_sandbox_image, agent_requirements, core_rev, created_by,
                created_at
         FROM playbook_draft_versions WHERE draft_id = $1 ORDER BY version ASC"
    ))
    .bind(draft_id)
    .fetch_all(&mut *tx)
    .await
    .context("reading draft versions for git backfill")?;
    if rows.is_empty() {
        return Ok(());
    }

    struct VersionBackfill {
        version: i64,
        tree_digest: TreeDigest,
        files: BTreeMap<String, Vec<u8>>,
        params_schema: Option<serde_json::Value>,
        schema_digest: Option<String>,
        graph: Option<serde_json::Value>,
        diagnostics: serde_json::Value,
        agent_backend: Option<String>,
        agent_sandbox_image: Option<String>,
        agent_requirements: Option<serde_json::Value>,
        core_rev: String,
        created_by: Option<String>,
        created_at: String,
    }

    let mut versions = Vec::with_capacity(rows.len());
    for row in &rows {
        let pack_tree = pack_trees::load_row(&mut *tx, row).await?;
        let tree_digest = match row.try_get::<Option<String>, _>("tree_digest")? {
            Some(d) => d.parse().map_err(anyhow::Error::msg)?,
            None => {
                let encoded =
                    pack_trees::EncodedPack::new(pack_tree.clone()).context("encoding backfill")?;
                pack_trees::put_tree(&mut *tx, &encoded).await?
            }
        };
        let files: BTreeMap<String, Vec<u8>> = pack_tree
            .files()
            .iter()
            .map(|(p, b)| (p.as_str().to_string(), b.clone()))
            .collect();
        versions.push(VersionBackfill {
            version: row.try_get("version")?,
            tree_digest,
            files,
            params_schema: row.try_get("params_schema")?,
            schema_digest: row.try_get("schema_digest")?,
            graph: row.try_get("graph")?,
            diagnostics: row.try_get("diagnostics")?,
            agent_backend: row.try_get("agent_backend")?,
            agent_sandbox_image: row.try_get("agent_sandbox_image")?,
            agent_requirements: row.try_get("agent_requirements")?,
            core_rev: row.try_get("core_rev")?,
            created_by: row.try_get("created_by")?,
            created_at: row.try_get("created_at")?,
        });
    }

    struct BackfillInput {
        version: i64,
        files: BTreeMap<String, Vec<u8>>,
        created_by: Option<String>,
        created_at: String,
    }

    let build_inputs: Vec<BackfillInput> = versions
        .iter()
        .map(|v| BackfillInput {
            version: v.version,
            files: v.files.clone(),
            created_by: v.created_by.clone(),
            created_at: v.created_at.clone(),
        })
        .collect();

    let (commit_oids, objects) = tokio::task::spawn_blocking(move || {
        let bare = BareRepo::hydrate(&[], &[], DEFAULT_BRANCH)?;
        let mut oids = Vec::with_capacity(build_inputs.len());
        let mut parent: Option<String> = None;
        for input in &build_inputs {
            let author = input.created_by.as_deref().unwrap_or("crucible");
            let email = format!("{author}@crucible.local");
            let message = format!("version {}", input.version);
            let timestamp_secs = parse_rfc3339_secs(&input.created_at);
            let parents: Vec<&str> = parent.as_deref().into_iter().collect();
            let oid = bare.commit_files(
                DEFAULT_BRANCH,
                &input.files,
                &CommitSpec {
                    author_name: author,
                    author_email: &email,
                    message: &message,
                    parents: &parents,
                    timestamp_secs,
                },
            )?;
            parent = Some(oid.clone());
            oids.push(oid);
        }
        let objects = bare.harvest_new_objects(&HashSet::new())?;
        Ok::<_, anyhow::Error>((oids, objects))
    })
    .await
    .context("joining git backfill worker")??;

    let now = crate::clock::now_rfc3339();
    insert_objects(&mut *tx, draft_id, &objects, &now).await?;

    let mut prev_oid: Option<&str> = None;
    for (v, oid) in versions.iter().zip(commit_oids.iter()) {
        let parents: Vec<&str> = prev_oid.into_iter().collect();
        let parents_json = serde_json::to_value(&parents).context("serializing parent oids")?;
        let msg = format!("version {}", v.version);
        insert_commit(
            &mut *tx,
            &NewCommitRow {
                draft_id,
                commit_oid: oid,
                tree_digest: v.tree_digest.as_str(),
                parents_json: &parents_json,
                message: &msg,
                author: v.created_by.as_deref(),
                params_schema: v.params_schema.as_ref(),
                schema_digest: v.schema_digest.as_deref(),
                graph_json: v.graph.as_ref(),
                diagnostics_json: &v.diagnostics,
                agent_backend: v.agent_backend.as_deref(),
                agent_sandbox_image: v.agent_sandbox_image.as_deref(),
                agent_requirements: v.agent_requirements.as_ref(),
                core_rev: &v.core_rev,
                created_at: &v.created_at,
            },
        )
        .await?;

        sqlx::query(
            "UPDATE playbook_draft_versions SET commit_oid = $3
             WHERE draft_id = $1 AND version = $2",
        )
        .bind(draft_id)
        .bind(v.version)
        .bind(oid)
        .execute(&mut *tx)
        .await
        .context("linking draft version to backfilled commit")?;

        prev_oid = Some(oid.as_str());
    }

    if let (Some(last_v), Some(last_oid)) = (versions.last(), commit_oids.last()) {
        upsert_ref(
            &mut *tx,
            draft_id,
            DEFAULT_REF,
            last_oid,
            last_v.created_by.as_deref(),
            &last_v.created_at,
        )
        .await?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_save_commit(
    tx: &mut PgConnection,
    draft_id: &str,
    branch: &str,
    pack: &Deliverable,
    tree_digest: &TreeDigest,
    compiled: &CommitCompilation,
    core_rev: &str,
    actor: Option<&str>,
    message: &str,
    now: &str,
) -> Result<String> {
    ensure_initialized(&mut *tx, draft_id).await?;
    let ref_name = format!("refs/heads/{branch}");
    let (objects, refs) = load_repo_state(&mut *tx, draft_id).await?;
    let known_oids: HashSet<String> = objects.iter().map(|o| o.oid.clone()).collect();
    let parent_oid = refs
        .iter()
        .find(|(name, _)| name == &ref_name)
        .map(|(_, oid)| oid.clone());

    let files: BTreeMap<String, Vec<u8>> = pack
        .pack()
        .tree()
        .files()
        .iter()
        .map(|(p, b)| (p.as_str().to_string(), b.clone()))
        .collect();
    let branch_owned = branch.to_string();
    let author_owned = actor.unwrap_or("crucible").to_string();
    let message_owned = message.to_string();
    let timestamp_secs = parse_rfc3339_secs(now);
    let parent_for_worker = parent_oid.clone();

    let (commit_oid, new_objects) = tokio::task::spawn_blocking(move || {
        let bare = BareRepo::hydrate(&objects, &refs, DEFAULT_BRANCH)?;
        let email = format!("{author_owned}@crucible.local");
        let parents: Vec<&str> = parent_for_worker.as_deref().into_iter().collect();
        let oid = bare.commit_files(
            &branch_owned,
            &files,
            &CommitSpec {
                author_name: &author_owned,
                author_email: &email,
                message: &message_owned,
                parents: &parents,
                timestamp_secs,
            },
        )?;
        let new_objects = bare.harvest_new_objects(&known_oids)?;
        Ok::<_, anyhow::Error>((oid, new_objects))
    })
    .await
    .context("joining git commit worker")??;

    insert_objects(&mut *tx, draft_id, &new_objects, now).await?;
    let parents_json = serde_json::to_value(parent_oid.as_deref().into_iter().collect::<Vec<_>>())
        .context("serializing parent oids")?;
    let agent_reqs = compiled.agent.as_ref().map(|a| a.requirements_json());
    insert_commit(
        &mut *tx,
        &NewCommitRow {
            draft_id,
            commit_oid: &commit_oid,
            tree_digest: tree_digest.as_str(),
            parents_json: &parents_json,
            message,
            author: actor,
            params_schema: compiled.params_schema.as_ref(),
            schema_digest: compiled.schema_digest.as_deref(),
            graph_json: compiled.graph.as_ref(),
            diagnostics_json: &compiled.diagnostics,
            agent_backend: compiled.agent.as_ref().map(|a| a.backend.as_str()),
            agent_sandbox_image: compiled
                .agent
                .as_ref()
                .and_then(|a| a.sandbox_image.as_deref()),
            agent_requirements: agent_reqs.as_ref(),
            core_rev,
            created_at: now,
        },
    )
    .await?;

    upsert_ref(&mut *tx, draft_id, &ref_name, &commit_oid, actor, now).await?;
    Ok(commit_oid)
}

pub(crate) async fn ensure_initialized_pool(pool: &PgPool, draft_id: &str) -> Result<()> {
    let mut tx = pool.begin().await.context("opening git backfill tx")?;
    ensure_initialized(&mut tx, draft_id).await?;
    tx.commit().await.context("committing git backfill")?;
    Ok(())
}

pub(crate) struct NewCommitRow<'a> {
    pub(crate) draft_id: &'a str,
    pub(crate) commit_oid: &'a str,
    pub(crate) tree_digest: &'a str,
    pub(crate) parents_json: &'a serde_json::Value,
    pub(crate) message: &'a str,
    pub(crate) author: Option<&'a str>,
    pub(crate) params_schema: Option<&'a serde_json::Value>,
    pub(crate) schema_digest: Option<&'a str>,
    pub(crate) graph_json: Option<&'a serde_json::Value>,
    pub(crate) diagnostics_json: &'a serde_json::Value,
    pub(crate) agent_backend: Option<&'a str>,
    pub(crate) agent_sandbox_image: Option<&'a str>,
    pub(crate) agent_requirements: Option<&'a serde_json::Value>,
    pub(crate) core_rev: &'a str,
    pub(crate) created_at: &'a str,
}

pub(crate) async fn insert_commit(tx: &mut PgConnection, row: &NewCommitRow<'_>) -> Result<()> {
    sqlx::query(
        "INSERT INTO draft_commits
             (draft_id, commit_oid, tree_digest, parent_oids, message, author,
              params_schema, schema_digest, graph, diagnostics, agent_backend,
              agent_sandbox_image, agent_requirements, core_rev, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         ON CONFLICT (draft_id, commit_oid) DO NOTHING",
    )
    .bind(row.draft_id)
    .bind(row.commit_oid)
    .bind(row.tree_digest)
    .bind(row.parents_json)
    .bind(row.message)
    .bind(row.author)
    .bind(row.params_schema)
    .bind(row.schema_digest)
    .bind(row.graph_json)
    .bind(row.diagnostics_json)
    .bind(row.agent_backend)
    .bind(row.agent_sandbox_image)
    .bind(row.agent_requirements)
    .bind(row.core_rev)
    .bind(row.created_at)
    .execute(&mut *tx)
    .await
    .context("storing draft commit")?;
    Ok(())
}

pub(crate) async fn insert_objects(
    tx: &mut PgConnection,
    draft_id: &str,
    objects: &[GitObject],
    now: &str,
) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let oids: Vec<&str> = objects.iter().map(|o| o.oid.as_str()).collect();
    let kinds: Vec<&str> = objects.iter().map(|o| o.kind.as_str()).collect();
    let contents: Vec<&[u8]> = objects.iter().map(|o| o.content.as_slice()).collect();
    sqlx::query(
        "INSERT INTO draft_git_objects (draft_id, oid, kind, content, created_at)
         SELECT $1, oid, kind, content, $5
         FROM UNNEST($2::TEXT[], $3::TEXT[], $4::BYTEA[]) AS t(oid, kind, content)
         ON CONFLICT (draft_id, oid) DO NOTHING",
    )
    .bind(draft_id)
    .bind(&oids)
    .bind(&kinds)
    .bind(&contents)
    .bind(now)
    .execute(&mut *tx)
    .await
    .context("storing draft git objects")?;
    Ok(())
}

pub(crate) async fn upsert_ref(
    tx: &mut PgConnection,
    draft_id: &str,
    ref_name: &str,
    commit_oid: &str,
    updated_by: Option<&str>,
    now: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO draft_refs (draft_id, ref_name, commit_oid, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (draft_id, ref_name) DO UPDATE SET
             commit_oid = excluded.commit_oid,
             updated_by = excluded.updated_by,
             updated_at = excluded.updated_at",
    )
    .bind(draft_id)
    .bind(ref_name)
    .bind(commit_oid)
    .bind(updated_by)
    .bind(now)
    .execute(&mut *tx)
    .await
    .context("updating draft git ref")?;
    Ok(())
}

fn parse_rfc3339_secs(ts: &str) -> i64 {
    ts.parse::<jiff::Timestamp>()
        .map(|t| t.as_second())
        .unwrap_or(0)
}
