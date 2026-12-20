//! On-disk git memory for a playbook run and its block worktrees.
//!
//! Stores per-task patches, fetched partial-clone blob lists, and per-worktree staging directories
//! under the run's state directory so reruns can replay commits and rebuild block clones.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crucible_vcs::git_memory::TaskCommit;

use crate::plan::resume::{ResumeError, RunStart};

pub const GIT_MEMORY_DIR: &str = "git-memory";
pub(crate) const GIT_MEMORY_INDEX: &str = "tasks.json";
const FETCHED_BLOBS: &str = "fetched-blobs";
pub const BLOCK_MEMORY_DIR: &str = "git-memory-blocks";

/// One block worktree's remembered task commits and fetched partial-clone blob ids.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockMemory {
    pub commits: Vec<TaskCommit>,
    pub fetched: Vec<String>,
}

/// Errors from reading or writing on-disk git memory under a run's state directory.
#[derive(Debug, thiserror::Error)]
pub enum GitMemoryError {
    #[error("reading the parent run: {0}")]
    Start(#[from] ResumeError),
    #[error("the parent run's {0} is missing")]
    Missing(String),
    #[error("{}: {source}", .path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{} is not a git memory index: {source}", .path.display())]
    BadIndex {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{} lists {id:?}, which is not an object id", .path.display())]
    BadObjectId { path: PathBuf, id: String },
}

pub fn worktree_name(key: &str) -> String {
    let digest = crucible_contract::artifact::content_digest(key.as_bytes());
    format!("block-{}", digest.trim_start_matches("sha256:"))
}

pub(crate) fn start_block_memory(state: &Path, name: &str) -> Result<(), std::io::Error> {
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(GIT_MEMORY_INDEX), "[]")
}

pub(crate) fn append_block_memory(
    state: &Path,
    name: &str,
    commit: &TaskCommit,
) -> Result<(), std::io::Error> {
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    let index = dir.join(GIT_MEMORY_INDEX);
    let bytes = std::fs::read(&index).unwrap_or_else(|_| b"[]".to_vec());
    let mut tasks: Vec<String> = serde_json::from_slice(&bytes)
        .map_err(|source| std::io::Error::new(std::io::ErrorKind::InvalidData, source))?;
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{:06}.patch", tasks.len())), &commit.patch)?;
    tasks.push(commit.task.clone());
    std::fs::write(&index, serde_json::json!(tasks).to_string())
}

pub(crate) fn seed_block_memory(
    state: &Path,
    name: &str,
    memory: &BlockMemory,
) -> Result<(), GitMemoryError> {
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    write_memory_dir(&dir, &memory.commits, &memory.fetched)
}

pub(crate) fn capture_block_blobs(state: &Path, worktree: &Path) -> Result<(), std::io::Error> {
    let Some(name) = worktree.file_name() else {
        return Ok(());
    };
    let blobs = crate::workspace::fetched_blobs(worktree).map_err(|source| {
        std::io::Error::other(format!("listing the worktree's fetched blobs: {source:#}"))
    })?;
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(FETCHED_BLOBS), blobs.join("\n"))
}

pub(crate) fn forget_block_memory(state: &Path, name: &str) {
    let _ = std::fs::remove_dir_all(state.join(BLOCK_MEMORY_DIR).join(name));
}

pub fn read_block_staging(state: &Path) -> Result<BTreeMap<String, BlockMemory>, GitMemoryError> {
    let staging = state.join(BLOCK_MEMORY_DIR);
    let entries = match std::fs::read_dir(&staging) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => {
            return Err(GitMemoryError::Read {
                path: staging.clone(),
                source,
            });
        }
    };
    let mut out = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|source| GitMemoryError::Read {
            path: staging.clone(),
            source,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(memory) = read_memory_dir(&entry.path())? {
            out.insert(name, memory);
        }
    }
    Ok(out)
}

fn write_memory_dir(
    dir: &Path,
    commits: &[TaskCommit],
    fetched: &[String],
) -> Result<(), GitMemoryError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| GitMemoryError::Read { path, source }
    };
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    for (i, commit) in commits.iter().enumerate() {
        let path = dir.join(format!("{i:06}.patch"));
        std::fs::write(&path, &commit.patch).map_err(io(&path))?;
    }
    let tasks: Vec<&str> = commits.iter().map(|c| c.task.as_str()).collect();
    let index = dir.join(GIT_MEMORY_INDEX);
    std::fs::write(&index, serde_json::json!(tasks).to_string()).map_err(io(&index))?;
    let blobs = dir.join(FETCHED_BLOBS);
    std::fs::write(&blobs, fetched.join("\n")).map_err(io(&blobs))
}

