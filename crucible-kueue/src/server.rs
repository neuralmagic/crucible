//! The MCP tool surface. Every tool resolves the [`Caller`] the auth layer attached to the HTTP
//! request and acts in the namespace the call names; past submit, mutations need an object this
//! server created for the same run, unless the server runs with [`Ownership::Rbac`].

use crate::access::StatusPart;
use crate::caller::{ActError, Caller, Identity, NameError, Namespace, QueueName, Refusal};
use crate::collector::ResultsDir;
use crate::config::{Config, Labels, Ownership, QUEUE_LABEL};
use crate::hardware;
use crate::kinds;
use crate::kueue::{
    self, ClusterQueue, KubeError, KueueVersion, LocalQueue, ResourceFlavor, Workload,
};
use crate::manifest::{self, ManifestError, Normalized, WorkloadKind};
use crate::namespaces::{self, Namespaces};
use crate::report::{self, Detail, Situation, Until, WaitEnd};
use crate::server::results::ResultsArgs;
use crate::status::{self, Phase, Readiness, Rollup};
use crate::task::{self, Outcome, TaskRef};
use crucible_mcp_auth::access::AccessReview;
use crucible_mcp_auth::kube::USER_CLAIM;
use crucible_mcp_auth::principal::Principal;
use k8s_openapi::api::core::v1::{Event, Node, Pod, Secret, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::ResourceExt;
use kube::api::{
    Api, DeleteParams, DynamicObject, ListParams, LogParams, Patch, PatchParams, PostParams,
};
use kube::core::SelectorExt;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::{Extension, ToolCallContext};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams, ContentBlock,
    CreateTaskResult, DetailedTask, GetSkillRequestParams, GetSkillResult, GetTaskParams,
    GetTaskResult, ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig, Task,
    TaskPayload, TaskStatus, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer};
use rmcp::{ServerHandler, schemars, tool, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "environments")]
mod environments;
pub mod results;

const MAX_WORKLOADS_SHOWN: usize = 20;
/// How long a submit waits for a deleted workload's pull Secret to be collected.
const STALE_PULL_SECRET_WAIT: Duration = Duration::from_secs(15);
const STALE_PULL_SECRET_POLL: Duration = Duration::from_secs(1);
const MAX_REPLICAS: i64 = 1000;
const MAX_LOG_PODS: usize = 4;
const DEFAULT_TAIL: i64 = 200;
const MAX_TAIL: i64 = 2000;
const MAX_LOG_BYTES: i64 = 1024 * 1024;
const DEFAULT_LOG_BUDGET: usize = 16 * 1024;
const MIN_LOG_BUDGET: usize = 1024;
const MAX_PROBLEM_PODS: usize = 5;
const SUMMARY_EVENTS: usize = 10;
const FULL_EVENTS: usize = 15;
const MAX_WAIT_SECONDS: u64 = 50;
const WAIT_POLL: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("request carried no authenticated caller")]
    NoCaller,
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error(transparent)]
    Name(#[from] NameError),
    #[error(transparent)]
    Kube(#[from] KubeError),
    #[error("{kind} {name} not found in namespace {namespace}{}", gone_hint(.kind))]
    NotFound {
        kind: &'static str,
        name: String,
        namespace: String,
    },
    #[error("{kind} {name} was not created by crucible-kueue for run {run}")]
    NotOwned {
        kind: &'static str,
        name: String,
        run: String,
    },
    #[error(
        "plan_hash {got} does not match the manifest (expected {want}); re-run workload_plan and review it"
    )]
    HashMismatch { got: String, want: String },
    #[error(
        "{kind} {name} already exists with different content (plan {existing}); delete it or pick another name"
    )]
    Conflict {
        kind: &'static str,
        name: String,
        existing: String,
    },
    #[error(
        "{kind} {name} was not planned with results, so nothing collects its files; plan it with results naming the directory it writes them to"
    )]
    NoResults { kind: &'static str, name: String },
    #[error("since_time {got:?} is not an RFC 3339 time: {reason}")]
    SinceTime { got: String, reason: String },
    #[error("since_time and since_seconds both given; a log read starts at one of them")]
    TwoSinces,
    #[error("offset pages one pod's whole log: {fix}")]
    Offset { fix: &'static str },
    #[error(
        "a Service named {name} already exists and is not this {kind}'s; delete it or pick another name"
    )]
    ServiceTaken { kind: &'static str, name: String },
    #[error(
        "a NetworkPolicy named {name} already exists and is not this {kind}'s; delete it or pick another name"
    )]
    NetworkPolicyTaken { kind: &'static str, name: String },
    #[error(
        "a Secret named {name} already exists and is not this {kind}'s, so its pods cannot pull \
         with the run's own pull secret; delete the {kind} and that Secret, or pick another name"
    )]
    PullSecretTaken { kind: &'static str, name: String },
    #[error(
        "the run's pull secret {name} is not on this cluster as an image pull Secret; it lasts \
         only while the run does"
    )]
    PullSecretGone { name: String },
    #[error(
        "Secret {name} is not in namespace {namespace}, so it cannot be copied into the \
         environment for the workload's env to read"
    )]
    EnvSecretGone { name: String, namespace: String },
    #[error(
        "a Secret named {name} already exists in the environment and is not this server's copy; \
         delete it so the server can copy namespace {namespace}'s"
    )]
    EnvSecretTaken { name: String, namespace: String },
    #[error("{kind} {name} cannot be resumed: {detail}")]
    NotStopped {
        kind: &'static str,
        name: String,
        detail: &'static str,
    },
    #[error("{kind} has no replicas to scale; workload_scale takes Deployment or StatefulSet")]
    NotScalable { kind: &'static str },
    #[error(
        "{kind} cannot be stopped: Kueue admits its pods one by one and it has no replicas to scale; delete it with workload_delete"
    )]
    NotStoppable { kind: &'static str },
    #[error("replicas must be between 0 and {max}, got {got}")]
    Replicas { got: i64, max: i64 },
    #[error("the API server rejected the {kind}: {message}")]
    Rejected {
        kind: &'static str,
        code: u16,
        message: String,
    },
    #[error("namespace {namespace} does not exist or this server is not installed there; {}", namespaces::describe(.usable))]
    NotServed {
        namespace: String,
        usable: Vec<String>,
    },
    #[error("name a namespace: this token has no default one; {}", namespaces::describe(.usable))]
    NamespaceRequired { usable: Vec<String> },
    #[cfg(feature = "environments")]
    #[error(transparent)]
    Environment(#[from] crate::environment::EnvError),
    #[error("expose is not served in an environment; reach the workload from inside the guest")]
    GuestExpose,
    #[error("the address of this server's results URL, {host}, could not be found: {source}")]
    ResultsAddress {
        host: String,
        #[source]
        source: std::io::Error,
    },
    #[error("the results store failed {what}: {source}")]
    ResultsStore {
        what: String,
        #[source]
        source: std::io::Error,
    },
    #[cfg(feature = "environments")]
    #[error("this cluster serves no LLMWorkloadEnvironment, so it has no environments")]
    NoEnvironments,
    #[cfg(not(feature = "environments"))]
    #[error("this server is built without environments")]
    EnvironmentsDisabled,
    #[error("queue {got} is not environment {environment}'s; omit queue or pass {want}")]
    GuestQueue {
        got: String,
        want: String,
        environment: String,
    },
}

/// Why a batch workload may be gone: a finished one is deleted after its TTL.
fn gone_hint(kind: &str) -> String {
    let batch = WorkloadKind::ALL
        .iter()
        .any(|k| k.is_batch() && k.kind() == kind);
    match batch {
        true => format!("; a finished {kind} is deleted ttlSecondsAfterFinished after it finishes"),
        false => String::new(),
    }
}

impl ToolError {
    pub(crate) fn status(&self) -> &'static str {
        match self {
            Self::Refused(_)
            | Self::Manifest(_)
            | Self::Name(_)
            | Self::NotOwned { .. }
            | Self::HashMismatch { .. }
            | Self::Conflict { .. }
            | Self::ServiceTaken { .. }
            | Self::NetworkPolicyTaken { .. }
            | Self::PullSecretTaken { .. }
            | Self::PullSecretGone { .. }
            | Self::EnvSecretGone { .. }
            | Self::EnvSecretTaken { .. }
            | Self::NoResults { .. }
            | Self::SinceTime { .. }
            | Self::TwoSinces
            | Self::Offset { .. }
            | Self::NotStopped { .. }
            | Self::NotScalable { .. }
            | Self::NotStoppable { .. }
            | Self::Replicas { .. }
            | Self::NoCaller => "refused",
            Self::Rejected { .. } => "rejected",
            Self::NotFound { .. } | Self::NotServed { .. } => "not_found",
            Self::NamespaceRequired { .. } | Self::GuestExpose | Self::GuestQueue { .. } => {
                "refused"
            }
            Self::ResultsStore { .. } | Self::ResultsAddress { .. } => "error",
            #[cfg(feature = "environments")]
            Self::NoEnvironments => "refused",
            #[cfg(not(feature = "environments"))]
            Self::EnvironmentsDisabled => "refused",
            #[cfg(feature = "environments")]
            Self::Environment(
                crate::environment::EnvError::Guest { .. }
                | crate::environment::EnvError::Secret { .. },
            ) => "error",
            #[cfg(feature = "environments")]
            Self::Environment(_) => "refused",
            Self::Kube(e) if e.is_not_found() => "not_found",
            Self::Kube(_) => "error",
        }
    }

    /// The server's own credential was refused: it is not installed in the namespace, so the
    /// API server's message (which names its service account) must not reach the caller.
    fn server_forbidden(&self) -> bool {
        match self {
            Self::Kube(e) => e.code() == Some(403),
            Self::Rejected { code, message, .. } => {
                *code == 403 && !message.contains("admission webhook")
            }
            _ => false,
        }
    }

    /// Whether the same call may succeed later: an admission webhook that refused it may accept
    /// it once the workload settles, and the API server may come back.
    fn retryable(&self) -> bool {
        match self {
            Self::Rejected { code, message, .. } => {
                message.contains("admission webhook") || *code == 409 || *code == 429
            }
            Self::Kube(e) => e.retryable(),
            #[cfg(feature = "environments")]
            Self::Environment(e) => e.retryable(),
            _ => false,
        }
    }
}

fn text_result(body: &Value, is_error: bool) -> CallToolResult {
    let content = vec![ContentBlock::text(body.to_string())];
    if is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

/// Every tool answers JSON text with a `status`. Anything but `ok` is a tool error result.
fn reply(result: Result<Value, ToolError>) -> CallToolResult {
    match result {
        Ok(Value::Object(mut map)) => {
            map.entry("status").or_insert_with(|| json!("ok"));
            text_result(&Value::Object(map), false)
        }
        Ok(other) => text_result(&json!({"status": "ok", "result": other}), false),
        Err(e) => {
            tracing::info!(error = %e, status = e.status(), "tool call refused or failed");
            text_result(
                &json!({"status": e.status(), "error": e.to_string(), "retryable": e.retryable()}),
                true,
            )
        }
    }
}

fn tool_result_outcome(result: &CallToolResult) -> (&'static str, Option<&'static str>) {
    if result.is_error != Some(true) {
        return ("ok", None);
    }
    let parsed = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .and_then(|t| serde_json::from_str::<Value>(&t.text).ok());
    let status = parsed
        .as_ref()
        .and_then(|v| v.get("status").and_then(Value::as_str));
    let error = parsed
        .as_ref()
        .and_then(|v| v.get("error").and_then(Value::as_str))
        .unwrap_or("");
    let outcome = match status {
        Some("refused") => "refused",
        Some("rejected") => "rejected",
        Some("not_found") => "not_found",
        _ => "error",
    };
    let refusal_reason = if outcome == "refused" || outcome == "rejected" {
        Some(classify_refusal_reason(outcome, error))
    } else {
        None
    };
    (outcome, refusal_reason)
}

fn classify_refusal_reason(outcome: &str, error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if outcome == "rejected" {
        return "admission";
    }
    if lower.contains("not created by crucible-kueue") {
        return "ownership";
    }
    if lower.contains("namespace") {
        return "namespace";
    }
    if lower.contains("plan_hash") || lower.contains("already exists") {
        return "conflict";
    }
    if lower.contains("concurrency") || lower.contains("gpu") || lower.contains("quota") {
        return "quota";
    }
    if lower.contains("rbac")
        || lower.contains("forbidden")
        || lower.contains("permission")
        || lower.contains("authenticated caller")
    {
        return "rbac";
    }
    if lower.contains("manifest")
        || lower.contains("allowlist")
        || lower.contains("replicas")
        || lower.contains("not scalable")
        || lower.contains("cannot be stopped")
    {
        return "manifest";
    }
    "other"
}

/// One read of a workload: the object, its pods, and the Workloads Kueue tracks it as.
/// The report keys each part fills.
fn part_keys(part: StatusPart) -> &'static [&'static str] {
    match part {
        StatusPart::Workloads => &[
            "phase",
            "reason",
            "message",
            "workload_counts",
            "next_action",
            "readiness",
            "queue_position",
            "admitted_to",
            "fit",
            "workloads",
            "workloads_total",
        ],
        StatusPart::Pods => &["pods", "problem_pods", "problem_pods_total", "pod_list"],
        StatusPart::Events => &["events"],
    }
}

/// Removes what `omitted` leaves out of a status report and says so under `omitted`.
fn withhold(body: &mut Value, omitted: &[Omitted]) {
    let Some(fields) = body.as_object_mut() else {
        return;
    };
    for o in omitted {
        for key in part_keys(o.part) {
            fields.remove(*key);
        }
    }
    if !omitted.is_empty() {
        fields.insert("omitted".into(), json!(omitted));
    }
}

/// A part of a workload_status report left out, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Omitted {
    pub part: StatusPart,
    pub reason: String,
}

/// The parts of a status report the caller may not read in `namespace`. A caller without a
/// Kubernetes user, or a server without a reviewer, reads every part. A check the reviewer could
/// not make leaves its part out too.
pub async fn omitted_parts(
    reviewer: Option<&dyn AccessReview>,
    principal: Option<&Principal>,
    namespace: &str,
) -> Vec<Omitted> {
    let (Some(reviewer), Some(principal)) = (reviewer, principal) else {
        return Vec::new();
    };
    if !principal.claims.contains_key(USER_CLAIM) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for part in StatusPart::ALL {
        let mut reason = None;
        for check in part.checks(namespace) {
            match reviewer.review(principal, &check).await {
                Ok(true) => {}
                Ok(false) => {
                    reason = Some(part.denied(namespace));
                    break;
                }
                Err(e) => {
                    reason = Some(format!(
                        "your access to {} could not be checked: {e}",
                        check.resource
                    ));
                    break;
                }
            }
        }
        if let Some(reason) = reason {
            out.push(Omitted { part, reason });
        }
    }
    out
}

struct Snapshot {
    object: DynamicObject,
    pods: Vec<Pod>,
    workloads: Vec<Workload>,
    rollup: Rollup,
}

impl Snapshot {
    fn readiness(&self, kind: WorkloadKind) -> Option<Readiness> {
        if kind == WorkloadKind::LLMInferenceService {
            let ready_role = |wanted: &str| {
                self.pods
                    .iter()
                    .filter(|p| report::role(kind, p) == wanted)
                    .filter(|p| report::pod_ready(p))
                    .count()
            };
            return Some(status::llm_service_readiness(
                &self.object.data,
                i64::try_from(ready_role("decode")).unwrap_or(i64::MAX),
                i64::try_from(ready_role("prefill")).unwrap_or(i64::MAX),
                &self.rollup,
            ));
        }
        (!kind.is_batch()).then(|| status::readiness(&self.object.data, &self.rollup))
    }

    fn last_updated(&self) -> Option<String> {
        self.workloads
            .iter()
            .flat_map(|w| w.status.conditions.iter())
            .filter_map(|c| c.last_transition_time.clone())
            .max()
    }
}

#[derive(Serialize)]
struct EventLine {
    time: String,
    object: String,
    #[serde(rename = "type")]
    type_: Option<String>,
    reason: Option<String>,
    message: Option<String>,
    count: Option<i32>,
}

impl EventLine {
    fn line(&self) -> String {
        let mut out = format!(
            "{} {} {} {}: {}",
            self.time,
            self.object,
            self.type_.as_deref().unwrap_or_default(),
            self.reason.as_deref().unwrap_or_default(),
            self.message.as_deref().unwrap_or_default().trim()
        );
        if let Some(n) = self.count.filter(|n| *n > 1) {
            out.push_str(&format!(" (x{n})"));
        }
        out
    }
}

fn internal(e: impl std::fmt::Display) -> McpError {
    McpError::internal_error(e.to_string(), None)
}

fn new_task(namespace: &Namespace, kind: WorkloadKind, name: &str, obj: &DynamicObject) -> Task {
    let id = TaskRef {
        namespace: Some(namespace.to_string()),
        kind,
        name: name.to_string(),
        uid: obj.metadata.uid.clone().unwrap_or_default(),
    }
    .encode();
    let created = obj
        .metadata
        .creation_timestamp
        .as_ref()
        .map(|t| t.0.to_string())
        .unwrap_or_default();
    Task::new(id, TaskStatus::Working, created.clone(), created)
        .with_poll_interval_ms(task::POLL_INTERVAL_MS)
        .with_status_message("submitted; waiting for Kueue admission")
}

fn parse_task(id: &str) -> Result<TaskRef, McpError> {
    TaskRef::parse(id).ok_or_else(|| McpError::invalid_params(format!("unknown task: {id}"), None))
}

fn refused(error: impl std::fmt::Display) -> McpError {
    McpError::invalid_request(error.to_string(), None)
}

fn request_parts(ctx: &RequestContext<RoleServer>) -> Result<&http::request::Parts, ToolError> {
    ctx.extensions
        .get::<http::request::Parts>()
        .ok_or(ToolError::NoCaller)
}

/// The annotations only the server writes: the plan hash and, for a run, the sandbox that acted.
fn stamp(object: &mut DynamicObject, labels: &Labels, plan_hash: &str, actor: Option<&str>) {
    let annotations = object
        .metadata
        .annotations
        .get_or_insert_with(BTreeMap::new);
    annotations.insert(labels.plan_hash.clone(), plan_hash.into());
    if let Some(actor) = actor {
        annotations.insert(labels.actor.clone(), actor.into());
    }
}

/// Whether `caller` created `obj`: this server's managed label, and the caller's run label and
/// kind of owner.
fn created_by(caller: &Caller, obj: &impl ResourceExt, labels: &Labels) -> bool {
    let label = |key: &str| obj.labels().get(key).map(String::as_str);
    label(&labels.managed_by) == Some(labels.manager.as_str())
        && label(&labels.run_id) == Some(caller.run_id.as_str())
        && label(&labels.owner_kind) == Some(caller.owner.as_str())
}

/// Whether `caller` may stop, resume, scale or delete `obj`. Under [`Ownership::Rbac`] the access
/// checks the guard ran already decided.
fn controls(caller: &Caller, obj: &impl ResourceExt, cfg: &Config) -> bool {
    match cfg.ownership {
        Ownership::Managed => created_by(caller, obj, &cfg.labels),
        Ownership::Rbac => true,
    }
}

fn owner_uids(obj: &DynamicObject, pods: &[Pod]) -> Vec<String> {
    obj.metadata
        .uid
        .iter()
        .chain(pods.iter().filter_map(|p| p.metadata.uid.as_ref()))
        .cloned()
        .collect()
}

fn owned_by<'a>(workloads: &'a [Workload], owners: &[String]) -> Vec<&'a Workload> {
    workloads
        .iter()
        .filter(|w| {
            w.metadata
                .owner_references
                .iter()
                .any(|o| owners.contains(&o.uid))
        })
        .collect()
}

fn replicas_of(obj: &DynamicObject) -> i64 {
    obj.data
        .pointer("/spec/replicas")
        .and_then(Value::as_i64)
        .unwrap_or(1)
}

fn identity(parts: &http::request::Parts) -> Result<&Identity, ToolError> {
    parts
        .extensions
        .get::<Identity>()
        .ok_or(ToolError::NoCaller)
}

