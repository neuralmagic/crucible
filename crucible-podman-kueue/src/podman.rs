//! Podman Kubernetes-compatibility REST API client over SSH-tunneled `podman.sock` (and a
//! trait [`HostRuntime`] allowing integration tests against a fake far-edge Podman HTTP server).

use crate::config::{GpuCoordinatorMode, HostConfig};
use crate::gpu_coord::{
    GpuOccupancy, NVIDIA_SMI_PROBE_CMD, canhazgpu_lease_command, parse_canhazgpu_queue_depth,
    parse_canhazgpu_status, parse_nvidia_smi, split_nvidia_probe,
};
use crate::hardware::PodmanInfo;
use crate::ssh::{SshError, SshHost, SshLease};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

pub(crate) const API_PREFIX: &str = "/v4.0.0/libpod";

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Ssh(#[from] SshError),
    #[error("Podman HTTP transport error on {host}: {reason}")]
    Transport { host: String, reason: String },
    #[error("Podman API {method} {path} on {host} returned {status}: {body}")]
    Api {
        host: String,
        method: String,
        path: String,
        status: u16,
        body: String,
    },
    #[error("decoding Podman response for {path} on {host}: {reason}")]
    Decode {
        host: String,
        path: String,
        reason: String,
    },
}

impl RuntimeError {
    pub fn retryable(&self) -> bool {
        match self {
            Self::Ssh(_) | Self::Transport { .. } => true,
            Self::Api { status, .. } => *status >= 500 || *status == 429 || *status == 409,
            Self::Decode { .. } => false,
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api { status: 404, .. })
    }
}

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Podman `POST /libpod/play/kube` response summary.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PlayKubeReport {
    #[serde(rename = "Pods", default, deserialize_with = "null_default")]
    pub pods: Vec<PlayKubePod>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PlayKubePod {
    #[serde(rename = "ID", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "Containers", default, deserialize_with = "null_default")]
    pub containers: Vec<String>,
    #[serde(rename = "ContainerErrors", default, deserialize_with = "null_default")]
    pub container_errors: Vec<String>,
}

/// Summary of a Podman pod from `GET /libpod/pods/json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PodSummary {
    #[serde(rename = "Id", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "Name", default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "Status", default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(rename = "Labels", default, deserialize_with = "null_default")]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "Containers", default, deserialize_with = "null_default")]
    pub containers: Vec<PodListContainer>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PodListContainer {
    #[serde(rename = "Id", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "Names", default, deserialize_with = "null_default")]
    pub names: String,
    #[serde(rename = "Status", default, deserialize_with = "null_default")]
    pub status: String,
}

/// Detailed pod inspection from `GET /libpod/pods/{name}/json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PodInspect {
    #[serde(rename = "Id", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "Name", default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "State", default, deserialize_with = "null_default")]
    pub state: String,
    #[serde(rename = "Labels", default, deserialize_with = "null_default")]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "Containers", default, deserialize_with = "null_default")]
    pub containers: Vec<PodInspectContainer>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PodInspectContainer {
    #[serde(rename = "Id", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "Name", default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "State", default, deserialize_with = "null_default")]
    pub state: String,
}

/// Detailed container inspection from `GET /libpod/containers/{id}/json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ContainerInspect {
    #[serde(rename = "Id", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "Name", default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "ImageName", default, deserialize_with = "null_default")]
    pub image_name: String,
    #[serde(rename = "State", default, deserialize_with = "null_default")]
    pub state: ContainerState,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ContainerState {
    #[serde(rename = "Status", default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(rename = "Running", default, deserialize_with = "null_default")]
    pub running: bool,
    #[serde(rename = "ExitCode", default, deserialize_with = "null_default")]
    pub exit_code: i32,
    #[serde(rename = "OOMKilled", default, deserialize_with = "null_default")]
    pub oom_killed: bool,
    #[serde(rename = "Error", default, deserialize_with = "null_default")]
    pub error: String,
    #[serde(rename = "StartedAt", default, deserialize_with = "null_default")]
    pub started_at: String,
    #[serde(rename = "FinishedAt", default, deserialize_with = "null_default")]
    pub finished_at: String,
}

/// Options for fetching container logs.
#[derive(Debug, Clone, Default)]
pub struct ContainerLogOpts {
    pub tail: Option<i64>,
    pub since: Option<String>,
    pub timestamps: bool,
}

/// Options for executing a command inside a running container.
#[derive(Debug, Clone)]
pub struct ExecOpts {
    pub command: Vec<String>,
    pub working_dir: Option<String>,
    pub timeout_secs: u64,
}

/// Output and exit code of a container exec invocation.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub output: Vec<u8>,
}

