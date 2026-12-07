//! Standalone `crucible-jira` binary serving [`ujira::JiraMcp`] behind [`crucible_mcp_auth`].

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use crucible_jira::{MCP_PATH, Options, SCOPE_COMMENT, SCOPE_READ, SCOPE_WRITE, router};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::{JwksTls, ResourceServer, ResourceServerConfig, TrustedIssuer};
use std::path::PathBuf;
use std::sync::Arc;
use ujira::server::ToolSelection;
use ujira::{Access, Config, JiraClient};
use url::Url;

#[derive(Clone, Copy, ValueEnum)]
enum AccessArg {
    #[value(name = "read-only")]
    Read,
    #[value(name = "read-comment")]
    Comment,
    #[value(name = "read-write")]
    Write,
}

impl From<AccessArg> for Access {
    fn from(arg: AccessArg) -> Self {
        match arg {
            AccessArg::Read => Self::ReadOnly,
            AccessArg::Comment => Self::ReadComment,
            AccessArg::Write => Self::ReadWrite,
        }
    }
}

#[derive(Parser)]
#[command(name = "crucible-jira", about = "OAuth-guarded Jira MCP server")]
struct Cli {
    #[arg(long, default_value = "0.0.0.0:8850", env = "CRUCIBLE_JIRA_BIND")]
    bind: String,

    #[arg(
        long = "allowed-host",
        env = "CRUCIBLE_JIRA_ALLOWED_HOSTS",
        value_delimiter = ','
    )]
    allowed_hosts: Vec<String>,

    #[arg(long = "run-issuer", value_parser = TrustedIssuer::runs)]
    run_issuers: Vec<TrustedIssuer>,

    #[arg(long = "person-issuer", value_parser = TrustedIssuer::people)]
    person_issuers: Vec<TrustedIssuer>,

    #[arg(long = "resource", required = true)]
    resources: Vec<Url>,

    #[arg(long)]
    cluster: Option<String>,

    #[arg(long, env = "CRUCIBLE_JIRA_RUN_ID")]
    run_id: Option<String>,

    #[arg(long, env = "CRUCIBLE_JIRA_POLICY")]
    policy: Option<PathBuf>,

    #[arg(long, value_enum, env = "CRUCIBLE_JIRA_ACCESS")]
    access: Option<AccessArg>,

    #[arg(long, env = "CRUCIBLE_JIRA_TOOLS")]
    tools: Option<ToolSelection>,

    #[arg(long)]
    jwks_ca: Option<PathBuf>,

    #[arg(long)]
    insecure_jwks_http: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    crucible_jira::install_tls_provider();

    let mut cfg = Config::from_env().context(
        "loading Jira credentials from JIRA_URL, JIRA_EMAIL/JIRA_USERNAME, JIRA_API_TOKEN",
    )?;
    if let Some(access) = cli.access {
        cfg.access = access.into();
    }
    let jira = Arc::new(JiraClient::new(cfg));

    let policy = match &cli.policy {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading policy {}", path.display()))?;
            ToolPolicy::from_toml(&text)
                .with_context(|| format!("parsing policy {}", path.display()))?
        }
        None => ToolPolicy::default(),
    };

    let issuers: Vec<TrustedIssuer> = cli
        .run_issuers
        .into_iter()
        .chain(cli.person_issuers)
        .collect();

    let rs_config = ResourceServerConfig {
        issuers,
        resources: cli.resources,
        required_scopes: vec![SCOPE_READ.to_string()],
        scopes_supported: vec![
            SCOPE_READ.to_string(),
            SCOPE_COMMENT.to_string(),
            SCOPE_WRITE.to_string(),
        ],
        resource_name: Some("crucible-jira".to_string()),
        cluster: cli.cluster,
    };
    let tls = JwksTls {
        ca_bundle: cli.jwks_ca,
        insecure_http: cli.insecure_jwks_http,
    };
    let oidc =
        Arc::new(ResourceServer::new(rs_config, &tls).context("building OAuth resource server")?);

    let app = router(
        jira,
        Options {
            oidc,
            policy,
            allowed_hosts: cli.allowed_hosts,
            tools: cli.tools,
            run_id: cli.run_id,
        },
    );
    let listener = tokio::net::TcpListener::bind(&cli.bind)
        .await
        .with_context(|| format!("binding {}", cli.bind))?;
    tracing::info!(bind = %cli.bind, path = MCP_PATH, "serving crucible-jira");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving http")
}
