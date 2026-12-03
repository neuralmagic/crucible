//! Interactive terminal attach for `crux attach <run_id>`: connects the user's current
//! terminal directly to the controller's authenticated `/api/runs/{run_id}/attach` WebSocket
//! (backed by `tmux` in the runner pod) with raw-mode TTY forwarding and live resize events.

use crate::config::Config;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};

const CHUNK_SIZE: usize = 8 * 1024;
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("controller url {url:?} must start with http:// or https://")]
    UnsupportedScheme { url: String },
    #[error("invalid auth header {name:?}: {source}")]
    InvalidHeader {
        name: &'static str,
        source: tokio_tungstenite::tungstenite::http::header::InvalidHeaderValue,
    },
}

/// Multiplexer backend selection for `crux attach`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum AttachMux {
    #[default]
    Auto,
    Tmux,
    Rex,
}

impl AttachMux {
    fn in_rex_env() -> bool {
        std::env::var_os("REX_BLOCK").is_some_and(|v| !v.is_empty())
            || std::env::var_os("REX_SERVER").is_some_and(|v| !v.is_empty())
    }

    fn resolve_with(self, in_rex: bool) -> ResolvedAttachMux {
        match self {
            Self::Auto => {
                if in_rex {
                    ResolvedAttachMux::Rex
                } else {
                    ResolvedAttachMux::Tmux
                }
            }
            Self::Tmux => ResolvedAttachMux::Tmux,
            Self::Rex => ResolvedAttachMux::Rex,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedAttachMux {
    Tmux,
    Rex,
}

#[derive(Debug, clap::Args)]
pub struct AttachArgs {
    #[arg(help = "Running run identifier to attach to.")]
    pub run_id: String,
    #[arg(
        long,
        value_enum,
        default_value_t = AttachMux::Auto,
        help = "Multiplexer protocol to use (`auto` detects Rex via `REX_BLOCK`/`REX_SERVER`, else `tmux`)."
    )]
    pub mux: AttachMux,
    #[arg(
        long,
        default_value = "127.0.0.1:17297",
        help = "Local loopback TCP bind or `unix://` socket path used when `--mux` resolves to `rex`."
    )]
    pub local: String,
    #[arg(
        long,
        help = "Print the bound local endpoint as JSON when `--mux` resolves to `rex`."
    )]
    pub json: bool,
}

pub fn attach_ws_url(base_url: &str, run_id: &str) -> Result<String, AttachError> {
    let trimmed = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(AttachError::UnsupportedScheme {
            url: base_url.to_owned(),
        });
    };
    Ok(format!("{ws_base}/api/runs/{run_id}/attach"))
}

fn resize_message(cols: u16, rows: u16) -> String {
    serde_json::json!({
        "type": "resize",
        "cols": cols,
        "rows": rows,
    })
    .to_string()
}

#[cfg(unix)]
struct RawModeGuard {
    fd: libc::c_int,
    original: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> Option<Self> {
        let fd = libc::STDIN_FILENO;
        unsafe {
            if libc::isatty(fd) != 1 {
                return None;
            }
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut original) != 0 {
                return None;
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { fd, original })
        }
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(unix)]
fn current_terminal_size() -> Option<(u16, u16)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            Some((ws.ws_col, ws.ws_row))
        } else {
            None
        }
    }
}

#[cfg(not(unix))]
fn current_terminal_size() -> Option<(u16, u16)> {
    None
}

fn should_fallback_to_tmux(err: &tokio_tungstenite::tungstenite::Error) -> bool {
    matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(resp)
            if matches!(resp.status().as_u16(), 200 | 404 | 405 | 409 | 501 | 502 | 503)
    )
}

async fn probe_rex_available(cfg: &Config, run_id: &str) -> Result<bool> {
    let url = crate::rex_attach::ws_url(&cfg.url, run_id)?;
    let mut req = url
        .as_str()
        .into_client_request()
        .with_context(|| format!("building rex probe request for {url}"))?;
    for (name, value) in cfg.auth.headers() {
        let header_name = HeaderName::from_static(name);
        let header_value = HeaderValue::from_str(&value)
            .map_err(|source| AttachError::InvalidHeader { name, source })?;
        req.headers_mut().insert(header_name, header_value);
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((mut ws, _)) => {
            let _ = ws.close(None).await;
            Ok(true)
        }
        Err(err) if should_fallback_to_tmux(&err) => Ok(false),
        Err(err) => Err(err).with_context(|| format!("probing rex websocket at {url}")),
    }
}

pub async fn run(cfg: &Config, args: &AttachArgs) -> Result<()> {
    if args.mux.resolve_with(AttachMux::in_rex_env()) == ResolvedAttachMux::Rex {
        let use_rex = match args.mux {
            AttachMux::Rex => true,
            AttachMux::Auto => probe_rex_available(cfg, &args.run_id).await?,
            AttachMux::Tmux => false,
        };
        if use_rex {
            return crate::rex_attach::run(
                cfg,
                &crate::rex_attach::RexAttachArgs {
                    run_id: args.run_id.clone(),
                    local: args.local.clone(),
                    json: args.json,
                },
            )
            .await;
        }
    }
    let url = attach_ws_url(&cfg.url, &args.run_id)?;
    let headers = cfg.auth.headers();
    let mut req = url
        .as_str()
        .into_client_request()
        .with_context(|| format!("building attach websocket request for {url}"))?;
    for (name, value) in &headers {
        let header_name = HeaderName::from_static(name);
        let header_value = HeaderValue::from_str(value)
            .map_err(|source| AttachError::InvalidHeader { name, source })?;
        req.headers_mut().insert(header_name, header_value);
    }

    let (ws, _resp) = tokio_tungstenite::connect_async(req)
        .await
        .with_context(|| format!("connecting attach websocket to {url}"))?;

    #[cfg(unix)]
    let _raw = RawModeGuard::enter();

    let initial_size = current_terminal_size();
    let (resize_tx, resize_rx) = tokio::sync::mpsc::channel::<(u16, u16)>(4);

    #[cfg(unix)]
    let winch_task = tokio::spawn(async move {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
        {
            while sig.recv().await.is_some() {
                if let Some(size) = current_terminal_size()
                    && resize_tx.send(size).await.is_err()
                {
                    break;
                }
            }
        }
    });

    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; CHUNK_SIZE];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
            if stdin_tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let res = bridge_stdio_to_ws(
        &mut stdin_rx,
        tokio::io::stdout(),
        ws,
        initial_size,
        resize_rx,
    )
    .await;

    #[cfg(unix)]
    winch_task.abort();

    res
}

