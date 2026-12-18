//! Agent Substrate (`kagent-dev/substrate` v0.0.9) sandbox backend.
//!
//! Drives actor lifecycle over `ateapi.Control` gRPC (`EnsureAtespace`, `CreateActor`, `GetActor`,
//! `SuspendActor`, `ResumeActor`, `DeleteActor`) and optionally streams turn output from
//! `atenet-router` (`POST /turn`). Every failure is redacted and fails closed.

pub(crate) mod egress;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

use crucible::ateapi::{ActorPhase, AteApiClient, AteApiConfig, CreateActorSpec};
use crucible::deadline::Deadline;
use crucible::manifest::AgentBackend;
use crucible::sandbox::{Disposition, SandboxCapabilities};
use crucible_contract::TransportCause;
use crucible_harness::redact::Redactor;

use crate::agent::agent_session::SessionTurn;
use crate::agent::event::{AgentEvent, RawStream, cost_of};
use crate::agent::sandbox::{SandboxBackend, SandboxTurnRequest};
use crate::agent::turn::{TurnFailure, TurnOutcome};
use crate::args::SandboxTurn;
use crate::substrate::egress::{EgressCompileError, SubstrateEgressPolicy};

pub(crate) const ENV_ENDPOINT: &str = "CRUCIBLE_SUBSTRATE_ENDPOINT";
pub(crate) const ENV_ATESPACE: &str = "CRUCIBLE_SUBSTRATE_ATESPACE";
pub(crate) const ENV_ACTOR_TEMPLATE: &str = "CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE";
pub(crate) const ENV_WORKER_POOL: &str = "CRUCIBLE_SUBSTRATE_WORKER_POOL";
pub(crate) const ENV_ROUTER_URL: &str = "CRUCIBLE_SUBSTRATE_ROUTER_URL";
pub(crate) const ENV_ACTOR_PORT: &str = "CRUCIBLE_SUBSTRATE_ACTOR_PORT";
pub(crate) const ENV_CA_FILE: &str = "CRUCIBLE_SUBSTRATE_CA_FILE";
pub(crate) const ENV_TLS_DOMAIN: &str = "CRUCIBLE_SUBSTRATE_TLS_DOMAIN";
pub(crate) const ENV_TOKEN: &str = "CRUCIBLE_SUBSTRATE_TOKEN";
pub(crate) const ENV_TOKEN_FILE: &str = "CRUCIBLE_SUBSTRATE_TOKEN_FILE";

pub(crate) const DEFAULT_ATESPACE: &str = "crucible-spike";
pub(crate) const DEFAULT_ACTOR_PORT: u16 = 8080;
const DEFAULT_SA_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
const ACTOR_HOST_DOMAIN: &str = "actors.resources.substrate.ate.dev";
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

/// Derive a deterministic, RFC-1123-valid (`<= 63` chars, `[a-z0-9-]`) actor name from `key`.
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

    match actor.phase() {
        ActorPhase::Running => Ok(()),
        ActorPhase::Crashed => Err(SubstrateError::ActorCrashed {
            actor: actor_name.to_owned(),
            atespace: cfg.atespace.clone(),
        }),
        ActorPhase::Unspecified
        | ActorPhase::Resuming
        | ActorPhase::Suspending
        | ActorPhase::Suspended
        | ActorPhase::Pausing
        | ActorPhase::Paused => {
            let resumed = client
                .resume_actor(&cfg.atespace, actor_name)
                .await
                .map_err(|err| ateapi_err("ResumeActor", err))?;
            if resumed.phase() == ActorPhase::Crashed {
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
    fields(atespace, actor = actor_name, disposition = ?disposition)
)]
async fn apply_disposition(
    client: &AteApiClient,
    atespace: &str,
    actor_name: &str,
    disposition: Disposition,
) -> Result<(), SubstrateError> {
    match disposition {
        Disposition::Hibernate => {
            let _ = client
                .suspend_actor(atespace, actor_name)
                .await
                .map_err(|err| ateapi_err("SuspendActor", err))?;
            Ok(())
        }
        Disposition::Destroy => {
            // Substrate v0.0.9 requires an actor to be suspended before DeleteActor accepts it.
            let _ = client.suspend_actor(atespace, actor_name).await;
            let _ = client
                .delete_actor(atespace, actor_name)
                .await
                .map_err(|err| ateapi_err("DeleteActor", err))?;
            Ok(())
        }
    }
}

fn emit_line(
    line: &str,
    redactor: &Redactor,
    cost_usd: &mut f64,
    exit_code: &mut Option<i32>,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    let clean_line = line.trim_end_matches('\r');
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
}

struct RouterTarget<'a> {
    router_url: &'a str,
    atespace: &'a str,
    actor_name: &'a str,
    actor_port: u16,
    retry: RouterRetryPolicy,
}

