//! The served app's shared state and the response types every handler returns. Slice handler
//! modules depend on this and on [`crate::api::dto`]; only [`crate::api`] itself assembles the router.

use crate::client::Db;
use crate::daemon::overrides::QueueOverrideSink;
use crate::daemon::queue::WorkQueue;
#[cfg(feature = "autoresearch")]
use crate::issues::repo_ref::RepoWhitelist;
use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::future::Future;
use std::sync::Arc;
use utoipa::ToSchema;

tokio::task_local! {
    static REQUEST_ID: String;
}

/// Run `future` with the request id the HTTP middleware minted, so every error and log line in
/// the request names the same value.
pub(crate) async fn with_request_id<F: Future>(request_id: String, future: F) -> F::Output {
    REQUEST_ID.scope(request_id, future).await
}

pub(crate) fn current_request_id() -> Option<String> {
    REQUEST_ID.try_with(Clone::clone).ok()
}

/// JSON request bodies and responses. Decoding goes through `serde_json::Value`, which is the
/// only reader that carries the engine's arbitrary-precision numbers through tagged enums and
/// flattened structs; a body that parses but does not fit the type is a 422 like `axum::Json`.
pub(crate) struct Json<T>(pub(crate) T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> FromRequest<S> for Json<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let axum::Json(value) = axum::Json::<serde_json::Value>::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        serde_json::from_value(value).map(Json).map_err(|e| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(ErrorBody::new(format!("invalid request body: {e}"))),
            )
                .into_response()
        })
    }
}

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

/// The daemon's unattended-run caps (circuit breakers) — exposed for the overview dashboard.
#[derive(Debug, Clone)]
pub struct Caps {
    pub max_concurrent_pods: u32,
    pub max_scopes_per_day: u32,
    pub daily_cost_ceiling: f64,
}

