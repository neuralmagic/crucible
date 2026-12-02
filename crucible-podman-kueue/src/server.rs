//! MCP tool surface exposing the same 14 tools and MCP tasks extension as `crucible-kueue`,
//! backed by [`Scheduler`] and remote SSH/Podman hosts.

use crate::acl::AclReviewer;
use crate::caller::{Caller, Identity, NameError, Namespace, QueueName, Refusal};
use crate::config::{Config, Ownership};
use crate::manifest::{self, ManifestError, ResourceDemand, WorkloadKind};
use crate::podman::{ContainerLogOpts, ExecOpts, RuntimeError};
use crate::results::{ExtractedResults, extract_tar_results, format_collected};
use crate::scheduler::{LivePodStatus, Scheduler, SchedulerError};
use crate::store::{StoreError, WorkloadPhase, WorkloadRecord, now_ms, workload_id};
use crucible_mcp_auth::principal::Principal;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, CancelTaskParams, ContentBlock, CreateTaskResult,
    DetailedTask, GetTaskParams, GetTaskResult, ServerCapabilities, ServerConfig, Task,
    TaskPayload, TaskStatus,
};
use rmcp::service::RequestContext;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, schemars, tool, tool_handler, tool_router,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAX_REPLICAS: i64 = 1000;
const MAX_WAIT_SECONDS: u64 = 50;
const WAIT_POLL: Duration = Duration::from_millis(500);
const DEFAULT_LOG_BUDGET: usize = 16 * 1024;
const MIN_LOG_BUDGET: usize = 1024;
const MAX_LOG_BYTES: usize = 1024 * 1024;
const DEFAULT_TAIL: i64 = 200;
const MAX_TAIL: i64 = 2000;
const MAX_PAGED_LOG_OFFSET: usize = 64 * 1024 * 1024;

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
    Store(#[from] StoreError),
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error("{kind} {name} not found in namespace {namespace}")]
    NotFound {
        kind: &'static str,
        name: String,
        namespace: String,
    },
    #[error("namespace {namespace} is not served; available namespaces: {usable:?}")]
    NotServed {
        namespace: String,
        usable: Vec<String>,
    },
    #[error("queue {queue:?} not found in namespace {namespace}")]
    QueueNotFound { queue: String, namespace: String },
    #[error("{kind} {name} was not created by this run ({run})")]
    NotOwned {
        kind: &'static str,
        name: String,
        run: String,
    },
    #[error("plan_hash {got} does not match manifest (expected {want}); re-run workload_plan")]
    HashMismatch { got: String, want: String },
    #[error(
        "{kind} {name} already exists with different content (plan {existing}); delete it or pick another name"
    )]
    Conflict {
        kind: &'static str,
        name: String,
        existing: String,
    },
    #[error("{kind} {name} was not planned with results")]
    NoResults { kind: &'static str, name: String },
    #[error(
        "expose is not enabled on any host in queue {queue:?}; run load generators beside the workload in the same pod, or enable allow_expose on a host"
    )]
    ExposeNotAllowed { queue: String },
    #[error("offset paging error: {fix}")]
    Offset { fix: &'static str },
    #[error("since_time and since_seconds cannot both be set")]
    TwoSinces,
    #[error("{kind} {name} cannot be resumed: {detail}")]
    NotStopped {
        kind: &'static str,
        name: String,
        detail: &'static str,
    },
    #[error("{kind} has no replicas to scale; workload_scale takes Deployment")]
    NotScalable { kind: &'static str },
    #[error("replicas must be between 0 and {max}, got {got}")]
    Replicas { got: i64, max: i64 },
    #[error("workload_exec is disabled on this server (set allow_exec = true in config.toml)")]
    ExecDisabled,
    #[error("workload_exec requires a non-empty command array")]
    InvalidExec,
    #[error("{kind} {name} has no running container to exec into")]
    NotRunning { kind: &'static str, name: String },
}

impl ToolError {
    fn status(&self) -> &'static str {
        match self {
            Self::NotFound { .. } | Self::NotServed { .. } | Self::QueueNotFound { .. } => {
                "not_found"
            }
            Self::Store(_) | Self::Scheduler(_) | Self::Runtime(_) => "error",
            _ => "refused",
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Runtime(e) => e.retryable(),
            Self::Scheduler(SchedulerError::Runtime(e)) => e.retryable(),
            _ => false,
        }
    }
}

fn truncate_tail(text: &str, budget: usize) -> (String, usize) {
    if text.len() <= budget {
        return (text.to_string(), 0);
    }
    let mut start = text.len().saturating_sub(budget);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), start)
}

fn text_result(body: &Value, is_error: bool) -> CallToolResult {
    let content = vec![ContentBlock::text(body.to_string())];
    if is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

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

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Detail {
    #[default]
    Summary,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Until {
    Admitted,
    Running,
    Ready,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitEnd {
    Reached,
    Timeout,
    Settled,
    Stuck,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListFilter {
    #[default]
    Mine,
    Managed,
    All,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExecArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: WorkloadKind,
    pub name: String,
    #[serde(default)]
    pub pod: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    pub command: Vec<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 50))]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    #[schemars(range(min = 1024, max = 1048576))]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct NamespaceArgs {
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct QueueArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub queue: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PlanArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub queue: String,
    pub manifest: Value,
    #[serde(default)]
    pub expose: Vec<u16>,
    #[serde(default)]
    pub results: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SubmitArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub queue: String,
    pub manifest: Value,
    pub plan_hash: String,
    #[serde(default)]
    pub expose: Vec<u16>,
    #[serde(default)]
    pub results: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkloadRef {
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: WorkloadKind,
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StatusArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: WorkloadKind,
    pub name: String,
    #[serde(default)]
    pub detail: Option<Detail>,
    #[serde(default)]
    pub until: Option<Until>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 50))]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ListArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub filter: Option<ListFilter>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LogArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: WorkloadKind,
    pub name: String,
    #[serde(default)]
    pub pod: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 2000))]
    pub tail_lines: Option<i64>,
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub since_seconds: Option<i64>,
    #[serde(default)]
    pub grep: Option<String>,
    #[serde(default)]
    #[schemars(range(min = 1024, max = 1048576))]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub previous: bool,
    #[serde(default)]
    #[schemars(range(min = 1, max = 50))]
    pub follow_seconds: Option<u64>,
    #[serde(default)]
    pub since_time: Option<String>,
    #[serde(default)]
    pub timestamps: bool,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResultsArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: WorkloadKind,
    pub name: String,
    #[serde(default)]
    pub pod: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScaleArgs {
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: WorkloadKind,
    pub name: String,
    #[schemars(range(min = 0, max = 1000))]
    pub replicas: i64,
}

