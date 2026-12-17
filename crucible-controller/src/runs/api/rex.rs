//! Authenticated WebSocket tunnels for live runner-pod attach (`/api/runs/{run_id}/rex` and
//! `/api/runs/{run_id}/attach`).
//!
//! Authorization is fail-closed: callers must hold `run:attach` on the run under Cedar, pass
//! WebSocket `Origin` validation when browser-authenticated, and every attach attempt is audited.

use crate::api::state::ApiState;
use crate::authz::Caller;
use crate::authz::action::{Action, ResourceType, Verb};
use crate::authz::decision::{Decision, Resource};
use crate::authz::model::Principal;
use crate::response::{ApiError, ErrorBody};
use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const CHUNK_SIZE: usize = 16 * 1024;
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

fn refuse_anonymous() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody::new(
            "anonymous callers may not attach to live run sessions",
        )),
    )
        .into_response()
}

fn refuse_origin(reason: impl Into<String>) -> Response {
    (StatusCode::FORBIDDEN, Json(ErrorBody::new(reason.into()))).into_response()
}

fn parse_origin(raw: &str) -> Option<(&str, String)> {
    let raw = raw.trim();
    let (scheme, rest) = raw
        .strip_prefix("https://")
        .map(|rest| ("https", rest))
        .or_else(|| raw.strip_prefix("http://").map(|rest| ("http", rest)))?;
    let rest = rest.trim_end_matches('/');
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((scheme, rest.to_ascii_lowercase()))
}

fn parse_public_origin(public_url: &str) -> Option<(&str, String)> {
    let trimmed = public_url.trim();
    let (scheme, rest) = trimmed
        .strip_prefix("https://")
        .map(|rest| ("https", rest))
        .or_else(|| trimmed.strip_prefix("http://").map(|rest| ("http", rest)))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some((scheme, authority.to_ascii_lowercase()))
}

fn request_host(headers: &HeaderMap) -> Option<String> {
    if let Some(xfh) = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
    {
        let first = xfh.split(',').next().map(str::trim).unwrap_or_default();
        if !first.is_empty() {
            return Some(first.to_ascii_lowercase());
        }
    }
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_ascii_lowercase)
}

fn check_ws_origin(public_url: Option<&str>, headers: &HeaderMap) -> Option<Response> {
    let origin_header = headers.get(header::ORIGIN);
    let has_cookie = headers.contains_key(header::COOKIE);
    let Some(origin_val) = origin_header else {
        if has_cookie {
            return Some(refuse_origin(
                "cookie-authenticated WebSocket attach requires a same-origin Origin header",
            ));
        }
        return None;
    };
    let Ok(origin_str) = origin_val.to_str() else {
        return Some(refuse_origin("malformed WebSocket Origin header"));
    };
    let Some((scheme, authority)) = parse_origin(origin_str) else {
        return Some(refuse_origin(format!(
            "rejected WebSocket Origin {origin_str:?}"
        )));
    };
    if let Some(public) = public_url
        && let Some((pub_scheme, pub_authority)) = parse_public_origin(public)
        && scheme == pub_scheme
        && authority == pub_authority
    {
        return None;
    }
    if let Some(host) = request_host(headers)
        && authority == host
    {
        return None;
    }
    Some(refuse_origin(format!(
        "cross-origin WebSocket attach rejected for origin {origin_str:?}"
    )))
}

async fn resolve_run_resource(
    state: &ApiState,
    run_id: &str,
    issue_key: Option<&str>,
) -> Result<Resource, ApiError> {
    if let Some(key) = issue_key {
        let owner: Option<Option<String>> =
            sqlx::query_scalar("SELECT owner FROM playbook_launches WHERE key = $1")
                .bind(key)
                .fetch_optional(state.db.pool())
                .await
                .map_err(anyhow::Error::from)?;
        if let Some(owner) = owner {
            return Ok(Resource::new(
                ResourceType::Run,
                run_id,
                Principal::stored(owner.as_deref()),
            ));
        }
    }
    Ok(Resource::platform(ResourceType::Run, run_id))
}

async fn authorize_run_attach(
    state: &ApiState,
    caller: &Caller,
    run_id: &str,
    issue_key: Option<&str>,
) -> Result<Result<(String, Decision), Response>, ApiError> {
    let Some(subject) = caller.subject_principal() else {
        return Ok(Err(refuse_anonymous()));
    };
    let principal = subject.to_string();
    let resource = resolve_run_resource(state, run_id, issue_key).await?;
    match crate::authz::owner::decide_on(state, caller, &resource, Verb::Attach).await {
        Ok(decision) => Ok(Ok((principal, decision))),
        Err(refusal) => Ok(Err(refusal.into_response())),
    }
}

