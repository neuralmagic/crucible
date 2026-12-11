//! SPIRE-backed mTLS tunnel sidecar for exposed Kueue workloads.
//!
//! When configured, `crucible-kueue` injects a native sidecar (`crucible-tunnel` or `ghostunnel`)
//! into exposed workloads that mounts the SPIFFE Workload API CSI socket exclusively in the
//! sidecar, verifies the owning run's loop-pod X.509-SVID, and forwards authorized traffic to
//! `127.0.0.1:<port>`.

use crate::caller::{Caller, OwnerKind};
use crate::config::Config;
use crate::manifest::{self, ManifestError, Normalized, WorkloadKind};
use crucible_crypto::spiffe_mtls::{SpiffeId, SpiffeMtlsError, SvidStore, accept_mtls};
pub use crucible_tunnel::{
    DEFAULT_PROXY_PORT, DEFAULT_TUNNEL_PORT, ENV_TUNNEL_PROXY, STATUS_BAD_GATEWAY,
    STATUS_FORBIDDEN, STATUS_OK, TunnelBackend, run_workloads_spiffe_id, workload_spiffe_id,
};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{SignalKind, signal};

pub const SIDECAR_NAME: &str = "crucible-tunnel";
pub const PROXY_SIDECAR_NAME: &str = "crucible-tunnel-proxy";
pub const SPIFFE_VOLUME_NAME: &str = "crucible-spiffe-workload-api";
pub const SPIFFE_CSI_DRIVER: &str = "csi.spiffe.io";
pub const DEFAULT_SPIFFE_SOCKET: &str = "/spiffe-workload-api/spire-agent.sock";
pub const RUN_KUBE_USER_PREFIX: &str = "crucible:run:";

/// How `expose` serves workload ports; defaults to `Tunnel`, refusing naked ClusterIP Services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ExposeMode {
    #[default]
    Tunnel,
    Ghostunnel,
    Plaintext,
}

impl ExposeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tunnel => "tunnel",
            Self::Ghostunnel => "ghostunnel",
            Self::Plaintext => "plaintext",
        }
    }

    pub fn backend(self) -> Option<TunnelBackend> {
        match self {
            Self::Tunnel => Some(TunnelBackend::Crucible),
            Self::Ghostunnel => Some(TunnelBackend::Ghostunnel),
            Self::Plaintext => None,
        }
    }
}

/// Server-wide configuration for injecting SPIRE mTLS tunnel sidecars into exposed workloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelConfig {
    pub backend: TunnelBackend,
    pub image: String,
    pub trust_domain: String,
    pub spiffe_socket: String,
    pub port: u16,
}

pub fn run_spiffe_id(trust_domain: &str, loop_pod: &str) -> Result<SpiffeId, SpiffeMtlsError> {
    SpiffeId::parse(&format!("spiffe://{trust_domain}/crucible/run/{loop_pod}"))
}

pub fn loop_pod_from_caller(caller: &Caller) -> Option<&str> {
    if caller.owner != OwnerKind::Run {
        return None;
    }
    caller
        .kube_user
        .strip_prefix(RUN_KUBE_USER_PREFIX)
        .filter(|pod| !pod.is_empty())
}

fn exposed_pod_spec_path(kind: WorkloadKind, object: &Value) -> &'static str {
    match kind {
        WorkloadKind::LeaderWorkerSet => {
            if object
                .pointer("/spec/leaderWorkerTemplate/leaderTemplate/spec")
                .is_some()
            {
                "/spec/leaderWorkerTemplate/leaderTemplate/spec"
            } else {
                "/spec/leaderWorkerTemplate/workerTemplate/spec"
            }
        }
        _ => "/spec/template/spec",
    }
}

