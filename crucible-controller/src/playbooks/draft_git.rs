//! Postgres-backed git object and ref store for playbook drafts: lazily backfills existing linear
//! `playbook_draft_versions` rows into git commits, records Studio/MCP saves as git commits, and
//! executes `git upload-pack` / `git receive-pack` over hydrated scratch bare repositories.

#![allow(clippy::disallowed_macros)]

use crate::playbooks::drafts::{
    CompiledTree, Diagnostic, DraftError, DraftFiles, MAX_DRAFT_FILE_BYTES, MAX_DRAFT_FILES,
    SavedVersion, compile_tree,
};
use crate::playbooks::pack_trees::{self, PACK_COLS};
use crate::playbooks::packs::Deliverable;
use anyhow::{Context, Result};
use crucible_contract::pack_tree::{EXCLUDED_SEGMENTS, PackFilePath, PackTree, TreeDigest};
use crucible_vcs::bare_store::{BareRepo, CommitSpec, ExtractedEntry, GitObject, GitObjectKind};
use sqlx::{PgConnection, PgPool, Row};
use std::collections::{BTreeMap, HashSet};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

pub const DEFAULT_BRANCH: &str = "main";
pub const DEFAULT_REF: &str = "refs/heads/main";
const MAX_BRANCH_NAME_LEN: usize = 128;

pub fn branch_ref(branch: &str) -> Result<String, DraftError> {
    let trimmed = branch.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_BRANCH_NAME_LEN {
        return Err(DraftError::Invalid(format!(
            "branch name {branch:?} must be 1..={MAX_BRANCH_NAME_LEN} characters"
        )));
    }
    if trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.starts_with('.')
        || trimmed.ends_with('.')
        || trimmed.ends_with(".lock")
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains("@{")
        || trimmed == "@"
        || trimmed.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        return Err(DraftError::Invalid(format!(
            "branch name {branch:?} is not a valid git branch name"
        )));
    }
    Ok(format!("refs/heads/{trimmed}"))
}

/// Summary of one branch on a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftBranch {
    pub name: String,
    pub ref_name: String,
    pub commit_oid: String,
    pub is_default: bool,
    pub compiles: bool,
    pub diagnostics: usize,
    pub updated_by: Option<String>,
    pub updated_at: String,
}

/// Outcome of a `git-receive-pack` Smart HTTP request.
#[derive(Debug)]
pub struct ReceivePackResponse {
    pub body: Vec<u8>,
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
    compiled: &CompiledTree,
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
    let graph_json = compiled
        .graph
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .context("serializing draft graph")?;
    let diagnostics_json =
        serde_json::to_value(&compiled.diagnostics).context("serializing draft diagnostics")?;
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
            graph_json: graph_json.as_ref(),
            diagnostics_json: &diagnostics_json,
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

async fn lock_active_draft(tx: &mut PgConnection, draft_id: &str) -> Result<(), DraftError> {
    let locked: Option<Option<String>> =
        sqlx::query_scalar("SELECT retired_at FROM playbook_drafts WHERE id = $1 FOR UPDATE")
            .bind(draft_id)
            .fetch_optional(&mut *tx)
            .await
            .context("locking draft row")
            .map_err(DraftError::Internal)?;
    match locked {
        None => Err(DraftError::NotFound(format!("no draft {draft_id:?}"))),
        Some(Some(_)) => Err(DraftError::Conflict(format!(
            "draft {draft_id} retired when its graduated pack was imported"
        ))),
        Some(None) => Ok(()),
    }
}

pub async fn list_branches(pool: &PgPool, draft_id: &str) -> Result<Vec<DraftBranch>> {
    ensure_initialized_pool(pool, draft_id).await?;

    let rows = sqlx::query(
        "SELECT r.ref_name, r.commit_oid, r.updated_by, r.updated_at,
                c.schema_digest, c.diagnostics
         FROM draft_refs r
         LEFT JOIN draft_commits c
           ON c.draft_id = r.draft_id AND c.commit_oid = r.commit_oid
         WHERE r.draft_id = $1 AND r.ref_name LIKE 'refs/heads/%'
         ORDER BY (r.ref_name = 'refs/heads/main') DESC, r.ref_name ASC",
    )
    .bind(draft_id)
    .fetch_all(pool)
    .await
    .context("listing draft branches")?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let ref_name: String = row.try_get("ref_name")?;
        let name = ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(&ref_name)
            .to_string();
        let schema_digest: Option<String> = row.try_get("schema_digest")?;
        let diagnostics: Option<serde_json::Value> = row.try_get("diagnostics")?;
        let diag_vec: Vec<Diagnostic> = diagnostics
            .map(serde_json::from_value)
            .transpose()
            .context("decoding branch diagnostics")?
            .unwrap_or_default();
        out.push(DraftBranch {
            is_default: name == DEFAULT_BRANCH,
            name,
            ref_name,
            commit_oid: row.try_get("commit_oid")?,
            compiles: schema_digest.is_some(),
            diagnostics: diag_vec.len(),
            updated_by: row.try_get("updated_by")?,
            updated_at: row.try_get("updated_at")?,
        });
    }
    Ok(out)
}

