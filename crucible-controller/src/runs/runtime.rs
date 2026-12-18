//! Controller-side run runtime boundary (`KubePod` vs. Agent Substrate `SubstrateActor`).
//!
//! A standard Kubernetes run holds a live pod while parked on human approvals or external CI
//! calls. [`WorkRuntime`] models the hibernate/wake lifecycle so a run hosted on Agent Substrate
//! (`ateapi`) can checkpoint to object storage while parked and resume on a warm worker when the
//! blocking event settles.

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Which outer runtime hosts a playbook run's engine process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    KubePod,
    SubstrateActor,
}

impl RuntimeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            RuntimeKind::KubePod => "kube_pod",
            RuntimeKind::SubstrateActor => "substrate_actor",
        }
    }
}

impl fmt::Display for RuntimeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Derive a deterministic, RFC-1123-valid (`<= 63` chars, `[a-z0-9-]`) Substrate actor name for a
/// Crucible `run_id`. Both `launch` and `wake_run_if_substrate` use this so they address the same
/// actor.
pub fn actor_name_for_run(run_id: &str) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(run_id.as_bytes());
    let suffix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let prefix: String = run_id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() { c } else { '-' }
        })
        .take(40)
        .collect();
    let trimmed = prefix.trim_matches('-');
    if trimmed.is_empty() {
        format!("run-{suffix}")
    } else {
        format!("run-{trimmed}-{suffix}")
    }
}

/// Identifier of one live or hibernated run actor.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActorId(String);

impl ActorId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lifecycle state reported by a [`WorkRuntime`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ActorState {
    Starting,
    Running,
    Hibernated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<String>,
    },
    Terminal,
}

/// Parameters required to start one run actor on a [`WorkRuntime`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSpec {
    pub run_id: String,
    pub issue_key: String,
    pub actor_template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_pool: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Failure at the [`WorkRuntime`] boundary.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("{runtime} does not support {operation}")]
    Unsupported {
        runtime: RuntimeKind,
        operation: &'static str,
    },
    #[error("ateapi {operation} failed with HTTP {status}: {body}")]
    Http {
        operation: &'static str,
        status: u16,
        body: String,
    },
}

/// Controller-side lifecycle boundary for launching, hibernating, waking, and terminating runs.
#[async_trait::async_trait]
pub trait WorkRuntime: Send + Sync {
    fn kind(&self) -> RuntimeKind;
    async fn launch(&self, spec: &RunSpec) -> Result<ActorId>;
    async fn hibernate(&self, actor: &ActorId, reason: &str) -> Result<Option<String>>;
    async fn wake(&self, actor: &ActorId, trigger: &str) -> Result<()>;
    async fn state(&self, actor: &ActorId) -> Result<ActorState>;
    async fn terminate(&self, actor: &ActorId) -> Result<()>;
}

/// [`WorkRuntime`] backed by Agent Substrate's real `ateapi.Control` gRPC API via
/// [`crucible::ateapi::AteApiClient`].
#[derive(Clone, Debug)]
pub struct AteApiGrpcRuntime {
    atespace: String,
    client: crucible::ateapi::AteApiClient,
}

impl AteApiGrpcRuntime {
    pub fn new(atespace: impl Into<String>, client: crucible::ateapi::AteApiClient) -> Self {
        Self {
            atespace: atespace.into(),
            client,
        }
    }