fn ensure_name_free(list: &[Value], path: &str, reserved: &str) -> Result<(), ManifestError> {
    if let Some(i) = list
        .iter()
        .position(|v| v.get("name").and_then(Value::as_str) == Some(reserved))
    {
        return Err(ManifestError::Forbidden {
            path: format!("{path}/{i}/name"),
            what: "a name reserved for the SPIRE tunnel sidecar,",
        });
    }
    Ok(())
}

fn array_mut<'a>(
    spec: &'a mut Map<String, Value>,
    spec_path: &str,
    key: &str,
) -> Result<&'a mut Vec<Value>, ManifestError> {
    spec.entry(key)
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| ManifestError::Shape {
            path: format!("{spec_path}/{key}"),
            expected: "an array",
        })
}

fn tunnel_sidecar(
    name: String,
    tunnel: &TunnelConfig,
    port_name: String,
    listen_port: u16,
    exec_key: &str,
    exec_val: Vec<String>,
) -> Value {
    let mount_dir = Path::new(&tunnel.spiffe_socket)
        .parent()
        .and_then(Path::to_str)
        .filter(|p| !p.is_empty())
        .unwrap_or("/spiffe-workload-api");
    let mut container = json!({
        "name": name,
        "image": tunnel.image,
        "restartPolicy": "Always",
        "ports": [{"name": port_name, "containerPort": listen_port, "protocol": "TCP"}],
        "volumeMounts": [{
            "name": SPIFFE_VOLUME_NAME,
            "mountPath": mount_dir,
            "readOnly": true,
        }],
        "resources": {
            "requests": {"cpu": "10m", "memory": "32Mi"},
            "limits": {"cpu": "500m", "memory": "128Mi"},
        },
        "securityContext": {
            "allowPrivilegeEscalation": false,
            "capabilities": {"drop": ["ALL"]},
            "readOnlyRootFilesystem": true,
            "runAsNonRoot": true,
            "seccompProfile": {"type": "RuntimeDefault"},
        },
    });
    if let Some(obj) = container.as_object_mut() {
        obj.insert(exec_key.to_string(), json!(exec_val));
    }
    container
}

fn crucible_sidecar(tunnel: &TunnelConfig, allow_peers: &[SpiffeId], ports: &[u16]) -> Value {
    let mut cmd = vec![
        "crucible-kueue".to_string(),
        "tunnel-server".to_string(),
        "--bind".to_string(),
        format!("0.0.0.0:{}", tunnel.port),
        "--spiffe-socket".to_string(),
        tunnel.spiffe_socket.clone(),
    ];
    for peer in allow_peers {
        cmd.push("--allow-peer".to_string());
        cmd.push(peer.to_string());
    }
    for port in ports {
        cmd.push("--allow-port".to_string());
        cmd.push(port.to_string());
    }
    tunnel_sidecar(
        SIDECAR_NAME.to_string(),
        tunnel,
        "tunnel".to_string(),
        tunnel.port,
        "command",
        cmd,
    )
}

fn ghostunnel_sidecar(
    tunnel: &TunnelConfig,
    allow_peer: &SpiffeId,
    target_port: u16,
    listen_port: u16,
) -> Value {
    let args = vec![
        "server".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{listen_port}"),
        "--target".to_string(),
        format!("127.0.0.1:{target_port}"),
        "--use-workload-api-addr".to_string(),
        format!("unix://{}", tunnel.spiffe_socket),
        "--allow-uri".to_string(),
        allow_peer.to_string(),
    ];
    tunnel_sidecar(
        format!("{SIDECAR_NAME}-{target_port}"),
        tunnel,
        format!("tunnel-{target_port}"),
        listen_port,
        "args",
        args,
    )
}