pub async fn create_branch(
    pool: &PgPool,
    draft_id: &str,
    name: &str,
    from_branch: Option<&str>,
    actor: Option<&str>,
) -> Result<DraftBranch, DraftError> {
    let target_ref = branch_ref(name)?;
    let source_ref = branch_ref(from_branch.unwrap_or(DEFAULT_BRANCH))?;

    let mut tx = pool
        .begin()
        .await
        .context("opening create branch transaction")
        .map_err(DraftError::Internal)?;
    lock_active_draft(&mut tx, draft_id).await?;

    ensure_initialized(&mut tx, draft_id)
        .await
        .map_err(DraftError::Internal)?;
    let source_oid: Option<String> = sqlx::query_scalar(
        "SELECT commit_oid FROM draft_refs WHERE draft_id = $1 AND ref_name = $2",
    )
    .bind(draft_id)
    .bind(&source_ref)
    .fetch_optional(&mut *tx)
    .await
    .context("looking up source branch")
    .map_err(DraftError::Internal)?;
    let Some(commit_oid) = source_oid else {
        return Err(DraftError::NotFound(format!(
            "draft {draft_id} has no branch {:?}",
            from_branch.unwrap_or(DEFAULT_BRANCH)
        )));
    };

    let now = crate::clock::now_rfc3339();
    let inserted = sqlx::query(
        "INSERT INTO draft_refs (draft_id, ref_name, commit_oid, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (draft_id, ref_name) DO NOTHING",
    )
    .bind(draft_id)
    .bind(&target_ref)
    .bind(&commit_oid)
    .bind(actor)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .context("creating draft branch")
    .map_err(DraftError::Internal)?
    .rows_affected();
    if inserted == 0 {
        return Err(DraftError::Conflict(format!(
            "branch {name:?} already exists on draft {draft_id}"
        )));
    }

    let commit_meta: Option<(Option<String>, serde_json::Value)> = sqlx::query_as(
        "SELECT schema_digest, diagnostics FROM draft_commits
         WHERE draft_id = $1 AND commit_oid = $2",
    )
    .bind(draft_id)
    .bind(&commit_oid)
    .fetch_optional(&mut *tx)
    .await
    .context("reading branch commit summary")
    .map_err(DraftError::Internal)?;
    tx.commit()
        .await
        .context("committing draft branch creation")
        .map_err(DraftError::Internal)?;

    let (compiles, diagnostics) = match commit_meta {
        Some((schema, diags)) => {
            let parsed: Vec<Diagnostic> = serde_json::from_value(diags)
                .context("decoding branch diagnostics")
                .map_err(DraftError::Internal)?;
            (schema.is_some(), parsed.len())
        }
        None => (false, 0),
    };
    let clean_name = target_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(name)
        .to_string();
    Ok(DraftBranch {
        is_default: clean_name == DEFAULT_BRANCH,
        name: clean_name,
        ref_name: target_ref,
        commit_oid,
        compiles,
        diagnostics,
        updated_by: actor.map(str::to_string),
        updated_at: now,
    })
}

pub async fn delete_branch(pool: &PgPool, draft_id: &str, name: &str) -> Result<(), DraftError> {
    let target_ref = branch_ref(name)?;
    if target_ref == DEFAULT_REF {
        return Err(DraftError::Conflict(
            "cannot delete protected default branch main".to_string(),
        ));
    }
    let deleted = sqlx::query("DELETE FROM draft_refs WHERE draft_id = $1 AND ref_name = $2")
        .bind(draft_id)
        .bind(&target_ref)
        .execute(pool)
        .await
        .context("deleting draft branch")
        .map_err(DraftError::Internal)?
        .rows_affected();
    if deleted == 0 {
        return Err(DraftError::NotFound(format!(
            "draft {draft_id} has no branch {name:?}"
        )));
    }
    Ok(())
}

pub async fn branch_files(
    pool: &PgPool,
    draft_id: &str,
    branch: &str,
) -> Result<Option<DraftFiles>, DraftError> {
    let ref_name = branch_ref(branch)?;
    ensure_initialized_pool(pool, draft_id)
        .await
        .map_err(DraftError::Internal)?;

    let row = sqlx::query(
        "SELECT r.commit_oid, c.tree_digest, c.author, c.created_at, c.diagnostics,
                (SELECT MAX(v.version) FROM playbook_draft_versions v
                 WHERE v.draft_id = r.draft_id AND v.commit_oid = r.commit_oid) AS version
         FROM draft_refs r
         JOIN draft_commits c
           ON c.draft_id = r.draft_id AND c.commit_oid = r.commit_oid
         WHERE r.draft_id = $1 AND r.ref_name = $2",
    )
    .bind(draft_id)
    .bind(&ref_name)
    .fetch_optional(pool)
    .await
    .context("reading draft branch head")
    .map_err(DraftError::Internal)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let digest_str: String = row
        .try_get("tree_digest")
        .map_err(|e| DraftError::Internal(e.into()))?;
    let digest: TreeDigest = digest_str
        .parse()
        .map_err(|e: String| DraftError::Internal(anyhow::anyhow!(e)))?;
    let tree = pack_trees::get_tree(pool, &digest)
        .await
        .map_err(DraftError::Internal)?
        .ok_or_else(|| DraftError::Internal(anyhow::anyhow!("pack tree {digest} is not stored")))?;
    let diagnostics: serde_json::Value = row
        .try_get("diagnostics")
        .map_err(|e| DraftError::Internal(e.into()))?;
    let diagnostics: Vec<Diagnostic> = serde_json::from_value(diagnostics)
        .context("decoding branch diagnostics")
        .map_err(DraftError::Internal)?;
    let mut text = BTreeMap::new();
    for (path, bytes) in tree.files() {
        if let Ok(s) = std::str::from_utf8(bytes) {
            text.insert(path.as_str().to_string(), s.to_string());
        }
    }
    Ok(Some(DraftFiles {
        version: row
            .try_get::<Option<i64>, _>("version")
            .map_err(|e| DraftError::Internal(e.into()))?
            .unwrap_or(0),
        saved_by: row
            .try_get("author")
            .map_err(|e| DraftError::Internal(e.into()))?,
        saved_at: row
            .try_get("created_at")
            .map_err(|e| DraftError::Internal(e.into()))?,
        diagnostics,
        files: text,
    }))
}

