//! Authenticated WebSocket-to-Rex TCP/Unix tunnels for live workflow attach.
//!
//! Authorization is fail-closed:
//! - `/api/runs/{run_id}/rex` requires a non-anonymous caller authorized by Cedar on that specific
//!   run (platform operator or launch owner/team via `decide_launch_update`).
//! - `/api/rex` connects platform operators to the controller's loopback Rex server and isolates
//!   non-operator callers onto a dedicated per-principal Unix socket so users never see another
//!   user's sessions.

use crate::api::state::{ApiError, ApiState, ErrorBody};
use crate::authz::Caller;
use crate::authz::action::{Action, ResourceType, Verb};
use crate::authz::decision::Resource;
use crate::launches::api::playbook_runs::LaunchUpdate;
use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const CHUNK_SIZE: usize = 16 * 1024;
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

fn refuse_anonymous() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody::new(
            "anonymous callers may not attach to live Rex sessions",
        )),
    )
        .into_response()
}

fn per_user_socket_path(scratch_dir: &Path, principal: &str) -> PathBuf {
    let digest = Sha256::digest(principal.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    scratch_dir.join("rex-users").join(hex).join("server.sock")
}

async fn ensure_per_user_rex_socket(sock: &Path) -> Result<tokio::net::UnixStream, String> {
    if let Ok(stream) = tokio::net::UnixStream::connect(sock).await {
        return Ok(stream);
    }
    let dir = sock
        .parent()
        .ok_or_else(|| "per-user rex socket has no parent directory".to_string())?;
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("creating per-user rex dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await;
    }
    let endpoint = format!("unix://{}", sock.display());
    let out = tokio::process::Command::new("rex")
        .args(["-S", &endpoint, "server", "start"])
        .output()
        .await
        .map_err(|e| format!("starting per-user rex server: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("per-user rex server start failed: {stderr}"));
    }
    tokio::net::UnixStream::connect(sock)
        .await
        .map_err(|e| format!("connecting to per-user rex socket: {e}"))
}

async fn authorize_run_rex(
    state: &ApiState,
    caller: &Caller,
    issue_key: Option<&str>,
    path: &str,
) -> Result<Option<Response>, ApiError> {
    if caller.subject_principal().is_none() {
        return Ok(Some(refuse_anonymous()));
    }
    let platform = Resource::platform(ResourceType::Issue, path);
    if crate::authz::guard::is_operator(caller)
        && crate::authz::owner::may(state, caller, Verb::Update, &platform)
    {
        return Ok(None);
    }
    if let Some(key) = issue_key {
        match crate::launches::api::playbook_runs::decide_launch_update(state, caller, key).await? {
            LaunchUpdate::Allowed => return Ok(None),
            LaunchUpdate::Refused(refusal) => return Ok(Some(refusal.into_response())),
            LaunchUpdate::NoLaunch => {}
        }
    }
    let action = Action {
        resource: ResourceType::Run,
        verb: Verb::Update,
    };
    match crate::authz::owner::decide(state, caller, action, &platform).await {
        Ok(_) => Ok(None),
        Err(denied) => Ok(Some(denied.into_response())),
    }
}

pub(crate) async fn rex_host_response(
    state: &ApiState,
    caller: &Caller,
    path: &str,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(subject) = caller.subject_principal() else {
        return refuse_anonymous();
    };
    let principal = subject.to_string();
    let platform = Resource::platform(ResourceType::Issue, path);
    if crate::authz::guard::is_operator(caller)
        && crate::authz::owner::may(state, caller, Verb::Update, &platform)
    {
        let addr = SocketAddr::from(([127, 0, 0, 1], state.rex_port));
        let stream = match tokio::net::TcpStream::connect(addr).await {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(ErrorBody::new(format!(
                        "connecting to controller rex server on {addr}: {e}"
                    ))),
                )
                    .into_response();
            }
        };
        return ws.on_upgrade(move |socket| async move {
            tracing::info!(%addr, %principal, "controller rex host tunnel connected");
            bridge_ws_to_stream(socket, stream).await;
        });
    }

    let sock = per_user_socket_path(&state.scratch_dir, &principal);
    let stream = match ensure_per_user_rex_socket(&sock).await {
        Ok(s) => s,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, Json(ErrorBody::new(e))).into_response();
        }
    };
    ws.on_upgrade(move |socket| async move {
        tracing::info!(%principal, "per-user rex host tunnel connected");
        bridge_ws_to_stream(socket, stream).await;
    })
}