impl Normalized {
    pub fn tunneling(mut self, caller: &Caller, cfg: &Config) -> Result<Self, ManifestError> {
        if self.expose.is_empty() || cfg.expose_mode == ExposeMode::Plaintext {
            return Ok(self);
        }
        let Some(tunnel) = &cfg.tunnel else {
            return Err(ManifestError::ExposeTunnelUnavailable {
                mode: cfg.expose_mode.as_str(),
                reason: "SPIRE tunneling is not configured on this server (set --tunnel-trust-domain and --tunnel-image, or --expose-mode plaintext)",
            });
        };
        let Some(loop_pod) = loop_pod_from_caller(caller) else {
            return Err(ManifestError::ExposeTunnelUnavailable {
                mode: cfg.expose_mode.as_str(),
                reason: "caller has no run loop-pod SPIFFE identity (naked ClusterIP is disabled in tunnel mode)",
            });
        };
        let peer_id = run_spiffe_id(&tunnel.trust_domain, loop_pod).map_err(|_| {
            ManifestError::Forbidden {
                path: "/metadata/name".to_string(),
                what: "an invalid loop pod SPIFFE identity,",
            }
        })?;
        let spec_path = exposed_pod_spec_path(self.kind, &self.object);
        let spec = self
            .object
            .pointer_mut(spec_path)
            .and_then(Value::as_object_mut)
            .ok_or(ManifestError::NoTemplate {
                kind: self.kind.kind(),
                path: spec_path.to_string(),
            })?;
        ensure_name_free(
            array_mut(spec, spec_path, "volumes")?,
            &format!("{spec_path}/volumes"),
            SPIFFE_VOLUME_NAME,
        )?;
        let reserved_names: Vec<String> = match tunnel.backend {
            TunnelBackend::Crucible => vec![SIDECAR_NAME.to_string()],
            TunnelBackend::Ghostunnel => self
                .expose
                .iter()
                .map(|p| format!("{SIDECAR_NAME}-{p}"))
                .collect(),
        };
        for name in &reserved_names {
            ensure_name_free(
                array_mut(spec, spec_path, "initContainers")?,
                &format!("{spec_path}/initContainers"),
                name,
            )?;
            ensure_name_free(
                array_mut(spec, spec_path, "containers")?,
                &format!("{spec_path}/containers"),
                name,
            )?;
        }

        array_mut(spec, spec_path, "volumes")?.push(json!({
            "name": SPIFFE_VOLUME_NAME,
            "csi": {
                "driver": SPIFFE_CSI_DRIVER,
                "readOnly": true,
            },
        }));
        match tunnel.backend {
            TunnelBackend::Crucible => {
                let run_workloads = run_workloads_spiffe_id(
                    &tunnel.trust_domain,
                    caller.namespace.as_str(),
                    caller.run_id.as_str(),
                )
                .map_err(|_| ManifestError::Forbidden {
                    path: "/metadata/name".to_string(),
                    what: "an invalid run workload SPIFFE identity,",
                })?;
                array_mut(spec, spec_path, "initContainers")?.push(crucible_sidecar(
                    tunnel,
                    &[peer_id.clone(), run_workloads],
                    &self.expose,
                ));
            }
            TunnelBackend::Ghostunnel => {
                let mut sidecars = Vec::with_capacity(self.expose.len());
                for (idx, &port) in self.expose.iter().enumerate() {
                    let offset = u16::try_from(idx).map_err(|_| ManifestError::ExposePorts {
                        got: self.expose.clone(),
                    })?;
                    let listen_port = tunnel.port.checked_add(offset).ok_or_else(|| {
                        ManifestError::ExposePorts {
                            got: self.expose.clone(),
                        }
                    })?;
                    sidecars.push(ghostunnel_sidecar(tunnel, &peer_id, port, listen_port));
                }
                array_mut(spec, spec_path, "initContainers")?.extend(sidecars);
            }
        }
        self.tunnel_port = Some(tunnel.port);
        self.tunnel_backend = Some(tunnel.backend);
        self.server_changes.push(format!(
            "{spec_path}: added the {SIDECAR_NAME} ({}) SPIRE mTLS sidecar on port {} forwarding {:?} for {}",
            tunnel.backend.as_str(),
            tunnel.port,
            self.expose,
            peer_id
        ));
        self.server_changes
            .extend(manifest::add_pull_secrets(spec, spec_path, cfg)?);
        self.pod_sets = manifest::pod_sets_of(self.kind, &self.object)?;
        self.rehash();
        Ok(self)
    }
}

