//! Local loopback TCP or Unix-socket bridge for `crux rex-attach`: lets a local Rex client
//! connect to a remote Rex server through the controller's authenticated `/api/rex` or
//! `/api/runs/{id}/rex` WebSocket tunnel without cluster kubeconfig access.
//!
//! Local hop hardening:
//! - TCP listeners refuse non-loopback bind addresses and reject initial HTTP requests carrying
//!   an `Origin` header (browser CSWSH) or a non-loopback `Host` header (DNS rebinding).
//! - Unix-socket listeners (`--local unix:///path`) create a `0700` parent dir and `0600` socket.

use crate::config::Config;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};

const CHUNK_SIZE: usize = 16 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

const FORBIDDEN_RESPONSE: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: 39\r\n\r\nrejected by crux rex-attach local guard";

#[derive(Debug, thiserror::Error)]
pub enum RexAttachError {
    #[error("controller url {url:?} must start with http:// or https://")]
    UnsupportedScheme { url: String },
    #[error("invalid auth header {name:?}: {source}")]
    InvalidHeader {
        name: &'static str,
        source: tokio_tungstenite::tungstenite::http::header::InvalidHeaderValue,
    },
    #[error("--local {addr:?} must bind a loopback IP (127.0.0.1 / ::1) or unix:// path")]
    NonLoopbackBind { addr: String },
    #[error("unix socket path in {addr:?} must not be empty")]
    EmptyUnixPath { addr: String },
    #[error("local rex-attach guard rejected connection: {reason}")]
    LocalGuardRejected { reason: &'static str },
}

#[derive(Debug, clap::Args)]
pub struct RexAttachArgs {
    #[arg(
        help = "Optional running run identifier to tunnel directly to (`/api/runs/{id}/rex`). Omit to connect to the controller's persistent Rex host (`/api/rex`) where every live workflow appears dynamically as a session."
    )]
    pub run_id: Option<String>,
    #[arg(
        long,
        default_value = "127.0.0.1:17297",
        help = "Local loopback TCP bind (`127.0.0.1:17297`, `127.0.0.1:0`) or Unix socket (`unix:///path/to/rex.sock`, created `0600` in a `0700` dir)."
    )]
    pub local: String,
    #[arg(long, help = "Print the bound local endpoint as JSON on startup.")]
    pub json: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum LocalBind {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

fn parse_local_bind(raw: &str) -> Result<LocalBind, RexAttachError> {
    if let Some(path) = raw.strip_prefix("unix://") {
        #[cfg(unix)]
        {
            if path.is_empty() {
                return Err(RexAttachError::EmptyUnixPath {
                    addr: raw.to_owned(),
                });
            }
            return Ok(LocalBind::Unix(PathBuf::from(path)));
        }
        #[cfg(not(unix))]
        {
            return Err(RexAttachError::NonLoopbackBind {
                addr: raw.to_owned(),
            });
        }
    }
    let addr: SocketAddr = raw.parse().map_err(|_| RexAttachError::NonLoopbackBind {
        addr: raw.to_owned(),
    })?;
    if !addr.ip().is_loopback() {
        return Err(RexAttachError::NonLoopbackBind {
            addr: raw.to_owned(),
        });
    }
    Ok(LocalBind::Tcp(addr))
}

pub fn ws_url(base_url: &str, run_id: Option<&str>) -> Result<String, RexAttachError> {
    let trimmed = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(RexAttachError::UnsupportedScheme {
            url: base_url.to_owned(),
        });
    };
    match run_id {
        Some(id) => Ok(format!("{ws_base}/api/runs/{id}/rex")),
        None => Ok(format!("{ws_base}/api/rex")),
    }
}

pub async fn run(cfg: &Config, args: &RexAttachArgs) -> Result<()> {
    let url = ws_url(&cfg.url, args.run_id.as_deref())?;
    let bind = parse_local_bind(&args.local)?;
    let headers = cfg.auth.headers();

    match bind {
        LocalBind::Tcp(addr) => {
            let listener = TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding local rex-attach listener on {addr}"))?;
            let bound = listener
                .local_addr()
                .context("reading bound local address")?;
            let endpoint = format!("http://{bound}");
            announce(&args.run_id, &endpoint, &url, args.json);

            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    accepted = listener.accept() => {
                        let (tcp, _peer) = accepted.context("accepting local rex connection")?;
                        let url = url.clone();
                        let headers = headers.clone();
                        tokio::spawn(async move {
                            if let Err(e) = proxy_tcp_connection(tcp, bound, &url, &headers).await {
                                eprintln!("crux rex-attach: connection closed: {e:#}");
                            }
                        });
                    }
                }
            }
        }
        #[cfg(unix)]
        LocalBind::Unix(path) => {
            let listener = bind_private_unix_socket(&path)?;
            let endpoint = format!("unix://{}", path.display());
            announce(&args.run_id, &endpoint, &url, args.json);

            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    accepted = listener.accept() => {
                        let (stream, _peer) = accepted.context("accepting local unix rex connection")?;
                        let url = url.clone();
                        let headers = headers.clone();
                        tokio::spawn(async move {
                            if let Err(e) = proxy_stream_connection(stream, Vec::new(), &url, &headers).await {
                                eprintln!("crux rex-attach: connection closed: {e:#}");
                            }
                        });
                    }
                }
            }
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