/// Shared handler state: the read-only DB facade plus the override sink writes go through.
#[derive(Clone)]
pub struct ApiState {
    pub(crate) db: Db,
    pub(crate) schedules: crate::launches::schedules::ScheduleStore,
    pub(crate) sink: QueueOverrideSink,
    pub(crate) queue: WorkQueue,
    pub(crate) caps: Option<Caps>,
    pub(crate) roles: crate::identity::auth::Roles,
    /// The daemon's autopilot flag; `None` where no daemon loaded one.
    #[cfg(feature = "autoresearch")]
    pub(crate) autopilot: Option<crate::daemon::autopilot_flag::AutopilotFlag>,
    /// Whether the autoresearch routes are mounted: the feature is built and
    /// `CONTROLLER_AUTORESEARCH` is on.
    #[cfg(feature = "autoresearch")]
    pub(crate) autoresearch: bool,
    /// The namespace loop pods run in — the read-only live relay (`GET /api/runs/:id/live`) resolves
    /// a running run's pod IP here, the same namespace the pod dispatch uses.
    pub(crate) pod_namespace: String,
    /// The shared per-cluster kube clients: the turn live relay follows a pod on whichever cluster
    /// its ledger row names, and `stop_pod` deletes it there.
    pub(crate) clusters: Arc<crate::runs::clusters::ClusterClients>,
    /// The per-cluster GPU/Kueue snapshot cache behind `GET /api/clusters`.
    pub(crate) cluster_stats: Arc<crate::runs::cluster_stats::ClusterStats>,
    /// The TCP port a loop pod's control bridge listens on, dialed by the live relay.
    pub(crate) control_port: u16,
    pub(crate) rex_port: u16,
    /// The runtime config-override store (Lane O2): `GET /api/config` reads its resolved knobs +
    /// source tags, `PUT /api/config/overrides` writes the ConfigMap. `None` in tests / when no
    /// override store is threaded (both config endpoints then answer 503).
    pub(crate) config: Option<crate::daemon::overrides_store::ConfigStore>,
    /// The `POST /api/repos` org whitelist + env-seeded-repo exemption (Lane O3), built once off
    /// the parsed `ControllerCfg` at startup (`cfg.repo_whitelist()`). Deploy-pinned — never part
    /// of the Lane O2 runtime-override set.
    #[cfg(feature = "autoresearch")]
    pub(crate) repo_whitelist: Arc<RepoWhitelist>,
    /// `ControllerCfg::scratch_root()` — the flow-cache root (`GET /api/runs/{id}/flow`).
    pub(crate) scratch_dir: std::path::PathBuf,
    /// The daemon's manual reconcile trigger: `POST /api/reconcile` fires `notify_one` and the
    /// select loop runs a discovery poll + full non-terminal re-enqueue. The daemon holds a clone;
    /// permit semantics coalesce clicks that land while a pass runs.
    pub(crate) reconcile_now: Arc<tokio::sync::Notify>,
    /// The Jira Cloud creds the `POST /api/jira` adopt path fetches with (controller-side only).
    /// `None` when unconfigured — the endpoint then answers a clear 503 instead of a broken fetch.
    pub(crate) jira: Option<crate::launches::jira::JiraConfig>,
    /// The experiment-emission context (`ControllerCfg::emission_ctx`) behind
    /// `POST /api/emissions/run`. `None` ⇒ the endpoint answers 503.
    pub(crate) emission: Option<crate::launches::emission::EmissionCtx>,
    /// The deploy's named broker codegen contracts (`ControllerCfg::broker_contracts`): the set
    /// `GET /api/config/broker-contracts` lists and `POST /api/scenarios` validates a named
    /// `codegen_contract` against. Deploy-pinned like `repo_whitelist`, never a Lane O2 override.
    pub(crate) broker_contracts: crate::config::BrokerContracts,
    /// The admin bounds a playbook launcher's ceilings are checked against
    /// (`CONTROLLER_PLAYBOOK_MAX_COST_USD` / `CONTROLLER_PLAYBOOK_MAX_TIME`). Deploy-pinned like
    /// `broker_contracts`; a pack may not declare either.
    pub(crate) playbook_caps: crate::config::PlaybookCaps,
    /// What substrate this deployment can dispatch a pack's agent onto, derived from the deploy
    /// profile and the playbook executor. Deploy-pinned; the preview gate warns on it and the
    /// launch endpoints refuse on it.
    pub(crate) dispatch: crate::playbooks::dispatch::DispatchCapability,
    /// The GitHub App the graduation PR pushes as, when the deploy configured one; `None` falls
    /// back to the PAT chain the scope-pack PR already uses.
    pub(crate) pack_pr_app: Option<crate::secrets::github_app::GithubAppTokenSource>,
    /// This controller's own externally reachable base URL (`CONTROLLER_PUBLIC_URL`), which the
    /// co-draft skill file and setup commands are rendered against. `None` falls back to the
    /// forwarded host of the request that asked.
    pub(crate) public_url: Option<String>,
    pub(crate) hooks_public_url: Option<String>,
    /// The hub's one Vault client, and the whole reason the secrets registry can hold bytes.
    /// `None` — local mode, a deployment with no Vault reach, tests — answers the registry's
    /// write routes with 503 instead of storing metadata that points at nothing.
    pub(crate) vault: Option<Arc<crate::secrets::vault::VaultClient>>,
    /// Where a registered secret's bytes are read from, the same reader a dispatch uses.
    /// `None` reads nothing.
    pub(crate) secret_provider: Option<Arc<dyn crate::secrets::provider::SecretProvider>>,
    /// The environment variable names the deploy profile already fills from pre-created cluster
    /// Secrets. The preview gate warns when a pack declares a secret one of these also supplies.
    pub(crate) profile_secret_env: Arc<Vec<String>>,
    /// The key `hmac_sha256` webhook secrets are sealed under.
    pub(crate) webhook_keys: Option<Arc<crate::launches::webhooks::keys::WebhookKeys>>,
    /// The dispatch-target contract records `GET /api/config` reports; the same registry the
    /// launch gate reads.
    pub(crate) contracts: Arc<crate::runs::contract::ContractRegistry>,
    /// `POST /api/images/refresh` fires this; the catalog watcher sweeps on it.
    pub(crate) images_refresh: Arc<tokio::sync::Notify>,
    /// The cluster a launch that names no target dispatches onto (`CONTROLLER_DISPATCH_CLUSTER`).
    pub(crate) default_cluster: String,
    /// Who may dispatch to which shared cluster. Empty = every connected cluster is open to every
    /// authenticated caller, which is what a deployment configuring no policy keeps.
    pub(crate) cluster_policy: Arc<crate::runs::dispatch_target::ClusterPolicy>,
    /// The policy set in force (RFC-0003 C-POLICY), swapped whole by `activate`.
    pub(crate) policy: crate::authz::policy::ActivePolicy,
    /// The deploy profile the cluster identity rules and agent tools are read from.
    pub(crate) deploy_profile: Option<std::path::PathBuf>,
    /// `deploy_profile`, read once.
    pub(crate) profile_cache: crate::config::ProfileCache,
    /// Whether the issuer mints agent tokens: runs get agent tools, and dispatches record who they
    /// act for.
    pub(crate) agent_tools: bool,
    /// Where and for what agent tokens are minted, `None` when they are not.
    pub(crate) agent_tokens: Option<crate::runs::workpod::agent_servers::AgentTokens>,
    /// Whether people's cluster usernames matter here: people sign in to MCP clients, link through
    /// a cluster's OAuth, or launch runs whose agent tokens carry them. What serves the identity
    /// routes (linking, the administrator's override), the consent page and the settings' identity
    /// panels.
    pub(crate) identities: bool,
    /// The TokenReview every cluster identity link is proven by.
    pub(crate) reviewer: Arc<dyn crate::identity::kube_links::ClusterReviewer>,
    /// Linking through a cluster's OpenShift OAuth server; `None` without a `[cluster_link]` table.
    pub(crate) cluster_links: Option<Arc<crate::identity::cluster_link::ClusterLinks>>,
    /// The issuer whose people grant the consent page decides; `None` when it serves no people.
    pub(crate) people_issuer: Option<Arc<crate::agent_auth::AgentAuth>>,
    pub(crate) calls_github: Option<crate::config::GithubToken>,
    pub(crate) github_client_id: Option<String>,
    pub(crate) call_tasks: crate::calls::compile::CallTasks,
    pub(crate) call_backends: Arc<crate::calls::ExternalBackends>,
    #[cfg(test)]
    pub(crate) calls_tekton: Result<
        std::collections::BTreeMap<String, crate::calls::tekton::cluster::TektonCluster>,
        String,
    >,
    #[cfg(test)]
    pub(crate) github_logins: crate::identity::github_logins::GithubLogins,
    pub(crate) forge_signed_in: crate::identity::forge::held::SignedIn,
    pub(crate) gitlab_hosts: Arc<Vec<crate::identity::forge::ForgeHost>>,
    pub(crate) calls_gitlab: Option<crate::config::GitlabToken>,
    #[cfg(test)]
    pub(crate) gitlab_token_files: Arc<
        Result<
            std::collections::BTreeMap<crate::identity::forge::ForgeHost, std::path::PathBuf>,
            String,
        >,
    >,
    pub(crate) gitlab_client_ids:
        Arc<std::collections::BTreeMap<crate::identity::forge::ForgeHost, String>>,
}