fn proxied_pod_spec_paths(kind: WorkloadKind) -> &'static [&'static str] {
    match kind {
        WorkloadKind::LeaderWorkerSet => &[
            "/spec/leaderWorkerTemplate/leaderTemplate/spec",
            "/spec/leaderWorkerTemplate/workerTemplate/spec",
        ],
        _ => &["/spec/template/spec"],
    }
}

fn proxy_sidecar(tunnel: &TunnelConfig, caller: &Caller, cluster_domain: &str) -> Value {
    let cmd = vec![
        "crucible-kueue".to_string(),
        "tunnel-proxy".to_string(),
        "--bind".to_string(),
        format!("127.0.0.1:{DEFAULT_PROXY_PORT}"),
        "--spiffe-socket".to_string(),
        tunnel.spiffe_socket.clone(),
        "--trust-domain".to_string(),
        tunnel.trust_domain.clone(),
        "--run-id".to_string(),
        caller.run_id.as_str().to_string(),
        "--namespace".to_string(),
        caller.namespace.as_str().to_string(),
        "--cluster-domain".to_string(),
        cluster_domain.to_string(),
        "--workload-tunnel-port".to_string(),
        tunnel.port.to_string(),
    ];
    let mut container = tunnel_sidecar(
        PROXY_SIDECAR_NAME.to_string(),
        tunnel,
        "tunnel-proxy".to_string(),
        DEFAULT_PROXY_PORT,
        "command",
        cmd,
    );
    container["startupProbe"] = json!({
        "tcpSocket": {"host": "127.0.0.1", "port": DEFAULT_PROXY_PORT},
        "periodSeconds": 1,
        "failureThreshold": 60,
    });
    container
}

