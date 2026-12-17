//! Loop-pod HTTP `CONNECT` proxy that dials exposed Kueue workloads over SPIRE mTLS.
//!
//! Both loop-pod workflow tasks (`127.0.0.1:8854`) and sandboxed agents
//! (`host.openshell.internal:8854`) connect here; the proxy restricts targets to
//! `<workload>.<namespace>.svc.<cluster_domain>`, authenticates non-loopback callers with a
//! per-run bearer/basic token, and establishes mutual TLS using the loop pod's X.509-SVID while
//! pinning the workload pod's SPIFFE ID to this run.

use crate::openshell::sidecar::BootTimeout;
use base64::Engine as _;
use crucible_crypto::spiffe_mtls::{SpiffeId, SpiffeMtlsError, SvidStore, connect_mtls};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const DEFAULT_PROXY_PORT: u16 = 8854;
pub const DEFAULT_WORKLOAD_TUNNEL_PORT: u16 = 8443;
pub const ENV_TUNNEL_TRUST_DOMAIN: &str = "CRUCIBLE_KUEUE_TUNNEL_TRUST_DOMAIN";
pub const ENV_TUNNEL_BACKEND: &str = "CRUCIBLE_KUEUE_TUNNEL_BACKEND";
pub const ENV_TUNNEL_PORT: &str = "CRUCIBLE_KUEUE_TUNNEL_PORT";
pub const ENV_TUNNEL_CLUSTER_DOMAIN: &str = "CRUCIBLE_KUEUE_TUNNEL_CLUSTER_DOMAIN";
pub const ENV_TUNNEL_NAMESPACES: &str = "CRUCIBLE_KUEUE_TUNNEL_NAMESPACES";
pub const ENV_TUNNEL_PROXY: &str = "CRUCIBLE_KUEUE_TUNNEL_PROXY";
const POD_TOKEN_ENV: &str = "CRUCIBLE_POD_TOKEN";
const TUNNEL_TOKEN_DOMAIN: &[u8] = b"crucible-kueue-tunnel";
const MAX_HEADER_BYTES: usize = 8192;
const INNER_STATUS_OK: u8 = 0;
const INNER_STATUS_FORBIDDEN: u8 = 1;

const BOOT_TIMEOUT: Duration = Duration::from_secs(30);

/// Handle to the running loop-pod Kueue tunnel proxy.
#[derive(Debug, Clone)]
pub struct RunningTunnel {
    pub local_proxy_url: String,
    pub sandbox_token: Option<String>,
}

impl RunningTunnel {
    pub fn sandbox_egress(&self, broker_host: &str) -> String {
        format!("{broker_host}:{DEFAULT_PROXY_PORT}:full")
    }

    pub fn sandbox_proxy_url(&self, broker_host: &str) -> String {
        match &self.sandbox_token {
            Some(tok) => format!("http://crucible:{tok}@{broker_host}:{DEFAULT_PROXY_PORT}"),
            None => format!("http://{broker_host}:{DEFAULT_PROXY_PORT}"),
        }
    }
}

fn derive_sandbox_token() -> Option<String> {
    let pod_token = std::env::var(POD_TOKEN_ENV)
        .ok()
        .filter(|v| !v.is_empty())?;
    let tag = crucible_crypto::hmac::hmac_sha256(pod_token.as_bytes(), TUNNEL_TOKEN_DOMAIN).ok()?;
    Some(tag.iter().map(|b| format!("{b:02x}")).collect())
}

/// Workload-side mTLS tunnel backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TunnelBackend {
    #[default]
    Crucible,
    Ghostunnel,
}

impl TunnelBackend {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "crucible" => Some(Self::Crucible),
            "ghostunnel" => Some(Self::Ghostunnel),
            _ => None,
        }
    }
}

/// Configuration for the loop-pod Kueue tunnel proxy.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub backend: TunnelBackend,
    pub trust_domain: String,
    pub run_id: String,
    pub cluster_domain: String,
    pub workload_tunnel_port: u16,
    pub allowed_namespaces: Vec<String>,
    pub auth_token: Option<String>,
}