impl ApiState {
    /// The catalog watcher's refresh signal, fired by `POST /api/images/refresh`.
    pub fn images_refresh(&self) -> Arc<tokio::sync::Notify> {
        self.images_refresh.clone()
    }

    /// The trackers a watch may sweep on this controller, built from the same Jira credentials
    /// the adopt path uses.
    pub(crate) fn trackers(&self) -> crate::launches::jira::Trackers {
        crate::launches::jira::trackers(self.jira.clone())
    }

    /// Assemble the shared handler state: the runtime handles the daemon owns, plus the
    /// deploy-pinned fields (caps, roles, whitelist, jira, …) read off the parsed [`ControllerCfg`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Db,
        sink: QueueOverrideSink,
        queue: WorkQueue,
        clusters: Arc<crate::runs::clusters::ClusterClients>,
        config: Option<crate::daemon::overrides_store::ConfigStore>,
        reconcile_now: Arc<tokio::sync::Notify>,
        contracts: Arc<crate::runs::contract::ContractRegistry>,
        policy: crate::authz::policy::ActivePolicy,
        cfg: &crate::config::ControllerCfg,
    ) -> Self {
        let schedules = crate::launches::schedules::ScheduleStore::new(db.clone());
        Self {
            db,
            schedules,
            sink,
            queue,
            caps: Some(Caps {
                max_concurrent_pods: cfg.profile.max_concurrent_pods,
                max_scopes_per_day: cfg.profile.max_scopes_per_day,
                daily_cost_ceiling: cfg.profile.daily_cost_ceiling,
            }),
            roles: crate::identity::auth::Roles::new(
                cfg.admins.clone(),
                cfg.operators.clone(),
                cfg.operator_groups.clone(),
            ),
            #[cfg(feature = "autoresearch")]
            autopilot: cfg.autopilot.clone(),
            #[cfg(feature = "autoresearch")]
            autoresearch: cfg.autoresearch_enabled(),
            pod_namespace: cfg.pod_namespace.clone(),
            cluster_stats: Arc::new(crate::runs::cluster_stats::ClusterStats::new(
                clusters.clone(),
            )),
            reviewer: Arc::new(crate::identity::kube_links::KubeReviewer(clusters.clone())),
            cluster_links: None,
            people_issuer: None,
            deploy_profile: cfg.deploy_profile.clone(),
            profile_cache: cfg.profile_cache.clone(),
            agent_tools: cfg.issues_agent_tokens(),
            identities: cfg.issues_agent_tokens(),
            agent_tokens: crate::runs::workpod::agent_servers::AgentTokens::from_cfg(cfg)
                .ok()
                .flatten(),
            clusters,
            control_port: cfg.control_port,
            rex_port: cfg.rex_port,
            config,
            #[cfg(feature = "autoresearch")]
            repo_whitelist: Arc::new(cfg.repo_whitelist()),
            scratch_dir: cfg.scratch_root().to_path_buf(),
            reconcile_now,
            jira: cfg.jira_config(),
            emission: crate::launches::emission::EmissionCtx::from_cfg(cfg),
            broker_contracts: cfg.broker_contracts.clone(),
            playbook_caps: crate::config::PlaybookCaps {
                max_cost: cfg.playbook_max_cost_cap,
                max_time: cfg.playbook_max_time_cap.clone(),
            },
            dispatch: crate::playbooks::dispatch::DispatchCapability::from_cfg(cfg),
            default_cluster: cfg.dispatch_cluster.clone(),
            // A malformed policy already failed the boot validation; an unparsable one here would
            // be a second, silent source of truth, so it reads as "nothing restricted".
            cluster_policy: Arc::new(
                crate::runs::dispatch_target::cluster_policy(cfg).unwrap_or_default(),
            ),
            pack_pr_app: cfg.github_app.clone(),
            public_url: cfg.public_url.clone(),
            hooks_public_url: cfg.hooks_public_url.clone(),
            vault: None,
            secret_provider: cfg.secret_provider.clone(),
            profile_secret_env: Arc::new(
                cfg.deploy_profile
                    .as_deref()
                    .map(crate::secrets::manifest::profile_secret_env)
                    .unwrap_or_default(),
            ),
            webhook_keys: None,
            contracts,
            images_refresh: Arc::new(tokio::sync::Notify::new()),
            policy,
            calls_github: cfg.calls_github_token,
            github_client_id: cfg
                .github_client_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            call_tasks: Default::default(),
            call_backends: Arc::new(crate::calls::ExternalBackends::following(cfg)),
            #[cfg(test)]
            calls_tekton: cfg.calls_tekton_clusters(),
            #[cfg(test)]
            github_logins: cfg.github_logins(),
            forge_signed_in: cfg.forge_signed_in.clone(),
            gitlab_hosts: Arc::new(cfg.gitlab_hosts()),
            calls_gitlab: cfg.calls_gitlab_token,
            #[cfg(test)]
            gitlab_token_files: Arc::new(cfg.gitlab_token_files()),
            gitlab_client_ids: Arc::new(cfg.gitlab_client_ids().unwrap_or_default()),
        }
    }

    /// Attach the key webhook secrets are sealed under.
    pub fn with_webhook_keys(
        mut self,
        webhook_keys: Option<Arc<crate::launches::webhooks::keys::WebhookKeys>>,
    ) -> Self {
        self.webhook_keys = webhook_keys;
        self
    }

    /// The deploy profile, read once.
    pub(crate) async fn profile(
        &self,
    ) -> anyhow::Result<Option<Arc<crucible::deploy::DeployProfile>>> {
        self.profile_cache.get(self.deploy_profile.as_deref()).await
    }

    /// Attach the OpenShift OAuth link flow, built by the binary because reading its secrets can
    /// fail.
    pub fn with_cluster_links(
        mut self,
        links: Option<Arc<crate::identity::cluster_link::ClusterLinks>>,
    ) -> Self {
        self.cluster_links = links;
        self.identities =
            self.agent_tools || self.cluster_links.is_some() || self.people_issuer.is_some();
        self
    }

    /// Attach the issuer the consent page's decision mints codes from.
    pub fn with_people_issuer(mut self, issuer: Option<Arc<crate::agent_auth::AgentAuth>>) -> Self {
        self.people_issuer = issuer.filter(|i| i.people.is_some());
        self.identities =
            self.agent_tools || self.cluster_links.is_some() || self.people_issuer.is_some();
        self
    }

    /// Attach the hub's Vault client. Built by the binary (the client reads its own environment
    /// and can fail), so assembling the state itself stays infallible.
    pub fn with_vault(mut self, vault: Option<Arc<crate::secrets::vault::VaultClient>>) -> Self {
        self.vault = vault;
        self
    }

    /// Append an audit event to the controller event log. A failed append is logged and swallowed,
    /// never surfaced as a 500: the action already happened, the audit trail is best-effort.
    /// `context` names the action for the warn line (e.g. "add_repo").
    pub(crate) async fn audit(&self, event: crate::event_log::Event<'_>, context: &str) {
        if let Err(e) = self.db.events().append(&event).await {
            tracing::warn!(
                error = format!("{e:#}"),
                "{context}: audit event append failed"
            );
        }
    }

    /// Append an audit event whose durability is part of the API contract.
    pub(crate) async fn audit_required(
        &self,
        event: crate::event_log::Event<'_>,
    ) -> anyhow::Result<()> {
        self.db.events().append(&event).await
    }
}

