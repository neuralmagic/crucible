//! The run's `[outputs]` bounds on what `crucible-git` lends its token for. `[outputs.draft-pr]`
//! decides every repository it fetches from, pushes to, or opens a pull request on, and
//! `[outputs.issue]` decides where it opens issues; each new pull request or issue spends one of
//! its kind's count. The loop writes the bounds at setup; they are read once and kept, so nothing
//! the run does afterwards can widen them. No bound, no access.

use crucible_contract::git::Bounds;
use crucible_contract::outputs::{
    BoundViolation, OutputKind, ResolvedOutput, ResolvedOutputs, resolve_target,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::OnceCell;

#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error("the run's output bounds are not readable yet at {path}: {reason}")]
    NotYet { path: String, reason: String },
    #[error("this run resolved no [outputs.{kind}] bound, so crucible-git makes no {kind} write")]
    NoBound { kind: OutputKind },
    #[error(transparent)]
    Bound(#[from] BoundViolation),
}

impl Refused {
    pub fn status(&self) -> axum::http::StatusCode {
        match self {
            Refused::NotYet { .. } => axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Refused::NoBound { .. } | Refused::Bound(_) => axum::http::StatusCode::FORBIDDEN,
        }
    }
}

struct Loaded {
    outputs: ResolvedOutputs,
    params: BTreeMap<String, String>,
}

impl Loaded {
    fn bound(&self, kind: OutputKind) -> Result<&ResolvedOutput, Refused> {
        self.outputs.get(kind).ok_or(Refused::NoBound { kind })
    }
}

pub struct Allow {
    file: PathBuf,
    loaded: OnceCell<Loaded>,
    spent: BTreeMap<OutputKind, AtomicU32>,
    created: Mutex<Created>,
}

/// The pull requests and issues this run opened, and the branches it advanced: what its follow-up
/// writes may touch.
#[derive(Default)]
struct Created {
    numbers: HashSet<(OutputKind, String, u64)>,
    nodes: HashMap<String, OutputKind>,
    branches: HashSet<(String, String)>,
}

impl Allow {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            loaded: OnceCell::new(),
            spent: OutputKind::ALL
                .iter()
                .map(|kind| (*kind, AtomicU32::new(0)))
                .collect(),
            created: Mutex::new(Created::default()),
        }
    }

    async fn load(&self) -> Result<&Loaded, Refused> {
        self.loaded
            .get_or_try_init(|| async {
                let raw = tokio::fs::read(&self.file)
                    .await
                    .map_err(|e| self.not_yet(e.to_string()))?;
                let bounds: Bounds =
                    serde_json::from_slice(&raw).map_err(|e| self.not_yet(e.to_string()))?;
                Ok::<_, Refused>(Loaded {
                    outputs: bounds.outputs,
                    params: bounds.params,
                })
            })
            .await
    }

    fn not_yet(&self, reason: String) -> Refused {
        Refused::NotYet {
            path: self.file.display().to_string(),
            reason,
        }
    }

    /// Whether `kind`'s bound admits `repo` (`owner/name`).
    pub async fn reach(&self, kind: OutputKind, repo: &str) -> Result<(), Refused> {
        let loaded = self.load().await?;
        resolve_target(loaded.bound(kind)?, Some(repo), &loaded.params)?;
        Ok(())
    }

    /// Whether the run may fetch from, push to, or open a pull request on `repo`.
    pub async fn repo(&self, repo: &str) -> Result<(), Refused> {
        self.reach(OutputKind::DraftPr, repo).await
    }

    /// Whether the run may read `repo` as its own: one it may open a pull request or an issue on.
    pub async fn readable(&self, repo: &str) -> bool {
        self.repo(repo).await.is_ok() || self.reach(OutputKind::Issue, repo).await.is_ok()
    }

    /// The single repository `kind`'s bound names, when it names one.
    pub async fn target(&self, kind: OutputKind) -> Result<Option<String>, Refused> {
        let loaded = self.load().await?;
        match resolve_target(loaded.bound(kind)?, None, &loaded.params) {
            Ok(target) => Ok(target),
            Err(BoundViolation::NoTarget { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Spend one of `kind`'s count on `repo`.
    pub async fn open(&self, kind: OutputKind, repo: &str) -> Result<(), Refused> {
        let loaded = self.load().await?;
        let bound = loaded.bound(kind)?;
        resolve_target(bound, Some(repo), &loaded.params)?;
        let count = bound.count;
        let exhausted = || Refused::from(BoundViolation::CountExhausted { kind, count });
        self.spent
            .get(&kind)
            .ok_or_else(exhausted)?
            .try_update(Ordering::AcqRel, Ordering::Acquire, |spent| {
                (spent < count).then_some(spent + 1)
            })
            .map(|_| ())
            .map_err(|_| exhausted())
    }

    /// Remember a pull request or issue this run opened on `repo`.
    pub fn record(&self, kind: OutputKind, repo: &str, number: Option<u64>, node: Option<&str>) {
        if let Ok(mut created) = self.created.lock() {
            if let Some(n) = number {
                created.numbers.insert((kind, repo.to_ascii_lowercase(), n));
            }
            if let Some(id) = node {
                created.nodes.insert(id.to_string(), kind);
            }
        }
    }

    /// Whether this run opened `kind` number `number` on `repo`.
    pub fn opened_number(&self, kind: OutputKind, repo: &str, number: u64) -> bool {
        self.created.lock().is_ok_and(|c| {
            c.numbers
                .contains(&(kind, repo.to_ascii_lowercase(), number))
        })
    }

    /// Remember that this run moved `branch` on `repo`.
    pub fn record_advanced(&self, repo: &str, branch: &str) {
        if let Ok(mut created) = self.created.lock() {
            created
                .branches
                .insert((repo.to_ascii_lowercase(), branch.to_string()));
        }
    }

    /// Whether this run moved `branch` on `repo`.
    pub fn advanced(&self, repo: &str, branch: &str) -> bool {
        self.created.lock().is_ok_and(|c| {
            c.branches
                .contains(&(repo.to_ascii_lowercase(), branch.to_string()))
        })
    }

    /// What this run opened with GraphQL node id `id`, if it opened it.
    pub fn opened_node(&self, id: &str) -> Option<OutputKind> {
        self.created
            .lock()
            .ok()
            .and_then(|c| c.nodes.get(id).copied())
    }
}
