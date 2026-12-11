//! The loop pod's Kueue tunnel proxy (`crucible_kueue::tunnel_proxy`): loop-pod workflow tasks
//! reach it at `127.0.0.1:8854` and sandboxed agents at `host.openshell.internal:8854`, with a
//! per-run token derived from the pod token.

use crucible_crypto::spiffe_mtls::SvidStore;
pub use crucible_tunnel::proxy::ProxyConfig;
pub use crucible_tunnel::{DEFAULT_PROXY_PORT, ENV_TUNNEL_PROXY, TunnelBackend};
use tokio::net::TcpListener;

pub const DEFAULT_WORKLOAD_TUNNEL_PORT: u16 = crucible_tunnel::DEFAULT_TUNNEL_PORT;
pub const ENV_TUNNEL_TRUST_DOMAIN: &str = "CRUCIBLE_KUEUE_TUNNEL_TRUST_DOMAIN";
pub const ENV_TUNNEL_BACKEND: &str = "CRUCIBLE_KUEUE_TUNNEL_BACKEND";
pub const ENV_TUNNEL_PORT: &str = "CRUCIBLE_KUEUE_TUNNEL_PORT";
pub const ENV_TUNNEL_CLUSTER_DOMAIN: &str = "CRUCIBLE_KUEUE_TUNNEL_CLUSTER_DOMAIN";
pub const ENV_TUNNEL_NAMESPACES: &str = "CRUCIBLE_KUEUE_TUNNEL_NAMESPACES";
const POD_TOKEN_ENV: &str = "CRUCIBLE_POD_TOKEN";
const TUNNEL_TOKEN_DOMAIN: &[u8] = b"crucible-kueue-tunnel";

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

/// The loop pod's proxy configuration, its SPIFFE socket and its pod name, from the environment
/// the controller renders; none when tunneling is not configured.
pub fn config_from_env() -> Option<(ProxyConfig, std::path::PathBuf, String)> {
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
    let cfg = ProxyConfig {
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

#[derive(Debug, thiserror::Error)]
#[error("kueue SPIRE tunnel proxy did not start listening on {local} within {seconds}s")]
struct TunnelBootTimeout {
    local: String,
    seconds: u64,
}

pub fn ensure_running() -> anyhow::Result<Option<RunningTunnel>> {
    let Some((cfg, socket_path, pod_name)) = config_from_env() else {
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
                crucible_tunnel::proxy::serve_listener(listener, cfg, store).await;
            });
        })?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(Ok(())) => Ok(Some(running)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(TunnelBootTimeout { local, seconds: 30 }.into()),
    }
}