#[cfg(test)]
impl ApiState {
    /// Baseline router state for tests: guards off, stores absent, loopback defaults. Override the
    /// few fields a test cares about with `..ApiState::test(db)` struct-update syntax.
    pub(crate) fn test(db: Db) -> Self {
        let schedules = crate::launches::schedules::ScheduleStore::new(db.clone());
        #[cfg(feature = "autoresearch")]
        let autopilot =
            crate::daemon::autopilot_flag::AutopilotFlag::seeded(db.pool().clone(), true);
        let clusters = Arc::new(crate::runs::clusters::ClusterClients::new(None));
        let queue = WorkQueue::new();
        let overrides = Arc::new(crate::daemon::overrides::OverrideStore::new(
            db.pool().clone(),
        ));
        Self {
            db,
            schedules,
            sink: QueueOverrideSink::new(overrides, queue.clone()),
            queue,
            caps: None,
            roles: crate::identity::auth::Roles::new(vec![], vec![], vec![]),
            #[cfg(feature = "autoresearch")]
            autopilot: Some(autopilot),
            #[cfg(feature = "autoresearch")]
            autoresearch: true,
            pod_namespace: "autoresearch".to_string(),
            cluster_stats: Arc::new(crate::runs::cluster_stats::ClusterStats::new(
                clusters.clone(),
            )),
            reviewer: Arc::new(crate::identity::kube_links::KubeReviewer(clusters.clone())),
            cluster_links: None,
            people_issuer: None,
            deploy_profile: None,
            profile_cache: crate::config::ProfileCache::default(),
            agent_tools: false,
            agent_tokens: None,
            identities: false,
            clusters,
            control_port: 7777,
            rex_port: 7297,
            config: None,
            #[cfg(feature = "autoresearch")]
            repo_whitelist: Arc::new(RepoWhitelist::default()),
            scratch_dir: std::path::PathBuf::new(),
            reconcile_now: Arc::new(tokio::sync::Notify::new()),
            jira: None,
            emission: None,
            broker_contracts: Default::default(),
            playbook_caps: Default::default(),
            dispatch: crate::playbooks::dispatch::DispatchCapability::new(
                crate::config::PlaybookExecutor::Pod,
                true,
            ),
            pack_pr_app: None,
            public_url: None,
            hooks_public_url: None,
            vault: None,
            secret_provider: None,
            profile_secret_env: Arc::new(Vec::new()),
            webhook_keys: None,
            contracts: crate::runs::contract::permissive(),
            images_refresh: Arc::new(tokio::sync::Notify::new()),
            default_cluster: crate::runs::clusters::HUB_CLUSTER.to_string(),
            cluster_policy: Arc::new(Default::default()),
            policy: crate::authz::policy::ActivePolicy::default_set()
                .expect("the shipped default policy set loads"),
            calls_github: None,
            github_client_id: None,
            call_tasks: Default::default(),
            call_backends: Arc::new(crate::calls::ExternalBackends::empty()),
            calls_tekton: Ok(Default::default()),
            github_logins: Default::default(),
            forge_signed_in: Default::default(),
            gitlab_hosts: Arc::new(Vec::new()),
            calls_gitlab: None,
            gitlab_token_files: Arc::new(Ok(Default::default())),
            gitlab_client_ids: Arc::new(Default::default()),
        }
    }
}

