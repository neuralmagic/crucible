use anyhow::Context;
use clap::{Parser, Subcommand};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::{JwksTls, ResourceServer, ResourceServerConfig, TrustedIssuer};
use crucible_podman_kueue::acl::{SCOPE_EXEC, SCOPE_READ, SCOPE_SUBMIT};
use crucible_podman_kueue::config::{Config, GpuCoordinatorMode};
use crucible_podman_kueue::grpc::{AgentTlsConfig, GrpcPodmanHost, serve_agent};
use crucible_podman_kueue::local_podman::{LocalHostConfig, LocalPodmanHost};
use crucible_podman_kueue::podman::{HostRuntime, SshPodmanHost};
use crucible_podman_kueue::scheduler::Scheduler;
use crucible_podman_kueue::store::Store;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Subcommand)]
enum Command {
    #[command(
        about = "Run the target-side mTLS gRPC agent on a GPU host, speaking locally to podman.sock, nvidia-smi, and canhazgpu"
    )]
    Agent(AgentCli),
}

#[derive(Parser)]
struct AgentCli {
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_AGENT_BIND",
        default_value = "0.0.0.0:8443"
    )]
    bind: SocketAddr,
    #[arg(long, env = "CRUCIBLE_PODMAN_AGENT_HOST_NAME", default_value = "local")]
    host_name: String,
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_AGENT_SOCKET",
        default_value = "/run/podman/podman.sock"
    )]
    podman_socket: PathBuf,
    #[arg(long, env = "CRUCIBLE_PODMAN_AGENT_TLS_CERT")]
    tls_cert: Option<PathBuf>,
    #[arg(long, env = "CRUCIBLE_PODMAN_AGENT_TLS_KEY")]
    tls_key: Option<PathBuf>,
    #[arg(long, env = "CRUCIBLE_PODMAN_AGENT_CLIENT_CA")]
    client_ca: Option<PathBuf>,
    #[arg(long, env = "CRUCIBLE_PODMAN_AGENT_INSECURE_PLAINTEXT")]
    insecure_plaintext: bool,
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_AGENT_CANHAZGPU_BIN",
        default_value = "canhazgpu"
    )]
    canhazgpu_bin: String,
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_AGENT_GPU_COORDINATOR",
        default_value = "auto"
    )]
    gpu_coordinator: String,
}

#[derive(Parser)]
#[command(
    name = "crucible-podman-kueue",
    about = "Serve the crucible-podman-kueue MCP endpoint or target-side gRPC agent",
    version,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_KUEUE_BIND",
        default_value = "0.0.0.0:8851"
    )]
    bind: String,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_CONFIG")]
    config: Option<PathBuf>,
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_KUEUE_STATE_DB",
        default_value = "podman-kueue.db"
    )]
    state_db: PathBuf,
    #[arg(
        long = "allowed-host",
        env = "CRUCIBLE_PODMAN_KUEUE_ALLOWED_HOSTS",
        value_delimiter = ','
    )]
    allowed_hosts: Vec<String>,
    #[arg(
        long = "run-issuer",
        env = "CRUCIBLE_PODMAN_KUEUE_RUN_ISSUERS",
        value_delimiter = ',',
        value_parser = TrustedIssuer::runs
    )]
    run_issuers: Vec<TrustedIssuer>,
    #[arg(
        long = "person-issuer",
        env = "CRUCIBLE_PODMAN_KUEUE_PERSON_ISSUERS",
        value_delimiter = ',',
        value_parser = TrustedIssuer::people
    )]
    person_issuers: Vec<TrustedIssuer>,
    #[arg(
        long = "resource",
        env = "CRUCIBLE_PODMAN_KUEUE_RESOURCES",
        value_delimiter = ','
    )]
    resources: Vec<url::Url>,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_JWKS_CA")]
    jwks_ca: Option<PathBuf>,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_INSECURE_JWKS_HTTP")]
    insecure_jwks_http: bool,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_TOOL_POLICY")]
    tool_policy: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("invalid --gpu-coordinator {got:?}; expected auto, canhazgpu, probe, or none")]
    InvalidGpuCoordinator { got: String },
    #[error("at least one --run-issuer or --person-issuer is required")]
    MissingIssuer,
    #[error("at least one --resource URL is required")]
    MissingResource,
}