    /// Build a live [`AteApiGrpcRuntime`] from `CRUCIBLE_SUBSTRATE_*` environment variables.
    /// Fails closed when `CRUCIBLE_SUBSTRATE_ENDPOINT` is unset or empty.
    pub async fn from_env() -> Result<(Self, String, Option<String>)> {
        let endpoint = std::env::var("CRUCIBLE_SUBSTRATE_ENDPOINT")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .context("CRUCIBLE_SUBSTRATE_ENDPOINT must be set for CONTROLLER_PLAYBOOK_EXECUTOR=substrate")?;
        let atespace = std::env::var("CRUCIBLE_SUBSTRATE_ATESPACE")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "crucible-spike".to_owned());
        let actor_template = std::env::var("CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "crucible-smoke".to_owned());
        let worker_pool = std::env::var("CRUCIBLE_SUBSTRATE_WORKER_POOL")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let ca_pem = match std::env::var("CRUCIBLE_SUBSTRATE_CA_FILE") {
            Ok(path) if !path.trim().is_empty() => Some(
                std::fs::read(path.trim())
                    .with_context(|| format!("reading CRUCIBLE_SUBSTRATE_CA_FILE {path:?}"))?,
            ),
            _ => None,
        };
        let tls_domain = std::env::var("CRUCIBLE_SUBSTRATE_TLS_DOMAIN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let bearer_token = match std::env::var("CRUCIBLE_SUBSTRATE_TOKEN") {
            Ok(tok) if !tok.trim().is_empty() => Some(tok.trim().to_owned()),
            _ => match std::env::var("CRUCIBLE_SUBSTRATE_TOKEN_FILE") {
                Ok(path) if !path.trim().is_empty() => Some(
                    std::fs::read_to_string(path.trim())
                        .with_context(|| format!("reading CRUCIBLE_SUBSTRATE_TOKEN_FILE {path:?}"))?
                        .trim()
                        .to_owned(),
                ),
                _ => std::fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/token")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            },
        };
        let client = crucible::ateapi::AteApiClient::connect(crucible::ateapi::AteApiConfig {
            endpoint,
            ca_pem,
            tls_domain,
            bearer_token,
        })
        .await?;
        client.ensure_atespace(&atespace).await?;
        Ok((Self::new(atespace, client), actor_template, worker_pool))
    }

    fn map_state(actor: &crucible::ateapi::Actor) -> ActorState {
        match actor.phase() {
            crucible::ateapi::ActorPhase::Resuming | crucible::ateapi::ActorPhase::Unspecified => {
                ActorState::Starting
            }
            crucible::ateapi::ActorPhase::Running
            | crucible::ateapi::ActorPhase::Suspending
            | crucible::ateapi::ActorPhase::Pausing => ActorState::Running,
            crucible::ateapi::ActorPhase::Suspended | crucible::ateapi::ActorPhase::Paused => {
                ActorState::Hibernated {
                    snapshot_id: actor.snapshot_id(),
                }
            }
            crucible::ateapi::ActorPhase::Crashed => ActorState::Terminal,
        }
    }
}

#[async_trait::async_trait]
impl WorkRuntime for AteApiGrpcRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::SubstrateActor
    }

    #[tracing::instrument(
        name = "substrate_runtime.launch",
        skip_all,
        fields(
            atespace = %self.atespace,
            run_id = %spec.run_id,
            actor_template = %spec.actor_template,
            worker_pool = spec.worker_pool.as_deref().unwrap_or(""),
        )
    )]
    async fn launch(&self, spec: &RunSpec) -> Result<ActorId> {
        let name = actor_name_for_run(&spec.run_id);
        let _ = self
            .client
            .create_actor(crucible::ateapi::CreateActorSpec {
                atespace: &self.atespace,
                name: &name,
                template_namespace: &self.atespace,
                template_name: &spec.actor_template,
                worker_pool: spec.worker_pool.as_deref(),
            })
            .await
            .context("creating substrate actor via ateapi")?;
        Ok(ActorId::new(name))
    }

    #[tracing::instrument(
        name = "substrate_runtime.hibernate",
        skip(self),
        fields(atespace = %self.atespace, actor = %actor, reason)
    )]
    async fn hibernate(&self, actor: &ActorId, reason: &str) -> Result<Option<String>> {
        let _ = reason;
        let suspended = self
            .client
            .suspend_actor(&self.atespace, actor.as_str())
            .await
            .with_context(|| format!("suspending substrate actor {actor} via ateapi"))?;
        Ok(suspended.snapshot_id())
    }

    #[tracing::instrument(
        name = "substrate_runtime.wake",
        skip(self),
        fields(atespace = %self.atespace, actor = %actor, trigger)
    )]
    async fn wake(&self, actor: &ActorId, trigger: &str) -> Result<()> {
        let _ = trigger;
        let _ = self
            .client
            .resume_actor(&self.atespace, actor.as_str())
            .await
            .with_context(|| format!("resuming substrate actor {actor} via ateapi"))?;
        Ok(())
    }

    #[tracing::instrument(
        name = "substrate_runtime.state",
        skip(self),
        fields(atespace = %self.atespace, actor = %actor)
    )]
    async fn state(&self, actor: &ActorId) -> Result<ActorState> {
        let current = self
            .client
            .get_actor(&self.atespace, actor.as_str())
            .await
            .with_context(|| format!("reading substrate actor {actor} via ateapi"))?;
        Ok(Self::map_state(&current))
    }

    #[tracing::instrument(
        name = "substrate_runtime.terminate",
        skip(self),
        fields(atespace = %self.atespace, actor = %actor)
    )]
    async fn terminate(&self, actor: &ActorId) -> Result<()> {
        // Substrate v0.0.9 requires an actor to be suspended before DeleteActor accepts it.
        let _ = self
            .client
            .suspend_actor(&self.atespace, actor.as_str())
            .await;
        let _ = self
            .client
            .delete_actor(&self.atespace, actor.as_str())
            .await
            .with_context(|| format!("deleting substrate actor {actor} via ateapi"))?;
        Ok(())
    }
}