impl axum::extract::FromRef<ApiState> for crate::identity::auth::Roles {
    fn from_ref(state: &ApiState) -> Self {
        state.roles.clone()
    }
}

/// The one error a handler answers with. Every variant is a status; the body is the same
/// `{"error": …}` the routes have always sent, the field list for a refused form, the rule for a
/// policy denial, and a fixed message for a failure nobody planned for.
#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    NotFound(String),
    Forbidden(String),
    Conflict(String),
    Unprocessable(String),
    /// A 422 naming the form inputs that were refused and why.
    Invalid {
        error: String,
        fields: Vec<crate::playbooks::registry::FieldError>,
    },
    Unavailable(String),
    BadGateway(String),
    /// A policy denial (RFC-0003): who was refused, the action, and the decision that refused it.
    Denied {
        who: String,
        action: crate::authz::action::Action,
        decision: crate::authz::decision::Decision,
    },
    /// Something unplanned went wrong: a 500 that logs the error chain under the request's id and
    /// answers with it, naming none of the chain.
    Internal(anyhow::Error),
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    /// A 422 with the schema-refusal headline and the refused fields.
    pub(crate) fn invalid_fields(fields: Vec<crate::playbooks::registry::FieldError>) -> Self {
        ApiError::Invalid {
            error: "the supplied parameters do not satisfy the playbook's schema".to_string(),
            fields,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ApiError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::Unprocessable(m) => (StatusCode::UNPROCESSABLE_ENTITY, m),
            ApiError::Invalid { error, fields } => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(ValidationErrorBody { error, fields }),
                )
                    .into_response();
            }
            ApiError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            ApiError::BadGateway(m) => (StatusCode::BAD_GATEWAY, m),
            ApiError::Denied {
                who,
                action,
                decision,
            } => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(crate::authz::decision::DenialBody {
                        error: format!("{who} may not {action} ({})", decision.reason()),
                        rule: decision.reason(),
                    }),
                )
                    .into_response();
            }
            ApiError::Internal(e) => {
                let request_id =
                    current_request_id().unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
                tracing::error!(
                    request_id = %request_id,
                    error = format!("{e:#}"),
                    "request failed"
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("internal error (request id {request_id}; see the controller log)"),
                )
            }
        };
        (status, Json(ErrorBody::new(message))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        ApiError::Internal(err)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        ApiError::Internal(err.into())
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        ApiError::Internal(err.into())
    }
}