fn api_rejection_kind(kind: &'static str, err: kube::Error) -> ToolError {
    match err {
        kube::Error::Api(s) if (400..500).contains(&s.code) && s.code != 404 => {
            ToolError::Rejected {
                kind,
                code: s.code,
                message: s.message,
            }
        }
        source => ToolError::Kube(KubeError::api("create", kind.to_string(), source)),
    }
}

fn api_rejection(kind: WorkloadKind, err: kube::Error) -> ToolError {
    api_rejection_kind(kind.kind(), err)
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct QueueArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    /// LocalQueue name in the namespace acted in (queues_list lists them).
    pub queue: String,
}

struct PlanInput<'a> {
    queue: &'a str,
    manifest: Value,
    expose: &'a [u16],
    results: Option<&'a str>,
    cancel_with_run: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PlanArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "environments"), schemars(skip))]
    #[schemars(
        description = "An environment in the namespace (environment_create) to act in instead of the namespace itself: the workload goes to the guest's `default` namespace and the environment's queue."
    )]
    pub environment: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "LocalQueue name in the namespace acted in (queues_list lists them); in an environment, omit it for the environment's own."
    )]
    pub queue: String,
    /// The workload as a JSON object: batch/v1 Job, ray.io/v1 RayJob, leaderworkerset.x-k8s.io/v1
    /// LeaderWorkerSet, apps/v1 Deployment, apps/v1 StatefulSet, jobset.x-k8s.io/v1alpha2 JobSet,
    /// kubeflow.org/v1 PyTorchJob, or serving.kserve.io/v1alpha2 LLMInferenceService (whoami lists
    /// those installed). metadata.name is required;
    /// the namespace and queue label are filled in. Pod templates may not use host access,
    /// privilege, another service account, or scheduling fields that bypass Kueue; the server's
    /// allowlist profile (whoami) decides Secrets, volume claims and tolerations.
    pub manifest: Map<String, Value>,
    /// Ports of a Job, Deployment, StatefulSet or LeaderWorkerSet to expose in the namespace: the
    /// server creates a Service of the workload's name for them (a LeaderWorkerSet's leaders),
    /// deleted with the workload, and plan, submit and status report where to reach it. A Job
    /// that serves ends at its activeDeadlineSeconds and is deleted with its Service after its
    /// ttlSecondsAfterFinished.
    #[serde(default)]
    pub expose: Vec<u16>,
    /// A directory in a Job's containers, as an absolute path, whose files to collect: the
    /// server mounts an empty volume there and adds a container that writes the files it holds
    /// to its own log once the Job's containers exit, whether they passed or failed.
    /// workload_results then lists and returns them. whoami says how many bytes one pod's files
    /// may total; larger artifacts belong in a registry.
    #[serde(default)]
    pub results: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Delete this workload when its owning controller run ends, including cancellation. Defaults to false. Requires a run identity outside an environment; use the same value in plan and submit."
    )]
    pub cancel_with_run: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SubmitArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "environments"), schemars(skip))]
    #[schemars(
        description = "An environment in the namespace (environment_create) to act in instead of the namespace itself: the workload goes to the guest's `default` namespace and the environment's queue."
    )]
    pub environment: Option<String>,
    /// LocalQueue name, the same one passed to workload_plan.
    #[serde(default)]
    pub queue: String,
    /// The manifest exactly as passed to workload_plan.
    pub manifest: Map<String, Value>,
    #[schemars(
        description = "The hash returned by workload_plan with the same queue, manifest, expose, results and cancel_with_run."
    )]
    pub plan_hash: String,
    /// The ports exactly as passed to workload_plan.
    #[serde(default)]
    pub expose: Vec<u16>,
    /// The results directory exactly as passed to workload_plan.
    #[serde(default)]
    pub results: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Delete this workload when its owning controller run ends, including cancellation. Defaults to false. Requires a run identity outside an environment; use the same value in plan and submit."
    )]
    pub cancel_with_run: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkloadRef {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "environments"), schemars(skip))]
    #[schemars(
        description = "An environment in the namespace (environment_create) to act in instead of the namespace itself: the workload goes to the guest's `default` namespace and the environment's queue."
    )]
    pub environment: Option<String>,
    /// The submitted object's kind.
    pub kind: WorkloadKind,
    /// metadata.name of the submitted object.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StatusArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "environments"), schemars(skip))]
    #[schemars(
        description = "An environment in the namespace (environment_create) to act in instead of the namespace itself: the workload goes to the guest's `default` namespace and the environment's queue."
    )]
    pub environment: Option<String>,
    /// The submitted object's kind.
    pub kind: WorkloadKind,
    /// metadata.name of the submitted object.
    pub name: String,
    /// summary (default) or full, which adds every Workload's conditions, the object's status,
    /// and every pod.
    #[serde(default)]
    pub detail: Option<Detail>,
    /// Wait on the server until the workload reaches this point (or passes it), it settles
    /// short of it, a pod is stuck, or timeout_seconds passes; then answer as usual, with `wait`
    /// saying which.
    #[serde(default)]
    pub until: Option<Until>,
    /// How long `until` waits, in seconds (default and max 50).
    #[serde(default)]
    #[schemars(range(min = 1, max = 50))]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LogArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "environments"), schemars(skip))]
    #[schemars(
        description = "An environment in the namespace (environment_create) to act in instead of the namespace itself: the workload goes to the guest's `default` namespace and the environment's queue."
    )]
    pub environment: Option<String>,
    /// The submitted object's kind.
    pub kind: WorkloadKind,
    /// metadata.name of the submitted object.
    pub name: String,
    /// One pod's name; omit for up to four of the workload's pods, failed ones first, then a
    /// RayJob's head and submitter or a LeaderWorkerSet's leader.
    #[serde(default)]
    pub pod: Option<String>,
    /// Container to read; omit for the pod's default container.
    #[serde(default)]
    pub container: Option<String>,
    /// Lines from the end of each log (default 200, or 2000 with grep).
    #[serde(default)]
    #[schemars(range(min = 1, max = 2000))]
    pub tail_lines: Option<i64>,
    /// Only lines written in the last this many seconds.
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub since_seconds: Option<i64>,
    /// Keep only lines containing this text (case-sensitive), applied before the byte budget.
    #[serde(default)]
    pub grep: Option<String>,
    /// Total bytes of log text across all pods (default 16384, max 1048576), or the page size
    /// with offset. Each pod keeps the end of its log; `bytes_omitted` counts what was cut from
    /// the front.
    #[serde(default)]
    #[schemars(range(min = 1024, max = 1048576))]
    pub max_bytes: Option<usize>,
    /// Logs of the previous container instance, after a restart.
    #[serde(default)]
    pub previous: bool,
    /// Keep reading each pod's log for this many seconds (max 50) and answer what it wrote by
    /// then, so a pod that dies and is deleted meanwhile is read to its end. A caller that
    /// repeats the call with since_time reads a log as it is written.
    #[serde(default)]
    #[schemars(range(min = 1, max = 50))]
    pub follow_seconds: Option<u64>,
    /// Only lines written at or after this RFC 3339 time, in place of since_seconds. Without
    /// tail_lines it reads every such line.
    #[serde(default)]
    pub since_time: Option<String>,
    /// Start each line with the RFC 3339 time it was written.
    #[serde(default)]
    pub timestamps: bool,
    /// Read the named pod's log from this byte, max_bytes at a time, in place of its tail. Each
    /// answer gives next_offset to pass next and eof; start at 0 to read the whole log.
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScaleArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "environments"), schemars(skip))]
    #[schemars(
        description = "An environment in the namespace (environment_create) to act in instead of the namespace itself: the workload goes to the guest's `default` namespace and the environment's queue."
    )]
    pub environment: Option<String>,
    /// Deployment or StatefulSet.
    pub kind: WorkloadKind,
    /// metadata.name of the submitted object.
    pub name: String,
    /// Target replica count. Kueue admits a StatefulSet only when scaling to or from zero.
    #[schemars(range(min = 0, max = 1000))]
    pub replicas: i64,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct NamespaceArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ListArgs {
    /// Namespace to act in. A run's token is bound to its own; a person names one they may use.
    #[serde(default)]
    pub namespace: Option<String>,
    /// mine (default): what this run created; managed: what this server created for any run;
    /// all: every Kueue-queued workload of a served kind.
    #[serde(default)]
    pub filter: Option<ListFilter>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListFilter {
    #[default]
    Mine,
    Managed,
    All,
}

/// The label selector `filter` lists objects by.
fn list_selector(filter: ListFilter, labels: &Labels, caller: &Caller) -> String {
    match filter {
        ListFilter::Mine => format!(
            "{}={},{}={},{}={}",
            labels.managed_by,
            labels.manager,
            labels.run_id,
            caller.run_id.as_str(),
            labels.owner_kind,
            caller.owner.as_str()
        ),
        ListFilter::Managed => format!("{}={}", labels.managed_by, labels.manager),
        ListFilter::All => QUEUE_LABEL.to_string(),
    }
}

/// Whether a call only reads its environment or writes into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
}

#[derive(Clone)]
pub struct KueueMcp {
    client: kube::Client,
    kueue: KueueVersion,
    config: Arc<Config>,
    /// The served kinds the cluster has installed.
    kinds: Arc<Vec<WorkloadKind>>,
    namespaces: Arc<Namespaces>,
    skill: Arc<crucible_mcp_skills::SkillBundle>,
    tool_router: ToolRouter<Self>,
    metrics: Option<crate::metrics::Metrics>,
}

#[derive(Serialize)]
struct PodSummary {
    name: String,
    role: &'static str,
    phase: Option<String>,
    node: Option<String>,
    restarts: i32,
    waiting: Vec<String>,
    terminated: Vec<String>,
    /// What each started container runs, as the kubelet resolved it: the image a controller
    /// injected and the digest it pulled.
    images: Vec<ContainerImage>,
}

#[derive(Serialize)]
struct ContainerImage {
    container: String,
    image: String,
    image_id: String,
}

fn pod_summary(kind: WorkloadKind, p: &Pod) -> PodSummary {
    let statuses = p
        .status
        .as_ref()
        .and_then(|s| s.container_statuses.clone())
        .unwrap_or_default();
    PodSummary {
        name: p.metadata.name.clone().unwrap_or_default(),
        role: report::role(kind, p),
        phase: p.status.as_ref().and_then(|s| s.phase.clone()),
        node: p.spec.as_ref().and_then(|s| s.node_name.clone()),
        restarts: statuses.iter().map(|c| c.restart_count).sum(),
        waiting: statuses
            .iter()
            .filter_map(|c| {
                let w = c.state.as_ref()?.waiting.as_ref()?;
                Some(format!(
                    "{}: {} {}",
                    c.name,
                    w.reason.clone().unwrap_or_default(),
                    w.message.clone().unwrap_or_default()
                ))
            })
            .collect(),
        terminated: statuses
            .iter()
            .filter_map(|c| {
                let t = c.state.as_ref()?.terminated.as_ref()?;
                Some(format!(
                    "{}: exit {} {}",
                    c.name,
                    t.exit_code,
                    t.reason.clone().unwrap_or_default()
                ))
            })
            .collect(),
        images: statuses
            .iter()
            .map(|c| ContainerImage {
                container: c.name.clone(),
                image: c.image.clone(),
                image_id: c.image_id.clone(),
            })
            .collect(),
    }
}

impl KueueMcp {
    pub fn new(
        client: kube::Client,
        kueue: KueueVersion,
        config: Arc<Config>,
        kinds: Arc<Vec<WorkloadKind>>,
        namespaces: Arc<Namespaces>,
    ) -> Self {
        let skill = Arc::new(crate::skill::render(&config, &kinds));
        Self {
            client,
            kueue,
            config,
            kinds,
            namespaces,
            skill,
            tool_router: Self::router(),
            metrics: None,
        }
    }

    pub fn with_metrics(mut self, metrics: Option<crate::metrics::Metrics>) -> Self {
        self.metrics = metrics;
        self
    }

    fn router() -> ToolRouter<Self> {
        let router = Self::tool_router();
        #[cfg(feature = "environments")]
        let router = router + Self::environment_router();
        router
    }

    /// Rewrites a failure that means the call named a namespace this server does not serve (its
    /// own credential refused there, a missing namespace default, or a missing LocalQueue outside
    /// the caller's namespaces) into one that lists the namespaces the caller can use.
    #[cfg(feature = "environments")]
    pub(in crate::server) async fn respond(
        &self,
        parts: &http::request::Parts,
        requested: Option<&str>,
        fut: impl std::future::Future<Output = Result<Value, ToolError>>,
    ) -> CallToolResult {
        reply(self.explain(parts, requested, fut.await).await)
    }

    async fn explain(
        &self,
        parts: &http::request::Parts,
        requested: Option<&str>,
        result: Result<Value, ToolError>,
    ) -> Result<Value, ToolError> {
        let Err(e) = result else {
            return result;
        };
        let Some(principal) = parts.extensions.get::<Principal>() else {
            return Err(e);
        };
        let usable = || self.namespaces.usable(principal);
        match e {
            ToolError::Refused(Refusal::NamespaceRequired) => Err(ToolError::NamespaceRequired {
                usable: usable().await,
            }),
            e if e.server_forbidden() => {
                let namespace = requested
                    .or(principal.namespace.as_deref())
                    .unwrap_or_default()
                    .to_string();
                tracing::warn!(error = %e, %namespace, "this server's credential was refused");
                Err(ToolError::NotServed {
                    namespace,
                    usable: usable().await,
                })
            }
            ToolError::NotFound {
                kind: "LocalQueue",
                name,
                namespace,
            } => {
                let usable = usable().await;
                match usable.contains(&namespace) {
                    true => Err(ToolError::NotFound {
                        kind: "LocalQueue",
                        name,
                        namespace,
                    }),
                    false => Err(ToolError::NotServed { namespace, usable }),
                }
            }
            e => Err(e),
        }
    }

    /// The request's identity acting in `namespace` (its own when `None`), when this server serves
    /// that namespace and the token's `namespaces` claim names it; otherwise `not_found`, naming
    /// the namespaces the caller can use.
    async fn served_caller(
        &self,
        parts: &http::request::Parts,
        namespace: Option<&str>,
    ) -> Result<Caller, ToolError> {
        match identity(parts)?.act_in(namespace, &self.namespaces).await {
            Ok(c) => Ok(c),
            Err(ActError::Refused(refusal)) => Err(refusal.into()),
            Err(ActError::NotServed(namespace)) => Err(ToolError::NotServed {
                namespace: namespace.to_string(),
                usable: match parts.extensions.get::<Principal>() {
                    Some(principal) => self.namespaces.usable(principal).await,
                    None => Vec::new(),
                },
            }),
        }
    }

    pub(crate) async fn resolve(
        &self,
        parts: &http::request::Parts,
        namespace: Option<&str>,
        environment: Option<&str>,
        access: Access,
    ) -> Result<Caller, ToolError> {
        let c = self.served_caller(parts, namespace).await?;
        match environment.filter(|e| !e.is_empty()) {
            None => Ok(c),
            Some(name) => self.enter(c, name, access).await,
        }
    }

    #[cfg(not(feature = "environments"))]
    async fn enter(&self, _: Caller, _: &str, _: Access) -> Result<Caller, ToolError> {
        Err(ToolError::EnvironmentsDisabled)
    }

    /// The caller a task request acts as, in the namespace its task id names. The guard has
    /// already checked the method's scope and RBAC on the task's object.
    async fn task_caller(
        &self,
        ctx: &RequestContext<RoleServer>,
        t: &TaskRef,
    ) -> Result<Caller, McpError> {
        let parts = request_parts(ctx).map_err(refused)?;
        self.served_caller(parts, t.namespace.as_deref())
            .await
            .map_err(refused)
    }

    fn objects(&self, c: &Caller) -> kube::Client {
        c.guest
            .as_ref()
            .map_or_else(|| self.client.clone(), |g| g.client.clone())
    }

    fn dynamic(&self, c: &Caller, kind: WorkloadKind) -> Api<DynamicObject> {
        Api::namespaced_with(self.objects(c), c.namespace.as_str(), &kind.api_resource())
    }

    async fn local_queue(&self, caller: &Caller, queue: &str) -> Result<LocalQueue, ToolError> {
        let queue = QueueName::parse(queue)?;
        let ns = caller.kueue_namespace();
        kueue::get::<LocalQueue>(
            &self.client,
            &self.kueue.local_queues(),
            Some(ns),
            queue.as_str(),
        )
        .await
        .map_err(|e| {
            if e.is_not_found() {
                ToolError::NotFound {
                    kind: "LocalQueue",
                    name: queue.to_string(),
                    namespace: ns.to_string(),
                }
            } else {
                e.into()
            }
        })
    }

    async fn cluster_queue(&self, lq: &LocalQueue) -> Result<ClusterQueue, ToolError> {
        Ok(kueue::get(
            &self.client,
            &self.kueue.cluster_queues(),
            None,
            &lq.spec.cluster_queue,
        )
        .await?)
    }

    async fn get_object(
        &self,
        caller: &Caller,
        kind: WorkloadKind,
        name: &str,
    ) -> Result<DynamicObject, ToolError> {
        let ns = caller.namespace.as_str();
        self.dynamic(caller, kind)
            .get(name)
            .await
            .map_err(|source| match source {
                kube::Error::Api(s) if s.code == 404 => ToolError::NotFound {
                    kind: kind.kind(),
                    name: name.to_string(),
                    namespace: ns.to_string(),
                },
                source => ToolError::Kube(KubeError::api(
                    "get",
                    format!("{} {name}", kind.kind()),
                    source,
                )),
            })
    }

    async fn owned_object(
        &self,
        caller: &Caller,
        kind: WorkloadKind,
        name: &str,
    ) -> Result<DynamicObject, ToolError> {
        let obj = self.get_object(caller, kind, name).await?;
        if !controls(caller, &obj, &self.config) {
            return Err(ToolError::NotOwned {
                kind: kind.kind(),
                name: name.to_string(),
                run: caller.run_id.to_string(),
            });
        }
        Ok(obj)
    }

    async fn namespace_workloads(&self, ns: &str) -> Result<Vec<Workload>, ToolError> {
        Ok(kueue::list(
            &self.client,
            &self.kueue.workloads(),
            Some(ns),
            &ListParams::default(),
        )
        .await?)
    }

    /// The object's Workloads: those it owns directly, plus those owned by its pods (Kueue makes
    /// one per Deployment pod, and a StatefulSet's group Workload is owned by its pods while
    /// the set is scaled to zero).
    async fn workloads_of(
        &self,
        c: &Caller,
        obj: &DynamicObject,
        pods: &[Pod],
    ) -> Result<Vec<Workload>, ToolError> {
        let all = self.namespace_workloads(c.kueue_namespace()).await?;
        match &c.guest {
            None => {
                let owners = owner_uids(obj, pods);
                Ok(owned_by(&all, &owners).into_iter().cloned().collect())
            }
            Some(guest) => {
                let hosts: Vec<String> = pods
                    .iter()
                    .filter_map(|p| p.metadata.name.as_deref())
                    .map(|name| guest.host_name(name, c.namespace.as_str()))
                    .collect();
                Ok(all
                    .into_iter()
                    .filter(|w| {
                        w.metadata
                            .owner_references
                            .iter()
                            .any(|r| r.kind == "Pod" && hosts.contains(&r.name))
                    })
                    .collect())
            }
        }
    }

    /// The object's pods, found through its selector or its controller's labels.
    async fn pods_of(
        &self,
        c: &Caller,
        kind: WorkloadKind,
        obj: &DynamicObject,
    ) -> Result<Vec<Pod>, ToolError> {
        let ns = c.namespace.as_str();
        let name = obj.metadata.name.as_deref().unwrap_or_default();
        let object = serde_json::to_value(obj).map_err(|source| KubeError::Decode {
            what: format!("{} {name}", kind.kind()),
            source,
        })?;
        let api: Api<Pod> = Api::namespaced(self.objects(c), ns);
        let api = &api;
        let lists = futures_util::future::try_join_all(
            kinds::pod_selectors(kind, &object)
                .into_iter()
                .map(|selector| async move {
                    let lp = ListParams::default().labels(&selector.to_string());
                    api.list(&lp)
                        .await
                        .map_err(|source| KubeError::api("list", format!("pods of {name}"), source))
                }),
        )
        .await?;
        let mut pods: Vec<Pod> = Vec::new();
        for p in lists.into_iter().flat_map(|found| found.items) {
            if !pods.iter().any(|q| q.metadata.uid == p.metadata.uid) {
                pods.push(p);
            }
        }
        Ok(pods)
    }