pub async fn branch_preview(
    pool: &PgPool,
    draft_id: &str,
    branch: &str,
) -> Result<Option<SavedVersion>, DraftError> {
    let ref_name = branch_ref(branch)?;
    ensure_initialized_pool(pool, draft_id)
        .await
        .map_err(DraftError::Internal)?;

    let row = sqlx::query(
        "SELECT r.commit_oid, c.author, c.created_at, c.params_schema, c.schema_digest,
                c.graph, c.diagnostics, c.agent_backend, c.agent_sandbox_image,
                c.agent_requirements,
                (SELECT MAX(v.version) FROM playbook_draft_versions v
                 WHERE v.draft_id = r.draft_id AND v.commit_oid = r.commit_oid) AS version
         FROM draft_refs r
         JOIN draft_commits c
           ON c.draft_id = r.draft_id AND c.commit_oid = r.commit_oid
         WHERE r.draft_id = $1 AND r.ref_name = $2",
    )
    .bind(draft_id)
    .bind(&ref_name)
    .fetch_optional(pool)
    .await
    .context("reading draft branch preview")
    .map_err(DraftError::Internal)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let graph: Option<serde_json::Value> = row
        .try_get("graph")
        .map_err(|e| DraftError::Internal(e.into()))?;
    let diagnostics: serde_json::Value = row
        .try_get("diagnostics")
        .map_err(|e| DraftError::Internal(e.into()))?;
    Ok(Some(SavedVersion {
        version: row
            .try_get::<Option<i64>, _>("version")
            .map_err(|e| DraftError::Internal(e.into()))?
            .unwrap_or(0),
        saved_by: row
            .try_get("author")
            .map_err(|e| DraftError::Internal(e.into()))?,
        saved_at: row
            .try_get("created_at")
            .map_err(|e| DraftError::Internal(e.into()))?,
        params_schema: row
            .try_get("params_schema")
            .map_err(|e| DraftError::Internal(e.into()))?,
        schema_digest: row
            .try_get("schema_digest")
            .map_err(|e| DraftError::Internal(e.into()))?,
        graph: graph
            .map(serde_json::from_value)
            .transpose()
            .context("decoding branch graph")
            .map_err(DraftError::Internal)?,
        diagnostics: serde_json::from_value(diagnostics)
            .context("decoding branch diagnostics")
            .map_err(DraftError::Internal)?,
        agent: crate::playbooks::dispatch::agent_from_row(&row).map_err(DraftError::Internal)?,
    }))
}

pub async fn save_branch(
    pool: &PgPool,
    draft_id: &str,
    branch: &str,
    files: BTreeMap<String, String>,
    actor: Option<&str>,
    base_commit: Option<&str>,
    message: Option<&str>,
) -> Result<(String, SavedVersion), DraftError> {
    let ref_name = branch_ref(branch)?;
    let clean_branch = ref_name.strip_prefix("refs/heads/").unwrap_or(branch);
    let entries: Vec<ExtractedEntry> = files
        .into_iter()
        .map(|(path, content)| ExtractedEntry {
            path,
            content: content.into_bytes(),
            is_symlink: false,
            is_submodule: false,
        })
        .collect();
    let (pack, compiled, _) = tokio::task::spawn_blocking(move || {
        validate_and_compile_entries(&entries).map_err(DraftError::Invalid)
    })
    .await
    .context("joining branch compile worker")
    .map_err(DraftError::Internal)??;

    let core_rev = crate::playbooks::registry::core_rev().map_err(DraftError::Internal)?;
    let now = crate::clock::now_rfc3339();
    let commit_msg = message
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("save on {clean_branch}"));

    let mut tx = pool
        .begin()
        .await
        .context("opening branch save transaction")
        .map_err(DraftError::Internal)?;
    lock_active_draft(&mut tx, draft_id).await?;
    ensure_initialized(&mut tx, draft_id)
        .await
        .map_err(DraftError::Internal)?;
    let current_oid: Option<String> = sqlx::query_scalar(
        "SELECT commit_oid FROM draft_refs WHERE draft_id = $1 AND ref_name = $2",
    )
    .bind(draft_id)
    .bind(&ref_name)
    .fetch_optional(&mut *tx)
    .await
    .context("reading current branch tip")
    .map_err(DraftError::Internal)?;
    let Some(current_oid) = current_oid else {
        return Err(DraftError::NotFound(format!(
            "draft {draft_id} has no branch {clean_branch:?}"
        )));
    };
    if let Some(expected) = base_commit
        && expected != current_oid
    {
        return Err(DraftError::Conflict(format!(
            "branch {clean_branch} moved from {expected} to {current_oid}; reload before saving"
        )));
    }

    let tree_digest = pack_trees::put_tree(&mut tx, pack.pack())
        .await
        .map_err(DraftError::Internal)?;
    let commit_oid = record_save_commit(
        &mut tx,
        draft_id,
        clean_branch,
        &pack,
        &tree_digest,
        &compiled,
        &core_rev,
        actor,
        &commit_msg,
        &now,
    )
    .await
    .map_err(DraftError::Internal)?;

    sqlx::query("UPDATE playbook_drafts SET updated_at = $2 WHERE id = $1")
        .bind(draft_id)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .context("stamping draft updated_at")
        .map_err(DraftError::Internal)?;
    tx.commit()
        .await
        .context("committing branch save")
        .map_err(DraftError::Internal)?;

    Ok((
        commit_oid,
        SavedVersion {
            version: 0,
            saved_by: actor.map(str::to_string),
            saved_at: now,
            params_schema: compiled.params_schema,
            schema_digest: compiled.schema_digest,
            graph: compiled.graph,
            diagnostics: compiled.diagnostics,
            agent: compiled.agent,
        },
    ))
}