impl ProxyConfig {
    pub fn from_env() -> Option<(Self, std::path::PathBuf, String)> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let trust_domain = env(ENV_TUNNEL_TRUST_DOMAIN)?;
        let spiffe_socket = env(crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET)?;
        let pod_name = env("HOSTNAME")?;
        let backend = env(ENV_TUNNEL_BACKEND)
            .as_deref()
            .and_then(TunnelBackend::parse)
            .unwrap_or_default();
        let cluster_domain =
            env(ENV_TUNNEL_CLUSTER_DOMAIN).unwrap_or_else(|| "cluster.local".to_string());
        let workload_tunnel_port = env(ENV_TUNNEL_PORT)
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(DEFAULT_WORKLOAD_TUNNEL_PORT);
        let allowed_namespaces = env(ENV_TUNNEL_NAMESPACES)
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let cfg = Self {
            backend,
            trust_domain,
            run_id: pod_name.clone(),
            cluster_domain,
            workload_tunnel_port,
            allowed_namespaces,
            auth_token: derive_sandbox_token(),
        };
        Some((cfg, std::path::PathBuf::from(spiffe_socket), pod_name))
    }
}

pub fn ensure_running() -> anyhow::Result<Option<RunningTunnel>> {
    let Some((cfg, socket_path, pod_name)) = ProxyConfig::from_env() else {
        return Ok(None);
    };
    let local = format!("127.0.0.1:{DEFAULT_PROXY_PORT}");
    let running = RunningTunnel {
        local_proxy_url: format!("http://{local}"),
        sandbox_token: cfg.auth_token.clone(),
    };
    if crate::openshell::port_open(&local) {
        return Ok(Some(running));
    }
    let bind = format!("0.0.0.0:{DEFAULT_PROXY_PORT}");
    let suffix = format!(
        "/{}{}",
        crucible_contract::task_servers::RUN_SPIFFE_PATH,
        pod_name
    );
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<()>>();
    std::thread::Builder::new()
        .name("kueue-spire-tunnel".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };
            rt.block_on(async move {
                let store = match SvidStore::watch_workload_api(&socket_path, Some(suffix)).await {
                    Ok(store) => store,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let listener = match TcpListener::bind(&bind).await {
                    Ok(listener) => listener,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                serve_listener(listener, cfg, store).await;
            });
        })?;
    match ready_rx.recv_timeout(BOOT_TIMEOUT) {
        Ok(Ok(())) => Ok(Some(running)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(BootTimeout {
            name: "kueue SPIRE tunnel proxy",
            probe: local,
            seconds: BOOT_TIMEOUT.as_secs(),
        }
        .into()),
    }
}

/// A validated Kueue Service target parsed from a `CONNECT` authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub workload: String,
    pub namespace: String,
    pub port: u16,
}

impl Target {
    pub fn parse(authority: &str, cluster_domain: &str) -> Option<Self> {
        let (host, port_str) = authority.rsplit_once(':')?;
        let port = port_str.parse::<u16>().ok().filter(|p| *p != 0)?;
        let suffix = format!(".svc.{cluster_domain}");
        let prefix = host.strip_suffix(&suffix)?;
        let (workload, namespace) = prefix.split_once('.')?;
        if !is_dns_label(workload) || !is_dns_label(namespace) {
            return None;
        }
        Some(Self {
            workload: workload.to_string(),
            namespace: namespace.to_string(),
            port,
        })
    }

    pub fn service_host(&self, cluster_domain: &str) -> String {
        format!("{}.{}.svc.{cluster_domain}", self.workload, self.namespace)
    }

    pub fn workload_spiffe_id(
        &self,
        trust_domain: &str,
        run_id: &str,
    ) -> Result<SpiffeId, SpiffeMtlsError> {
        SpiffeId::parse(&format!(
            "spiffe://{trust_domain}/crucible/kueue/{}/{run_id}/{}",
            self.namespace, self.workload
        ))
    }
}

