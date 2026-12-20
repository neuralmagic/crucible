//! Agent Substrate (`agent-substrate/substrate` v1.1.0) sandbox backend.
//!
//! Drives actor lifecycle over `substrate.ateapi.v1.Control` gRPC (`EnsureAtespace`, `CreateActor`,
//! `GetActor`, `CreateActorEgressPolicy`, `UpdateActorEgressPolicy`, `SuspendActor`, `ResumeActor`,
//! `DeleteActor`) and optionally streams turn output from `atenet-router` (`POST /turn`). Every
//! failure is redacted and fails closed.

pub(crate) mod egress;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

use crucible::ateapi::{
    ActorPhase, AteApiClient, AteApiConfig, CreateActorSpec, SuspendDurability,
};
use crucible::deadline::Deadline;
use crucible::sandbox::Disposition;
use crucible_contract::TransportCause;
use crucible_harness::redact::Redactor;

use crate::agent::agent_session::SessionTurn;
use crate::agent::event::{AgentEvent, RawStream, cost_of};
use crate::agent::turn::{TurnFailure, TurnOutcome};
use crate::args::{Paths, SandboxTurn};
use crate::report::sandbox_bind::{BindTarget, bind_sandbox};
use crate::substrate::egress::{
    EgressCompileError, SubstrateEgressPolicy, SubstrateMcpConfig, SubstrateMcpGrant,
};

/// Borrowed inputs for one Agent Substrate turn.
pub(crate) struct TurnInput<'a> {
    pub turn: &'a SandboxTurn<'a>,
    pub paths: &'a Paths,
    pub prompt: &'a str,
    pub json: bool,
    pub session: Option<&'a SessionTurn>,
    pub deadline: Option<Deadline>,
    pub disposition: Disposition,
}

pub(crate) const ENV_ENDPOINT: &str = "CRUCIBLE_SUBSTRATE_ENDPOINT";
pub(crate) const ENV_ATESPACE: &str = "CRUCIBLE_SUBSTRATE_ATESPACE";
pub(crate) const ENV_ACTOR_TEMPLATE: &str = "CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE";
pub(crate) const ENV_WORKER_POOL: &str = "CRUCIBLE_SUBSTRATE_WORKER_POOL";
pub(crate) const ENV_ROUTER_URL: &str = "CRUCIBLE_SUBSTRATE_ROUTER_URL";
pub(crate) const ENV_ACTOR_PORT: &str = "CRUCIBLE_SUBSTRATE_ACTOR_PORT";
pub(crate) const ENV_CA_FILE: &str = "CRUCIBLE_SUBSTRATE_CA_FILE";
pub(crate) const ENV_CLIENT_CERT_FILE: &str = "CRUCIBLE_SUBSTRATE_CLIENT_CERT_FILE";
pub(crate) const ENV_CLIENT_KEY_FILE: &str = "CRUCIBLE_SUBSTRATE_CLIENT_KEY_FILE";
pub(crate) const ENV_TLS_DOMAIN: &str = "CRUCIBLE_SUBSTRATE_TLS_DOMAIN";
pub(crate) const ENV_TOKEN: &str = "CRUCIBLE_SUBSTRATE_TOKEN";
pub(crate) const ENV_TOKEN_FILE: &str = "CRUCIBLE_SUBSTRATE_TOKEN_FILE";

pub(crate) const DEFAULT_ATESPACE: &str = "crucible-spike";
pub(crate) const DEFAULT_ACTOR_PORT: u16 = 80;
const TASK_RESULT_EVENT_KIND: &str = "substrate_task_result";
const TASK_RESULT_FILE: &str = "PLAN_TASK_RESULT.json";
const MAX_TASK_RESULT_BYTES: usize = 1024 * 1024;
const DEFAULT_SA_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
const ACTOR_HOST_DOMAIN: &str = "actors.resources.substrate.ate.dev";
const TARGET_ACTOR_HEADER: &str = "ate-target-actor";
const ROUTER_TURN_PATH: &str = "/turn";
const ROUTER_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CREDENTIAL_ENV_DENYLIST: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GCP_ADC_ACCESS_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

/// Bounded readiness retry settings for `atenet-router` `POST /turn`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RouterRetryPolicy {
    pub max_attempts: usize,
    pub delay: Duration,
}

impl Default for RouterRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 15,
            delay: Duration::from_millis(500),
        }
    }
}

/// Connection and placement configuration for an Agent Substrate control plane (`ateapi`).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SubstrateConfig {
    pub endpoint: String,
    pub atespace: String,
    pub actor_template: String,
    pub worker_pool: Option<String>,
    pub router_url: Option<String>,
    pub actor_port: u16,
    pub ca_file: Option<String>,
    pub client_cert_file: Option<String>,
    pub client_key_file: Option<String>,
    pub tls_domain: Option<String>,
    pub token: Option<String>,
    pub token_file: Option<String>,
}

impl fmt::Debug for SubstrateConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubstrateConfig")
            .field("endpoint", &self.endpoint)
            .field("atespace", &self.atespace)
            .field("actor_template", &self.actor_template)
            .field("worker_pool", &self.worker_pool)
            .field("router_url", &self.router_url)
            .field("actor_port", &self.actor_port)
            .field("ca_file", &self.ca_file)
            .field("client_cert_file", &self.client_cert_file)
            .field("client_key_file", &self.client_key_file)
            .field("tls_domain", &self.tls_domain)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("token_file", &self.token_file)
            .finish()
    }
}

/// Why a Substrate turn could not be dispatched or completed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SubstrateError {
    #[error(
        "substrate backend requires {var} to be set (point it at the Agent Substrate ateapi \
         endpoint or ActorTemplate)"
    )]
    MissingConfig { var: &'static str },
    #[error("substrate backend rejected invalid {var}={value:?}: {reason}")]
    InvalidConfig {
        var: &'static str,
        value: String,
        reason: &'static str,
    },
    #[error("substrate backend could not read {var} at {path}: {reason}")]
    ConfigRead {
        var: &'static str,
        path: String,
        reason: String,
    },
    #[error("engine runtime is not initialized for substrate turn")]
    EngineNotInitialized,
    #[error("ateapi {operation} failed: {message}")]
    AteApi {
        operation: &'static str,
        message: String,
    },
    #[error("substrate actor {actor} in atespace {atespace} is crashed")]
    ActorCrashed { actor: String, atespace: String },
    #[error("atenet-router request to {url} failed: {message}")]
    Router { url: String, message: String },
    #[error("atenet-router {url} returned HTTP {status}: {body}")]
    RouterStatus {
        url: String,
        status: u16,
        body: String,
    },
    #[error("agent inside substrate actor exited with code {code}")]
    AgentExit { code: i32 },
    #[error("substrate actor sandbox binding failed: {message}")]
    SandboxBind { message: String },
    #[error("substrate task result sync failed: {message}")]
    TaskResult { message: String },
    #[error(transparent)]
    Egress(#[from] EgressCompileError),
    #[error("{}", .0.note())]
    DeadlineExceeded(Deadline),
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

impl SubstrateConfig {
    #[cfg(test)]
    pub(crate) fn from_lookup(
        lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, SubstrateError> {
        Self::from_lookup_with_overrides(lookup, None, None)
    }

    pub(crate) fn from_lookup_with_overrides(
        mut lookup: impl FnMut(&str) -> Option<String>,
        template_override: Option<&str>,
        worker_pool_override: Option<&str>,
    ) -> Result<Self, SubstrateError> {
        let endpoint = non_empty(lookup(ENV_ENDPOINT))
            .ok_or(SubstrateError::MissingConfig { var: ENV_ENDPOINT })?;
        let actor_template = non_empty(template_override.map(str::to_owned))
            .or_else(|| non_empty(lookup(ENV_ACTOR_TEMPLATE)))
            .ok_or(SubstrateError::MissingConfig {
                var: ENV_ACTOR_TEMPLATE,
            })?;
        let atespace =
            non_empty(lookup(ENV_ATESPACE)).unwrap_or_else(|| DEFAULT_ATESPACE.to_owned());
        let actor_port = match non_empty(lookup(ENV_ACTOR_PORT)) {
            Some(raw) => match raw.parse::<u16>() {
                Ok(port) if port > 0 => port,
                _ => {
                    return Err(SubstrateError::InvalidConfig {
                        var: ENV_ACTOR_PORT,
                        value: raw,
                        reason: "must be an integer port in 1..=65535",
                    });
                }
            },
            None => DEFAULT_ACTOR_PORT,
        };
        let worker_pool = non_empty(worker_pool_override.map(str::to_owned))
            .or_else(|| non_empty(lookup(ENV_WORKER_POOL)));
        Ok(Self {
            endpoint,
            atespace,
            actor_template,
            worker_pool,
            router_url: non_empty(lookup(ENV_ROUTER_URL)),
            actor_port,
            ca_file: non_empty(lookup(ENV_CA_FILE)),
            client_cert_file: non_empty(lookup(ENV_CLIENT_CERT_FILE)),
            client_key_file: non_empty(lookup(ENV_CLIENT_KEY_FILE)),
            tls_domain: non_empty(lookup(ENV_TLS_DOMAIN)),
            token: non_empty(lookup(ENV_TOKEN)),
            token_file: non_empty(lookup(ENV_TOKEN_FILE)),
        })
    }

    pub(crate) fn from_env_with_overrides(
        template_override: Option<&str>,
        worker_pool_override: Option<&str>,
    ) -> Result<Self, SubstrateError> {
        Self::from_lookup_with_overrides(
            |key| std::env::var(key).ok(),
            template_override,
            worker_pool_override,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_env() -> Result<Self, SubstrateError> {
        Self::from_env_with_overrides(None, None)
    }

    pub(crate) fn to_ateapi_config(&self) -> Result<AteApiConfig, SubstrateError> {
        let ca_pem = match &self.ca_file {
            Some(path) => Some(
                std::fs::read(path).map_err(|err| SubstrateError::ConfigRead {
                    var: ENV_CA_FILE,
                    path: path.clone(),
                    reason: err.to_string(),
                })?,
            ),
            None => None,
        };
        let bearer_token = match (&self.token, &self.token_file) {
            (Some(tok), _) => Some(tok.clone()),
            (None, Some(path)) => {
                let raw =
                    std::fs::read_to_string(path).map_err(|err| SubstrateError::ConfigRead {
                        var: ENV_TOKEN_FILE,
                        path: path.clone(),
                        reason: err.to_string(),
                    })?;
                non_empty(Some(raw))
            }
            (None, None) => non_empty(std::fs::read_to_string(DEFAULT_SA_TOKEN_PATH).ok()),
        };
        Ok(AteApiConfig {
            endpoint: self.endpoint.clone(),
            ca_pem,
            tls_domain: self.tls_domain.clone(),
            bearer_token,
        })
    }
}

pub(crate) fn actor_name_for_key(key: &str) -> String {
    let digest = crucible_contract::artifact::sha256_hex(key.as_bytes());
    let suffix = &digest[..16];
    let prefix: String = key
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() { c } else { '-' }
        })
        .take(40)
        .collect();
    let trimmed = prefix.trim_matches('-');
    if trimmed.is_empty() {
        format!("act-{suffix}")
    } else {
        format!("act-{trimmed}-{suffix}")
    }
}

fn router_host_header(actor: &str, atespace: &str, port: u16) -> String {
    if port == 80 {
        format!("{actor}.{atespace}.{ACTOR_HOST_DOMAIN}")
    } else {
        format!("{actor}.{atespace}.{ACTOR_HOST_DOMAIN}:{port}")
    }
}

fn is_retryable_router_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 502..=504)
}

async fn with_deadline<T>(
    deadline: Option<&Deadline>,
    fut: impl Future<Output = Result<T, SubstrateError>>,
) -> Result<T, SubstrateError> {
    let Some(deadline) = deadline else {
        return fut.await;
    };
    let remaining = deadline.at().saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(SubstrateError::DeadlineExceeded(deadline.clone()));
    }
    match tokio::time::timeout(remaining, fut).await {
        Ok(res) => res,
        Err(_) => Err(SubstrateError::DeadlineExceeded(deadline.clone())),
    }
}

