//! Workspace isolation for plan tasks: a private clone per task, and the diff plumbing to
//! carry work out of one. An isolated task's edits never touch the shared workspace: what
//! leaves is its structured output (and, where the runner asks for it, a captured diff).
//!
//! Used by the wide tournament's parallel proposers and by any plan task marked
//! `isolation = "worktree"`. All of it is libgit2 in-process; the `git` binary is only
//! reached when the local clone cannot hard-link across devices.

use std::path::Path;

use anyhow::{Context, Result};
use crucible_vcs::vcs;

/// Create a task worktree as a shallow copy of `workspace`: a local clone whose objects are
/// hard-linked to the source's, so a fan-out of N candidates costs ~one checkout each rather
/// than N full copies.
///
/// `pending` is the source workspace's uncommitted state as a patch, from [`capture_diff`].
/// The caller captures it because a fan-out shares one source workspace: N threads staging
/// in it race on the index lock.
pub fn setup(workspace: &Path, dest: &Path, pending: &str) -> Result<()> {
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    if vcs::clone_local(workspace, dest).is_err() {
        // Hardlinks can't cross filesystems ("Invalid cross-device link"): a state dir on a PVC
        // puts the clone on a different device than the workspace. Copy objects instead; slower,
        // but a worktree either way.
        let _ = std::fs::remove_dir_all(dest);
        crucible_vcs::cli::git(
            None,
            [
                "clone",
                "--no-hardlinks",
                &workspace.to_string_lossy(),
                &dest.to_string_lossy(),
            ],
        )
        .read()
        .context("git clone --no-hardlinks for a task worktree")?;
    }
    // A clone only carries committed state, but isolation has to mean "the workspace as it
    // stands right now": an upstream task's uncommitted edits are exactly what the isolated
    // task is usually there to look at. Carry the working tree over as a patch.
    apply(dest, pending).context("carrying the workspace's uncommitted state into a task worktree")
}

/// The clone's name for the workspace it was cloned from, once [`mirror_workspace`] gives `origin`
/// to the workspace's own.
pub const WORKSPACE_REMOTE: &str = "workspace";

/// Give `clone` the commit identity and remotes `workspace` has; a local clone copies neither.
/// The `origin` a local clone points back at the workspace becomes [`WORKSPACE_REMOTE`], keeping
/// the workspace's branches reachable. A clone of a workspace with no remotes keeps it as `origin`.
pub fn mirror_workspace(workspace: &Path, clone: &Path) -> Result<()> {
    let source = git2::Repository::open(workspace).context("opening the workspace")?;
    let dest = git2::Repository::open(clone).context("opening the clone")?;
    let identity = source
        .config()
        .context("reading the workspace's git config")?;
    let mut local = dest.config().context("opening the clone's git config")?;
    for key in ["user.name", "user.email"] {
        if let Ok(value) = identity.get_string(key) {
            local
                .set_str(key, &value)
                .with_context(|| format!("setting the clone's {key}"))?;
        }
    }
    let remotes = source
        .remotes()
        .context("listing the workspace's remotes")?;
    if remotes.is_empty() {
        return Ok(());
    }
    dest.remote_rename("origin", WORKSPACE_REMOTE)
        .context("renaming the clone's origin")?;
    for name in remotes.iter() {
        let Some(name) = name.context("a remote name is not UTF-8")? else {
            continue;
        };
        if name == WORKSPACE_REMOTE {
            continue;
        }
        let remote = source
            .find_remote(name)
            .with_context(|| format!("reading workspace remote {name:?}"))?;
        let url = remote
            .url()
            .with_context(|| format!("reading url of workspace remote {name:?}"))?;
        dest.remote(name, url)
            .with_context(|| format!("adding remote {name:?} to the clone"))?;
        if let Some(push) = remote
            .pushurl()
            .with_context(|| format!("reading pushurl of workspace remote {name:?}"))?
        {
            dest.remote_set_pushurl(name, Some(push))
                .with_context(|| format!("setting pushurl of clone remote {name:?}"))?;
        }
    }
    Ok(())
}

/// Capture what a task changed in its worktree (staged + unstaged), as a binary-safe patch
/// that survives a later [`apply`] losslessly. Stages the tree as a side effect, which is
/// what every snapshot does a moment later anyway.
pub fn capture_diff(worktree: &Path) -> Result<String> {
    vcs::stage_all(worktree).context("staging a task worktree")?;
    Ok(String::from_utf8_lossy(&vcs::staged_patch(worktree)?).into_owned())
}

/// Apply a captured diff to a workspace's working tree. An empty diff is a no-op.
pub fn apply(main_ws: &Path, diff: &str) -> Result<()> {
    if diff.trim().is_empty() {
        return Ok(());
    }
    vcs::apply_patch(main_ws, diff.as_bytes()).context("applying a patch in the main workspace")
}

/// Where block executions' worktrees live, under the run's state.
pub const BLOCK_WORKTREES: &str = "plan-blocks";

/// The name of the worktree block execution `key` runs in. A digest, because the key is an
/// instance-scoped task name that can hold characters a directory name cannot.
pub fn worktree_name(key: &str) -> String {
    let digest = crucible_contract::artifact::content_digest(key.as_bytes());
    format!("block-{}", digest.trim_start_matches("sha256:"))
}

/// The worktree block execution `key` runs in, under the run's `state`.
pub fn block_worktree(state: &Path, key: &str) -> std::path::PathBuf {
    state.join(BLOCK_WORKTREES).join(worktree_name(key))
}

/// Make a block execution's worktree on its first task: a clone of the workspace as it stands,
/// whose remotes are the workspace's own, so its tasks fetch and push where a task in the
/// workspace would. `memory` is where the run keeps what this worktree's tasks commit, started
/// here so a rerun can tell a worktree that committed nothing from one whose memory is gone.
pub fn open_block_worktree(
    workspace: &Path,
    worktree: &Path,
    memory: &Path,
    pending: Option<&str>,
) -> Result<(), String> {
    if worktree.join(".git").exists() {
        return Ok(());
    }
    let parent = worktree.parent().unwrap_or(worktree);
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("creating the block worktree root failed: {e}"))?;
    let pending = match pending {
        Some(p) => p.to_owned(),
        None => capture_diff(workspace)
            .map_err(|e| format!("capturing the workspace's uncommitted state failed: {e:#}"))?,
    };
    let _ = std::fs::remove_dir_all(memory);
    std::fs::create_dir_all(memory)
        .map_err(|e| format!("creating the block worktree's git memory failed: {e}"))?;
    std::fs::write(memory.join(crate::plan::rerun::GIT_MEMORY_INDEX), "[]")
        .map_err(|e| format!("starting the block worktree's git memory failed: {e}"))?;
    let made =
        setup(workspace, worktree, &pending).and_then(|()| mirror_workspace(workspace, worktree));
    if let Err(e) = made {
        let _ = std::fs::remove_dir_all(worktree);
        return Err(format!("block worktree setup failed: {e}"));
    }
    Ok(())
}
