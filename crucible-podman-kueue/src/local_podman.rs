//! Target-side [`HostRuntime`] speaking directly to a local Unix `podman.sock`, `nvidia-smi`, and
//! `canhazgpu` without SSH. Used by `crucible-podman-kueue agent`.

use crate::config::GpuCoordinatorMode;
use crate::gpu_coord::{
    GpuOccupancy, LEASE_LINE_PREFIX, NVIDIA_SMI_PROBE_CMD, canhazgpu_lease_command,
    parse_canhazgpu_queue_depth, parse_canhazgpu_status, parse_nvidia_smi, parse_visible_devices,
    split_nvidia_probe,
};
use crate::hardware::PodmanInfo;
use crate::podman::{
    API_PREFIX, BoxFuture, ContainerInspect, ContainerLogOpts, ExecOpts, ExecResult, GpuLease,
    HostRuntime, PlayKubeReport, PodInspect, PodSummary, RuntimeError, demux_podman_logs,
    encode_query_component, http1_request, parse_podman_info,
};
use http::{Method, StatusCode};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::oneshot;

const LEASE_START_TIMEOUT: Duration = Duration::from_secs(20);

/// Local Podman host configuration for the target-side agent.
#[derive(Debug, Clone)]
pub struct LocalHostConfig {
    pub host_name: String,
    pub podman_socket: PathBuf,
    pub gpu_coordinator: GpuCoordinatorMode,
    pub canhazgpu_bin: String,
}

/// Target-side [`HostRuntime`] talking directly to local `podman.sock`, `nvidia-smi`, and
/// `canhazgpu`.
pub struct LocalPodmanHost {
    cfg: LocalHostConfig,
}

impl LocalPodmanHost {
    pub fn new(cfg: LocalHostConfig) -> Self {
        Self { cfg }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Vec<u8>), RuntimeError> {
        let stream = UnixStream::connect(&self.cfg.podman_socket)
            .await
            .map_err(|e| RuntimeError::Transport {
                host: self.cfg.host_name.clone(),
                reason: format!("connecting to {}: {e}", self.cfg.podman_socket.display()),
            })?;
        http1_request(
            stream,
            &self.cfg.host_name,
            method,
            path,
            content_type,
            body,
        )
        .await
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
                host: self.cfg.host_name.clone(),
                method: method_str,
                path: path.to_string(),
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        Ok(bytes)
    }

    async fn probe_canhazgpu(&self) -> Option<(BTreeSet<u32>, usize)> {
        let status_out = Command::new(&self.cfg.canhazgpu_bin)
            .args(["status", "--json"])
            .output()
            .await
            .ok()?;
        if !status_out.status.success() {
            return None;
        }
        let reserved = parse_canhazgpu_status(&String::from_utf8_lossy(&status_out.stdout));
        let queue_depth = match Command::new(&self.cfg.canhazgpu_bin)
            .args(["queue", "--json"])
            .output()
            .await
        {
            Ok(out) if out.status.success() => {
                parse_canhazgpu_queue_depth(&String::from_utf8_lossy(&out.stdout))
            }
            _ => 0,
        };
        Some((reserved, queue_depth))
    }
}

impl HostRuntime for LocalPodmanHost {
    fn host_name(&self) -> &str {
        &self.cfg.host_name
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
                Duration::from_secs(opts.timeout_secs.clamp(1, 50)),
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
            if self.cfg.gpu_coordinator == GpuCoordinatorMode::None {
                return Ok(GpuOccupancy::default());
            }
            let gpus = match Command::new("sh")
                .args(["-c", NVIDIA_SMI_PROBE_CMD])
                .output()
                .await
            {
                Ok(out) if out.status.success() => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let (gpu_csv, apps_csv) = split_nvidia_probe(&stdout);
                    parse_nvidia_smi(gpu_csv, apps_csv)
                }
                _ => Vec::new(),
            };
            let (canhazgpu_active, canhazgpu_reserved, canhazgpu_queue_depth) = match self
                .cfg
                .gpu_coordinator
            {
                GpuCoordinatorMode::Auto => match self.probe_canhazgpu().await {
                    Some((res, depth)) => (true, res, depth),
                    None => (false, BTreeSet::new(), 0),
                },
                GpuCoordinatorMode::Canhazgpu => match self.probe_canhazgpu().await {
                    Some((res, depth)) => (true, res, depth),
                    None => {
                        return Err(RuntimeError::Transport {
                            host: self.cfg.host_name.clone(),
                            reason: "canhazgpu required by host config but probe failed".into(),
                        });
                    }
                },
                GpuCoordinatorMode::Probe | GpuCoordinatorMode::None => (false, BTreeSet::new(), 0),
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
            if !matches!(
                self.cfg.gpu_coordinator,
                GpuCoordinatorMode::Auto | GpuCoordinatorMode::Canhazgpu
            ) {
                return Ok(None);
            }
            if self.cfg.gpu_coordinator == GpuCoordinatorMode::Auto
                && self.probe_canhazgpu().await.is_none()
            {
                return Ok(None);
            }

            let cmd = canhazgpu_lease_command(&self.cfg.canhazgpu_bin, gpus, deadline_secs, &note);
            let mut child = Command::new("sh")
                .args(["-c", &cmd])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| RuntimeError::Transport {
                    host: self.cfg.host_name.clone(),
                    reason: format!("spawning canhazgpu lease: {e}"),
                })?;

            let stdout = child.stdout.take().ok_or_else(|| RuntimeError::Transport {
                host: self.cfg.host_name.clone(),
                reason: "canhazgpu lease stdout missing".into(),
            })?;
            let stdin = child.stdin.take();

            let mut reader = BufReader::new(stdout).lines();
            let devices_line = tokio::time::timeout(LEASE_START_TIMEOUT, async {
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Some(rest) = line
                        .trim_end_matches(['\r', '\n'])
                        .strip_prefix(LEASE_LINE_PREFIX)
                    {
                        return Ok(rest.to_string());
                    }
                }
                Err(RuntimeError::Transport {
                    host: self.cfg.host_name.clone(),
                    reason: "canhazgpu lease exited before reporting GPU indices".into(),
                })
            })
            .await
            .map_err(|_| RuntimeError::Transport {
                host: self.cfg.host_name.clone(),
                reason: "timed out waiting for canhazgpu lease".into(),
            })??;

            let gpu_indices =
                parse_visible_devices(&devices_line).map_err(|reason| RuntimeError::Transport {
                    host: self.cfg.host_name.clone(),
                    reason,
                })?;

            let expired = Arc::new(AtomicBool::new(false));
            let expired_flag = expired.clone();
            let (release_tx, release_rx) = oneshot::channel::<()>();
            tokio::spawn(async move {
                let _stdin = stdin;
                tokio::select! {
                    _ = release_rx => {
                        drop(_stdin);
                        let _ = child.wait().await;
                    }
                    _ = child.wait() => {
                        expired_flag.store(true, Ordering::Release);
                    }
                }
            });

            Ok(Some(GpuLease::from_handle(
                gpu_indices,
                expired,
                release_tx,
            )))
        })
    }
}