fn is_grpc_code(err: &anyhow::Error, code: tonic::Code) -> bool {
    err.downcast_ref::<tonic::Status>()
        .is_some_and(|s| s.code() == code)
}

fn ateapi_err(operation: &'static str, err: anyhow::Error) -> SubstrateError {
    SubstrateError::AteApi {
        operation,
        message: format!("{err:#}"),
    }
}

#[tracing::instrument(
    name = "substrate.ensure_actor",
    skip_all,
    fields(
        atespace = %cfg.atespace,
        actor = actor_name,
        template = %cfg.actor_template,
        worker_pool = cfg.worker_pool.as_deref().unwrap_or(""),
        is_resume,
    )
)]
async fn ensure_actor_running(
    client: &AteApiClient,
    cfg: &SubstrateConfig,
    actor_name: &str,
    egress_rules: Vec<crucible::ateapi::EgressRule>,
    bind_target: Option<&BindTarget>,
    bind_required: bool,
    is_resume: bool,
) -> Result<(), SubstrateError> {
    let actor = if is_resume {
        client
            .get_actor(&cfg.atespace, actor_name)
            .await
            .map_err(|err| ateapi_err("GetActor", err))?
    } else {
        match client
            .create_actor(CreateActorSpec {
                atespace: &cfg.atespace,
                name: actor_name,
                template_namespace: &cfg.atespace,
                template_name: &cfg.actor_template,
                worker_pool: cfg.worker_pool.as_deref(),
            })
            .await
        {
            Ok(actor) => actor,
            Err(err) if is_grpc_code(&err, tonic::Code::AlreadyExists) => client
                .get_actor(&cfg.atespace, actor_name)
                .await
                .map_err(|get_err| ateapi_err("GetActor", get_err))?,
            Err(err) => return Err(ateapi_err("CreateActor", err)),
        }
    };

    if bind_required {
        let Some(target) = bind_target else {
            return Err(SubstrateError::SandboxBind {
                message: "CRUCIBLE_AGENT_SERVERS is set but controller run bind env is missing"
                    .to_owned(),
            });
        };
        let binding = crucible_contract::sandbox::SandboxBinding {
            sandbox_id: crucible_contract::sandbox::substrate_sandbox_id(&cfg.atespace, actor_name),
            workdir: Some("/tmp/crucible-turns".to_owned()),
            substrate_atespace: Some(cfg.atespace.clone()),
        };
        bind_sandbox(target, &binding)
            .await
            .map_err(|err| SubstrateError::SandboxBind {
                message: err.to_string(),
            })?;
    }

    let _ = client
        .upsert_actor_egress_policy(&cfg.atespace, actor_name, egress_rules)
        .await
        .map_err(|err| ateapi_err("UpsertActorEgressPolicy", err))?;

    match actor.phase() {
        ActorPhase::Running => Ok(()),
        ActorPhase::Crashed | ActorPhase::Deleting => Err(SubstrateError::ActorCrashed {
            actor: actor_name.to_owned(),
            atespace: cfg.atespace.clone(),
        }),
        ActorPhase::Unspecified
        | ActorPhase::Resuming
        | ActorPhase::Suspending
        | ActorPhase::Suspended
        | ActorPhase::Reverting => {
            let resumed = client
                .resume_actor(&cfg.atespace, actor_name)
                .await
                .map_err(|err| ateapi_err("ResumeActor", err))?;
            if matches!(resumed.phase(), ActorPhase::Crashed | ActorPhase::Deleting) {
                return Err(SubstrateError::ActorCrashed {
                    actor: actor_name.to_owned(),
                    atespace: cfg.atespace.clone(),
                });
            }
            Ok(())
        }
    }
}

#[tracing::instrument(
    name = "substrate.apply_disposition",
    skip(client),
    fields(atespace, actor = actor_name, disposition = ?disposition, turn_failed)
)]
async fn apply_disposition(
    client: &AteApiClient,
    atespace: &str,
    actor_name: &str,
    disposition: Disposition,
    turn_failed: bool,
) -> Result<(), SubstrateError> {
    match disposition {
        Disposition::Hibernate if turn_failed => {
            match client.revert_actor(atespace, actor_name).await {
                Ok(_) => Ok(()),
                Err(err) if is_grpc_code(&err, tonic::Code::FailedPrecondition) => {
                    let _ = client
                        .suspend_actor_with_durability(
                            atespace,
                            actor_name,
                            SuspendDurability::Synchronous,
                        )
                        .await
                        .map_err(|s_err| ateapi_err("SuspendActor", s_err))?;
                    Ok(())
                }
                Err(err) => Err(ateapi_err("RevertActor", err)),
            }
        }
        Disposition::Hibernate => {
            let _ = client
                .suspend_actor_with_durability(atespace, actor_name, SuspendDurability::Synchronous)
                .await
                .map_err(|err| ateapi_err("SuspendActor", err))?;
            Ok(())
        }
        Disposition::Destroy => {
            let _ = client
                .suspend_actor_with_durability(
                    atespace,
                    actor_name,
                    SuspendDurability::Asynchronous,
                )
                .await;
            let _ = client
                .delete_actor(atespace, actor_name)
                .await
                .map_err(|err| ateapi_err("DeleteActor", err))?;
            Ok(())
        }
    }
}

fn try_write_task_result(
    clean_line: &str,
    workspace: &std::path::Path,
    redactor: &Redactor,
) -> Result<bool, SubstrateError> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(clean_line) else {
        return Ok(false);
    };
    if val.get("v").and_then(serde_json::Value::as_u64) != Some(1)
        || val.get("kind").and_then(serde_json::Value::as_str) != Some(TASK_RESULT_EVENT_KIND)
    {
        return Ok(false);
    }
    let content = val
        .get("content")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| SubstrateError::TaskResult {
            message: "substrate_task_result frame missing string content".into(),
        })?;
    if content.len() > MAX_TASK_RESULT_BYTES {
        return Err(SubstrateError::TaskResult {
            message: format!(
                "{TASK_RESULT_FILE} exceeds {MAX_TASK_RESULT_BYTES} bytes ({})",
                content.len()
            ),
        });
    }
    let redacted = redactor.text(content);
    serde_json::from_str::<serde_json::Value>(&redacted).map_err(|err| {
        SubstrateError::TaskResult {
            message: format!("{TASK_RESULT_FILE} is not valid JSON: {err}"),
        }
    })?;
    let dest = workspace.join(TASK_RESULT_FILE);
    std::fs::write(&dest, redacted.as_bytes()).map_err(|err| SubstrateError::TaskResult {
        message: format!("writing {}: {err}", dest.display()),
    })?;
    Ok(true)
}

fn emit_line(
    line: &str,
    workspace: &std::path::Path,
    redactor: &Redactor,
    cost_usd: &mut f64,
    exit_code: &mut Option<i32>,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<(), SubstrateError> {
    let clean_line = line.trim_end_matches('\r');
    if try_write_task_result(clean_line, workspace, redactor)? {
        return Ok(());
    }
    let redacted_line = redactor.text(clean_line).into_owned();
    let parsed = AgentEvent::from_json_line(clean_line);
    if let Some(ev) = parsed {
        let redacted_ev = redactor.event(&ev);
        if let Some(cost) = cost_of(&redacted_ev) {
            *cost_usd = cost;
        }
        if let AgentEvent::Exit { code } = *redacted_ev {
            *exit_code = Some(code);
        }
        sink(&redacted_line, RawStream::Stdout, Some(&redacted_ev));
    } else if !redacted_line.is_empty() {
        sink(&redacted_line, RawStream::Stdout, None);
    }
    Ok(())
}

struct RouterTarget<'a> {
    router_url: &'a str,
    atespace: &'a str,
    actor_name: &'a str,
    actor_port: u16,
    ca_file: Option<&'a str>,
    client_cert_file: Option<&'a str>,
    client_key_file: Option<&'a str>,
    mcp_grants: &'a [SubstrateMcpGrant],
    retry: RouterRetryPolicy,
}