pub async fn branch_launch_head(
    pool: &PgPool,
    draft_id: &str,
    branch: &str,
) -> Result<Option<(String, TreeDigest, crate::playbooks::drafts::LatestVersion)>, DraftError> {
    let ref_name = branch_ref(branch)?;
    ensure_initialized_pool(pool, draft_id)
        .await
        .map_err(DraftError::Internal)?;

    let row = sqlx::query(
        "SELECT r.commit_oid, c.tree_digest, c.params_schema, c.schema_digest,
                c.agent_backend, c.agent_sandbox_image, c.agent_requirements,
                (SELECT MAX(v.version) FROM playbook_draft_versions v
                 WHERE v.draft_id = r.draft_id AND v.commit_oid = r.commit_oid) AS version
         FROM draft_refs r
         JOIN draft_commits c
           ON c.draft_id = r.draft_id AND c.commit_oid = r.commit_oid
         WHERE r.draft_id = $1 AND r.ref_name = $2",
    )
    .bind(draft_id)
    .bind(&ref_name)
    .fetch_optional(pool)
    .await
    .context("reading draft branch launch head")
    .map_err(DraftError::Internal)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let commit_oid: String = row
        .try_get("commit_oid")
        .map_err(|e| DraftError::Internal(e.into()))?;
    let digest_str: String = row
        .try_get("tree_digest")
        .map_err(|e| DraftError::Internal(e.into()))?;
    let tree_digest: TreeDigest = digest_str
        .parse()
        .map_err(|e: String| DraftError::Internal(anyhow::anyhow!(e)))?;
    let latest = crate::playbooks::drafts::LatestVersion {
        version: row
            .try_get::<Option<i64>, _>("version")
            .map_err(|e| DraftError::Internal(e.into()))?
            .unwrap_or(0),
        params_schema: row
            .try_get("params_schema")
            .map_err(|e| DraftError::Internal(e.into()))?,
        schema_digest: row
            .try_get("schema_digest")
            .map_err(|e| DraftError::Internal(e.into()))?,
        agent: crate::playbooks::dispatch::agent_from_row(&row).map_err(DraftError::Internal)?,
    };
    Ok(Some((commit_oid, tree_digest, latest)))
}

pub async fn advertise_refs(
    pool: &PgPool,
    draft_id: &str,
    service: &str,
) -> Result<Vec<u8>, DraftError> {
    let subcmd = service_subcmd(service)?;
    let bare = hydrate_for_read(pool, draft_id).await?;
    let output = run_git_rpc(bare.path(), subcmd, &["--advertise-refs"], &[]).await?;
    let mut body = Vec::with_capacity(output.len() + 64);
    let header_line = format!("# service={service}\n");
    write_pkt_line(&mut body, header_line.as_bytes());
    body.extend_from_slice(b"0000");
    body.extend_from_slice(&output);
    Ok(body)
}

pub async fn upload_pack(
    pool: &PgPool,
    draft_id: &str,
    request_body: &[u8],
) -> Result<Vec<u8>, DraftError> {
    let bare = hydrate_for_read(pool, draft_id).await?;
    run_git_rpc(bare.path(), "upload-pack", &[], request_body).await
}

