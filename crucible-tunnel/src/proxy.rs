//! HTTP proxy that dials a run's exposed Kueue workloads over SPIRE mTLS: `CONNECT` tunnels, and
//! plain-HTTP forwarding (`GET http://<host>:<port>/...`) for clients that proxy `http://` URLs
//! that way through `HTTP_PROXY`.
//!
//! The loop pod runs one for its tasks and sandboxed agents; a workload submitted with
//! `tunnel_proxy` runs one as a sidecar. Targets are restricted to
//! `<workload>.<namespace>.svc.<cluster_domain>` in allowed namespaces, non-loopback callers
//! must present the run's proxy token, and the workload's SPIFFE ID is pinned to the run.

use crate::{STATUS_FORBIDDEN, STATUS_OK, TunnelBackend};
use base64::Engine as _;
use crucible_crypto::spiffe_mtls::{SpiffeId, SpiffeMtlsError, SvidStore, connect_mtls};
use std::future::Future;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEADER_BYTES: usize = 8192;

/// Configuration for a Kueue tunnel `CONNECT` proxy: the loop pod's, or the sidecar of a workload
/// reaching its run's exposed workloads.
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
        crate::workload_spiffe_id(trust_domain, &self.namespace, run_id, &self.workload)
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

pub async fn serve(bind: &str, cfg: ProxyConfig, store: SvidStore) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind).await?;
    serve_listener(listener, cfg, store).await;
    Ok(())
}

