//! `workload_results` and `GET /results/{namespace}/{job}/{pod}`: the files a Job's pods uploaded
//! from its results directory, read from the server's results store. The tool lists them and
//! returns small contents; the route streams one pod's whole archive.

use crate::caller::{Caller, Guest};
use crate::collector::{self, Collector, Target};
use crate::kueue::KubeError;
use crate::manifest::{ManifestError, WorkloadKind};
use crate::report;
use crate::results::store::{BadName, EnvironmentKey, JobKey, Outcome, PodName, Store, Stored};
use crate::results::{Entry, select};
use crate::server::{Access, DEFAULT_LOG_BUDGET, KueueMcp, ToolError};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crucible_mcp_auth::access::{AccessCheck, AccessReview, allows};
use crucible_mcp_auth::principal::Principal;
use k8s_openapi::api::core::v1::{ContainerStateTerminated, Pod};
use kube::api::DynamicObject;
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

/// The most bytes of file contents one `workload_results` call returns.
pub const MAX_CONTENT_BYTES: u64 = 16 * 1024 * 1024;

/// The most files one `workload_results` call lists.
const FILES_PAGE: usize = 4096;

/// The digest header of a downloaded archive: the hex SHA-256 of the gzipped tar.
pub const SHA256_HEADER: &str = "x-crucible-sha256";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResultsArgs {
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
    /// One pod's name; omit for the Job's newest pod. `other_pods` names the rest.
    #[serde(default)]
    pub pod: Option<String>,
    /// Files to return the contents of, by the paths the list gives them. Omit for the list alone.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Return the contents of every file.
    #[serde(default)]
    pub all: bool,
    /// Total bytes of file contents to return (default 16384, at most 16 MiB). Files past it
    /// are named in `omitted`; the client library's results() downloads every file whole.
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub max_bytes: Option<u64>,
    /// The first file of the list to return; a list longer than 4096 files says
    /// `next_files_offset`.
    #[serde(default)]
    pub files_offset: Option<usize>,
}

/// How the collector container of `pod` ended, if it has.
fn ended(pod: &Pod) -> Option<&ContainerStateTerminated> {
    pod.status
        .as_ref()?
        .init_container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == collector::NAME)?
        .state
        .as_ref()?
        .terminated
        .as_ref()
}

fn planned_with_results(object: &Value) -> bool {
    object
        .pointer("/spec/template/spec/initContainers")
        .and_then(Value::as_array)
        .is_some_and(|l| {
            l.iter()
                .any(|c| c.get("name").and_then(Value::as_str) == Some(collector::NAME))
        })
}

fn content(path: &str, data: &[u8]) -> Value {
    match std::str::from_utf8(data) {
        Ok(text) => json!({"path": path, "bytes": data.len(), "text": text}),
        Err(_) => json!({"path": path, "bytes": data.len(), "base64": STANDARD.encode(data)}),
    }
}

/// The page of `files` from `offset`, and the offset of the next page when there is one.
fn page(files: &[Entry], offset: usize) -> (&[Entry], Option<usize>) {
    let start = offset.min(files.len());
    let end = start.saturating_add(FILES_PAGE).min(files.len());
    (&files[start..end], (end < files.len()).then_some(end))
}

/// Where a pod's archive downloads from, relative to the MCP endpoint's URL; `environment` is
/// the name the caller knows the Job's environment by.
fn download_path(key: &JobKey, pod: &PodName, environment: Option<&str>) -> String {
    match (key.environment(), environment) {
        (Some(env), Some(name)) => format!(
            "results/{}/environments/{name}/{}/{}",
            env.home(),
            key.job(),
            pod.as_str()
        ),
        _ => format!("results/{}/{}/{}", key.namespace(), key.job(), pod.as_str()),
    }
}

fn store_error(what: String) -> impl FnOnce(std::io::Error) -> ToolError {
    move |source| ToolError::ResultsStore { what, source }
}

/// The place in the store of Job `job`, with uid `uid`, where `c` acts.
pub(crate) fn results_key(c: &Caller, job: &str, uid: &str) -> Result<JobKey, BadName> {
    match &c.guest {
        None => JobKey::new(c.namespace.as_str(), job, uid),
        Some(guest) => JobKey::in_environment(
            EnvironmentKey::new(guest.home.as_str(), &guest.environment, &guest.uid)?,
            c.namespace.as_str(),
            job,
            uid,
        ),
    }
}

/// A Job planned with results, and its place in the store.
struct Collected {
    key: JobKey,
    store: Store,
}