pub async fn receive_pack(
    pool: &PgPool,
    draft_id: &str,
    request_body: &[u8],
    actor: Option<&str>,
) -> Result<ReceivePackResponse, DraftError> {
    let sideband = request_wants_sideband(request_body);

    let mut tx = pool
        .begin()
        .await
        .context("opening git receive-pack transaction")
        .map_err(DraftError::Internal)?;
    lock_active_draft(&mut tx, draft_id).await?;

    ensure_initialized(&mut tx, draft_id)
        .await
        .map_err(DraftError::Internal)?;
    let (objects, refs) = load_repo_state(&mut tx, draft_id)
        .await
        .map_err(DraftError::Internal)?;
    let known_oids: HashSet<String> = objects.iter().map(|o| o.oid.clone()).collect();
    let old_refs: BTreeMap<String, String> = refs.iter().cloned().collect();

    let bare =
        tokio::task::spawn_blocking(move || BareRepo::hydrate(&objects, &refs, DEFAULT_BRANCH))
            .await
            .context("joining git hydrate worker")
            .map_err(DraftError::Internal)?
            .map_err(DraftError::Internal)?;

    let git_stdout = run_git_rpc(bare.path(), "receive-pack", &[], request_body).await?;

    struct EvaluatedTip {
        ref_name: Option<String>,
        commit_oid: String,
        info: crucible_vcs::bare_store::CommitInfo,
        pack: Deliverable,
        compiled: CompiledTree,
        declared_blueprints: Option<Vec<crate::secrets::SecretName>>,
    }

    enum PushCheck {
        Accepted {
            new_objects: Vec<GitObject>,
            updated: Vec<EvaluatedTip>,
            deleted_refs: Vec<String>,
        },
        Rejected {
            failures: Vec<(String, String)>,
        },
    }

    let old_refs_for_check = old_refs.clone();
    let check = tokio::task::spawn_blocking(move || -> Result<PushCheck> {
        let new_refs = bare.list_refs()?;
        let mut failures: Vec<(String, String)> = Vec::new();
        let mut deleted_refs = Vec::new();
        if let Err(error) = bare.check_new_object_budget(&known_oids, crucible_vcs::bare_store::ObjectBudget {
            objects: 16_384,
            bytes: 64 * 1024 * 1024,
        }) {
            let reason = format!("{error:#}");
            let failures = new_refs.iter().filter(|(name, oid)| old_refs_for_check.get(*name) != Some(*oid))
                .map(|(name, _)| (name.clone(), reason.clone())).collect();
            return Ok(PushCheck::Rejected { failures });
        }

        for (ref_name, old_oid) in &old_refs_for_check {
            if !new_refs.contains_key(ref_name) {
                if ref_name == DEFAULT_REF {
                    failures.push((
                        ref_name.clone(),
                        "cannot delete protected default branch main".to_string(),
                    ));
                } else {
                    deleted_refs.push(ref_name.clone());
                }
            } else if ref_name == DEFAULT_REF {
                let new_oid = &new_refs[ref_name];
                if new_oid != old_oid && !bare.is_ancestor(old_oid, new_oid)? {
                    failures.push((
                        ref_name.clone(),
                        "non-fast-forward updates to main are prohibited; push to a feature branch or rebase".to_string(),
                    ));
                }
            }
        }

        let new_objects = bare.harvest_new_objects(&known_oids)?;
        let commits: Vec<_> = new_objects.iter().filter(|object| object.kind == GitObjectKind::Commit).collect();
        let reject_history = |reason: String| PushCheck::Rejected {
            failures: new_refs.iter().filter(|(name, oid)| old_refs_for_check.get(*name) != Some(*oid))
                .map(|(name, _)| (name.clone(), reason.clone())).collect(),
        };
        if commits.len() > 128 {
            return Ok(reject_history(format!("push introduces {} commits; the limit is 128", commits.len())));
        }
        if new_refs.len() > 256 {
            return Ok(reject_history(format!("draft would have {} refs; the limit is 256", new_refs.len())));
        }
        let mut updated = Vec::new();
        for (ref_name, new_oid) in &new_refs {
            if old_refs_for_check.get(ref_name) == Some(new_oid) {
                continue;
            }
            if !ref_name.starts_with("refs/heads/") && !ref_name.starts_with("refs/tags/") {
                failures.push((
                    ref_name.clone(),
                    "only refs/heads/* and refs/tags/* may be pushed".to_string(),
                ));
                continue;
            }
            let info = match bare.commit_info(new_oid) {
                Ok(info) => info,
                Err(e) => {
                    failures.push((ref_name.clone(), format!("not a valid commit: {e}")));
                    continue;
                }
            };
            let entries = match bare.extract_tree(new_oid, crucible_vcs::bare_store::TreeBudget {
                entries: 16_384,
                bytes: MAX_DRAFT_FILES * MAX_DRAFT_FILE_BYTES,
                depth: 64,
            }) {
                Ok(e) => e,
                Err(e) => {
                    failures.push((ref_name.clone(), format!("failed to read commit tree: {e}")));
                    continue;
                }
            };
            let (pack, compiled, declared_blueprints) = match validate_and_compile_entries(&entries) {
                Ok(v) => v,
                Err(reason) => {
                    failures.push((ref_name.clone(), reason));
                    continue;
                }
            };
            updated.push(EvaluatedTip {
                ref_name: Some(ref_name.clone()),
                commit_oid: new_oid.clone(),
                info,
                pack,
                compiled,
                declared_blueprints,
            });
        }

        if !failures.is_empty() {
            for ref_name in updated.iter().filter_map(|tip| tip.ref_name.as_ref()).chain(deleted_refs.iter()) {
                if !failures.iter().any(|(failed, _)| failed == ref_name) {
                    failures.push((ref_name.clone(), "push refused because another ref failed validation".to_string()));
                }
            }
            return Ok(PushCheck::Rejected { failures });
        }
        for object in commits {
            if updated.iter().any(|tip| tip.commit_oid == object.oid) { continue; }
            let info = bare.commit_info(&object.oid)?;
            let entries = match bare.extract_tree(&object.oid, crucible_vcs::bare_store::TreeBudget {
                entries: 16_384, bytes: MAX_DRAFT_FILES * MAX_DRAFT_FILE_BYTES, depth: 64,
            }) {
                Ok(entries) => entries,
                Err(error) => return Ok(reject_history(format!("commit {}: {error:#}", object.oid))),
            };
            let (pack, compiled, declared_blueprints) = match validate_and_compile_entries(&entries) {
                Ok(result) => result,
                Err(reason) => return Ok(reject_history(format!("commit {}: {reason}", object.oid))),
            };
            updated.push(EvaluatedTip { ref_name: None, commit_oid: object.oid.clone(), info, pack, compiled, declared_blueprints });
        }
        Ok(PushCheck::Accepted {
            new_objects,
            updated,
            deleted_refs,
        })
    })
    .await
    .context("joining git push validation worker")
    .map_err(DraftError::Internal)?
    .map_err(DraftError::Internal)?;

    match check {
        PushCheck::Rejected { failures } => {
            tx.rollback().await.ok();
            let body = build_rejection_response(&failures, sideband);
            Ok(ReceivePackResponse { body })
        }
        PushCheck::Accepted {
            new_objects,
            updated,
            deleted_refs,
        } => {
            let now = crate::clock::now_rfc3339();
            let core_rev = crate::playbooks::registry::core_rev().map_err(DraftError::Internal)?;
            insert_objects(&mut tx, draft_id, &new_objects, &now)
                .await
                .map_err(DraftError::Internal)?;

            let mut sideband_lines = Vec::new();
            for tip in &updated {
                let tree_digest = pack_trees::put_tree(&mut tx, tip.pack.pack())
                    .await
                    .map_err(DraftError::Internal)?;
                let parents_json = serde_json::to_value(&tip.info.parents)
                    .context("serializing pushed commit parents")
                    .map_err(DraftError::Internal)?;
                let graph_json = tip
                    .compiled
                    .graph
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()
                    .context("serializing pushed commit graph")
                    .map_err(DraftError::Internal)?;
                let diagnostics_json = serde_json::to_value(&tip.compiled.diagnostics)
                    .context("serializing pushed commit diagnostics")
                    .map_err(DraftError::Internal)?;
                let author = actor.or_else(|| {
                    (!tip.info.author_name.is_empty()).then_some(tip.info.author_name.as_str())
                });
                let agent_reqs = tip.compiled.agent.as_ref().map(|a| a.requirements_json());
                insert_commit(
                    &mut tx,
                    &NewCommitRow {
                        draft_id,
                        commit_oid: &tip.commit_oid,
                        tree_digest: tree_digest.as_str(),
                        parents_json: &parents_json,
                        message: tip.info.message.trim_end(),
                        author,
                        params_schema: tip.compiled.params_schema.as_ref(),
                        schema_digest: tip.compiled.schema_digest.as_deref(),
                        graph_json: graph_json.as_ref(),
                        diagnostics_json: &diagnostics_json,
                        agent_backend: tip.compiled.agent.as_ref().map(|a| a.backend.as_str()),
                        agent_sandbox_image: tip
                            .compiled
                            .agent
                            .as_ref()
                            .and_then(|a| a.sandbox_image.as_deref()),
                        agent_requirements: agent_reqs.as_ref(),
                        core_rev: &core_rev,
                        created_at: &now,
                    },
                )
                .await
                .map_err(DraftError::Internal)?;

                let Some(ref_name) = tip.ref_name.as_deref() else {
                    continue;
                };
                upsert_ref(&mut tx, draft_id, ref_name, &tip.commit_oid, author, &now)
                    .await
                    .map_err(DraftError::Internal)?;

                if ref_name == DEFAULT_REF {
                    let current: i64 = sqlx::query_scalar(
                        "SELECT COALESCE(MAX(version), 0) FROM playbook_draft_versions WHERE draft_id = $1",
                    )
                    .bind(draft_id)
                    .fetch_one(&mut *tx)
                    .await
                    .context("reading latest draft version for push")
                    .map_err(DraftError::Internal)?;
                    let next_version = current + 1;
                    sqlx::query(
                        "INSERT INTO playbook_draft_versions
                             (draft_id, version, tar_gz, tar_digest, tar_bytes, params_schema,
                              schema_digest, graph, diagnostics, agent_backend, agent_sandbox_image,
                              core_rev, created_by, created_at, agent_requirements, tree_digest,
                              commit_oid)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
                    )
                    .bind(draft_id)
                    .bind(next_version)
                    .bind(tip.pack.tarball())
                    .bind(tip.pack.tarball_digest())
                    .bind(
                        i64::try_from(tip.pack.tarball().len())
                            .context("pushed pack size")
                            .map_err(DraftError::Internal)?,
                    )
                    .bind(&tip.compiled.params_schema)
                    .bind(&tip.compiled.schema_digest)
                    .bind(&graph_json)
                    .bind(&diagnostics_json)
                    .bind(tip.compiled.agent.as_ref().map(|a| a.backend.clone()))
                    .bind(
                        tip.compiled
                            .agent
                            .as_ref()
                            .and_then(|a| a.sandbox_image.clone()),
                    )
                    .bind(&core_rev)
                    .bind(author)
                    .bind(&now)
                    .bind(tip.compiled.agent.as_ref().map(|a| a.requirements_json()))
                    .bind(tree_digest.as_str())
                    .bind(&tip.commit_oid)
                    .execute(&mut *tx)
                    .await
                    .context("storing pushed draft version")
                    .map_err(DraftError::Internal)?;

                    if tip.compiled.schema_digest.is_some() {
                        sqlx::query(
                            "UPDATE playbook_standing_launches
                             SET eligible_draft_version = $2, updated_at = $3
                             WHERE target_kind = 'draft_head' AND playbook = $1
                               AND (draft_ref IS NULL OR draft_ref = 'main')",
                        )
                        .bind(draft_id)
                        .bind(next_version)
                        .bind(&now)
                        .execute(&mut *tx)
                        .await
                        .context("advancing draft-head schedule eligibility on push")
                        .map_err(DraftError::Internal)?;
                    }
                    if let Some(declared) = &tip.declared_blueprints {
                        crate::playbooks::blueprints::drop_undeclared(&mut tx, draft_id, declared)
                            .await
                            .map_err(DraftError::Internal)?;
                    }
                }

                let short_ref = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
                if tip.compiled.diagnostics.is_empty() {
                    sideband_lines.push(format!(
                        "crucible: {short_ref} compiled cleanly ({tree_digest})"
                    ));
                } else {
                    sideband_lines.push(format!(
                        "crucible: {short_ref} saved with {} diagnostic(s):",
                        tip.compiled.diagnostics.len()
                    ));
                    for d in &tip.compiled.diagnostics {
                        match (&d.file, d.line, d.col) {
                            (Some(f), Some(l), Some(c)) => {
                                sideband_lines.push(format!("  {f}:{l}:{c}: {}", d.message));
                            }
                            (Some(f), _, _) => {
                                sideband_lines.push(format!("  {f}: {}", d.message));
                            }
                            _ => sideband_lines.push(format!("  {}", d.message)),
                        }
                    }
                }
            }

            for deleted in &deleted_refs {
                sqlx::query("DELETE FROM draft_refs WHERE draft_id = $1 AND ref_name = $2")
                    .bind(draft_id)
                    .bind(deleted)
                    .execute(&mut *tx)
                    .await
                    .context("deleting draft ref")
                    .map_err(DraftError::Internal)?;
            }

            if !updated.is_empty() || !deleted_refs.is_empty() {
                sqlx::query("UPDATE playbook_drafts SET updated_at = $2 WHERE id = $1")
                    .bind(draft_id)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .context("stamping draft updated_at on push")
                    .map_err(DraftError::Internal)?;
            }

            tx.commit()
                .await
                .context("committing git receive-pack")
                .map_err(DraftError::Internal)?;

            let body = if sideband && !sideband_lines.is_empty() {
                inject_sideband_messages(&git_stdout, &sideband_lines)
            } else {
                git_stdout
            };
            Ok(ReceivePackResponse { body })
        }
    }
}