/// Execute a playbook inside a live Substrate actor over `atenet-router` (`POST /run`), streaming
/// NDJSON `session.jsonl` chunks into `session_path` so Desktop's `GET /api/runs/:run_id/live`
/// relays them in real time, then folding the completed session into the controller DB and
/// terminating the actor.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    name = "substrate_runtime.drive_run",
    skip_all,
    fields(
        atespace = %runtime.atespace,
        actor = %actor,
        issue_key = %issue_key,
        run_id = %run_id,
    )
)]
pub async fn drive_substrate_run(
    db: crate::client::Db,
    runtime: AteApiGrpcRuntime,
    actor: ActorId,
    router_url: String,
    issue_key: String,
    run_id: String,
    session_path: std::path::PathBuf,
    pack_tar_gz_b64: String,
    extra_args: Vec<String>,
    env: BTreeMap<String, String>,
) {
    use futures_util::StreamExt as _;
    use tokio::io::AsyncWriteExt as _;

    let host_header = format!(
        "{}.{}.actors.resources.substrate.ate.dev:8080",
        actor.as_str(),
        runtime.atespace
    );
    let url = format!("{}/run", router_url.trim_end_matches('/'));
    let payload = serde_json::json!({
        "pack_tar_gz_b64": pack_tar_gz_b64,
        "extra_args": extra_args,
        "env": env,
    });

    let client = match reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(%run_id, error = %err, "failed to build actor http client");
            return;
        }
    };

    // Wait briefly for the actor's HTTP runner on :8080 to listen after ResumeActor returns.
    let mut resp = None;
    for attempt in 1..=15 {
        match client
            .post(&url)
            .header(reqwest::header::HOST, &host_header)
            .json(&payload)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                resp = Some(r);
                break;
            }
            Ok(r) => {
                tracing::info!(
                    %run_id,
                    %actor,
                    attempt,
                    status = %r.status(),
                    "substrate actor /run not ready yet; retrying"
                );
            }
            Err(err) => {
                tracing::info!(
                    %run_id,
                    %actor,
                    attempt,
                    error = %err,
                    "substrate actor /run connect retry"
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    let Some(resp) = resp else {
        tracing::warn!(%run_id, %actor, %host_header, "substrate actor never answered /run");
        let _ = crate::runs::store::set_run_status(db.pool(), &run_id, "no-session").await;
        let _ = runtime.terminate(&actor).await;
        return;
    };

    if let Ok(mut file) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&session_path)
        .await
    {
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    let _ = file.write_all(&bytes).await;
                    let _ = file.flush().await;
                }
                Err(err) => {
                    tracing::warn!(%run_id, %actor, error = %err, "substrate actor stream error");
                    break;
                }
            }
        }
    }

    let session = std::fs::read_to_string(&session_path).unwrap_or_default();
    if session.trim().is_empty() {
        let _ = crate::runs::store::set_run_status(db.pool(), &run_id, "no-session").await;
    } else {
        if let Err(err) =
            crate::runs::blob_store::put_run_session(db.blobs(), &run_id, session.as_bytes()).await
        {
            tracing::warn!(%run_id, error = %err, "storing substrate run session failed");
        }
        if let Err(err) =
            crate::runs::completion::complete_run(&db, &issue_key, &run_id, None, &session).await
        {
            tracing::warn!(%run_id, error = %err, "completing substrate run failed");
        }
    }
    let _ = runtime.terminate(&actor).await;
}