impl KueueMcp {
    /// Where the collectors of a Job planned in `guest` upload.
    pub(crate) async fn guest_target(
        &self,
        collector: &Collector,
        guest: &Guest,
    ) -> Result<Target, ToolError> {
        #[cfg(feature = "environments")]
        let lasts = crate::environment::MAX_DURATION;
        #[cfg(not(feature = "environments"))]
        let lasts = std::time::Duration::ZERO;
        collector
            .guest_target(guest.home.as_str(), &guest.environment, lasts)
            .await
            .map_err(|source| ToolError::ResultsAddress {
                host: collector.url.host_str().unwrap_or_default().to_string(),
                source,
            })
    }

    async fn collected_job(
        &self,
        c: &Caller,
        kind: WorkloadKind,
        name: &str,
    ) -> Result<(Collected, DynamicObject), ToolError> {
        let Some(collector) = &self.config.results else {
            return Err(ManifestError::NoCollector.into());
        };
        let obj = self.get_object(c, kind, name).await?;
        let object = serde_json::to_value(&obj).map_err(|source| KubeError::Decode {
            what: format!("{} {name}", kind.kind()),
            source,
        })?;
        if kind != WorkloadKind::Job || !planned_with_results(&object) {
            return Err(ToolError::NoResults {
                kind: kind.kind(),
                name: name.to_string(),
            });
        }
        let uid = obj.metadata.uid.clone().unwrap_or_default();
        let key = results_key(c, name, &uid).map_err(|e| ToolError::ResultsStore {
            what: format!("naming the results of Job {name}"),
            source: std::io::Error::other(e.to_string()),
        })?;
        Ok((
            Collected {
                key,
                store: collector.store.clone(),
            },
            obj,
        ))
    }

    pub(crate) async fn results(&self, c: &Caller, args: ResultsArgs) -> Result<Value, ToolError> {
        let ns = c.namespace.as_str();
        let (job, obj) = self.collected_job(c, args.kind, &args.name).await?;
        let mut pods = self.pods_of(c, args.kind, &obj).await?;
        pods.retain(collector::collects);
        pods.sort_by(|a, b| {
            (&b.metadata.creation_timestamp, report::pod_name(a))
                .cmp(&(&a.metadata.creation_timestamp, report::pod_name(b)))
        });
        let stored_pods = job.store.pods(&job.key).await.map_err(store_error(format!(
            "listing the results of Job {}",
            args.name
        )))?;
        let mut names: Vec<String> = pods
            .iter()
            .map(|p| report::pod_name(p).to_string())
            .collect();
        for stored in &stored_pods {
            if !names.iter().any(|n| n == stored.as_str()) {
                names.push(stored.as_str().to_string());
            }
        }
        let name = match &args.pod {
            Some(want) if names.contains(want) => want.clone(),
            Some(want) => {
                return Err(ToolError::NotFound {
                    kind: "Pod",
                    name: want.clone(),
                    namespace: ns.to_string(),
                });
            }
            None => match names.first() {
                Some(first) => first.clone(),
                None => {
                    return Ok(json!({
                        "state": "pending",
                        "note": "the Job has no pod yet, and none of its pods uploaded files",
                    }));
                }
            },
        };
        let live = pods.iter().find(|p| report::pod_name(p) == name);
        let others: Vec<&String> = names.iter().filter(|n| **n != name).collect();
        let mut body = json!({"pod": name, "other_pods": others});
        if let Some(pod) = live {
            body["phase"] = json!(report::pod_state(pod));
        }
        let pod_name = PodName::parse(&name).map_err(|e| ToolError::ResultsStore {
            what: format!("naming the results of pod {name}"),
            source: std::io::Error::other(e.to_string()),
        })?;
        let stored = job
            .store
            .read(&job.key, &pod_name)
            .await
            .map_err(store_error(format!("reading the results of pod {name}")))?;
        let Some(stored) = stored else {
            let exit = live.and_then(ended).map(|t| t.exit_code);
            match exit {
                None => {
                    body["state"] = json!("pending");
                    body["note"] = json!("the files are uploaded when the Job's containers exit");
                }
                Some(code) => {
                    body["state"] = json!("failed");
                    body["error"] = json!(format!(
                        "the collector exited {code} and the server holds no files from it; workload_logs with container crucible-results says why"
                    ));
                }
            }
            return Ok(body);
        };
        self.describe(&job, &pod_name, stored, &args, body).await
    }