async fn hydrate_for_read(pool: &PgPool, draft_id: &str) -> Result<BareRepo, DraftError> {
    let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM playbook_drafts WHERE id = $1")
        .bind(draft_id)
        .fetch_optional(pool)
        .await
        .context("checking draft existence for git read")
        .map_err(DraftError::Internal)?;
    if exists.is_none() {
        return Err(DraftError::NotFound(format!("no draft {draft_id:?}")));
    }

    let has_refs: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM draft_refs WHERE draft_id = $1 LIMIT 1")
            .bind(draft_id)
            .fetch_optional(pool)
            .await
            .context("checking draft git refs")
            .map_err(DraftError::Internal)?;
    if has_refs.is_none() {
        let mut tx = pool
            .begin()
            .await
            .context("opening draft backfill transaction")
            .map_err(DraftError::Internal)?;
        sqlx::query("SELECT 1 FROM playbook_drafts WHERE id = $1 FOR UPDATE")
            .bind(draft_id)
            .fetch_optional(&mut *tx)
            .await
            .context("locking draft for backfill")
            .map_err(DraftError::Internal)?;
        ensure_initialized(&mut tx, draft_id)
            .await
            .map_err(DraftError::Internal)?;
        tx.commit()
            .await
            .context("committing draft backfill")
            .map_err(DraftError::Internal)?;
    }

    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for git read")
        .map_err(DraftError::Internal)?;
    let (objects, refs) = load_repo_state(&mut conn, draft_id)
        .await
        .map_err(DraftError::Internal)?;
    tokio::task::spawn_blocking(move || BareRepo::hydrate(&objects, &refs, DEFAULT_BRANCH))
        .await
        .context("joining git hydrate worker")
        .map_err(DraftError::Internal)?
        .map_err(DraftError::Internal)
}