/// How the MCP server resolves caller identity. Phase 1 uses HTTP request extensions populated by
/// `crucible-mcp-auth`; Phase 2 standalone/stdio mode can inject a fixed local identity here.
#[derive(Clone)]
pub enum CallerSource {
    HttpExtension,
    Fixed(Identity),
}

/// MCP server implementing the `crucible-kueue` tool surface over SSH/Podman hosts.
#[derive(Clone)]
pub struct PodmanKueueMcp {
    scheduler: Arc<Scheduler>,
    acl: Arc<AclReviewer>,
    caller_source: CallerSource,
    tool_router: ToolRouter<Self>,
}

impl PodmanKueueMcp {
    pub fn new(
        scheduler: Arc<Scheduler>,
        acl: Arc<AclReviewer>,
        caller_source: CallerSource,
    ) -> Self {
        Self {
            scheduler,
            acl,
            caller_source,
            tool_router: Self::tool_router(),
        }
    }

    fn config(&self) -> &Config {
        &self.scheduler.config
    }

    fn identity(&self, parts: &http::request::Parts) -> Result<Identity, ToolError> {
        match &self.caller_source {
            CallerSource::HttpExtension => parts
                .extensions
                .get::<Identity>()
                .cloned()
                .ok_or(ToolError::NoCaller),
            CallerSource::Fixed(id) => Ok(id.clone()),
        }
    }

    fn resolve_caller(
        &self,
        parts: &http::request::Parts,
        requested: Option<&str>,
    ) -> Result<Caller, ToolError> {
        let id = self.identity(parts)?;
        let ns = match requested {
            Some(r) if !r.is_empty() => {
                let parsed = Namespace::parse(r)?;
                if id.is_run
                    && let Some(bound) = &id.default_namespace
                    && bound != &parsed
                {
                    return Err(ToolError::Refused(Refusal::WrongNamespace {
                        bound: bound.to_string(),
                        requested: parsed.to_string(),
                    }));
                }
                parsed
            }
            _ => id
                .default_namespace
                .clone()
                .ok_or(ToolError::Refused(Refusal::NamespaceRequired))?,
        };
        if !self.config().namespaces.contains(ns.as_str()) {
            let usable = self.usable_namespaces(parts);
            return Err(ToolError::NotServed {
                namespace: ns.to_string(),
                usable,
            });
        }
        Ok(Caller {
            identity: id,
            namespace: ns,
        })
    }

    fn usable_namespaces(&self, parts: &http::request::Parts) -> Vec<String> {
        match parts.extensions.get::<Principal>() {
            Some(p) => self.acl.readable_namespaces(p),
            None => self.config().namespaces.iter().cloned().collect(),
        }
    }

    fn check_owned(&self, caller: &Caller, rec: &WorkloadRecord) -> Result<(), ToolError> {
        if self.config().ownership == Ownership::Acl {
            return Ok(());
        }
        if rec.run_id == caller.identity.run_id.as_str() {
            Ok(())
        } else {
            Err(ToolError::NotOwned {
                kind: rec.kind.kind(),
                name: rec.name.clone(),
                run: caller.identity.run_id.to_string(),
            })
        }
    }

    fn service_info(&self, rec: &WorkloadRecord) -> Option<Value> {
        if rec.expose.is_empty() {
            return None;
        }
        let host = rec
            .assigned_host
            .as_deref()
            .and_then(|h| self.config().hosts.get(h))
            .map(|cfg| {
                cfg.expose_host.clone().unwrap_or_else(|| {
                    cfg.address
                        .split(':')
                        .next()
                        .unwrap_or(&cfg.address)
                        .to_string()
                })
            })
            .unwrap_or_else(|| "pending".to_string());
        Some(json!({
            "name": rec.name,
            "host": host,
            "ports": rec.expose,
            "note": "best-effort hostPort publishing; remote ports may not be reachable across NAT/firewalls",
        }))
    }