fn split_pem_bundle(bundle: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let text = std::str::from_utf8(bundle).ok()?;
    let mut certs = String::new();
    let mut key = String::new();
    let mut in_cert = false;
    let mut in_key = false;
    for line in text.lines() {
        if line.starts_with("-----BEGIN CERTIFICATE-----") {
            in_cert = true;
        } else if line.starts_with("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
            in_key = true;
        }
        if in_cert {
            certs.push_str(line);
            certs.push('\n');
            if line.starts_with("-----END CERTIFICATE-----") {
                in_cert = false;
            }
        } else if in_key {
            key.push_str(line);
            key.push('\n');
            if line.starts_with("-----END ") && line.contains("PRIVATE KEY-----") {
                in_key = false;
            }
        }
    }
    if certs.is_empty() || key.is_empty() {
        None
    } else {
        Some((certs.into_bytes(), key.into_bytes()))
    }
}

fn build_router_http_client(
    url: &str,
    ca_file: Option<&str>,
    client_cert_file: Option<&str>,
    client_key_file: Option<&str>,
) -> Result<reqwest::Client, SubstrateError> {
    let mut builder = reqwest::Client::builder().connect_timeout(ROUTER_CONNECT_TIMEOUT);
    if url.starts_with("https://") {
        if let Some(ca_path) = ca_file {
            let pem = std::fs::read(ca_path).map_err(|err| SubstrateError::ConfigRead {
                var: ENV_CA_FILE,
                path: ca_path.to_owned(),
                reason: err.to_string(),
            })?;
            let cert =
                reqwest::Certificate::from_pem(&pem).map_err(|err| SubstrateError::Router {
                    url: url.to_owned(),
                    message: format!("invalid router CA PEM at {ca_path}: {err}"),
                })?;
            builder = builder.add_root_certificate(cert);
        }
        if let Some(cert_path) = client_cert_file {
            let cert_raw = std::fs::read(cert_path).map_err(|err| SubstrateError::ConfigRead {
                var: ENV_CLIENT_CERT_FILE,
                path: cert_path.to_owned(),
                reason: err.to_string(),
            })?;
            let (cert_pem, key_pem) = match client_key_file {
                Some(key_path) => {
                    let key_raw =
                        std::fs::read(key_path).map_err(|err| SubstrateError::ConfigRead {
                            var: ENV_CLIENT_KEY_FILE,
                            path: key_path.to_owned(),
                            reason: err.to_string(),
                        })?;
                    (cert_raw, key_raw)
                }
                None => split_pem_bundle(&cert_raw).ok_or_else(|| SubstrateError::Router {
                    url: url.to_owned(),
                    message: format!(
                        "router client bundle at {cert_path} must contain both certificate and private key PEM blocks (or set {ENV_CLIENT_KEY_FILE})"
                    ),
                })?,
            };
            let identity =
                reqwest::Identity::from_pkcs8_pem(&cert_pem, &key_pem).map_err(|err| {
                    SubstrateError::Router {
                        url: url.to_owned(),
                        message: format!("invalid router mTLS client identity: {err}"),
                    }
                })?;
            builder = builder.identity(identity);
        }
    }
    builder.build().map_err(|err| SubstrateError::Router {
        url: url.to_owned(),
        message: err.to_string(),
    })
}

pub(crate) fn filtered_turn_env(
    turn: &SandboxTurn<'_>,
    redactor: &Redactor,
) -> BTreeMap<String, String> {
    let declared_secret_envs: BTreeSet<&str> =
        turn.relayed_secrets.values().map(String::as_str).collect();
    let mut out = BTreeMap::new();
    for (key, val) in turn.agent.env {
        let is_denied_name = declared_secret_envs.contains(key.as_str())
            || CREDENTIAL_ENV_DENYLIST
                .iter()
                .any(|deny| key.eq_ignore_ascii_case(deny));
        let matches_redactor = redactor.text(val) != val.as_str();
        if is_denied_name || matches_redactor {
            tracing::warn!(
                key = key.as_str(),
                "stripped credential env var at substrate zero-credential boundary"
            );
            continue;
        }
        out.insert(key.clone(), val.clone());
    }
    out
}

#[tracing::instrument(
    name = "substrate.router_turn",
    skip_all,
    fields(
        atespace = target.atespace,
        actor = target.actor_name,
        actor_port = target.actor_port,
        harness = req.turn.agent.harness.as_str(),
        model = req.turn.agent.model,
    )
)]
async fn stream_router_turn(
    target: RouterTarget<'_>,
    req: &TurnInput<'_>,
    redactor: &Redactor,
    cost_usd: &mut f64,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<(), SubstrateError> {
    let url = format!(
        "{}{ROUTER_TURN_PATH}",
        target.router_url.trim_end_matches('/')
    );
    let host_header = router_host_header(target.actor_name, target.atespace, target.actor_port);
    let mut env = filtered_turn_env(req.turn, redactor);
    let trace_ctx = crate::agent::engine::current_trace_env();
    if let Some((ref tp, ref ts)) = trace_ctx {
        env.insert("TRACEPARENT".to_owned(), tp.clone());
        if let Some(ts) = ts {
            env.insert("TRACESTATE".to_owned(), ts.clone());
        }
    }
    let mcp_servers: Vec<serde_json::Value> = target
        .mcp_grants
        .iter()
        .map(|grant| {
            serde_json::json!({
                "name": grant.name,
                "url": grant.url,
                "headers": {
                    "Authorization": "Bearer substrate-egress-injected",
                },
            })
        })
        .collect();
    let payload = serde_json::json!({
        "prompt": req.prompt,
        "json": req.json,
        "session_id": req.session.map(|s| s.provider_id.as_str()),
        "harness": req.turn.agent.harness.as_str(),
        "model": req.turn.agent.model,
        "env": env,
        "mcp_servers": mcp_servers,
    });

    let http = build_router_http_client(
        &url,
        target.ca_file,
        target.client_cert_file,
        target.client_key_file,
    )?;
    let target_actor = format!("{}/{}", target.atespace, target.actor_name);

    let attempts = target.retry.max_attempts.max(1);
    let mut resp = None;
    for attempt in 1..=attempts {
        let mut req_builder = http
            .post(&url)
            .header(reqwest::header::HOST, &host_header)
            .header(TARGET_ACTOR_HEADER, &target_actor)
            .json(&payload);
        if let Some((ref tp, ref ts)) = trace_ctx {
            req_builder = req_builder.header("traceparent", tp);
            if let Some(ts) = ts {
                req_builder = req_builder.header("tracestate", ts);
            }
        }
        match req_builder.send().await {
            Ok(r) if r.status().is_success() => {
                resp = Some(r);
                break;
            }
            Ok(r) if is_retryable_router_status(r.status()) && attempt < attempts => {
                tracing::info!(
                    actor = target.actor_name,
                    attempt,
                    status = %r.status(),
                    "substrate actor /turn not ready yet; retrying"
                );
                tokio::time::sleep(target.retry.delay).await;
            }
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                return Err(SubstrateError::RouterStatus {
                    url,
                    status: status.as_u16(),
                    body,
                });
            }
            Err(err) if attempt < attempts => {
                tracing::info!(
                    actor = target.actor_name,
                    attempt,
                    error = %err,
                    "substrate actor /turn connect retry"
                );
                tokio::time::sleep(target.retry.delay).await;
            }
            Err(err) => {
                return Err(SubstrateError::Router {
                    url: url.clone(),
                    message: err.to_string(),
                });
            }
        }
    }

    let Some(mut resp) = resp else {
        return Err(SubstrateError::Router {
            url,
            message: "actor readiness retries exhausted".to_owned(),
        });
    };

    let mut exit_code = None;
    let mut buf = String::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| SubstrateError::Router {
        url: url.clone(),
        message: err.to_string(),
    })? {
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(idx) = buf.find('\n') {
            let line = buf[..idx].to_owned();
            buf.drain(..=idx);
            emit_line(
                &line,
                &req.paths.workspace,
                redactor,
                cost_usd,
                &mut exit_code,
                sink,
            )?;
        }
    }
    if !buf.is_empty() {
        emit_line(
            &buf,
            &req.paths.workspace,
            redactor,
            cost_usd,
            &mut exit_code,
            sink,
        )?;
    }
    if let Some(code) = exit_code
        && code != 0
    {
        return Err(SubstrateError::AgentExit { code });
    }
    Ok(())
}

pub(crate) async fn execute_turn(
    cfg: &SubstrateConfig,
    req: &TurnInput<'_>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<f64, (f64, SubstrateError)> {
    execute_turn_with_retry(cfg, RouterRetryPolicy::default(), req, redactor, sink).await
}

pub(crate) async fn execute_turn_with_retry(
    cfg: &SubstrateConfig,
    retry: RouterRetryPolicy,
    req: &TurnInput<'_>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<f64, (f64, SubstrateError)> {
    let mcp = SubstrateMcpConfig::from_env().map_err(|err| (0.0, SubstrateError::from(err)))?;
    let bind_target = BindTarget::from_env();
    execute_turn_with_mcp(cfg, retry, &mcp, bind_target.as_ref(), req, redactor, sink).await
}