pub(crate) async fn rex_tunnel_response(
    state: &ApiState,
    caller: &Caller,
    run_id: &str,
    path: &str,
    ws: WebSocketUpgrade,
) -> Response {
    if caller.subject_principal().is_none() {
        return refuse_anonymous();
    }

    let run = match crate::runs::store::get_run(state.db.pool(), run_id).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorBody::new(format!("run not found: {run_id}"))),
            )
                .into_response();
        }
        Err(e) => {
            return ApiError::Internal(e.context(format!("reading run {run_id}"))).into_response();
        }
    };

    match authorize_run_rex(state, caller, run.issue.as_deref(), path).await {
        Ok(Some(refusal)) => return refusal,
        Ok(None) => {}
        Err(e) => return e.into_response(),
    }

    if run.status != "running" {
        return (
            StatusCode::CONFLICT,
            Json(ErrorBody::new(format!(
                "run {run_id} is not running (status: {})",
                run.status
            ))),
        )
            .into_response();
    }

    if run.pod.as_deref().is_none_or(str::is_empty)
        && crate::runs::local_run::live_session(&state.scratch_dir, run_id).is_some()
    {
        let addr = SocketAddr::from(([127, 0, 0, 1], state.rex_port));
        let stream = match tokio::net::TcpStream::connect(addr).await {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(ErrorBody::new(format!(
                        "connecting to local rex server on {addr}: {e}"
                    ))),
                )
                    .into_response();
            }
        };
        let run_id = run_id.to_owned();
        return ws.on_upgrade(move |socket| async move {
            tracing::info!(%run_id, %addr, "rex tunnel connected (local)");
            bridge_ws_to_stream(socket, stream).await;
        });
    }

    let Some(pod) = run.pod.filter(|p| !p.is_empty()) else {
        return (
            StatusCode::CONFLICT,
            Json(ErrorBody::new(format!(
                "run {run_id} has no reachable runner pod"
            ))),
        )
            .into_response();
    };

    let cluster = if run.location.cluster.is_empty() {
        crate::runs::clusters::HUB_CLUSTER
    } else {
        run.location.cluster.as_str()
    };
    let namespace = run
        .location
        .namespace
        .as_deref()
        .unwrap_or(&state.pod_namespace);

    let client = match state.clusters.client(cluster).await {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody::new(format!(
                    "connecting to cluster {cluster} for rex tunnel: {e:#}"
                ))),
            )
                .into_response();
        }
    };

    let api: kube::Api<k8s_openapi::api::core::v1::Pod> = kube::Api::namespaced(client, namespace);
    let mut pf = match api.portforward(&pod, &[state.rex_port]).await {
        Ok(pf) => pf,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody::new(format!(
                    "port-forwarding pod {namespace}/{pod}:{} for rex tunnel: {e}",
                    state.rex_port
                ))),
            )
                .into_response();
        }
    };

    let Some(stream) = pf.take_stream(state.rex_port) else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(ErrorBody::new(format!(
                "port-forward to {namespace}/{pod}:{} returned no stream",
                state.rex_port
            ))),
        )
            .into_response();
    };

    let run_id = run_id.to_owned();
    let port = state.rex_port;
    ws.on_upgrade(move |socket| async move {
        let _pf = pf;
        tracing::info!(%run_id, %pod, port, "rex tunnel connected");
        bridge_ws_to_stream(socket, stream).await;
    })
}

#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TerminalControl {
    Resize { cols: u16, rows: u16 },
}