    async fn build_status_report(&self, rec: &WorkloadRecord, detail: Detail) -> Value {
        let live_pods = self.scheduler.live_pods(rec).await;
        let mut counts = serde_json::Map::new();
        let mut running_pods = 0usize;
        let mut succeeded_pods = 0usize;
        let mut failed_pods = 0usize;
        let mut problem_pods = Vec::new();
        let mut pod_list = Vec::new();

        for lp in &live_pods {
            let pod_phase = derive_pod_phase(lp);
            match pod_phase {
                "Running" => running_pods += 1,
                "Succeeded" => succeeded_pods += 1,
                "Failed" => failed_pods += 1,
                _ => {}
            }
            let cur = counts.get(pod_phase).and_then(Value::as_u64).unwrap_or(0);
            counts.insert(pod_phase.to_string(), json!(cur + 1));

            let mut container_summaries = Vec::new();
            for c in &lp.containers {
                if !c.state.running && (c.state.exit_code != 0 || c.state.oom_killed) {
                    problem_pods.push(json!({
                        "pod": lp.pod_name,
                        "container": c.name,
                        "state": c.state.status,
                        "exit_code": c.state.exit_code,
                        "oom_killed": c.state.oom_killed,
                        "message": c.state.error,
                    }));
                }
                container_summaries.push(json!({
                    "name": c.name,
                    "image": c.image_name,
                    "state": c.state.status,
                    "running": c.state.running,
                    "exit_code": c.state.exit_code,
                }));
            }
            pod_list.push(json!({
                "name": lp.pod_name,
                "host": lp.host_name,
                "role": if rec.kind == WorkloadKind::Job { "job" } else { "replica" },
                "phase": pod_phase,
                "containers": container_summaries,
            }));
        }

        let events = self
            .scheduler
            .store
            .list_events(&rec.id, if detail == Detail::Full { 15 } else { 10 })
            .unwrap_or_default();

        let next_action = match rec.phase {
            WorkloadPhase::Pending => "wait for queue admission or inspect queue_describe",
            WorkloadPhase::Admitted => "monitor with workload_status or inspect workload_logs",
            WorkloadPhase::Stopped => "resume with workload_resume or remove with workload_delete",
            WorkloadPhase::Finished if rec.reason == "Succeeded" => {
                if rec.results_path.is_some() {
                    "collect files with workload_results before finished_retention_seconds passes"
                } else {
                    "completed successfully"
                }
            }
            WorkloadPhase::Finished => "inspect workload_logs to diagnose failure",
        };

        let mut body = json!({
            "kind": rec.kind.kind(),
            "name": rec.name,
            "namespace": rec.namespace,
            "queue": rec.queue,
            "phase": rec.phase.as_str(),
            "reason": rec.reason,
            "message": rec.message,
            "assigned_host": rec.assigned_host,
            "allocated_gpus": rec.allocated_gpus,
            "pods": counts,
            "problem_pods": problem_pods.iter().take(5).cloned().collect::<Vec<_>>(),
            "problem_pods_total": problem_pods.len(),
            "events": events,
            "next_action": next_action,
            "task_id": format!("{}/{}/{}/{}", rec.namespace, rec.kind.kind(), rec.name, rec.uid),
        });

        if rec.phase == WorkloadPhase::Pending {
            body["queue_position"] = json!(self.scheduler.queue_position(rec));
            let demand = ResourceDemand {
                cpu_millicores: rec.cpu_millicores,
                memory_bytes: rec.memory_bytes,
                gpus: rec.gpus,
            };
            let (fit, fit_reason) = self
                .scheduler
                .estimate_fit(&rec.queue, demand, rec.replicas, &rec.expose)
                .await;
            body["fit"] = json!({"verdict": fit, "reason": fit_reason});
        }

        if rec.kind == WorkloadKind::Deployment {
            let wanted = usize::try_from(rec.replicas).unwrap_or(0);
            body["readiness"] = json!({
                "ready": wanted > 0 && running_pods >= wanted && rec.phase == WorkloadPhase::Admitted,
                "replicas": rec.replicas,
                "ready_replicas": running_pods,
            });
        }

        if let Some(svc) = self.service_info(rec) {
            body["service"] = svc;
        }
        if let Some(ttl) = rec.ttl_seconds_after_finished {
            body["finished_retention_seconds"] = json!(ttl);
        }
        if detail == Detail::Full {
            body["pod_list"] = json!(pod_list);
            body["manifest"] = rec.manifest.clone();
            body["succeeded_pods"] = json!(succeeded_pods);
            body["failed_pods"] = json!(failed_pods);
        }
        body
    }

    fn wait_outcome(rec: &WorkloadRecord, report: &Value, until: Until) -> Option<WaitEnd> {
        let ready = report
            .pointer("/readiness/ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let running = report
            .pointer("/pods/Running")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0;
        let has_problem = report
            .get("problem_pods_total")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0;

        match until {
            Until::Admitted => match rec.phase {
                WorkloadPhase::Admitted | WorkloadPhase::Finished => Some(WaitEnd::Reached),
                WorkloadPhase::Stopped => Some(WaitEnd::Settled),
                WorkloadPhase::Pending => None,
            },
            Until::Running => match rec.phase {
                WorkloadPhase::Admitted if running => Some(WaitEnd::Reached),
                WorkloadPhase::Finished => Some(WaitEnd::Reached),
                WorkloadPhase::Stopped => Some(WaitEnd::Settled),
                _ if has_problem => Some(WaitEnd::Stuck),
                _ => None,
            },
            Until::Ready => match rec.phase {
                WorkloadPhase::Admitted if rec.kind == WorkloadKind::Deployment && ready => {
                    Some(WaitEnd::Reached)
                }
                WorkloadPhase::Admitted if rec.kind == WorkloadKind::Job && running => {
                    Some(WaitEnd::Reached)
                }
                WorkloadPhase::Finished => Some(WaitEnd::Reached),
                WorkloadPhase::Stopped => Some(WaitEnd::Settled),
                _ if has_problem => Some(WaitEnd::Stuck),
                _ => None,
            },
            Until::Finished => match rec.phase {
                WorkloadPhase::Finished => Some(WaitEnd::Reached),
                WorkloadPhase::Stopped => Some(WaitEnd::Settled),
                _ => None,
            },
        }
    }

    fn record_to_detailed_task(&self, rec: &WorkloadRecord, status_report: &Value) -> DetailedTask {
        let task_id = format!(
            "{}/{}/{}/{}",
            rec.namespace,
            rec.kind.kind(),
            rec.name,
            rec.uid
        );
        let now = crate::store::now_rfc3339();
        let to_result_map = |is_error: bool| -> serde_json::Map<String, Value> {
            match serde_json::to_value(text_result(status_report, is_error)) {
                Ok(Value::Object(m)) => m,
                _ => serde_json::Map::new(),
            }
        };
        let (status, payload) = match rec.phase {
            WorkloadPhase::Pending | WorkloadPhase::Admitted => {
                (TaskStatus::Working, TaskPayload::Working)
            }
            WorkloadPhase::Stopped => (TaskStatus::Cancelled, TaskPayload::Cancelled),
            WorkloadPhase::Finished if rec.reason == "Succeeded" => (
                TaskStatus::Completed,
                TaskPayload::Completed {
                    result: to_result_map(false),
                },
            ),
            WorkloadPhase::Finished => (
                TaskStatus::Failed,
                TaskPayload::Completed {
                    result: to_result_map(true),
                },
            ),
        };
        let mut task = Task::new(task_id, status, now.clone(), now);
        task.status_message = Some(rec.message.clone());
        DetailedTask::new(task, payload)
    }
}

fn derive_pod_phase(lp: &LivePodStatus) -> &'static str {
    if lp.containers.is_empty() {
        return match lp.state.to_ascii_lowercase().as_str() {
            "running" => "Running",
            "exited" | "stopped" => "Succeeded",
            _ => "Pending",
        };
    }
    if lp.containers.iter().any(|c| c.state.running) {
        "Running"
    } else if lp
        .containers
        .iter()
        .any(|c| c.state.exit_code != 0 || c.state.oom_killed)
    {
        "Failed"
    } else if lp
        .containers
        .iter()
        .all(|c| c.state.status.eq_ignore_ascii_case("exited"))
    {
        "Succeeded"
    } else {
        "Pending"
    }
}