    async fn describe(
        &self,
        job: &Collected,
        pod: &PodName,
        stored: Stored,
        args: &ResultsArgs,
        mut body: Value,
    ) -> Result<Value, ToolError> {
        let manifest = &stored.manifest;
        let (files, next) = page(&manifest.files, args.files_offset.unwrap_or(0));
        body["files"] = json!(files);
        body["file_count"] = json!(manifest.files.len());
        if let Some(next) = next {
            body["next_files_offset"] = json!(next);
        }
        body["unread"] = json!(manifest.unread);
        body["total_bytes"] = json!(manifest.bytes());
        body["stored_at"] = json!(stored.stored_at);
        let (sha256, archive_bytes) = match &stored.outcome {
            Outcome::Refused { reason } => {
                body["state"] = json!("refused");
                body["note"] = json!(reason);
                return Ok(body);
            }
            Outcome::Failed { error } => {
                body["state"] = json!("failed");
                body["error"] = json!(error);
                return Ok(body);
            }
            Outcome::Collected {
                sha256,
                archive_bytes,
            } => (sha256, archive_bytes),
        };
        body["state"] = json!("collected");
        body["sha256"] = json!(sha256);
        body["archive_bytes"] = json!(archive_bytes);
        body["download"] = json!(download_path(&job.key, pod, args.environment.as_deref()));
        let wanted = match (args.all, args.paths.is_empty()) {
            (true, _) => None,
            (false, false) => Some(args.paths.clone()),
            (false, true) => return Ok(body),
        };
        let budget = args
            .max_bytes
            .unwrap_or(DEFAULT_LOG_BUDGET as u64)
            .min(MAX_CONTENT_BYTES);
        let path = job.store.archive(&job.key, pod);
        let chosen = wanted.clone();
        let selected = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(&path)?;
            select(file, chosen.as_deref(), budget).map_err(std::io::Error::other)
        })
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))
        .and_then(|r| r)
        .map_err(store_error(format!(
            "reading the archive of pod {}",
            pod.as_str()
        )))?;
        let missing: Vec<&String> = wanted
            .iter()
            .flatten()
            .filter(|w| !manifest.files.iter().any(|f| &f.path == *w))
            .collect();
        body["budget_bytes"] = json!(budget);
        body["truncated"] = json!(!selected.omitted.is_empty());
        body["contents"] = selected
            .contents
            .iter()
            .map(|(path, data)| content(path, data))
            .collect();
        body["omitted"] = json!(selected.omitted);
        body["missing"] = json!(missing);
        Ok(body)
    }
}

/// What the download route needs.
#[derive(Clone)]
pub struct Downloads {
    pub mcp: Arc<KueueMcp>,
    pub reviewer: Option<Arc<dyn AccessReview>>,
}

pub fn download_router(state: Downloads) -> Router {
    Router::new()
        .route(
            "/results/{namespace}/{job}/{pod}",
            axum::routing::get(download),
        )
        .route(
            "/results/{namespace}/environments/{environment}/{job}/{pod}",
            axum::routing::get(download_in_environment),
        )
        .with_state(state)
}

fn refused(status: StatusCode, error: impl Into<String>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({"error": error.into()}).to_string(),
    )
        .into_response()
}

fn tool_refusal(err: ToolError) -> Response {
    let status = match err.status() {
        "not_found" => StatusCode::NOT_FOUND,
        "refused" => StatusCode::FORBIDDEN,
        _ => StatusCode::BAD_GATEWAY,
    };
    refused(status, err.to_string())
}

const SCOPE_READ: &str = "kueue.read";

async fn download(
    State(state): State<Downloads>,
    Path((namespace, job, pod)): Path<(String, String, String)>,
    req: Request,
) -> Response {
    serve(state, req, namespace, None, job, pod).await
}

async fn download_in_environment(
    State(state): State<Downloads>,
    Path((namespace, environment, job, pod)): Path<(String, String, String, String)>,
    req: Request,
) -> Response {
    serve(state, req, namespace, Some(environment), job, pod).await
}