fn is_dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub async fn serve(bind: &str, cfg: ProxyConfig, store: SvidStore) -> anyhow::Result<()> {
    let listener = TcpListener::bind(bind).await?;
    serve_listener(listener, cfg, store).await;
    Ok(())
}

async fn serve_listener(listener: TcpListener, cfg: ProxyConfig, store: SvidStore) {
    let cfg = Arc::new(cfg);
    tracing::info!(
        local_addr = ?listener.local_addr(),
        run_id = %cfg.run_id,
        backend = ?cfg.backend,
        "kueue SPIRE tunnel proxy listening"
    );
    loop {
        let Ok((tcp, peer)) = listener.accept().await else {
            return;
        };
        let is_loopback = peer.ip().is_loopback();
        let cfg = Arc::clone(&cfg);
        let store = store.clone();
        tokio::spawn(async move {
            let dial =
                |host: String, port: u16| async move { TcpStream::connect((host, port)).await };
            if let Err(err) = handle_client(tcp, is_loopback, &cfg, &store, dial).await {
                tracing::warn!(peer = %peer, error = %err, "kueue tunnel proxy client error");
            }
        });
    }
}

pub async fn handle_client<C, U, F, Fut>(
    client: C,
    is_loopback: bool,
    cfg: &ProxyConfig,
    store: &SvidStore,
    dial_upstream: F,
) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = std::io::Result<U>>,
{
    let mut reader = BufReader::new(client);
    let mut request_line = String::new();
    let mut total = reader.read_line(&mut request_line).await?;
    if total == 0 || total > MAX_HEADER_BYTES {
        let mut inner = reader.into_inner();
        let _ = write_status(&mut inner, "400 Bad Request").await;
        return Ok(());
    }
    let mut proxy_auth: Option<String> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        total += n;
        if n == 0 || total > MAX_HEADER_BYTES {
            let mut inner = reader.into_inner();
            let _ = write_status(&mut inner, "400 Bad Request").await;
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.eq_ignore_ascii_case("proxy-authorization")
        {
            proxy_auth = Some(val.trim().to_string());
        }
    }

    let mut client = reader.into_inner();
    if !is_loopback
        && let Some(expected) = cfg.auth_token.as_deref()
        && !verify_proxy_auth(proxy_auth.as_deref(), expected)
    {
        client
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"crucible-kueue-tunnel\"\r\nContent-Length: 0\r\n\r\n",
            )
            .await?;
        return Ok(());
    }

    let Some(authority) = parse_connect_authority(&request_line) else {
        write_status(&mut client, "405 Method Not Allowed").await?;
        return Ok(());
    };
    let Some(target) = Target::parse(authority, &cfg.cluster_domain) else {
        write_status(&mut client, "403 Forbidden").await?;
        return Ok(());
    };
    if !cfg.allowed_namespaces.is_empty() && !cfg.allowed_namespaces.contains(&target.namespace) {
        write_status(&mut client, "403 Forbidden").await?;
        return Ok(());
    }
    let Ok(expected_peer) = target.workload_spiffe_id(&cfg.trust_domain, &cfg.run_id) else {
        write_status(&mut client, "403 Forbidden").await?;
        return Ok(());
    };

    let dial_port = match cfg.backend {
        TunnelBackend::Crucible => cfg.workload_tunnel_port,
        TunnelBackend::Ghostunnel => target.port,
    };
    let service_host = target.service_host(&cfg.cluster_domain);
    let raw_upstream = match dial_upstream(service_host.clone(), dial_port).await {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!(host = %service_host, port = dial_port, error = %err, "kueue tunnel upstream TCP dial failed");
            write_status(&mut client, "502 Bad Gateway").await?;
            return Ok(());
        }
    };
    let mut tls_upstream = match connect_mtls(store, raw_upstream, &expected_peer).await {
        Ok((tls, _peer)) => tls,
        Err(err) => {
            tracing::warn!(host = %service_host, expected_peer = %expected_peer, error = %err, "kueue tunnel mTLS handshake failed");
            write_status(&mut client, "502 Bad Gateway").await?;
            return Ok(());
        }
    };

    if cfg.backend == TunnelBackend::Crucible {
        tls_upstream.write_all(&target.port.to_be_bytes()).await?;
        tls_upstream.flush().await?;
        let mut status = [0u8; 1];
        if tls_upstream.read_exact(&mut status).await.is_err() {
            write_status(&mut client, "502 Bad Gateway").await?;
            return Ok(());
        }
        if status[0] != INNER_STATUS_OK {
            let mapped = match status[0] {
                INNER_STATUS_FORBIDDEN => "403 Forbidden",
                _ => "502 Bad Gateway",
            };
            write_status(&mut client, mapped).await?;
            return Ok(());
        }
    }

    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    client.flush().await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut tls_upstream).await;
    Ok(())
}