/// Scrub credentials before sending env vars into a Substrate actor. Substrate enforces zero
/// credentials in the sandbox; outbound auth is injected at `atenet-egress`.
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
    req: &SandboxTurnRequest<'_>,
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
    let payload = serde_json::json!({
        "prompt": req.prompt,
        "json": req.json,
        "session_id": req.session.map(|s| s.provider_id.as_str()),
        "harness": req.turn.agent.harness.as_str(),
        "model": req.turn.agent.model,
        "env": env,
    });

    let http = reqwest::Client::builder()
        .connect_timeout(ROUTER_CONNECT_TIMEOUT)
        .build()
        .map_err(|err| SubstrateError::Router {
            url: url.clone(),
            message: err.to_string(),
        })?;

    let attempts = target.retry.max_attempts.max(1);
    let mut resp = None;
    for attempt in 1..=attempts {
        let mut req_builder = http
            .post(&url)
            .header(reqwest::header::HOST, &host_header)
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
            emit_line(&line, redactor, cost_usd, &mut exit_code, sink);
        }
    }
    if !buf.is_empty() {
        emit_line(&buf, redactor, cost_usd, &mut exit_code, sink);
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
    req: &SandboxTurnRequest<'_>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<f64, (f64, SubstrateError)> {
    execute_turn_with_retry(cfg, RouterRetryPolicy::default(), req, redactor, sink).await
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
pub(crate) async fn execute_turn_with_retry(
    cfg: &SubstrateConfig,
    retry: RouterRetryPolicy,
    req: &SandboxTurnRequest<'_>,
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
        ensure_actor_running(&client, cfg, &actor_name, is_resume),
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

    let disposition_result =
        apply_disposition(&client, &cfg.atespace, &actor_name, req.disposition).await;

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

/// Sandbox backend targeting Agent Substrate (`ateapi.Control` + `atenet-router`).
pub(crate) struct SubstrateSandboxBackend;

impl SandboxBackend for SubstrateSandboxBackend {
    fn kind(&self) -> AgentBackend {
        AgentBackend::Substrate
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities::substrate()
    }

    fn run_turn(
        &self,
        req: SandboxTurnRequest<'_>,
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
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use clap::Parser;
    use crucible::ateapi::{Actor, ActorPhase, ObjectRef, ResourceMetadata};
    use crucible::deadline::Deadline;
    use crucible::sandbox::Disposition;
    use crucible_harness::redact::Redactor;
    use prost::Message;

    use crate::agent::agent_session::SessionTurn;
    use crate::agent::event::{AgentEvent, RawStream};
    use crate::agent::sandbox::SandboxTurnRequest;
    use crate::args::{Args, Paths};
    use crate::substrate::{
        DEFAULT_ACTOR_PORT, DEFAULT_ATESPACE, ENV_ACTOR_PORT, ENV_ACTOR_TEMPLATE, ENV_ATESPACE,
        ENV_CA_FILE, ENV_ENDPOINT, ENV_ROUTER_URL, ENV_TLS_DOMAIN, ENV_TOKEN, ENV_TOKEN_FILE,
        ENV_WORKER_POOL, RouterRetryPolicy, SubstrateConfig, SubstrateError, actor_name_for_key,
        execute_turn, execute_turn_with_retry, router_host_header,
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

    #[derive(Default)]
    struct FakeAteState {
        calls: Vec<String>,
        actors: HashMap<String, Actor>,
        bearer_headers: Vec<Option<String>>,
        created_pools: Vec<String>,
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
                    actor_template_namespace: atespace.to_owned(),
                    actor_template_name: "tmpl".into(),
                    status: phase as i32,
                    ateom_pod_namespace: String::new(),
                    ateom_pod_name: String::new(),
                    ateom_pod_ip: String::new(),
                    latest_snapshot_info: None,
                    worker_pool_name: String::new(),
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
        const NAME: &'static str = "ateapi.Control";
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
                    "/ateapi.Control/CreateAtespace" => {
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
                    "/ateapi.Control/CreateActor" => {
                        unary(
                            Unary(move |r: tonic::Request<CreateActorRequest>| {
                                this.record_auth(&r);
                                let mut actor = r.into_inner().actor.unwrap_or_default();
                                let name = actor
                                    .metadata
                                    .as_ref()
                                    .map(|m| m.name.clone())
                                    .unwrap_or_default();
                                actor.status = ActorPhase::Suspended as i32;
                                let mut st = this.lock();
                                st.calls.push(format!("CreateActor:{name}"));
                                st.created_pools.push(actor.worker_pool_name.clone());
                                st.actors.insert(name, actor.clone());
                                async move { Ok(tonic::Response::new(actor)) }
                            }),
                            req,
                        )
                        .await
                    }
                    "/ateapi.Control/GetActor" => {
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
                    "/ateapi.Control/ResumeActor" => {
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
                                        a.status = ActorPhase::Running as i32;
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
                    "/ateapi.Control/SuspendActor" => {
                        unary(
                            Unary(move |r: tonic::Request<ActorRefRequest>| {
                                this.record_auth(&r);
                                let name = r.into_inner().actor.map(|a| a.name).unwrap_or_default();
                                let mut st = this.lock();
                                st.calls.push(format!("SuspendActor:{name}"));
                                let res = st
                                    .actors
                                    .get_mut(&name)
                                    .map(|a| {
                                        a.status = ActorPhase::Suspended as i32;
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
                    "/ateapi.Control/DeleteActor" => {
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

    type SeenRequests = Arc<Mutex<Vec<(String, String)>>>;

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
                for line in req.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("host")
                    {
                        host = v.trim().to_owned();
                    }
                }
                seen_ref
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((request_line, host));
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
        assert_eq!(full.tls_domain.as_deref(), Some("api.ate-system.svc"));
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

    #[test]
    fn filtered_turn_env_strips_declared_denied_and_redacted_secrets() {
        let mut args = test_args();
        args.relayed_secrets
            .insert("jira".into(), "JIRA_API_TOKEN".into());
        args.env = vec![
            ("RUST_LOG".into(), "info".into()),
            ("JIRA_API_TOKEN".into(), "plain-jira-token".into()),
            ("ANTHROPIC_API_KEY".into(), "anything".into()),
            (
                "CUSTOM_LEAK".into(),
                "sk-ant-api03-1234567890abcdefghijklmnop".into(),
            ),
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
        let ndjson = concat!(
            "{\"v\":1,\"kind\":\"log\",\"level\":\"info\",\"label\":\"Token\",\"value\":\"sk-ant-api03-1234567890abcdefghijklmnop\"}\n",
            "{\"v\":1,\"kind\":\"result\",\"subtype\":\"success\",\"stop_reason\":\"end_turn\",\"turns\":1,\"cost_usd\":0.42}\n"
        );
        let (router_url, seen) = spawn_fake_router("200 OK", ndjson);
        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: Some("microvm-pool".into()),
            router_url: Some(router_url),
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            tls_domain: None,
            token: Some("tok-123".into()),
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree("/tmp/substrate-test".into(), None);
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-create-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = SandboxTurnRequest {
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
        assert!(
            lines
                .iter()
                .all(|l| !l.contains("sk-ant-api03-1234567890abcdefghijklmnop"))
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Result { cost_usd, .. }) if (*cost_usd - 0.42).abs() < 1e-9
        ));
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
            [(
                "POST /turn HTTP/1.1".to_owned(),
                router_host_header(&expected_actor, "crucible-test", DEFAULT_ACTOR_PORT),
            )]
        );
        assert_eq!(
            fake.calls(),
            vec![
                "CreateAtespace:crucible-test".to_owned(),
                format!("CreateActor:{expected_actor}"),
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
    async fn execute_turn_resumes_existing_session_actor_and_hibernates() {
        let fake = FakeAteApi::default();
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-resume-1".into(),
            completed_turns: 2,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        fake.seed_actor("crucible-test", &expected_actor, ActorPhase::Suspended);
        let endpoint = fake.serve().await;

        let cfg = SubstrateConfig {
            endpoint,
            atespace: "crucible-test".into(),
            actor_template: "crucible-smoke".into(),
            worker_pool: None,
            router_url: None,
            actor_port: DEFAULT_ACTOR_PORT,
            ca_file: None,
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree("/tmp/substrate-test".into(), None);
        let req = SandboxTurnRequest {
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
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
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
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree("/tmp/substrate-test".into(), None);
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-fail-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = SandboxTurnRequest {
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
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree("/tmp/substrate-test".into(), None);
        let req = SandboxTurnRequest {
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
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree("/tmp/substrate-test".into(), None);
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-deadline-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let deadline = Deadline::fixed(Instant::now(), Duration::from_millis(150));
        let req = SandboxTurnRequest {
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
            tls_domain: None,
            token: None,
            token_file: None,
        };
        let args = test_args();
        let turn = args.sandbox_turn();
        let paths = Paths::for_worktree("/tmp/substrate-test".into(), None);
        let session = SessionTurn {
            logical_name: "work".into(),
            provider_id: "sess-exit-1".into(),
            completed_turns: 0,
        };
        let expected_actor = actor_name_for_key(&session.provider_id);
        let req = SandboxTurnRequest {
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
                format!("ResumeActor:{expected_actor}"),
                format!("SuspendActor:{expected_actor}"),
                format!("DeleteActor:{expected_actor}"),
            ]
        );
    }

    #[tokio::test]
    #[ignore = "requires live Agent Substrate ate-api-server (e.g. kind crucible-substrate-spike)"]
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
        let paths = Paths::for_worktree("/tmp/substrate-live-smoke".into(), None);
        let redactor = Redactor::with_rules(args.secret_rules.clone());
        let provider_id = format!("live-smoke-{}", std::process::id());

        let first = SessionTurn {
            logical_name: "smoke".into(),
            provider_id: provider_id.clone(),
            completed_turns: 0,
        };
        let create_req = SandboxTurnRequest {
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
        let resume_req = SandboxTurnRequest {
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
}