#[tracing::instrument(
    name = "substrate_turn",
    skip_all,
    fields(
        backend = "substrate",
        workspace = %req.paths.workspace.display(),
        model = %req.turn.agent.model,
        harness = %req.turn.agent.harness.as_str(),
        atespace = %cfg.atespace,
        actor_template = %cfg.actor_template,
        worker_pool = cfg.worker_pool.as_deref().unwrap_or(""),
        disposition = ?req.disposition,
        actor = tracing::field::Empty,
        egress_digest = tracing::field::Empty,
        session = req.session.map(|s| s.logical_name.as_str()).unwrap_or(""),
        turn = req.session.map(|s| s.completed_turns + 1).unwrap_or(1),
    )
)]
pub(crate) async fn execute_turn_with_mcp(
    cfg: &SubstrateConfig,
    retry: RouterRetryPolicy,
    mcp: &SubstrateMcpConfig,
    bind_target: Option<&BindTarget>,
    req: &TurnInput<'_>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<f64, (f64, SubstrateError)> {
    let actor_name = match req.session {
        Some(session) => actor_name_for_key(&session.provider_id),
        None => actor_name_for_key(&uuid::Uuid::now_v7().to_string()),
    };
    let egress = SubstrateEgressPolicy::compile(
        &cfg.atespace,
        &actor_name,
        req.turn.openshell,
        req.turn.agent.harness,
    )
    .map_err(|err| (0.0, SubstrateError::from(err)))?;
    let egress_rules = egress
        .to_proto_rules_with_mcp(mcp)
        .map_err(|err| (0.0, SubstrateError::from(err)))?;
    let egress_digest = egress.digest();
    let span = tracing::Span::current();
    span.record("actor", actor_name.as_str());
    span.record("egress_digest", egress_digest.as_str());
    tracing::info!(
        atespace = cfg.atespace.as_str(),
        actor = actor_name.as_str(),
        worker_pool = cfg.worker_pool.as_deref().unwrap_or(""),
        allow_rules = egress.allow.len(),
        deny_rules = egress.deny.len(),
        mcp_grants = mcp.grants.len(),
        egress_digest = egress_digest.as_str(),
        "compiled atenet-egress policy for substrate actor"
    );

    let ateapi_cfg = cfg.to_ateapi_config().map_err(|err| (0.0, err))?;
    let deadline = req.deadline.as_ref();

    let client = with_deadline(deadline, async {
        AteApiClient::connect(ateapi_cfg)
            .await
            .map_err(|err| ateapi_err("connect", err))
    })
    .await
    .map_err(|err| (0.0, err))?;

    with_deadline(deadline, async {
        client
            .ensure_atespace(&cfg.atespace)
            .await
            .map_err(|err| ateapi_err("CreateAtespace", err))
    })
    .await
    .map_err(|err| (0.0, err))?;

    let is_resume = req.session.is_some_and(SessionTurn::is_resume);

    with_deadline(
        deadline,
        ensure_actor_running(
            &client,
            cfg,
            &actor_name,
            egress_rules,
            bind_target,
            !mcp.grants.is_empty(),
            is_resume,
        ),
    )
    .await
    .map_err(|err| (0.0, err))?;

    let mut cost_usd = 0.0;
    let run_result = match &cfg.router_url {
        Some(router_url) => {
            with_deadline(
                deadline,
                stream_router_turn(
                    RouterTarget {
                        router_url,
                        atespace: &cfg.atespace,
                        actor_name: &actor_name,
                        actor_port: cfg.actor_port,
                        ca_file: cfg.ca_file.as_deref(),
                        client_cert_file: cfg.client_cert_file.as_deref(),
                        client_key_file: cfg.client_key_file.as_deref(),
                        mcp_grants: &mcp.grants,
                        retry,
                    },
                    req,
                    redactor,
                    &mut cost_usd,
                    sink,
                ),
            )
            .await
        }
        None => Ok(()),
    };

    let disposition_result = apply_disposition(
        &client,
        &cfg.atespace,
        &actor_name,
        req.disposition,
        run_result.is_err(),
    )
    .await;

    match (run_result, disposition_result) {
        (Ok(()), Ok(())) => Ok(cost_usd),
        (Err(run_err), _) => Err((cost_usd, run_err)),
        (Ok(()), Err(disp_err)) => Err((cost_usd, disp_err)),
    }
}

fn fail_turn(
    cost_usd: f64,
    redactor: &Redactor,
    cause: TransportCause,
    err: SubstrateError,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    if let SubstrateError::DeadlineExceeded(deadline) = err {
        return TurnOutcome::failed(cost_usd, TurnFailure::DeadlineExceeded(deadline));
    }
    let message = redactor.text(&err.to_string()).into_owned();
    let error = AgentEvent::Error {
        error_type: "substrate".into(),
        message: message.clone(),
    };
    let ev = redactor.event(&error);
    sink("", RawStream::Stderr, Some(&ev));
    TurnOutcome::failed(cost_usd, TurnFailure::Orchestration { cause, message })
}