pub(crate) async fn tmux_attach_response(
    state: &ApiState,
    caller: &Caller,
    run_id: &str,
    path: &str,
    ws: WebSocketUpgrade,
) -> Response {
    if caller.subject_principal().is_none() {
        return refuse_anonymous();
    }

    let run = match crate::runs::store::get_run(state.db.pool(), run_id).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorBody::new(format!("run not found: {run_id}"))),
            )
                .into_response();
        }
        Err(e) => {
            return ApiError::Internal(e.context(format!("reading run {run_id}"))).into_response();
        }
    };

    match authorize_run_rex(state, caller, run.issue.as_deref(), path).await {
        Ok(Some(refusal)) => return refusal,
        Ok(None) => {}
        Err(e) => return e.into_response(),
    }

    if run.status != "running" {
        return (
            StatusCode::CONFLICT,
            Json(ErrorBody::new(format!(
                "run {run_id} is not running (status: {})",
                run.status
            ))),
        )
            .into_response();
    }

    let Some(pod) = run.pod.filter(|p| !p.is_empty()) else {
        return (
            StatusCode::CONFLICT,
            Json(ErrorBody::new(format!(
                "run {run_id} has no reachable runner pod"
            ))),
        )
            .into_response();
    };

    let cluster = if run.location.cluster.is_empty() {
        crate::runs::clusters::HUB_CLUSTER
    } else {
        run.location.cluster.as_str()
    };
    let namespace = run
        .location
        .namespace
        .as_deref()
        .unwrap_or(&state.pod_namespace);

    let client = match state.clusters.client(cluster).await {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody::new(format!(
                    "connecting to cluster {cluster} for tmux attach: {e:#}"
                ))),
            )
                .into_response();
        }
    };

    let api: kube::Api<k8s_openapi::api::core::v1::Pod> = kube::Api::namespaced(client, namespace);
    let session = format!("crucible-{run_id}");
    let params = kube::api::AttachParams::interactive_tty().container("loop");
    let attached = match api
        .exec(
            &pod,
            [
                "env",
                "TERM=xterm-256color",
                "LANG=C.UTF-8",
                "LC_ALL=C.UTF-8",
                "sh",
                "-c",
                "tmux -u attach-session -t \"$1\" 2>/dev/null || tmux -u attach-session",
                "_",
                &session,
            ],
            &params,
        )
        .await
    {
        Ok(a) => a,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody::new(format!(
                    "attaching tmux tty in pod {namespace}/{pod}: {e}"
                ))),
            )
                .into_response();
        }
    };

    let run_id = run_id.to_owned();
    ws.on_upgrade(move |socket| async move {
        tracing::info!(%run_id, %pod, "tmux attach tty connected");
        bridge_ws_to_attached_tty(socket, attached).await;
    })
}

async fn bridge_ws_to_attached_tty(ws: WebSocket, mut attached: kube::api::AttachedProcess) {
    let Some(mut stdin) = attached.stdin() else {
        return;
    };
    let Some(mut stdout) = attached.stdout() else {
        return;
    };
    let mut resize_tx = attached.terminal_size();
    let (mut ws_tx, mut ws_rx) = ws.split();

    let to_ws = async {
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut ping = tokio::time::interval(WS_PING_INTERVAL);
        ping.tick().await;
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                read = stdout.read(&mut buf) => match read {
                    Ok(0) => {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    Ok(n) => {
                        if ws_tx
                            .send(Message::Binary(buf[..n].to_vec().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    };

    let to_tty = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
                        break;
                    }
                }
                Message::Text(text) => {
                    if let Ok(TerminalControl::Resize { cols, rows }) =
                        serde_json::from_str::<TerminalControl>(&text)
                        && let Some(tx) = resize_tx.as_mut()
                    {
                        let _ = tx
                            .send(kube::api::TerminalSize {
                                width: cols,
                                height: rows,
                            })
                            .await;
                    }
                }
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => {}
            }
        }
        let _ = stdin.shutdown().await;
    };

    tokio::select! {
        () = to_ws => {}
        () = to_tty => {}
    }
    let _ = attached.join().await;
}

pub(crate) async fn bridge_ws_to_stream<S>(ws: WebSocket, upstream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut up_rx, mut up_tx) = tokio::io::split(upstream);

    let to_ws = async {
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut ping = tokio::time::interval(WS_PING_INTERVAL);
        ping.tick().await;
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                read = up_rx.read(&mut buf) => match read {
                    Ok(0) => {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    Ok(n) => {
                        if ws_tx
                            .send(Message::Binary(buf[..n].to_vec().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    };

    let to_upstream = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if up_tx.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) | Message::Text(_) => {}
            }
        }
        let _ = up_tx.shutdown().await;
    };

    tokio::select! {
        () = to_ws => {}
        () = to_upstream => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_user_socket_path_isolates_principals_and_prevents_path_traversal() {
        let base = Path::new("/tmp/scratch");
        let a = per_user_socket_path(base, "user:alice");
        let b = per_user_socket_path(base, "user:bob");
        let hostile = per_user_socket_path(base, "../../etc/passwd");

        assert_ne!(a, b);
        assert!(a.starts_with(base.join("rex-users")));
        assert!(hostile.starts_with(base.join("rex-users")));
        assert!(!hostile.to_string_lossy().contains(".."));
    }

    #[test]
    fn anonymous_refusal_returns_forbidden() {
        let resp = refuse_anonymous();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn terminal_control_parses_resize_message() {
        let ctrl: TerminalControl =
            serde_json::from_str(r#"{"type":"resize","cols":120,"rows":40}"#).expect("resize");
        assert_eq!(
            ctrl,
            TerminalControl::Resize {
                cols: 120,
                rows: 40
            }
        );
    }
}