    /// The newest events about the named objects, oldest first.
    async fn events_for(&self, c: &Caller, names: &[&str]) -> Result<Vec<EventLine>, ToolError> {
        let api: Api<Event> = Api::namespaced(self.objects(c), c.namespace.as_str());
        let mut out = Vec::new();
        for name in names {
            let lp = ListParams::default().fields(&format!("involvedObject.name={name}"));
            let events = api
                .list(&lp)
                .await
                .map_err(|source| KubeError::api("list", format!("events of {name}"), source))?;
            for e in events.items {
                let time = e
                    .last_timestamp
                    .as_ref()
                    .map(|t| t.0.to_string())
                    .or_else(|| e.event_time.as_ref().map(|t| t.0.to_string()))
                    .unwrap_or_default();
                out.push(EventLine {
                    time,
                    object: format!(
                        "{}/{}",
                        e.involved_object.kind.clone().unwrap_or_default(),
                        name
                    ),
                    type_: e.type_,
                    reason: e.reason,
                    message: e.message,
                    count: e.count,
                });
            }
        }
        out.sort_by(|a, b| a.time.cmp(&b.time));
        Ok(out)
    }

    async fn plan(
        &self,
        caller: &Caller,
        input: PlanInput<'_>,
    ) -> Result<(Normalized, ClusterQueue), ToolError> {
        let PlanInput {
            queue,
            manifest,
            expose,
            results,
            cancel_with_run,
        } = input;
        let queue = match &caller.guest {
            None => queue,
            Some(g) if queue.is_empty() || queue == g.queue.as_str() => g.queue.as_str(),
            Some(g) => {
                return Err(ToolError::GuestQueue {
                    got: queue.to_string(),
                    want: g.queue.to_string(),
                    environment: g.environment.clone(),
                });
            }
        };
        let lq = self.local_queue(caller, queue).await?;
        let queue = QueueName::parse(queue)?;
        let results = results.map(ResultsDir::parse).transpose()?;
        let target = match (&results, &caller.guest, &self.config.results) {
            (Some(_), Some(guest), Some(collector)) => {
                Some(self.guest_target(collector, guest).await?)
            }
            _ => None,
        };
        let normalized = manifest::normalize(manifest, caller, &queue, &self.config)?
            .cancel_with_run(cancel_with_run, caller, &self.config)?
            .collecting(results.as_ref(), target.as_ref(), &self.config)?
            .exposing(expose)?
            .tunneling(caller, &self.config)?;
        let cq = self.cluster_queue(&lq).await?;
        Ok((normalized, cq))
    }

    async fn create(
        &self,
        caller: &Caller,
        n: &Normalized,
        actor: Option<&str>,
        dry_run: bool,
    ) -> Result<DynamicObject, ToolError> {
        let mut object: DynamicObject =
            serde_json::from_value(n.object.clone()).map_err(|source| KubeError::Decode {
                what: format!("normalized {}", n.kind.kind()),
                source,
            })?;
        stamp(&mut object, &self.config.labels, &n.plan_hash, actor);
        let pp = PostParams {
            dry_run,
            field_manager: Some(self.config.labels.manager.to_string()),
        };
        self.dynamic(caller, n.kind)
            .create(&pp, &object)
            .await
            .map_err(|e| api_rejection(n.kind, e))
    }