fn verify_proxy_auth(header: Option<&str>, expected: &str) -> bool {
    let Some(header) = header else {
        return false;
    };
    if let Some(tok) = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
    {
        return crucible_crypto::constant_time_eq(tok.trim().as_bytes(), expected.as_bytes());
    }
    if let Some(b64) = header
        .strip_prefix("Basic ")
        .or_else(|| header.strip_prefix("basic "))
        && let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim())
        && let Ok(pair) = std::str::from_utf8(&decoded)
        && let Some((_, password)) = pair.split_once(':')
    {
        return crucible_crypto::constant_time_eq(password.as_bytes(), expected.as_bytes());
    }
    false
}

fn parse_connect_authority(request_line: &str) -> Option<&str> {
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?;
    let authority = parts.next()?;
    let version = parts.next()?;
    if method != "CONNECT" || !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    Some(authority)
}

async fn write_status<W: AsyncWrite + Unpin>(w: &mut W, status: &str) -> std::io::Result<()> {
    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
    w.write_all(resp.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use crate::openshell::kueue_tunnel::{
        DEFAULT_WORKLOAD_TUNNEL_PORT, INNER_STATUS_OK, ProxyConfig, Target, TunnelBackend,
        handle_client,
    };
    use crucible_crypto::spiffe_mtls::{SpiffeId, SvidStore, TestCa, accept_mtls};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex};

    #[test]
    fn target_parser_accepts_only_kueue_cluster_services() {
        assert_eq!(
            Target::parse("vllm.team-a.svc.cluster.local:8000", "cluster.local"),
            Some(Target {
                workload: "vllm".into(),
                namespace: "team-a".into(),
                port: 8000,
            })
        );
        assert_eq!(Target::parse("10.0.0.1:8000", "cluster.local"), None);
        assert_eq!(Target::parse("example.com:443", "cluster.local"), None);
        assert_eq!(
            Target::parse("a.b.c.svc.cluster.local:8000", "cluster.local"),
            None
        );
    }

    #[tokio::test]
    async fn proxy_tunnels_authorized_sandbox_connect_over_spire_mtls() {
        let ca = TestCa::generate().unwrap();
        let loop_id = "spiffe://cluster.local/crucible/run/loop-42";
        let workload_id = "spiffe://cluster.local/crucible/kueue/team-a/run-42/vllm";
        let loop_store = SvidStore::static_material(ca.issue(loop_id).unwrap());
        let workload_store = SvidStore::static_material(ca.issue(workload_id).unwrap());

        let cfg = ProxyConfig {
            backend: TunnelBackend::Crucible,
            trust_domain: "cluster.local".into(),
            run_id: "run-42".into(),
            cluster_domain: "cluster.local".into(),
            workload_tunnel_port: DEFAULT_WORKLOAD_TUNNEL_PORT,
            allowed_namespaces: vec!["team-a".into()],
            auth_token: Some("secret-run-token".into()),
        };

        let (proxy_cli, mut sandbox) = duplex(64 * 1024);
        let (proxy_up, sidecar_net) = duplex(64 * 1024);

        let allowed_peers = vec![SpiffeId::parse(loop_id).unwrap()];
        let sidecar_task = tokio::spawn(async move {
            let (mut tls, peer) = accept_mtls(&workload_store, sidecar_net, &allowed_peers)
                .await
                .unwrap();
            assert_eq!(peer.as_str(), loop_id);
            let mut port_buf = [0u8; 2];
            tls.read_exact(&mut port_buf).await.unwrap();
            assert_eq!(u16::from_be_bytes(port_buf), 8000);
            tls.write_all(&[INNER_STATUS_OK]).await.unwrap();
            let mut msg = [0u8; 5];
            tls.read_exact(&mut msg).await.unwrap();
            assert_eq!(&msg, b"hello");
            tls.write_all(b"world").await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let proxy_task = tokio::spawn(async move {
            handle_client(
                proxy_cli,
                false,
                &cfg,
                &loop_store,
                move |host, port| async move {
                    assert_eq!(host, "vllm.team-a.svc.cluster.local");
                    assert_eq!(port, DEFAULT_WORKLOAD_TUNNEL_PORT);
                    Ok(proxy_up)
                },
            )
            .await
            .unwrap();
        });

        sandbox
            .write_all(
                b"CONNECT vllm.team-a.svc.cluster.local:8000 HTTP/1.1\r\nProxy-Authorization: Bearer secret-run-token\r\n\r\n",
            )
            .await
            .unwrap();
        let mut sbx_reader = BufReader::new(sandbox);
        let mut resp_line = String::new();
        sbx_reader.read_line(&mut resp_line).await.unwrap();
        assert_eq!(resp_line, "HTTP/1.1 200 Connection Established\r\n");
        let mut blank = String::new();
        sbx_reader.read_line(&mut blank).await.unwrap();
        let mut sandbox = sbx_reader.into_inner();
        sandbox.write_all(b"hello").await.unwrap();
        let mut reply = [0u8; 5];
        sandbox.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"world");
        drop(sandbox);

        sidecar_task.await.unwrap();
        proxy_task.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_rejects_unauthenticated_sandbox_and_disallowed_namespace() {
        let ca = TestCa::generate().unwrap();
        let loop_store = SvidStore::static_material(
            ca.issue("spiffe://cluster.local/crucible/run/loop-42")
                .unwrap(),
        );
        let cfg = ProxyConfig {
            backend: TunnelBackend::Crucible,
            trust_domain: "cluster.local".into(),
            run_id: "run-42".into(),
            cluster_domain: "cluster.local".into(),
            workload_tunnel_port: DEFAULT_WORKLOAD_TUNNEL_PORT,
            allowed_namespaces: vec!["team-a".into()],
            auth_token: Some("secret-run-token".into()),
        };

        let (proxy_cli, mut sandbox) = duplex(4096);
        let cfg1 = cfg.clone();
        let store1 = loop_store.clone();
        let t1 = tokio::spawn(async move {
            handle_client(proxy_cli, false, &cfg1, &store1, |_, _| async {
                Err::<tokio::io::DuplexStream, _>(std::io::Error::other("should not dial"))
            })
            .await
            .unwrap();
        });
        sandbox
            .write_all(b"CONNECT vllm.team-a.svc.cluster.local:8000 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        sandbox.read_to_end(&mut out).await.unwrap();
        assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 407"));
        t1.await.unwrap();

        let (proxy_cli2, mut task_cli) = duplex(4096);
        let t2 = tokio::spawn(async move {
            handle_client(proxy_cli2, true, &cfg, &loop_store, |_, _| async {
                Err::<tokio::io::DuplexStream, _>(std::io::Error::other("should not dial"))
            })
            .await
            .unwrap();
        });
        task_cli
            .write_all(b"CONNECT vllm.other-ns.svc.cluster.local:8000 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut out2 = Vec::new();
        task_cli.read_to_end(&mut out2).await.unwrap();
        assert!(String::from_utf8_lossy(&out2).starts_with("HTTP/1.1 403"));
        t2.await.unwrap();
    }
}