async fn bridge_stdio_to_ws<W, S>(
    input_rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    mut output: W,
    ws: tokio_tungstenite::WebSocketStream<S>,
    initial_size: Option<(u16, u16)>,
    mut resize_rx: tokio::sync::mpsc::Receiver<(u16, u16)>,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = ws.split();

    if let Some((cols, rows)) = initial_size {
        let _ = ws_tx
            .send(Message::Text(resize_message(cols, rows).into()))
            .await;
    }

    let to_ws = async {
        let mut ping = tokio::time::interval(WS_PING_INTERVAL);
        ping.tick().await;
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                Some((cols, rows)) = resize_rx.recv() => {
                    if ws_tx
                        .send(Message::Text(resize_message(cols, rows).into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                chunk = input_rx.recv() => match chunk {
                    None => {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    Some(data) => {
                        if ws_tx
                            .send(Message::Binary(data.into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    };

    let to_out = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if output.write_all(&data).await.is_err() || output.flush().await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) | Message::Text(_) | Message::Frame(_) => {}
            }
        }
    };

    tokio::select! {
        () = to_ws => {}
        () = to_out => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::attach::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[test]
    fn attach_mux_auto_detects_rex_and_respects_explicit_override() {
        assert_eq!(AttachMux::Auto.resolve_with(false), ResolvedAttachMux::Tmux);
        assert_eq!(AttachMux::Auto.resolve_with(true), ResolvedAttachMux::Rex);
        assert_eq!(AttachMux::Tmux.resolve_with(true), ResolvedAttachMux::Tmux);
        assert_eq!(AttachMux::Rex.resolve_with(false), ResolvedAttachMux::Rex);
    }

    #[test]
    fn attach_ws_url_maps_http_and_https_and_rejects_unknown_schemes() {
        assert_eq!(
            attach_ws_url("http://127.0.0.1:8080/", "run-1").expect("http"),
            "ws://127.0.0.1:8080/api/runs/run-1/attach"
        );
        assert_eq!(
            attach_ws_url("https://crucible.example.com", "run-2").expect("https"),
            "wss://crucible.example.com/api/runs/run-2/attach"
        );
        assert!(attach_ws_url("ftp://example.com", "run-3").is_err());
    }

    #[test]
    fn resize_message_encodes_expected_json() {
        let v: serde_json::Value =
            serde_json::from_str(&resize_message(132, 43)).expect("valid json");
        assert_eq!(v["type"], "resize");
        assert_eq!(v["cols"], 132);
        assert_eq!(v["rows"], 43);
    }

    #[tokio::test]
    async fn bridge_stdio_to_ws_relays_bytes_and_initial_resize() {
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<String>();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("accept ws");
            let mut seen_tx = Some(seen_tx);
            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Text(t) => {
                        if let Some(tx) = seen_tx.take() {
                            let _ = tx.send(t.to_string());
                        }
                    }
                    Message::Binary(b) => {
                        let _ = ws.send(Message::Binary(b)).await;
                        let _ = ws.send(Message::Close(None)).await;
                        break;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        let url = format!("ws://{addr}/api/runs/r1/attach");
        let (ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .expect("connect");

        let (in_tx, mut in_rx) = tokio::sync::mpsc::channel(4);
        let (out_writer, mut out_reader) = tokio::io::duplex(64);
        let (_resize_tx, resize_rx) = tokio::sync::mpsc::channel(4);

        in_tx.send(b"hello tmux".to_vec()).await.expect("send");

        bridge_stdio_to_ws(&mut in_rx, out_writer, ws, Some((100, 30)), resize_rx)
            .await
            .expect("bridge");

        let mut echoed = vec![0u8; 10];
        out_reader.read_exact(&mut echoed).await.expect("read");
        assert_eq!(&echoed, b"hello tmux");

        let resize_seen = seen_rx.await.expect("resize received");
        assert!(resize_seen.contains("\"cols\":100"), "{resize_seen}");
        assert!(resize_seen.contains("\"rows\":30"), "{resize_seen}");

        server.await.expect("server");
    }

    #[test]
    fn rex_probe_fallback_skips_auth_errors_and_handles_missing_rex() {
        let http_err = |code: u16| {
            tokio_tungstenite::tungstenite::Error::Http(Box::new(
                tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(code)
                    .body(None)
                    .expect("response"),
            ))
        };
        assert!(should_fallback_to_tmux(&http_err(200)));
        assert!(should_fallback_to_tmux(&http_err(404)));
        assert!(should_fallback_to_tmux(&http_err(409)));
        assert!(should_fallback_to_tmux(&http_err(502)));
        assert!(!should_fallback_to_tmux(&http_err(401)));
        assert!(!should_fallback_to_tmux(&http_err(403)));
    }
}