pub(crate) fn run_turn(
    req: TurnInput<'_>,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    let redactor = Redactor::with_rules(req.turn.secret_rules.clone());
    let cfg = match SubstrateConfig::from_env_with_overrides(
        req.turn.substrate_actor_template,
        req.turn.substrate_worker_pool,
    ) {
        Ok(cfg) => cfg,
        Err(err) => return fail_turn(0.0, &redactor, TransportCause::Gateway, err, sink),
    };
    let handle = match req.turn.engine {
        Some(handle) => handle,
        None => {
            return fail_turn(
                0.0,
                &redactor,
                TransportCause::Other,
                SubstrateError::EngineNotInitialized,
                sink,
            );
        }
    };
    match handle.block_on(execute_turn(&cfg, &req, &redactor, sink)) {
        Ok(cost_usd) => TurnOutcome::completed(cost_usd),
        Err((cost_usd, err)) => {
            let cause = match &err {
                SubstrateError::AgentExit { .. } => TransportCause::Agent,
                _ => TransportCause::Gateway,
            };
            fail_turn(cost_usd, &redactor, cause, err, sink)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use clap::Parser;
    use crucible::ateapi::{
        Actor, ActorPhase, ActorStatus, AteApiClient, AteApiConfig, EgressPolicy, MintActorJwtSpec,
        ObjectRef, ResourceMetadata,
    };
    use crucible::deadline::Deadline;
    use crucible::sandbox::Disposition;
    use crucible_harness::redact::Redactor;
    use prost::Message;

    use crate::agent::agent_session::SessionTurn;
    use crate::agent::event::{AgentEvent, RawStream};
    use crate::args::{Args, Paths};
    use crate::substrate::{
        DEFAULT_ACTOR_PORT, DEFAULT_ATESPACE, ENV_ACTOR_PORT, ENV_ACTOR_TEMPLATE, ENV_ATESPACE,
        ENV_CA_FILE, ENV_CLIENT_CERT_FILE, ENV_CLIENT_KEY_FILE, ENV_ENDPOINT, ENV_ROUTER_URL,
        ENV_TLS_DOMAIN, ENV_TOKEN, ENV_TOKEN_FILE, ENV_WORKER_POOL, RouterRetryPolicy,
        SubstrateConfig, SubstrateError, TARGET_ACTOR_HEADER, TurnInput, actor_name_for_key,
        execute_turn, execute_turn_with_retry, router_host_header, split_pem_bundle,
    };

    struct Unary<F>(F);

    impl<Req, Resp, F, Fut> tonic::server::UnaryService<Req> for Unary<F>
    where
        F: FnMut(tonic::Request<Req>) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<Resp>, tonic::Status>>,
    {
        type Response = Resp;
        type Future = Fut;
        fn call(&mut self, request: tonic::Request<Req>) -> Fut {
            (self.0)(request)
        }
    }

    async fn unary<Req, Resp, S>(
        service: S,
        req: tonic::codegen::http::Request<tonic::body::Body>,
    ) -> tonic::codegen::http::Response<tonic::body::Body>
    where
        Req: prost::Message + Default + Send + 'static,
        Resp: prost::Message + Send + 'static,
        S: tonic::server::UnaryService<Req, Response = Resp>,
    {
        tonic::server::Grpc::new(tonic_prost::ProstCodec::<Resp, Req>::default())
            .unary(service, req)
            .await
    }

    #[derive(Clone, PartialEq, Message)]
    struct Atespace {
        #[prost(message, optional, tag = "1")]
        metadata: Option<ResourceMetadata>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct CreateAtespaceRequest {
        #[prost(message, optional, tag = "1")]
        atespace: Option<Atespace>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct CreateActorRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<Actor>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct ActorRefRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<ObjectRef>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct ActorResponse {
        #[prost(message, optional, tag = "1")]
        actor: Option<Actor>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct GetActorEgressPolicyRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<ObjectRef>,
        #[prost(string, tag = "2")]
        name: String,
    }

    #[derive(Clone, PartialEq, Message)]
    struct ActorEgressPolicyRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<ObjectRef>,
        #[prost(message, optional, tag = "2")]
        egress_policy: Option<EgressPolicy>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct ProtoTimestamp {
        #[prost(int64, tag = "1")]
        seconds: i64,
        #[prost(int32, tag = "2")]
        nanos: i32,
    }

    #[derive(Clone, PartialEq, Message)]
    struct MintActorJwtRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<ObjectRef>,
        #[prost(string, repeated, tag = "2")]
        audiences: Vec<String>,
        #[prost(int64, tag = "3")]
        expiration_seconds: i64,
        #[prost(bytes = "vec", tag = "4")]
        client_certificate_sha256: Vec<u8>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct MintActorJwtResponse {
        #[prost(string, tag = "1")]
        actor_jwt: String,
        #[prost(message, optional, tag = "2")]
        expire_time: Option<ProtoTimestamp>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct MintActorCertificateRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<ObjectRef>,
        #[prost(string, tag = "2")]
        actor_uid: String,
        #[prost(bytes = "vec", tag = "3")]
        certificate_signing_request: Vec<u8>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct MintActorCertificateResponse {
        #[prost(bytes = "vec", repeated, tag = "1")]
        actor_certificates: Vec<Vec<u8>>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct SuspendOptions {
        #[prost(int32, tag = "1")]
        mode: i32,
    }

    #[derive(Clone, PartialEq, Message)]
    struct SuspendActorRequest {
        #[prost(message, optional, tag = "1")]
        actor: Option<ObjectRef>,
        #[prost(message, optional, tag = "2")]
        options: Option<SuspendOptions>,
    }

    #[derive(Default)]
    struct FakeAteState {
        calls: Vec<String>,
        actors: HashMap<String, Actor>,
        egress_policies: HashMap<String, EgressPolicy>,
        bearer_headers: Vec<Option<String>>,
        created_pools: Vec<String>,
        suspend_modes: Vec<(String, i32)>,
    }

    #[derive(Clone, Default)]
    struct FakeAteApi {
        state: Arc<Mutex<FakeAteState>>,
    }

    impl FakeAteApi {
        fn lock(&self) -> std::sync::MutexGuard<'_, FakeAteState> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn calls(&self) -> Vec<String> {
            self.lock().calls.clone()
        }

        fn seed_actor(&self, atespace: &str, name: &str, phase: ActorPhase) {
            self.lock().actors.insert(
                name.to_owned(),
                Actor {
                    metadata: Some(ResourceMetadata {
                        atespace: atespace.to_owned(),
                        name: name.to_owned(),
                        uid: "uid-1".into(),
                        version: 1,
                    }),
                    actor_template: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: "tmpl".into(),
                    }),
                    worker_selector: None,
                    source_tag: None,
                    status: Some(ActorStatus {
                        state: phase as i32,
                        worker_assignment: None,
                        assigned_node: String::new(),
                        snapshots: Vec::new(),
                    }),
                },
            );
        }

        fn seed_egress_policy(&self, atespace: &str, actor: &str) {
            self.lock().egress_policies.insert(
                actor.to_owned(),
                EgressPolicy {
                    metadata: Some(ResourceMetadata {
                        atespace: atespace.to_owned(),
                        name: "default".into(),
                        uid: "ep-uid-1".into(),
                        version: 1,
                    }),
                    rules: Vec::new(),
                },
            );
        }

        async fn serve(&self) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fake ateapi");
            let addr = listener.local_addr().expect("fake ateapi addr");
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(self.clone())
                    .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)),
            );
            format!("http://{addr}")
        }

        fn record_auth<T>(&self, req: &tonic::Request<T>) {
            let auth = req
                .metadata()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            self.lock().bearer_headers.push(auth);
        }
    }

    impl tonic::server::NamedService for FakeAteApi {
        const NAME: &'static str = "substrate.ateapi.v1.Control";
    }

    impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for FakeAteApi {
        type Response = tonic::codegen::http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
            let this = self.clone();
            Box::pin(async move {
                Ok(match req.uri().path() {
                    "/substrate.ateapi.v1.Control/CreateAtespace" => {
                        unary(
                            Unary(move |r: tonic::Request<CreateAtespaceRequest>| {
                                this.record_auth(&r);
                                let name = r
                                    .into_inner()
                                    .atespace
                                    .and_then(|a| a.metadata)
                                    .map(|m| m.name)
                                    .unwrap_or_default();
                                this.lock().calls.push(format!("CreateAtespace:{name}"));
                                async move {
                                    Ok(tonic::Response::new(Atespace {
                                        metadata: Some(ResourceMetadata {
                                            atespace: String::new(),
                                            name,
                                            uid: String::new(),
                                            version: 1,
                                        }),
                                    }))
                                }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/CreateActor" => {
                        unary(
                            Unary(move |r: tonic::Request<CreateActorRequest>| {
                                this.record_auth(&r);
                                let mut actor = r.into_inner().actor.unwrap_or_default();
                                let name = actor
                                    .metadata
                                    .as_ref()
                                    .map(|m| m.name.clone())
                                    .unwrap_or_default();
                                let pool = actor
                                    .worker_selector
                                    .as_ref()
                                    .and_then(|s| s.match_labels.get("ate.dev/worker-pool"))
                                    .cloned()
                                    .unwrap_or_default();
                                actor.status = Some(ActorStatus {
                                    state: ActorPhase::Suspended as i32,
                                    worker_assignment: None,
                                    assigned_node: String::new(),
                                    snapshots: Vec::new(),
                                });
                                let mut st = this.lock();
                                st.calls.push(format!("CreateActor:{name}"));
                                st.created_pools.push(pool);
                                st.actors.insert(name, actor.clone());
                                async move { Ok(tonic::Response::new(actor)) }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/GetActor" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorRefRequest>| {
                                this.record_auth(&r);
                                let name = r.into_inner().actor.map(|a| a.name).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("GetActor:{name}"));
                                let res = st
                                    .actors
                                    .get(&name)
                                    .cloned()
                                    .ok_or_else(|| tonic::Status::not_found("actor not found"));
                                async move { res.map(tonic::Response::new) }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/CreateActorEgressPolicy" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorEgressPolicyRequest>| {
                                this.record_auth(&r);
                                let inner = r.into_inner();
                                let actor_name = inner.actor.map(|a| a.name).unwrap_or_default();
                                let mut policy = inner.egress_policy.unwrap_or_default();
                                let mut st = this.lock();
                                st.calls
                                    .push(format!("CreateActorEgressPolicy:{actor_name}"));
                                let res = match st.egress_policies.entry(actor_name) {
                                    std::collections::hash_map::Entry::Occupied(_) => {
                                        Err(tonic::Status::already_exists("egress policy exists"))
                                    }
                                    std::collections::hash_map::Entry::Vacant(slot) => {
                                        if let Some(meta) = policy.metadata.as_mut() {
                                            meta.uid = "ep-uid-1".into();
                                            meta.version = 1;
                                        }
                                        slot.insert(policy.clone());
                                        Ok(policy)
                                    }
                                };
                                async move { res.map(tonic::Response::new) }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/GetActorEgressPolicy" => {
                        unary(
                            Unary(move |r: tonic::Request<GetActorEgressPolicyRequest>| {
                                this.record_auth(&r);
                                let actor_name =
                                    r.into_inner().actor.map(|a| a.name).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("GetActorEgressPolicy:{actor_name}"));
                                let res =
                                    st.egress_policies.get(&actor_name).cloned().ok_or_else(|| {
                                        tonic::Status::not_found("policy not found")
                                    });
                                async move { res.map(tonic::Response::new) }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/UpdateActorEgressPolicy" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorEgressPolicyRequest>| {
                                this.record_auth(&r);
                                let inner = r.into_inner();
                                let actor_name = inner.actor.map(|a| a.name).unwrap_or_default();
                                let mut policy = inner.egress_policy.unwrap_or_default();
                                let mut st = this.lock();
                                st.calls
                                    .push(format!("UpdateActorEgressPolicy:{actor_name}"));
                                let res = match st.egress_policies.get(&actor_name) {
                                    Some(existing) => {
                                        let want_uid = existing
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.uid.as_str())
                                            .unwrap_or("");
                                        let want_ver = existing
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.version)
                                            .unwrap_or(0);
                                        let got_uid = policy
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.uid.as_str())
                                            .unwrap_or("");
                                        let got_ver = policy
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.version)
                                            .unwrap_or(0);
                                        if got_uid != want_uid || got_ver != want_ver {
                                            Err(tonic::Status::failed_precondition(
                                                "uid/version mismatch",
                                            ))
                                        } else {
                                            if let Some(meta) = policy.metadata.as_mut() {
                                                meta.version = want_ver + 1;
                                            }
                                            st.egress_policies.insert(actor_name, policy.clone());
                                            Ok(policy)
                                        }
                                    }
                                    None => Err(tonic::Status::not_found("policy not found")),
                                };
                                async move { res.map(tonic::Response::new) }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/MintActorJwt" => {
                        unary(
                            Unary(move |r: tonic::Request<MintActorJwtRequest>| {
                                this.record_auth(&r);
                                let inner = r.into_inner();
                                let actor_name = inner.actor.map(|a| a.name).unwrap_or_default();
                                this.lock().calls.push(format!("MintActorJwt:{actor_name}"));
                                async move {
                                    Ok(tonic::Response::new(MintActorJwtResponse {
                                        actor_jwt: format!(
                                            "jwt-for-{actor_name}-{}",
                                            inner.audiences.join(",")
                                        ),
                                        expire_time: Some(ProtoTimestamp {
                                            seconds: 1_900_000_000 + inner.expiration_seconds,
                                            nanos: 0,
                                        }),
                                    }))
                                }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/MintActorCertificate" => {
                        unary(
                            Unary(move |r: tonic::Request<MintActorCertificateRequest>| {
                                this.record_auth(&r);
                                let inner = r.into_inner();
                                let actor_name = inner.actor.map(|a| a.name).unwrap_or_default();
                                this.lock()
                                    .calls
                                    .push(format!("MintActorCertificate:{actor_name}"));
                                async move {
                                    Ok(tonic::Response::new(MintActorCertificateResponse {
                                        actor_certificates: vec![inner.certificate_signing_request],
                                    }))
                                }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/ResumeActor" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorRefRequest>| {
                                this.record_auth(&r);
                                let name = r.into_inner().actor.map(|a| a.name).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("ResumeActor:{name}"));
                                let res = st
                                    .actors
                                    .get_mut(&name)
                                    .map(|a| {
                                        a.status.get_or_insert_with(Default::default).state =
                                            ActorPhase::Running as i32;
                                        a.clone()
                                    })
                                    .ok_or_else(|| tonic::Status::not_found("actor not found"));
                                async move {
                                    res.map(|actor| {
                                        tonic::Response::new(ActorResponse { actor: Some(actor) })
                                    })
                                }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/SuspendActor" => {
                        unary(
                            Unary(move |r: tonic::Request<SuspendActorRequest>| {
                                this.record_auth(&r);
                                let inner = r.into_inner();
                                let name = inner.actor.map(|a| a.name).unwrap_or_default();
                                let mode = inner.options.map(|o| o.mode).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("SuspendActor:{name}"));
                                st.suspend_modes.push((name.clone(), mode));
                                let res = st
                                    .actors
                                    .get_mut(&name)
                                    .map(|a| {
                                        a.status.get_or_insert_with(Default::default).state =
                                            ActorPhase::Suspended as i32;
                                        a.clone()
                                    })
                                    .ok_or_else(|| tonic::Status::not_found("actor not found"));
                                async move {
                                    res.map(|actor| {
                                        tonic::Response::new(ActorResponse { actor: Some(actor) })
                                    })
                                }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/RevertActor" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorRefRequest>| {
                                this.record_auth(&r);
                                let name = r.into_inner().actor.map(|a| a.name).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("RevertActor:{name}"));
                                let res = st
                                    .actors
                                    .get_mut(&name)
                                    .map(|a| {
                                        a.status.get_or_insert_with(Default::default).state =
                                            ActorPhase::Suspended as i32;
                                        a.clone()
                                    })
                                    .ok_or_else(|| tonic::Status::not_found("actor not found"));
                                async move {
                                    res.map(|actor| {
                                        tonic::Response::new(ActorResponse { actor: Some(actor) })
                                    })
                                }
                            }),
                            req,
                        )
                        .await
                    }
                    "/substrate.ateapi.v1.Control/DeleteActor" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorRefRequest>| {
                                this.record_auth(&r);
                                let name = r.into_inner().actor.map(|a| a.name).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("DeleteActor:{name}"));
                                let res = st
                                    .actors
                                    .remove(&name)
                                    .ok_or_else(|| tonic::Status::not_found("actor not found"));
                                async move { res.map(tonic::Response::new) }
                            }),
                            req,
                        )
                        .await
                    }
                    path => tonic::Status::unimplemented(path).into_http(),
                })
            })
        }
    }

    type SeenRequests = Arc<Mutex<Vec<(String, String, String)>>>;

    struct FakeRouterResponse {
        status_line: String,
        body: String,
        stall_after_body: Option<Duration>,
    }

    fn spawn_fake_router_sequence(responses: Vec<FakeRouterResponse>) -> (String, SeenRequests) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake router");
        let addr = listener.local_addr().expect("fake router addr");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = seen.clone();
        std::thread::spawn(move || {
            for r in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let request_line = req.lines().next().unwrap_or_default().to_owned();
                let mut host = String::new();
                let mut target_actor = String::new();
                for line in req.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("host") {
                            host = v.trim().to_owned();
                        } else if k.eq_ignore_ascii_case(TARGET_ACTOR_HEADER) {
                            target_actor = v.trim().to_owned();
                        }
                    }
                }
                seen_ref.lock().unwrap_or_else(|e| e.into_inner()).push((
                    request_line,
                    host,
                    target_actor,
                ));
                if let Some(stall) = r.stall_after_body {
                    let head = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
                        r.status_line,
                        r.body.len(),
                        r.body
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.flush();
                    std::thread::sleep(stall);
                } else {
                    let resp = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        r.status_line,
                        r.body.len(),
                        r.body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn spawn_fake_router(status_line: &str, body: &str) -> (String, SeenRequests) {
        spawn_fake_router_sequence(vec![FakeRouterResponse {
            status_line: status_line.to_owned(),
            body: body.to_owned(),
            stall_after_body: None,
        }])
    }

    fn test_args() -> Args {
        let mut args =
            crate::cli::Cli::parse_from(["crucible", "--agent-backend", "substrate"]).run;
        args.secret_rules = crate::testing::secret_rules();
        args
    }

    #[test]
    fn substrate_config_parses_all_fields_and_redacts_token_in_debug() {
        let missing_endpoint = SubstrateConfig::from_lookup(|_| None).expect_err("missing");
        assert_eq!(
            missing_endpoint,
            SubstrateError::MissingConfig { var: ENV_ENDPOINT }
        );

        let missing_template = SubstrateConfig::from_lookup(|k| match k {
            ENV_ENDPOINT => Some("https://ateapi.substrate.svc:443".into()),
            _ => None,
        })
        .expect_err("missing template");
        assert_eq!(
            missing_template,
            SubstrateError::MissingConfig {
                var: ENV_ACTOR_TEMPLATE
            }
        );

        let defaults = SubstrateConfig::from_lookup(|k| match k {
            ENV_ENDPOINT => Some("https://ateapi.substrate.svc:443".into()),
            ENV_ACTOR_TEMPLATE => Some("crucible-agent-v1".into()),
            _ => None,
        })
        .expect("defaults");
        assert_eq!(defaults.atespace, DEFAULT_ATESPACE);
        assert_eq!(defaults.actor_port, DEFAULT_ACTOR_PORT);
        assert_eq!(defaults.router_url, None);

        let full = SubstrateConfig::from_lookup(|k| match k {
            ENV_ENDPOINT => Some(" https://ateapi.substrate.svc:443 ".into()),
            ENV_ATESPACE => Some("custom-space".into()),
            ENV_ACTOR_TEMPLATE => Some("crucible-agent-v1".into()),
            ENV_WORKER_POOL => Some("warm-pool-a".into()),
            ENV_ROUTER_URL => Some("http://127.0.0.1:8080".into()),
            ENV_ACTOR_PORT => Some("80".into()),
            ENV_CA_FILE => Some("/tmp/ca.pem".into()),
            ENV_CLIENT_CERT_FILE => Some("/tmp/client.pem".into()),
            ENV_CLIENT_KEY_FILE => Some("/tmp/client.key".into()),
            ENV_TLS_DOMAIN => Some("api.ate-system.svc".into()),
            ENV_TOKEN => Some("super-secret-jwt".into()),
            ENV_TOKEN_FILE => Some("/tmp/token".into()),
            _ => None,
        })
        .expect("full");
        assert_eq!(full.endpoint, "https://ateapi.substrate.svc:443");
        assert_eq!(full.atespace, "custom-space");
        assert_eq!(full.actor_template, "crucible-agent-v1");
        assert_eq!(full.worker_pool.as_deref(), Some("warm-pool-a"));
        assert_eq!(full.router_url.as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(full.actor_port, 80);
        assert_eq!(
            router_host_header("act-1", "custom-space", full.actor_port),
            "act-1.custom-space.actors.resources.substrate.ate.dev"
        );
        assert_eq!(full.ca_file.as_deref(), Some("/tmp/ca.pem"));
        assert_eq!(full.client_cert_file.as_deref(), Some("/tmp/client.pem"));
        assert_eq!(full.client_key_file.as_deref(), Some("/tmp/client.key"));
        assert_eq!(full.tls_domain.as_deref(), Some("api.ate-system.svc"));
        let bundle = b"-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----\n\
                       -----BEGIN PRIVATE KEY-----\nKEY\n-----END PRIVATE KEY-----\n";
        let (cert, key) = split_pem_bundle(bundle).expect("split combined pem bundle");
        assert!(std::str::from_utf8(&cert).unwrap().contains("CERT"));
        assert!(std::str::from_utf8(&key).unwrap().contains("KEY"));
        assert!(split_pem_bundle(b"only-cert").is_none());
        assert_eq!(full.token.as_deref(), Some("super-secret-jwt"));
        assert_eq!(full.token_file.as_deref(), Some("/tmp/token"));

        let bad_port = SubstrateConfig::from_lookup(|k| match k {
            ENV_ENDPOINT => Some("https://ateapi.substrate.svc:443".into()),
            ENV_ACTOR_TEMPLATE => Some("crucible-agent-v1".into()),
            ENV_ACTOR_PORT => Some("0".into()),
            _ => None,
        })
        .expect_err("port 0 must fail closed");
        assert!(matches!(
            bad_port,
            SubstrateError::InvalidConfig {
                var: ENV_ACTOR_PORT,
                ..
            }
        ));

        let dbg = format!("{full:?}");
        assert!(!dbg.contains("super-secret-jwt"));
        assert!(dbg.contains("<redacted>"));

        let from_profile = SubstrateConfig::from_lookup_with_overrides(
            |k| match k {
                ENV_ENDPOINT => Some("https://ateapi.substrate.svc:443".into()),
                _ => None,
            },
            Some("crucible-actor-profile"),
            Some("thick-microvm"),
        )
        .expect("profile actor_template and worker_pool satisfy config");
        assert_eq!(from_profile.actor_template, "crucible-actor-profile");
        assert_eq!(from_profile.worker_pool.as_deref(), Some("thick-microvm"));
    }

    fn test_pat() -> String {
        ["ghp", "_R2d9sXbQk7LmP4vT8wYzA1cE6fH3jN0uKoIq"].concat()
    }

    #[test]
    fn filtered_turn_env_strips_declared_denied_and_redacted_secrets() {
        let mut args = test_args();
        args.relayed_secrets
            .insert("jira".into(), "JIRA_API_TOKEN".into());
        args.env = vec![
            ("RUST_LOG".into(), "info".into()),
            ("JIRA_API_TOKEN".into(), "plain-jira-token".into()),
            ("ANTHROPIC_API_KEY".into(), "anything".into()),
            ("CUSTOM_LEAK".into(), test_pat()),
        ];
        let turn = args.sandbox_turn();
        let redactor = Redactor::with_rules(args.secret_rules.clone());
        let env = crate::substrate::filtered_turn_env(&turn, &redactor);
        assert_eq!(env.len(), 1);
        assert_eq!(env.get("RUST_LOG").map(String::as_str), Some("info"));
    }

    #[test]
    fn substrate_config_reads_token_file_and_fails_closed_on_missing_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ca_path = dir.path().join("ca.pem");
        let tok_path = dir.path().join("token");
        std::fs::write(&ca_path, b"FAKE-CA").expect("write ca");
        std::fs::write(&tok_path, "  file-jwt-token \n").expect("write token");

        let cfg = SubstrateConfig {
            endpoint: "https://ateapi.local".into(),
            atespace: "ns".into(),
            actor_template: "tmpl".into(),
            worker_pool: None,
            router_url: None,
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: Some(ca_path.display().to_string()),
            client_cert_file: None,
            client_key_file: None,
            tls_domain: Some("api.ate-system.svc".into()),
            token: None,
            token_file: Some(tok_path.display().to_string()),
        };
        let resolved = cfg.to_ateapi_config().expect("resolve");
        assert_eq!(resolved.ca_pem.as_deref(), Some(b"FAKE-CA".as_slice()));
        assert_eq!(resolved.bearer_token.as_deref(), Some("file-jwt-token"));

        let bad = SubstrateConfig {
            ca_file: Some(dir.path().join("missing.pem").display().to_string()),
            ..cfg
        };
        let err = bad.to_ateapi_config().expect_err("missing ca must fail");
        assert!(matches!(
            err,
            SubstrateError::ConfigRead {
                var: ENV_CA_FILE,
                ..
            }
        ));
    }

    #[test]
    fn actor_name_for_key_is_deterministic_and_rfc1123_valid() {
        let first = actor_name_for_key("Session_ABC/123!@#$%");
        let second = actor_name_for_key("Session_ABC/123!@#$%");
        assert_eq!(first, second);
        assert_ne!(first, actor_name_for_key("Session_ABC/124"));

        let long_name = actor_name_for_key(&"X".repeat(120));
        let symbol_only = actor_name_for_key("///___...");
        for name in [first, long_name, symbol_only] {
            assert!(name.len() <= 63, "too long: {name}");
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "invalid chars: {name}"
            );
            assert!(
                name.starts_with(|c: char| c.is_ascii_lowercase())
                    && name.ends_with(|c: char| c.is_ascii_alphanumeric()),
                "invalid edges: {name}"
            );
        }
    }

    #[tokio::test]
    async fn execute_turn_creates_streams_redacted_ndjson_and_destroys_actor() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let leaked = test_pat();
        let ndjson = format!(
            "{{\"v\":1,\"kind\":\"log\",\"level\":\"info\",\"label\":\"Token\",\"value\":\"{leaked}\"}}\n\
             {{\"v\":1,\"kind\":\"result\",\"subtype\":\"success\",\"stop_reason\":\"end_turn\",\"turns\":1,\"cost_usd\":0.42}}\n"
        );
        let (router_url, seen) = spawn_fake_router("200 OK", &ndjson);
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: Some("microvm-pool".into()),
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: Some("tok-123".into()),
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-create-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "hi",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Destroy,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());
        let mut lines = Vec::new();
        let mut events = Vec::new();

        let cost = execute_turn(&cfg, &req, &redactor, &mut |line, stream, ev| {
            assert_eq!(stream, RawStream::Stdout);
            lines.push(line.to_owned());
            if let Some(ev) = ev {
                events.push(ev.clone());
            }
        })
        .await
        .expect("turn succeeds");

        assert!(
            (cost - 0.42).abs() < 1e-9,
            "cost={cost} lines={lines:?} events={events:?}"
        );
        assert!(lines.iter().all(|l| !l.contains(&leaked)));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Result { cost_usd, .. }) if (*cost_usd - 0.42).abs() < 1e-9
        ));
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
            [(
                "POST /turn HTTP/1.1".to_owned(),
                router_host_header(&expected_actor, "crucible-test", DEFAULT_ACTOR_PORT),
                format!("crucible-test/{expected_actor}"),
            )]
        );
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("CreateActor:{expected_actor}"),
                format!("CreateActorEgressPolicy:{expected_actor}"),
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
                format!("DeleteActor:{expected_actor}"),
            ]
        );
        assert_eq!(
            fake.lock()
                .bearer_headers
                .first()
                .and_then(Option::as_deref),
            Some("Bearer tok-123")
        );
        assert_eq!(fake.lock().created_pools.as_slice(), ["microvm-pool"]);
    }

    #[tokio::test]
    async fn execute_turn_resumes_existing_session_actor_updates_egress_and_hibernates() {
        let fake = FakeAteApi::default();
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-resume-1".into(),
            completed_turns: 2,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        fake.seed_actor("crucible-test", &expected_actor, ActorPhase::Suspended);
        fake.seed_egress_policy("crucible-test", &expected_actor);
        let endpoint = fake.serve().await;

        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: None,
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "continue",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Hibernate,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());

        let cost = execute_turn(&cfg, &req, &redactor, &mut |_, _, _| {})
            .await
            .expect("resume turn succeeds");
        assert_eq!(cost, 0.0);
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("GetActor:{expected_actor}"),
                format!("CreateActorEgressPolicy:{expected_actor}"),
                format!("GetActorEgressPolicy:{expected_actor}"),
                format!("UpdateActorEgressPolicy:{expected_actor}"),
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
            ]
        );
    }

    #[tokio::test]
    async fn ateapi_mint_actor_jwt_and_certificate_round_trip_and_redact_jwt() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let client = AteApiClient::connect(AteApiConfig {
            endpoint,
            ca_pem: None,
            tls_domain: None,
            bearer_token: Some("tok-mint".into()),
        })
        .await
        .expect("connect fake ateapi");

        let minted = client
            .mint_actor_jwt(MintActorJwtSpec {
                atespace: "crucible-test",
                actor: "act-1",
                audiences: vec!["https://controller.example/oauth".into()],
                expiration_seconds: 600,
            })
            .await
            .expect("mint actor jwt");
        assert_eq!(
            minted.actor_jwt,
            "jwt-for-act-1-https://controller.example/oauth"
        );
        assert_eq!(minted.expire_unix_seconds, Some(1_900_000_600));
        let dbg = format!("{minted:?}");
        assert!(!dbg.contains(&minted.actor_jwt));
        assert!(dbg.contains("<redacted>"));

        let certs = client
            .mint_actor_certificate("crucible-test", "act-1", "uid-1", vec![1, 2, 3])
            .await
            .expect("mint actor certificate");
        assert_eq!(certs, vec![vec![1, 2, 3]]);
        assert_eq!(
            fake.calls(),
            vec![
                "MintActorJwt:act-1".to_owned(),
                "MintActorCertificate:act-1".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn execute_turn_with_mcp_binds_actor_and_pushes_token_exchange_egress_policy() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let (bind_url, seen_bind) = spawn_fake_router("204 No Content", "");
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: None,
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-mcp-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "call mcp",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Destroy,
        };
        let mcp = crate::substrate::egress::SubstrateMcpConfig {
            grants: vec![crate::substrate::egress::SubstrateMcpGrant {
                name: "kueue".into(),
                url: "https://kueue.example.com:443/mcp".into(),
                host: "kueue.example.com".into(),
                port: 443,
                is_https: true,
                scopes: vec!["kueue.read".into()],
            }],
            token_exchange: Some(crate::substrate::egress::SubstrateTokenExchange {
                token_url: "https://controller.example.com/oauth/token".into(),
                subject_audience: "https://controller.example.com".into(),
            }),
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());

        let (_, err) = crate::substrate::execute_turn_with_mcp(
            &cfg,
            RouterRetryPolicy::default(),
            &mcp,
            None,
            &req,
            &redactor,
            &mut |_, _, _| {},
        )
        .await
        .expect_err("missing bind target must fail closed");
        assert!(matches!(err, SubstrateError::SandboxBind { .. }));

        let target = crucible::controller::RunEndpoint::new(bind_url, "run-mcp-1", "pod-tok-1");
        let cost = crate::substrate::execute_turn_with_mcp(
            &cfg,
            RouterRetryPolicy::default(),
            &mcp,
            Some(&target),
            &req,
            &redactor,
            &mut |_, _, _| {},
        )
        .await
        .expect("turn with mcp succeeds");
        assert_eq!(cost, 0.0);
        let bound_requests = seen_bind.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(bound_requests.len(), 1);
        assert_eq!(
            bound_requests[0].0,
            "POST /api/sandbox-bindings/runs/run-mcp-1 HTTP/1.1"
        );
        let stored_policy = fake
            .lock()
            .egress_policies
            .get(&expected_actor)
            .cloned()
            .expect("egress policy stored");
        assert!(stored_policy.rules.iter().any(|r| {
            r.https
                .as_ref()
                .and_then(|h| h.effects.as_ref())
                .is_some_and(|e| e.replace_headers.iter().any(|h| h.token_exchange.is_some()))
        }));
    }

    #[tokio::test]
    async fn execute_turn_reverts_actor_instead_of_checkpointing_on_failed_hibernate_turn() {
        let fake = FakeAteApi::default();
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-revert-1".into(),
            completed_turns: 1,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        fake.seed_actor("crucible-test", &expected_actor, ActorPhase::Suspended);
        fake.seed_egress_policy("crucible-test", &expected_actor);
        let endpoint = fake.serve().await;
        let (router_url, _) = spawn_fake_router("500 Internal Server Error", "agent crashed");
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "bad turn",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Hibernate,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());

        let (_, err) = execute_turn(&cfg, &req, &redactor, &mut |_, _, _| {})
            .await
            .expect_err("failed turn must fail closed");
        assert!(matches!(
            err,
            SubstrateError::RouterStatus { status: 500, .. }
        ));
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("GetActor:{expected_actor}"),
                format!("CreateActorEgressPolicy:{expected_actor}"),
                format!("GetActorEgressPolicy:{expected_actor}"),
                format!("UpdateActorEgressPolicy:{expected_actor}"),
                format!("ResumeActor:{expected_actor}"),
                format!("RevertActor:{expected_actor}"),
            ]
        );
    }

    #[tokio::test]
    async fn execute_turn_cleans_up_actor_and_fails_closed_on_router_error() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let (router_url, seen) = spawn_fake_router("500 Internal Server Error", "boom");
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-fail-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "hi",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Destroy,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());

        let (cost, err) = execute_turn(&cfg, &req, &redactor, &mut |_, _, _| {})
            .await
            .expect_err("router 500 must fail closed");
        assert_eq!(cost, 0.0);
        assert!(matches!(
            err,
            SubstrateError::RouterStatus { status: 500, .. }
        ));
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("CreateActor:{expected_actor}"),
                format!("CreateActorEgressPolicy:{expected_actor}"),
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
                format!("DeleteActor:{expected_actor}"),
            ]
        );
    }

    #[tokio::test]
    async fn execute_turn_retries_transient_router_503_until_ready() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let ok_body =
            "{\"v\":1,\"kind\":\"result\",\"subtype\":\"success\",\"turns\":1,\"cost_usd\":0.11}\n";
        let (router_url, seen) = spawn_fake_router_sequence(vec![
            FakeRouterResponse {
                status_line: "503 Service Unavailable".into(),
                body: "starting".into(),
                stall_after_body: None,
            },
            FakeRouterResponse {
                status_line: "200 OK".into(),
                body: ok_body.into(),
                stall_after_body: None,
            },
        ]);
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: Some(router_url),
            actor_port: 80,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "hi",
            json: true,
            session: None,
            deadline: None,
            disposition: Disposition::Destroy,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());
        let retry = RouterRetryPolicy {
            max_attempts: 3,
            delay: Duration::from_millis(10),
        };

        let cost = execute_turn_with_retry(&cfg, retry, &req, &redactor, &mut |_, _, _| {})
            .await
            .expect("retry succeeds");
        assert!((cost - 0.11).abs() < 1e-9);
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).len(), 2);
    }

    #[tokio::test]
    async fn execute_turn_enforces_deadline_preserves_partial_cost_and_cleans_up_actor() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let partial = "{\"v\":1,\"kind\":\"tokens\",\"input\":10,\"output\":20,\"total\":30,\"rate\":null,\"cost_usd\":0.15}\n";
        let (router_url, _) = spawn_fake_router_sequence(vec![FakeRouterResponse {
            status_line: "200 OK".into(),
            body: partial.into(),
            stall_after_body: Some(Duration::from_secs(2)),
        }]);
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-deadline-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let deadline = Deadline::fixed(Instant::now(), Duration::from_millis(150));
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "slow",
            json: true,
            session: Some(&session),
            deadline,
            disposition: Disposition::Destroy,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());
        let retry = RouterRetryPolicy {
            max_attempts: 1,
            delay: Duration::from_millis(10),
        };

        let (cost, err) = execute_turn_with_retry(&cfg, retry, &req, &redactor, &mut |_, _, _| {})
            .await
            .expect_err("deadline must fire");
        assert!(matches!(err, SubstrateError::DeadlineExceeded(_)));
        assert!((cost - 0.15).abs() < 1e-9, "partial cost={cost}");
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("CreateActor:{expected_actor}"),
                format!("CreateActorEgressPolicy:{expected_actor}"),
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
                format!("DeleteActor:{expected_actor}"),
            ]
        );
    }

    #[tokio::test]
    async fn execute_turn_fails_closed_on_nonzero_agent_exit_and_cleans_up_actor() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let ndjson = concat!(
            "{\"v\":1,\"kind\":\"meta\",\"model\":\"test-model\"}\n",
            "{\"v\":1,\"kind\":\"error\",\"error_type\":\"pi\",\"message\":\"missing api key\"}\n",
            "{\"v\":1,\"kind\":\"exit\",\"code\":1}\n"
        );
        let (router_url, _) = spawn_fake_router("200 OK", ndjson);
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-exit-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "hi",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Destroy,
        };
        let redactor = Redactor::with_rules(args.secret_rules.clone());

        let (cost, err) = execute_turn(&cfg, &req, &redactor, &mut |_, _, _| {})
            .await
            .expect_err("nonzero agent exit must fail closed");
        assert_eq!(cost, 0.0);
        assert_eq!(err, SubstrateError::AgentExit { code: 1 });
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("CreateActor:{expected_actor}"),
                format!("CreateActorEgressPolicy:{expected_actor}"),
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
                format!("DeleteActor:{expected_actor}"),
            ]
        );
    }

    #[tokio::test]
    async fn execute_turn_suspends_synchronously_for_hibernate_and_asynchronously_for_destroy() {
        let fake = FakeAteApi::default();
        let endpoint = fake.serve().await;
        let ok_ndjson = "{\"v\":1,\"kind\":\"result\",\"subtype\":\"success\",\"turns\":1,\"cost_usd\":0.01}\n{\"v\":1,\"kind\":\"exit\",\"code\":0}\n";
        let (router_url, _) = spawn_fake_router_sequence(vec![
            FakeRouterResponse {
                status_line: "200 OK".into(),
                body: ok_ndjson.into(),
                stall_after_body: None,
            },
            FakeRouterResponse {
                status_line: "200 OK".into(),
                body: ok_ndjson.into(),
                stall_after_body: None,
            },
        ]);
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-agent".into(),
            worker_pool: None,
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            tls_domain: None,
            token: Some("tok".into()),
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-test".into(),
            "/tmp/substrate-test/state".into(),
            None,
        );
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-durability".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let redactor = Redactor::with_rules(args.secret_rules.clone());

        let hibernate_req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "turn 1",
            json: true,
            session: Some(&session),
            deadline: None,
            disposition: Disposition::Hibernate,
        };
        execute_turn(&cfg, &hibernate_req, &redactor, &mut |_, _, _| {})
            .await
            .expect("hibernate turn succeeds");

        let destroy_req = TurnInput {
            disposition: Disposition::Destroy,
            ..hibernate_req
        };
        execute_turn(&cfg, &destroy_req, &redactor, &mut |_, _, _| {})
            .await
            .expect("destroy turn succeeds");

        let modes = fake.lock().suspend_modes.clone();
        assert_eq!(
            modes,
            vec![(expected_actor.clone(), 1), (expected_actor, 2)]
        );
    }

    #[tokio::test]
    #[ignore = "requires live Agent Substrate v1.1.0 ate-api-server"]
    async fn live_substrate_backend_hibernate_resume_destroy_round_trip() {
        let cfg = SubstrateConfig::from_env().expect("CRUCIBLE_SUBSTRATE_* env vars");
        let mut args = crate::cli::Cli::parse_from([
            "crucible",
            "--agent-backend",
            "substrate",
            "--harness",
            "pi",
        ])
        .run;
        args.secret_rules = crate::testing::secret_rules();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree(
            "/tmp/substrate-live-smoke".into(),
            "/tmp/substrate-live-smoke/state".into(),
            None,
        );
        let redactor = Redactor::with_rules(args.secret_rules.clone());
        let provider_id = format!("live-smoke-{}", std::process::id());

        let first = SessionTurn {
            logical_name: "smoke".into(),
            provider_id: provider_id.clone(),
            completed_turns: 0,
        };
        let create_req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "smoke-1",
            json: true,
            session: Some(&first),
            deadline: None,
            disposition: Disposition::Hibernate,
        };
        let mut events_1 = Vec::new();
        let res_1 = execute_turn(&cfg, &create_req, &redactor, &mut |_, _, ev| {
            if let Some(ev) = ev {
                eprintln!("turn 1 event: {ev:?}");
                events_1.push(ev.clone());
            }
        })
        .await;
        if cfg.router_url.is_some() {
            assert!(
                matches!(res_1, Ok(_) | Err((_, SubstrateError::AgentExit { .. }))),
                "unexpected turn 1 failure: {res_1:?}"
            );
            assert!(
                events_1
                    .iter()
                    .any(|ev| matches!(ev, AgentEvent::Meta { .. })),
                "expected streamed Meta event on turn 1, got {events_1:?}"
            );
            assert!(
                events_1
                    .iter()
                    .any(|ev| matches!(ev, AgentEvent::Exit { .. })),
                "expected streamed Exit event on turn 1, got {events_1:?}"
            );
        } else {
            assert_eq!(res_1.expect("create and hibernate actor"), 0.0);
        }

        let second = SessionTurn {
            logical_name: "smoke".into(),
            provider_id,
            completed_turns: 1,
        };
        let resume_req = TurnInput {
            turn: &turn,
            paths: &paths,
            prompt: "smoke-2",
            json: true,
            session: Some(&second),
            deadline: None,
            disposition: Disposition::Destroy,
        };
        let mut events_2 = Vec::new();
        let res_2 = execute_turn(&cfg, &resume_req, &redactor, &mut |_, _, ev| {
            if let Some(ev) = ev {
                eprintln!("turn 2 event: {ev:?}");
                events_2.push(ev.clone());
            }
        })
        .await;
        if cfg.router_url.is_some() {
            assert!(
                matches!(res_2, Ok(_) | Err((_, SubstrateError::AgentExit { .. }))),
                "unexpected turn 2 failure: {res_2:?}"
            );
            assert!(
                events_2
                    .iter()
                    .any(|ev| matches!(ev, AgentEvent::Meta { .. })),
                "expected streamed Meta event on turn 2, got {events_2:?}"
            );
            assert!(
                events_2
                    .iter()
                    .any(|ev| matches!(ev, AgentEvent::Exit { .. })),
                "expected streamed Exit event on turn 2, got {events_2:?}"
            );
        } else {
            assert_eq!(res_2.expect("resume and destroy actor"), 0.0);
        }
    }

    #[test]
    fn emit_line_writes_redacted_task_result_json_and_rejects_invalid_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret = ["ghp", "_R2d9sXbQk7LmP4vT8wYzA1cE6fH3jN0uKoIq"].concat();
        let redactor = Redactor::default();
        redactor.add(&secret);
        let frame = serde_json::json!({
            "v": 1,
            "kind": crate::substrate::TASK_RESULT_EVENT_KIND,
            "content": format!(r#"{{"job":"substrate-mcp-1","secret":"{secret}"}}"#),
        })
        .to_string();
        let mut cost = 0.0;
        let mut exit_code = None;
        let mut seen = Vec::new();
        crate::substrate::emit_line(
            &frame,
            tmp.path(),
            &redactor,
            &mut cost,
            &mut exit_code,
            &mut |line, _, _| {
                seen.push(line.to_owned());
            },
        )
        .expect("task result frame should succeed");
        assert!(
            seen.is_empty(),
            "control frame should not leak into agent log"
        );
        let written = std::fs::read_to_string(tmp.path().join(crate::substrate::TASK_RESULT_FILE))
            .expect("PLAN_TASK_RESULT.json written");
        assert!(written.contains("substrate-mcp-1"));
        assert!(!written.contains(&secret));

        let invalid = serde_json::json!({
            "v": 1,
            "kind": crate::substrate::TASK_RESULT_EVENT_KIND,
            "content": "not json",
        })
        .to_string();
        let err = crate::substrate::emit_line(
            &invalid,
            tmp.path(),
            &redactor,
            &mut cost,
            &mut exit_code,
            &mut |_, _, _| {},
        )
        .expect_err("invalid JSON task result must fail closed");
        assert!(matches!(err, SubstrateError::TaskResult { .. }));
    }
}