fn validate_and_compile_entries(
    entries: &[ExtractedEntry],
) -> Result<
    (
        Deliverable,
        CompiledTree,
        Option<Vec<crate::secrets::SecretName>>,
    ),
    String,
> {
    if entries.is_empty() {
        return Err("a draft holds at least one file".to_string());
    }
    if entries.len() > MAX_DRAFT_FILES {
        return Err(format!(
            "a draft holds at most {MAX_DRAFT_FILES} files, not {}",
            entries.len()
        ));
    }
    let mut files = BTreeMap::new();
    let mut manifest_text = None;
    for entry in entries {
        if entry.is_symlink {
            return Err(format!("{} is a symlink, which a pack refuses", entry.path));
        }
        if entry.is_submodule {
            return Err(format!(
                "{} is a git submodule, which a pack refuses",
                entry.path
            ));
        }
        let pack_path: PackFilePath = entry
            .path
            .parse()
            .map_err(|_| format!("{:?} is not a relative path inside the pack", entry.path))?;
        if pack_path.is_excluded() {
            return Err(format!(
                "{} is under {}, which a pack never carries",
                entry.path,
                EXCLUDED_SEGMENTS.join(", ")
            ));
        }
        if entry.content.len() > MAX_DRAFT_FILE_BYTES {
            return Err(format!(
                "{} is {} bytes, over the {MAX_DRAFT_FILE_BYTES}-byte per-file limit",
                entry.path,
                entry.content.len()
            ));
        }
        if entry.path == crate::playbooks::packs::MANIFEST {
            manifest_text = std::str::from_utf8(&entry.content).ok().map(str::to_string);
        }
        files.insert(pack_path, entry.content.clone());
    }

    let tree = PackTree::new(files).map_err(|e| e.to_string())?;
    let scratch = tempfile::tempdir().map_err(|e| format!("creating compile scratch dir: {e}"))?;
    let root = scratch.path().join("pack");
    crate::playbooks::packs::write_tree(&tree, &root)
        .map_err(|e| format!("materializing pushed pack: {e}"))?;
    let deliverable = crate::playbooks::packs::deliverable(&root).map_err(|e| e.to_string())?;
    let compiled = compile_tree(&root);
    let declared = match manifest_text {
        Some(manifest) => crate::playbooks::blueprints::declared_anywhere(&manifest).ok(),
        None => Some(Vec::new()),
    };
    Ok((deliverable, compiled, declared))
}

struct NewCommitRow<'a> {
    draft_id: &'a str,
    commit_oid: &'a str,
    tree_digest: &'a str,
    parents_json: &'a serde_json::Value,
    message: &'a str,
    author: Option<&'a str>,
    params_schema: Option<&'a serde_json::Value>,
    schema_digest: Option<&'a str>,
    graph_json: Option<&'a serde_json::Value>,
    diagnostics_json: &'a serde_json::Value,
    agent_backend: Option<&'a str>,
    agent_sandbox_image: Option<&'a str>,
    agent_requirements: Option<&'a serde_json::Value>,
    core_rev: &'a str,
    created_at: &'a str,
}