fn announce(run_id: &Option<String>, endpoint: &str, url: &str, json: bool) {
    if json {
        let payload = serde_json::json!({
            "run_id": run_id,
            "endpoint": endpoint,
            "upstream": url,
        });
        println!("{payload}");
    } else {
        println!("Forwarding {endpoint} -> {url}");
    }
    let _ = std::io::stdout().flush();
}

#[cfg(unix)]
fn bind_private_unix_socket(path: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt as _;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating unix socket dir {}", parent.display()))?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting 0700 permissions on {}", parent.display()))?;
    }
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("binding unix socket {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 permissions on {}", path.display()))?;
    Ok(listener)
}

fn validate_local_http_head(head: &[u8], bound: SocketAddr) -> Result<(), &'static str> {
    let header_end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(head.len());
    let text = std::str::from_utf8(&head[..header_end]).map_err(|_| "non-utf8 request headers")?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    if request_line.split_whitespace().count() < 3 {
        return Err("malformed HTTP request line");
    }

    let expected_port = bound.port();
    let mut saw_host = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("origin") {
            return Err("browser Origin header rejected");
        }
        if name.eq_ignore_ascii_case("host") {
            saw_host = true;
            if !is_allowed_loopback_host(value, expected_port) {
                return Err("non-loopback Host header rejected");
            }
        }
    }
    if !saw_host {
        return Err("missing Host header");
    }
    Ok(())
}

fn is_allowed_loopback_host(host_header: &str, expected_port: u16) -> bool {
    let lower = host_header.to_ascii_lowercase();
    let allowed = [
        format!("127.0.0.1:{expected_port}"),
        format!("localhost:{expected_port}"),
        format!("[::1]:{expected_port}"),
        "127.0.0.1".to_string(),
        "localhost".to_string(),
        "[::1]".to_string(),
    ];
    allowed.iter().any(|candidate| candidate == &lower)
}

async fn read_initial_http_head(tcp: &mut TcpStream) -> Result<Vec<u8>, &'static str> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HEADER_READ_TIMEOUT;
    loop {
        let n = tokio::time::timeout_at(deadline, tcp.read(&mut chunk))
            .await
            .map_err(|_| "timed out reading HTTP request headers")?
            .map_err(|_| "failed reading HTTP request headers")?;
        if n == 0 {
            return Err("connection closed before HTTP headers completed");
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(buf);
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("HTTP request headers exceeded limit");
        }
    }
}