impl Normalized {
    /// Give the workload's pods a `CONNECT` proxy sidecar holding their own SPIRE identity, so
    /// their containers reach the workloads their run exposed through `$CRUCIBLE_KUEUE_TUNNEL_PROXY`,
    /// as the run's loop pod does. It is each container's first variable, so the rest may refer to
    /// it (`HTTP_PROXY: $(CRUCIBLE_KUEUE_TUNNEL_PROXY)`). The containers start once the proxy
    /// listens.
    pub fn proxying(
        mut self,
        enabled: bool,
        caller: &Caller,
        cfg: &Config,
    ) -> Result<Self, ManifestError> {
        if !enabled {
            return Ok(self);
        }
        let refuse = |reason| Err(ManifestError::TunnelProxyUnavailable { reason });
        let Some(tunnel) = cfg
            .tunnel
            .as_ref()
            .filter(|_| cfg.expose_mode == ExposeMode::Tunnel)
        else {
            return refuse("this server exposes workloads without the crucible SPIRE tunnel");
        };
        if loop_pod_from_caller(caller).is_none() {
            return refuse("only a run's workloads reach the workloads it exposed");
        }
        if caller.guest.is_some() {
            return refuse("an environment's workloads reach each other directly");
        }
        if !self.kind.takes_service() {
            return refuse("it takes a Job, Deployment, StatefulSet or LeaderWorkerSet");
        }
        let proxy_url = format!("http://127.0.0.1:{DEFAULT_PROXY_PORT}");
        for &spec_path in proxied_pod_spec_paths(self.kind) {
            let Some(spec) = self
                .object
                .pointer_mut(spec_path)
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            ensure_name_free(
                array_mut(spec, spec_path, "initContainers")?,
                &format!("{spec_path}/initContainers"),
                PROXY_SIDECAR_NAME,
            )?;
            ensure_name_free(
                array_mut(spec, spec_path, "containers")?,
                &format!("{spec_path}/containers"),
                PROXY_SIDECAR_NAME,
            )?;
            for key in ["containers", "initContainers"] {
                for container in array_mut(spec, spec_path, key)? {
                    if container.get("restartPolicy").and_then(Value::as_str) == Some("Always") {
                        continue;
                    }
                    let env = container
                        .as_object_mut()
                        .ok_or(ManifestError::Shape {
                            path: format!("{spec_path}/{key}"),
                            expected: "objects",
                        })?
                        .entry("env")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    let env = env.as_array_mut().ok_or(ManifestError::Shape {
                        path: format!("{spec_path}/{key}/env"),
                        expected: "an array",
                    })?;
                    env.retain(|e| e.get("name").and_then(Value::as_str) != Some(ENV_TUNNEL_PROXY));
                    env.insert(0, json!({"name": ENV_TUNNEL_PROXY, "value": proxy_url}));
                }
            }
            let volumes = array_mut(spec, spec_path, "volumes")?;
            if !volumes
                .iter()
                .any(|v| v.get("name").and_then(Value::as_str) == Some(SPIFFE_VOLUME_NAME))
            {
                ensure_name_free(volumes, &format!("{spec_path}/volumes"), SPIFFE_VOLUME_NAME)?;
                volumes.push(json!({
                    "name": SPIFFE_VOLUME_NAME,
                    "csi": {"driver": SPIFFE_CSI_DRIVER, "readOnly": true},
                }));
            }
            array_mut(spec, spec_path, "initContainers")?
                .insert(0, proxy_sidecar(tunnel, caller, &cfg.cluster_domain));
            self.server_changes.push(format!(
                "{spec_path}: added the {PROXY_SIDECAR_NAME} sidecar and {ENV_TUNNEL_PROXY}={proxy_url}, reaching this run's exposed workloads over SPIRE mTLS"
            ));
            self.server_changes
                .extend(manifest::add_pull_secrets(spec, spec_path, cfg)?);
        }
        self.pod_sets = manifest::pod_sets_of(self.kind, &self.object)?;
        self.rehash();
        Ok(self)
    }
}

pub async fn serve(
    bind: &str,
    store: SvidStore,
    allowed_peers: Vec<SpiffeId>,
    allowed_ports: Vec<u16>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(bind).await?;
    tracing::info!(
        bind = %bind,
        allowed_ports = ?allowed_ports,
        allowed_peers = ?allowed_peers.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "SPIRE tunnel server listening"
    );
    let allowed_peers = Arc::new(allowed_peers);
    let allowed_ports = Arc::new(allowed_ports);
    let mut term = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = term.recv() => {
                tracing::info!("received SIGTERM; shutting down SPIRE tunnel server");
                return Ok(());
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received SIGINT; shutting down SPIRE tunnel server");
                return Ok(());
            }
            accepted = listener.accept() => {
                let (tcp, remote) = accepted?;
                let store = store.clone();
                let peers = Arc::clone(&allowed_peers);
                let ports = Arc::clone(&allowed_ports);
                tokio::spawn(async move {
                    match accept_mtls(&store, tcp, &peers).await {
                        Ok((tls, peer)) => {
                            if let Err(err) = handle_tunnel_stream(tls, &ports, "127.0.0.1").await {
                                tracing::warn!(
                                    remote = %remote,
                                    peer = %peer,
                                    error = %err,
                                    "tunnel connection ended with error"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                remote = %remote,
                                error = %err,
                                "rejected unauthorized mTLS tunnel peer"
                            );
                        }
                    }
                });
            }
        }
    }
}