#[tool_router]
impl PodmanKueueMcp {
    #[tool(
        description = "Who this token acts as: its run, launcher, user, default namespace, queues, and submittable kinds.",
        annotations(title = "Who am I", read_only_hint = true, open_world_hint = false)
    )]
    async fn whoami(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<NamespaceArgs>,
    ) -> CallToolResult {
        reply(
            async {
                let id = self.identity(&parts)?;
                let namespace = match self.resolve_caller(&parts, args.namespace.as_deref()) {
                    Ok(c) => Some(c.namespace.to_string()),
                    Err(ToolError::Refused(Refusal::NamespaceRequired)) => None,
                    Err(e) => return Err(e),
                };
                let usable = self.usable_namespaces(&parts);
                let mut queues = serde_json::Map::new();
                for ns in &usable {
                    let names: Vec<String> = self
                        .config()
                        .queues_in_namespace(ns)
                        .into_iter()
                        .map(|q| q.name.clone())
                        .collect();
                    queues.insert(ns.clone(), json!(names));
                }
                Ok(json!({
                    "run_id": id.run_id.as_str(),
                    "namespace": namespace,
                    "namespaces": usable,
                    "queues": queues,
                    "launched_by": id.launched_by.as_str(),
                    "kube_user": id.user,
                    "submittable_kinds": WorkloadKind::ALL
                        .iter()
                        .map(|k| format!("{} {}", k.api_version(), k.kind()))
                        .collect::<Vec<_>>(),
                    "ownership": self.config().ownership,
                    "allowlist_profile": self.config().allowlist_profile.as_str(),
                    "results_max_bytes": self.config().results_max_bytes,
                    "exec_enabled": self.config().allow_exec,
                    "backend": "podman-ssh",
                }))
            }
            .await,
        )
    }

    #[tool(
        description = "Queues in the namespace with their pending and admitted workload counts.",
        annotations(title = "List queues", read_only_hint = true, open_world_hint = false)
    )]
    async fn queues_list(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<NamespaceArgs>,
    ) -> CallToolResult {
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let rows: Vec<Value> = self
                    .config()
                    .queues_in_namespace(c.namespace.as_str())
                    .into_iter()
                    .map(|q| {
                        let (pending, admitted) =
                            self.scheduler.queue_counts(c.namespace.as_str(), &q.name);
                        json!({
                            "queue": q.name,
                            "cluster_queue": q.name,
                            "stop_policy": "None",
                            "pending": pending,
                            "reserving": 0,
                            "admitted": admitted,
                            "active": true,
                        })
                    })
                    .collect();
                Ok(json!({"namespace": c.namespace.as_str(), "queues": rows}))
            }
            .await,
        )
    }

    #[tool(
        description = "Quota, usage, externally busy GPUs, and pending queue for one queue.",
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
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let q = self
                    .config()
                    .queue_in_namespace(c.namespace.as_str(), &args.queue)
                    .ok_or_else(|| ToolError::QueueNotFound {
                        queue: args.queue.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                Ok(self.scheduler.describe_queue(c.namespace.as_str(), q).await)
            }
            .await,
        )
    }

    #[tool(
        description = "Hardware behind a queue: host CPU/memory/GPU capacity, products, drivers, and live opportunistic availability.",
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
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let q = self
                    .config()
                    .queue_in_namespace(c.namespace.as_str(), &args.queue)
                    .ok_or_else(|| ToolError::QueueNotFound {
                        queue: args.queue.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                Ok(self.scheduler.describe_hardware(q).await)
            }
            .await,
        )
    }

    #[tool(
        description = "Validate a workload without submitting it; returns plan_hash, fit estimate, finished_retention_seconds, and server_changes.",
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
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let queue_name = QueueName::parse(&args.queue)?;
                let q = self
                    .config()
                    .queue_in_namespace(c.namespace.as_str(), queue_name.as_str())
                    .ok_or_else(|| ToolError::QueueNotFound {
                        queue: args.queue.clone(),
                        namespace: c.namespace.to_string(),
                    })?;

                let norm = manifest::normalize(
                    &args.manifest,
                    &c,
                    &queue_name,
                    &args.expose,
                    args.results.as_deref(),
                    self.config(),
                )?;

                if !norm.expose.is_empty()
                    && !q
                        .hosts
                        .iter()
                        .any(|h| self.config().hosts.get(h).is_some_and(|hc| hc.allow_expose))
                {
                    return Err(ToolError::ExposeNotAllowed {
                        queue: q.name.clone(),
                    });
                }

                let existing = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), norm.kind, &norm.name)?;
                let dry_run = match existing {
                    Some(rec) if rec.plan_hash == norm.plan_hash => {
                        "already submitted with this plan"
                    }
                    Some(rec) => {
                        return Err(ToolError::Conflict {
                            kind: norm.kind.kind(),
                            name: norm.name,
                            existing: rec.plan_hash,
                        });
                    }
                    None => "ok",
                };

                let (fit, fit_reason) = self
                    .scheduler
                    .estimate_fit(queue_name.as_str(), norm.demand_per_pod, norm.replicas, &norm.expose)
                    .await;

                let mut body = json!({
                    "kind": norm.kind.kind(),
                    "name": norm.name,
                    "namespace": c.namespace.as_str(),
                    "queue": queue_name.as_str(),
                    "plan_hash": norm.plan_hash,
                    "dry_run": dry_run,
                    "fit": {"verdict": fit, "reason": fit_reason},
                    "server_changes": norm.server_changes,
                });
                if let Some(ttl) = norm.ttl_seconds_after_finished {
                    body["finished_retention_seconds"] = json!(ttl);
                }
                if !norm.expose.is_empty() {
                    body["service"] = json!({
                        "name": norm.name,
                        "ports": norm.expose,
                        "note": "best-effort hostPort publishing; remote ports may not be reachable across NAT/firewalls",
                    });
                }
                Ok(body)
            }
            .await,
        )
    }

    #[tool(
        description = "Submit a previously planned workload into the queue for opportunistic admission onto a remote Podman host.",
        annotations(
            title = "Submit a workload",
            read_only_hint = false,
            open_world_hint = false
        )
    )]
    async fn workload_submit(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<SubmitArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let wants_task = ctx.meta.0.contains_key("io.modelcontextprotocol/tasks");

        let res: Result<(Value, Option<DetailedTask>), ToolError> = async {
            let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
            let queue_name = QueueName::parse(&args.queue)?;
            let q = self
                .config()
                .queue_in_namespace(c.namespace.as_str(), queue_name.as_str())
                .ok_or_else(|| ToolError::QueueNotFound {
                    queue: args.queue.clone(),
                    namespace: c.namespace.to_string(),
                })?;

            let norm = manifest::normalize(
                &args.manifest,
                &c,
                &queue_name,
                &args.expose,
                args.results.as_deref(),
                self.config(),
            )?;
            if args.plan_hash != norm.plan_hash {
                return Err(ToolError::HashMismatch {
                    got: args.plan_hash,
                    want: norm.plan_hash,
                });
            }
            if !norm.expose.is_empty()
                && !q
                    .hosts
                    .iter()
                    .any(|h| self.config().hosts.get(h).is_some_and(|hc| hc.allow_expose))
            {
                return Err(ToolError::ExposeNotAllowed {
                    queue: q.name.clone(),
                });
            }

            if let Some(existing) =
                self.scheduler
                    .store
                    .get_workload(c.namespace.as_str(), norm.kind, &norm.name)?
            {
                if existing.plan_hash == norm.plan_hash {
                    let task_id = format!(
                        "{}/{}/{}/{}",
                        existing.namespace,
                        existing.kind.kind(),
                        existing.name,
                        existing.uid
                    );
                    let body = json!({
                        "kind": existing.kind.kind(),
                        "name": existing.name,
                        "namespace": existing.namespace,
                        "queue": existing.queue,
                        "plan_hash": existing.plan_hash,
                        "submitted": false,
                        "task_id": task_id,
                    });
                    let task = if wants_task && existing.kind.is_batch() {
                        let st = self.build_status_report(&existing, Detail::Summary).await;
                        Some(self.record_to_detailed_task(&existing, &st))
                    } else {
                        None
                    };
                    return Ok((body, task));
                }
                return Err(ToolError::Conflict {
                    kind: norm.kind.kind(),
                    name: norm.name,
                    existing: existing.plan_hash,
                });
            }

            let uid = Uuid::now_v7().to_string();
            let id = workload_id(c.namespace.as_str(), norm.kind, &norm.name);
            let rec = WorkloadRecord {
                id: id.clone(),
                uid: uid.clone(),
                namespace: c.namespace.to_string(),
                kind: norm.kind,
                name: norm.name.clone(),
                queue: queue_name.to_string(),
                run_id: c.identity.run_id.to_string(),
                launched_by: c.identity.launched_by.to_string(),
                actor: c.identity.actor.as_ref().map(|a| a.as_str().to_string()),
                plan_hash: norm.plan_hash.clone(),
                manifest: norm.manifest.clone(),
                expose: norm.expose.clone(),
                results_path: norm.results_path.clone(),
                replicas: norm.replicas,
                stopped_replicas: None,
                cpu_millicores: norm.demand_per_pod.cpu_millicores,
                memory_bytes: norm.demand_per_pod.memory_bytes,
                gpus: norm.demand_per_pod.gpus,
                active_deadline_seconds: norm.active_deadline_seconds,
                ttl_seconds_after_finished: norm.ttl_seconds_after_finished,
                phase: WorkloadPhase::Pending,
                reason: "Queued".into(),
                message: "queued for opportunistic admission".into(),
                assigned_host: None,
                allocated_gpus: Vec::new(),
                pod_names: Vec::new(),
                created_at_ms: now_ms(),
                admitted_at_ms: None,
                finished_at_ms: None,
            };
            self.scheduler.store.insert_workload(&rec)?;
            self.scheduler.store.record_event(
                &id,
                "Queued",
                &format!("submitted to queue {}", q.name),
            )?;
            self.scheduler.notify();

            let task_id = format!(
                "{}/{}/{}/{}",
                rec.namespace,
                rec.kind.kind(),
                rec.name,
                rec.uid
            );
            let mut body = json!({
                "kind": rec.kind.kind(),
                "name": rec.name,
                "namespace": rec.namespace,
                "queue": rec.queue,
                "plan_hash": rec.plan_hash,
                "submitted": true,
                "task_id": task_id,
                "server_changes": norm.server_changes,
            });
            if let Some(ttl) = rec.ttl_seconds_after_finished {
                body["finished_retention_seconds"] = json!(ttl);
            }
            if let Some(svc) = self.service_info(&rec) {
                body["service"] = svc;
            }
            let task = if wants_task && rec.kind.is_batch() {
                let st = self.build_status_report(&rec, Detail::Summary).await;
                Some(self.record_to_detailed_task(&rec, &st))
            } else {
                None
            };
            Ok((body, task))
        }
        .await;

        match res {
            Ok((_, Some(detailed))) => {
                Ok(CallToolResponse::Task(CreateTaskResult::new(detailed.task)))
            }
            Ok((body, None)) => Ok(reply(Ok(body)).into()),
            Err(e) => Ok(reply(Err(e)).into()),
        }
    }

    #[tool(
        description = "Workload status, pod counts, problem pods, recent events, and optional server-side wait (until).",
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
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let detail = args.detail.unwrap_or_default();
                let timeout_secs = args
                    .timeout_seconds
                    .unwrap_or(MAX_WAIT_SECONDS)
                    .clamp(1, MAX_WAIT_SECONDS);
                let deadline = Instant::now() + Duration::from_secs(timeout_secs);

                loop {
                    let rec = self
                        .scheduler
                        .store
                        .get_workload(c.namespace.as_str(), args.kind, &args.name)?
                        .ok_or_else(|| ToolError::NotFound {
                            kind: args.kind.kind(),
                            name: args.name.clone(),
                            namespace: c.namespace.to_string(),
                        })?;
                    let mut report = self.build_status_report(&rec, detail).await;
                    let Some(until) = args.until else {
                        return Ok(report);
                    };
                    if let Some(ended) = Self::wait_outcome(&rec, &report, until) {
                        report["wait"] = json!({"until": until, "ended": ended});
                        return Ok(report);
                    }
                    if Instant::now() >= deadline {
                        report["wait"] = json!({"until": until, "ended": WaitEnd::Timeout});
                        return Ok(report);
                    }
                    tokio::time::sleep(WAIT_POLL).await;
                }
            }
            .await,
        )
    }

    #[tool(
        description = "List workloads in the namespace filtered by mine, managed, or all.",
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
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let filter = args.filter.unwrap_or_default();
                let all = self.scheduler.store.list_workloads(c.namespace.as_str())?;
                let rows: Vec<Value> = all
                    .into_iter()
                    .filter(|w| match filter {
                        ListFilter::Mine => w.run_id == c.identity.run_id.as_str(),
                        ListFilter::Managed | ListFilter::All => true,
                    })
                    .take(20)
                    .map(|w| {
                        json!({
                            "kind": w.kind.kind(),
                            "name": w.name,
                            "queue": w.queue,
                            "phase": w.phase.as_str(),
                            "reason": w.reason,
                            "assigned_host": w.assigned_host,
                            "allocated_gpus": w.allocated_gpus,
                        })
                    })
                    .collect();
                Ok(json!({"namespace": c.namespace.as_str(), "workloads": rows}))
            }
            .await,
        )
    }

    #[tool(
        description = "Read container logs for a workload's pods, with grep, tail, timestamps, or byte-offset paging.",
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
        reply(
            async {
                if args.since_time.is_some() && args.since_seconds.is_some() {
                    return Err(ToolError::TwoSinces);
                }
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), args.kind, &args.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: args.kind.kind(),
                        name: args.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;

                let Some(host_name) = rec.assigned_host.as_deref() else {
                    return Ok(
                        json!({"pods": [], "note": "workload has not been admitted to a host yet"}),
                    );
                };
                let rt = self
                    .scheduler
                    .host_runtime(host_name)
                    .ok_or_else(|| SchedulerError::UnknownHost(host_name.to_string()))?;

                let budget = args
                    .max_bytes
                    .unwrap_or(DEFAULT_LOG_BUDGET)
                    .clamp(MIN_LOG_BUDGET, MAX_LOG_BYTES);

                if let Some(offset) = args.offset {
                    let pod_name = args.pod.as_deref().ok_or(ToolError::Offset {
                        fix: "name the pod to read",
                    })?;
                    if args.grep.is_some() {
                        return Err(ToolError::Offset { fix: "drop grep" });
                    }
                    if args.tail_lines.is_some() {
                        return Err(ToolError::Offset {
                            fix: "drop tail_lines",
                        });
                    }
                    if args.since_seconds.is_some() {
                        return Err(ToolError::Offset {
                            fix: "drop since_seconds",
                        });
                    }
                    if args.follow_seconds.is_some() {
                        return Err(ToolError::Offset {
                            fix: "drop follow_seconds",
                        });
                    }
                    if offset > MAX_PAGED_LOG_OFFSET {
                        return Err(ToolError::Offset {
                            fix: "offset exceeds 64 MiB paging limit",
                        });
                    }
                    let cid =
                        resolve_container_id(&*rt, pod_name, args.container.as_deref()).await?;
                    let raw = rt
                        .container_logs(
                            &cid,
                            ContainerLogOpts {
                                tail: None,
                                since: args.since_time.clone(),
                                timestamps: args.timestamps,
                            },
                        )
                        .await?;
                    let total = raw.len();
                    let start = offset.min(total);
                    let end = (start + budget).min(total);
                    let slice = String::from_utf8_lossy(&raw[start..end]).into_owned();
                    let eof = end >= total;
                    return Ok(json!({
                        "pod": pod_name,
                        "offset": start,
                        "page_bytes": budget,
                        "log": slice,
                        "next_offset": end,
                        "eof": eof,
                        "size": if eof { Some(total) } else { None },
                    }));
                }

                let selected_pods: Vec<String> = match &args.pod {
                    Some(p) => vec![p.clone()],
                    None => rec.pod_names.iter().take(4).cloned().collect(),
                };
                let per_pod_budget = (budget / selected_pods.len().max(1)).max(MIN_LOG_BUDGET);
                let tail = args
                    .tail_lines
                    .unwrap_or(if args.grep.is_some() {
                        MAX_TAIL
                    } else {
                        DEFAULT_TAIL
                    })
                    .clamp(1, MAX_TAIL);
                let since = args.since_time.clone().or_else(|| {
                    args.since_seconds.map(|s| {
                        let ts = jiff::Timestamp::now()
                            .checked_sub(jiff::Span::new().seconds(s))
                            .unwrap_or_else(|_| jiff::Timestamp::now());
                        ts.to_string()
                    })
                });

                let mut pods_out = Vec::new();
                for pod_name in selected_pods {
                    let Ok(cid) =
                        resolve_container_id(&*rt, &pod_name, args.container.as_deref()).await
                    else {
                        continue;
                    };
                    let raw = rt
                        .container_logs(
                            &cid,
                            ContainerLogOpts {
                                tail: Some(tail),
                                since: since.clone(),
                                timestamps: args.timestamps,
                            },
                        )
                        .await?;
                    let mut text = String::from_utf8_lossy(&raw).into_owned();
                    if let Some(needle) = &args.grep {
                        text = text
                            .lines()
                            .filter(|l| l.contains(needle.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n");
                    }
                    let (kept, truncated, bytes_omitted) = tail_utf8_bytes(&text, per_pod_budget);
                    pods_out.push(json!({
                        "pod": pod_name,
                        "log": kept,
                        "truncated": truncated,
                        "bytes_omitted": bytes_omitted,
                    }));
                }
                Ok(json!({"pods": pods_out}))
            }
            .await,
        )
    }

    #[tool(
        description = "List or fetch files a finished Job left in its results directory.",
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
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), args.kind, &args.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: args.kind.kind(),
                        name: args.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                let results_dir =
                    rec.results_path
                        .as_deref()
                        .ok_or_else(|| ToolError::NoResults {
                            kind: rec.kind.kind(),
                            name: rec.name.clone(),
                        })?;

                if rec.phase != WorkloadPhase::Finished {
                    return Ok(json!({
                        "state": "pending",
                        "note": "job containers have not exited yet",
                    }));
                }

                let Some(host_name) = rec.assigned_host.as_deref() else {
                    return Ok(json!({
                        "state": "failed",
                        "error": "workload finished without an assigned host",
                    }));
                };
                let pod_name = args
                    .pod
                    .as_deref()
                    .or_else(|| rec.pod_names.first().map(String::as_str))
                    .unwrap_or_default();
                let rt = self
                    .scheduler
                    .host_runtime(host_name)
                    .ok_or_else(|| SchedulerError::UnknownHost(host_name.to_string()))?;
                let cid = resolve_container_id(&*rt, pod_name, None).await?;
                let tar_bytes = match rt.container_archive(&cid, results_dir).await {
                    Ok(b) => b,
                    Err(e) if e.is_not_found() => {
                        return Ok(format_collected(
                            pod_name,
                            &[],
                            Some(&args.paths),
                            args.all,
                            args.max_bytes
                                .unwrap_or(u64::try_from(DEFAULT_LOG_BUDGET).unwrap_or(16384))
                                .min(self.config().results_max_bytes),
                        ));
                    }
                    Err(e) => {
                        return Ok(json!({
                            "pod": pod_name,
                            "state": "failed",
                            "error": e.to_string(),
                        }));
                    }
                };

                let max_bytes = args
                    .max_bytes
                    .unwrap_or(u64::try_from(DEFAULT_LOG_BUDGET).unwrap_or(16384))
                    .min(self.config().results_max_bytes);

                match extract_tar_results(&tar_bytes, results_dir, self.config().results_max_bytes)
                {
                    ExtractedResults::Collected { files } => Ok(format_collected(
                        pod_name,
                        &files,
                        Some(&args.paths),
                        args.all,
                        max_bytes,
                    )),
                    ExtractedResults::Withheld { files, note } => Ok(json!({
                        "pod": pod_name,
                        "state": "withheld",
                        "note": note,
                        "files": files
                            .into_iter()
                            .map(|(p, b)| json!({"path": p, "bytes": b}))
                            .collect::<Vec<_>>(),
                        "truncated": true,
                    })),
                    ExtractedResults::Failed { error } => Ok(json!({
                        "pod": pod_name,
                        "state": "failed",
                        "error": error,
                    })),
                }
            }
            .await,
        )
    }

    #[tool(
        description = "Stop a running or queued workload and release its host/GPU reservations.",
        annotations(
            title = "Stop a workload",
            read_only_hint = false,
            open_world_hint = false
        )
    )]
    async fn workload_stop(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(r): Parameters<WorkloadRef>,
    ) -> CallToolResult {
        reply(
            async {
                let c = self.resolve_caller(&parts, r.namespace.as_deref())?;
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), r.kind, &r.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: r.kind.kind(),
                        name: r.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                self.check_owned(&c, &rec)?;
                self.scheduler.stop_workload(&rec).await?;
                Ok(json!({"kind": r.kind.kind(), "name": r.name, "stopped": true}))
            }
            .await,
        )
    }

    #[tool(
        description = "Resume a stopped workload and requeue it for admission.",
        annotations(
            title = "Resume a workload",
            read_only_hint = false,
            open_world_hint = false
        )
    )]
    async fn workload_resume(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(r): Parameters<WorkloadRef>,
    ) -> CallToolResult {
        reply(
            async {
                let c = self.resolve_caller(&parts, r.namespace.as_deref())?;
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), r.kind, &r.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: r.kind.kind(),
                        name: r.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                self.check_owned(&c, &rec)?;
                if rec.phase != WorkloadPhase::Stopped {
                    return Err(ToolError::NotStopped {
                        kind: r.kind.kind(),
                        name: r.name,
                        detail: "workload is not stopped",
                    });
                }
                self.scheduler.resume_workload(&rec).await?;
                Ok(json!({"kind": r.kind.kind(), "name": r.name, "resumed": true}))
            }
            .await,
        )
    }

    #[tool(
        description = "Scale a Deployment's replica count.",
        annotations(
            title = "Scale a workload",
            read_only_hint = false,
            open_world_hint = false
        )
    )]
    async fn workload_scale(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<ScaleArgs>,
    ) -> CallToolResult {
        reply(
            async {
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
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
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), args.kind, &args.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: args.kind.kind(),
                        name: args.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                self.check_owned(&c, &rec)?;
                let target = u32::try_from(args.replicas).map_err(|_| ToolError::Replicas {
                    got: args.replicas,
                    max: MAX_REPLICAS,
                })?;
                self.scheduler.scale_workload(&rec, target).await?;
                Ok(json!({"kind": args.kind.kind(), "name": args.name, "replicas": target}))
            }
            .await,
        )
    }

    #[tool(
        description = "Delete a workload, removing its remote Podman pods and releasing GPU leases.",
        annotations(
            title = "Delete a workload",
            read_only_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workload_delete(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(r): Parameters<WorkloadRef>,
    ) -> CallToolResult {
        reply(
            async {
                let c = self.resolve_caller(&parts, r.namespace.as_deref())?;
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), r.kind, &r.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: r.kind.kind(),
                        name: r.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                self.check_owned(&c, &rec)?;
                self.scheduler.delete_workload(&rec).await?;
                Ok(json!({"kind": r.kind.kind(), "name": r.name, "deleted": true}))
            }
            .await,
        )
    }

    #[tool(
        description = "Execute a debugging command inside a running container of a workload. Requires allow_exec = true on the server, the kueue.exec scope, and exec ACL permission.",
        annotations(
            title = "Exec into a workload container",
            read_only_hint = false,
            open_world_hint = false
        )
    )]
    async fn workload_exec(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<ExecArgs>,
    ) -> CallToolResult {
        reply(
            async {
                if !self.config().allow_exec {
                    return Err(ToolError::ExecDisabled);
                }
                if args.command.is_empty() {
                    return Err(ToolError::InvalidExec);
                }
                let c = self.resolve_caller(&parts, args.namespace.as_deref())?;
                let rec = self
                    .scheduler
                    .store
                    .get_workload(c.namespace.as_str(), args.kind, &args.name)?
                    .ok_or_else(|| ToolError::NotFound {
                        kind: args.kind.kind(),
                        name: args.name.clone(),
                        namespace: c.namespace.to_string(),
                    })?;
                self.check_owned(&c, &rec)?;
                let Some(host_name) = rec.assigned_host.as_deref() else {
                    return Err(ToolError::NotRunning {
                        kind: args.kind.kind(),
                        name: args.name,
                    });
                };
                let Some(rt) = self.scheduler.host_runtime(host_name) else {
                    return Err(ToolError::NotRunning {
                        kind: args.kind.kind(),
                        name: args.name,
                    });
                };
                let pod_name = match &args.pod {
                    Some(p) if rec.pod_names.contains(p) => p.clone(),
                    Some(p) => {
                        return Err(ToolError::NotFound {
                            kind: "Pod",
                            name: p.clone(),
                            namespace: c.namespace.to_string(),
                        });
                    }
                    None => {
                        rec.pod_names
                            .first()
                            .cloned()
                            .ok_or_else(|| ToolError::NotRunning {
                                kind: args.kind.kind(),
                                name: args.name.clone(),
                            })?
                    }
                };
                let Some(pod) = rt.inspect_pod(&pod_name).await? else {
                    return Err(ToolError::NotRunning {
                        kind: args.kind.kind(),
                        name: args.name,
                    });
                };
                let target_container = pod
                    .containers
                    .iter()
                    .filter(|ct| !ct.name.ends_with("-infra"))
                    .find(|ct| {
                        args.container
                            .as_deref()
                            .is_none_or(|wanted| ct.name == wanted || ct.name.ends_with(wanted))
                    })
                    .ok_or_else(|| ToolError::NotRunning {
                        kind: args.kind.kind(),
                        name: args.name.clone(),
                    })?;

                let timeout_secs = args
                    .timeout_seconds
                    .unwrap_or(30)
                    .clamp(1, MAX_WAIT_SECONDS);
                let budget = args
                    .max_bytes
                    .unwrap_or(DEFAULT_LOG_BUDGET)
                    .clamp(MIN_LOG_BUDGET, MAX_LOG_BYTES);

                let res = rt
                    .exec_container(
                        &target_container.id,
                        ExecOpts {
                            command: args.command,
                            working_dir: args.working_dir,
                            timeout_secs,
                        },
                    )
                    .await?;
                let full_text = String::from_utf8_lossy(&res.output).into_owned();
                let (output, bytes_omitted) = truncate_tail(&full_text, budget);
                Ok(json!({
                    "pod": pod_name,
                    "container": target_container.name,
                    "exit_code": res.exit_code,
                    "output": output,
                    "truncated": bytes_omitted > 0,
                    "bytes_omitted": bytes_omitted,
                }))
            }
            .await,
        )
    }
}