pub async fn serve_listener(listener: TcpListener, cfg: ProxyConfig, store: SvidStore) {
    let cfg = Arc::new(cfg);
    tracing::info!(
        local_addr = ?listener.local_addr(),
        run_id = %cfg.run_id,
        backend = ?cfg.backend,
        "Kueue SPIRE tunnel proxy listening"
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
    let mut headers: Vec<String> = Vec::new();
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
        headers.push(line);
    }

    let early_body = reader.buffer().to_vec();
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

    let (authority, forwarded) = match parse_connect_authority(&request_line) {
        Some(authority) => (authority, None),
        None => match parse_forward_request(&request_line, &headers) {
            Some((authority, head)) => (authority, Some(head)),
            None => {
                write_status(&mut client, "405 Method Not Allowed").await?;
                return Ok(());
            }
        },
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
        if status[0] != STATUS_OK {
            let mapped = match status[0] {
                STATUS_FORBIDDEN => "403 Forbidden",
                _ => "502 Bad Gateway",
            };
            write_status(&mut client, mapped).await?;
            return Ok(());
        }
    }

    match forwarded {
        None => {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            client.flush().await?;
        }
        Some(head) => {
            tls_upstream.write_all(&head).await?;
            tls_upstream.write_all(&early_body).await?;
            tls_upstream.flush().await?;
        }
    }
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

/// A plain-HTTP proxy request (`GET http://<authority>/<path> HTTP/1.1`): its authority, and the
/// request head to send the workload in origin form, without hop-by-hop proxy headers and closing
/// the connection after one response, since a client may reuse a proxy connection for another
/// target.
fn parse_forward_request<'a>(
    request_line: &'a str,
    headers: &[String],
) -> Option<(&'a str, Vec<u8>)> {
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    let rest = target.strip_prefix("http://")?;
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    let mut head = format!("{method} {path} {version}\r\n");
    for line in headers {
        let name = line.split_once(':').map_or("", |(n, _)| n.trim());
        if [
            "proxy-authorization",
            "proxy-connection",
            "connection",
            "keep-alive",
        ]
        .iter()
        .any(|h| name.eq_ignore_ascii_case(h))
        {
            continue;
        }
        head.push_str(line.trim_end_matches(['\r', '\n']));
        head.push_str("\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    Some((authority, head.into_bytes()))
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
    use crate::proxy::{ProxyConfig, Target, handle_client};
    use crate::{DEFAULT_TUNNEL_PORT, STATUS_OK, TunnelBackend};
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
            workload_tunnel_port: DEFAULT_TUNNEL_PORT,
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
            tls.write_all(&[STATUS_OK]).await.unwrap();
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
                    assert_eq!(port, DEFAULT_TUNNEL_PORT);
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
            workload_tunnel_port: DEFAULT_TUNNEL_PORT,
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

    #[tokio::test]
    async fn a_run_workloads_proxy_reaches_a_workload_admitting_the_run_and_no_other_run() {
        let ca = TestCa::generate().unwrap();
        let eval_store = SvidStore::static_material(
            ca.issue("spiffe://td/crucible/kueue/team-a/run-42/lm-eval")
                .unwrap(),
        );
        let vllm_store = SvidStore::static_material(
            ca.issue("spiffe://td/crucible/kueue/team-a/run-42/vllm")
                .unwrap(),
        );
        let admitted = vec![
            SpiffeId::parse("spiffe://td/crucible/run/loop-42").unwrap(),
            crate::run_workloads_spiffe_id("td", "team-a", "run-42").unwrap(),
        ];
        let cfg = ProxyConfig {
            backend: TunnelBackend::Crucible,
            trust_domain: "td".into(),
            run_id: "run-42".into(),
            cluster_domain: "cluster.local".into(),
            workload_tunnel_port: DEFAULT_TUNNEL_PORT,
            allowed_namespaces: vec!["team-a".into()],
            auth_token: None,
        };

        let (proxy_cli, mut job) = duplex(64 * 1024);
        let (proxy_up, sidecar_net) = duplex(64 * 1024);
        let sidecar = tokio::spawn(async move {
            let (mut tls, peer) = accept_mtls(&vllm_store, sidecar_net, &admitted)
                .await
                .unwrap();
            assert_eq!(
                peer.as_str(),
                "spiffe://td/crucible/kueue/team-a/run-42/lm-eval"
            );
            let mut port = [0u8; 2];
            tls.read_exact(&mut port).await.unwrap();
            tls.write_all(&[STATUS_OK]).await.unwrap();
            tls.write_all(b"ok").await.unwrap();
            tls.shutdown().await.unwrap();
        });
        let proxy = tokio::spawn(async move {
            handle_client(proxy_cli, true, &cfg, &eval_store, move |_, _| async move {
                Ok(proxy_up)
            })
            .await
            .unwrap();
        });
        job.write_all(b"CONNECT vllm.team-a.svc.cluster.local:8000 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(job);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "HTTP/1.1 200 Connection Established\r\n");
        let mut blank = String::new();
        reader.read_line(&mut blank).await.unwrap();
        let mut reply = [0u8; 2];
        reader.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ok");
        drop(reader);
        sidecar.await.unwrap();
        proxy.await.unwrap();

        let other_run = SvidStore::static_material(
            ca.issue("spiffe://td/crucible/kueue/team-a/run-43/lm-eval")
                .unwrap(),
        );
        let vllm_store = SvidStore::static_material(
            ca.issue("spiffe://td/crucible/kueue/team-a/run-42/vllm")
                .unwrap(),
        );
        let admitted = vec![crate::run_workloads_spiffe_id("td", "team-a", "run-42").unwrap()];
        let (srv, cli) = duplex(64 * 1024);
        let refused =
            tokio::spawn(async move { accept_mtls(&vllm_store, srv, &admitted).await.is_err() });
        let server_id = SpiffeId::parse("spiffe://td/crucible/kueue/team-a/run-42/vllm").unwrap();
        let _ = crucible_crypto::spiffe_mtls::connect_mtls(&other_run, cli, &server_id).await;
        assert!(refused.await.unwrap());
    }

    #[tokio::test]
    async fn a_plain_http_proxy_request_reaches_the_workload_in_origin_form_and_closes() {
        let ca = TestCa::generate().unwrap();
        let eval_store = SvidStore::static_material(
            ca.issue("spiffe://td/crucible/kueue/team-a/run-42/lm-eval")
                .unwrap(),
        );
        let vllm_store = SvidStore::static_material(
            ca.issue("spiffe://td/crucible/kueue/team-a/run-42/vllm")
                .unwrap(),
        );
        let admitted = vec![crate::run_workloads_spiffe_id("td", "team-a", "run-42").unwrap()];
        let cfg = ProxyConfig {
            backend: TunnelBackend::Crucible,
            trust_domain: "td".into(),
            run_id: "run-42".into(),
            cluster_domain: "cluster.local".into(),
            workload_tunnel_port: DEFAULT_TUNNEL_PORT,
            allowed_namespaces: vec!["team-a".into()],
            auth_token: None,
        };
        let request = b"POST http://vllm.team-a.svc.cluster.local:8000/v1/completions?x=1 HTTP/1.1\r\nHost: vllm.team-a.svc.cluster.local:8000\r\nProxy-Connection: keep-alive\r\nContent-Length: 2\r\n\r\n{}";
        let expected = "POST /v1/completions?x=1 HTTP/1.1\r\nHost: vllm.team-a.svc.cluster.local:8000\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

        let (proxy_cli, mut job) = duplex(64 * 1024);
        let (proxy_up, sidecar_net) = duplex(64 * 1024);
        let sidecar = tokio::spawn(async move {
            let (mut tls, _) = accept_mtls(&vllm_store, sidecar_net, &admitted)
                .await
                .unwrap();
            let mut port = [0u8; 2];
            tls.read_exact(&mut port).await.unwrap();
            assert_eq!(u16::from_be_bytes(port), 8000);
            tls.write_all(&[STATUS_OK]).await.unwrap();
            let mut got = vec![0u8; expected.len()];
            tls.read_exact(&mut got).await.unwrap();
            assert_eq!(String::from_utf8(got).unwrap(), expected);
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            tls.shutdown().await.unwrap();
        });
        let proxy = tokio::spawn(async move {
            handle_client(proxy_cli, true, &cfg, &eval_store, move |_, _| async move {
                Ok(proxy_up)
            })
            .await
            .unwrap();
        });
        job.write_all(request).await.unwrap();
        let mut reader = BufReader::new(job);
        let mut status = String::new();
        reader.read_line(&mut status).await.unwrap();
        assert_eq!(status, "HTTP/1.1 200 OK\r\n");
        drop(reader);
        sidecar.await.unwrap();
        proxy.await.unwrap();
    }
}