pub async fn handle_tunnel_stream<S>(
    mut stream: S,
    allowed_ports: &[u16],
    target_host: &str,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut port_buf = [0u8; 2];
    if stream.read_exact(&mut port_buf).await.is_err() {
        return Ok(());
    }
    let port = u16::from_be_bytes(port_buf);
    if port == 0 || !allowed_ports.contains(&port) {
        stream.write_all(&[STATUS_FORBIDDEN]).await?;
        stream.flush().await?;
        return Ok(());
    }
    let Ok(mut upstream) = TcpStream::connect((target_host, port)).await else {
        stream.write_all(&[STATUS_BAD_GATEWAY]).await?;
        stream.flush().await?;
        return Ok(());
    };
    stream.write_all(&[STATUS_OK]).await?;
    stream.flush().await?;
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::caller::{Caller, Launcher, Namespace, OwnerKind, QueueName, RunId, Served};
    use crate::config::Config;
    use crate::manifest::normalize;
    use crate::tunnel::{
        DEFAULT_SPIFFE_SOCKET, DEFAULT_TUNNEL_PORT, ENV_TUNNEL_PROXY, ExposeMode,
        PROXY_SIDECAR_NAME, SIDECAR_NAME, SPIFFE_CSI_DRIVER, SPIFFE_VOLUME_NAME, STATUS_FORBIDDEN,
        TunnelBackend, TunnelConfig, handle_tunnel_stream,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    fn run_caller() -> Caller {
        Caller {
            owner: OwnerKind::Run,
            run_id: RunId::parse("run-42").unwrap(),
            launched_by: Launcher::parse("alice").unwrap(),
            kube_user: "crucible:run:crucible-loop-42".into(),
            namespace: Namespace::parse("team-a").unwrap(),
            pull_secrets: Vec::new(),
            guest: None,
            served: Served::for_test(),
        }
    }

    fn tunnel_cfg() -> Config {
        Config {
            tunnel: Some(TunnelConfig {
                backend: TunnelBackend::Crucible,
                image: "quay.io/crucible-ai/crucible-kueue:latest".into(),
                trust_domain: "cluster.local".into(),
                spiffe_socket: DEFAULT_SPIFFE_SOCKET.into(),
                port: DEFAULT_TUNNEL_PORT,
            }),
            ..Config::default()
        }
    }

    fn deployment() -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "vllm"},
            "spec": {
                "replicas": 1,
                "template": {
                    "spec": {
                        "containers": [{
                            "name": "vllm",
                            "image": "quay.io/crucible-ai/vllm:1",
                            "resources": {"requests": {"cpu": "1", "memory": "1Gi"}}
                        }]
                    }
                }
            }
        })
    }

    #[test]
    fn exposed_run_workload_gets_tunnel_sidecar_and_tunnel_only_service() {
        let cfg = tunnel_cfg();
        let caller = run_caller();
        let queue = QueueName::parse("gpu").unwrap();
        let n = normalize(deployment(), &caller, &queue, &cfg)
            .unwrap()
            .exposing(&[8000, 9090])
            .unwrap()
            .tunneling(&caller, &cfg)
            .unwrap();

        assert_eq!(n.tunnel_port, Some(DEFAULT_TUNNEL_PORT));
        let volumes = n
            .object
            .pointer("/spec/template/spec/volumes")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(volumes.iter().any(|v| {
            v["name"] == SPIFFE_VOLUME_NAME && v["csi"]["driver"] == SPIFFE_CSI_DRIVER
        }));
        let inits = n
            .object
            .pointer("/spec/template/spec/initContainers")
            .unwrap()
            .as_array()
            .unwrap();
        let sidecar = inits.iter().find(|c| c["name"] == SIDECAR_NAME).unwrap();
        assert_eq!(sidecar["restartPolicy"], "Always");
        let cmd: Vec<&str> = sidecar["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(cmd.contains(&"spiffe://cluster.local/crucible/run/crucible-loop-42"));
        assert!(cmd.contains(&"spiffe://cluster.local/crucible/kueue/team-a/run-42/"));
        assert!(cmd.contains(&"8000"));
        assert!(cmd.contains(&"9090"));

        let main_c = &n
            .object
            .pointer("/spec/template/spec/containers/0")
            .unwrap();
        assert!(main_c.get("volumeMounts").is_none());

        let svc = n
            .service("team-a", &cfg.labels.workload, Some("uid-1"))
            .unwrap();
        let svc_ports = svc["spec"]["ports"].as_array().unwrap();
        assert_eq!(svc_ports.len(), 1);
        assert_eq!(svc_ports[0]["port"], DEFAULT_TUNNEL_PORT);
        assert_eq!(svc_ports[0]["name"], "tunnel");
    }

    #[test]
    fn ghostunnel_backend_injects_per_port_sidecars_and_maps_service_ports() {
        let cfg = Config {
            expose_mode: ExposeMode::Ghostunnel,
            tunnel: Some(TunnelConfig {
                backend: TunnelBackend::Ghostunnel,
                image: "ghostunnel/ghostunnel:v1.8.3".into(),
                trust_domain: "cluster.local".into(),
                spiffe_socket: DEFAULT_SPIFFE_SOCKET.into(),
                port: DEFAULT_TUNNEL_PORT,
            }),
            ..Config::default()
        };
        let caller = run_caller();
        let queue = QueueName::parse("gpu").unwrap();
        let n = normalize(deployment(), &caller, &queue, &cfg)
            .unwrap()
            .exposing(&[8000, 9090])
            .unwrap()
            .tunneling(&caller, &cfg)
            .unwrap();

        let inits = n
            .object
            .pointer("/spec/template/spec/initContainers")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(inits.len(), 2);
        assert_eq!(inits[0]["name"], "crucible-tunnel-8000");
        assert_eq!(inits[1]["name"], "crucible-tunnel-9090");
        let args0: Vec<&str> = inits[0]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(args0.contains(&"0.0.0.0:8443"));
        assert!(args0.contains(&"127.0.0.1:8000"));
        assert!(args0.contains(&"spiffe://cluster.local/crucible/run/crucible-loop-42"));

        let svc = n
            .service("team-a", &cfg.labels.workload, Some("uid-1"))
            .unwrap();
        let svc_ports = svc["spec"]["ports"].as_array().unwrap();
        assert_eq!(svc_ports.len(), 2);
        assert_eq!(svc_ports[0]["port"], 8000);
        assert_eq!(svc_ports[0]["targetPort"], 8443);
        assert_eq!(svc_ports[1]["port"], 9090);
        assert_eq!(svc_ports[1]["targetPort"], 8444);
    }

    #[test]
    fn default_tunnel_mode_refuses_naked_cluster_ip_when_unconfigured() {
        let cfg = Config::default();
        let caller = run_caller();
        let queue = QueueName::parse("gpu").unwrap();
        let err = normalize(deployment(), &caller, &queue, &cfg)
            .unwrap()
            .exposing(&[8000])
            .unwrap()
            .tunneling(&caller, &cfg)
            .unwrap_err();
        assert!(matches!(
            err,
            crate::manifest::ManifestError::ExposeTunnelUnavailable { mode: "tunnel", .. }
        ));

        let plain_cfg = Config {
            expose_mode: ExposeMode::Plaintext,
            ..Config::default()
        };
        let plain = normalize(deployment(), &caller, &queue, &plain_cfg)
            .unwrap()
            .exposing(&[8000])
            .unwrap()
            .tunneling(&caller, &plain_cfg)
            .unwrap();
        assert_eq!(plain.tunnel_port, None);
    }

    #[tokio::test]
    async fn tunnel_handler_rejects_disallowed_port_with_forbidden_status() {
        let (srv, mut cli) = duplex(4096);
        let task = tokio::spawn(async move {
            handle_tunnel_stream(srv, &[8000], "127.0.0.1")
                .await
                .unwrap();
        });
        cli.write_all(&9999u16.to_be_bytes()).await.unwrap();
        let mut status = [0u8; 1];
        cli.read_exact(&mut status).await.unwrap();
        assert_eq!(status[0], STATUS_FORBIDDEN);
        task.await.unwrap();
    }

    fn job() -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "lm-eval"},
            "spec": {"template": {"spec": {
                "restartPolicy": "Never",
                "containers": [{
                    "name": "eval",
                    "image": "quay.io/crucible-ai/lm-eval:1",
                    "env": [
                        {"name": "HTTP_PROXY", "value": "$(CRUCIBLE_KUEUE_TUNNEL_PROXY)"},
                        {"name": ENV_TUNNEL_PROXY, "value": "http://elsewhere:1"}
                    ],
                    "resources": {"requests": {"cpu": "1", "memory": "1Gi"}}
                }]
            }}}
        })
    }

    #[test]
    fn a_run_workload_with_tunnel_proxy_gets_a_proxy_sidecar_its_containers_wait_for() {
        let cfg = tunnel_cfg();
        let caller = run_caller();
        let queue = QueueName::parse("cpu").unwrap();
        let plain = normalize(job(), &caller, &queue, &cfg).unwrap();
        let unproxied = plain.plan_hash.clone();
        let n = plain.proxying(true, &caller, &cfg).unwrap();
        assert_ne!(n.plan_hash, unproxied);

        let spec = n.object.pointer("/spec/template/spec").unwrap();
        let proxy = &spec["initContainers"][0];
        assert_eq!(proxy["name"], PROXY_SIDECAR_NAME);
        assert_eq!(proxy["restartPolicy"], "Always");
        assert_eq!(proxy["startupProbe"]["tcpSocket"]["port"], 8854);
        let cmd: Vec<&str> = proxy["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for arg in [
            "tunnel-proxy",
            "127.0.0.1:8854",
            "run-42",
            "team-a",
            "cluster.local",
        ] {
            assert!(cmd.contains(&arg), "{arg} missing from {cmd:?}");
        }
        assert!(spec["volumes"].as_array().unwrap().iter().any(|v| {
            v["name"] == SPIFFE_VOLUME_NAME && v["csi"]["driver"] == SPIFFE_CSI_DRIVER
        }));
        let eval = &spec["containers"][0];
        assert_eq!(
            eval["env"],
            json!([
                {"name": ENV_TUNNEL_PROXY, "value": "http://127.0.0.1:8854"},
                {"name": "HTTP_PROXY", "value": "$(CRUCIBLE_KUEUE_TUNNEL_PROXY)"}
            ])
        );
        assert!(eval.get("volumeMounts").is_none());
    }

    #[test]
    fn tunnel_proxy_is_refused_off_a_run_or_without_the_crucible_tunnel() {
        let queue = QueueName::parse("cpu").unwrap();
        let refused = |caller: &Caller, cfg: &Config| {
            normalize(job(), caller, &queue, cfg)
                .unwrap()
                .proxying(true, caller, cfg)
                .unwrap_err()
        };
        let person = Caller {
            owner: OwnerKind::Person,
            kube_user: "alice".into(),
            ..run_caller()
        };
        assert!(matches!(
            refused(&person, &tunnel_cfg()),
            crate::manifest::ManifestError::TunnelProxyUnavailable { .. }
        ));
        let plain = Config {
            expose_mode: ExposeMode::Plaintext,
            ..tunnel_cfg()
        };
        assert!(matches!(
            refused(&run_caller(), &plain),
            crate::manifest::ManifestError::TunnelProxyUnavailable { .. }
        ));
        let unproxied = normalize(job(), &run_caller(), &queue, &Config::default()).unwrap();
        let hash = unproxied.plan_hash.clone();
        let off = unproxied
            .proxying(false, &run_caller(), &Config::default())
            .unwrap();
        assert_eq!(off.plan_hash, hash);
    }
}