async fn insert_commit(tx: &mut PgConnection, row: &NewCommitRow<'_>) -> Result<()> {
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

async fn insert_objects(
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

async fn upsert_ref(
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

fn service_subcmd(service: &str) -> Result<&'static str, DraftError> {
    match service {
        "git-upload-pack" => Ok("upload-pack"),
        "git-receive-pack" => Ok("receive-pack"),
        other => Err(DraftError::Invalid(format!(
            "unsupported git service {other:?}"
        ))),
    }
}

async fn run_git_rpc(
    repo_dir: &std::path::Path,
    subcmd: &str,
    extra_args: &[&str],
    stdin_bytes: &[u8],
) -> Result<Vec<u8>, DraftError> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-c")
        .arg("receive.unpackLimit=0")
        .arg(subcmd)
        .arg("--stateless-rpc")
        .args(extra_args)
        .arg(repo_dir)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning git {subcmd}"))
        .map_err(DraftError::Internal)?;
    let stdin = child.stdin.take();
    let exchange = async {
        let write = async {
            if let Some(mut stdin) = stdin {
                stdin
                    .write_all(stdin_bytes)
                    .await
                    .with_context(|| format!("writing git {subcmd} stdin"))?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            child
                .wait_with_output()
                .await
                .with_context(|| format!("waiting on git {subcmd}"))
        };
        let ((), output) = tokio::try_join!(write, read)?;
        Ok::<_, anyhow::Error>(output)
    };
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), exchange)
        .await
        .with_context(|| format!("git {subcmd} exceeded the 60-second RPC limit"))
        .map_err(DraftError::Internal)?
        .map_err(DraftError::Internal)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DraftError::Internal(anyhow::anyhow!(
            "git {subcmd} exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

fn parse_rfc3339_secs(ts: &str) -> i64 {
    ts.parse::<jiff::Timestamp>()
        .map(|t| t.as_second())
        .unwrap_or(0)
}

fn write_pkt_line(out: &mut Vec<u8>, payload: &[u8]) {
    let total = payload.len() + 4;
    let header = format!("{total:04x}");
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(payload);
}

fn write_sideband_line(out: &mut Vec<u8>, band: u8, payload: &[u8]) {
    let total = payload.len() + 5;
    let header = format!("{total:04x}");
    out.extend_from_slice(header.as_bytes());
    out.push(band);
    out.extend_from_slice(payload);
}

fn request_wants_sideband(body: &[u8]) -> bool {
    let window = &body[..body.len().min(4096)];
    window
        .windows(b"side-band".len())
        .any(|w| w == b"side-band")
}

fn inject_sideband_messages(git_stdout: &[u8], lines: &[String]) -> Vec<u8> {
    let Some(prefix) = git_stdout.strip_suffix(b"0000") else {
        return git_stdout.to_vec();
    };
    let mut out = Vec::with_capacity(git_stdout.len() + lines.len() * 80);
    out.extend_from_slice(prefix);
    for line in lines {
        let mut msg = line.as_bytes().to_vec();
        msg.push(b'\n');
        write_sideband_line(&mut out, 0x02, &msg);
    }
    out.extend_from_slice(b"0000");
    out
}

fn build_rejection_response(failures: &[(String, String)], sideband: bool) -> Vec<u8> {
    let mut status = Vec::new();
    write_pkt_line(&mut status, b"unpack ok\n");
    for (ref_name, reason) in failures {
        let line = format!("ng {ref_name} {reason}\n");
        write_pkt_line(&mut status, line.as_bytes());
    }
    status.extend_from_slice(b"0000");

    if !sideband {
        return status;
    }
    let mut out = Vec::with_capacity(status.len() + failures.len() * 96);
    for (ref_name, reason) in failures {
        let msg = format!("crucible: refused {ref_name}: {reason}\n");
        write_sideband_line(&mut out, 0x02, msg.as_bytes());
    }
    write_sideband_line(&mut out, 0x01, &status);
    out.extend_from_slice(b"0000");
    out
}

#[cfg(test)]
mod tests {
    use crate::playbooks::draft_git::*;
    use crate::playbooks::draft_history::branch_history;
    use crate::playbooks::drafts::{
        DraftSeed, SKELETON_MANIFEST, SKELETON_WORKFLOW, create, files,
    };
    use sqlx::PgPool;
    use std::collections::BTreeMap;

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn branch_crud_save_history_and_launch_head(pool: PgPool) {
        create(
            &pool,
            "multi",
            "multi-branch draft",
            DraftSeed::Skeleton,
            Some("wren"),
            &crate::authz::model::Principal::platform(),
        )
        .await
        .expect("create draft");

        let created = create_branch(&pool, "multi", "feat/v2", None, Some("ada"))
            .await
            .expect("create branch");
        assert_eq!(created.name, "feat/v2");
        assert!(!created.is_default);
        assert!(created.compiles);

        let updated = BTreeMap::from([
            ("crucible.toml".to_string(), SKELETON_MANIFEST.to_string()),
            (
                "workflow.star".to_string(),
                SKELETON_WORKFLOW.replace("echo hello", "echo branch-v2"),
            ),
        ]);
        let (commit_oid, saved) = save_branch(
            &pool,
            "multi",
            "feat/v2",
            updated.clone(),
            Some("ada"),
            Some(&created.commit_oid),
            Some("try branch-v2"),
        )
        .await
        .expect("save branch");
        assert!(saved.schema_digest.is_some());
        assert_ne!(commit_oid, created.commit_oid);

        let main_files = files(&pool, "multi", None)
            .await
            .expect("main files")
            .expect("exists");
        assert_eq!(
            main_files.files.get("workflow.star").map(String::as_str),
            Some(SKELETON_WORKFLOW),
            "saving on a feature branch must not touch main"
        );

        let feat_files = branch_files(&pool, "multi", "feat/v2")
            .await
            .expect("feat files")
            .expect("exists");
        assert_eq!(feat_files.files, updated);

        let hist = branch_history(&pool, "multi", "feat/v2")
            .await
            .expect("branch history");
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].commit_oid.as_deref(), Some(commit_oid.as_str()));
        assert_eq!(hist[0].message.as_deref(), Some("try branch-v2"));

        let (launch_oid, _, launch_latest) = branch_launch_head(&pool, "multi", "feat/v2")
            .await
            .expect("launch head")
            .expect("exists");
        assert_eq!(launch_oid, commit_oid);
        assert!(launch_latest.schema_digest.is_some());

        assert!(delete_branch(&pool, "multi", "main").await.is_err());
        delete_branch(&pool, "multi", "feat/v2")
            .await
            .expect("delete feature branch");
        let remaining = list_branches(&pool, "multi").await.expect("list");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].name, "main");
    }
}
