use anyhow::Context;
use clap::{ArgAction, Parser};
use crucible_kueue::access::{SCOPE_READ, SCOPE_SUBMIT};
use crucible_kueue::caller::Manager;
use crucible_kueue::collector::{self, Collector};
use crucible_kueue::config::{
    self, ClaimMap, Config, Hardware, Labels, Lifetimes, Ownership, PullSecret, QueueVerb,
};
use crucible_kueue::profile::Profile;
use crucible_kueue::results::store::Store;
use crucible_kueue::tunnel::{self, ExposeMode, TunnelBackend, TunnelConfig};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::{JwksTls, TrustedIssuer};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

/// Serve the crucible-kueue MCP endpoint.
#[derive(Parser)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Listen address.
    #[arg(long, env = "CRUCIBLE_KUEUE_BIND", default_value = "0.0.0.0:8850")]
    bind: String,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_TLS_CERT",
        requires = "tls_key",
        help = "PEM certificate chain for serving HTTPS."
    )]
    tls_cert: Option<PathBuf>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_TLS_KEY",
        requires = "tls_cert",
        help = "PEM private key for serving HTTPS."
    )]
    tls_key: Option<PathBuf>,
    /// Kubeconfig context; unset uses in-cluster config or the current context.
    #[arg(long, env = "CRUCIBLE_KUEUE_CONTEXT")]
    context: Option<String>,
    /// Extra Host header values to accept besides loopback, e.g. the Service DNS name.
    #[arg(
        long = "allowed-host",
        env = "CRUCIBLE_KUEUE_ALLOWED_HOSTS",
        value_delimiter = ','
    )]
    allowed_hosts: Vec<String>,
    /// Accept runs' access tokens from an OAuth issuer (the crucible controller), as
    /// `<issuer>=<jwks uri>`. Repeatable.
    #[arg(
        long = "run-issuer",
        env = "CRUCIBLE_KUEUE_RUN_ISSUERS",
        value_delimiter = ',',
        value_parser = TrustedIssuer::runs,
        required_unless_present = "person_issuers",
        requires = "cluster"
    )]
    run_issuers: Vec<TrustedIssuer>,
    /// Accept people's access tokens from an OAuth issuer (the crucible controller, or another
    /// OIDC issuer), as `<issuer>=<jwks uri>`.
    /// Repeatable; needs --kube-authz.
    #[arg(
        long = "person-issuer",
        env = "CRUCIBLE_KUEUE_PERSON_ISSUERS",
        value_delimiter = ',',
        value_parser = TrustedIssuer::people,
        requires = "resources",
        requires = "kube_authz"
    )]
    person_issuers: Vec<TrustedIssuer>,
    /// The cluster this server acts on, as the issuer names it: a token's `kube_cluster` must
    /// name it. Required with `--run-issuer`; without run issuers, unset accepts people's tokens
    /// for any cluster.
    #[arg(long = "cluster", env = "CRUCIBLE_KUEUE_CLUSTER")]
    cluster: Option<String>,
    /// This server's canonical MCP URLs; an access token's aud must name one.
    #[arg(
        long = "resource",
        env = "CRUCIBLE_KUEUE_RESOURCES",
        value_delimiter = ',',
        required = true
    )]
    resources: Vec<url::Url>,
    /// PEM bundle of CAs to trust for issuers' JWKS hosts, beside the platform roots.
    #[arg(long, env = "CRUCIBLE_KUEUE_JWKS_CA")]
    jwks_ca: Option<PathBuf>,
    /// Allow plain-http JWKS URIs on non-loopback hosts. Only for a cluster network you trust.
    #[arg(long, env = "CRUCIBLE_KUEUE_INSECURE_JWKS_HTTP")]
    insecure_jwks_http: bool,
    /// TOML tool policy: CEL validate and mutate rules over tool arguments. Optional: the scopes
    /// and Kubernetes access each call needs are the server's own.
    #[arg(long, env = "CRUCIBLE_KUEUE_TOOL_POLICY")]
    tool_policy: Option<PathBuf>,
    /// Decide access checks for people's tokens with Kubernetes RBAC (SubjectAccessReview),
    /// taking the person's groups from OpenShift Group objects or the token's kube_groups claim.
    /// A run's groups always come from its own token. Turns on people's tokens.
    #[arg(long, env = "CRUCIBLE_KUEUE_KUBE_AUTHZ", value_enum)]
    kube_authz: Option<KubeAuthz>,
    /// Domain of the labels and annotations the server stamps (`<domain>/run-id`, ...).
    #[arg(long, env = "CRUCIBLE_KUEUE_LABEL_DOMAIN", default_value = config::DEFAULT_LABEL_DOMAIN)]
    label_domain: String,
    /// The managed-by label's value and the field manager of every write. Give each server in a
    /// cluster its own, so each controls only its own objects.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_MANAGER",
        default_value = config::DEFAULT_MANAGER,
        value_parser = |v: &str| Manager::parse(v)
    )]
    manager: Manager,
    /// managed: callers control only what this server created for them. rbac: any workload of a
    /// served kind their RBAC permits.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_OWNERSHIP",
        value_enum,
        default_value = "managed"
    )]
    ownership: Ownership,
    /// Manifest allowlist: strict, tenant, or a TOML profile file.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_ALLOWLIST_PROFILE",
        default_value = "strict"
    )]
    allowlist_profile: String,
    /// A Secret whose keys a pod's env may read through `secretKeyRef` under a profile that admits
    /// no other: repeat for each, or comma-separate. The caller must still be allowed to `get` it.
    #[arg(
        long = "env-secret",
        env = "CRUCIBLE_KUEUE_ENV_SECRETS",
        value_delimiter = ','
    )]
    env_secrets: Vec<String>,
    /// Claim naming the caller's Kubernetes user.
    #[arg(long, env = "CRUCIBLE_KUEUE_USER_CLAIM", default_value = "kube_user")]
    user_claim: String,
    /// Prefix for the user claim's value, matching the API server's --oidc-username-prefix.
    #[arg(long, env = "CRUCIBLE_KUEUE_USER_PREFIX", default_value = "")]
    user_prefix: String,
    /// Claim listing the caller's Kubernetes groups (with --kube-authz token).
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_GROUPS_CLAIM",
        default_value = "kube_groups"
    )]
    groups_claim: String,
    /// Claim naming a run in a run issuer's tokens; empty for none.
    #[arg(long, env = "CRUCIBLE_KUEUE_RUN_ID_CLAIM", default_value = "run_id")]
    run_id_claim: String,
    /// Claim naming the caller's default namespace.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_NAMESPACE_CLAIM",
        default_value = "namespace"
    )]
    namespace_claim: String,
    /// Claim listing the namespaces a token confines its caller to; a token without it is
    /// confined only by the served namespaces and RBAC.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_NAMESPACES_CLAIM",
        default_value = "namespaces"
    )]
    namespaces_claim: String,
    /// LocalQueue verb submitting needs: Kueue's `use`, or `get` where roles do not grant it.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_QUEUE_VERB",
        value_enum,
        default_value = "use"
    )]
    queue_verb: QueueVerb,
    /// activeDeadlineSeconds for a batch workload that sets none: seconds, or `none`.
    #[arg(long, env = "CRUCIBLE_KUEUE_DEFAULT_ACTIVE_DEADLINE", default_value = "86400", value_parser = seconds)]
    default_active_deadline: Seconds,
    /// ttlSecondsAfterFinished for a batch workload that sets none: seconds, or `none`.
    #[arg(long, env = "CRUCIBLE_KUEUE_DEFAULT_TTL_AFTER_FINISHED", default_value = "3600", value_parser = seconds)]
    default_ttl_after_finished: Seconds,
    /// Create Jobs, JobSets and PyTorchJobs suspended for Kueue to start.
    #[arg(long, env = "CRUCIBLE_KUEUE_SUSPEND", default_value_t = true, action = ArgAction::Set)]
    suspend: bool,
    /// Node resources that count as accelerators; a trailing `*` matches a prefix. Repeatable.
    #[arg(
        long = "accelerator-resource",
        env = "CRUCIBLE_KUEUE_ACCELERATOR_RESOURCES",
        value_delimiter = ','
    )]
    accelerator_resources: Vec<String>,
    /// Namespaces this server is installed in (its service account holds the workload role
    /// there). Empty discovers them by listing LocalQueues cluster-wide. Repeatable.
    #[arg(
        long = "namespace",
        env = "CRUCIBLE_KUEUE_NAMESPACES",
        value_delimiter = ','
    )]
    namespaces: Vec<String>,
    /// An image pull secret pod templates may name, as `name` or `name=registry` (a host or
    /// host/path prefix): the server adds it to any pod whose image is on that registry. With
    /// none, pod templates may name none. Repeatable.
    #[arg(
        long = "pull-secret",
        env = "CRUCIBLE_KUEUE_PULL_SECRETS",
        value_delimiter = ',',
        value_parser = PullSecret::parse
    )]
    pull_secrets: Vec<PullSecret>,
    /// The namespace run tokens' `pull_secrets` claims name Secrets in: the server reads each one
    /// a workload's images need and copies it beside the workload, owned by it. Unset, the claim
    /// is ignored.
    #[arg(long, env = "CRUCIBLE_KUEUE_RUN_PULL_SECRETS_NAMESPACE")]
    run_pull_secrets_namespace: Option<String>,
    /// A StorageClass a volume claim template may name. With none, a claim names none and takes
    /// the cluster's default class. Repeatable.
    #[arg(
        long = "storage-class",
        env = "CRUCIBLE_KUEUE_STORAGE_CLASSES",
        value_delimiter = ','
    )]
    storage_classes: Vec<String>,
    /// The cluster's DNS domain, for the host an exposed workload's Service is reached at.
    #[arg(
        long = "cluster-domain",
        env = "CRUCIBLE_KUEUE_CLUSTER_DOMAIN",
        default_value = config::DEFAULT_CLUSTER_DOMAIN
    )]
    cluster_domain: String,
    /// Node labels naming an accelerator product, first match wins. Repeatable.
    #[arg(
        long = "accelerator-product-label",
        env = "CRUCIBLE_KUEUE_ACCELERATOR_PRODUCT_LABELS",
        value_delimiter = ','
    )]
    accelerator_product_labels: Vec<String>,
    /// Node labels naming the accelerator driver version, first match wins. Repeatable.
    #[arg(
        long = "accelerator-driver-label",
        env = "CRUCIBLE_KUEUE_ACCELERATOR_DRIVER_LABELS",
        value_delimiter = ','
    )]
    accelerator_driver_labels: Vec<String>,
    /// An image holding this binary. The server runs it as `collect` beside a Job planned with
    /// `results`; it uploads the files to `--results-url`. Unset, `results` is refused.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_IMAGE",
        requires_all = ["results_url", "results_backend"]
    )]
    results_image: Option<String>,
    /// This server's base URL as workload pods reach it, e.g. its Service URL. Collectors upload
    /// to `<url>/results/upload` with a token bound to that address.
    #[arg(long, env = "CRUCIBLE_KUEUE_RESULTS_URL")]
    results_url: Option<url::Url>,
    /// PEM bundle collectors verify this server's certificate with, for an `https` results URL.
    #[arg(long, env = "CRUCIBLE_KUEUE_RESULTS_CA")]
    results_ca: Option<PathBuf>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_BUCKET",
        group = "results_backend",
        help = "S3-compatible bucket (s3://bucket[/prefix]) where uploaded results are kept until their Job is deleted"
    )]
    results_bucket: Option<crucible_objects::BucketUri>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_AWS_ROLE_ARN",
        requires_all = ["results_bucket", "results_aws_token_url", "results_aws_sa_token"],
        help = "IAM role ARN assumed with a web-identity JWT fetched from `--results-aws-token-url`"
    )]
    results_aws_role_arn: Option<String>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_AWS_TOKEN_URL",
        requires_all = ["results_aws_role_arn", "results_aws_sa_token"],
        help = "Controller endpoint exchanging this pod's service account token for an AWS web-identity JWT"
    )]
    results_aws_token_url: Option<url::Url>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_AWS_SA_TOKEN",
        requires_all = ["results_aws_role_arn", "results_aws_token_url"],
        help = "File holding the projected service account token presented to `--results-aws-token-url`"
    )]
    results_aws_sa_token: Option<PathBuf>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_STORE",
        group = "results_backend",
        help = "Local directory where uploaded results are kept until their Job is deleted, for tests and local development without an S3 bucket"
    )]
    results_store: Option<PathBuf>,
    /// The most bytes of files the server takes from one pod; an upload over it is refused and
    /// workload_results says so.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_MAX_BYTES",
        default_value_t = collector::DEFAULT_MAX_BYTES
    )]
    results_max_bytes: u64,
    /// Seconds a collector may spend uploading after its Job's containers exit; a pod's
    /// terminationGracePeriodSeconds is raised by it.
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_RESULTS_UPLOAD_SECONDS",
        default_value_t = collector::DEFAULT_UPLOAD_SECONDS
    )]
    results_upload_seconds: u32,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_CONCURRENCY_POLICY",
        help = "Declarative TOML policy mapping principals to hardware pools and GPU concurrency caps; hot-reloaded on change"
    )]
    concurrency_policy: Option<PathBuf>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_EXPOSE_MODE",
        value_enum,
        default_value = "tunnel",
        help = "How `expose` serves workload ports: `tunnel` (default, SPIRE mTLS), `ghostunnel`, or `plaintext` (opt-in naked ClusterIP)"
    )]
    expose_mode: ExposeMode,
    #[cfg(feature = "environments")]
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_MAX_ENVIRONMENTS_PER_RUN",
        default_value_t = config::DEFAULT_MAX_ENVIRONMENTS_PER_RUN,
        help = "The most environments one run may hold at a time"
    )]
    max_environments_per_run: usize,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_TUNNEL_TRUST_DOMAIN",
        help = "SPIRE trust domain for encrypted workload tunnels; required when --expose-mode is tunnel or ghostunnel"
    )]
    tunnel_trust_domain: Option<String>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_TUNNEL_IMAGE",
        help = "Image holding the tunnel sidecar binary; defaults to --results-image for `tunnel`"
    )]
    tunnel_image: Option<String>,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_TUNNEL_SPIFFE_SOCKET",
        default_value = tunnel::DEFAULT_SPIFFE_SOCKET,
        help = "SPIFFE Workload API socket path mounted in the tunnel sidecar"
    )]
    tunnel_spiffe_socket: String,
    #[arg(
        long,
        env = "CRUCIBLE_KUEUE_TUNNEL_PORT",
        default_value_t = tunnel::DEFAULT_TUNNEL_PORT,
        help = "Port the SPIRE tunnel sidecar listens on and the workload Service exposes"
    )]
    tunnel_port: u16,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Run in a workload's pod: wait for SIGTERM, then upload the files under a directory to the
    /// server.
    Collect {
        #[arg(long)]
        dir: PathBuf,
        /// The server's upload endpoint.
        #[arg(long)]
        url: String,
        /// The file holding the pod's token for the server.
        #[arg(long)]
        token: PathBuf,
        /// Seconds to keep trying after SIGTERM.
        #[arg(long)]
        seconds: u32,
        /// The address to connect to for the URL's host, in place of resolving it.
        #[arg(long)]
        address: Option<std::net::SocketAddr>,
    },
    #[command(
        about = "Run in an exposed workload's pod: terminate SPIRE mTLS from the owning run and forward to local exposed ports"
    )]
    TunnelServer {
        #[arg(long, default_value = "0.0.0.0:8443")]
        bind: String,
        #[arg(long, default_value = tunnel::DEFAULT_SPIFFE_SOCKET)]
        spiffe_socket: PathBuf,
        #[arg(long = "allow-peer", required = true)]
        allow_peers: Vec<String>,
        #[arg(long = "allow-port", required = true)]
        allow_ports: Vec<u16>,
    },
}

