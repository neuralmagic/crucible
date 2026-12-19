//! Checkpoint and worktree lifecycle for a run's shared workspace and block worktrees.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use crucible_vcs::git_memory::TaskCommit;

use crate::paths::{BLOCK_WORKTREES, Paths};
use crate::plan::ir::Task;
use crate::plan::resume::RunStart;

/// The state a run's git memory starts with: its run start and, for a rerun, the parent's
/// reused commits, which the workspace already holds.
pub struct GitMemorySeed {
    pub start: RunStart,
    pub commits: Vec<TaskCommit>,
    pub fetched: Vec<String>,
}

type CommitRecorder<'a> = &'a mut dyn FnMut(&TaskCommit) -> Result<(), String>;

struct CheckpointSlot {
    root: PathBuf,
    checkpoint: String,
    marker: Option<PathBuf>,
}

impl CheckpointSlot {
    fn restore(&self, keep_extra: &[String], injects: &[(PathBuf, PathBuf)]) -> Result<(), String> {
        crucible_vcs::git_memory::restore(&self.root, &self.checkpoint, keep_extra)
            .map_err(|e| format!("{e:#}"))?;
        for (src, dst) in injects {
            let target = self.root.join(dst);
            if !target.exists() {
                crate::manifest::workspace::apply_inject(src, &target).map_err(|e| {
                    format!(
                        "restoring inject {} -> {} failed: {e:#}",
                        src.display(),
                        dst.display()
                    )
                })?;
            }
        }
        Ok(())
    }