/// Best-effort wake of a hibernated Substrate actor when an external event (such as a human
/// decision answer) unblocks `run_id`. No-ops when `CRUCIBLE_SUBSTRATE_ENDPOINT` is unset.
pub async fn wake_run_if_substrate(run_id: &str, trigger: &str) {
    if std::env::var("CRUCIBLE_SUBSTRATE_ENDPOINT")
        .ok()
        .is_none_or(|v| v.trim().is_empty())
    {
        return;
    }
    match AteApiGrpcRuntime::from_env().await {
        Ok((runtime, _, _)) => {
            let actor = ActorId::new(actor_name_for_run(run_id));
            if let Err(err) = runtime.wake(&actor, trigger).await {
                tracing::warn!(
                    run_id,
                    actor = %actor,
                    trigger,
                    error = %err,
                    "failed to wake substrate actor"
                );
            } else {
                tracing::info!(run_id, actor = %actor, trigger, "woke substrate actor");
            }
        }
        Err(err) => {
            tracing::warn!(
                run_id,
                trigger,
                error = %err,
                "could not connect to substrate ateapi to wake actor"
            );
        }
    }
}

/// [`WorkRuntime`] backed by an Agent Substrate `ateapi` HTTP/JSON control plane.
#[derive(Clone, Debug)]
pub struct SubstrateActorRuntime {
    base_url: String,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct LaunchResponse {
    actor_id: String,
}

#[derive(Serialize)]
struct HibernateRequest<'a> {
    reason: &'a str,
}

#[derive(Deserialize)]
struct HibernateResponse {
    snapshot_id: Option<String>,
}

#[derive(Serialize)]
struct WakeRequest<'a> {
    trigger: &'a str,
}

impl SubstrateActorRuntime {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .context("building substrate ateapi http client")?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn check(resp: reqwest::Response, operation: &'static str) -> Result<reqwest::Response> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        Err(RuntimeError::Http {
            operation,
            status,
            body,
        }
        .into())
    }
}