#[derive(Debug, thiserror::Error)]
#[error(
    "--run-id-claim \"\" names no run claim, so no run issuer's token could identify its run; \
     drop --run-issuer or name the claim"
)]
struct NoRunIdClaim;

/// A lifetime in seconds, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seconds(Option<i64>);

fn seconds(s: &str) -> Result<Seconds, String> {
    match s {
        "none" => Ok(Seconds(None)),
        n => n
            .parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
            .map(|n| Seconds(Some(n)))
            .ok_or_else(|| format!("{s:?} is neither a number of seconds nor none")),
    }
}

impl Cli {
    fn config(&self, store: Option<Store>) -> anyhow::Result<Config> {
        if self.run_id_claim.is_empty() && !self.run_issuers.is_empty() {
            return Err(NoRunIdClaim.into());
        }
        let defaults = Hardware::default();
        let or_default = |given: &[String], fallback: Vec<String>| match given.is_empty() {
            true => fallback,
            false => given.to_vec(),
        };
        Ok(Config {
            labels: Labels::new(&self.label_domain).managed_as(self.manager.clone()),
            ownership: self.ownership,
            profile: Profile::load(&self.allowlist_profile)?.with_env_secrets(&self.env_secrets),
            claims: ClaimMap {
                user: self.user_claim.clone(),
                user_prefix: self.user_prefix.clone(),
                groups: self.groups_claim.clone(),
                run_id: (!self.run_id_claim.is_empty()).then(|| self.run_id_claim.clone()),
                namespace: self.namespace_claim.clone(),
                namespaces: self.namespaces_claim.clone(),
            },
            queue_verb: self.queue_verb,
            lifetimes: Lifetimes {
                active_deadline_seconds: self.default_active_deadline.0,
                ttl_seconds_after_finished: self.default_ttl_after_finished.0,
                suspend: self.suspend,
            },
            hardware: Hardware {
                resources: or_default(&self.accelerator_resources, defaults.resources),
                product_labels: or_default(
                    &self.accelerator_product_labels,
                    defaults.product_labels,
                ),
                driver_labels: or_default(&self.accelerator_driver_labels, defaults.driver_labels),
            },
            namespaces: self.namespaces.clone(),
            pull_secrets: config::merge_pull_secrets(self.pull_secrets.clone()),
            run_pull_secret_namespace: self.run_pull_secrets_namespace.clone(),
            storage_classes: self.storage_classes.iter().cloned().collect(),
            cluster_domain: self.cluster_domain.clone(),
            results: match (&self.results_image, &self.results_url, store) {
                (Some(image), Some(url), Some(store)) => Some(Collector {
                    image: image.clone(),
                    max_bytes: self.results_max_bytes,
                    url: url.clone(),
                    ca: self
                        .results_ca
                        .as_ref()
                        .map(|path| {
                            std::fs::read_to_string(path)
                                .with_context(|| format!("reading {}", path.display()))
                        })
                        .transpose()?,
                    upload_seconds: self.results_upload_seconds,
                    store,
                }),
                (Some(_), Some(_), None) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "--results-image requires --results-bucket (s3://...) or --results-store",
                    )
                    .into());
                }
                _ => None,
            },
            expose_mode: self.expose_mode,
            tunnel: self
                .expose_mode
                .backend()
                .zip(self.tunnel_trust_domain.clone())
                .and_then(|(backend, trust_domain)| {
                    let image = self.tunnel_image.clone().or_else(|| {
                        (backend == TunnelBackend::Crucible)
                            .then(|| self.results_image.clone())
                            .flatten()
                    })?;
                    Some(TunnelConfig {
                        backend,
                        image,
                        trust_domain,
                        spiffe_socket: self.tunnel_spiffe_socket.clone(),
                        port: self.tunnel_port,
                    })
                }),
            cluster_hardware: Vec::new(),
            storage_class_details: Vec::new(),
            #[cfg(feature = "environments")]
            max_environments_per_run: self.max_environments_per_run,
            #[cfg(not(feature = "environments"))]
            max_environments_per_run: config::DEFAULT_MAX_ENVIRONMENTS_PER_RUN,
            guest_api: config::GuestApi::Service,
        })
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum KubeAuthz {
    Openshift,
    Token,
}

