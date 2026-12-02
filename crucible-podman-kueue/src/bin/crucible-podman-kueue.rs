use anyhow::Context;
use clap::Parser;
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::{JwksTls, ResourceServer, ResourceServerConfig, TrustedIssuer};
use crucible_podman_kueue::acl::{SCOPE_READ, SCOPE_SUBMIT};
use crucible_podman_kueue::config::Config;
use crucible_podman_kueue::podman::{HostRuntime, SshPodmanHost};
use crucible_podman_kueue::scheduler::Scheduler;
use crucible_podman_kueue::store::Store;
use crucible_podman_kueue::{Options, install_tls_provider, router};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;

/// Serve the crucible-podman-kueue MCP endpoint over remote SSH/Podman hosts.
#[derive(Parser)]
struct Cli {
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_KUEUE_BIND",
        default_value = "0.0.0.0:8851"
    )]
    bind: String,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_CONFIG")]
    config: PathBuf,
    #[arg(
        long,
        env = "CRUCIBLE_PODMAN_KUEUE_STATE_DB",
        default_value = "crucible-podman-kueue.sqlite"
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
        value_parser = TrustedIssuer::runs,
        required_unless_present = "person_issuers"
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
        value_delimiter = ',',
        required = true
    )]
    resources: Vec<url::Url>,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_JWKS_CA")]
    jwks_ca: Option<PathBuf>,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_INSECURE_JWKS_HTTP")]
    insecure_jwks_http: bool,
    #[arg(long, env = "CRUCIBLE_PODMAN_KUEUE_TOOL_POLICY")]
    tool_policy: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    install_tls_provider();
    let cli = Cli::parse();

    let config = Arc::new(
        Config::from_file(&cli.config)
            .with_context(|| format!("loading config {}", cli.config.display()))?,
    );
    let store = Arc::new(
        Store::open(&cli.state_db)
            .with_context(|| format!("opening state database {}", cli.state_db.display()))?,
    );

    let mut hosts: BTreeMap<String, Arc<dyn HostRuntime>> = BTreeMap::new();
    for (name, host_cfg) in &config.hosts {
        hosts.insert(name.clone(), Arc::new(SshPodmanHost::new(host_cfg.clone())));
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
                scopes_supported: vec![SCOPE_READ.to_string(), SCOPE_SUBMIT.to_string()],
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

    let app = router(
        scheduler,
        Options {
            oidc,
            policy,
            allowed_hosts: cli.allowed_hosts,
            hooks: Vec::new(),
        },
    );

    let listener = TcpListener::bind(&cli.bind)
        .await
        .with_context(|| format!("binding listener on {}", cli.bind))?;
    tracing::info!(bind = %cli.bind, "crucible-podman-kueue listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving HTTP")?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
