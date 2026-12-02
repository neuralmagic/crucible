//! Local loopback TCP-to-WebSocket bridge for `crux rex-attach`: lets a local Rex client connect
//! to a remote runner pod's Rex server through the controller's authenticated `/api/runs/{id}/rex`
//! WebSocket tunnel without cluster kubeconfig access.

use crate::config::Config;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::io::Write as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};

const CHUNK_SIZE: usize = 16 * 1024;
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum RexAttachError {
    #[error("controller url {url:?} must start with http:// or https://")]
    UnsupportedScheme { url: String },
    #[error("invalid auth header {name:?}: {source}")]
    InvalidHeader {
        name: &'static str,
        source: tokio_tungstenite::tungstenite::http::header::InvalidHeaderValue,
    },
}

#[derive(Debug, clap::Args)]
pub struct RexAttachArgs {
    /// Optional running run identifier to tunnel directly to (`/api/runs/{id}/rex`). Omit to
    /// connect to the controller's persistent Rex host (`/api/rex`) where every live workflow
    /// appears dynamically as a session.
    pub run_id: Option<String>,
    /// Local loopback bind address and port (`127.0.0.1:0` picks an ephemeral port).
    #[arg(long, default_value = "127.0.0.1:17297")]
    pub local: String,
    /// Print the bound local endpoint as JSON on startup.
    #[arg(long)]
    pub json: bool,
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
    let listener = TcpListener::bind(&args.local)
        .await
        .with_context(|| format!("binding local rex-attach listener on {}", args.local))?;
    let bound = listener
        .local_addr()
        .context("reading bound local address")?;
    let endpoint = format!("http://{bound}");

    if args.json {
        let payload = serde_json::json!({
            "run_id": args.run_id,
            "endpoint": endpoint,
            "upstream": url,
        });
        println!("{payload}");
    } else {
        println!("Forwarding {endpoint} -> {url}");
    }
    let _ = std::io::stdout().flush();

    let headers = cfg.auth.headers();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            accepted = listener.accept() => {
                let (tcp, _peer) = accepted.context("accepting local rex connection")?;
                let url = url.clone();
                let headers = headers.clone();
                tokio::spawn(async move {
                    if let Err(e) = proxy_tcp_connection(tcp, &url, &headers).await {
                        eprintln!("crux rex-attach: connection closed: {e:#}");
                    }
                });
            }
        }
    }
    Ok(())
}

async fn proxy_tcp_connection(
    tcp: TcpStream,
    ws_url: &str,
    headers: &[(&'static str, String)],
) -> Result<()> {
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
    let (mut tcp_rx, mut tcp_tx) = tcp.into_split();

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
                read = tcp_rx.read(&mut buf) => match read {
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

    let to_tcp = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if tcp_tx.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) | Message::Text(_) | Message::Frame(_) => {}
            }
        }
        let _ = tcp_tx.shutdown().await;
    };

    tokio::select! {
        () = to_ws => {}
        () = to_tcp => {}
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
        let ws_endpoint = format!("ws://{ws_addr}/api/runs/run-1/rex");

        let proxy = tokio::spawn(async move {
            let (tcp, _) = local_listener.accept().await.expect("accept local");
            proxy_tcp_connection(
                tcp,
                &ws_endpoint,
                &[("authorization", "Bearer test".into())],
            )
            .await
            .expect("proxy");
        });

        let mut client = TcpStream::connect(local_addr).await.expect("connect local");
        client.write_all(b"hello rex").await.expect("write");
        let mut buf = [0u8; 9];
        client.read_exact(&mut buf).await.expect("read");
        assert_eq!(&buf, b"hello rex");
        drop(client);

        proxy.await.expect("proxy join");
        server.abort();
    }
}