/// Streams the archive pod `pod` of Job `job` uploaded, in `namespace` or in its `environment`.
async fn serve(
    state: Downloads,
    req: Request,
    namespace: String,
    environment: Option<String>,
    job: String,
    pod: String,
) -> Response {
    let (parts, _) = req.into_parts();
    let Some(principal) = parts.extensions.get::<Principal>() else {
        return refused(StatusCode::UNAUTHORIZED, "missing authenticated caller");
    };
    if !principal.scopes.contains(SCOPE_READ) {
        return refused(
            StatusCode::FORBIDDEN,
            format!("missing required scope {SCOPE_READ}"),
        );
    }
    if let Some(reviewer) = &state.reviewer {
        let check = AccessCheck {
            tool: "workload_results".to_string(),
            rule: "pod-logs".to_string(),
            message: "you may not read pod logs in this namespace".to_string(),
            group: String::new(),
            resource: "pods".to_string(),
            subresource: "log".to_string(),
            verb: "get".to_string(),
            or_verbs: Vec::new(),
            namespace: namespace.clone(),
            name: String::new(),
        };
        match allows(reviewer.as_ref(), principal, &check).await {
            Ok(true) => {}
            Ok(false) => return refused(StatusCode::FORBIDDEN, check.message),
            Err(error) => {
                tracing::warn!(%error, "results download access review failed");
                return refused(StatusCode::FORBIDDEN, "access check could not be completed");
            }
        }
    }
    let c = match state
        .mcp
        .resolve(
            &parts,
            Some(&namespace),
            environment.as_deref(),
            Access::Read,
        )
        .await
    {
        Ok(c) => c,
        Err(err) => return tool_refusal(err),
    };
    let (collected, _) = match state.mcp.collected_job(&c, WorkloadKind::Job, &job).await {
        Ok(found) => found,
        Err(err) => return tool_refusal(err),
    };
    let Ok(pod) = PodName::parse(&pod) else {
        return refused(StatusCode::NOT_FOUND, format!("{pod:?} names no pod"));
    };
    let stored = match collected.store.read(&collected.key, &pod).await {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            return refused(
                StatusCode::NOT_FOUND,
                format!("pod {} of Job {job} uploaded no files", pod.as_str()),
            );
        }
        Err(error) => return refused(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let (sha256, archive_bytes) = match &stored.outcome {
        Outcome::Collected {
            sha256,
            archive_bytes,
        } => (sha256.clone(), *archive_bytes),
        Outcome::Refused { reason } => return refused(StatusCode::CONFLICT, reason.clone()),
        Outcome::Failed { error } => return refused(StatusCode::CONFLICT, error.clone()),
    };
    let file = match tokio::fs::File::open(collected.store.archive(&collected.key, &pod)).await {
        Ok(file) => file,
        Err(error) => return refused(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let chunks = futures_util::stream::unfold(Some(file), |file| async move {
        let mut file = file?;
        let mut buf = vec![0u8; 256 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), Some(file)))
            }
            Err(e) => Some((Err(e), None)),
        }
    });
    tracing::info!(namespace = %namespace, environment = environment.as_deref().unwrap_or(""), job = %job, pod = pod.as_str(), archive_bytes, "results downloaded");
    (
        [
            (header::CONTENT_TYPE, "application/gzip".to_string()),
            (header::CONTENT_LENGTH, archive_bytes.to_string()),
            (header::HeaderName::from_static(SHA256_HEADER), sha256),
        ],
        Body::from_stream(chunks),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use crate::server::results::*;

    #[test]
    fn text_comes_back_as_text_and_anything_else_as_base64() {
        assert_eq!(
            content("a.json", br#"{"p50":1}"#),
            json!({"path": "a.json", "bytes": 9, "text": "{\"p50\":1}"})
        );
        assert_eq!(
            content("b.bin", &[0xff, 0xfe, 0x00]),
            json!({"path": "b.bin", "bytes": 3, "base64": "//4A"})
        );
    }

    #[test]
    fn a_long_list_comes_in_pages() {
        let files: Vec<Entry> = (0..FILES_PAGE + 3)
            .map(|i| Entry {
                path: format!("f{i}"),
                bytes: 1,
            })
            .collect();
        let (first, next) = page(&files, 0);
        assert_eq!(first.len(), FILES_PAGE);
        assert_eq!(next, Some(FILES_PAGE));
        let (rest, next) = page(&files, FILES_PAGE);
        assert_eq!(rest.len(), 3);
        assert_eq!(next, None);
        assert!(page(&files, usize::MAX).0.is_empty());
    }

    #[test]
    fn a_job_was_planned_with_results_when_it_carries_the_collector() {
        let with = json!({"spec": {"template": {"spec": {"initContainers": [
            {"name": "setup"}, {"name": "crucible-results"}]}}}});
        let without =
            json!({"spec": {"template": {"spec": {"initContainers": [{"name": "setup"}]}}}});
        assert!(planned_with_results(&with));
        assert!(!planned_with_results(&without));
        assert!(!planned_with_results(&json!({})));
    }

    #[test]
    fn the_collector_has_ended_once_its_container_terminated() {
        let pod = |state: Value| -> Pod {
            serde_json::from_value(json!({
                "metadata": {"name": "p"},
                "status": {"initContainerStatuses": [
                    {"name": "setup", "image": "i", "imageID": "", "ready": true, "restartCount": 0,
                     "state": {"terminated": {"exitCode": 0}}},
                    {"name": "crucible-results", "image": "i", "imageID": "", "ready": true,
                     "restartCount": 0, "state": state},
                ]},
            }))
            .unwrap()
        };
        assert!(ended(&pod(json!({"running": {}}))).is_none());
        assert_eq!(
            ended(&pod(json!({"terminated": {"exitCode": 137}}))).map(|t| t.exit_code),
            Some(137)
        );
    }
}
