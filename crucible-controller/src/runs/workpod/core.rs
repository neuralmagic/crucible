use crate::wire_enum::wire_enum;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};

pub(crate) const RUN_KIND: &str = "run";

/// A work pod's lifecycle: `running` (pod created, watched) → `succeeded`/`failed` (terminal phase observed) → `collected` (result read, succeeded
/// pod deleted) / `swept` (failed pod's retention elapsed, deleted; or an orphan cleaned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter)]
pub enum WorkPodState {
    Running,
    Succeeded,
    Failed,
    Collected,
    Swept,
}

wire_enum!(WorkPodState, "work-pod state", both, {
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
    pub(crate) pod_uid: Option<String>,
}

impl WorkPodRow {
    /// The note a cancel left on a pod it deleted whose run has not settled yet.
    pub(crate) fn cancellation(&self) -> Option<&str> {
        (self.state == WorkPodState::Running)
            .then_some(self.result.as_deref())
            .flatten()
    }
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
            crate::runs::workpod::ISSUE_KEY_LABEL.to_string(),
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
            crate::runs::workpod::ISSUE_KEY_ANNOTATION.to_string(),
            issue_key.to_string(),
        );
    if let Some((k, v)) = crucible_contract::MANAGED_BY_SELECTOR.split_once('=') {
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