async fn proxy_tcp_connection(
    mut tcp: TcpStream,
    bound: SocketAddr,
    ws_url: &str,
    headers: &[(&'static str, String)],
) -> Result<()> {
    let initial = match read_initial_http_head(&mut tcp).await {
        Ok(buf) => buf,
        Err(reason) => {
            let _ = tcp.write_all(FORBIDDEN_RESPONSE).await;
            let _ = tcp.shutdown().await;
            return Err(RexAttachError::LocalGuardRejected { reason }.into());
        }
    };
    if let Err(reason) = validate_local_http_head(&initial, bound) {
        let _ = tcp.write_all(FORBIDDEN_RESPONSE).await;
        let _ = tcp.shutdown().await;
        return Err(RexAttachError::LocalGuardRejected { reason }.into());
    }
    proxy_stream_connection(tcp, initial, ws_url, headers).await
}

async fn proxy_stream_connection<S>(
    stream: S,
    initial_bytes: Vec<u8>,
    ws_url: &str,
    headers: &[(&'static str, String)],
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut req = ws_url
        .into_client_request()
        .with_context(|| format!("building websocket request for {ws_url}"))?;
    for (name, value) in headers {
        let header_name = HeaderName::from_static(name);
        let header_val = HeaderValue::from_str(value)
            .map_err(|source| RexAttachError::InvalidHeader { name, source })?;
        req.headers_mut().insert(header_name, header_val);
    }

    let (ws, _resp) = tokio_tungstenite::connect_async(req)
        .await
        .with_context(|| format!("connecting to controller rex tunnel {ws_url}"))?;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut local_rx, mut local_tx) = tokio::io::split(stream);

    if !initial_bytes.is_empty() {
        ws_tx
            .send(Message::Binary(initial_bytes.into()))
            .await
            .context("forwarding initial HTTP request bytes")?;
    }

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
                read = local_rx.read(&mut buf) => match read {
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

    let to_local = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if local_tx.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) | Message::Text(_) | Message::Frame(_) => {}
            }
        }
        let _ = local_tx.shutdown().await;
    };

    tokio::select! {
        () = to_ws => {}
        () = to_local => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_maps_http_and_https_and_rejects_unknown_schemes() {
        assert_eq!(
            ws_url("http://127.0.0.1:8870/", None).expect("http host"),
            "ws://127.0.0.1:8870/api/rex"
        );
        assert_eq!(
            ws_url("https://crucible.example.com", None).expect("https host"),
            "wss://crucible.example.com/api/rex"
        );
        assert_eq!(
            ws_url("http://127.0.0.1:8870/", Some("run-42")).expect("http run"),
            "ws://127.0.0.1:8870/api/runs/run-42/rex"
        );
        assert_eq!(
            ws_url("https://crucible.example.com", Some("run-42")).expect("https run"),
            "wss://crucible.example.com/api/runs/run-42/rex"
        );
        assert!(ws_url("ftp://example.com", None).is_err());
    }

    #[test]
    fn parse_local_bind_accepts_loopback_and_unix_and_rejects_wildcard() {
        assert!(matches!(
            parse_local_bind("127.0.0.1:17297"),
            Ok(LocalBind::Tcp(_))
        ));
        assert!(parse_local_bind("0.0.0.0:17297").is_err());
        assert!(parse_local_bind("192.168.1.5:17297").is_err());
        #[cfg(unix)]
        {
            assert!(matches!(
                parse_local_bind("unix:///tmp/rex-test.sock"),
                Ok(LocalBind::Unix(_))
            ));
            assert!(parse_local_bind("unix://").is_err());
        }
    }

    #[test]
    fn validate_local_http_head_rejects_browser_origin_and_dns_rebinding_host() {
        let bound: SocketAddr = "127.0.0.1:17297".parse().expect("addr");
        assert!(
            validate_local_http_head(
                b"GET /api/control HTTP/1.1\r\nHost: 127.0.0.1:17297\r\n\r\n",
                bound
            )
            .is_ok()
        );
        assert!(
            validate_local_http_head(
                b"GET /api/control HTTP/1.1\r\nHost: 127.0.0.1:17297\r\nOrigin: https://evil.example\r\n\r\n",
                bound
            )
            .is_err()
        );
        assert!(
            validate_local_http_head(
                b"GET /api/control HTTP/1.1\r\nHost: evil.example:17297\r\n\r\n",
                bound
            )
            .is_err()
        );
        assert!(validate_local_http_head(b"GET /api/control HTTP/1.1\r\n\r\n", bound).is_err());
    }

    #[tokio::test]
    async fn proxy_tcp_connection_relays_bytes_bidirectionally_over_websocket() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_addr = ws_listener.local_addr().expect("ws addr");

        let server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.expect("accept ws");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Binary(data) = msg {
                    ws.send(Message::Binary(data)).await.expect("echo");
                }
            }
        });

        let local_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local");
        let local_addr = local_listener.local_addr().expect("local addr");
        let ws_endpoint = format!("ws://{ws_addr}/api/rex");

        let proxy = tokio::spawn(async move {
            let (tcp, _) = local_listener.accept().await.expect("accept local");
            proxy_tcp_connection(
                tcp,
                local_addr,
                &ws_endpoint,
                &[("authorization", "Bearer test".into())],
            )
            .await
            .expect("proxy");
        });

        let mut client = TcpStream::connect(local_addr).await.expect("connect local");
        let req = format!("GET /api/control HTTP/1.1\r\nHost: {local_addr}\r\n\r\n");
        client.write_all(req.as_bytes()).await.expect("write");
        let mut buf = vec![0u8; req.len()];
        client.read_exact(&mut buf).await.expect("read");
        assert_eq!(buf, req.as_bytes());
        drop(client);

        proxy.await.expect("proxy join");
        server.abort();
    }

    #[tokio::test]
    async fn proxy_tcp_connection_rejects_origin_with_403_without_dialing_upstream() {
        let local_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local");
        let local_addr = local_listener.local_addr().expect("local addr");

        let proxy = tokio::spawn(async move {
            let (tcp, _) = local_listener.accept().await.expect("accept local");
            let res = proxy_tcp_connection(tcp, local_addr, "ws://127.0.0.1:1/api/rex", &[]).await;
            assert!(res.is_err());
        });

        let mut client = TcpStream::connect(local_addr).await.expect("connect local");
        let req = format!(
            "GET /api/control HTTP/1.1\r\nHost: {local_addr}\r\nOrigin: https://evil.example\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.expect("write");
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.expect("read");
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 403 Forbidden"));

        proxy.await.expect("proxy join");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_private_unix_socket_sets_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("sub").join("rex.sock");
        let _listener = bind_private_unix_socket(&sock_path).expect("bind unix");

        let dir_mode = std::fs::metadata(sock_path.parent().expect("parent"))
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = std::fs::metadata(&sock_path)
            .expect("sock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);
    }
}
