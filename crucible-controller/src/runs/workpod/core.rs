use crate::runs::contract::RequestKind;
use crate::wire_enum::{ParseError, wire_enum};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};

/// What a dispatched work pod does. `AgentTurn` is one bounded turn (dispatched non-blocking,
/// collected out-of-band on its completion edge — see the module doc); `Run` is a full autoresearch
/// loop pod (hours-long, watched out-of-band by the shared pod watch, its result the published
/// `session.jsonl`). A buildah build kind slots in later without reshaping callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkKind {
    /// One bounded, paid agent turn (a sandboxed `claude` invocation) — see [`TurnKind`].
    AgentTurn(TurnKind),
    /// A full autoresearch loop run for a scoped issue: rendered from the pack manifest, dispatched,
    /// tracked, and GC'd through this primitive, but collected out-of-band. The shared pod-completion
    /// watch drives its `session.jsonl` ingest (where its cost books, once, never here).
    Run,
}

/// The kinds of one-shot agent turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    /// A code-grounded triage-ranking turn (`crucible rank-grounded`).
    GroundedRank,
    /// A scope-propose turn (`crucible scope --propose --json`).
    Scope,
}

impl WorkKind {
    /// The `crucible.io/work-kind` label value the pod carries and the `work_pods.kind` column stores
    /// — the string a sweep reconciles labels ↔ rows on.
    pub(crate) fn label_value(self) -> &'static str {
        match self {
            WorkKind::AgentTurn(t) => t.label_value(),
            WorkKind::Run => "run",
        }
    }

    /// The ledger `kind` this work's cost books under. For [`WorkKind::Run`] this is only the tag
    /// stamped on the `work_pods` row for the audit view — the run's actual `run` ledger row is
    /// booked exactly once by the session ingest, never by this primitive.
    pub(crate) fn cost_tag(self) -> &'static str {
        match self {
            WorkKind::AgentTurn(t) => t.cost_tag(),
            WorkKind::Run => "run",
        }
    }

    /// Parse a `work-kind` label value back to the strong kind; unknown is a corruption error.
    /// Not a [`wire_enum!`]: `AgentTurn` nests [`TurnKind`] and the two label vocabularies
    /// (`label_value` vs the differently-spelled `cost_tag`) aren't a single bijection.
    pub(crate) fn parse_label(s: &str) -> Result<Self, ParseError> {
        match s {
            "grounded-rank" => Ok(WorkKind::AgentTurn(TurnKind::GroundedRank)),
            "scope" => Ok(WorkKind::AgentTurn(TurnKind::Scope)),
            "run" => Ok(WorkKind::Run),
            other => Err(ParseError::Unknown {
                noun: "work-kind",
                value: other.to_string(),
            }),
        }
    }
}

impl From<WorkKind> for RequestKind {
    fn from(kind: WorkKind) -> Self {
        match kind {
            WorkKind::AgentTurn(TurnKind::GroundedRank) => Self::GroundedRank,
            WorkKind::AgentTurn(TurnKind::Scope) => Self::Scope,
            WorkKind::Run => Self::Run,
        }
    }
}

impl TurnKind {
    fn label_value(self) -> &'static str {
        match self {
            TurnKind::GroundedRank => "grounded-rank",
            TurnKind::Scope => "scope",
        }
    }
    fn cost_tag(self) -> &'static str {
        match self {
            TurnKind::GroundedRank => "rank-grounded",
            TurnKind::Scope => "scope",
        }
    }
}

/// A work pod's lifecycle: `queued` (admitted to backpressure, no pod yet) → `running` (pod created,
/// watched) → `succeeded`/`failed` (terminal phase observed) → `collected` (result read, succeeded
/// pod deleted) / `swept` (failed pod's retention elapsed, deleted; or an orphan cleaned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter)]
pub enum WorkPodState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Collected,
    Swept,
}

wire_enum!(WorkPodState, "work-pod state", both, {
    WorkPodState::Queued => "queued",
    WorkPodState::Running => "running",
    WorkPodState::Succeeded => "succeeded",
    WorkPodState::Failed => "failed",
    WorkPodState::Collected => "collected",
    WorkPodState::Swept => "swept",
});