#[derive(Debug, thiserror::Error)]
enum AwsTokenExchangeError {
    #[error("service account token {path} is empty")]
    EmptyServiceAccountToken { path: PathBuf },
    #[error("AWS token exchange at {url} returned HTTP {status}")]
    HttpStatus {
        url: url::Url,
        status: reqwest::StatusCode,
    },
    #[error("AWS token exchange at {url} returned an empty token")]
    EmptyWebIdentityToken { url: url::Url },
}

#[derive(serde::Deserialize)]
struct AwsTokenResponse {
    token: String,
}

async fn fetch_aws_web_identity_token(
    client: &reqwest::Client,
    token_url: &url::Url,
    sa_token_path: &std::path::Path,
) -> anyhow::Result<String> {
    let sa_token = tokio::fs::read_to_string(sa_token_path)
        .await
        .with_context(|| format!("reading service account token {}", sa_token_path.display()))?;
    let sa_token = sa_token.trim();
    if sa_token.is_empty() {
        return Err(AwsTokenExchangeError::EmptyServiceAccountToken {
            path: sa_token_path.to_path_buf(),
        }
        .into());
    }
    let resp = client
        .post(token_url.clone())
        .bearer_auth(sa_token)
        .send()
        .await
        .with_context(|| format!("requesting AWS web-identity token from {token_url}"))?;
    let status = resp.status();
    let body = resp
        .bytes()
        .await
        .context("reading AWS web-identity token response")?;
    if !status.is_success() {
        return Err(AwsTokenExchangeError::HttpStatus {
            url: token_url.clone(),
            status,
        }
        .into());
    }
    let parsed: AwsTokenResponse =
        serde_json::from_slice(&body).context("parsing AWS web-identity token response")?;
    if parsed.token.trim().is_empty() {
        return Err(AwsTokenExchangeError::EmptyWebIdentityToken {
            url: token_url.clone(),
        }
        .into());
    }
    Ok(parsed.token)
}