/// Active GPU reservation lease held for a running workload.
pub struct GpuLease {
    pub gpu_indices: Vec<u32>,
    inner: Option<SshLease>,
    expired: Option<Arc<std::sync::atomic::AtomicBool>>,
    _release_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl GpuLease {
    pub fn synthetic(gpu_indices: Vec<u32>) -> Self {
        Self {
            gpu_indices,
            inner: None,
            expired: None,
            _release_tx: None,
        }
    }

    pub fn synthetic_with_expiry(
        gpu_indices: Vec<u32>,
        expired: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            gpu_indices,
            inner: None,
            expired: Some(expired),
            _release_tx: None,
        }
    }

    pub fn from_handle(
        gpu_indices: Vec<u32>,
        expired: Arc<std::sync::atomic::AtomicBool>,
        release_tx: tokio::sync::oneshot::Sender<()>,
    ) -> Self {
        Self {
            gpu_indices,
            inner: None,
            expired: Some(expired),
            _release_tx: Some(release_tx),
        }
    }

    pub fn from_ssh(lease: SshLease) -> Self {
        Self {
            gpu_indices: lease.gpu_indices.clone(),
            inner: Some(lease),
            expired: None,
            _release_tx: None,
        }
    }

    pub fn is_expired(&self) -> bool {
        if let Some(ssh) = &self.inner {
            return ssh.is_expired();
        }
        self.expired
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Remote Podman host abstraction used by the scheduler and MCP server.
pub trait HostRuntime: Send + Sync {
    fn host_name(&self) -> &str;
    fn info(&self) -> BoxFuture<'_, Result<PodmanInfo, RuntimeError>>;
    fn play_kube(&self, manifest: &Value) -> BoxFuture<'_, Result<PlayKubeReport, RuntimeError>>;
    fn list_pods(
        &self,
        label_filters: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Vec<PodSummary>, RuntimeError>>;
    fn inspect_pod(&self, name: &str) -> BoxFuture<'_, Result<Option<PodInspect>, RuntimeError>>;
    fn stop_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>>;
    fn start_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>>;
    fn remove_pod(&self, name: &str, force: bool) -> BoxFuture<'_, Result<(), RuntimeError>>;
    fn inspect_container(&self, id: &str) -> BoxFuture<'_, Result<ContainerInspect, RuntimeError>>;
    fn container_logs(
        &self,
        id: &str,
        opts: ContainerLogOpts,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>>;
    fn container_archive(
        &self,
        id: &str,
        path: &str,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>>;
    fn exec_container(
        &self,
        id: &str,
        opts: ExecOpts,
    ) -> BoxFuture<'_, Result<ExecResult, RuntimeError>>;
    fn probe_gpu_occupancy(&self) -> BoxFuture<'_, Result<GpuOccupancy, RuntimeError>>;
    fn acquire_gpu_lease(
        &self,
        gpus: u32,
        deadline_secs: u64,
        note: &str,
    ) -> BoxFuture<'_, Result<Option<GpuLease>, RuntimeError>>;
}

pub fn demux_podman_logs(raw: &[u8]) -> Vec<u8> {
    if raw.len() < 8 {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos + 8 <= raw.len() {
        let stream_type = raw[pos];
        if !matches!(stream_type, 0..=2)
            || raw[pos + 1] != 0
            || raw[pos + 2] != 0
            || raw[pos + 3] != 0
        {
            if pos == 0 {
                return raw.to_vec();
            }
            out.extend_from_slice(&raw[pos..]);
            return out;
        }
        let len =
            u32::from_be_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
        pos += 8;
        if pos + len > raw.len() {
            out.extend_from_slice(&raw[pos..]);
            break;
        }
        out.extend_from_slice(&raw[pos..pos + len]);
        pos += len;
    }
    out
}

pub async fn http1_request<S>(
    stream: S,
    host_name: &str,
    method: Method,
    path: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Result<(StatusCode, Vec<u8>), RuntimeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| RuntimeError::Transport {
            host: host_name.to_string(),
            reason: e.to_string(),
        })?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "podman http1 connection closed");
        }
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("Host", "localhost");
    if let Some(ct) = content_type {
        builder = builder.header("Content-Type", ct);
    }
    let req = builder
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| RuntimeError::Transport {
            host: host_name.to_string(),
            reason: e.to_string(),
        })?;

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| RuntimeError::Transport {
            host: host_name.to_string(),
            reason: e.to_string(),
        })?;
    let status = resp.status();
    let collected = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| RuntimeError::Transport {
            host: host_name.to_string(),
            reason: e.to_string(),
        })?
        .to_bytes()
        .to_vec();
    Ok((status, collected))
}