#[async_trait::async_trait]
impl WorkRuntime for SubstrateActorRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::SubstrateActor
    }

    #[tracing::instrument(
        name = "substrate_http_runtime.launch",
        skip_all,
        fields(
            base_url = %self.base_url,
            run_id = %spec.run_id,
            actor_template = %spec.actor_template,
        )
    )]
    async fn launch(&self, spec: &RunSpec) -> Result<ActorId> {
        let resp = self
            .client
            .post(self.url("/v1/actors"))
            .json(spec)
            .send()
            .await
            .context("launching substrate actor")?;
        let resp = Self::check(resp, "launch").await?;
        let body: LaunchResponse = resp.json().await.context("decoding launch response")?;
        Ok(ActorId::new(body.actor_id))
    }

    async fn hibernate(&self, actor: &ActorId, reason: &str) -> Result<Option<String>> {
        let path = format!("/v1/actors/{}/hibernate", actor.as_str());
        let resp = self
            .client
            .post(self.url(&path))
            .json(&HibernateRequest { reason })
            .send()
            .await
            .with_context(|| format!("hibernating substrate actor {actor}"))?;
        let resp = Self::check(resp, "hibernate").await?;
        let body: HibernateResponse = resp.json().await.context("decoding hibernate response")?;
        Ok(body.snapshot_id)
    }

    async fn wake(&self, actor: &ActorId, trigger: &str) -> Result<()> {
        let path = format!("/v1/actors/{}/wake", actor.as_str());
        let resp = self
            .client
            .post(self.url(&path))
            .json(&WakeRequest { trigger })
            .send()
            .await
            .with_context(|| format!("waking substrate actor {actor}"))?;
        let _ = Self::check(resp, "wake").await?;
        Ok(())
    }

    #[tracing::instrument(
        name = "substrate_http_runtime.state",
        skip(self),
        fields(base_url = %self.base_url, actor = %actor)
    )]
    async fn state(&self, actor: &ActorId) -> Result<ActorState> {
        let path = format!("/v1/actors/{}", actor.as_str());
        let resp = self
            .client
            .get(self.url(&path))
            .send()
            .await
            .with_context(|| format!("reading substrate actor {actor} state"))?;
        let resp = Self::check(resp, "state").await?;
        resp.json().await.context("decoding actor state")
    }

    #[tracing::instrument(
        name = "substrate_http_runtime.terminate",
        skip(self),
        fields(base_url = %self.base_url, actor = %actor)
    )]
    async fn terminate(&self, actor: &ActorId) -> Result<()> {
        let path = format!("/v1/actors/{}", actor.as_str());
        let resp = self
            .client
            .delete(self.url(&path))
            .send()
            .await
            .with_context(|| format!("terminating substrate actor {actor}"))?;
        let _ = Self::check(resp, "terminate").await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use crucible::plan::admission::Lane;
    use crucible::plan::attempt::{Attempt, AttemptOutcome};
    use crucible::plan::decide::DecisionDesk;
    use crucible::plan::exec::{
        ExecCfg, ParkAction, ParkEvent, ParkHook, PlanExit, Prior, Substrate, execute,
    };
    use crucible::plan::ir::{Task, TaskName, ValidPlan};
    use crucible::plan::task_runner::TaskRunner;
    use crucible_contract::decision::QuestionId;
    use crucible_contract::decision_request::{
        AnswerRecord, OpenRequest, RequestState, RequestStatus,
    };
    use crucible_contract::session::TaskStatus;
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    use crate::runs::runtime::{
        ActorState, RunSpec, RuntimeKind, SubstrateActorRuntime, WorkRuntime,
    };

    #[derive(Default)]
    struct StandInAteApi {
        actors: Mutex<BTreeMap<String, ActorState>>,
        snapshots: Mutex<u64>,
        hibernates: Mutex<Vec<(String, String)>>,
        wakes: Mutex<Vec<(String, String)>>,
    }

    #[derive(Deserialize)]
    struct StandInHibernate {
        reason: String,
    }

    #[derive(Deserialize)]
    struct StandInWake {
        trigger: String,
    }

    #[derive(Serialize)]
    struct StandInLaunchResp {
        actor_id: String,
    }

    #[derive(Serialize)]
    struct StandInHibernateResp {
        snapshot_id: String,
    }

    async fn spawn_ateapi() -> (String, Arc<StandInAteApi>) {
        let state = Arc::new(StandInAteApi::default());
        let app = Router::new()
            .route(
                "/v1/actors",
                post(
                    |State(s): State<Arc<StandInAteApi>>, Json(spec): Json<RunSpec>| async move {
                        let id = format!("actor-{}", spec.run_id);
                        s.actors
                            .lock()
                            .expect("lock")
                            .insert(id.clone(), ActorState::Running);
                        Json(StandInLaunchResp { actor_id: id })
                    },
                ),
            )
            .route(
                "/v1/actors/{id}",
                get(
                    |State(s): State<Arc<StandInAteApi>>, Path(id): Path<String>| async move {
                        match s.actors.lock().expect("lock").get(&id).cloned() {
                            Some(st) => Ok(Json(st)),
                            None => Err(StatusCode::NOT_FOUND),
                        }
                    },
                )
                .delete(
                    |State(s): State<Arc<StandInAteApi>>, Path(id): Path<String>| async move {
                        let mut actors = s.actors.lock().expect("lock");
                        if let Some(slot) = actors.get_mut(&id) {
                            *slot = ActorState::Terminal;
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::NOT_FOUND
                        }
                    },
                ),
            )
            .route(
                "/v1/actors/{id}/hibernate",
                post(
                    |State(s): State<Arc<StandInAteApi>>,
                     Path(id): Path<String>,
                     Json(body): Json<StandInHibernate>| async move {
                        let mut actors = s.actors.lock().expect("lock");
                        let Some(slot) = actors.get_mut(&id) else {
                            return Err(StatusCode::NOT_FOUND);
                        };
                        let mut seq = s.snapshots.lock().expect("lock");
                        *seq += 1;
                        let snap = format!("zstd-snap-{seq}");
                        *slot = ActorState::Hibernated {
                            snapshot_id: Some(snap.clone()),
                        };
                        s.hibernates.lock().expect("lock").push((id, body.reason));
                        Ok(Json(StandInHibernateResp { snapshot_id: snap }))
                    },
                ),
            )
            .route(
                "/v1/actors/{id}/wake",
                post(
                    |State(s): State<Arc<StandInAteApi>>,
                     Path(id): Path<String>,
                     Json(body): Json<StandInWake>| async move {
                        let mut actors = s.actors.lock().expect("lock");
                        let Some(slot) = actors.get_mut(&id) else {
                            return Err(StatusCode::NOT_FOUND);
                        };
                        *slot = ActorState::Running;
                        s.wakes.lock().expect("lock").push((id, body.trigger));
                        Ok(StatusCode::OK)
                    },
                ),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stand-in ateapi");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state)
    }

    #[derive(Debug)]
    struct ApprovalDesk {
        answered: Mutex<Option<String>>,
    }

    impl ApprovalDesk {
        fn pending() -> Self {
            Self {
                answered: Mutex::new(None),
            }
        }

        fn approve(&self, label: &str) {
            *self.answered.lock().expect("lock") = Some(label.to_owned());
        }

        fn state(&self) -> RequestState {
            let status = match self.answered.lock().expect("lock").clone() {
                None => RequestStatus::Open,
                Some(label) => {
                    let labels =
                        BTreeMap::from([(QuestionId::new("go").expect("qid"), vec![label])]);
                    RequestStatus::Answered {
                        answer: AnswerRecord {
                            labels,
                            decided_by: "user:operator".into(),
                            decided_at: "2026-12-18T12:00:00Z".into(),
                            evidence_digest: "sha256:test".into(),
                            note: Some("approved by operator".into()),
                        },
                    }
                }
            };
            RequestState {
                id: "req-1".into(),
                evidence_digest: "sha256:test".into(),
                expires_at: "2026-12-19T12:00:00Z".into(),
                status,
            }
        }
    }

    impl DecisionDesk for ApprovalDesk {
        fn open(&self, _request: &OpenRequest) -> Result<RequestState, String> {
            Ok(self.state())
        }

        fn poll(&self, _id: &str) -> Result<RequestState, String> {
            Ok(self.state())
        }

        fn interval(&self) -> Duration {
            Duration::from_millis(5)
        }
    }

    struct HibernateOnPark {
        parked_tasks: Mutex<Vec<TaskName>>,
    }

    impl ParkHook for HibernateOnPark {
        fn on_park(&self, event: ParkEvent<'_>) -> ParkAction {
            self.parked_tasks
                .lock()
                .expect("lock")
                .extend(event.waiting_tasks.iter().cloned());
            ParkAction::Hibernate
        }
    }

    struct RecordingRunner {
        ran: Vec<String>,
    }

    impl TaskRunner for RecordingRunner {
        fn run(
            &mut self,
            task: &Task,
            _attempt: u32,
            _inputs: &BTreeMap<TaskName, Value>,
            _lane: Option<&Lane<'_>>,
        ) -> Attempt {
            self.ran.push(task.name.0.clone());
            Attempt {
                outcome: AttemptOutcome::Pass(json!({"task": task.name.0})),
                cost_usd: 0.0,
                repairs: Vec::new(),
            }
        }
    }

    fn compile_approval_playbook() -> ValidPlan {
        let src = r#"
prepare = task.Command(name = "prepare", run = "echo prepare")
gate = task.Route(
    name = "gate",
    depends_on = [prepare],
    decider = route.Human(timeout = "20m"),
    questions = {
        "go": route.Choice(
            ask = "Deploy?",
            options = {
                "approve": "deploy it",
                "deny": "stop",
            },
            drop = ["deny", "uncertain"],
        ),
    },
)
deploy = task.Command(
    name = "deploy",
    run = "echo deploy",
    depends_on = [gate],
    when = gate.go.any_of("approve"),
)
done = task.Command(
    name = "done",
    run = "echo done",
    depends_on = [deploy],
    join = "settled",
)
workflow.Playbook(tasks = [prepare, gate, deploy, done], result = done)
"#;
        let root = crucible::plan::starlark::CompileRoot::read(std::path::Path::new("."))
            .expect("compile root");
        let compiled = crucible::plan::starlark::compile_source_in(
            src,
            std::path::Path::new("playbook.star"),
            root,
            &BTreeMap::new(),
        )
        .expect("compile starlark playbook");
        crucible::plan::authoring::parse(
            &compiled.canonical_json,
            std::path::Path::new("playbook.star"),
        )
        .expect("parse compiled workflow")
        .plan
    }

    #[tokio::test]
    async fn a_parked_playbook_hibernates_on_substrate_and_resumes_on_approval_wake() {
        let (base_url, ateapi) = spawn_ateapi().await;
        let runtime = SubstrateActorRuntime::new(base_url).expect("runtime");
        assert_eq!(runtime.kind(), RuntimeKind::SubstrateActor);

        let actor = runtime
            .launch(&RunSpec {
                run_id: "run-42".into(),
                issue_key: "PLAYBOOK-42".into(),
                actor_template: "crucible-engine-v1".into(),
                worker_pool: Some("warm-pool-a".into()),
                env: BTreeMap::new(),
            })
            .await
            .expect("launch");
        assert_eq!(
            runtime.state(&actor).await.expect("state"),
            ActorState::Running
        );

        let plan = compile_approval_playbook();
        let substrate = Substrate {
            caps: BTreeSet::from([crucible::plan::ir::NEEDS_HUMAN.to_owned()]),
        };
        let desk = ApprovalDesk::pending();
        let park_hook = HibernateOnPark {
            parked_tasks: Mutex::new(Vec::new()),
        };

        // Pass 1: `prepare` settles, `gate` parks, ParkHook triggers Hibernate cleanly.
        let mut pass1_runner = RecordingRunner { ran: Vec::new() };
        let mut pass1_order = Vec::new();
        let pass1 = execute(
            &plan,
            &substrate,
            ExecCfg {
                decisions: Some(&desk),
                park: Some(&park_hook),
                ..ExecCfg::default()
            },
            &mut pass1_runner,
            |task, _| pass1_order.push(task.name.clone()),
        )
        .expect("pass 1 execute");

        assert_eq!(
            pass1.exit,
            PlanExit::Stopped,
            "hibernated run yields cleanly at checkpoint"
        );
        assert_eq!(pass1_runner.ran, vec!["prepare"]);
        assert_eq!(
            *park_hook.parked_tasks.lock().expect("lock"),
            vec![TaskName::from("gate")]
        );
        assert_eq!(
            pass1.results[&TaskName::from("prepare")].status,
            TaskStatus::Pass
        );
        assert!(!pass1.results.contains_key(&TaskName::from("deploy")));

        // Controller checkpoints and hibernates the actor while waiting for human approval.
        let snap = runtime
            .hibernate(&actor, "waiting on gate")
            .await
            .expect("hibernate");
        assert_eq!(snap.as_deref(), Some("zstd-snap-1"));
        assert_eq!(
            *ateapi.hibernates.lock().expect("lock"),
            vec![(actor.as_str().to_owned(), "waiting on gate".into())]
        );
        assert_eq!(
            runtime.state(&actor).await.expect("state"),
            ActorState::Hibernated {
                snapshot_id: Some("zstd-snap-1".into()),
            }
        );

        // External approval arrives -> controller wakes the actor.
        desk.approve("approve");
        runtime
            .wake(&actor, "decision_answered:req-1")
            .await
            .expect("wake");
        assert_eq!(
            runtime.state(&actor).await.expect("state"),
            ActorState::Running
        );
        assert_eq!(
            *ateapi.wakes.lock().expect("lock"),
            vec![(actor.as_str().to_owned(), "decision_answered:req-1".into())]
        );

        // Pass 2: resume from Pass 1's settled tasks; `prepare` is skipped, `gate` and `deploy` settle.
        let prior = Prior {
            results: pass1.results.clone(),
            order: pass1_order,
            elapsed: Duration::ZERO,
            admitted: true,
            ..Prior::default()
        };
        let mut pass2_runner = RecordingRunner { ran: Vec::new() };
        let pass2 = execute(
            &plan,
            &substrate,
            ExecCfg {
                decisions: Some(&desk),
                park: Some(&park_hook),
                prior: Some(&prior),
                ..ExecCfg::default()
            },
            &mut pass2_runner,
            |_, _| {},
        )
        .expect("pass 2 execute");

        assert_eq!(pass2.exit, PlanExit::Completed);
        assert!(pass2.valid);
        assert_eq!(
            pass2_runner.ran,
            vec!["deploy", "done"],
            "prepare was settled before hibernate and must not rerun"
        );
        assert_eq!(
            pass2.results[&TaskName::from("gate")].status,
            TaskStatus::Pass
        );
        assert_eq!(
            pass2.results[&TaskName::from("deploy")].status,
            TaskStatus::Pass
        );

        runtime.terminate(&actor).await.expect("terminate");
        assert_eq!(
            runtime.state(&actor).await.expect("state"),
            ActorState::Terminal
        );
    }
}