impl WorkPodState {
    /// A terminal-phase state (`succeeded`/`failed`) — the point `terminal_at` is stamped.
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, WorkPodState::Succeeded | WorkPodState::Failed)
    }
}

/// A `work_pods` row read back in full (the DB layer decodes `state` into the strong type).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkPodRow {
    pub(crate) pod_name: String,
    pub kind: String,
    pub issue_key: Option<String>,
    pub(crate) state: WorkPodState,
    pub(crate) cost_tag: String,
    pub(crate) result: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
    pub(crate) terminal_at: Option<String>,
    /// The cluster this pod runs on (`hub` = the controller's own cluster).
    pub(crate) cluster: String,
    /// The UID the API server returned when it created the pod. `None` for a queued row, a pod
    /// that never reached create, and every row written before grants shipped.
    pub(crate) pod_uid: Option<String>,
}

/// A `work_pods` row to insert (a freshly dispatched or queued pod). The DB stamps the timestamps.
#[derive(Debug, Clone)]
pub struct NewWorkPod {
    pub(crate) pod_name: String,
    pub(crate) kind: String,
    pub(crate) issue_key: Option<String>,
    pub(crate) state: WorkPodState,
    pub(crate) cost_tag: String,
    pub(crate) cluster: String,
}

/// Lowercase, map every non-alphanumeric to `-`, and collapse the result to a DNS-1123-label body
/// (`owner/repo#42` → `owner-repo-42`). Leaves trimming/length to the caller.
pub(crate) fn sanitize_dns_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Stamp the metadata every controller-owned work pod shares: the exact issue key as an annotation
/// (round-trips verbatim, unlike the lossy label), the lossy issue-key label hint, the managed-by
/// pod-watch selector, and — when the controller knows its own identity — an ownerReference for kind
/// GC. Shared by [`stamp_pod`] (turns) and [`stamp_run_pod`] (loop runs).
pub(crate) fn apply_managed_meta(pod: &mut Pod, issue_key: &str, owner: Option<OwnerReference>) {
    stamp_managed_meta(&mut pod.metadata, issue_key, owner);
    pod.metadata
        .labels
        .get_or_insert_with(Default::default)
        .insert(
            crate::daemon::ISSUE_KEY_LABEL.to_string(),
            crate::runs::engine::issue_key_label_value(issue_key),
        );
}

/// Stamp the issue-key annotation, the managed-by pod-watch selector, and an optional ownerReference
/// onto any controller-owned object's metadata.
pub(crate) fn stamp_managed_meta(
    meta: &mut ObjectMeta,
    issue_key: &str,
    owner: Option<OwnerReference>,
) {
    meta.annotations
        .get_or_insert_with(Default::default)
        .insert(
            crate::daemon::ISSUE_KEY_ANNOTATION.to_string(),
            issue_key.to_string(),
        );
    if let Some((k, v)) = crate::daemon::MANAGED_BY_SELECTOR.split_once('=') {
        meta.labels
            .get_or_insert_with(Default::default)
            .insert(k.to_string(), v.to_string());
    }
    if let Some(owner) = owner {
        meta.owner_references
            .get_or_insert_with(Default::default)
            .push(owner);
    }
}

/// The controller's own object reference, for owning the turn pods it creates. Sourced from the
/// downward-API env the deployment injects (`CONTROLLER_OWNER_*`); absent → no ownerRef (labels still
/// drive the sweep, so GC still works, just not via k8s cascade).
pub(crate) fn owner_reference_from_env() -> Option<OwnerReference> {
    let name = std::env::var("CONTROLLER_OWNER_NAME")
        .ok()
        .filter(|s| !s.is_empty())?;
    let uid = std::env::var("CONTROLLER_OWNER_UID")
        .ok()
        .filter(|s| !s.is_empty())?;
    let kind = std::env::var("CONTROLLER_OWNER_KIND").unwrap_or_else(|_| "Deployment".to_string());
    let api_version =
        std::env::var("CONTROLLER_OWNER_API_VERSION").unwrap_or_else(|_| "apps/v1".to_string());
    Some(OwnerReference {
        api_version,
        kind,
        name,
        uid,
        controller: Some(true),
        block_owner_deletion: None,
    })
}