pub(crate) fn parse_podman_info(host: &str, body: &[u8]) -> Result<PodmanInfo, RuntimeError> {
    let v: Value = serde_json::from_slice(body).map_err(|e| RuntimeError::Decode {
        host: host.to_string(),
        path: format!("{API_PREFIX}/info"),
        reason: e.to_string(),
    })?;
    let cpus = v
        .pointer("/host/cpus")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(1);
    let mem_total_bytes = v
        .pointer("/host/memTotal")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let podman_version = v
        .pointer("/version/Version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let os = v
        .pointer("/host/os")
        .and_then(Value::as_str)
        .unwrap_or("linux")
        .to_string();
    let arch = v
        .pointer("/host/arch")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(PodmanInfo {
        cpus,
        mem_total_bytes,
        podman_version,
        os,
        arch,
    })
}

pub(crate) fn encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Production [`HostRuntime`] speaking Podman's libpod REST API over an SSH `direct-streamlocal`
/// tunnel to `podman.sock`.
pub struct SshPodmanHost {
    ssh: Arc<SshHost>,
}

impl SshPodmanHost {
    pub fn new(config: HostConfig) -> Self {
        Self {
            ssh: Arc::new(SshHost::new(config)),
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Vec<u8>), RuntimeError> {
        let stream = self.ssh.open_podman_stream().await?;
        http1_request(stream, self.host_name(), method, path, content_type, body).await
    }

    async fn call_ok(
        &self,
        method: Method,
        path: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, RuntimeError> {
        let method_str = method.to_string();
        let (status, bytes) = self.call(method, path, content_type, body).await?;
        if !status.is_success() {
            return Err(RuntimeError::Api {
                host: self.host_name().to_string(),
                method: method_str,
                path: path.to_string(),
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        Ok(bytes)
    }

    async fn probe_canhazgpu(&self) -> Option<(std::collections::BTreeSet<u32>, usize)> {
        let bin = &self.ssh.config().canhazgpu_bin;
        let status_out = self.ssh.exec(&format!("{bin} status --json")).await.ok()?;
        if status_out.exit_code != Some(0) {
            return None;
        }
        let reserved = parse_canhazgpu_status(&status_out.stdout);
        let queue_depth = match self.ssh.exec(&format!("{bin} queue --json")).await {
            Ok(out) if out.exit_code == Some(0) => parse_canhazgpu_queue_depth(&out.stdout),
            _ => 0,
        };
        Some((reserved, queue_depth))
    }
}

impl HostRuntime for SshPodmanHost {
    fn host_name(&self) -> &str {
        &self.ssh.config().name
    }

    fn info(&self) -> BoxFuture<'_, Result<PodmanInfo, RuntimeError>> {
        Box::pin(async move {
            let path = format!("{API_PREFIX}/info");
            let bytes = self.call_ok(Method::GET, &path, None, Vec::new()).await?;
            parse_podman_info(self.host_name(), &bytes)
        })
    }

    fn play_kube(&self, manifest: &Value) -> BoxFuture<'_, Result<PlayKubeReport, RuntimeError>> {
        let body = serde_json::to_vec(manifest).unwrap_or_default();
        Box::pin(async move {
            let path = format!("{API_PREFIX}/play/kube?start=true");
            let bytes = self
                .call_ok(Method::POST, &path, Some("application/json"), body)
                .await?;
            serde_json::from_slice(&bytes).map_err(|e| RuntimeError::Decode {
                host: self.host_name().to_string(),
                path,
                reason: e.to_string(),
            })
        })
    }

    fn list_pods(
        &self,
        label_filters: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Vec<PodSummary>, RuntimeError>> {
        Box::pin(async move {
            let path = if label_filters.is_empty() {
                format!("{API_PREFIX}/pods/json")
            } else {
                let labels: Vec<String> = label_filters
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                let filter_json = serde_json::json!({ "label": labels }).to_string();
                format!(
                    "{API_PREFIX}/pods/json?filters={}",
                    encode_query_component(&filter_json)
                )
            };
            let bytes = self.call_ok(Method::GET, &path, None, Vec::new()).await?;
            if bytes.is_empty() || bytes == b"null" {
                return Ok(Vec::new());
            }
            serde_json::from_slice(&bytes).map_err(|e| RuntimeError::Decode {
                host: self.host_name().to_string(),
                path,
                reason: e.to_string(),
            })
        })
    }

    fn inspect_pod(&self, name: &str) -> BoxFuture<'_, Result<Option<PodInspect>, RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let path = format!("{API_PREFIX}/pods/{}/json", encode_query_component(&name));
            let (status, bytes) = self.call(Method::GET, &path, None, Vec::new()).await?;
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(RuntimeError::Api {
                    host: self.host_name().to_string(),
                    method: "GET".into(),
                    path,
                    status: status.as_u16(),
                    body: String::from_utf8_lossy(&bytes).into_owned(),
                });
            }
            let parsed = serde_json::from_slice(&bytes).map_err(|e| RuntimeError::Decode {
                host: self.host_name().to_string(),
                path,
                reason: e.to_string(),
            })?;
            Ok(Some(parsed))
        })
    }

    fn stop_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let path = format!("{API_PREFIX}/pods/{}/stop", encode_query_component(&name));
            let (status, bytes) = self.call(Method::POST, &path, None, Vec::new()).await?;
            if status.is_success()
                || status == StatusCode::NOT_MODIFIED
                || status == StatusCode::NOT_FOUND
            {
                return Ok(());
            }
            Err(RuntimeError::Api {
                host: self.host_name().to_string(),
                method: "POST".into(),
                path,
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            })
        })
    }

    fn start_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let path = format!("{API_PREFIX}/pods/{}/start", encode_query_component(&name));
            let (status, bytes) = self.call(Method::POST, &path, None, Vec::new()).await?;
            if status.is_success() || status == StatusCode::NOT_MODIFIED {
                return Ok(());
            }
            Err(RuntimeError::Api {
                host: self.host_name().to_string(),
                method: "POST".into(),
                path,
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            })
        })
    }

    fn remove_pod(&self, name: &str, force: bool) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let path = format!(
                "{API_PREFIX}/pods/{}?force={force}",
                encode_query_component(&name)
            );
            let (status, bytes) = self.call(Method::DELETE, &path, None, Vec::new()).await?;
            if status.is_success() || status == StatusCode::NOT_FOUND {
                return Ok(());
            }
            Err(RuntimeError::Api {
                host: self.host_name().to_string(),
                method: "DELETE".into(),
                path,
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            })
        })
    }

    fn inspect_container(&self, id: &str) -> BoxFuture<'_, Result<ContainerInspect, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let path = format!(
                "{API_PREFIX}/containers/{}/json",
                encode_query_component(&id)
            );
            let bytes = self.call_ok(Method::GET, &path, None, Vec::new()).await?;
            serde_json::from_slice(&bytes).map_err(|e| RuntimeError::Decode {
                host: self.host_name().to_string(),
                path,
                reason: e.to_string(),
            })
        })
    }

    fn container_logs(
        &self,
        id: &str,
        opts: ContainerLogOpts,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut query = vec!["stdout=true".to_string(), "stderr=true".to_string()];
            if opts.timestamps {
                query.push("timestamps=true".into());
            }
            if let Some(tail) = opts.tail {
                query.push(format!("tail={tail}"));
            }
            if let Some(since) = opts.since {
                query.push(format!("since={}", encode_query_component(&since)));
            }
            let path = format!(
                "{API_PREFIX}/containers/{}/logs?{}",
                encode_query_component(&id),
                query.join("&")
            );
            let bytes = self.call_ok(Method::GET, &path, None, Vec::new()).await?;
            Ok(demux_podman_logs(&bytes))
        })
    }

    fn container_archive(
        &self,
        id: &str,
        archive_path: &str,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>> {
        let id = id.to_string();
        let archive_path = archive_path.to_string();
        Box::pin(async move {
            let path = format!(
                "{API_PREFIX}/containers/{}/archive?path={}",
                encode_query_component(&id),
                encode_query_component(&archive_path)
            );
            self.call_ok(Method::GET, &path, None, Vec::new()).await
        })
    }

    fn exec_container(
        &self,
        id: &str,
        opts: ExecOpts,
    ) -> BoxFuture<'_, Result<ExecResult, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut create_body = serde_json::json!({
                "AttachStdout": true,
                "AttachStderr": true,
                "Tty": false,
                "Cmd": opts.command,
            });
            if let Some(wd) = opts.working_dir
                && let Some(m) = create_body.as_object_mut()
            {
                m.insert("WorkingDir".into(), Value::String(wd));
            }
            let create_path = format!(
                "{API_PREFIX}/containers/{}/exec",
                encode_query_component(&id)
            );
            let created_bytes = self
                .call_ok(
                    Method::POST,
                    &create_path,
                    Some("application/json"),
                    serde_json::to_vec(&create_body).unwrap_or_default(),
                )
                .await?;
            let created: Value =
                serde_json::from_slice(&created_bytes).map_err(|e| RuntimeError::Decode {
                    host: self.host_name().to_string(),
                    path: create_path,
                    reason: e.to_string(),
                })?;
            let exec_id = created
                .get("Id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RuntimeError::Decode {
                    host: self.host_name().to_string(),
                    path: "exec".into(),
                    reason: "missing Id in exec create response".into(),
                })?
                .to_string();

            let start_path = format!(
                "{API_PREFIX}/exec/{}/start",
                encode_query_component(&exec_id)
            );
            let start_body = serde_json::to_vec(&serde_json::json!({
                "Detach": false,
                "Tty": false,
            }))
            .unwrap_or_default();
            let raw_out = tokio::time::timeout(
                std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 50)),
                self.call_ok(
                    Method::POST,
                    &start_path,
                    Some("application/json"),
                    start_body,
                ),
            )
            .await
            .map_err(|_| RuntimeError::Transport {
                host: self.host_name().to_string(),
                reason: "container exec timed out".into(),
            })??;
            let output = demux_podman_logs(&raw_out);

            let inspect_path = format!(
                "{API_PREFIX}/exec/{}/json",
                encode_query_component(&exec_id)
            );
            let inspect_bytes = self
                .call_ok(Method::GET, &inspect_path, None, Vec::new())
                .await?;
            let inspected: Value =
                serde_json::from_slice(&inspect_bytes).map_err(|e| RuntimeError::Decode {
                    host: self.host_name().to_string(),
                    path: inspect_path,
                    reason: e.to_string(),
                })?;
            let exit_code = inspected
                .get("ExitCode")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok())
                .unwrap_or(0);
            Ok(ExecResult { exit_code, output })
        })
    }

    fn probe_gpu_occupancy(&self) -> BoxFuture<'_, Result<GpuOccupancy, RuntimeError>> {
        Box::pin(async move {
            let mode = self.ssh.config().gpu_coordinator;
            if mode == GpuCoordinatorMode::None {
                return Ok(GpuOccupancy::default());
            }
            let gpus = match self.ssh.exec(NVIDIA_SMI_PROBE_CMD).await {
                Ok(out) if out.exit_code == Some(0) => {
                    let (gpu_csv, apps_csv) = split_nvidia_probe(&out.stdout);
                    parse_nvidia_smi(gpu_csv, apps_csv)
                }
                _ => Vec::new(),
            };
            let (canhazgpu_active, canhazgpu_reserved, canhazgpu_queue_depth) = match mode {
                GpuCoordinatorMode::Auto => match self.probe_canhazgpu().await {
                    Some((res, depth)) => (true, res, depth),
                    None => (false, Default::default(), 0),
                },
                GpuCoordinatorMode::Canhazgpu => match self.probe_canhazgpu().await {
                    Some((res, depth)) => (true, res, depth),
                    None => {
                        return Err(RuntimeError::Ssh(SshError::Exec {
                            host: self.host_name().to_string(),
                            code: None,
                            stderr: "canhazgpu required by host config but probe failed".into(),
                        }));
                    }
                },
                GpuCoordinatorMode::Probe | GpuCoordinatorMode::None => {
                    (false, Default::default(), 0)
                }
            };
            Ok(GpuOccupancy {
                gpus,
                canhazgpu_active,
                canhazgpu_reserved,
                canhazgpu_queue_depth,
            })
        })
    }

    fn acquire_gpu_lease(
        &self,
        gpus: u32,
        deadline_secs: u64,
        note: &str,
    ) -> BoxFuture<'_, Result<Option<GpuLease>, RuntimeError>> {
        let note = note.to_string();
        Box::pin(async move {
            if gpus == 0 {
                return Ok(None);
            }
            let mode = self.ssh.config().gpu_coordinator;
            if !matches!(
                mode,
                GpuCoordinatorMode::Auto | GpuCoordinatorMode::Canhazgpu
            ) {
                return Ok(None);
            }
            if mode == GpuCoordinatorMode::Auto && self.probe_canhazgpu().await.is_none() {
                return Ok(None);
            }
            let cmd = canhazgpu_lease_command(
                &self.ssh.config().canhazgpu_bin,
                gpus,
                deadline_secs,
                &note,
            );
            let lease = self.ssh.open_canhazgpu_lease(&cmd).await?;
            Ok(Some(GpuLease::from_ssh(lease)))
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::podman::*;

    #[test]
    fn podman_multiplexed_log_frames_are_demuxed_cleanly() {
        let mut framed = Vec::new();
        let line1 = b"hello stdout\n";
        framed.extend_from_slice(&[1, 0, 0, 0]);
        framed.extend_from_slice(&(line1.len() as u32).to_be_bytes());
        framed.extend_from_slice(line1);
        let line2 = b"err line\n";
        framed.extend_from_slice(&[2, 0, 0, 0]);
        framed.extend_from_slice(&(line2.len() as u32).to_be_bytes());
        framed.extend_from_slice(line2);

        assert_eq!(demux_podman_logs(&framed), b"hello stdout\nerr line\n");
    }

    #[test]
    fn unframed_tty_logs_pass_through_unchanged() {
        let raw = b"plain tty output\n";
        assert_eq!(demux_podman_logs(raw), raw);
    }
}