    fn persist_marker(&self) -> Result<(), String> {
        let Some(marker) = &self.marker else {
            return Ok(());
        };
        let tmp = marker.with_extension("checkpoint.tmp");
        std::fs::write(&tmp, &self.checkpoint)
            .map_err(|e| format!("writing checkpoint marker {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, marker)
            .map_err(|e| format!("publishing checkpoint marker {}: {e}", marker.display()))
    }

    fn settle(
        &mut self,
        scope: &str,
        task_name: &str,
        passed: bool,
        keep_extra: &[String],
        injects: &[(PathBuf, PathBuf)],
        mut on_commit: Option<CommitRecorder<'_>>,
    ) -> Result<(), String> {
        if !passed {
            self.restore(keep_extra, injects).map_err(|e| {
                tracing::warn!(
                    task = %task_name,
                    scope,
                    root = %self.root.display(),
                    checkpoint = %self.checkpoint,
                    reason = %e,
                    "failed to restore workspace after failed task"
                );
                format!("restoring the workspace after {task_name} failed: {e}")
            })?;
            tracing::info!(
                task = %task_name,
                scope,
                root = %self.root.display(),
                checkpoint = %self.checkpoint,
                "discarded failed task workspace changes"
            );
            return Ok(());
        }
        let checkpoint = self.checkpoint.clone();
        let label = crucible_vcs::git_memory::task_label(task_name);
        let new = match crucible_vcs::git_memory::snapshot(&self.root, &label) {
            Ok(new) => new,
            Err(e) => {
                tracing::warn!(
                    task = %task_name,
                    scope,
                    root = %self.root.display(),
                    checkpoint = %checkpoint,
                    reason = %e,
                    "committing task workspace change failed"
                );
                let _ = self.restore(keep_extra, injects);
                return Err(format!(
                    "committing {task_name}'s workspace change failed: {e:#}"
                ));
            }
        };
        if new == checkpoint {
            tracing::debug!(
                task = %task_name,
                scope,
                checkpoint = %checkpoint,
                "task settled with no workspace changes"
            );
            return Ok(());
        }
        let mut patch_bytes: Option<usize> = None;
        if let Some(record) = on_commit.as_mut() {
            let descends = match crucible_vcs::vcs::descends(&self.root, &new, &checkpoint) {
                Ok(descends) => descends,
                Err(e) => {
                    tracing::warn!(
                        task = %task_name,
                        scope,
                        root = %self.root.display(),
                        checkpoint = %checkpoint,
                        head = %new,
                        reason = %e,
                        "checking task commit graph failed"
                    );
                    let _ = self.restore(keep_extra, injects);
                    return Err(format!("checking {task_name}'s commit graph failed: {e:#}"));
                }
            };
            if !descends {
                tracing::warn!(
                    task = %task_name,
                    scope,
                    root = %self.root.display(),
                    checkpoint = %checkpoint,
                    head = %new,
                    reason = "history_rewrite",
                    "refused task that rewrote workspace history and restored checkpoint"
                );
                let _ = self.restore(keep_extra, injects);
                return Err(format!(
                    "{task_name} rewrote the workspace history: commit {new} does not descend from \
                     the run's checkpoint {checkpoint}; a run must build on its settled tasks"
                ));
            }
            let patch = match crucible_vcs::vcs::patch_between(&self.root, &checkpoint, &new) {
                Ok(patch) => patch,
                Err(e) => {
                    tracing::warn!(
                        task = %task_name,
                        scope,
                        root = %self.root.display(),
                        checkpoint = %checkpoint,
                        head = %new,
                        reason = %e,
                        "rendering task checkpoint patch failed"
                    );
                    let _ = self.restore(keep_extra, injects);
                    return Err(format!(
                        "recording {task_name}'s workspace change failed: {e:#}"
                    ));
                }
            };
            patch_bytes = Some(patch.len());
            let commit = TaskCommit {
                task: task_name.to_owned(),
                patch,
            };
            if let Err(e) = record(&commit) {
                tracing::warn!(
                    task = %task_name,
                    scope,
                    root = %self.root.display(),
                    checkpoint = %checkpoint,
                    head = %new,
                    reason = %e,
                    "appending task to git memory failed"
                );
                let _ = self.restore(keep_extra, injects);
                return Err(format!(
                    "writing the git memory after {task_name} failed: {e}"
                ));
            }
        }
        self.checkpoint = new;
        if let Err(e) = self.persist_marker() {
            self.checkpoint = checkpoint;
            let _ = self.restore(keep_extra, injects);
            return Err(e);
        }
        tracing::info!(
            task = %task_name,
            scope,
            root = %self.root.display(),
            previous = %checkpoint,
            checkpoint = %self.checkpoint,
            patch_bytes,
            "advanced workspace checkpoint"
        );
        Ok(())
    }
}

/// Tracks checkpoints for the run's shared workspace and every live block worktree.
#[derive(Default)]
pub struct WorkspaceState {
    main: Option<CheckpointSlot>,
    persist_git_memory: bool,
    recorded_tasks: Vec<String>,
    blocks: BTreeMap<String, CheckpointSlot>,
    keep_extra: Vec<String>,
    injects: Vec<(PathBuf, PathBuf)>,
}

impl WorkspaceState {
    pub fn new(keep_extra: Vec<String>, injects: Vec<(PathBuf, PathBuf)>) -> Self {
        Self {
            main: None,
            persist_git_memory: false,
            recorded_tasks: Vec::new(),
            blocks: BTreeMap::new(),
            keep_extra,
            injects,
        }
    }

    pub fn track_main(&mut self, paths: &Paths) -> Result<()> {
        let checkpoint = crucible_vcs::vcs::head_sha(&paths.workspace)
            .context("reading the workspace's starting commit")?;
        self.main = Some(CheckpointSlot {
            root: paths.workspace.clone(),
            checkpoint,
            marker: None,
        });
        Ok(())
    }

    pub fn begin_git_memory(&mut self, paths: &Paths, seed: GitMemorySeed) -> Result<()> {
        let checkpoint = crucible_vcs::vcs::head_sha(&paths.workspace)
            .context("reading the workspace's starting commit")?;
        crate::plan::rerun::write_git_memory(
            &paths.state,
            &seed.start,
            &seed.commits,
            &seed.fetched,
        )
        .context("writing the run's starting git memory")?;
        self.recorded_tasks = seed.commits.into_iter().map(|c| c.task).collect();
        self.persist_git_memory = true;
        tracing::info!(
            workspace = %paths.workspace.display(),
            checkpoint = %checkpoint,
            seeded_commits = self.recorded_tasks.len(),
            fetched_blobs = seed.fetched.len(),
            "git memory initialized"
        );
        self.main = Some(CheckpointSlot {
            root: paths.workspace.clone(),
            checkpoint,
            marker: None,
        });
        Ok(())
    }

    pub(crate) fn is_block_open(&self, paths: &Paths, key: &str) -> bool {
        self.blocks.contains_key(key) || block_worktree(paths, key).join(".git").exists()
    }

    pub(crate) fn prepare_main_attempt(&mut self, attempt: u32) -> Result<(), String> {
        if attempt <= 1 {
            return Ok(());
        }
        let Some(slot) = &self.main else {
            return Ok(());
        };
        let span = tracing::info_span!(
            "crucible.workspace.prepare",
            otel.name = "workspace: prepare main retry",
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
            scope = "main",
            attempt,
            checkpoint = %slot.checkpoint,
        );
        let _entered = span.enter();
        tracing::info!(
            workspace = %slot.root.display(),
            checkpoint = %slot.checkpoint,
            attempt,
            "restoring shared workspace before retry"
        );
        slot.restore(&self.keep_extra, &self.injects).map_err(|e| {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_description", e.as_str());
            format!("restoring the workspace before retry {attempt} failed: {e}")
        })
    }

    pub(crate) fn prepare_block_attempt(
        &mut self,
        paths: &Paths,
        key: &str,
        attempt: u32,
        pending: Option<&str>,
    ) -> Result<PathBuf, String> {
        let span = tracing::info_span!(
            "crucible.workspace.prepare",
            otel.name = %format!("workspace: prepare block {key}"),
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
            scope = %key,
            attempt,
        );
        let _entered = span.enter();
        let outcome = self.prepare_block_attempt_inner(paths, key, attempt, pending);
        if let Err(err) = &outcome {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_description", err.as_str());
        }
        outcome
    }

    fn prepare_block_attempt_inner(
        &mut self,
        paths: &Paths,
        key: &str,
        attempt: u32,
        pending: Option<&str>,
    ) -> Result<PathBuf, String> {
        if let Some(slot) = self.blocks.get(key) {
            if attempt > 1 {
                tracing::info!(
                    block = %key,
                    worktree = %slot.root.display(),
                    checkpoint = %slot.checkpoint,
                    attempt,
                    "restoring block worktree before retry"
                );
                slot.restore(&self.keep_extra, &self.injects).map_err(|e| {
                    format!("restoring block worktree {key:?} before retry {attempt} failed: {e}")
                })?;
            }
            return Ok(slot.root.clone());
        }
        let root = block_worktree(paths, key);
        let marker = block_checkpoint_marker(paths, key);
        if root.join(".git").exists() {
            let (checkpoint, from_marker) = match std::fs::read_to_string(&marker) {
                Ok(sha) if !sha.trim().is_empty() => (sha.trim().to_owned(), true),
                _ => (
                    crucible_vcs::vcs::head_sha(&root).map_err(|e| {
                        format!("reading block worktree {key:?}'s checkpoint failed: {e:#}")
                    })?,
                    false,
                ),
            };
            let slot = CheckpointSlot {
                root: root.clone(),
                checkpoint,
                marker: Some(marker),
            };
            slot.restore(&self.keep_extra, &self.injects)
                .map_err(|e| format!("restoring resumed block worktree {key:?} failed: {e}"))?;
            slot.persist_marker()?;
            tracing::info!(
                block = %key,
                worktree = %root.display(),
                checkpoint = %slot.checkpoint,
                from_marker,
                "resumed block worktree at checkpoint"
            );
            self.blocks.insert(key.to_owned(), slot);
            return Ok(root);
        }
        let parent = root.parent().unwrap_or(&root);
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating the block worktree root failed: {e}"))?;
        let name = worktree_name(key);
        crate::plan::rerun::start_block_memory(&paths.state, &name)
            .map_err(|e| format!("starting block worktree {key:?}'s git memory failed: {e}"))?;
        let pending = match pending {
            Some(p) => p.to_owned(),
            None => crate::plan::worktree::capture_diff(&paths.workspace).map_err(|e| {
                format!("capturing the workspace's uncommitted state failed: {e:#}")
            })?,
        };
        let made = crate::plan::worktree::setup(&paths.workspace, &root, &pending)
            .and_then(|()| crate::plan::worktree::mirror_workspace(&paths.workspace, &root));
        if let Err(e) = made {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_file(&marker);
            crate::plan::rerun::forget_block_memory(&paths.state, &name);
            return Err(format!("block worktree setup failed: {e:#}"));
        }
        let checkpoint = crucible_vcs::vcs::head_sha(&root).map_err(|e| {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_file(&marker);
            crate::plan::rerun::forget_block_memory(&paths.state, &name);
            format!("reading new block worktree {key:?}'s head failed: {e:#}")
        })?;
        let slot = CheckpointSlot {
            root: root.clone(),
            checkpoint,
            marker: Some(marker),
        };
        slot.persist_marker()?;
        tracing::info!(
            block = %key,
            worktree = %root.display(),
            checkpoint = %slot.checkpoint,
            "opened block worktree"
        );
        self.blocks.insert(key.to_owned(), slot);
        Ok(root)
    }

    pub(crate) fn settle(
        &mut self,
        paths: &Paths,
        task: &Task,
        passed: bool,
    ) -> Result<(), String> {
        let scope = task.block_worktree.as_deref().unwrap_or("main");
        let span = tracing::info_span!(
            "crucible.workspace.settle",
            otel.name = %format!("workspace: settle {}", task.name),
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
            task = %task.name,
            scope,
            passed,
        );
        let _entered = span.enter();
        let outcome = if let Some(key) = &task.block_worktree {
            match self.blocks.get_mut(key) {
                Some(slot) => {
                    // A block task may switch the worktree to another branch, so its settle
                    // runs without the root's descent refusal; what a rerun needs is the tree
                    // delta between the checkpoints, recorded beside the worktree.
                    let before = slot.checkpoint.clone();
                    let mut settled = slot.settle(
                        key,
                        &task.name.0,
                        passed,
                        &self.keep_extra,
                        &self.injects,
                        None,
                    );
                    if settled.is_ok() && passed && slot.checkpoint != before {
                        let state = &paths.state;
                        let name = worktree_name(key);
                        let recorded =
                            crucible_vcs::vcs::patch_between(&slot.root, &before, &slot.checkpoint)
                                .map_err(|e| {
                                    format!("rendering the tree {name} settled to failed: {e:#}")
                                })
                                .and_then(|patch| {
                                    crate::plan::rerun::append_block_memory(
                                        state,
                                        &name,
                                        &TaskCommit {
                                            task: task.name.0.clone(),
                                            patch,
                                        },
                                    )
                                    .map_err(|e| e.to_string())
                                });
                        if let Err(e) = recorded {
                            crate::plan::rerun::forget_block_memory(state, &name);
                            settled = Err(format!(
                                "keeping the git memory of {key}'s worktree failed: {e}"
                            ));
                        }
                    }
                    settled
                }
                None => Ok(()),
            }
        } else {
            if self.main.is_none()
                && let Err(e) = self.track_main(paths)
            {
                let msg = format!("initializing the workspace checkpoint failed: {e:#}");
                span.record("otel.status_code", "ERROR");
                span.record("otel.status_description", msg.as_str());
                return Err(msg);
            }
            match self.main.as_mut() {
                Some(slot) if self.persist_git_memory => {
                    let state = &paths.state;
                    let recorded = &mut self.recorded_tasks;
                    let mut record = |commit: &TaskCommit| {
                        crate::plan::rerun::append_git_memory(state, recorded, commit)
                            .map_err(|e| format!("{e:#}"))
                    };
                    slot.settle(
                        "main",
                        &task.name.0,
                        passed,
                        &self.keep_extra,
                        &self.injects,
                        Some(&mut record),
                    )
                }
                Some(slot) => slot.settle(
                    "main",
                    &task.name.0,
                    passed,
                    &self.keep_extra,
                    &self.injects,
                    None,
                ),
                None => Err("workspace checkpoint was not initialized for this run".to_string()),
            }
        };
        if let Err(err) = &outcome {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_description", err.as_str());
        }
        outcome
    }

    pub(crate) fn keep_worktrees(&mut self, paths: &Paths, live: &BTreeSet<String>) {
        self.blocks.retain(|key, _| live.contains(key));
        let keep_dirs: BTreeSet<String> = live.iter().map(|key| worktree_name(key)).collect();
        let keep_markers: BTreeSet<String> = keep_dirs
            .iter()
            .map(|name| format!("{name}.checkpoint"))
            .collect();
        let Ok(entries) = std::fs::read_dir(paths.state.join(BLOCK_WORKTREES)) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if keep_dirs.contains(name.as_ref()) || keep_markers.contains(name.as_ref()) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                tracing::info!(worktree = %path.display(), "pruned settled block worktree");
                // a departing worktree's clone dies here; keep what it fetched with its
                // memory, and drop the memory whole when that cannot be read
                if crate::plan::rerun::capture_block_blobs(&paths.state, &path).is_err() {
                    crate::plan::rerun::forget_block_memory(&paths.state, &name);
                }
                let _ = std::fs::remove_dir_all(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

pub(crate) fn block_worktree(paths: &Paths, key: &str) -> PathBuf {
    paths.state.join(BLOCK_WORKTREES).join(worktree_name(key))
}

/// Rebuild the block worktree `name` for a rerun that re-enters it: a clone of the restored
/// workspace with the parent's remembered commits replayed onto it, its checkpoint marker set
/// to where the replay landed, and its memory sidecar seeded with those commits so the
/// rerun's own record carries the full chain.
pub fn rebuild_block_worktree(
    state: &Path,
    workspace: &Path,
    name: &str,
    memory: &crate::plan::rerun::BlockMemory,
) -> Result<(), String> {
    let root = state.join(BLOCK_WORKTREES).join(name);
    if root.join(".git").exists() {
        return Ok(());
    }
    let marker = state
        .join(BLOCK_WORKTREES)
        .join(format!("{name}.checkpoint"));
    crate::plan::rerun::start_block_memory(state, name)
        .map_err(|e| format!("starting the rebuilt worktree's git memory failed: {e}"))?;
    let pending = crate::plan::worktree::capture_diff(workspace)
        .map_err(|e| format!("capturing the workspace's uncommitted state failed: {e:#}"))?;
    let made = crate::plan::worktree::setup(workspace, &root, &pending)
        .and_then(|()| crate::plan::worktree::mirror_workspace(workspace, &root));
    if let Err(e) = made {
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&marker);
        crate::plan::rerun::forget_block_memory(state, name);
        return Err(format!(
            "rebuilding the block worktree {name} failed: {e:#}"
        ));
    }
    crate::workspace::fetch_blobs(&root, &memory.fetched).map_err(|e| {
        format!("fetching the contents the block worktree {name} held failed: {e:#}")
    })?;
    crucible_vcs::git_memory::replay(&root, &memory.commits)
        .map_err(|e| format!("replaying {name}'s remembered commits failed: {e:#}"))?;
    for commit in &memory.commits {
        crate::plan::rerun::append_block_memory(state, name, commit)
            .map_err(|e| format!("re-recording {name}'s remembered commits failed: {e}"))?;
    }
    let checkpoint = crucible_vcs::vcs::head_sha(&root)
        .map_err(|e| format!("reading the rebuilt block worktree {name}'s head failed: {e:#}"))?;
    let tmp = marker.with_extension("checkpoint.tmp");
    std::fs::write(&tmp, &checkpoint)
        .map_err(|e| format!("writing checkpoint marker {} failed: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &marker).map_err(|e| {
        format!(
            "publishing checkpoint marker {} failed: {e}",
            marker.display()
        )
    })
}

fn block_checkpoint_marker(paths: &Paths, key: &str) -> PathBuf {
    paths
        .state
        .join(BLOCK_WORKTREES)
        .join(format!("{}.checkpoint", worktree_name(key)))
}

pub fn worktree_name(key: &str) -> String {
    let digest = crucible_contract::artifact::content_digest(key.as_bytes());
    format!("block-{}", digest.trim_start_matches("sha256:"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::paths::{BLOCK_WORKTREES, Paths};
    use crate::plan::ir::{Join, Plan, Stage, Task, TaskKind};
    use crate::plan::rerun::read_git_memory;
    use crate::plan::resume::RunStart;
    use crate::plan::workspace_state::{
        GitMemorySeed, WorkspaceState, block_checkpoint_marker, block_worktree,
    };

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn scratch(tag: &str) -> (PathBuf, Paths) {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "crucible-ws-state-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let ws = dir.join("workspace");
        let state = dir.join("state");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        init_repo(&ws);
        let paths = Paths::for_manifest(ws, state, &dir, None);
        (dir, paths)
    }

    fn init_repo(ws: &Path) {
        std::fs::write(ws.join("base.txt"), "base\n").unwrap();
        crucible_vcs::vcs::ensure_repo(ws).unwrap();
    }

    fn task(name: &str, block_worktree: Option<&str>) -> Task {
        Task {
            params: Default::default(),
            inputs: Default::default(),
            bounded_outputs: false,
            block_worktree: block_worktree.map(str::to_owned),
            name: name.into(),
            task: TaskKind::Command {
                command: "true".into(),
            },
            depends_on: vec![],
            session: None,
            needs: "any".into(),
            required: true,
            execution: None,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: Default::default(),
            emits_files: vec![],
            over: None,
            max_fanout: None,
            keyed: vec![],
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: vec![],
        }
    }

    fn seed(ws: &Path) -> GitMemorySeed {
        let base = crucible_vcs::vcs::head_sha(ws).unwrap();
        let tree = crucible_vcs::git_memory::tree_of(ws, &base)
            .unwrap()
            .unwrap_or_default();
        let plan = Plan::from_toml_str(
            r#"
            version = 1
            [budget]
            usd = 1.0
            [[task]]
            name = "a"
            kind = "command"
            command = "true"
            "#,
        )
        .unwrap()
        .validate()
        .unwrap();
        GitMemorySeed {
            start: RunStart::begin("test-run", base, tree, &plan, None),
            commits: Vec::new(),
            fetched: Vec::new(),
        }
    }

    #[test]
    fn a_retry_attempt_resets_the_main_workspace_to_its_checkpoint() {
        let (dir, paths) = scratch("main-retry");
        let mut ws = WorkspaceState::default();
        ws.begin_git_memory(&paths, seed(&paths.workspace)).unwrap();

        std::fs::write(paths.workspace.join("first.txt"), "ok\n").unwrap();
        ws.settle(&paths, &task("first", None), true).unwrap();

        std::fs::write(paths.workspace.join("stray.txt"), "bad\n").unwrap();
        crucible_vcs::git_memory::snapshot(&paths.workspace, "stray commit").unwrap();
        std::fs::write(paths.workspace.join("dirty.txt"), "dirty\n").unwrap();

        ws.prepare_main_attempt(2).unwrap();
        assert!(paths.workspace.join("first.txt").exists());
        assert!(!paths.workspace.join("stray.txt").exists());
        assert!(!paths.workspace.join("dirty.txt").exists());
        assert_eq!(
            read_git_memory(&paths.state)
                .unwrap()
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            ["first"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_task_in_a_block_worktree_rolls_back_its_own_commits() {
        let (dir, paths) = scratch("block-fail-commit");
        let mut ws = WorkspaceState::default();
        let root = ws.prepare_block_attempt(&paths, "blk[a]", 1, None).unwrap();

        std::fs::write(root.join("step1.txt"), "v1\n").unwrap();
        ws.settle(&paths, &task("blk[a]/step1", Some("blk[a]")), true)
            .unwrap();

        std::fs::write(root.join("step2.txt"), "bad\n").unwrap();
        crucible_vcs::git_memory::snapshot(&root, "own commit before failing").unwrap();
        ws.settle(&paths, &task("blk[a]/step2", Some("blk[a]")), false)
            .unwrap();

        assert!(root.join("step1.txt").exists());
        assert!(!root.join("step2.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retry_attempt_in_a_block_worktree_resets_to_the_last_settled_checkpoint() {
        let (dir, paths) = scratch("block-retry");
        let mut ws = WorkspaceState::default();
        let root = ws.prepare_block_attempt(&paths, "blk[a]", 1, None).unwrap();

        std::fs::write(root.join("step1.txt"), "v1\n").unwrap();
        ws.settle(&paths, &task("blk[a]/step1", Some("blk[a]")), true)
            .unwrap();

        std::fs::write(root.join("half.txt"), "half\n").unwrap();
        crucible_vcs::git_memory::snapshot(&root, "half commit").unwrap();
        std::fs::write(root.join("untracked.txt"), "tmp\n").unwrap();

        let root2 = ws.prepare_block_attempt(&paths, "blk[a]", 2, None).unwrap();
        assert_eq!(root, root2);
        assert!(root.join("step1.txt").exists());
        assert!(!root.join("half.txt").exists());
        assert!(!root.join("untracked.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_passing_task_in_a_block_worktree_may_switch_branches_and_advances_checkpoint() {
        let (dir, paths) = scratch("block-branch-switch");
        let mut ws = WorkspaceState::default();
        let root = ws.prepare_block_attempt(&paths, "blk", 1, None).unwrap();
        let base = crucible_vcs::vcs::head_sha(&root).unwrap();

        std::fs::write(root.join("step1.txt"), "v1\n").unwrap();
        ws.settle(&paths, &task("blk/step1", Some("blk")), true)
            .unwrap();

        crucible_vcs::git_memory::restore(&root, &base, &[]).unwrap();
        std::fs::write(root.join("target.txt"), "branch\n").unwrap();
        let target_sha = crucible_vcs::git_memory::snapshot(&root, "target branch").unwrap();

        ws.settle(&paths, &task("blk/align_target", Some("blk")), true)
            .unwrap();
        assert_eq!(crucible_vcs::vcs::head_sha(&root).unwrap(), target_sha);
        assert!(root.join("target.txt").exists());
        assert!(!root.join("step1.txt").exists());

        std::fs::write(root.join("failed.txt"), "bad\n").unwrap();
        crucible_vcs::git_memory::snapshot(&root, "bad commit").unwrap();
        ws.settle(&paths, &task("blk/next", Some("blk")), false)
            .unwrap();
        assert_eq!(crucible_vcs::vcs::head_sha(&root).unwrap(), target_sha);
        assert!(root.join("target.txt").exists());
        assert!(!root.join("failed.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resuming_an_open_block_worktree_restores_to_its_persisted_checkpoint_marker() {
        let (dir, paths) = scratch("block-resume");
        let mut ws1 = WorkspaceState::default();
        let root = ws1.prepare_block_attempt(&paths, "blk", 1, None).unwrap();
        std::fs::write(root.join("step1.txt"), "v1\n").unwrap();
        ws1.settle(&paths, &task("blk/step1", Some("blk")), true)
            .unwrap();

        std::fs::write(root.join("crashed.txt"), "partial\n").unwrap();
        crucible_vcs::git_memory::snapshot(&root, "crashed").unwrap();

        let mut ws2 = WorkspaceState::default();
        let resumed = ws2.prepare_block_attempt(&paths, "blk", 1, None).unwrap();
        assert_eq!(resumed, root);
        assert!(root.join("step1.txt").exists());
        assert!(!root.join("crashed.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_worktrees_prunes_both_directories_and_checkpoint_markers() {
        let (dir, paths) = scratch("block-prune");
        let mut ws = WorkspaceState::default();
        ws.prepare_block_attempt(&paths, "live", 1, None).unwrap();
        ws.prepare_block_attempt(&paths, "done", 1, None).unwrap();

        ws.keep_worktrees(&paths, &BTreeSet::from(["live".to_string()]));
        assert!(block_worktree(&paths, "live").exists());
        assert!(block_checkpoint_marker(&paths, "live").exists());
        assert!(!block_worktree(&paths, "done").exists());
        assert!(!block_checkpoint_marker(&paths, "done").exists());
        let entries: Vec<_> = std::fs::read_dir(paths.state.join(BLOCK_WORKTREES))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(entries.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