fn read_memory_dir(dir: &Path) -> Result<Option<BlockMemory>, GitMemoryError> {
    let index = dir.join(GIT_MEMORY_INDEX);
    let bytes = match std::fs::read(&index) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(GitMemoryError::Read {
                path: index.clone(),
                source,
            });
        }
    };
    let tasks: Vec<String> =
        serde_json::from_slice(&bytes).map_err(|source| GitMemoryError::BadIndex {
            path: index.clone(),
            source,
        })?;
    let mut commits = Vec::new();
    for (i, task) in tasks.into_iter().enumerate() {
        let path = dir.join(format!("{i:06}.patch"));
        let patch = std::fs::read(&path).map_err(|source| GitMemoryError::Read { path, source })?;
        commits.push(TaskCommit { task, patch });
    }
    Ok(Some(BlockMemory {
        commits,
        fetched: fetched_in(&dir.join(FETCHED_BLOBS))?,
    }))
}

pub fn write_git_memory(
    state: &Path,
    start: &RunStart,
    commits: &[TaskCommit],
    fetched: &[String],
) -> Result<(), GitMemoryError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let staging = state.join(format!("{GIT_MEMORY_DIR}.tmp"));
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| GitMemoryError::Read { path, source }
    };
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(io(&staging))?;
    write_memory_dir(&staging, commits, fetched)?;
    start.write(&staging)?;
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&staging, &dir).map_err(io(&dir))
}

pub fn write_block_memory(
    state: &Path,
    blocks: &BTreeMap<String, BlockMemory>,
) -> Result<(), GitMemoryError> {
    let dir = state.join(GIT_MEMORY_DIR).join("blocks");
    let _ = std::fs::remove_dir_all(&dir);
    for (name, memory) in blocks {
        write_memory_dir(&dir.join(name), &memory.commits, &memory.fetched)?;
    }
    Ok(())
}

pub fn append_git_memory(
    state: &Path,
    tasks: &mut Vec<String>,
    commit: &TaskCommit,
) -> Result<(), GitMemoryError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| GitMemoryError::Read { path, source }
    };
    let patch_path = dir.join(format!("{:06}.patch", tasks.len()));
    std::fs::write(&patch_path, &commit.patch).map_err(io(&patch_path))?;
    let mut updated = tasks.clone();
    updated.push(commit.task.clone());
    let tmp_index = dir.join(format!("{GIT_MEMORY_INDEX}.tmp"));
    let index = dir.join(GIT_MEMORY_INDEX);
    std::fs::write(&tmp_index, serde_json::json!(updated).to_string()).map_err(io(&tmp_index))?;
    std::fs::rename(&tmp_index, &index).map_err(io(&index))?;
    *tasks = updated;
    Ok(())
}

pub fn write_fetched_blobs(state: &Path, fetched: &[String]) -> Result<(), GitMemoryError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| GitMemoryError::Read { path, source }
    };
    let tmp = dir.join(format!("{FETCHED_BLOBS}.tmp"));
    let blobs = dir.join(FETCHED_BLOBS);
    std::fs::write(&tmp, fetched.join("\n")).map_err(io(&tmp))?;
    std::fs::rename(&tmp, &blobs).map_err(io(&blobs))
}

pub fn read_git_memory(state: &Path) -> Result<Vec<TaskCommit>, GitMemoryError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let index = dir.join(GIT_MEMORY_INDEX);
    let bytes = std::fs::read(&index).map_err(|source| match source.kind() {
        std::io::ErrorKind::NotFound => GitMemoryError::Missing("git memory".to_string()),
        _ => GitMemoryError::Read {
            path: index.clone(),
            source,
        },
    })?;
    let tasks: Vec<String> =
        serde_json::from_slice(&bytes).map_err(|source| GitMemoryError::BadIndex {
            path: index.clone(),
            source,
        })?;
    tasks
        .into_iter()
        .enumerate()
        .map(|(i, task)| {
            let path = dir.join(format!("{i:06}.patch"));
            let patch =
                std::fs::read(&path).map_err(|source| GitMemoryError::Read { path, source })?;
            Ok(TaskCommit { task, patch })
        })
        .collect()
}

pub fn read_block_memory(state: &Path) -> Result<BTreeMap<String, BlockMemory>, GitMemoryError> {
    let mut out = BTreeMap::new();
    let dir = state.join(GIT_MEMORY_DIR).join("blocks");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(source) => {
            return Err(GitMemoryError::Read {
                path: dir.clone(),
                source,
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|source| GitMemoryError::Read {
            path: dir.clone(),
            source,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(memory) = read_memory_dir(&entry.path())? {
            out.insert(name, memory);
        }
    }
    Ok(out)
}

pub fn read_fetched_blobs(state: &Path) -> Result<Vec<String>, GitMemoryError> {
    fetched_in(&state.join(GIT_MEMORY_DIR).join(FETCHED_BLOBS))
}

fn fetched_in(path: &Path) -> Result<Vec<String>, GitMemoryError> {
    let listed = match std::fs::read_to_string(path) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(GitMemoryError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    listed
        .lines()
        .map(|id| {
            let hex = matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit());
            if hex {
                Ok(id.to_owned())
            } else {
                Err(GitMemoryError::BadObjectId {
                    path: path.to_path_buf(),
                    id: id.to_owned(),
                })
            }
        })
        .collect()
}