async fn build_results_store(cli: &Cli) -> anyhow::Result<Option<Store>> {
    match (&cli.results_bucket, &cli.results_store) {
        (Some(bucket), _) => {
            if let (Some(role_arn), Some(token_url), Some(sa_token)) = (
                &cli.results_aws_role_arn,
                &cli.results_aws_token_url,
                &cli.results_aws_sa_token,
            ) {
                let client = reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(10))
                    .timeout(std::time::Duration::from_secs(20))
                    .build()
                    .context("building HTTP client for AWS token exchange")?;
                let token_url = token_url.clone();
                let sa_token = sa_token.clone();
                let session_name = cli
                    .cluster
                    .as_deref()
                    .map(|c| format!("crucible-kueue-{c}"))
                    .unwrap_or_else(|| "crucible-kueue".to_string());
                let conf = crucible_crypto::aws::web_identity_config_async(
                    role_arn.clone(),
                    session_name,
                    move || {
                        let client = client.clone();
                        let token_url = token_url.clone();
                        let sa_token = sa_token.clone();
                        Box::pin(async move {
                            fetch_aws_web_identity_token(&client, &token_url, &sa_token)
                                .await
                                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                                    e.into()
                                })
                        })
                    },
                )
                .await;
                return Ok(Some(Store::s3(
                    crucible_objects::ObjectStore::from_sdk_config(&conf, bucket.clone()),
                )));
            }
            Ok(Some(Store::s3(
                crucible_objects::ObjectStore::from_env(bucket.clone()).await,
            )))
        }
        (None, Some(path)) => Ok(Some(Store::local(path.clone()))),
        (None, None) => Ok(None),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(Command::Collect {
        dir,
        url,
        token,
        seconds,
        address,
    }) = &cli.command
    {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
        let upload = collector::Upload {
            url: url.clone(),
            address: *address,
            token: token.clone(),
            ca: std::env::var(collector::CA_ENV)
                .ok()
                .filter(|pem| !pem.trim().is_empty()),
            window: std::time::Duration::from_secs(u64::from(*seconds)),
        };
        collector::collect(dir.clone(), upload)
            .await
            .context("uploading results")?;
        return Ok(());
    }
    if let Some(Command::TunnelServer {
        bind,
        spiffe_socket,
        allow_peers,
        allow_ports,
    }) = &cli.command
    {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .with_writer(std::io::stderr)
            .with_ansi(std::io::stderr().is_terminal())
            .init();
        let peers = allow_peers
            .iter()
            .map(|p| crucible_crypto::spiffe_mtls::SpiffeId::parse(p))
            .collect::<Result<Vec<_>, _>>()
            .context("parsing --allow-peer SPIFFE IDs")?;
        let store =
            crucible_crypto::spiffe_mtls::SvidStore::watch_workload_api(spiffe_socket, None)
                .await
                .context("loading workload X.509-SVID from SPIFFE Workload API")?;
        return tunnel::serve(bind, store, peers, allow_ports.clone())
            .await
            .context("running SPIRE tunnel server");
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rmcp=warn".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let results_store = build_results_store(&cli).await?;
    let mut config = cli.config(results_store)?;
    crucible_kueue::install_tls_provider();
    let options = kube::config::KubeConfigOptions {
        context: cli.context.clone(),
        ..Default::default()
    };
    let kube_config = match &cli.context {
        Some(_) => kube::Config::from_kubeconfig(&options)
            .await
            .context("loading kubeconfig context")?,
        None => kube::Config::infer()
            .await
            .context("inferring kube config")?,
    };
    let metrics = crucible_kueue::metrics::Metrics::new().context("initializing metrics")?;
    let client = crucible_kueue::kube_telemetry::client(kube_config, Some(&metrics))
        .context("building kube client")?;
    let kueue = crucible_kueue::kueue::KueueVersion::discover(&client)
        .await
        .context("discovering the cluster's Kueue API version")?;
    tracing::info!(version = kueue.as_str(), "kueue api");
    if config.results.is_some() || config.tunnel.is_some() {
        let version = client
            .apiserver_version()
            .await
            .context("reading the cluster's Kubernetes version")?;
        if !collector::runs_sidecars(&version.major, &version.minor) {
            tracing::warn!(
                version = %version.git_version,
                "results and SPIRE tunnels need the sidecar containers of Kubernetes 1.29; disabling them"
            );
            config.results = None;
            config.tunnel = None;
        }
    }
    if let Some(collector) = &config.results {
        collector
            .store
            .check()
            .await
            .with_context(|| format!("reaching the results store {}", collector.store.label()))?;
    }
    let kinds = crucible_kueue::kinds::installed(&client)
        .await
        .context("discovering the served kinds the cluster installs")?;
    config.cluster_hardware = crucible_kueue::hardware::discover(&client, &config.hardware).await;
    config.storage_class_details =
        crucible_kueue::hardware::discover_storage_classes(&client, &config.storage_classes).await;
    tracing::info!(
        kinds = ?kinds.iter().map(|k| k.kind()).collect::<Vec<_>>(),
        ownership = ?config.ownership,
        profile = %config.profile.name,
        label_domain = %config.labels.domain,
        "serving"
    );
    let issuers: Vec<TrustedIssuer> = cli
        .run_issuers
        .into_iter()
        .chain(cli.person_issuers)
        .collect();
    let names: Vec<(&str, _)> = issuers
        .iter()
        .map(|t| (t.issuer.as_str(), t.callers))
        .collect();
    tracing::info!(issuers = ?names, resources = ?cli.resources, "accepting access tokens");
    let rs_config = crucible_mcp_auth::server::ResourceServerConfig {
        issuers,
        resources: cli.resources,
        required_scopes: vec![SCOPE_READ.to_string()],
        scopes_supported: vec![SCOPE_READ.to_string(), SCOPE_SUBMIT.to_string()],
        resource_name: Some("crucible-kueue".to_string()),
        cluster: cli.cluster,
    };
    let tls = JwksTls {
        ca_bundle: cli.jwks_ca,
        insecure_http: cli.insecure_jwks_http,
    };
    let oidc = Arc::new(
        crucible_mcp_auth::server::ResourceServer::new(rs_config, &tls)
            .context("building the resource server")?,
    );
    let policy = match &cli.tool_policy {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading tool policy {}", path.display()))?;
            let policy = ToolPolicy::from_toml(&text)
                .with_context(|| format!("loading tool policy {}", path.display()))?;
            tracing::info!(path = %path.display(), "tool policy loaded");
            policy
        }
        None => ToolPolicy::default(),
    };
    let reviewer: Option<Arc<dyn crucible_mcp_auth::access::AccessReview>> = match cli.kube_authz {
        Some(source) => {
            let groups = match source {
                KubeAuthz::Openshift => crucible_mcp_auth::kube::GroupSource::OpenShift,
                KubeAuthz::Token => crucible_mcp_auth::kube::GroupSource::Token,
            };
            tracing::info!(
                ?groups,
                "access checks decided by SubjectAccessReview; people's tokens accepted"
            );
            Some(Arc::new(
                crucible_mcp_auth::kube::SubjectAccessReviewer::new(client.clone(), groups),
            ))
        }
        None => None,
    };
    let mut hooks: Vec<Arc<dyn crucible_mcp_auth::access::CallHook>> = Vec::new();
    if let Some(path) = &cli.concurrency_policy {
        let hook = crucible_kueue::concurrency::ConcurrencyHook::load_and_spawn(
            path.clone(),
            client.clone(),
            kueue,
            config.labels.domain.clone(),
            config.labels.manager.clone(),
            Some(metrics.clone()),
        )
        .with_context(|| format!("loading concurrency policy {}", path.display()))?;
        hooks.push(Arc::new(hook));
        tracing::info!(path = %path.display(), "concurrency policy loaded with hot reload");
    }
    let app = crucible_kueue::router(
        client,
        crucible_kueue::Options {
            oidc,
            policy,
            reviewer,
            allowed_hosts: cli.allowed_hosts,
            kueue,
            kinds,
            config,
            hooks,
            metrics: Some(metrics),
        },
    );
    let listener = tokio::net::TcpListener::bind(&cli.bind)
        .await
        .with_context(|| format!("binding {}", cli.bind))?;
    let shutdown = async {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }
    };
    match (cli.tls_cert, cli.tls_key) {
        (Some(cert), Some(key)) => {
            let tls_listener = crucible_kueue::tls::TlsListener::bind(
                listener,
                crucible_kueue::tls::TlsFiles { cert, key },
            )
            .context("configuring tls listener")?;
            tracing::info!(
                bind = %cli.bind,
                path = crucible_kueue::MCP_PATH,
                tls = true,
                "serving"
            );
            axum::serve(tls_listener, app)
                .with_graceful_shutdown(shutdown)
                .await
                .context("serving https")
        }
        _ => {
            tracing::info!(
                bind = %cli.bind,
                path = crucible_kueue::MCP_PATH,
                tls = false,
                "serving"
            );
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
                .context("serving http")
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::*;
    use crucible_mcp_auth::principal::Callers;

    const RESOURCE: &str = "http://crucible-kueue.crucible-system.svc.cluster.local:8850/mcp";

    #[test]
    fn issuers_parse_as_issuer_equals_jwks_uri_and_the_flag_decides_their_callers() {
        let cli = Cli::try_parse_from([
            "crucible-kueue",
            "--run-issuer",
            "http://crucible-controller.crucible-system.svc:8080=http://crucible-controller.crucible-system.svc:8080/.well-known/jwks.json",
            "--cluster",
            "hub",
            "--person-issuer",
            "https://keycloak.example/realms/crucible=https://keycloak.auth.svc:8443/realms/crucible/protocol/openid-connect/certs?x=1",
            "--resource",
            RESOURCE,
            "--tool-policy",
            "policy.toml",
            "--kube-authz",
            "openshift",
        ])
        .unwrap();
        let shown = |issuers: &[TrustedIssuer]| {
            issuers
                .iter()
                .map(|t| (t.issuer.clone(), t.jwks_uri.to_string(), t.callers))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shown(&cli.run_issuers),
            [(
                "http://crucible-controller.crucible-system.svc:8080".to_string(),
                "http://crucible-controller.crucible-system.svc:8080/.well-known/jwks.json"
                    .to_string(),
                Callers::Runs
            )]
        );
        assert_eq!(
            shown(&cli.person_issuers),
            [(
                "https://keycloak.example/realms/crucible".to_string(),
                "https://keycloak.auth.svc:8443/realms/crucible/protocol/openid-connect/certs?x=1"
                    .to_string(),
                Callers::People
            )]
        );
    }

    #[test]
    fn no_new_flags_is_crucibles_config() {
        let cli = Cli::try_parse_from([
            "crucible-kueue",
            "--run-issuer",
            "https://a.example=https://a.example/keys",
            "--cluster",
            "hub",
            "--resource",
            RESOURCE,
        ])
        .unwrap();
        let got = cli.config(None).unwrap();
        let want = Config::default();
        assert_eq!(got.labels, want.labels);
        assert_eq!(got.ownership, want.ownership);
        assert_eq!(got.profile, want.profile);
        assert_eq!(got.claims, want.claims);
        assert_eq!(got.queue_verb, want.queue_verb);
        assert_eq!(got.lifetimes, want.lifetimes);
        assert_eq!(got.hardware, want.hardware);
        assert_eq!(got.namespaces, want.namespaces);
        assert_eq!(got.pull_secrets, want.pull_secrets);
        assert_eq!(got.results, want.results);
    }

    #[test]
    fn results_need_the_url_pods_upload_to_and_a_store() {
        let with = |extra: &[&str]| {
            let mut argv = vec![
                "crucible-kueue",
                "--run-issuer",
                "http://c:8080=http://c:8080/.well-known/jwks.json",
                "--cluster",
                "hub",
                "--resource",
                RESOURCE,
                "--results-image",
                "quay.io/example/crucible-kueue:1",
            ];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        assert!(with(&[]).is_err());
        assert!(with(&["--results-url", "http://k:8850"]).is_err());
        assert!(with(&["--results-url", "http://k:8850", "--results-store", "/s"]).is_ok());
    }

    #[test]
    fn collect_is_a_subcommand_that_needs_no_server_flags() {
        let cli = Cli::try_parse_from([
            "crucible-kueue",
            "collect",
            "--dir",
            "/crucible-results",
            "--url",
            "https://k:8850/results/upload",
            "--token",
            "/var/run/secrets/crucible-results/token",
            "--seconds",
            "600",
            "--address",
            "10.0.0.7:8850",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Collect { dir, url, token, seconds: 600, address: Some(address) })
                if address.to_string() == "10.0.0.7:8850"
                    && dir.as_os_str() == "/crucible-results"
                    && url == "https://k:8850/results/upload"
                    && token.as_os_str() == "/var/run/secrets/crucible-results/token"
        ));
        assert!(Cli::try_parse_from(["crucible-kueue", "collect"]).is_err());
    }

    #[test]
    fn the_manager_names_labels_and_writes_and_must_be_a_dns_label() {
        let parse = |manager: &str| {
            Cli::try_parse_from([
                "crucible-kueue",
                "--run-issuer",
                "https://a.example=https://a.example/keys",
                "--cluster",
                "hub",
                "--resource",
                RESOURCE,
                "--manager",
                manager,
            ])
        };
        let config = parse("team-b-kueue").unwrap().config(None).unwrap();
        assert_eq!(config.labels.manager.as_str(), "team-b-kueue");
        assert_eq!(config.labels.managed_by, "crucible.dev/managed-by");
        for bad in ["", "Team_B", "a/b"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn run_issuers_need_a_run_claim() {
        let cli = Cli::try_parse_from([
            "crucible-kueue",
            "--run-issuer",
            "https://a.example=https://a.example/keys",
            "--cluster",
            "hub",
            "--resource",
            RESOURCE,
            "--run-id-claim",
            "",
        ])
        .unwrap();
        let error = cli.config(None).err().unwrap();
        assert!(error.downcast_ref::<NoRunIdClaim>().is_some(), "{error}");
    }

    #[test]
    fn a_generic_deployment_is_configured_through_flags() {
        let cli = Cli::try_parse_from([
            "crucible-kueue",
            "--person-issuer",
            "https://idp.example/realms/r=https://idp.example/realms/r/certs",
            "--resource",
            RESOURCE,
            "--kube-authz",
            "token",
            "--label-domain",
            "kueue-mcp.example.com",
            "--ownership",
            "rbac",
            "--allowlist-profile",
            "tenant",
            "--env-secret",
            "hf-token,gated",
            "--user-claim",
            "preferred_username",
            "--user-prefix",
            "oidc:",
            "--groups-claim",
            "groups",
            "--run-id-claim",
            "",
            "--queue-verb",
            "get",
            "--default-active-deadline",
            "none",
            "--default-ttl-after-finished",
            "600",
            "--suspend",
            "false",
            "--accelerator-resource",
            "nvidia.com/gpu,example.com/npu",
            "--namespace",
            "ml-a,ml-b",
            "--pull-secret",
            "quay-pull=quay.io/example,quay-pull=quay.io/crucible,public-only",
            "--storage-class",
            "gpu-local,shared",
            "--storage-class",
            "gpu-local",
            "--results-image",
            "quay.io/example/crucible-kueue:1",
            "--results-url",
            "https://crucible-kueue.crucible-system.svc.cluster.local:8850",
            "--results-store",
            "/var/lib/crucible-kueue/results",
            "--results-max-bytes",
            "1048576",
            "--results-upload-seconds",
            "120",
        ])
        .unwrap();
        let store = cli.results_store.clone().map(Store::local);
        let c = cli.config(store).unwrap();
        assert_eq!(
            c.results,
            Some(Collector {
                image: "quay.io/example/crucible-kueue:1".into(),
                max_bytes: 1_048_576,
                url: "https://crucible-kueue.crucible-system.svc.cluster.local:8850"
                    .parse()
                    .unwrap(),
                ca: None,
                upload_seconds: 120,
                store: Store::local("/var/lib/crucible-kueue/results"),
            })
        );
        assert_eq!(c.labels.run_id, "kueue-mcp.example.com/run-id");
        assert_eq!(c.ownership, Ownership::Rbac);
        assert_eq!(
            c.profile,
            Profile::tenant().with_env_secrets(&["hf-token".into(), "gated".into()])
        );
        assert_eq!(c.claims.user, "preferred_username");
        assert_eq!(c.claims.user_prefix, "oidc:");
        assert_eq!(c.claims.groups, "groups");
        assert_eq!(c.claims.run_id, None);
        assert_eq!(c.queue_verb, QueueVerb::Get);
        assert_eq!(
            c.lifetimes,
            Lifetimes {
                active_deadline_seconds: None,
                ttl_seconds_after_finished: Some(600),
                suspend: false,
            }
        );
        assert_eq!(c.hardware.resources, ["nvidia.com/gpu", "example.com/npu"]);
        assert_eq!(c.namespaces, ["ml-a", "ml-b"]);
        assert_eq!(
            c.storage_classes.iter().collect::<Vec<_>>(),
            ["gpu-local", "shared"]
        );
        assert_eq!(
            c.pull_secrets,
            [
                PullSecret {
                    name: "quay-pull".into(),
                    registries: vec!["quay.io/example".into(), "quay.io/crucible".into()],
                },
                PullSecret {
                    name: "public-only".into(),
                    registries: vec![],
                },
            ]
        );
        assert_eq!(
            c.hardware.product_labels,
            Hardware::default().product_labels
        );
        assert!(seconds("-1").is_err() && seconds("soon").is_err());
    }

    #[test]
    fn an_issuer_and_resources_are_required_and_people_need_kube_authz() {
        let refused = [
            vec![],
            vec!["--resource", RESOURCE],
            vec!["--run-issuer", "https://a.example=https://a.example/keys"],
            vec![
                "--run-issuer",
                "https://a.example=https://a.example/keys",
                "--resource",
                RESOURCE,
            ],
            vec![
                "--person-issuer",
                "https://a.example=https://a.example/keys",
                "--resource",
                RESOURCE,
            ],
        ];
        for args in refused {
            assert!(
                Cli::try_parse_from(std::iter::once("crucible-kueue").chain(args.iter().copied()))
                    .is_err(),
                "{args:?}"
            );
        }
        Cli::try_parse_from([
            "crucible-kueue",
            "--run-issuer",
            "https://a.example=https://a.example/keys",
            "--cluster",
            "hub",
            "--resource",
            RESOURCE,
        ])
        .unwrap();
    }

    #[test]
    fn results_aws_federation_flags_require_each_other_and_a_bucket() {
        let base = [
            "crucible-kueue",
            "--run-issuer",
            "https://a.example=https://a.example/keys",
            "--cluster",
            "pirate",
            "--resource",
            RESOURCE,
            "--results-image",
            "quay.io/example/crucible-kueue:1",
            "--results-url",
            "https://k:8850",
            "--results-bucket",
            "s3://evidence/mpp/kueue/pirate",
        ];
        let with =
            |extra: &[&str]| Cli::try_parse_from(base.iter().copied().chain(extra.iter().copied()));
        assert!(with(&["--results-aws-role-arn", "arn:aws:iam::123456789012:role/r"]).is_err());
        assert!(
            with(&[
                "--results-aws-role-arn",
                "arn:aws:iam::123456789012:role/r",
                "--results-aws-token-url",
                "https://controller.example/aws/token?cluster=pirate",
            ])
            .is_err()
        );
        assert!(
            with(&[
                "--results-aws-role-arn",
                "arn:aws:iam::123456789012:role/r",
                "--results-aws-token-url",
                "https://controller.example/aws/token?cluster=pirate",
                "--results-aws-sa-token",
                "/var/run/secrets/aws/token",
            ])
            .is_ok()
        );
    }
}