fn parse_gpu_coordinator(raw: &str) -> Result<GpuCoordinatorMode, CliError> {
    match raw {
        "auto" => Ok(GpuCoordinatorMode::Auto),
        "canhazgpu" => Ok(GpuCoordinatorMode::Canhazgpu),
        "probe" => Ok(GpuCoordinatorMode::Probe),
        "none" => Ok(GpuCoordinatorMode::None),
        other => Err(CliError::InvalidGpuCoordinator {
            got: other.to_string(),
        }),
    }
}

async fn run_agent(cli: AgentCli) -> anyhow::Result<()> {
    let gpu_coordinator = parse_gpu_coordinator(&cli.gpu_coordinator)?;
    let tls = if cli.insecure_plaintext {
        None
    } else {
        Some(AgentTlsConfig {
            cert_path: cli
                .tls_cert
                .context("--tls-cert is required unless --insecure-plaintext is set")?,
            key_path: cli
                .tls_key
                .context("--tls-key is required unless --insecure-plaintext is set")?,
            client_ca_path: cli
                .client_ca
                .context("--client-ca is required for mTLS unless --insecure-plaintext is set")?,
        })
    };
    let runtime: Arc<dyn HostRuntime> = Arc::new(LocalPodmanHost::new(LocalHostConfig {
        host_name: cli.host_name.clone(),
        podman_socket: cli.podman_socket.clone(),
        gpu_coordinator,
        canhazgpu_bin: cli.canhazgpu_bin,
    }));
    tracing::info!(
        bind = %cli.bind,
        socket = %cli.podman_socket.display(),
        mtls = tls.is_some(),
        "crucible-podman-kueue agent listening"
    );
    serve_agent(cli.bind, runtime, tls).await
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    crucible_podman_kueue::install_tls_provider();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    if let Some(Command::Agent(agent_cli)) = cli.command {
        return run_agent(agent_cli).await;
    }

    let config_path = cli.config.context("--config is required")?;
    if cli.run_issuers.is_empty() && cli.person_issuers.is_empty() {
        return Err(CliError::MissingIssuer.into());
    }
    if cli.resources.is_empty() {
        return Err(CliError::MissingResource.into());
    }

    let config = Arc::new(
        Config::from_file(&config_path)
            .with_context(|| format!("loading config {}", config_path.display()))?,
    );
    let store = Arc::new(
        Store::open(&cli.state_db)
            .with_context(|| format!("opening state database {}", cli.state_db.display()))?,
    );

    let mut hosts: BTreeMap<String, Arc<dyn HostRuntime>> = BTreeMap::new();
    for (name, host_cfg) in &config.hosts {
        let rt: Arc<dyn HostRuntime> = match &host_cfg.grpc {
            Some(grpc_cfg) => Arc::new(
                GrpcPodmanHost::new(host_cfg, grpc_cfg)
                    .with_context(|| format!("initializing gRPC host {name}"))?,
            ),
            None => Arc::new(SshPodmanHost::new(host_cfg.clone())),
        };
        hosts.insert(name.clone(), rt);
    }

    let scheduler = Arc::new(Scheduler::new(config, store, hosts));
    scheduler.refresh_hardware().await;
    let _reconciler = scheduler.spawn_reconciler();

    let mut issuers = cli.run_issuers;
    issuers.extend(cli.person_issuers);
    let tls = JwksTls {
        ca_bundle: cli.jwks_ca.clone(),
        insecure_http: cli.insecure_jwks_http,
    };

    let oidc = Arc::new(
        ResourceServer::new(
            ResourceServerConfig {
                issuers,
                resources: cli.resources,
                required_scopes: Vec::new(),
                scopes_supported: vec![
                    SCOPE_READ.to_string(),
                    SCOPE_SUBMIT.to_string(),
                    SCOPE_EXEC.to_string(),
                ],
                resource_name: Some("crucible-podman-kueue".to_string()),
                cluster: None,
            },
            &tls,
        )
        .context("initializing OIDC resource server")?,
    );

    let policy = match &cli.tool_policy {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading tool policy {}", path.display()))?;
            ToolPolicy::from_toml(&text)
                .with_context(|| format!("parsing tool policy {}", path.display()))?
        }
        None => ToolPolicy::default(),
    };

    let app = crucible_podman_kueue::router(
        scheduler,
        crucible_podman_kueue::Options {
            oidc,
            policy,
            allowed_hosts: cli.allowed_hosts,
            hooks: Vec::new(),
        },
    );

    let listener = tokio::net::TcpListener::bind(&cli.bind)
        .await
        .with_context(|| format!("binding {}", cli.bind))?;
    tracing::info!(bind = %cli.bind, "crucible-podman-kueue listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving HTTP")?;
    Ok(())
}