impl From<tower_sessions::session::Error> for ApiError {
    fn from(err: tower_sessions::session::Error) -> Self {
        ApiError::Internal(err.into())
    }
}

impl From<crate::runs::dispatch_target::TargetRefusal> for ApiError {
    fn from(refusal: crate::runs::dispatch_target::TargetRefusal) -> Self {
        use crate::runs::dispatch_target::TargetRefusal;
        let message = refusal.to_string();
        match refusal {
            TargetRefusal::Unknown { .. } => ApiError::NotFound(message),
            TargetRefusal::Incompatible { .. }
            | TargetRefusal::NoneEligible { .. }
            | TargetRefusal::Pinned { .. }
            | TargetRefusal::PinnedUnknown { .. } => ApiError::Unprocessable(message),
            TargetRefusal::NotAuthorized { .. } | TargetRefusal::Anonymous => {
                ApiError::Forbidden(message)
            }
        }
    }
}

/// The field-level rejection body: which form inputs the pack's schema refused, and why.
#[derive(Debug, Serialize, ToSchema)]
pub struct ValidationErrorBody {
    pub error: String,
    pub fields: Vec<crate::playbooks::registry::FieldError>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ErrorBody {
    pub(crate) error: String,
}

impl ErrorBody {
    pub(crate) fn new(error: impl Into<String>) -> Self {
        ErrorBody {
            error: error.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use tracing_subscriber::layer::SubscriberExt as _;

    use crate::api::state::ApiError;

    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_internal_error_answers_its_request_id_and_logs_its_chain() {
        let log = Log::default();
        let writer = log.clone();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry().with(
                tracing_subscriber::fmt::layer()
                    .with_writer(move || writer.clone())
                    .with_ansi(false),
            ),
        );
        let _makes_interest_per_dispatcher = tracing::Dispatch::new(tracing_subscriber::registry());

        let cause = anyhow::Error::new(std::io::Error::other("connection reset by peer"))
            .context("listing the api keys");
        let response = tracing::dispatcher::with_default(&dispatch, || {
            ApiError::Internal(cause).into_response()
        });

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = body["error"].as_str().unwrap();
        let request_id = message
            .strip_prefix("internal error (request id ")
            .and_then(|rest| rest.strip_suffix("; see the controller log)"))
            .unwrap();
        assert!(!request_id.is_empty());

        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("ERROR"), "{logged}");
        assert!(logged.contains("request failed"), "{logged}");
        assert!(logged.contains(request_id), "{logged}");
        assert!(
            logged.contains("listing the api keys: connection reset by peer"),
            "{logged}"
        );
    }

    #[tokio::test]
    async fn an_internal_error_uses_the_request_scoped_id() {
        let response = crate::api::state::with_request_id("req-scoped".to_string(), async {
            ApiError::Internal(anyhow::Error::new(std::io::Error::other("boom"))).into_response()
        })
        .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("req-scoped"), "{message}");
    }
}