    /// The docker config of each of the caller's own pull secrets `n`'s pods name, in the order
    /// of `n.pull_copies`, read from the server's pull secret namespace. One that is not there
    /// as an image pull Secret is refused.
    async fn pull_sources(&self, n: &Normalized) -> Result<Vec<Value>, ToolError> {
        let Some(namespace) = self.config.run_pull_secret_namespace.as_deref() else {
            return Ok(Vec::new());
        };
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), namespace);
        let secrets = &secrets;
        futures_util::future::try_join_all(n.pull_copies.iter().map(|copy| async move {
            let gone = || ToolError::PullSecretGone {
                name: copy.source.clone(),
            };
            let secret = secrets
                .get_opt(&copy.source)
                .await
                .map_err(|e| KubeError::api("get", format!("Secret {}", copy.source), e))?
                .ok_or_else(gone)?;
            let secret = serde_json::to_value(&secret).map_err(|source| KubeError::Decode {
                what: format!("Secret {}", copy.source),
                source,
            })?;
            manifest::docker_config(&secret).cloned().ok_or_else(gone)
        }))
        .await
    }

    /// Copy each `--env-secret` Secret `n` names from the environment's host namespace into the
    /// guest namespace `n` goes to, where its pods read it; nothing outside an environment. A copy
    /// carries the server's managed-by label and is refreshed on every call; a Secret of that name
    /// without it is refused. `dry_run` only checks.
    async fn copy_env_secrets(
        &self,
        caller: &Caller,
        n: &Normalized,
        dry_run: bool,
    ) -> Result<(), ToolError> {
        let Some(guest) = &caller.guest else {
            return Ok(());
        };
        let allowed = &self.config.profile.lists.env_secrets;
        let (named, _) = crate::access::referenced(&n.object);
        let home = guest.home.as_str();
        let sources: Api<Secret> = Api::namespaced(self.client.clone(), home);
        let copies: Api<Secret> = Api::namespaced(guest.client.clone(), caller.namespace.as_str());
        let pp = PostParams {
            dry_run,
            field_manager: Some(self.config.labels.manager.to_string()),
        };
        let labels = &self.config.labels;
        for name in named.into_iter().filter(|s| allowed.contains(s)) {
            let source = sources
                .get_opt(&name)
                .await
                .map_err(|e| KubeError::api("get", format!("Secret {name}"), e))?
                .ok_or_else(|| ToolError::EnvSecretGone {
                    name: name.clone(),
                    namespace: home.to_string(),
                })?;
            let mut copy = Secret {
                metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                    name: Some(name.clone()),
                    namespace: Some(caller.namespace.to_string()),
                    labels: Some(BTreeMap::from([(
                        labels.managed_by.clone(),
                        labels.manager.to_string(),
                    )])),
                    ..Default::default()
                },
                data: source.data,
                type_: source.type_,
                ..Default::default()
            };
            let existing = copies
                .get_opt(&name)
                .await
                .map_err(|e| KubeError::api("get", format!("guest Secret {name}"), e))?;
            let written = match existing {
                None => copies.create(&pp, &copy).await,
                Some(old)
                    if old.labels().get(&labels.managed_by).map(String::as_str)
                        == Some(labels.manager.as_str()) =>
                {
                    copy.metadata.resource_version = old.metadata.resource_version;
                    copies.replace(&name, &pp, &copy).await
                }
                Some(_) => {
                    return Err(ToolError::EnvSecretTaken {
                        name,
                        namespace: home.to_string(),
                    });
                }
            };
            written.map_err(|e| KubeError::api("write", format!("guest Secret {name}"), e))?;
        }
        Ok(())
    }

    /// Copy `sources`, as [`Self::pull_sources`] read them, into the caller's namespace under
    /// the names `n`'s pods pull with, owned by `owner` so they are deleted with it; with no
    /// owner, a dry run. A copy that already exists is taken as `owner`'s own unless `owner` is
    /// `fresh`, just created: one left by a deleted workload of the same name is waited out, and
    /// any other is refused.
    async fn copy_pull_secrets(
        &self,
        caller: &Caller,
        n: &Normalized,
        sources: &[Value],
        owner: Option<&DynamicObject>,
        fresh: bool,
    ) -> Result<(), ToolError> {
        let namespace = caller.namespace.as_str();
        let owner_uid = owner.and_then(|o| o.metadata.uid.as_deref());
        let copies: Api<Secret> = Api::namespaced(self.objects(caller), namespace);
        let pp = PostParams {
            dry_run: owner.is_none(),
            field_manager: Some(self.config.labels.manager.to_string()),
        };
        for (copy, source) in n.pull_copies.iter().zip(sources) {
            let wanted = n.pull_secret(copy, namespace, source, owner_uid);
            let secret: Secret =
                serde_json::from_value(wanted).map_err(|source| KubeError::Decode {
                    what: format!("the pull Secret {}", copy.name),
                    source,
                })?;
            let mut waited = Duration::ZERO;
            loop {
                match copies.create(&pp, &secret).await {
                    Ok(_) => break,
                    Err(kube::Error::Api(e)) if e.code == 409 && !fresh => {
                        let existing = copies.get(&copy.name).await.map_err(|source| {
                            KubeError::api("get", format!("Secret {}", copy.name), source)
                        })?;
                        let owned = existing
                            .metadata
                            .owner_references
                            .iter()
                            .flatten()
                            .any(|r| owner_uid == Some(r.uid.as_str()));
                        if !owned {
                            return Err(ToolError::PullSecretTaken {
                                kind: n.kind.kind(),
                                name: copy.name.clone(),
                            });
                        }
                        break;
                    }
                    Err(kube::Error::Api(e)) if e.code == 409 => {
                        if waited >= STALE_PULL_SECRET_WAIT {
                            return Err(ToolError::PullSecretTaken {
                                kind: n.kind.kind(),
                                name: copy.name.clone(),
                            });
                        }
                        tokio::time::sleep(STALE_PULL_SECRET_POLL).await;
                        waited += STALE_PULL_SECRET_POLL;
                    }
                    Err(kube::Error::Api(e)) if (400..500).contains(&e.code) && e.code != 404 => {
                        return Err(ToolError::Rejected {
                            kind: "Secret",
                            code: e.code,
                            message: e.message,
                        });
                    }
                    Err(source) => {
                        return Err(KubeError::api(
                            "create",
                            format!("Secret {}", copy.name),
                            source,
                        )
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    /// Where the Service exposing `n` is reached: its name, its host in the cluster and its ports.
    fn endpoint(&self, namespace: &str, name: &str, ports: &[u16]) -> Value {
        let mut body = json!({
            "name": name,
            "host": format!("{name}.{namespace}.svc.{}", self.config.cluster_domain),
            "ports": ports,
        });
        if let Some(tunnel) = &self.config.tunnel
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("tunnel_port".to_string(), json!(tunnel.port));
            obj.insert(
                "connect_via".to_string(),
                json!("CRUCIBLE_KUEUE_TUNNEL_PROXY"),
            );
            if tunnel.backend == crate::tunnel::TunnelBackend::Crucible {
                obj.insert(
                    "direct_from".to_string(),
                    json!(
                        "this run's own workloads in the namespace, at host and ports without a proxy"
                    ),
                );
            }
        }
        body
    }

    /// Create the Service exposing `n`'s ports, owned by `owner` so it is deleted with it, and
    /// answer where it is reached; nothing when `n` exposes none. One that already exists must be
    /// that workload's own.
    async fn expose(
        &self,
        caller: &Caller,
        n: &Normalized,
        owner: Option<&DynamicObject>,
        dry_run: bool,
    ) -> Result<Option<Value>, ToolError> {
        if caller.guest.is_some() && !n.expose.is_empty() {
            return Err(ToolError::GuestExpose);
        }
        let namespace = caller.namespace.as_str();
        let owner_uid = owner.and_then(|o| o.metadata.uid.as_deref());
        let Some(wanted) = n.service(namespace, &self.config.labels.workload, owner_uid) else {
            return Ok(None);
        };
        self.isolate(namespace, n, owner_uid, dry_run).await?;
        let service: Service =
            serde_json::from_value(wanted).map_err(|source| KubeError::Decode {
                what: format!("the Service of {} {}", n.kind.kind(), n.name),
                source,
            })?;
        let services: Api<Service> = Api::namespaced(self.client.clone(), namespace);
        let pp = PostParams {
            dry_run,
            field_manager: Some(self.config.labels.manager.to_string()),
        };
        match services.create(&pp, &service).await {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 409 => {
                let existing = services.get(&n.name).await.map_err(|source| {
                    KubeError::api("get", format!("Service {}", n.name), source)
                })?;
                let owned = existing
                    .metadata
                    .owner_references
                    .iter()
                    .flatten()
                    .any(|r| owner_uid == Some(r.uid.as_str()));
                if !owned {
                    return Err(ToolError::ServiceTaken {
                        kind: n.kind.kind(),
                        name: n.name.clone(),
                    });
                }
            }
            Err(kube::Error::Api(e)) if (400..500).contains(&e.code) && e.code != 404 => {
                return Err(ToolError::Rejected {
                    kind: "Service",
                    code: e.code,
                    message: e.message,
                });
            }
            Err(source) => {
                return Err(KubeError::api("create", format!("Service {}", n.name), source).into());
            }
        }
        Ok(Some(self.endpoint(namespace, &n.name, &n.expose)))
    }

    /// Create the NetworkPolicy that keeps a tunneled workload's exposed ports to its run's own
    /// workloads; nothing for a workload whose ports are not tunneled.
    async fn isolate(
        &self,
        namespace: &str,
        n: &Normalized,
        owner_uid: Option<&str>,
        dry_run: bool,
    ) -> Result<(), ToolError> {
        let Some(wanted) = n.network_policy(namespace, &self.config.labels, owner_uid)? else {
            return Ok(());
        };
        let policy: NetworkPolicy =
            serde_json::from_value(wanted).map_err(|source| KubeError::Decode {
                what: format!("the NetworkPolicy of {} {}", n.kind.kind(), n.name),
                source,
            })?;
        let policies: Api<NetworkPolicy> = Api::namespaced(self.client.clone(), namespace);
        let pp = PostParams {
            dry_run,
            field_manager: Some(self.config.labels.manager.to_string()),
        };
        match policies.create(&pp, &policy).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 409 => {
                let existing = policies.get(&n.name).await.map_err(|source| {
                    KubeError::api("get", format!("NetworkPolicy {}", n.name), source)
                })?;
                let owned = existing
                    .metadata
                    .owner_references
                    .iter()
                    .flatten()
                    .any(|r| owner_uid == Some(r.uid.as_str()));
                match owned {
                    true => Ok(()),
                    false => Err(ToolError::NetworkPolicyTaken {
                        kind: n.kind.kind(),
                        name: n.name.clone(),
                    }),
                }
            }
            Err(kube::Error::Api(e)) if (400..500).contains(&e.code) && e.code != 404 => {
                Err(ToolError::Rejected {
                    kind: "NetworkPolicy",
                    code: e.code,
                    message: e.message,
                })
            }
            Err(source) => {
                Err(KubeError::api("create", format!("NetworkPolicy {}", n.name), source).into())
            }
        }
    }

    /// Where `object`'s own Service is reached, when it has one.
    async fn exposed(
        &self,
        namespace: &str,
        name: &str,
        object: &DynamicObject,
    ) -> Result<Option<Value>, ToolError> {
        let services: Api<Service> = Api::namespaced(self.client.clone(), namespace);
        let service = services
            .get_opt(name)
            .await
            .map_err(|source| KubeError::api("get", format!("Service {name}"), source))?;
        let Some(service) = service else {
            return Ok(None);
        };
        let uid = object.metadata.uid.as_deref();
        let owned = service
            .metadata
            .owner_references
            .iter()
            .flatten()
            .any(|r| uid == Some(r.uid.as_str()));
        if !owned {
            return Ok(None);
        }
        let ports: Vec<u16> = service
            .spec
            .iter()
            .flat_map(|spec| spec.ports.iter().flatten())
            .filter(|port| port.name.as_deref() != Some("tunnel"))
            .filter_map(|port| u16::try_from(port.port).ok())
            .collect();
        Ok(Some(self.endpoint(namespace, name, &ports)))
    }

    async fn set_replicas(
        &self,
        caller: &Caller,
        r: &WorkloadRef,
        replicas: Option<i64>,
        stopped_annotation: Option<Option<String>>,
    ) -> Result<(), ToolError> {
        let mut patch = json!({});
        if let Some(n) = replicas {
            patch["spec"] = json!({"replicas": n});
        }
        if let Some(value) = stopped_annotation {
            patch["metadata"] =
                json!({"annotations": {self.config.labels.stopped_replicas.as_str(): value}});
        }
        self.dynamic(caller, r.kind)
            .patch(
                &r.name,
                &PatchParams {
                    field_manager: Some(self.config.labels.manager.to_string()),
                    ..PatchParams::default()
                },
                &Patch::Merge(patch),
            )
            .await
            .map_err(|e| match e {
                kube::Error::Api(s) if (400..500).contains(&s.code) && s.code != 404 => {
                    ToolError::Rejected {
                        kind: r.kind.kind(),
                        code: s.code,
                        message: s.message,
                    }
                }
                source => ToolError::Kube(KubeError::api(
                    "patch",
                    format!("{} {}", r.kind.kind(), r.name),
                    source,
                )),
            })?;
        Ok(())
    }

    /// Stop/resume for Deployments and StatefulSets: scale to zero, remembering the replica
    /// count in an annotation, and scale back from it.
    async fn scale_active(
        &self,
        caller: &Caller,
        r: &WorkloadRef,
        obj: &DynamicObject,
        active: bool,
    ) -> Result<Value, ToolError> {
        let current = replicas_of(obj);
        let remembered = obj
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(&self.config.labels.stopped_replicas))
            .and_then(|v| v.parse::<i64>().ok());
        match (active, current, remembered) {
            (false, 0, _) => Ok(json!({"replicas": 0, "note": "already stopped"})),
            (false, n, _) => {
                self.set_replicas(caller, r, Some(0), Some(Some(n.to_string())))
                    .await?;
                Ok(json!({"replicas": 0, "stopped_from": n}))
            }
            (true, 0, Some(n)) => {
                self.set_replicas(caller, r, Some(n), Some(None)).await?;
                Ok(json!({"replicas": n}))
            }
            (true, 0, None) => Err(ToolError::NotStopped {
                kind: r.kind.kind(),
                name: r.name.clone(),
                detail: "it is at 0 replicas but was not stopped by workload_stop; use workload_scale",
            }),
            (true, n, _) => Ok(json!({"replicas": n, "note": "already running"})),
        }
    }

    async fn set_active(
        &self,
        caller: &Caller,
        r: &WorkloadRef,
        active: bool,
    ) -> Result<Value, ToolError> {
        if !r.kind.is_scalable()
            && (caller.guest.is_some() || r.kind.admission() == manifest::Admission::PerPod)
        {
            return Err(ToolError::NotStoppable {
                kind: r.kind.kind(),
            });
        }
        let obj = self.owned_object(caller, r.kind, &r.name).await?;
        if r.kind.is_scalable() {
            return self.scale_active(caller, r, &obj, active).await;
        }
        let ns = caller.kueue_namespace();
        let pods = self.pods_of(caller, r.kind, &obj).await?;
        let wls = self.workloads_of(caller, &obj, &pods).await?;
        if wls.is_empty() {
            return Err(ToolError::NotFound {
                kind: "Workload",
                name: format!("owned by {} {}", r.kind.kind(), r.name),
                namespace: ns.to_string(),
            });
        }
        let api: Api<DynamicObject> =
            Api::namespaced_with(self.client.clone(), ns, &self.kueue.workloads());
        let mut names = Vec::with_capacity(wls.len());
        for wl in wls {
            api.patch(
                &wl.metadata.name,
                &PatchParams::default(),
                &Patch::Merge(json!({"spec": {"active": active}})),
            )
            .await
            .map_err(|source| {
                KubeError::api("patch", format!("Workload {}", wl.metadata.name), source)
            })?;
            names.push(wl.metadata.name);
        }
        let mut body = json!({"workload": names[0], "active": active});
        if names.len() > 1 {
            body["workloads"] = json!(names);
        }
        Ok(body)
    }

    async fn snapshot(
        &self,
        c: &Caller,
        kind: WorkloadKind,
        name: &str,
    ) -> Result<Snapshot, ToolError> {
        let object = self.get_object(c, kind, name).await?;
        let pods = self.pods_of(c, kind, &object).await?;
        let workloads = self.workloads_of(c, &object, &pods).await?;
        let rollup = status::rollup(&workloads.iter().collect::<Vec<_>>());
        Ok(Snapshot {
            object,
            pods,
            workloads,
            rollup,
        })
    }

    /// Where the pending Workloads stand in their LocalQueue, and the first one's position, or
    /// why the visibility API could not say.
    async fn queue_positions(&self, ns: &str, pending: &[&Workload]) -> (Value, Option<i64>) {
        let Some(first) = pending.first() else {
            return (Value::Null, None);
        };
        let line = match kueue::pending_in_local_queue(
            &self.client,
            self.kueue,
            ns,
            &first.spec.queue_name,
            1000,
        )
        .await
        {
            Ok(line) => line,
            Err(e) => return (json!(format!("unavailable: {e}")), None),
        };
        let mut positions = Vec::new();
        let mut head = None;
        for w in pending {
            if let Some(p) = line.iter().find(|p| p.metadata.name == w.metadata.name) {
                head.get_or_insert(p.position_in_local_queue);
                positions.push(json!({"workload": w.metadata.name, "in_local_queue": p.position_in_local_queue, "in_cluster_queue": p.position_in_cluster_queue}));
            }
        }
        (json!(positions), head)
    }

    /// The plan's fit estimate against the queue as it is now; for a Deployment, one pod's.
    async fn refit(
        &self,
        c: &Caller,
        kind: WorkloadKind,
        snap: &Snapshot,
    ) -> Result<kueue::FitReport, String> {
        let queue = snap
            .workloads
            .first()
            .map(|w| w.spec.queue_name.clone())
            .unwrap_or_default();
        let lq = self
            .local_queue(c, &queue)
            .await
            .map_err(|e| e.to_string())?;
        let cq = self.cluster_queue(&lq).await.map_err(|e| e.to_string())?;
        let object = serde_json::to_value(&snap.object).map_err(|e| e.to_string())?;
        let sets = manifest::pod_sets_of(kind, &object).map_err(|e| e.to_string())?;
        match kind.admission() {
            manifest::Admission::PerPod => {
                let mut worst: Option<kueue::FitReport> = None;
                for set in &sets {
                    let fit = kueue::fit(&set.per_pod, &cq);
                    let rank = |v: kueue::Verdict| match v {
                        kueue::Verdict::FitsNow => 0,
                        kueue::Verdict::WaitsForQuota => 1,
                        kueue::Verdict::NeverFits => 2,
                    };
                    if worst
                        .as_ref()
                        .is_none_or(|cur| rank(fit.verdict) > rank(cur.verdict))
                    {
                        worst = Some(fit);
                    }
                }
                Ok(worst.unwrap_or_else(|| kueue::fit(&BTreeMap::new(), &cq)))
            }
            manifest::Admission::AllOrNothing => {
                Ok(kueue::fit(&manifest::total_requests(&sets), &cq))
            }
        }
    }

    async fn report(
        &self,
        c: &Caller,
        kind: WorkloadKind,
        name: &str,
        snap: &Snapshot,
        detail: Detail,
        omitted: &[Omitted],
    ) -> Value {
        let reads = |part: StatusPart| !omitted.iter().any(|o| o.part == part);
        let (workloads_read, pods_read) = (reads(StatusPart::Workloads), reads(StatusPart::Pods));
        let head = &snap.rollup.headline;
        let readiness = snap.readiness(kind);
        let pending: Vec<&Workload> = match workloads_read {
            true => snap
                .workloads
                .iter()
                .filter(|w| status::phase(Some(w)).phase == Phase::Pending)
                .collect(),
            false => Vec::new(),
        };
        let ((queue_position, position), fit) =
            tokio::join!(self.queue_positions(c.kueue_namespace(), &pending), async {
                match (workloads_read, head.phase) {
                    (true, Phase::Pending) => Some(self.refit(c, kind, snap).await),
                    _ => None,
                }
            });
        let problems = match pods_read {
            true => report::problem_pods(kind, &snap.pods),
            false => Vec::new(),
        };
        let mut names = vec![name];
        if workloads_read {
            names.extend(
                snap.workloads
                    .iter()
                    .take(3)
                    .map(|w| w.metadata.name.as_str()),
            );
        }
        match (pods_read, problems.is_empty()) {
            (false, _) => {}
            (true, true) => names.extend(snap.pods.iter().take(2).map(report::pod_name)),
            (true, false) => names.extend(
                problems
                    .iter()
                    .take(MAX_PROBLEM_PODS)
                    .map(|p| p.name.as_str()),
            ),
        }
        let events = match reads(StatusPart::Events) {
            true => Some(self.events_for(c, &names).await),
            false => None,
        };
        let retention_seconds = snap
            .object
            .data
            .pointer("/spec/ttlSecondsAfterFinished")
            .and_then(Value::as_i64);
        let next_action = report::next_action(&Situation {
            kind,
            rollup: &snap.rollup,
            readiness,
            fit: fit
                .as_ref()
                .and_then(|f| f.as_ref().ok())
                .map(|f| f.verdict),
            position,
            problems: &problems,
            retention_seconds,
        });
        let admitted_to = snap
            .workloads
            .iter()
            .find_map(|w| w.status.admission.as_ref())
            .map(|a| {
                json!({
                    "cluster_queue": a.get("clusterQueue"),
                    "flavors": a.get("podSetAssignments").and_then(Value::as_array).map(|sets| {
                        sets.iter()
                            .map(|p| (p.get("name").and_then(Value::as_str).unwrap_or_default().to_string(), p.get("flavors").cloned().unwrap_or(Value::Null)))
                            .collect::<serde_json::Map<_, _>>()
                    }),
                })
            });
        let mut body = json!({
            "kind": kind,
            "name": name,
            "phase": head.phase,
            "reason": head.reason,
            "message": head.message,
            "workload_counts": snap.rollup.counts,
            "next_action": next_action,
            "pods": {"total": snap.pods.len(), "by_state": report::pod_counts(&snap.pods)},
            "problem_pods": problems.iter().take(MAX_PROBLEM_PODS).collect::<Vec<_>>(),
        });
        let mut set = |key: &str, value: Value| {
            if !value.is_null() {
                body[key] = value;
            }
        };
        set("readiness", json!(readiness));
        set("queue_position", queue_position);
        set("admitted_to", json!(admitted_to));
        if problems.len() > MAX_PROBLEM_PODS {
            set("problem_pods_total", json!(problems.len()));
        }
        set("retention_seconds_after_finish", json!(retention_seconds));
        match (&fit, detail) {
            (None, _) => {}
            (Some(Err(e)), _) => set("fit", json!(format!("unavailable: {e}"))),
            (Some(Ok(f)), Detail::Summary) => set(
                "fit",
                json!({"verdict": f.verdict, "cluster_queue": f.cluster_queue}),
            ),
            (Some(Ok(f)), Detail::Full) => set("fit", json!(f)),
        }
        let keep = match detail {
            Detail::Summary => SUMMARY_EVENTS,
            Detail::Full => FULL_EVENTS,
        };
        set(
            "events",
            match (events, detail) {
                (None, _) => Value::Null,
                (Some(Err(e)), _) => json!(format!("unavailable: {e}")),
                (Some(Ok(ev)), Detail::Summary) => json!(
                    ev[ev.len().saturating_sub(keep)..]
                        .iter()
                        .map(EventLine::line)
                        .collect::<Vec<_>>()
                ),
                (Some(Ok(ev)), Detail::Full) => json!(ev[ev.len().saturating_sub(keep)..]),
            },
        );
        match detail {
            Detail::Summary => set(
                "object_status",
                report::scalar_status(snap.object.data.get("status")),
            ),
            Detail::Full => {
                set("admission", json!(kind.admission()));
                set(
                    "object_status",
                    snap.object
                        .data
                        .get("status")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                set("workloads_total", json!(snap.workloads.len()));
                set(
                    "workloads",
                    json!(
                        snap.workloads
                            .iter()
                            .take(MAX_WORKLOADS_SHOWN)
                            .map(|w| json!({
                                "name": w.metadata.name,
                                "phase": status::phase(Some(w)).phase,
                                "queue": w.spec.queue_name,
                                "active": w.spec.active.unwrap_or(true),
                                "admission": w.status.admission,
                                "admission_checks": w.status.admission_checks,
                                "requeue_state": w.status.requeue_state,
                                "conditions": w.status.conditions,
                            }))
                            .collect::<Vec<_>>()
                    ),
                );
                set(
                    "pod_list",
                    json!(
                        snap.pods
                            .iter()
                            .map(|p| pod_summary(kind, p))
                            .collect::<Vec<_>>()
                    ),
                );
            }
        }
        withhold(&mut body, omitted);
        body
    }

    /// workload_status: one report, or with `until` the report once the wait ends. `omitted` are
    /// the parts the caller may not read, left out of the report.
    async fn status(
        &self,
        c: &Caller,
        args: StatusArgs,
        omitted: &[Omitted],
    ) -> Result<Value, ToolError> {
        let started = Instant::now();
        let timeout = Duration::from_secs(
            args.timeout_seconds
                .unwrap_or(MAX_WAIT_SECONDS)
                .clamp(1, MAX_WAIT_SECONDS),
        );
        let mut snap = self.snapshot(c, args.kind, &args.name).await?;
        let mut wait = Value::Null;
        if let Some(until) = args.until {
            let ended = loop {
                if report::reached(
                    until,
                    args.kind,
                    &snap.rollup,
                    snap.readiness(args.kind),
                    &snap.pods,
                ) {
                    break WaitEnd::Reached;
                }
                if report::settled(&snap.rollup) {
                    break WaitEnd::Settled;
                }
                if report::stuck(&report::problem_pods(args.kind, &snap.pods)) {
                    break WaitEnd::Stuck;
                }
                if started.elapsed() + WAIT_POLL > timeout {
                    break WaitEnd::Timeout;
                }
                tokio::time::sleep(WAIT_POLL).await;
                let left = timeout.saturating_sub(started.elapsed());
                match tokio::time::timeout(left, self.snapshot(c, args.kind, &args.name)).await {
                    Ok(next) => snap = next?,
                    Err(_) => break WaitEnd::Timeout,
                }
            };
            wait = json!({
                "until": until,
                "reached": ended == WaitEnd::Reached,
                "ended": ended,
                "waited_seconds": started.elapsed().as_secs(),
            });
        }
        let mut body = self
            .report(
                c,
                args.kind,
                &args.name,
                &snap,
                args.detail.unwrap_or_default(),
                omitted,
            )
            .await;
        if !wait.is_null() {
            body["wait"] = wait;
        }
        if args.kind.takes_service()
            && c.guest.is_none()
            && let Some(service) = self
                .exposed(c.namespace.as_str(), &args.name, &snap.object)
                .await?
        {
            body["service"] = service;
        }
        Ok(body)
    }

    /// Resolves a task id to its object in the caller's namespace. A malformed id is an unknown
    /// task; a well-formed one whose object is gone, or was recreated under the same name, says so.
    async fn task_object(
        &self,
        c: &Caller,
        id: &str,
    ) -> Result<(TaskRef, DynamicObject), McpError> {
        let t = TaskRef::parse(id)
            .ok_or_else(|| McpError::invalid_params(format!("unknown task: {id}"), None))?;
        let obj = match self.get_object(c, t.kind, &t.name).await {
            Ok(o) => o,
            Err(ToolError::NotFound { .. }) => {
                return Err(McpError::invalid_params(
                    task::gone(&t, self.config.lifetimes.ttl_seconds_after_finished),
                    None,
                ));
            }
            Err(e) => return Err(internal(e)),
        };
        if obj.metadata.uid.as_deref() != Some(t.uid.as_str()) {
            return Err(McpError::invalid_params(task::replaced(&t), None));
        }
        Ok((t, obj))
    }

    async fn annotate(
        &self,
        c: &Caller,
        kind: WorkloadKind,
        name: &str,
        key: &str,
        value: &str,
    ) -> Result<(), ToolError> {
        self.dynamic(c, kind)
            .patch(
                name,
                &PatchParams {
                    field_manager: Some(self.config.labels.manager.to_string()),
                    ..PatchParams::default()
                },
                &Patch::Merge(json!({"metadata": {"annotations": {key: value}}})),
            )
            .await
            .map_err(|source| {
                KubeError::api("annotate", format!("{} {name}", kind.kind()), source)
            })?;
        Ok(())
    }

    /// A batch workload's task state. A completed task carries the status report, less the parts
    /// in `omitted`.
    async fn detailed_task(
        &self,
        c: &Caller,
        t: &TaskRef,
        omitted: &[Omitted],
    ) -> Result<DetailedTask, ToolError> {
        let snap = self.snapshot(c, t.kind, &t.name).await?;
        let full = serde_json::to_value(&snap.object).map_err(|source| KubeError::Decode {
            what: format!("{} {}", t.kind.kind(), t.name),
            source,
        })?;
        let outcome = task::outcome(&full, &snap.rollup, &self.config.labels.task_cancelled);
        let created = snap
            .object
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|ts| ts.0.to_string())
            .unwrap_or_default();
        let updated = snap.last_updated().unwrap_or_else(|| created.clone());
        let base = |status: TaskStatus, message: &str| {
            Task::new(t.encode(), status, created.clone(), updated.clone())
                .with_poll_interval_ms(task::POLL_INTERVAL_MS)
                .with_status_message(message.to_string())
        };
        Ok(match outcome {
            Outcome::Working { message } => {
                DetailedTask::new(base(TaskStatus::Working, &message), TaskPayload::Working)
            }
            Outcome::Cancelled => DetailedTask::new(
                base(TaskStatus::Cancelled, "cancelled"),
                TaskPayload::Cancelled,
            ),
            Outcome::Completed { failed, message } => {
                let report = self
                    .report(c, t.kind, &t.name, &snap, Detail::Summary, omitted)
                    .await;
                let result = text_result(&task::completed_body(failed, &message, report), failed);
                let result = match serde_json::to_value(result) {
                    Ok(Value::Object(map)) => map,
                    Ok(_) | Err(_) => serde_json::Map::new(),
                };
                DetailedTask::new(
                    base(TaskStatus::Completed, &message),
                    TaskPayload::Completed { result },
                )
            }
        })
    }
}

#[tool_router]
impl KueueMcp {
    #[tool(
        description = "Who this token acts as: its run, launcher, Kubernetes user, and default namespace.",
        annotations(title = "Who am I", read_only_hint = true, open_world_hint = false)
    )]
    async fn whoami(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<NamespaceArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let id = identity(&parts)?;
                let namespace = match self.served_caller(&parts, args.namespace.as_deref()).await {
                    Ok(c) => Some(c.namespace.to_string()),
                    Err(ToolError::Refused(Refusal::NamespaceRequired)) => None,
                    Err(e) => return Err(e),
                };
                let usable = match parts.extensions.get::<Principal>() {
                    Some(p) => self.namespaces.usable(p).await,
                    None => Vec::new(),
                };
                let local_queues = self.kueue.local_queues();
                let params = ListParams::default();
                let listed = futures_util::future::join_all(usable.iter().map(|ns| {
                    kueue::list::<LocalQueue>(&self.client, &local_queues, Some(ns), &params)
                }))
                .await;
                let mut queues = serde_json::Map::new();
                for (ns, listed) in usable.iter().zip(listed) {
                    let names: Vec<String> = listed
                        .map(|qs| qs.into_iter().map(|q| q.metadata.name).collect())
                        .unwrap_or_default();
                    queues.insert(ns.clone(), json!(names));
                }
                Ok(json!({
                    "run_id": id.run_id.as_str(),
                    "namespace": namespace,
                    "namespaces": usable,
                    "queues": queues,
                    "launched_by": id.launched_by.as_str(),
                    "kube_user": id.kube_user,
                    "submittable_kinds": self.kinds.iter().map(|k| format!("{} {}", k.api_version(), k.kind())).collect::<Vec<_>>(),
                    "ownership": self.config.ownership,
                    "allowlist_profile": self.config.profile.name,
                    "results_max_bytes": self.config.results.as_ref().map(|r| r.max_bytes),
                }))
            }
            .await)
            .await,
        )
    }

    #[tool(
        description = "LocalQueues in the namespace, with their ClusterQueue and pending/admitted counts.",
        annotations(title = "List queues", read_only_hint = true, open_world_hint = false)
    )]
    async fn queues_list(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<NamespaceArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(
                &parts,
                requested.as_deref(),
                async {
                    let c = self
                        .served_caller(&parts, args.namespace.as_deref())
                        .await?;
                    let all: Vec<LocalQueue> = kueue::list(
                        &self.client,
                        &self.kueue.local_queues(),
                        Some(c.namespace.as_str()),
                        &ListParams::default(),
                    )
                    .await?;
                    let rows: Vec<Value> = all
                        .into_iter()
                        .map(|q| {
                            json!({
                                "queue": q.metadata.name,
                                "cluster_queue": q.spec.cluster_queue,
                                "stop_policy": q.spec.stop_policy,
                                "pending": q.status.pending_workloads,
                                "reserving": q.status.reserving_workloads,
                                "admitted": q.status.admitted_workloads,
                                "active": kueue::is_true(&q.status.conditions, "Active"),
                            })
                        })
                        .collect();
                    Ok(json!({"namespace": c.namespace.as_str(), "queues": rows}))
                }
                .await,
            )
            .await,
        )
    }

    #[tool(
        description = "Quota, usage, borrowing, preemption, and the pending line for one LocalQueue's ClusterQueue.",
        annotations(
            title = "Describe a queue",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn queue_describe(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<QueueArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let c = self.served_caller(&parts, args.namespace.as_deref()).await?;
                let lq = self.local_queue(&c, &args.queue).await?;
                let cq = self.cluster_queue(&lq).await?;
                let usage: BTreeMap<(String, String), (Value, Value)> = cq
                    .status
                    .flavors_usage
                    .iter()
                    .flat_map(|f| {
                        f.resources
                            .iter()
                            .map(|r| ((f.name.clone(), r.name.clone()), (r.total.clone(), r.borrowed.clone())))
                    })
                    .collect();
                let quotas: Vec<Value> = cq
                    .spec
                    .resource_groups
                    .iter()
                    .flat_map(|g| g.flavors.iter())
                    .flat_map(|f| {
                        let usage = &usage;
                        f.resources.iter().map(move |r| {
                            let (used, borrowed) = usage
                                .get(&(f.name.clone(), r.name.clone()))
                                .cloned()
                                .unwrap_or((json!("0"), json!("0")));
                            json!({
                                "flavor": f.name,
                                "resource": r.name,
                                "nominal": r.nominal_quota,
                                "borrowing_limit": r.borrowing_limit,
                                "lending_limit": r.lending_limit,
                                "used": used,
                                "borrowed": borrowed,
                            })
                        })
                    })
                    .collect();
                let pending = kueue::pending_in_local_queue(&self.client, self.kueue, c.namespace.as_str(), &lq.metadata.name, 50).await?;
                Ok(json!({
                    "queue": lq.metadata.name,
                    "cluster_queue": cq.metadata.name,
                    "cohort": cq.spec.cohort_name,
                    "queueing_strategy": cq.spec.queueing_strategy,
                    "stop_policy": cq.spec.stop_policy,
                    "preemption": cq.spec.preemption,
                    "fair_sharing": cq.status.fair_sharing,
                    "admission_checks": cq.spec.admission_checks_strategy,
                    "conditions": cq.status.conditions,
                    "counts": {
                        "cluster_queue": {"pending": cq.status.pending_workloads, "reserving": cq.status.reserving_workloads, "admitted": cq.status.admitted_workloads},
                        "local_queue": {"pending": lq.status.pending_workloads, "reserving": lq.status.reserving_workloads, "admitted": lq.status.admitted_workloads},
                    },
                    "quotas": quotas,
                    "pending_in_local_queue": pending,
                }))
            }
            .await)
            .await,
        )
    }

    #[tool(
        description = "Hardware behind a queue: each ResourceFlavor's node labels, taints, and topology joined with the GPU nodes it can land on.",
        annotations(
            title = "Describe a queue's hardware",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn hardware_describe(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<QueueArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let c = self.served_caller(&parts, args.namespace.as_deref()).await?;
                let lq = self.local_queue(&c, &args.queue).await?;
                let (cq, nodes) = tokio::try_join!(self.cluster_queue(&lq), async {
                    Api::<Node>::all(self.client.clone())
                        .list(&ListParams::default())
                        .await
                        .map_err(|source| ToolError::from(KubeError::api("list", "nodes", source)))
                })?;
                let nodes: Vec<Node> = nodes.items;
                let resource_flavors = self.kueue.resource_flavors();
                let wanted: Vec<_> = cq
                    .spec
                    .resource_groups
                    .iter()
                    .flat_map(|group| group.flavors.iter().map(move |f| (group, f)))
                    .collect();
                let fetched = futures_util::future::try_join_all(wanted.iter().map(|(_, f)| {
                    kueue::get::<ResourceFlavor>(&self.client, &resource_flavors, None, &f.name)
                }))
                .await?;
                let flavors: Vec<_> = wanted
                    .iter()
                    .zip(&fetched)
                    .map(|((group, _), rf)| {
                        hardware::describe(rf, &group.covered_resources, &nodes, &self.config.hardware)
                    })
                    .collect();
                Ok(json!({"queue": lq.metadata.name, "cluster_queue": cq.metadata.name, "flavors": flavors}))
            }
            .await)
            .await,
        )
    }

    #[tool(
        description = "Validate a workload without creating it: pins it to the namespace and queue, runs a server-side dry run, and estimates whether the queue's quota can admit it (fit: fits_now, waits_for_quota, never_fits). Returns the plan_hash workload_submit requires, how long a finished Job or RayJob is kept (finished_retention_seconds), and server_changes: what the server added, such as the image pull secret an image's registry needs. Planning a workload already submitted with the same plan answers the same plan again; one of that name with other content is refused. With expose, a Job, Deployment, StatefulSet or LeaderWorkerSet also gets a Service of its name for those ports, and service says where it will be reached. With results, a Job's files in that directory are collected when its containers exit, for workload_results to return.",
        annotations(
            title = "Plan a workload",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_plan(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<PlanArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let c = self.resolve(&parts, args.namespace.as_deref(), args.environment.as_deref(), Access::Read).await?;
                let actor = identity(&parts)?.actor.as_deref();
                let (n, cq) = self
                    .plan(
                        &c,
                        PlanInput {
                            queue: &args.queue,
                            manifest: Value::Object(args.manifest),
                            expose: &args.expose,
                            results: args.results.as_deref(),
                            cancel_with_run: args.cancel_with_run,
                        },
                    )
                    .await?;
                let pull_sources = self.pull_sources(&n).await?;
                let (dry_run, service) = match self.create(&c, &n, actor, true).await {
                    Ok(_) => {
                        self.copy_pull_secrets(&c, &n, &pull_sources, None, false).await?;
                        self.copy_env_secrets(&c, &n, true).await?;
                        ("accepted", self.expose(&c, &n, None, true).await?)
                    }
                    Err(ToolError::Rejected { code: 409, .. })
                        if self.get_object(&c, n.kind, &n.name).await.is_ok() =>
                    {
                        let existing = self.owned_object(&c, n.kind, &n.name).await?;
                        let hash = existing
                            .metadata
                            .annotations
                            .as_ref()
                            .and_then(|a| a.get(&self.config.labels.plan_hash))
                            .cloned()
                            .unwrap_or_default();
                        if hash != n.plan_hash {
                            return Err(ToolError::Conflict {
                                kind: n.kind.kind(),
                                name: n.name,
                                existing: hash,
                            });
                        }
                        let service = (!n.expose.is_empty())
                            .then(|| self.endpoint(c.namespace.as_str(), &n.name, &n.expose));
                        ("already submitted with this plan", service)
                    }
                    Err(e) => return Err(e),
                };
                let totals: BTreeMap<String, String> =
                    n.total_requests().into_iter().map(|(k, v)| (k, v.to_string())).collect();
                let pod_sets: Vec<Value> = n
                    .pod_sets
                    .iter()
                    .map(|p| {
                        json!({
                            "name": p.name,
                            "count": p.count,
                            "per_pod": p.per_pod.iter().map(|(k, v)| (k.clone(), v.to_string())).collect::<BTreeMap<_, _>>(),
                        })
                    })
                    .collect();
                Ok(json!({
                    "kind": n.kind,
                    "name": n.name,
                    "plan_hash": n.plan_hash,
                    "finished_retention_seconds": n.retention_seconds(),
                    "server_changes": n.server_changes,
                    "dry_run": dry_run,
                    "admission": n.kind.admission(),
                    "pod_sets": pod_sets,
                    "total_requests": totals,
                    "fit": kueue::fit(&n.total_requests(), &cq),
                    "service": service,
                    "manifest": n.object,
                }))
            }
            .await)
            .await,
        )
    }

    #[tool(
        description = "Create a planned workload. The manifest, queue, expose, results and cancel_with_run must be the ones passed to workload_plan and plan_hash must match. Resubmitting an identical plan is a no-op. service says where an exposed workload is reached once its pods are ready.",
        annotations(
            title = "Submit a workload",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_submit(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(args): Parameters<SubmitArgs>,
    ) -> CallToolResponse {
        let wants_task = ctx
            .client_capabilities()
            .is_some_and(|c| c.supports_tasks());
        let parts = ctx.extensions.get::<http::request::Parts>();
        let requested = args.namespace.clone();
        let submitted: Result<(Value, Option<Task>), ToolError> = async {
                let parts = parts.ok_or(ToolError::NoCaller)?;
                let c = self.resolve(parts, args.namespace.as_deref(), args.environment.as_deref(), Access::Write).await?;
                let actor = identity(parts)?.actor.as_deref();
                let (n, _) = self
                    .plan(
                        &c,
                        PlanInput {
                            queue: &args.queue,
                            manifest: Value::Object(args.manifest),
                            expose: &args.expose,
                            results: args.results.as_deref(),
                            cancel_with_run: args.cancel_with_run,
                        },
                    )
                    .await?;
                let pull_sources = self.pull_sources(&n).await?;
                if n.plan_hash != args.plan_hash {
                    return Err(ToolError::HashMismatch {
                        got: args.plan_hash,
                        want: n.plan_hash,
                    });
                }
                self.copy_env_secrets(&c, &n, false).await?;
                match self.create(&c, &n, actor, false).await {
                    Ok(obj) => {
                        tracing::info!(kind = n.kind.kind(), name = %n.name, namespace = %c.namespace, run = %c.run_id, "workload submitted");
                        let task = (n.kind.is_batch() && c.guest.is_none()).then(|| new_task(&c.namespace, n.kind, &n.name, &obj));
                        let setup = async {
                            self.copy_pull_secrets(&c, &n, &pull_sources, Some(&obj), true).await?;
                            self.expose(&c, &n, Some(&obj), false).await
                        }
                        .await;
                        let service = match setup {
                            Ok(service) => service,
                            Err(err) => {
                                let dp = DeleteParams {
                                    preconditions: obj.metadata.uid.clone().map(|uid| {
                                        kube::api::Preconditions {
                                            uid: Some(uid),
                                            resource_version: None,
                                        }
                                    }),
                                    ..DeleteParams::background()
                                };
                                if let Err(rollback_err) = self
                                    .dynamic(&c, n.kind)
                                    .delete(&n.name, &dp)
                                    .await
                                {
                                    tracing::warn!(
                                        kind = n.kind.kind(),
                                        name = %n.name,
                                        namespace = %c.namespace,
                                        error = %rollback_err,
                                        "failed to roll back workload after setup failure"
                                    );
                                }
                                return Err(err);
                            }
                        };
                        Ok((json!({"kind": n.kind, "name": n.name, "uid": obj.metadata.uid, "task_id": task.as_ref().map(|t| t.task_id.clone()), "finished_retention_seconds": n.retention_seconds(), "service": service, "submitted": true}), task))
                    }
                    Err(ToolError::Rejected { code: 409, .. }) if self.get_object(&c, n.kind, &n.name).await.is_ok() => {
                        let existing = self.owned_object(&c, n.kind, &n.name).await?;
                        let hash = existing
                            .metadata
                            .annotations
                            .as_ref()
                            .and_then(|a| a.get(&self.config.labels.plan_hash))
                            .cloned()
                            .unwrap_or_default();
                        if hash != n.plan_hash {
                            return Err(ToolError::Conflict {
                                kind: n.kind.kind(),
                                name: n.name,
                                existing: hash,
                            });
                        }
                        let task = (n.kind.is_batch() && c.guest.is_none()).then(|| new_task(&c.namespace, n.kind, &n.name, &existing));
                        self.copy_pull_secrets(&c, &n, &pull_sources, Some(&existing), false).await?;
                        let service = self.expose(&c, &n, Some(&existing), false).await?;
                        Ok((json!({"kind": n.kind, "name": n.name, "uid": existing.metadata.uid, "task_id": task.as_ref().map(|t| t.task_id.clone()), "finished_retention_seconds": n.retention_seconds(), "service": service, "submitted": false, "note": "already submitted with this plan"}), task))
                    }
                    Err(e) => Err(e),
                }
            }
            .await;
        match submitted {
            Ok((_, Some(task))) if wants_task => {
                CallToolResponse::Task(CreateTaskResult::new(task))
            }
            Ok((body, _)) => reply(Ok(body)).into(),
            Err(e) => match parts {
                Some(p) => reply(self.explain(p, requested.as_deref(), Err(e)).await).into(),
                None => reply(Err(e)).into(),
            },
        }
    }

    #[tool(
        description = "Where a workload is: Kueue phase and why it is not admitted, queue position and fit while pending, pod counts, the pods with problems and their exit messages, recent events, and next_action. With until, waits on the server (up to 50s) for admitted, running, ready or finished instead of polling.",
        annotations(
            title = "Workload status",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_status(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<StatusArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(
                &parts,
                requested.as_deref(),
                async {
                    let c = self
                        .resolve(
                            &parts,
                            args.namespace.as_deref(),
                            args.environment.as_deref(),
                            Access::Read,
                        )
                        .await?;
                    let omitted = match c.guest {
                        Some(_) => Vec::new(),
                        None => {
                            omitted_parts(
                                self.namespaces.reviewer(),
                                parts.extensions.get::<Principal>(),
                                c.namespace.as_str(),
                            )
                            .await
                        }
                    };
                    self.status(&c, args, &omitted).await
                }
                .await,
            )
            .await,
        )
    }

    #[tool(
        description = "Workloads in the namespace with their Kueue phase: by default those this run created; filter=managed adds other runs', filter=all every Kueue-queued workload of a served kind, however it was created.",
        annotations(
            title = "List workloads",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_list(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<ListArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let c = self.served_caller(&parts, args.namespace.as_deref()).await?;
                let ns = c.namespace.as_str();
                let labels = &self.config.labels;
                let selector = list_selector(args.filter.unwrap_or_default(), labels, &c);
                let (workloads, pods) = tokio::try_join!(self.namespace_workloads(ns), async {
                    Api::<Pod>::namespaced(self.client.clone(), ns)
                        .list(&ListParams::default())
                        .await
                        .map_err(|source| ToolError::from(KubeError::api("list", "pods", source)))
                })?;
                let pods: Vec<Pod> = pods.items;
                let mut rows = Vec::new();
                for &kind in self.kinds.iter() {
                    let objs = match self.dynamic(&c, kind).list(&ListParams::default().labels(&selector)).await {
                        Ok(list) => list.items,
                        Err(kube::Error::Api(s)) if s.code == 404 => continue,
                        Err(source) => {
                            return Err(KubeError::api("list", kind.kind(), source)
                            .into());
                        }
                    };
                    for o in objs {
                        let name = o.metadata.name.clone().unwrap_or_default();
                        let selectors = serde_json::to_value(&o)
                            .map(|v| kinds::pod_selectors(kind, &v))
                            .unwrap_or_default();
                        let none = BTreeMap::new();
                        let its_pods: Vec<Pod> = pods
                            .iter()
                            .filter(|p| {
                                let l = p.metadata.labels.as_ref().unwrap_or(&none);
                                selectors.iter().any(|s| s.matches(l))
                            })
                            .cloned()
                            .collect();
                        let owners = owner_uids(&o, &its_pods);
                        let p = status::rollup(&owned_by(&workloads, &owners));
                        rows.push(json!({
                            "kind": kind,
                            "name": name,
                            "run": o.metadata.labels.as_ref().and_then(|l| l.get(&labels.run_id)),
                            "managed": o.metadata.labels.as_ref().and_then(|l| l.get(&labels.managed_by)).is_some_and(|v| v == labels.manager.as_str()),
                            "queue": o.metadata.labels.as_ref().and_then(|l| l.get(QUEUE_LABEL)),
                            "phase": p.headline.phase,
                            "counts": p.counts,
                            "reason": p.headline.reason,
                            "created": o.metadata.creation_timestamp.map(|t| t.0.to_string()),
                        }));
                    }
                }
                Ok(json!({"namespace": ns, "workloads": rows}))
            }
            .await)
            .await,
        )
    }

    #[tool(
        description = "Tail container logs of a workload's pods within a byte budget (16 KiB by default, up to 1 MiB): failed pods first, then a RayJob's head and submitter or a LeaderWorkerSet's leader. Filter with grep and since_seconds or since_time. With follow_seconds it keeps reading for that long, so a pod that dies meanwhile is read to its end. To read one pod's whole log, name the pod and pass offset 0, then each answer's next_offset until eof; max_bytes is the page size.",
        annotations(
            title = "Workload logs",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_logs(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<LogArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(
                &parts,
                requested.as_deref(),
                async {
                    let c = self
                        .resolve(
                            &parts,
                            args.namespace.as_deref(),
                            args.environment.as_deref(),
                            Access::Read,
                        )
                        .await?;
                    let ns = c.namespace.as_str();
                    let page = log_page_request(&args)?;
                    let obj = self.get_object(&c, args.kind, &args.name).await?;
                    let mut pods = self.pods_of(&c, args.kind, &obj).await?;
                    if let Some(want) = &args.pod {
                        pods.retain(|p| p.metadata.name.as_deref() == Some(want.as_str()));
                        if pods.is_empty() {
                            return Err(ToolError::NotFound {
                                kind: "Pod",
                                name: want.clone(),
                                namespace: ns.to_string(),
                            });
                        }
                    }
                    let total = pods.len();
                    pods.sort_by(|a, b| {
                        (report::log_priority(args.kind, a), report::pod_name(a))
                            .cmp(&(report::log_priority(args.kind, b), report::pod_name(b)))
                    });
                    pods.truncate(MAX_LOG_PODS);
                    let api: Api<Pod> = Api::namespaced(self.objects(&c), ns);
                    let grep = args.grep.as_deref().filter(|g| !g.is_empty());
                    let default_tail = if grep.is_some() {
                        MAX_TAIL
                    } else {
                        DEFAULT_TAIL
                    };
                    let budget = log_budget(args.max_bytes);
                    let since_time = match args.since_time.as_deref() {
                        None => None,
                        Some(_) if args.since_seconds.is_some() => {
                            return Err(ToolError::TwoSinces);
                        }
                        Some(raw) => Some(raw.parse::<jiff::Timestamp>().map_err(|e| {
                            ToolError::SinceTime {
                                got: raw.to_string(),
                                reason: e.to_string(),
                            }
                        })?),
                    };
                    if let (Some(page), [pod]) = (page, pods.as_slice()) {
                        let lp = LogParams {
                            container: args
                                .container
                                .clone()
                                .or_else(|| report::default_container(pod)),
                            since_time,
                            timestamps: args.timestamps,
                            previous: args.previous,
                            ..LogParams::default()
                        };
                        return self.log_page(&api, args.kind, pod, lp, page).await;
                    }
                    let tail_lines = match (args.tail_lines, since_time) {
                        (None, Some(_)) => None,
                        (lines, _) => Some(lines.unwrap_or(default_tail).clamp(1, MAX_TAIL)),
                    };
                    let follow_until = args.follow_seconds.map(|s| {
                        tokio::time::Instant::now()
                            + Duration::from_secs(s.clamp(1, MAX_WAIT_SECONDS))
                    });
                    let follow_cap = (budget / pods.len().max(1)).max(1);
                    let (full_tx, full_rx) = tokio::sync::watch::channel(false);
                    let reads = pods.iter().map(|p| {
                        let name = report::pod_name(p).to_string();
                        let container = args
                            .container
                            .clone()
                            .or_else(|| report::default_container(p));
                        let lp = LogParams {
                            container: container.clone(),
                            tail_lines,
                            since_seconds: args.since_seconds.filter(|s| *s > 0),
                            since_time,
                            timestamps: args.timestamps,
                            limit_bytes: follow_until.is_none().then_some(MAX_LOG_BYTES),
                            previous: args.previous,
                            follow: follow_until.is_some(),
                            ..LogParams::default()
                        };
                        let api = &api;
                        let full_tx = &full_tx;
                        let full_rx = full_rx.clone();
                        async move {
                            let read = match follow_until {
                                None => api.logs(&name, &lp).await,
                                Some(until) => {
                                    follow_log(api, &name, &lp, until, follow_cap, full_tx, full_rx)
                                        .await
                                }
                            };
                            (name, container, read)
                        }
                    });
                    let mut fetched = Vec::new();
                    for (p, (name, container, read)) in
                        pods.iter().zip(futures_util::future::join_all(reads).await)
                    {
                        let text = match read {
                            Ok(t) => Ok(match grep {
                                Some(g) => report::grep(&t, g),
                                None => t,
                            }),
                            Err(kube::Error::Api(s)) => Err(s.message),
                            Err(source) => {
                                return Err(KubeError::api("read logs of", name, source).into());
                            }
                        };
                        fetched.push((p, container, text));
                    }
                    let sizes: Vec<usize> = fetched
                        .iter()
                        .map(|(_, _, t)| t.as_ref().map_or(0, String::len))
                        .collect();
                    let grants = report::budget(&sizes, budget);
                    let mut omitted_total = 0;
                    let mut logs = Vec::new();
                    for ((p, container, text), grant) in fetched.iter().zip(grants) {
                        let mut entry = json!({
                            "pod": report::pod_name(p),
                            "role": report::role(args.kind, p),
                            "phase": report::pod_state(p),
                        });
                        if let Some(c) = container {
                            entry["container"] = json!(c);
                        }
                        match text {
                            Ok(t) => {
                                let (kept, omitted) = report::tail(t, grant);
                                entry["log"] = json!(kept);
                                if omitted > 0 {
                                    entry["bytes_omitted"] = json!(omitted);
                                    omitted_total += omitted;
                                }
                            }
                            Err(message) => {
                                entry["error"] = json!(format!("unavailable: {message}"))
                            }
                        }
                        logs.push(entry);
                    }
                    Ok(json!({
                        "pods_total": total,
                        "pods_shown": logs.len(),
                        "budget_bytes": budget,
                        "truncated": omitted_total > 0,
                        "bytes_omitted": omitted_total,
                        "logs": logs,
                    }))
                }
                .await,
            )
            .await,
        )
    }

    #[tool(
        description = "The files a Job planned with results left in its results directory, from its newest pod: their paths and sizes, and, for the paths named or with all, their contents within a byte budget (16 KiB by default, at most 16 MiB; files past it are named in omitted). state is collected, pending (the Job's containers have not exited), refused (the files are over the server's limit) or failed. A file that is not UTF-8 text comes back as base64. download names where the whole archive streams from; the client library's results() writes every file to a directory. The server keeps the files until the Job is deleted, by workload_delete or after finished_retention_seconds.",
        annotations(
            title = "Workload results",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_results(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<ResultsArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(
                &parts,
                requested.as_deref(),
                async {
                    let c = self
                        .resolve(
                            &parts,
                            args.namespace.as_deref(),
                            args.environment.as_deref(),
                            Access::Read,
                        )
                        .await?;
                    self.results(&c, args).await
                }
                .await,
            )
            .await,
        )
    }

    #[tool(
        description = "Set the replica count of a Deployment or StatefulSet this run submitted. New Deployment pods queue individually; a StatefulSet scales only to or from zero.",
        annotations(
            title = "Scale a workload",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_scale(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<ScaleArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let c = self.resolve(&parts, args.namespace.as_deref(), args.environment.as_deref(), Access::Write).await?;
                if !args.kind.is_scalable() {
                    return Err(ToolError::NotScalable {
                        kind: args.kind.kind(),
                    });
                }
                if !(0..=MAX_REPLICAS).contains(&args.replicas) {
                    return Err(ToolError::Replicas {
                        got: args.replicas,
                        max: MAX_REPLICAS,
                    });
                }
                let r = WorkloadRef {
                    namespace: args.namespace,
                    environment: args.environment,
                    kind: args.kind,
                    name: args.name,
                };
                let obj = self.owned_object(&c, r.kind, &r.name).await?;
                let from = replicas_of(&obj);
                self.set_replicas(&c, &r, Some(args.replicas), Some(None))
                    .await?;
                Ok(json!({"kind": r.kind, "name": r.name, "replicas": args.replicas, "from": from}))
            }
            .await)
            .await,
        )
    }

    #[tool(
        description = "Hold a submitted workload out of the queue until workload_resume. Jobs, RayJobs, and LeaderWorkerSets are deactivated in Kueue (evicted if admitted); Deployments and StatefulSets scale to zero and remember their replica count. An LLMInferenceService cannot be stopped, only deleted.",
        annotations(
            title = "Stop a workload",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_stop(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(r): Parameters<WorkloadRef>,
    ) -> CallToolResult {
        let requested = r.namespace.clone();
        reply(
            self.explain(
                &parts,
                requested.as_deref(),
                async {
                    let c = self
                        .resolve(
                            &parts,
                            r.namespace.as_deref(),
                            r.environment.as_deref(),
                            Access::Write,
                        )
                        .await?;
                    self.set_active(&c, &r, false).await
                }
                .await,
            )
            .await,
        )
    }

    #[tool(
        description = "Return a stopped workload to its queue.",
        annotations(
            title = "Resume a workload",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_resume(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(r): Parameters<WorkloadRef>,
    ) -> CallToolResult {
        let requested = r.namespace.clone();
        reply(
            self.explain(
                &parts,
                requested.as_deref(),
                async {
                    let c = self
                        .resolve(
                            &parts,
                            r.namespace.as_deref(),
                            r.environment.as_deref(),
                            Access::Write,
                        )
                        .await?;
                    self.set_active(&c, &r, true).await
                }
                .await,
            )
            .await,
        )
    }

    #[tool(
        description = "Delete a workload this run submitted, along with its pods.",
        annotations(
            title = "Delete a workload",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_delete(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(r): Parameters<WorkloadRef>,
    ) -> CallToolResult {
        let requested = r.namespace.clone();
        reply(
            self.explain(&parts, requested.as_deref(), async {
                let c = self.resolve(&parts, r.namespace.as_deref(), r.environment.as_deref(), Access::Write).await?;
                let obj = self.owned_object(&c, r.kind, &r.name).await?;
                let dp = DeleteParams {
                    preconditions: obj.metadata.uid.clone().map(|uid| kube::api::Preconditions {
                        uid: Some(uid),
                        resource_version: None,
                    }),
                    ..DeleteParams::background()
                };
                self.dynamic(&c, r.kind)
                    .delete(&r.name, &dp)
                    .await
                    .map_err(|source| KubeError::api("delete", format!("{} {}", r.kind.kind(), r.name), source))?;
                tracing::info!(kind = r.kind.kind(), name = %r.name, namespace = %c.namespace, "workload deleted");
                self.forget_results(&c, r.kind, &obj).await;
                Ok(json!({"kind": r.kind, "name": r.name, "deleted": true}))
            }
            .await)
            .await,
        )
    }
}

const MAX_PAGED_LOG_OFFSET: usize = 64 * 1024 * 1024;

impl KueueMcp {
    /// Removes a deleted Job's stored results; the store's sweep catches any this misses.
    async fn forget_results(&self, c: &Caller, kind: WorkloadKind, obj: &DynamicObject) {
        let Some(collector) = &self.config.results else {
            return;
        };
        if kind != WorkloadKind::Job {
            return;
        }
        let name = obj.metadata.name.as_deref().unwrap_or_default();
        let uid = obj.metadata.uid.as_deref().unwrap_or_default();
        let Ok(key) = results::results_key(c, name, uid) else {
            return;
        };
        if let Err(error) = collector.store.forget(&key).await {
            tracing::warn!(namespace = %c.namespace, job = name, %error, "removing a deleted Job's results failed");
        }
    }

    async fn log_page(
        &self,
        api: &Api<Pod>,
        kind: WorkloadKind,
        pod: &Pod,
        mut lp: LogParams,
        req: PageRequest,
    ) -> Result<Value, ToolError> {
        let name = report::pod_name(pod);
        let failed = |source| KubeError::api("read logs of", name.to_string(), source);
        lp.limit_bytes = Some(req.limit_bytes);
        let timeout = Duration::from_secs(MAX_WAIT_SECONDS);
        let read = tokio::time::timeout(timeout, async {
            let stream = api.log_stream(name, &lp).await.map_err(failed)?;
            read_log_page(stream, req)
                .await
                .map_err(|e| failed(kube::Error::ReadEvents(e)))
        })
        .await
        .map_err(|_| {
            failed(kube::Error::ReadEvents(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out reading log page",
            )))
        })??;
        let mut body = json!({
            "pod": name,
            "role": report::role(kind, pod),
            "phase": report::pod_state(pod),
            "offset": req.offset,
            "page_bytes": req.page,
            "log": read.log,
            "next_offset": read.next_offset,
            "eof": read.size.is_some(),
        });
        if let Some(c) = lp.container {
            body["container"] = json!(c);
        }
        if let Some(size) = read.size {
            body["size"] = json!(size);
        }
        Ok(body)
    }
}

/// The byte offset and page size of a paged log read, refused when the call does not name
/// exactly one pod or narrows the log in a way that moves byte positions between calls.
fn log_page_request(args: &LogArgs) -> Result<Option<PageRequest>, ToolError> {
    let Some(offset) = args.offset else {
        return Ok(None);
    };
    let fix = if args.pod.is_none() {
        "name the pod to read"
    } else if args.grep.is_some() {
        "drop grep"
    } else if args.tail_lines.is_some() {
        "drop tail_lines"
    } else if args.since_seconds.is_some() {
        "drop since_seconds, or use since_time"
    } else if args.follow_seconds.is_some() {
        "drop follow_seconds"
    } else if offset > MAX_PAGED_LOG_OFFSET {
        "offset exceeds the 64 MiB paging limit; use tail_lines or since_time"
    } else {
        let page = log_budget(args.max_bytes);
        let limit_bytes = offset
            .checked_add(page + 1)
            .and_then(|end| i64::try_from(end).ok())
            .ok_or(ToolError::Offset {
                fix: "pass an offset a previous answer gave",
            })?;
        return Ok(Some(PageRequest {
            offset,
            page,
            limit_bytes,
        }));
    };
    Err(ToolError::Offset { fix })
}

fn log_budget(max_bytes: Option<usize>) -> usize {
    max_bytes
        .unwrap_or(DEFAULT_LOG_BUDGET)
        .clamp(MIN_LOG_BUDGET, MAX_LOG_BYTES as usize)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageRequest {
    offset: usize,
    page: usize,
    /// One byte past the page, so a full page shows whether the log goes on.
    limit_bytes: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct LogPage {
    log: String,
    next_offset: usize,
    /// The log's length in bytes, known once the page reaches its end.
    size: Option<usize>,
}

/// The `page` bytes of `log` from `offset`, ending on a UTF-8 character boundary, holding at
/// most one page in memory.
async fn read_log_page(
    log: impl futures_util::AsyncRead,
    PageRequest { offset, page, .. }: PageRequest,
) -> std::io::Result<LogPage> {
    use futures_util::AsyncReadExt;
    let mut log = std::pin::pin!(log);
    let mut skipped = 0;
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    while kept.len() <= page {
        let n = log.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let skip = (offset - skipped).min(n);
        skipped += skip;
        let rest = &chunk[skip..n];
        let take = (page + 1 - kept.len()).min(rest.len());
        kept.extend_from_slice(&rest[..take]);
    }
    if kept.len() <= page {
        return Ok(LogPage {
            log: String::from_utf8_lossy(&kept).into_owned(),
            next_offset: skipped + kept.len(),
            size: Some(skipped + kept.len()),
        });
    }
    kept.truncate(page);
    let cut = (page.saturating_sub(3)..page)
        .rev()
        .find(|&i| kept[i] & 0xC0 != 0x80)
        .filter(|&i| std::str::from_utf8(&kept[i..]).is_err_and(|e| e.error_len().is_none()))
        .unwrap_or(page);
    Ok(LogPage {
        log: String::from_utf8_lossy(&kept[..cut]).into_owned(),
        next_offset: skipped + cut,
        size: None,
    })
}

async fn follow_log(
    api: &Api<Pod>,
    pod: &str,
    lp: &LogParams,
    until: tokio::time::Instant,
    cap: usize,
    full_tx: &tokio::sync::watch::Sender<bool>,
    mut full_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<String, kube::Error> {
    let stream = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(until) => return Ok(String::new()),
        _ = full_rx.wait_for(|&hit| hit) => return Ok(String::new()),
        res = api.log_stream(pod, lp) => res?,
    };
    let stream = std::pin::pin!(stream);
    Ok(read_log_bounded(stream, pod, until, cap, full_tx, &mut full_rx).await)
}

async fn read_log_bounded<R: futures_util::AsyncRead + Unpin>(
    mut stream: R,
    pod: &str,
    until: tokio::time::Instant,
    cap: usize,
    full_tx: &tokio::sync::watch::Sender<bool>,
    full_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> String {
    use futures_util::AsyncReadExt;
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    while kept.len() < cap {
        let want = chunk.len().min(cap - kept.len());
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(until) => break,
            _ = full_rx.wait_for(|&hit| hit) => break,
            res = stream.read(&mut chunk[..want]) => match res {
                Ok(0) => break,
                Ok(n) => kept.extend_from_slice(&chunk[..n]),
                Err(e) => {
                    tracing::debug!(pod, error = %e, "log stream ended early");
                    break;
                }
            },
        }
    }
    if kept.len() >= cap {
        let _ = full_tx.send(true);
        if let Some(end) = kept.iter().rposition(|&b| b == b'\n') {
            kept.truncate(end + 1);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn duration(seconds: i64) -> String {
    match seconds {
        s if s > 0 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s > 0 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// The server instructions for this deployment's kinds, lifetimes, ownership and allowlist.
pub fn instructions(cfg: &Config, kinds: &[WorkloadKind]) -> String {
    let names: Vec<&str> = kinds.iter().map(|k| k.kind()).collect();
    let lists = &cfg.profile.lists;
    let lifetime = match (
        cfg.lifetimes.active_deadline_seconds,
        cfg.lifetimes.ttl_seconds_after_finished,
    ) {
        (None, None) => "A batch workload keeps its own activeDeadlineSeconds and ttlSecondsAfterFinished; plan and submit report its retention as finished_retention_seconds.".to_string(),
        (deadline, ttl) => {
            let runs = deadline
                .map(|d| format!("runs at most {} (activeDeadlineSeconds)", duration(d)))
                .unwrap_or_else(|| "runs until it ends".into());
            let kept = ttl
                .map(|t| format!(" and is deleted {} after it finishes (ttlSecondsAfterFinished), with its pods, logs and task,", duration(t)))
                .unwrap_or_default();
            format!("A batch workload {runs}{kept} unless its manifest sets its own; plan and submit report this as finished_retention_seconds. Read the outcome and logs before then.")
        }
    };
    let control = match cfg.ownership {
        Ownership::Managed => {
            "workload_stop, workload_resume, workload_scale and workload_delete act only on workloads this server created for the caller's run."
        }
        Ownership::Rbac => {
            "workload_stop, workload_resume, workload_scale and workload_delete act on any workload the caller's Kubernetes RBAC permits, including ones created outside this server; workload_list with filter=all lists them."
        }
    };
    let mut refused = vec![
        "host namespaces and paths",
        "privileged containers and added capabilities",
        "service accounts and their tokens",
        "nodeName",
    ];
    if !lists.volume_sources.contains("secret") && !lists.env_sources.contains("secretKeyRef") {
        refused.push("Secrets (volumes and env)");
    }
    if !lists.pod.contains("tolerations") {
        refused.push("tolerations");
    }
    refused.push(match lists.pod.contains("priorityClassName") {
        true => "scheduler and runtime class fields",
        false => "priority, scheduler and runtime class fields",
    });
    let classes: Vec<&str> = cfg.storage_classes.iter().map(String::as_str).collect();
    let storage = match classes.is_empty() {
        true => {
            "A volume claim takes the cluster's default storage class; storageClassName is refused."
                .to_string()
        }
        false => format!(
            "A volume claim may set storageClassName to one of {}; without it the claim takes the cluster's default class.",
            classes.join(", ")
        ),
    };
    let results = match &cfg.results {
        Some(collector) => format!(
            "To get files out of a Job, plan and submit it with results naming the directory it writes them to, then call workload_results once it has finished, passed or failed: it lists the files and returns the ones asked for, and the client library's results() downloads them all. One pod's files may total {} bytes; the server keeps them until the Job is deleted.",
            collector.max_bytes
        ),
        None => "This server collects no files from a workload; what it prints to its log is what comes back.".to_string(),
    };
    let tunnel_note = match cfg.expose_mode {
        crate::tunnel::ExposeMode::Plaintext => String::new(),
        crate::tunnel::ExposeMode::Tunnel | crate::tunnel::ExposeMode::Ghostunnel => {
            " Exposed workloads are served exclusively over a SPIRE mTLS tunnel (no plaintext ClusterIP): reach http://<service.host>:<port> via the HTTP CONNECT proxy in $CRUCIBLE_KUEUE_TUNNEL_PROXY (e.g. `curl --proxy \"$CRUCIBLE_KUEUE_TUNNEL_PROXY\" http://<host>:<port>/...`).".to_string()
        }
    };
    let environments_note = if cfg!(feature = "environments") {
        " To run against a platform this cluster does not run (its own CRDs and controllers, such as a given KServe release), environment_create makes a disposable vcluster whose pods queue here; wait for environment_status to answer ready, install the platform with environment_apply, pass environment to the workload tools, and environment_delete it when done."
    } else {
        ""
    };
    let mut domains: Vec<&str> = vec![cfg.labels.domain.as_str()];
    domains.extend(lists.reserved_domains.iter().map(String::as_str));
    format!(
        "Submit and watch Kueue workloads ({}) in a namespace: a run's token acts in its own, a person names one they may use. \
Flow: whoami (the namespaces you can use and their queues) -> queues_list -> hardware_describe/queue_describe -> workload_plan -> workload_submit -> workload_status with until=admitted|running|ready|finished, which waits on the server up to 50s per call (or, for a batch workload, tasks/get when the client speaks the tasks extension) -> workload_logs. \
Every tool answers JSON text with a status: ok; refused (the request is not allowed or not valid: fix it, do not retry it as is); rejected (the API server or an admission webhook refused it); not_found; error (the server could not complete it); failed (a finished task whose workload failed). Anything but ok comes back with isError and a retryable flag: retry a retryable call a few times with a pause, change a non-retryable one. \
workload_status answers a summary by default with next_action, the pods with problems and their exit messages; detail=full adds every Workload's conditions and every pod. Logs come within a 16 KiB budget, failed pods first; narrow them with grep and since_seconds. \
{results}{tunnel_note} \
{lifetime} {control} \
Manifests are allowlisted (profile {}): {}, and labels or annotations reserved for {} are refused. {storage} \
Kueue chooses the node; pin hardware with a nodeSelector only when hardware_describe shows the flavor spans several GPU products.{environments_note}",
        names.join(", "),
        cfg.profile.name,
        refused.join(", "),
        domains.join(", "),
    )
}

impl ServerHandler for KueueMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tasks()
                .enable_resources()
                .enable_skills()
                .build(),
        )
        .with_instructions(instructions(&self.config, &self.kinds))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let start = Instant::now();
        let tool = request.name.to_string();
        let caller_kind = match request_parts(&context)
            .ok()
            .and_then(|p| p.extensions.get::<Identity>())
            .map(|id| id.owner)
        {
            Some(crate::caller::OwnerKind::Person) => "person",
            Some(crate::caller::OwnerKind::Run) => "run",
            None => "unknown",
        };
        let res = self
            .tool_router
            .call(ToolCallContext::new(self, request, context))
            .await;
        if let Some(m) = &self.metrics {
            let (outcome, refusal_reason) = match &res {
                Ok(CallToolResponse::Complete(r)) => tool_result_outcome(r),
                Ok(_) => ("ok", None),
                Err(_) => ("error", None),
            };
            m.record_tool_call(&tool, outcome, caller_kind, start.elapsed().as_secs_f64());
            if let Some(reason) = refusal_reason {
                m.record_refusal(&tool, reason);
            }
        }
        res
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tool_router.list_all()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router.get(name).cloned()
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        Ok(self.skill.list_skills())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        self.skill.get_skill(&request)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(self.skill.list_resources())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        self.skill.read_resource(&request)
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        let t = parse_task(&request.task_id)?;
        let c = self.task_caller(&ctx, &t).await?;
        let (t, _) = self.task_object(&c, &request.task_id).await?;
        let omitted = omitted_parts(
            self.namespaces.reviewer(),
            request_parts(&ctx)
                .ok()
                .and_then(|p| p.extensions.get::<Principal>()),
            c.namespace.as_str(),
        )
        .await;
        let detailed = self
            .detailed_task(&c, &t, &omitted)
            .await
            .map_err(internal)?;
        Ok(GetTaskResult::new(detailed))
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let t = parse_task(&request.task_id)?;
        let c = self.task_caller(&ctx, &t).await?;
        let (t, _) = self.task_object(&c, &request.task_id).await?;
        let r = WorkloadRef {
            namespace: t.namespace.clone(),
            environment: None,
            kind: t.kind,
            name: t.name.clone(),
        };
        self.owned_object(&c, t.kind, &t.name)
            .await
            .map_err(refused)?;
        let current = self.detailed_task(&c, &t, &[]).await.map_err(internal)?;
        if current.status().is_terminal() {
            return Ok(());
        }
        self.set_active(&c, &r, false).await.map_err(internal)?;
        self.annotate(
            &c,
            t.kind,
            &t.name,
            &self.config.labels.task_cancelled,
            "true",
        )
        .await
        .map_err(internal)?;
        tracing::info!(task = %request.task_id, namespace = %c.namespace, "task cancelled");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::access::KueueRules;
    use crate::server::*;

    #[test]
    fn a_full_pod_list_names_each_pods_role_and_the_digests_it_runs() {
        let pod: Pod = serde_json::from_value(json!({
            "metadata": {"name": "llm-kserve-prefill-x", "labels": {"app.kubernetes.io/component": "llminferenceservice-workload-prefill"}},
            "spec": {"nodeName": "gpu-1", "containers": []},
            "status": {"phase": "Running", "containerStatuses": [{
                "name": "main", "image": "registry.example/vllm:3.6", "imageID": "registry.example/vllm@sha256:ab",
                "ready": true, "restartCount": 0
            }]}
        }))
        .unwrap();
        let line =
            serde_json::to_value(pod_summary(WorkloadKind::LLMInferenceService, &pod)).unwrap();
        assert_eq!(line["role"], "prefill");
        assert_eq!(
            line["images"],
            json!([{"container": "main", "image": "registry.example/vllm:3.6", "image_id": "registry.example/vllm@sha256:ab"}])
        );
    }
    use crucible_mcp_auth::access::{AccessRules, Call};
    use crucible_mcp_auth::principal::{Callers, Principal};

    #[test]
    fn the_server_stamps_the_plan_hash_and_a_runs_actor() {
        let object = || -> DynamicObject {
            serde_json::from_value(json!({
                "apiVersion": "batch/v1", "kind": "Job",
                "metadata": {"name": "j", "annotations": {"keep": "x"}},
            }))
            .unwrap()
        };
        let labels = Labels::new("crucible.dev");
        let mut run = object();
        stamp(
            &mut run,
            &labels,
            "h1",
            Some("spiffe://example.crucible/s1"),
        );
        assert_eq!(
            run.metadata.annotations.unwrap(),
            BTreeMap::from([
                ("keep".to_string(), "x".to_string()),
                ("crucible.dev/plan-hash".to_string(), "h1".to_string()),
                (
                    "crucible.dev/actor".to_string(),
                    "spiffe://example.crucible/s1".to_string()
                ),
            ])
        );
        let mut person = object();
        stamp(&mut person, &labels, "h1", None);
        assert!(
            !person
                .metadata
                .annotations
                .unwrap()
                .contains_key("crucible.dev/actor")
        );
    }

    /// Allows a check when its resource and verb are granted, in any namespace.
    struct Grants(&'static [(&'static str, &'static str)]);

    impl AccessReview for Grants {
        fn review<'a>(
            &'a self,
            _: &'a Principal,
            check: &'a crucible_mcp_auth::access::AccessCheck,
        ) -> crucible_mcp_auth::access::ReviewFuture<'a> {
            let allowed = self
                .0
                .contains(&(check.resource.as_str(), check.verb.as_str()));
            Box::pin(async move { Ok(allowed) })
        }
    }

    /// Refuses every check without deciding it.
    struct Down;

    impl AccessReview for Down {
        fn review<'a>(
            &'a self,
            _: &'a Principal,
            _: &'a crucible_mcp_auth::access::AccessCheck,
        ) -> crucible_mcp_auth::access::ReviewFuture<'a> {
            Box::pin(async {
                Err(crucible_mcp_auth::access::ReviewError::Unavailable(
                    "the API server did not answer".into(),
                ))
            })
        }
    }

    fn person(kube_user: Option<&str>) -> Principal {
        let mut claims = serde_json::Map::new();
        if let Some(user) = kube_user {
            claims.insert(USER_CLAIM.into(), json!(user));
        }
        Principal {
            subject: "alice".into(),
            actor_chain: Vec::new(),
            client_id: None,
            namespace: Some("team-a".into()),
            scopes: ["kueue.read".to_string()].into(),
            claims,
            callers: Callers::People,
        }
    }

    #[tokio::test]
    async fn a_status_part_is_shown_only_when_the_caller_may_get_and_list_it() {
        let alice = person(Some("alice"));
        let jobs_only = Grants(&[("jobs", "get")]);
        let omitted = omitted_parts(Some(&jobs_only), Some(&alice), "team-a").await;
        assert_eq!(
            omitted.iter().map(|o| o.part).collect::<Vec<_>>(),
            StatusPart::ALL
        );
        assert_eq!(
            omitted[1].reason,
            "you may not get and list pods in namespace team-a"
        );
        assert_eq!(
            omitted[0].reason,
            "you may not get and list workloads.kueue.x-k8s.io in namespace team-a"
        );

        let get_only = Grants(&[("pods", "get"), ("events", "get"), ("events", "list")]);
        let omitted = omitted_parts(Some(&get_only), Some(&alice), "team-a").await;
        assert_eq!(
            omitted.iter().map(|o| o.part).collect::<Vec<_>>(),
            [StatusPart::Workloads, StatusPart::Pods],
            "get without list is not enough"
        );

        let all = Grants(&[
            ("workloads", "get"),
            ("workloads", "list"),
            ("pods", "get"),
            ("pods", "list"),
            ("events", "get"),
            ("events", "list"),
        ]);
        assert!(
            omitted_parts(Some(&all), Some(&alice), "team-a")
                .await
                .is_empty()
        );

        let down = omitted_parts(Some(&Down), Some(&alice), "team-a").await;
        assert_eq!(down.len(), 3);
        assert!(
            down[1]
                .reason
                .starts_with("your access to pods could not be checked"),
            "{down:?}"
        );
    }

    #[tokio::test]
    async fn a_caller_without_a_kubernetes_user_reads_every_part() {
        let nobody = Grants(&[]);
        let run = person(None);
        assert!(
            omitted_parts(Some(&nobody), Some(&run), "team-a")
                .await
                .is_empty()
        );
        assert!(
            omitted_parts(None, Some(&person(Some("alice"))), "team-a")
                .await
                .is_empty()
        );
        assert!(
            omitted_parts(Some(&nobody), None, "team-a")
                .await
                .is_empty()
        );
    }

    #[test]
    fn withholding_removes_every_key_a_part_fills_and_says_why() {
        let full = || {
            json!({
                "kind": "Job", "name": "train", "object_status": {"active": 1},
                "phase": "admitted", "reason": "Admitted", "message": "m",
                "workload_counts": {"admitted": 1}, "next_action": "wait", "readiness": {},
                "queue_position": [], "admitted_to": {}, "fit": {}, "workloads": [],
                "workloads_total": 1, "pods": {"total": 1}, "problem_pods": [],
                "problem_pods_total": 9, "pod_list": [], "events": [],
            })
        };
        let mut nothing_hidden = full();
        withhold(&mut nothing_hidden, &[]);
        assert_eq!(nothing_hidden, full());

        let mut body = full();
        let omitted: Vec<Omitted> = StatusPart::ALL
            .into_iter()
            .map(|part| Omitted {
                part,
                reason: "no".into(),
            })
            .collect();
        withhold(&mut body, &omitted);
        let keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["kind", "name", "object_status", "omitted"]);
        assert_eq!(body["omitted"][1], json!({"part": "pods", "reason": "no"}));
    }

    /// A reply's `isError` and its JSON text.
    fn body(r: &CallToolResult) -> (bool, Value) {
        let text = r.content[0].as_text().unwrap().text.clone();
        (
            r.is_error.unwrap_or(false),
            serde_json::from_str(&text).unwrap(),
        )
    }

    #[test]
    fn replies_carry_a_status_tag_and_every_failure_is_a_tool_error() {
        let (is_error, ok) = body(&reply(Ok(json!({"x": 1}))));
        assert!(!is_error);
        assert_eq!(ok["status"], "ok");
        assert!(ok.get("retryable").is_none());
        let (is_error, refused) = body(&reply(Err(ToolError::HashMismatch {
            got: "a".into(),
            want: "b".into(),
        })));
        assert!(is_error);
        assert_eq!(refused["status"], "refused");
        assert_eq!(refused["retryable"], false);
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("re-run workload_plan")
        );
        let (is_error, missing) = body(&reply(Err(ToolError::NotFound {
            kind: "LocalQueue",
            name: "q".into(),
            namespace: "n".into(),
        })));
        assert!(is_error);
        assert_eq!(missing["status"], "not_found");
        assert_eq!(missing["error"], "LocalQueue q not found in namespace n");
    }

    fn rejected(code: u16, message: &str) -> ToolError {
        ToolError::Rejected {
            kind: "StatefulSet",
            code,
            message: message.into(),
        }
    }

    fn kube(code: u16) -> ToolError {
        ToolError::Kube(KubeError::api(
            "get",
            "Job j",
            kube::Error::Api(
                kube::core::Status::failure("m", "r")
                    .with_code(code)
                    .boxed(),
            ),
        ))
    }

    fn server_in(served: &[&str]) -> KueueMcp {
        crate::install_tls_provider();
        let client =
            kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap()))
                .unwrap();
        let namespaces = Namespaces::new(
            client.clone(),
            KueueVersion::default(),
            served.iter().map(|n| n.to_string()).collect(),
            None,
        );
        KueueMcp::new(
            client,
            KueueVersion::default(),
            Arc::new(Config::default()),
            Arc::new(WorkloadKind::ALL.to_vec()),
            Arc::new(namespaces),
        )
    }

    fn parts_of(claims: Value) -> http::request::Parts {
        let (mut parts, _) = http::Request::new(()).into_parts();
        let Value::Object(m) = claims else {
            unreachable!()
        };
        parts.extensions.insert(
            Principal::from_claims(m, crucible_mcp_auth::principal::Callers::People).unwrap(),
        );
        parts
    }

    const SA_403: &str = "localqueues.kueue.x-k8s.io is forbidden: User \"system:serviceaccount:crucible-system:crucible-kueue-people\" cannot list resource \"localqueues\" in API group \"kueue.x-k8s.io\" in the namespace \"crucible-e2e\"";

    #[tokio::test]
    async fn the_servers_own_refusal_names_the_usable_namespaces_and_never_its_account() {
        let server = server_in(&["crucible-kueue-e2e"]);
        let parts = parts_of(json!({"sub": "w", "kube_user": "casey"}));
        let forbidden = ToolError::Kube(KubeError::api(
            "list",
            "LocalQueue list",
            kube::Error::Api(
                kube::core::Status::failure(SA_403, "Forbidden")
                    .with_code(403)
                    .boxed(),
            ),
        ));
        let (is_error, out) = body(&reply(
            server
                .explain(&parts, Some("crucible-e2e"), Err(forbidden))
                .await,
        ));
        assert!(is_error);
        assert_eq!(out["status"], "not_found", "{out}");
        assert_eq!(
            out["error"],
            "namespace crucible-e2e does not exist or this server is not installed there; namespaces you can use: crucible-kueue-e2e"
        );
        assert!(!out.to_string().contains("system:serviceaccount"), "{out}");

        let create = rejected(403, SA_403);
        let (_, out) = body(&reply(
            server
                .explain(&parts, Some("crucible-e2e"), Err(create))
                .await,
        ));
        assert_eq!(out["status"], "not_found", "{out}");
        assert!(!out.to_string().contains("system:serviceaccount"), "{out}");

        let webhook = rejected(
            403,
            "admission webhook \"vstatefulset.kb.io\" denied the request",
        );
        let (_, out) = body(&reply(
            server
                .explain(&parts, Some("crucible-kueue-e2e"), Err(webhook))
                .await,
        ));
        assert_eq!(
            out["status"], "rejected",
            "a webhook's refusal is the caller's to read: {out}"
        );
    }

    #[tokio::test]
    async fn a_missing_queue_outside_the_callers_namespaces_points_at_them() {
        let server = server_in(&["ml-a", "ml-b"]);
        let parts = parts_of(json!({"sub": "w", "kube_user": "casey"}));
        let missing = |namespace: &str| ToolError::NotFound {
            kind: "LocalQueue",
            name: "gpu".into(),
            namespace: namespace.into(),
        };
        let (_, outside) = body(&reply(
            server
                .explain(&parts, Some("ml-c"), Err(missing("ml-c")))
                .await,
        ));
        assert_eq!(
            outside["error"],
            "namespace ml-c does not exist or this server is not installed there; namespaces you can use: ml-a, ml-b"
        );
        let (_, inside) = body(&reply(
            server
                .explain(&parts, Some("ml-a"), Err(missing("ml-a")))
                .await,
        ));
        assert_eq!(
            inside["error"],
            "LocalQueue gpu not found in namespace ml-a"
        );
    }

    #[tokio::test]
    async fn a_token_without_a_namespace_is_told_which_it_can_name() {
        let server = server_in(&["ml-a", "ml-b"]);
        let parts = parts_of(json!({"sub": "w", "kube_user": "casey"}));
        let (_, out) = body(&reply(
            server
                .explain(
                    &parts,
                    None,
                    Err(ToolError::Refused(Refusal::NamespaceRequired)),
                )
                .await,
        ));
        assert_eq!(out["status"], "refused");
        assert_eq!(
            out["error"],
            "name a namespace: this token has no default one; namespaces you can use: ml-a, ml-b"
        );
    }

    #[test]
    fn webhook_rejections_and_server_errors_are_retryable() {
        let webhook = rejected(
            403,
            "admission webhook \"vstatefulset.kb.io\" denied the request: spec.replicas: Forbidden",
        );
        let (_, b) = body(&reply(Err(webhook)));
        assert_eq!(
            (b["status"].as_str(), b["retryable"].as_bool()),
            (Some("rejected"), Some(true))
        );
        assert!(rejected(409, "the object has been modified").retryable());
        assert!(!rejected(422, "spec.template: Invalid value").retryable());
        let (_, b) = body(&reply(Err(kube(503))));
        assert_eq!(
            (b["status"].as_str(), b["retryable"].as_bool()),
            (Some("error"), Some(true))
        );
        assert!(!kube(403).retryable());
        assert_eq!(kube(404).status(), "not_found");
        assert!(!ToolError::NoCaller.retryable());
    }

    #[test]
    fn a_missing_job_or_rayjob_points_at_its_ttl() {
        let missing = |kind| ToolError::NotFound {
            kind,
            name: "train".into(),
            namespace: "team-a".into(),
        };
        for kind in ["Job", "RayJob", "JobSet", "PyTorchJob"] {
            let msg = missing(kind).to_string();
            assert!(
                msg.contains("is deleted ttlSecondsAfterFinished after it finishes"),
                "{msg}"
            );
        }
        assert_eq!(
            missing("Deployment").to_string(),
            "Deployment train not found in namespace team-a"
        );
    }

    #[test]
    fn an_event_reads_as_one_line() {
        let e = EventLine {
            time: "2026-10-23T10:00:00Z".into(),
            object: "Pod/train-0".into(),
            type_: Some("Warning".into()),
            reason: Some("BackOff".into()),
            message: Some("Back-off restarting failed container\n".into()),
            count: Some(4),
        };
        assert_eq!(
            e.line(),
            "2026-10-23T10:00:00Z Pod/train-0 Warning BackOff: Back-off restarting failed container (x4)"
        );
    }

    fn obj(uid: &str, replicas: Option<i64>) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "d", "uid": uid},
            "spec": replicas.map_or(json!({}), |n| json!({"replicas": n})),
        }))
        .unwrap()
    }

    fn pod(uid: &str) -> Pod {
        serde_json::from_value(json!({"metadata": {"name": uid, "uid": uid}})).unwrap()
    }

    fn workload(name: &str, owner: &str) -> Workload {
        serde_json::from_value(json!({
            "metadata": {"name": name, "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": owner, "uid": owner}]}
        }))
        .unwrap()
    }

    #[test]
    fn workloads_owned_by_the_object_or_its_pods_belong_to_it() {
        let all = vec![
            workload("direct", "obj-uid"),
            workload("pod-a", "pod-a"),
            workload("pod-b", "pod-b"),
            workload("other", "someone-else"),
        ];
        let owners = owner_uids(&obj("obj-uid", None), &[pod("pod-a"), pod("pod-b")]);
        let names: Vec<&str> = owned_by(&all, &owners)
            .iter()
            .map(|w| w.metadata.name.as_str())
            .collect();
        assert_eq!(names, vec!["direct", "pod-a", "pod-b"]);
    }

    #[test]
    fn replicas_default_to_one_like_the_apps_api() {
        assert_eq!(replicas_of(&obj("u", None)), 1);
        assert_eq!(replicas_of(&obj("u", Some(0))), 0);
        assert_eq!(replicas_of(&obj("u", Some(4))), 4);
    }

    #[tokio::test]
    async fn a_request_without_an_authenticated_caller_is_refused() {
        let (parts, _) = http::Request::new(()).into_parts();
        let refused = server_in(&["team-a"]).served_caller(&parts, None).await;
        assert!(matches!(refused, Err(ToolError::NoCaller)));
    }

    #[test]
    fn every_tool_has_a_scope_and_the_shipped_policy_injects_nothing_into_schemas() {
        let policy = crucible_mcp_auth::policy::ToolPolicy::from_toml(include_str!(
            "../deploy/kueue-policy.toml"
        ))
        .unwrap();
        for tool in KueueMcp::router().list_all() {
            let args = sample_args(&tool.name);
            let call = Call::Tool {
                name: &tool.name,
                args: &args,
            };
            assert_eq!(
                KueueRules::default().scopes(&call).map(<[_]>::len),
                Ok(1),
                "{} needs exactly one kueue scope",
                tool.name
            );
            let mut schema = (*tool.input_schema).clone();
            policy.hide_injected(&tool.name, &mut schema);
            assert_eq!(
                schema, *tool.input_schema,
                "{}: its injected paths sit inside free-form fields",
                tool.name
            );
        }
    }

    fn sample_args(tool: &str) -> serde_json::Map<String, Value> {
        let job = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "j"}});
        let args = match tool {
            "whoami" | "queues_list" | "workload_list" => json!({"namespace": "team-b"}),
            "queue_describe" | "hardware_describe" => {
                json!({"namespace": "team-b", "queue": "gpu"})
            }
            "workload_plan" => json!({"namespace": "team-b", "queue": "gpu", "manifest": job}),
            "workload_submit" => {
                json!({"namespace": "team-b", "queue": "gpu", "manifest": job, "plan_hash": "h"})
            }
            "workload_scale" => {
                json!({"namespace": "team-b", "kind": "Deployment", "name": "d", "replicas": 2})
            }
            _ => json!({"namespace": "team-b", "kind": "Job", "name": "j"}),
        };
        match args {
            Value::Object(m) => m,
            _ => unreachable!(),
        }
    }

    #[test]
    fn every_persons_call_but_whoami_is_checked_in_the_named_namespace() {
        let person = match json!({"sub": "p", "kube_user": "alice", "scope": "kueue.read kueue.submit"})
        {
            Value::Object(m) => Principal::from_claims(m, Callers::People).unwrap(),
            _ => unreachable!(),
        };
        for tool in KueueMcp::router().list_all() {
            let args = sample_args(&tool.name);
            let call = Call::Tool {
                name: &tool.name,
                args: &args,
            };
            let checks = KueueRules::default().checks(&call, &person).unwrap();
            if tool.name == "whoami" {
                assert!(checks.is_empty());
                continue;
            }
            assert!(
                !checks.is_empty(),
                "{} is not checked for people",
                tool.name
            );
            assert!(
                checks.iter().all(|c| c.namespace == "team-b"),
                "{}: {checks:?}",
                tool.name
            );
        }
    }

    #[test]
    fn environments_are_served_only_by_a_build_with_the_feature() {
        let served = cfg!(feature = "environments");
        let tools = KueueMcp::router().list_all();
        assert_eq!(
            tools.iter().any(|t| t.name.starts_with("environment_")),
            served
        );
        for tool in tools.iter().filter(|t| t.name.starts_with("workload_")) {
            let takes = tool
                .input_schema
                .get("properties")
                .is_some_and(|p| p.get("environment").is_some());
            let acts_on_one_workload = tool.name != "workload_list";
            assert_eq!(takes, served && acts_on_one_workload, "{}", tool.name);
        }
    }

    #[test]
    fn every_tool_is_annotated_for_what_it_changes() {
        let read_only = [
            "whoami",
            "queues_list",
            "queue_describe",
            "hardware_describe",
            "workload_status",
            "workload_list",
            "workload_logs",
            "workload_results",
            "workload_plan",
            "environment_status",
        ];
        let destructive = [
            "workload_delete",
            "workload_stop",
            "workload_scale",
            "environment_apply",
            "environment_delete",
        ];
        let idempotent = [
            "environment_create",
            "environment_apply",
            "environment_delete",
            "workload_submit",
            "workload_stop",
            "workload_resume",
            "workload_delete",
        ];
        let tools = KueueMcp::router().list_all();
        assert_eq!(
            tools.len(),
            if cfg!(feature = "environments") {
                18
            } else {
                14
            }
        );
        for tool in tools {
            let name = tool.name.as_ref();
            let a = tool
                .annotations
                .clone()
                .unwrap_or_else(|| panic!("{name} has no annotations"));
            assert!(
                a.title.as_deref().is_some_and(|t| !t.is_empty()),
                "{name} has no title"
            );
            assert_eq!(a.open_world_hint, Some(false), "{name}");
            assert_eq!(
                a.read_only_hint,
                Some(read_only.contains(&name)),
                "{name} readOnlyHint"
            );
            if read_only.contains(&name) {
                continue;
            }
            assert_eq!(
                a.destructive_hint,
                Some(destructive.contains(&name)),
                "{name} destructiveHint"
            );
            assert_eq!(
                a.idempotent_hint.unwrap_or(false),
                idempotent.contains(&name),
                "{name} idempotentHint"
            );
        }
    }

    fn property(tool: &str, field: &str) -> Value {
        let tool = KueueMcp::router()
            .list_all()
            .into_iter()
            .find(|t| t.name == tool)
            .unwrap();
        Value::Object((*tool.input_schema).clone())["properties"][field].clone()
    }

    #[test]
    fn bounded_arguments_advertise_their_bounds() {
        let bounds = |tool, field| {
            let p = property(tool, field);
            (p["minimum"].as_i64(), p["maximum"].as_i64())
        };
        assert_eq!(bounds("workload_logs", "tail_lines"), (Some(1), Some(2000)));
        assert_eq!(
            bounds("workload_logs", "max_bytes"),
            (Some(1024), Some(1_048_576))
        );
        assert_eq!(
            bounds("workload_logs", "follow_seconds"),
            (Some(1), Some(50))
        );
        assert_eq!(bounds("workload_results", "max_bytes"), (Some(1), None));
        assert_eq!(bounds("workload_scale", "replicas"), (Some(0), Some(1000)));
        assert_eq!(
            bounds("workload_status", "timeout_seconds"),
            (Some(1), Some(50))
        );
    }

    #[test]
    fn every_argument_is_described() {
        for tool in KueueMcp::router().list_all() {
            let schema = Value::Object((*tool.input_schema).clone());
            let Some(props) = schema["properties"].as_object() else {
                continue;
            };
            for (field, p) in props {
                let described = p["description"].as_str().is_some_and(|d| !d.is_empty())
                    || p["$ref"].is_string()
                    || p["allOf"].is_array()
                    || p["anyOf"].is_array();
                assert!(described, "{}.{field} has no description: {p}", tool.name);
            }
        }
    }

    #[test]
    fn the_manifest_is_advertised_as_an_object() {
        for tool in ["workload_plan", "workload_submit"] {
            assert_eq!(property(tool, "manifest")["type"], "object", "{tool}");
        }
    }

    #[test]
    fn the_plan_names_every_submittable_kind() {
        let doc = property("workload_plan", "manifest")["description"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for kind in WorkloadKind::ALL {
            assert!(
                doc.contains(&format!("{} {}", kind.api_version(), kind.kind())),
                "{doc}"
            );
        }
        let queue = property("workload_plan", "queue")["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!queue.contains("this run's namespace"), "{queue}");
    }

    #[test]
    fn the_instructions_cover_status_retries_lifetimes_and_refused_fields() {
        let crucible = instructions(&Config::default(), &WorkloadKind::ALL);
        for want in [
            "until=admitted|running|ready|finished",
            "refused",
            "rejected",
            "retryable",
            "runs at most 24h",
            "deleted 1h after it finishes",
            "finished_retention_seconds",
            "Secrets",
            "privileged",
            "tolerations",
            "priority, scheduler",
            "only on workloads this server created",
            "profile strict",
            "crucible.dev, kueue.x-k8s.io",
            "PyTorchJob",
            "storageClassName is refused",
            "collects no files",
        ] {
            assert!(
                crucible.contains(want),
                "instructions lack {want:?}: {crucible}"
            );
        }
        let collecting = Config {
            results: Some(crate::collector::Collector::for_test(
                "quay.io/example/crucible-kueue:1",
                4096,
            )),
            ..Config::default()
        };
        let collecting = instructions(&collecting, &WorkloadKind::ALL);
        for want in ["workload_results", "may total 4096 bytes"] {
            assert!(
                collecting.contains(want),
                "instructions lack {want:?}: {collecting}"
            );
        }
        assert!(!collecting.contains("collects no files"));
    }

    #[test]
    fn a_tenant_deployments_instructions_follow_its_config() {
        let cfg = Config {
            labels: Labels::new("kueue-mcp.example.com"),
            ownership: Ownership::Rbac,
            profile: crate::profile::Profile::tenant(),
            storage_classes: ["gpu-local", "shared"].map(String::from).into(),
            lifetimes: crate::config::Lifetimes {
                active_deadline_seconds: None,
                ttl_seconds_after_finished: Some(600),
                suspend: true,
            },
            ..Config::default()
        };
        let text = instructions(&cfg, &[WorkloadKind::Job, WorkloadKind::Deployment]);
        assert!(text.contains("(Job, Deployment)"), "{text}");
        assert!(
            text.contains("runs until it ends and is deleted 10m after"),
            "{text}"
        );
        assert!(
            text.contains("any workload the caller's Kubernetes RBAC permits"),
            "{text}"
        );
        assert!(text.contains("profile tenant"), "{text}");
        assert!(
            text.contains("may set storageClassName to one of gpu-local, shared;"),
            "{text}"
        );
        assert!(
            text.contains("reserved for kueue-mcp.example.com are refused"),
            "{text}"
        );
        for absent in ["Secrets", "tolerations", "priority,", "crucible.dev"] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
        let none = instructions(
            &Config {
                lifetimes: crate::config::Lifetimes {
                    active_deadline_seconds: None,
                    ttl_seconds_after_finished: None,
                    suspend: true,
                },
                ..Config::default()
            },
            &[WorkloadKind::Job],
        );
        assert!(
            none.contains("keeps its own activeDeadlineSeconds"),
            "{none}"
        );
    }

    #[test]
    fn list_filters_select_this_run_this_server_or_everything_queued() {
        let l = Labels::new("crucible.dev");
        let r1 = Caller {
            owner: crate::caller::OwnerKind::Run,
            run_id: crate::caller::RunId::parse("r1").unwrap(),
            namespace: Namespace::parse("team-a").unwrap(),
            launched_by: crate::caller::Launcher::parse("alice").unwrap(),
            kube_user: "alice".into(),
            pull_secrets: Vec::new(),
            served: crate::caller::Served::for_test(),
            guest: None,
        };
        assert_eq!(
            list_selector(ListFilter::Mine, &l, &r1),
            "crucible.dev/managed-by=crucible-kueue,crucible.dev/run-id=r1,crucible.dev/owner-kind=run"
        );
        assert_eq!(
            list_selector(ListFilter::Managed, &l, &r1),
            "crucible.dev/managed-by=crucible-kueue"
        );
        assert_eq!(
            list_selector(ListFilter::All, &l, &r1),
            "kueue.x-k8s.io/queue-name"
        );
        let other = Labels::new("crucible.dev")
            .managed_as(crate::caller::Manager::parse("team-b-kueue").unwrap());
        assert_eq!(
            list_selector(ListFilter::Managed, &other, &r1),
            "crucible.dev/managed-by=team-b-kueue"
        );
        let theirs: DynamicObject = serde_json::from_value(json!({"apiVersion": "batch/v1",
            "kind": "Job", "metadata": {"name": "j", "labels": {
                "crucible.dev/managed-by": "crucible-kueue", "crucible.dev/run-id": "r1",
                "crucible.dev/owner-kind": "run"}}}))
        .unwrap();
        assert!(created_by(&r1, &theirs, &l));
        assert!(
            !created_by(&r1, &theirs, &other),
            "another manager's object is not this server's"
        );
    }

    #[test]
    fn only_rbac_ownership_lets_a_caller_control_what_it_did_not_create() {
        let caller = Caller {
            owner: crate::caller::OwnerKind::Run,
            run_id: crate::caller::RunId::parse("r1").unwrap(),
            namespace: Namespace::parse("team-a").unwrap(),
            launched_by: crate::caller::Launcher::parse("alice").unwrap(),
            kube_user: "alice".into(),
            pull_secrets: Vec::new(),
            served: crate::caller::Served::for_test(),
            guest: None,
        };
        let with = |labels: Value| -> DynamicObject {
            serde_json::from_value(json!({"apiVersion": "batch/v1", "kind": "Job",
                "metadata": {"name": "j", "labels": labels}}))
            .unwrap()
        };
        let mine = with(json!({"crucible.dev/managed-by": "crucible-kueue",
            "crucible.dev/run-id": "r1", "crucible.dev/owner-kind": "run"}));
        let other_run = with(json!({"crucible.dev/managed-by": "crucible-kueue",
            "crucible.dev/run-id": "r2", "crucible.dev/owner-kind": "run"}));
        let person_named_r1 = with(json!({"crucible.dev/managed-by": "crucible-kueue",
            "crucible.dev/run-id": "r1", "crucible.dev/owner-kind": "person"}));
        let kubectl = with(json!({}));
        let managed = Config::default();
        assert!(controls(&caller, &mine, &managed));
        assert!(!controls(&caller, &other_run, &managed));
        assert!(
            !controls(&caller, &person_named_r1, &managed),
            "a person whose subject reads r1 owns nothing of run r1"
        );
        assert!(!controls(&caller, &kubectl, &managed));
        let rbac = Config {
            ownership: Ownership::Rbac,
            ..Config::default()
        };
        assert!(controls(&caller, &kubectl, &rbac));
        assert!(controls(&caller, &other_run, &rbac));
        let elsewhere = Config {
            labels: Labels::new("kueue-mcp.example.com"),
            ..Config::default()
        };
        assert!(
            !controls(&caller, &mine, &elsewhere),
            "labels follow the domain"
        );
    }

    #[test]
    fn every_tool_is_listed() {
        let names: Vec<String> = KueueMcp::router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for want in [
            "whoami",
            "queues_list",
            "queue_describe",
            "hardware_describe",
            "workload_plan",
            "workload_submit",
            "workload_status",
            "workload_list",
            "workload_logs",
            "workload_results",
            "workload_stop",
            "workload_resume",
            "workload_scale",
            "workload_delete",
        ] {
            assert!(
                names.iter().any(|n| n == want),
                "missing {want} in {names:?}"
            );
        }
    }

    async fn paged(log: &[u8], page: usize) -> Vec<LogPage> {
        let mut pages = Vec::new();
        let mut offset = 0;
        loop {
            let read = futures_util::io::Cursor::new(log.to_vec());
            let got = read_log_page(
                read,
                PageRequest {
                    offset,
                    page,
                    limit_bytes: 0,
                },
            )
            .await
            .unwrap();
            offset = got.next_offset;
            let done = got.size.is_some();
            pages.push(got);
            if done {
                return pages;
            }
        }
    }

    #[tokio::test]
    async fn following_next_offset_from_zero_reads_a_whole_log_larger_than_one_read() {
        let log: String = (0..4000).map(|i| format!("line {i} é\n")).collect();
        let pages = paged(log.as_bytes(), 1024).await;
        assert!(pages.len() > 40);
        assert!(pages.iter().all(|p| p.log.len() <= 1024));
        assert_eq!(
            pages.iter().map(|p| p.log.as_str()).collect::<String>(),
            log
        );
        assert_eq!(pages.last().unwrap().size, Some(log.len()));
        assert!(pages[..pages.len() - 1].iter().all(|p| p.size.is_none()));
    }

    #[tokio::test]
    async fn a_page_ends_before_a_character_it_would_split() {
        let log = "é".repeat(1000);
        let pages = paged(log.as_bytes(), 1025).await;
        assert_eq!(pages[0].next_offset, 1024);
        assert_eq!(pages[0].log, "é".repeat(512));
        assert_eq!(
            pages.iter().map(|p| p.log.as_str()).collect::<String>(),
            log
        );
    }

    #[tokio::test]
    async fn an_offset_past_the_end_answers_an_empty_last_page_with_the_size() {
        let read = futures_util::io::Cursor::new(b"short log\n".to_vec());
        let got = read_log_page(
            read,
            PageRequest {
                offset: 4096,
                page: 1024,
                limit_bytes: 0,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            got,
            LogPage {
                log: String::new(),
                next_offset: 10,
                size: Some(10),
            }
        );
    }

    #[test]
    fn an_offset_needs_one_named_pod_and_a_log_whose_bytes_stay_put() {
        let args = |extra: Value| -> LogArgs {
            let mut v = json!({"kind": "Job", "name": "j", "pod": "j-0", "offset": 0});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(v).unwrap()
        };
        let refused = |extra: Value| match log_page_request(&args(extra)) {
            Err(ToolError::Offset { fix }) => fix,
            other => panic!("{other:?}"),
        };
        assert_eq!(refused(json!({"pod": null})), "name the pod to read");
        assert_eq!(refused(json!({"grep": "x"})), "drop grep");
        assert_eq!(refused(json!({"tail_lines": 5})), "drop tail_lines");
        assert!(refused(json!({"since_seconds": 5})).contains("since_time"));
        assert_eq!(refused(json!({"follow_seconds": 5})), "drop follow_seconds");
        assert!(refused(json!({"offset": MAX_PAGED_LOG_OFFSET + 1})).contains("64 MiB"));
        assert!(refused(json!({"offset": usize::MAX})).contains("64 MiB"));
        assert_eq!(
            log_page_request(&args(
                json!({"since_time": "2026-01-01T00:00:00Z", "max_bytes": 1 << 30})
            ))
            .unwrap(),
            Some(PageRequest {
                offset: 0,
                page: 1024 * 1024,
                limit_bytes: 1024 * 1024 + 1,
            })
        );
        assert_eq!(
            log_page_request(&args(json!({"offset": null}))).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn follow_log_returns_early_on_a_line_boundary_at_the_cap() {
        let data = b"line one\nline two\nline three\n".as_slice();
        let (full_tx, mut full_rx) = tokio::sync::watch::channel(false);
        let until = tokio::time::Instant::now() + Duration::from_secs(30);
        let got = read_log_bounded(data, "pod-a", until, 22, &full_tx, &mut full_rx).await;
        assert_eq!(got, "line one\nline two\n");
        assert!(*full_rx.borrow());

        let sibling = read_log_bounded(
            futures_util::io::Cursor::new(b"late\n"),
            "pod-b",
            until,
            22,
            &full_tx,
            &mut full_rx,
        )
        .await;
        assert_eq!(sibling, "");
    }

    #[test]
    fn instructions_describe_environments_only_when_the_feature_is_enabled() {
        let text = instructions(&Config::default(), &[WorkloadKind::Job]);
        assert_eq!(
            text.contains("environment_create"),
            cfg!(feature = "environments")
        );
    }

    /// A Kubernetes API that records each request and answers from `answer`.
    fn recording_cluster(
        seen: Arc<std::sync::Mutex<Vec<(String, String, Value)>>>,
        answer: fn(&str, &str) -> (u16, Value),
    ) -> kube::Client {
        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let seen = seen.clone();
            async move {
                let method = req.method().to_string();
                let path = req.uri().path().to_string();
                let body = axum::body::to_bytes(axum::body::Body::new(req.into_body()), 1 << 20)
                    .await
                    .unwrap();
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                seen.lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), body));
                let (code, reply) = answer(&method, &path);
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(
                            serde_json::to_vec(&reply).unwrap(),
                        ))
                        .unwrap(),
                )
            }
        });
        kube::Client::new(service, "default")
    }

    #[tokio::test]
    async fn an_env_secret_a_workload_in_an_environment_names_is_copied_into_the_guest() {
        fn host(_: &str, path: &str) -> (u16, Value) {
            match path {
                "/api/v1/namespaces/team-a/secrets/hf-token" => (
                    200,
                    json!({"apiVersion": "v1", "kind": "Secret",
                        "metadata": {"name": "hf-token", "namespace": "team-a", "labels": {"owner": "ops"}},
                        "type": "Opaque", "data": {"HF_TOKEN": "dG9rZW4="}}),
                ),
                other => panic!("host read {other}"),
            }
        }
        fn guest_without(method: &str, path: &str) -> (u16, Value) {
            match (method, path) {
                ("GET", "/api/v1/namespaces/default/secrets/hf-token") => (
                    404,
                    json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "NotFound", "code": 404, "message": "not found"}),
                ),
                ("POST", "/api/v1/namespaces/default/secrets") => (
                    201,
                    json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "hf-token"}}),
                ),
                other => panic!("guest {other:?}"),
            }
        }
        fn guest_with_foreign(method: &str, path: &str) -> (u16, Value) {
            match (method, path) {
                ("GET", "/api/v1/namespaces/default/secrets/hf-token") => (
                    200,
                    json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "hf-token", "resourceVersion": "4"}}),
                ),
                other => panic!("guest {other:?}"),
            }
        }
        let config = Config {
            profile: crate::profile::Profile::strict().with_env_secrets(&["hf-token".into()]),
            ..Config::default()
        };
        let manifest = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "serve"},
            "spec": {"template": {"spec": {"restartPolicy": "Never", "containers": [{"name": "main", "image": "i",
                "env": [{"name": "HF_TOKEN", "valueFrom": {"secretKeyRef": {"name": "hf-token", "key": "HF_TOKEN"}}}]}]}}}});
        let host_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let copy = |guest: fn(&str, &str) -> (u16, Value)| {
            let config = Arc::new(config.clone());
            let host_seen = host_seen.clone();
            let manifest = manifest.clone();
            async move {
                let host_client = recording_cluster(host_seen, host);
                let guest_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
                let mcp = KueueMcp::new(
                    host_client.clone(),
                    KueueVersion::V1beta1,
                    config.clone(),
                    Arc::new(vec![WorkloadKind::Job]),
                    Arc::new(Namespaces::new(
                        host_client,
                        KueueVersion::V1beta1,
                        Vec::new(),
                        None,
                    )),
                );
                let guest = crate::caller::Guest {
                    environment: "kserve".into(),
                    uid: "env-uid".into(),
                    client: recording_cluster(guest_seen.clone(), guest),
                    home: Namespace::parse("team-a").unwrap(),
                    backing: Namespace::parse("env-kserve").unwrap(),
                    queue: QueueName::parse("default").unwrap(),
                };
                let caller =
                    Caller::for_test().in_guest(guest, Namespace::parse("default").unwrap());
                let n = manifest::normalize(
                    manifest,
                    &caller,
                    &QueueName::parse("default").unwrap(),
                    &config,
                )
                .unwrap();
                let result = mcp.copy_env_secrets(&caller, &n, false).await;
                let seen = guest_seen.lock().unwrap().clone();
                (result, seen)
            }
        };

        let (result, seen) = copy(guest_without).await;
        result.unwrap();
        let created = &seen.last().unwrap().2;
        assert_eq!(created["data"], json!({"HF_TOKEN": "dG9rZW4="}));
        assert_eq!(created["type"], "Opaque");
        let labels = &config.labels;
        assert_eq!(
            created["metadata"]["labels"],
            json!({labels.managed_by.clone(): labels.manager.to_string()}),
            "the copy is the server's, not the source's labels"
        );

        let (result, seen) = copy(guest_with_foreign).await;
        assert!(
            matches!(result, Err(ToolError::EnvSecretTaken { .. })),
            "{result:?}"
        );
        assert_eq!(
            seen.len(),
            1,
            "a Secret the server did not make is left alone"
        );
    }

    #[tokio::test]
    async fn stopping_a_non_scalable_workload_in_an_environment_is_refused() {
        let client =
            kube::Client::try_from(kube::Config::new("https://guest.invalid".parse().unwrap()))
                .unwrap();
        let mcp = KueueMcp::new(
            client.clone(),
            KueueVersion::V1beta1,
            Arc::new(Config::default()),
            Arc::new(vec![WorkloadKind::Job]),
            Arc::new(Namespaces::new(
                client.clone(),
                KueueVersion::V1beta1,
                Vec::new(),
                None,
            )),
        );
        let guest = crate::caller::Guest {
            environment: "kserve".into(),
            uid: "env-uid".into(),
            client,
            home: Namespace::parse("team-a").unwrap(),
            backing: Namespace::parse("env-kserve").unwrap(),
            queue: QueueName::parse("default").unwrap(),
        };
        let caller = Caller::for_test().in_guest(guest, Namespace::parse("default").unwrap());
        let r = WorkloadRef {
            namespace: None,
            environment: Some("kserve".into()),
            kind: WorkloadKind::Job,
            name: "j".into(),
        };
        let err = mcp.set_active(&caller, &r, false).await.unwrap_err();
        assert!(
            matches!(err, ToolError::NotStoppable { kind: "Job" }),
            "{err:?}"
        );
    }
}