async fn record_attach_audit(
    state: &ApiState,
    caller: &Caller,
    run_id: &str,
    decision: &Decision,
) -> Result<(), ApiError> {
    let action = Action {
        resource: ResourceType::Run,
        verb: Verb::Attach,
    };
    let event = caller.audit_event(action, run_id.to_owned(), true, decision.reason());
    let now = crate::clock::now_rfc3339();
    let mut conn = state
        .db
        .pool()
        .acquire()
        .await
        .map_err(anyhow::Error::from)?;
    crate::authz::store::audit(&mut conn, &event, &now)
        .await
        .map(|_| ())
        .map_err(ApiError::Internal)
}

pub(crate) async fn rex_tunnel_response(
    state: &ApiState,
    caller: &Caller,
    headers: &HeaderMap,
    run_id: &str,
    ws: WebSocketUpgrade,
) -> Response {
    if caller.subject_principal().is_none() {
        return refuse_anonymous();
    }
    if let Some(refusal) = check_ws_origin(state.public_url.as_deref(), headers) {
        return refusal;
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

    let (principal, decision) =
        match authorize_run_attach(state, caller, run_id, run.issue.as_deref()).await {
            Ok(Ok(ok)) => ok,
            Ok(Err(refusal)) => return refusal,
            Err(e) => return e.into_response(),
        };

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

    if state.dispatch.is_local()
        && run.pod.as_deref().is_none_or(str::is_empty)
        && crate::runs::local_run::live_session(&state.scratch_dir, run_id).is_some()
    {
        if let Err(e) = record_attach_audit(state, caller, run_id, &decision).await {
            return e.into_response();
        }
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
            let started = Instant::now();
            tracing::info!(%principal, %run_id, %addr, mux = "rex-local", "run attach connected");
            bridge_ws_to_stream(socket, stream).await;
            tracing::info!(
                %principal,
                %run_id,
                mux = "rex-local",
                duration_ms = started.elapsed().as_millis(),
                "run attach disconnected"
            );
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

    if let Err(e) = record_attach_audit(state, caller, run_id, &decision).await {
        return e.into_response();
    }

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
        let started = Instant::now();
        tracing::info!(%principal, %run_id, %pod, port, mux = "rex", "run attach connected");
        bridge_ws_to_stream(socket, stream).await;
        tracing::info!(
            %principal,
            %run_id,
            %pod,
            mux = "rex",
            duration_ms = started.elapsed().as_millis(),
            "run attach disconnected"
        );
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
    headers: &HeaderMap,
    run_id: &str,
    ws: WebSocketUpgrade,
) -> Response {
    if caller.subject_principal().is_none() {
        return refuse_anonymous();
    }
    if let Some(refusal) = check_ws_origin(state.public_url.as_deref(), headers) {
        return refusal;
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

    let (principal, decision) =
        match authorize_run_attach(state, caller, run_id, run.issue.as_deref()).await {
            Ok(Ok(ok)) => ok,
            Ok(Err(refusal)) => return refusal,
            Err(e) => return e.into_response(),
        };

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

    if let Err(e) = record_attach_audit(state, caller, run_id, &decision).await {
        return e.into_response();
    }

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
        let started = Instant::now();
        tracing::info!(%principal, %run_id, %pod, mux = "tmux", "run attach connected");
        bridge_ws_to_attached_tty(socket, attached).await;
        tracing::info!(
            %principal,
            %run_id,
            %pod,
            mux = "tmux",
            duration_ms = started.elapsed().as_millis(),
            "run attach disconnected"
        );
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
    use axum::http::HeaderValue;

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

    #[test]
    fn ws_origin_allows_cli_without_origin_or_cookie() {
        let headers = HeaderMap::new();
        assert!(check_ws_origin(None, &headers).is_none());
    }

    #[test]
    fn ws_origin_rejects_cookie_without_origin() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("crucible_session=abc"),
        );
        let err = check_ws_origin(None, &headers).expect("must reject");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn ws_origin_rejects_cross_origin_and_null_origin() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            HeaderValue::from_static("crucible.example.com"),
        );
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert_eq!(
            check_ws_origin(Some("https://crucible.example.com"), &headers)
                .expect("cross-origin")
                .status(),
            StatusCode::FORBIDDEN
        );

        headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert_eq!(
            check_ws_origin(Some("https://crucible.example.com"), &headers)
                .expect("null origin")
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn ws_origin_allows_same_host_forwarded_host_and_public_url() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8870"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8870"),
        );
        assert!(check_ws_origin(None, &headers).is_none());

        let mut forwarded = HeaderMap::new();
        forwarded.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8870"));
        forwarded.insert(
            "x-forwarded-host",
            HeaderValue::from_static("crucible.internal, proxy.internal"),
        );
        forwarded.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://crucible.internal"),
        );
        assert!(check_ws_origin(None, &forwarded).is_none());

        let mut pub_headers = HeaderMap::new();
        pub_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8870"));
        pub_headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://crucible.example.com"),
        );
        assert!(check_ws_origin(Some("https://crucible.example.com/app"), &pub_headers).is_none());

        pub_headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://crucible.example.com"),
        );
        assert_eq!(
            check_ws_origin(Some("https://crucible.example.com"), &pub_headers)
                .expect("scheme mismatch")
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}