async fn resolve_container_id(
    rt: &dyn crate::podman::HostRuntime,
    pod_name: &str,
    wanted: Option<&str>,
) -> Result<String, ToolError> {
    let pod = rt
        .inspect_pod(pod_name)
        .await?
        .ok_or_else(|| ToolError::NotFound {
            kind: "Pod",
            name: pod_name.to_string(),
            namespace: String::new(),
        })?;
    let non_infra: Vec<_> = pod
        .containers
        .iter()
        .filter(|c| !c.name.ends_with("-infra"))
        .collect();
    let chosen = match wanted {
        Some(name) => non_infra
            .iter()
            .find(|c| c.name == name || c.name.ends_with(&format!("-{name}")))
            .copied(),
        None => non_infra.first().copied(),
    };
    chosen
        .map(|c| c.id.clone())
        .ok_or_else(|| ToolError::NotFound {
            kind: "Container",
            name: wanted.unwrap_or("default").to_string(),
            namespace: pod_name.to_string(),
        })
}

fn tail_utf8_bytes(s: &str, budget: usize) -> (String, bool, usize) {
    if s.len() <= budget {
        return (s.to_string(), false, 0);
    }
    let mut start = s.len() - budget;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    (s[start..].to_string(), true, start)
}

fn parse_task_id(task_id: &str) -> Result<(String, WorkloadKind, String, String), McpError> {
    let parts: Vec<&str> = task_id.split('/').collect();
    if parts.len() != 4 {
        return Err(McpError::invalid_params(
            format!("invalid task id {task_id:?}"),
            None,
        ));
    }
    let kind = WorkloadKind::parse_str(parts[1]).ok_or_else(|| {
        McpError::invalid_params(format!("unsupported kind {:?} in task id", parts[1]), None)
    })?;
    Ok((
        parts[0].to_string(),
        kind,
        parts[2].to_string(),
        parts[3].to_string(),
    ))
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PodmanKueueMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tasks()
                .build(),
        )
        .with_instructions(
            "Kueue-compatible MCP server scheduling Jobs and Deployments over SSH onto Podman hosts \
             with opportunistic GPU allocation and canhazgpu awareness.",
        )
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        let (ns, kind, name, uid) = parse_task_id(&request.task_id)?;
        let rec = self
            .scheduler
            .store
            .get_workload(&ns, kind, &name)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?
            .filter(|r| r.uid == uid)
            .ok_or_else(|| {
                McpError::invalid_params(format!("task {} not found", request.task_id), None)
            })?;
        let status = self.build_status_report(&rec, Detail::Summary).await;
        Ok(GetTaskResult::new(
            self.record_to_detailed_task(&rec, &status),
        ))
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let (ns, kind, name, uid) = parse_task_id(&request.task_id)?;
        let rec = self
            .scheduler
            .store
            .get_workload(&ns, kind, &name)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?
            .filter(|r| r.uid == uid)
            .ok_or_else(|| {
                McpError::invalid_params(format!("task {} not found", request.task_id), None)
            })?;
        if rec.phase == WorkloadPhase::Finished || rec.phase == WorkloadPhase::Stopped {
            return Ok(());
        }
        self.scheduler
            .stop_workload(&rec)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(())
    }
}
