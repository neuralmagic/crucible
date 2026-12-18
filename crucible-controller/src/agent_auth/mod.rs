//! The controller as OAuth authorization server for sandboxed agents: RFC 6749 client
//! credentials authenticated by an RFC 7523 JWT-SVID assertion, exactly what OpenShell's provider
//! `token_grant` sends (no `client_id`; the SVID's `sub` identifies the sandbox).
//!
//! ```text
//!  run pod ──POST /api/sandbox-bindings/runs/{run} (the run's pod token)──▶ run_sandboxes
//!  supervisor ──POST /oauth/token, client_assertion=<JWT-SVID>──▶ verify SVID (its cluster's
//!                                                                   SPIRE, via the API server)
//!                                                                   resolve sandbox → live run
//!                                                                   on that same cluster
//!                                                    ◀── ES256 token: sub=launcher, act.sub=SVID
//!  MCP server ──GET /.well-known/jwks.json──▶ verifies the token
//! ```
//!
//! These routes sit outside the human auth stack: the token endpoint authenticates with the SVID
//! alone, and the JWKS and metadata documents are public.

pub mod bindings;
pub mod cluster_spire;
pub mod directory;
pub mod discovery;
pub mod issuer;
pub mod people;
pub mod placement;
pub mod sandbox;
pub mod spire;
#[cfg(test)]
pub(crate) mod testing;

use crate::agent_auth::issuer::{Actor, AgentGrant, AgentIssuer, AssertionError, GrantError};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::FormRejection;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use crucible_contract::task_servers::{
    ACCESS_TOKEN_TYPE, JWT_TOKEN_TYPE, POD_TOKEN_TYPE, TOKEN_EXCHANGE_GRANT,
};
use serde::Deserialize;
use sqlx::PgPool;
use std::sync::Arc;

pub struct AgentAuth {
    pub issuer: AgentIssuer,
    pub pool: PgPool,
    /// The deploy profile naming the sandbox namespace and, in `[kueue]`, a run's default
    /// namespace, read once at startup.
    pub profile: Arc<crucible::deploy::DeployProfile>,
    pub directory: Arc<dyn directory::SandboxDirectory>,
    pub substrate_actors: Option<Arc<dyn bindings::SubstrateActorDirectory>>,
    /// The authorization code grant for people, when the deploy profile serves people somewhere.
    pub people: Option<people::People>,
}

impl AgentAuth {
    /// The issuer `CONTROLLER_AGENT_*` configures, `None` when `CONTROLLER_AGENT_ISSUER` is unset.
    /// `people` builds the people grant from its configuration, over the controller's tables.
    pub async fn from_env(
        pool: PgPool,
        cfg: &crate::config::ControllerCfg,
        clusters: Arc<crate::runs::clusters::ClusterClients>,
        people: impl FnOnce(
            people::PeopleConfig,
            PgPool,
            &crucible::deploy::DeployProfile,
        ) -> anyhow::Result<people::People>,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        use anyhow::Context;
        let Some(issuer_cfg) = issuer::AgentIssuerConfig::from_env()? else {
            if crate::aws_identity::configured()
                && let Some(profile) = cfg.profile().await?
            {
                placement::check_key_exposure(
                    placement::controller_namespace().as_deref(),
                    &profile,
                )?;
            }
            return Ok(None);
        };
        let profile = cfg
            .profile()
            .await
            .context("reading the deploy profile for the agent issuer")?
            .ok_or(placement::PlacementError::NoProfile)?;
        let servers = profile
            .agent_servers()
            .context("reading the deploy profile's agent servers")?;
        let issuer_cfg = issuer_cfg.serving(&servers);
        // Agent tokens need each run's gateway isolated in a sandbox namespace and a server to
        // mint for; each such server's clusters then have their SPIRE discovered.
        let agents = !servers.is_empty() && placement::sandbox_namespace(Some(&profile)).is_ok();
        let namespace = placement::controller_namespace();
        match agents || !issuer_cfg.spire.is_empty() {
            true => placement::check_key_placement(namespace.as_deref(), &profile)?,
            false => placement::check_key_exposure(namespace.as_deref(), &profile)?,
        }
        placement::check_spire_exposure(&issuer_cfg.spire, &profile)?;
        let make_people = people;
        let people = match people::PeopleConfig::from_env(&profile)? {
            None => None,
            Some(config) => {
                tracing::info!(
                    audiences = ?config.audiences.iter().map(|a| (a.resource.as_str(), a.cluster.as_str())).collect::<Vec<_>>(),
                    clients = ?config.clients.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                    cimd_hosts = ?config.cimd.as_ref().map(|c| c.hosts.as_slice()),
                    dynamic_registration = config.dcr.is_some(),
                    access_ttl_secs = config.access_ttl_secs,
                    "issuing access tokens to people"
                );
                let people = make_people(config, pool.clone(), &profile)
                    .context("building the people grant")?;
                people::grants::spawn_sweep(people.grants.clone(), people.clients.dynamic());
                Some(people)
            }
        };
        let tasks = servers
            .iter()
            .any(|s| matches!(s.hosting, crucible::deploy::servers::Hosting::Remote));
        let has_substrate = !issuer_cfg.substrate_issuers.is_empty();
        if !agents && !tasks && !has_substrate && issuer_cfg.spire.is_empty() && people.is_none() {
            return Err(issuer::ConfigError::NoRecipients.into());
        }
        let mut discovering: Vec<String> = servers
            .iter()
            .flat_map(|s| s.clusters.iter().cloned())
            .filter(|c| !issuer_cfg.spire.iter().any(|s| &s.cluster == c))
            .collect();
        discovering.sort();
        discovering.dedup();
        if agents {
            cfg.spire.enable(discovering.iter().cloned());
            if !discovering.is_empty() {
                discovery::spawn(cfg.spire.clone(), clusters.clone(), profile.clone());
            }
        }
        tracing::info!(
            issuer = issuer_cfg.issuer.as_str(),
            kid = issuer_cfg.signing_key.kid(),
            spire = ?issuer_cfg.spire.iter().map(|s| (s.cluster.as_str(), s.svid_issuer.as_str())).collect::<Vec<_>>(),
            discovering = ?discovering,
            audiences = ?issuer_cfg.audiences.iter().map(|a| (a.resource.as_str(), a.cluster.as_str())).collect::<Vec<_>>(),
            "issuing agent access tokens"
        );
        let proxy_keys = |clusters: Arc<crate::runs::clusters::ClusterClients>| {
            move |entry: &cluster_spire::ClusterSpire| {
                crucible_mcp_auth::jwks::Jwks::from_source(Arc::new(spire::ProxyKeys::new(
                    clusters.clone(),
                    entry,
                )))
            }
        };
        let issuer = AgentIssuer::new(issuer_cfg, proxy_keys(clusters.clone()))
            .discovering(cfg.spire.clone(), proxy_keys(clusters.clone()));
        let substrate_actors: Option<Arc<dyn bindings::SubstrateActorDirectory>> =
            match crate::runs::runtime::AteApiGrpcRuntime::from_env().await {
                Ok((rt, _, _)) => Some(Arc::new(bindings::AteApiDirectory(rt.client().clone()))),
                Err(_) => None,
            };
        Ok(Some(Arc::new(Self {
            issuer,
            pool,
            profile,
            directory: Arc::new(directory::KubeDirectory(clusters)),
            substrate_actors,
            people,
        })))
    }
}

impl AgentAuth {
    /// What the sandbox bind route needs from the issuer's configuration.
    pub(crate) fn bind_state(&self, db: crate::Db) -> bindings::BindState {
        bindings::BindState {
            db,
            directory: self.directory.clone(),
            substrate_actors: self.substrate_actors.clone(),
            sandbox_namespace: placement::sandbox_namespace(Some(&self.profile))
                .map(ToString::to_string)
                .map_err(|e| e.to_string()),
        }
    }
}

pub fn router(state: Arc<AgentAuth>) -> axum::Router {
    axum::Router::new()
        .route(issuer::TOKEN_PATH, axum::routing::post(token))
        .route(issuer::JWKS_PATH, axum::routing::get(jwks))
        .route(issuer::METADATA_PATH, axum::routing::get(metadata))
        .route(
            issuer::REGISTER_PATH,
            axum::routing::post(people::dynamic::register),
        )
        .with_state(state)
}

/// The token request, field for field what OpenShell's `token_grant` posts. Anything else
/// (`client_id`, `client_secret`, `resource`) is refused rather than ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenRequest {
    grant_type: String,
    client_assertion_type: String,
    client_assertion: String,
    audience: Option<String>,
    scope: Option<String>,
}

/// A run's request for a token one of its command or evaluate tasks presents: RFC 8693 token
/// exchange with the run's pod token as the subject token.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskTokenRequest {
    #[serde(rename = "grant_type")]
    _grant_type: String,
    subject_token: String,
    subject_token_type: String,
    /// The loop pod's JWT-SVID, on a cluster that gives loop pods one.
    actor_token: Option<String>,
    actor_token_type: Option<String>,
    audience: Option<String>,
    scope: Option<String>,
    task: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubstrateTokenRequest {
    #[serde(rename = "grant_type")]
    _grant_type: String,
    subject_token: String,
    subject_token_type: String,
    audience: Option<String>,
    resource: Option<String>,
    scope: Option<String>,
    requested_token_type: Option<String>,
}

/// RFC 6749 §5.2 and RFC 8707 §2 token endpoint errors. The detail each carries is logged, never
/// returned: a caller holding a stolen or forged assertion learns only the error code.
#[derive(Debug)]
enum OAuthError {
    InvalidRequest(String),
    InvalidClient(String),
    InvalidGrant(String),
    UnauthorizedClient(String),
    UnsupportedGrantType(String),
    InvalidScope(String),
    InvalidTarget(String),
    Server(String),
}

impl OAuthError {
    fn detail(&self) -> &str {
        match self {
            Self::InvalidRequest(d)
            | Self::InvalidClient(d)
            | Self::InvalidGrant(d)
            | Self::UnauthorizedClient(d)
            | Self::UnsupportedGrantType(d)
            | Self::InvalidScope(d)
            | Self::InvalidTarget(d)
            | Self::Server(d) => d,
        }
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let (status, code, description) = match self {
            Self::InvalidRequest(_) => (
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "the token request is malformed",
            ),
            Self::InvalidClient(_) => (
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "the client assertion was not accepted",
            ),
            Self::InvalidGrant(_) => (
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "no token can be issued for this caller",
            ),
            Self::UnauthorizedClient(_) => (
                StatusCode::BAD_REQUEST,
                "unauthorized_client",
                "this deployment issues no agent tokens",
            ),
            Self::UnsupportedGrantType(_) => (
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                "this grant type is not supported",
            ),
            Self::InvalidScope(_) => (
                StatusCode::BAD_REQUEST,
                "invalid_scope",
                "a requested scope is not available",
            ),
            Self::InvalidTarget(_) => (
                StatusCode::BAD_REQUEST,
                "invalid_target",
                "the requested audience is not available",
            ),
            Self::Server(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "the token could not be issued",
            ),
        };
        oauth_error(status, code, description)
    }
}

/// An RFC 6749 §5.2 error body, never cached.
pub(crate) fn oauth_error(status: StatusCode, code: &str, description: &str) -> Response {
    no_store(
        (
            status,
            Json(serde_json::json!({"error": code, "error_description": description})),
        )
            .into_response(),
    )
}

impl From<GrantError> for OAuthError {
    fn from(e: GrantError) -> Self {
        match e {
            GrantError::NoAudience { .. }
            | GrantError::Audience { .. }
            | GrantError::NotForTasks { .. }
            | GrantError::NotDeclared { .. } => Self::InvalidTarget(e.to_string()),
            GrantError::Scope { .. } => Self::InvalidScope(e.to_string()),
            GrantError::NoLauncher { .. }
            | GrantError::WrongCluster { .. }
            | GrantError::NotTheRunsPod { .. } => Self::InvalidGrant(e.to_string()),
        }
    }
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn token(
    State(state): State<Arc<AgentAuth>>,
    headers: axum::http::HeaderMap,
    form: Result<axum::Form<Vec<(String, String)>>, FormRejection>,
) -> Response {
    let fields = match form
        .map_err(|e| e.body_text())
        .and_then(|axum::Form(pairs)| people::single_valued(pairs))
    {
        Ok(fields) => fields,
        Err(why) => {
            tracing::info!(reason = why, "token request refused");
            return OAuthError::InvalidRequest(why).into_response();
        }
    };
    let grant_type = fields.get("grant_type").and_then(serde_json::Value::as_str);
    let people_grant = match (grant_type, state.people.as_ref()) {
        (Some("authorization_code"), Some(p)) => Some((p, true)),
        (Some("refresh_token"), Some(p)) => Some((p, false)),
        _ => None,
    };
    if let Some((people, code)) = people_grant {
        let now = crate::clock::unix_secs();
        let result = match code {
            true => people::redeem_code(&state, people, fields, now).await,
            false => people::redeem_refresh(&state, people, fields, now).await,
        };
        return match result {
            Ok(response) => response,
            Err(error) => {
                tracing::info!(reason = error.detail(), "person token refused");
                error.into_response()
            }
        };
    }
    if grant_type == Some(TOKEN_EXCHANGE_GRANT) {
        let subject_type = fields
            .get("subject_token_type")
            .and_then(serde_json::Value::as_str);
        if subject_type == Some(JWT_TOKEN_TYPE) {
            return match issue_substrate_actor(&state, fields).await {
                Ok(response) => response,
                Err(error) => {
                    tracing::info!(reason = error.detail(), "substrate actor token refused");
                    error.into_response()
                }
            };
        }
        return match issue_task(&state, fields).await {
            Ok(response) => response,
            Err(error) => {
                tracing::info!(reason = error.detail(), "task token refused");
                error.into_response()
            }
        };
    }
    match issue(&state, fields).await {
        Ok(response) => response,
        Err(error) => {
            let user_agent = headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            tracing::info!(reason = error.detail(), user_agent, "agent token refused");
            error.into_response()
        }
    }
}

async fn issue(
    state: &AgentAuth,
    fields: serde_json::Map<String, serde_json::Value>,
) -> Result<Response, OAuthError> {
    let req: TokenRequest = serde_json::from_value(serde_json::Value::Object(fields))
        .map_err(|e| OAuthError::InvalidRequest(e.to_string()))?;
    if !state.issuer.serves_agents() {
        return Err(OAuthError::UnsupportedGrantType(format!(
            "grant_type {:?}: this controller issues tokens to people only",
            req.grant_type
        )));
    }
    let profile = &state.profile;
    placement::sandbox_namespace(Some(profile))
        .map_err(|e| OAuthError::UnauthorizedClient(e.to_string()))?;
    if req.grant_type != "client_credentials" {
        return Err(OAuthError::UnsupportedGrantType(format!(
            "grant_type {:?} is not client_credentials",
            req.grant_type
        )));
    }
    if req.client_assertion_type != issuer::JWT_BEARER {
        return Err(OAuthError::InvalidClient(format!(
            "client_assertion_type {:?} is not {}",
            req.client_assertion_type,
            issuer::JWT_BEARER
        )));
    }
    let sandbox = state
        .issuer
        .sandbox(&req.client_assertion)
        .await
        .map_err(|e| match e {
            AssertionError::Token(crucible_mcp_auth::verify::TokenError::Key(
                crucible_mcp_auth::jwks::JwksError::Fetch { .. },
            )) => OAuthError::Server(format!("SPIRE keys unavailable: {e}")),
            e => OAuthError::InvalidClient(e.to_string()),
        })?;
    let run = bindings::resolve(&state.pool, &sandbox.id)
        .await
        .map_err(|e| match e {
            bindings::ResolveError::Db(_) => OAuthError::Server(format!("{e:#}")),
            e => OAuthError::InvalidGrant(e.to_string()),
        })?;
    if run.cluster != sandbox.cluster {
        return Err(GrantError::WrongCluster {
            sandbox: sandbox.id.to_string(),
            spire: sandbox.cluster.clone(),
            run: run.cluster.clone(),
        }
        .into());
    }
    let expected = issuer::GatewayId::of_run_pod(&run.pod_name);
    if sandbox.gateway != expected {
        return Err(OAuthError::InvalidGrant(format!(
            "sandbox {} was created by gateway {}, not {expected}, the gateway of run pod {}",
            sandbox.id, sandbox.gateway, run.pod_name
        )));
    }
    let audience = state
        .issuer
        .audience(req.audience.as_deref(), &run.cluster)?;
    let launcher = issuer::launcher(&run)?;
    let scopes = issuer::granted_scopes(req.scope.as_deref(), audience)?;
    let kube = issuer::RunIdentity::of(&run.pod_name, run.owner.as_deref());
    let pull_secrets = run_pull_secrets(&state.pool, &run.pod_name, audience).await?;
    let grant = AgentGrant {
        actor: Actor::Sandbox(sandbox.clone()),
        launcher,
        kube,
        run,
        audience: audience.resource.clone(),
        scopes,
        namespaces: audience.namespaces.clone(),
        pull_secrets,
    };
    let minted = state
        .issuer
        .mint(&grant, crate::clock::unix_secs())
        .map_err(|e| OAuthError::Server(e.to_string()))?;
    tracing::info!(
        sandbox = %sandbox.id,
        spiffe_id = sandbox.spiffe_id,
        tenant = sandbox.tenant.as_deref(),
        run_id = grant.run.run_id,
        sub = grant.launcher,
        kube_user = grant.kube.user,
        aud = grant.audience,
        scope = minted.scope,
        "agent token issued"
    );
    Ok(no_store(
        Json(serde_json::json!({
            "access_token": minted.access_token,
            "token_type": "Bearer",
            "expires_in": minted.expires_in,
            "scope": minted.scope,
        }))
        .into_response(),
    ))
}

async fn issue_task(
    state: &AgentAuth,
    fields: serde_json::Map<String, serde_json::Value>,
) -> Result<Response, OAuthError> {
    let req: TaskTokenRequest = serde_json::from_value(serde_json::Value::Object(fields))
        .map_err(|e| OAuthError::InvalidRequest(e.to_string()))?;
    if req.subject_token_type != POD_TOKEN_TYPE {
        return Err(OAuthError::InvalidRequest(format!(
            "subject_token_type {:?} is not {POD_TOKEN_TYPE}",
            req.subject_token_type
        )));
    }
    if !crucible_contract::task_servers::is_task_name(&req.task) {
        return Err(OAuthError::InvalidRequest(format!(
            "task {:?} is not a task name",
            req.task
        )));
    }
    if !crate::runs::pod_token::looks_like_token(&req.subject_token) {
        return Err(OAuthError::InvalidGrant(
            "the subject token is not a pod token".into(),
        ));
    }
    let run_id = crate::runs::pod_token::verify(&state.pool, &req.subject_token)
        .await
        .map_err(|e| OAuthError::InvalidGrant(e.to_string()))?
        .run_id;
    let run = bindings::running(&state.pool, &run_id)
        .await
        .map_err(|e| match e {
            bindings::ResolveError::Db(_) => OAuthError::Server(format!("{e:#}")),
            e => OAuthError::InvalidGrant(e.to_string()),
        })?;
    let svid = match (
        state.profile.cluster.loop_svid_for(Some(&run.cluster)),
        req.actor_token.as_deref(),
    ) {
        (true, Some(assertion)) => {
            if req.actor_token_type.as_deref() != Some(JWT_TOKEN_TYPE) {
                return Err(OAuthError::InvalidRequest(format!(
                    "actor_token_type {:?} is not {JWT_TOKEN_TYPE}",
                    req.actor_token_type
                )));
            }
            let svid = state.issuer.run_pod(assertion).await.map_err(|e| match e {
                AssertionError::Token(crucible_mcp_auth::verify::TokenError::Key(
                    crucible_mcp_auth::jwks::JwksError::Fetch { .. },
                )) => OAuthError::Server(format!("SPIRE keys unavailable: {e}")),
                e => OAuthError::InvalidGrant(e.to_string()),
            })?;
            if svid.pod != run.pod_name || svid.cluster != run.cluster {
                return Err(GrantError::NotTheRunsPod {
                    svid_pod: svid.pod,
                    svid_cluster: svid.cluster,
                    pod: run.pod_name.clone(),
                    cluster: run.cluster.clone(),
                }
                .into());
            }
            Some(svid.spiffe_id)
        }
        (true, None) => {
            return Err(OAuthError::InvalidGrant(
                "this deployment's loop pods carry an SVID; a task token needs it as actor_token"
                    .into(),
            ));
        }
        (false, Some(_)) => {
            return Err(OAuthError::InvalidRequest(
                "actor_token given, but cluster.loop_svid is off: no SVID is checked here".into(),
            ));
        }
        (false, None) => None,
    };
    let audience = state
        .issuer
        .audience(req.audience.as_deref(), &run.cluster)?;
    if !audience.remote {
        return Err(GrantError::NotForTasks {
            audience: audience.resource.clone(),
        }
        .into());
    }
    if !declares_task_server(&state.pool, &run.run_id, &audience.server).await? {
        return Err(GrantError::NotDeclared {
            run_id: run.run_id.clone(),
            server: audience.server.clone(),
        }
        .into());
    }
    let launcher = issuer::launcher(&run)?;
    let scopes = issuer::granted_scopes(req.scope.as_deref(), audience)?;
    let kube = issuer::RunIdentity::of(&run.pod_name, run.owner.as_deref());
    let pull_secrets = run_pull_secrets(&state.pool, &run.pod_name, audience).await?;
    let grant = AgentGrant {
        actor: Actor::Task(req.task),
        launcher,
        kube,
        run,
        audience: audience.resource.clone(),
        scopes,
        namespaces: audience.namespaces.clone(),
        pull_secrets,
    };
    let minted = state
        .issuer
        .mint(&grant, crate::clock::unix_secs())
        .map_err(|e| OAuthError::Server(e.to_string()))?;
    tracing::info!(
        actor = ?grant.actor,
        svid = svid.as_deref(),
        run_id = grant.run.run_id,
        sub = grant.launcher,
        kube_user = grant.kube.user,
        aud = grant.audience,
        scope = minted.scope,
        "task token issued"
    );
    Ok(no_store(
        Json(serde_json::json!({
            "access_token": minted.access_token,
            "issued_token_type": ACCESS_TOKEN_TYPE,
            "token_type": "Bearer",
            "expires_in": minted.expires_in,
            "scope": minted.scope,
        }))
        .into_response(),
    ))
}

async fn issue_substrate_actor(
    state: &AgentAuth,
    fields: serde_json::Map<String, serde_json::Value>,
) -> Result<Response, OAuthError> {
    let req: SubstrateTokenRequest = serde_json::from_value(serde_json::Value::Object(fields))
        .map_err(|e| OAuthError::InvalidRequest(e.to_string()))?;
    if !state.issuer.serves_substrate() {
        return Err(OAuthError::UnsupportedGrantType(
            "substrate actor token exchange is not configured on this controller".to_owned(),
        ));
    }
    if req.subject_token_type != JWT_TOKEN_TYPE {
        return Err(OAuthError::InvalidRequest(format!(
            "subject_token_type {:?} is not {JWT_TOKEN_TYPE}",
            req.subject_token_type
        )));
    }
    if let Some(requested) = req.requested_token_type.as_deref()
        && requested != ACCESS_TOKEN_TYPE
    {
        return Err(OAuthError::InvalidRequest(format!(
            "requested_token_type {requested:?} is not {ACCESS_TOKEN_TYPE}"
        )));
    }
    let actor = state
        .issuer
        .substrate_actor(&req.subject_token)
        .await
        .map_err(|e| match e {
            AssertionError::Token(crucible_mcp_auth::verify::TokenError::Key(
                crucible_mcp_auth::jwks::JwksError::Fetch { .. },
            )) => OAuthError::Server(format!("substrate OIDC keys unavailable: {e}")),
            e => OAuthError::InvalidClient(e.to_string()),
        })?;
    let run = bindings::resolve(&state.pool, &actor.id)
        .await
        .map_err(|e| match e {
            bindings::ResolveError::Db(_) => OAuthError::Server(format!("{e:#}")),
            e => OAuthError::InvalidGrant(e.to_string()),
        })?;
    if run.cluster != actor.cluster {
        return Err(GrantError::WrongCluster {
            sandbox: actor.id.to_string(),
            spire: actor.cluster.clone(),
            run: run.cluster.clone(),
        }
        .into());
    }
    let requested_target = req.audience.as_deref().or(req.resource.as_deref());
    let audience = state.issuer.audience(requested_target, &run.cluster)?;
    let launcher = issuer::launcher(&run)?;
    let scopes = issuer::granted_scopes(req.scope.as_deref(), audience)?;
    let kube = issuer::RunIdentity::of(&run.pod_name, run.owner.as_deref());
    let pull_secrets = run_pull_secrets(&state.pool, &run.pod_name, audience).await?;
    let grant = AgentGrant {
        actor: Actor::SubstrateActor(actor.clone()),
        launcher,
        kube,
        run,
        audience: audience.resource.clone(),
        scopes,
        namespaces: audience.namespaces.clone(),
        pull_secrets,
    };
    let minted = state
        .issuer
        .mint(&grant, crate::clock::unix_secs())
        .map_err(|e| OAuthError::Server(e.to_string()))?;
    tracing::info!(
        atespace = actor.atespace,
        actor = actor.actor,
        run_id = grant.run.run_id,
        sub = grant.launcher,
        kube_user = grant.kube.user,
        aud = grant.audience,
        scope = minted.scope,
        "substrate actor token issued"
    );
    Ok(no_store(
        Json(serde_json::json!({
            "access_token": minted.access_token,
            "issued_token_type": ACCESS_TOKEN_TYPE,
            "token_type": "Bearer",
            "expires_in": minted.expires_in,
            "scope": minted.scope,
        }))
        .into_response(),
    ))
}

/// The `pull_secrets` claim of a token for `audience`, for the run on `pod_name`.
async fn run_pull_secrets(
    pool: &PgPool,
    pod_name: &str,
    audience: &issuer::Audience,
) -> Result<Vec<String>, OAuthError> {
    let Some(namespace) = audience.pull_secret_namespace.as_deref() else {
        return Ok(Vec::new());
    };
    crate::runs::workpod::registries::claim(pool, pod_name, namespace)
        .await
        .map_err(|e| OAuthError::Server(format!("{e:#}")))
}

/// Whether the pack run `run_id` executes discloses that its tasks reach `server`: the manifest
/// named it in `[workflow].servers`. A run with no recorded disclosure declares nothing.
async fn declares_task_server(
    pool: &PgPool,
    run_id: &str,
    server: &str,
) -> Result<bool, OAuthError> {
    let failed = |e: String| OAuthError::Server(format!("reading run {run_id}'s disclosure: {e}"));
    let issue: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT issue FROM runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| failed(e.to_string()))?
            .flatten();
    let Some(issue) = issue else {
        return Ok(false);
    };
    let exposure = crate::launches::store::exposure_for_issue(pool, &issue)
        .await
        .map_err(|e| failed(format!("{e:#}")))?
        .map_err(|e| failed(e.to_string()))?;
    Ok(exposure.is_some_and(|e| {
        e.capabilities
            .iter()
            .any(|capability| capability.grants_task_server(server))
    }))
}

async fn jwks(State(state): State<Arc<AgentAuth>>) -> Response {
    Json(state.issuer.jwks()).into_response()
}

async fn metadata(State(state): State<Arc<AgentAuth>>) -> Response {
    let people = state.people.as_ref().map(|p| issuer::PeopleMetadata {
        scopes: p.config.scopes(),
        client_id_metadata_documents: p.clients.metadata_documents(),
        registration: p.clients.dynamic().is_some(),
    });
    Json(state.issuer.metadata(people.as_ref())).into_response()
}

#[cfg(test)]
mod tests {
    use crate::agent_auth::testing::{
        self, EcKey, ISSUER, KUEUE, POD, PREFIX, PROFILE, Spire, now, running_run, serve_jwks,
        set_pod_state,
    };
    use crate::agent_auth::*;
    use crate::runs::workpod::WorkPodState;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    struct Harness {
        spire: Spire,
        app: axum::Router,
        state: Arc<AgentAuth>,
    }

    async fn harness(pool: PgPool) -> Harness {
        harness_with(pool, PROFILE).await
    }

    async fn harness_with(pool: PgPool, profile_toml: &str) -> Harness {
        let spire = Spire::start().await;
        let (state, _) = testing::agent_auth(&pool, &spire, profile_toml, &[]);
        Harness {
            spire,
            app: router(state.clone()),
            state,
        }
    }

    fn form(svid: &str, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut fields = vec![
            ("grant_type".to_string(), "client_credentials".to_string()),
            (
                "client_assertion_type".to_string(),
                issuer::JWT_BEARER.to_string(),
            ),
            ("client_assertion".to_string(), svid.to_string()),
            ("audience".to_string(), KUEUE.to_string()),
        ];
        for (k, v) in extra {
            fields.retain(|(key, _)| key != k);
            if !v.is_empty() {
                fields.push((k.to_string(), v.to_string()));
            }
        }
        fields
    }

    async fn post(
        app: &axum::Router,
        fields: &[(String, String)],
    ) -> (StatusCode, Option<String>, Value) {
        let body = fields
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}={}",
                    percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let req = axum::http::Request::post(issuer::TOKEN_PATH)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(body))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let cache = res
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, cache, serde_json::from_slice(&bytes).unwrap())
    }

    /// A running run with `sandbox` bound, launched by alice, whose Kubernetes username is known.
    async fn bound(pool: &PgPool, sandbox: &str) {
        bound_unlinked(pool, sandbox).await;
        link(pool, "alice-k8s").await;
    }

    async fn bound_unlinked(pool: &PgPool, sandbox: &str) {
        running_run(
            pool,
            "crucible-run-brave-otter",
            "run-1",
            Some("user:alice"),
        )
        .await;
        bindings::bind(
            pool,
            &bindings::run_pod(pool, "run-1").await.unwrap(),
            &testing::binding(sandbox),
        )
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_bound_sandboxs_svid_is_exchanged_for_a_delegated_token(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let h = harness(pool).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        let (status, cache, body) = post(
            &h.app,
            &form(&svid, &[("scope", "kueue.read kueue.submit")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["token_type"], "Bearer");
        assert_eq!(body["expires_in"], issuer::MIN_TOKEN_TTL_SECS);
        assert_eq!(body["scope"], "kueue.read kueue.submit");

        let jwks = serve_jwks(h.state.issuer.jwks()).await;
        let rs = crucible_mcp_auth::server::ResourceServer::with_jwks(
            crucible_mcp_auth::server::ResourceServerConfig {
                issuers: vec![crucible_mcp_auth::server::TrustedIssuer {
                    issuer: ISSUER.into(),
                    jwks_uri: jwks,
                    callers: crucible_mcp_auth::principal::Callers::Runs,
                }],
                resources: vec![url::Url::parse(KUEUE).unwrap()],
                required_scopes: vec!["kueue.read".into()],
                scopes_supported: Vec::new(),
                resource_name: None,
                cluster: None,
            },
            |t| crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone()),
        );
        let principal = rs
            .validate(body["access_token"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(principal.subject, "alice");
        assert_eq!(
            principal.presenter(),
            format!("{PREFIX}{POD}/sandbox/sbx-1")
        );
        assert_eq!(principal.namespace.as_deref(), Some("crucible-kueue-e2e"));
        assert_eq!(principal.claims["run_id"], "crucible-run-brave-otter");
        for gone in ["queues", "role"] {
            assert!(
                principal.claims.get(gone).is_none(),
                "{gone}: claims name the caller, never what it may do"
            );
        }
        assert_eq!(principal.claims["sandbox"], "ci-sbx-1");
        assert_eq!(principal.claims["workdir"], "/sandbox/repo");
    }

    fn claims_of(body: &Value) -> Value {
        use base64::Engine;
        let payload = body["access_token"]
            .as_str()
            .unwrap()
            .split('.')
            .nth(1)
            .unwrap();
        serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .unwrap(),
        )
        .unwrap()
    }

    /// alice signs in and links `kube_user` as her username on the run's cluster.
    async fn link(pool: &PgPool, kube_user: &str) {
        link_as(pool, "sub-alice", "alice", kube_user).await;
    }

    async fn link_as(pool: &PgPool, sub: &str, login: &str, kube_user: &str) {
        crate::identity::oidc::users::record_login(pool, sub, login, None, jiff::Timestamp::now())
            .await
            .unwrap();
        let cluster = crate::identity::kube_links::testing::Clusters::with(&[(
            testing::CLUSTER,
            "t",
            kube_user,
        )]);
        crate::identity::kube_links::link(
            pool,
            &cluster,
            sub,
            testing::CLUSTER,
            "t",
            crate::identity::kube_links::LinkSource::TokenReview,
        )
        .await
        .unwrap();
    }

    /// A run's token carries the run's own Kubernetes identity, whether or not its launcher
    /// linked a username.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_runs_token_carries_its_own_identity_whoever_launched_it(pool: PgPool) {
        bound_unlinked(&pool, "sbx-1").await;
        let h = harness(pool).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        let (status, _, body) = post(&h.app, &form(&svid, &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let claims = claims_of(&body);
        assert_eq!(claims["sub"].as_str(), Some("alice"));
        assert_eq!(
            claims["kube_user"].as_str(),
            Some("crucible:run:crucible-run-brave-otter")
        );
        assert_eq!(
            claims["kube_groups"],
            json!(["crucible:runs", "crucible:user:alice"])
        );
    }

    /// A team-owned run carries the team's group, so a RoleBinding for the team admits its runs.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_team_owned_run_carries_its_teams_group(pool: PgPool) {
        testing::running_run(&pool, "crucible-run-brave-otter", "run-1", Some("team:ml")).await;
        sqlx::query("UPDATE runs SET dispatched_by = 'team:ml' WHERE run_id = 'run-1'")
            .execute(&pool)
            .await
            .unwrap();
        bindings::bind(
            &pool,
            &bindings::run_pod(&pool, "run-1").await.unwrap(),
            &testing::binding("sbx-1"),
        )
        .await
        .unwrap();
        let h = harness(pool).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        let (status, _, body) = post(&h.app, &form(&svid, &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let claims = claims_of(&body);
        assert_eq!(claims["sub"].as_str(), Some("team:ml"));
        assert_eq!(
            claims["kube_groups"],
            json!(["crucible:runs", "crucible:team:ml"])
        );
    }

    /// alice launched the issue; bob unparks it. The run that follows was dispatched for bob, so
    /// its token names bob and carries bob's Kubernetes username, never alice's.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_run_another_user_redispatched_acts_for_that_user(pool: PgPool) {
        use crate::daemon::queue::{IssueKey, Override, OverrideKind, WorkQueue};
        let key = "owner/repo#1";
        let db = crate::Db::new(pool.clone());
        crate::issues::store::upsert_issue(
            &pool,
            &crate::NewIssue {
                key: key.to_string(),
                repo: "owner/repo".to_string(),
            },
        )
        .await
        .unwrap();
        crate::issues::transitions::force_park(&pool, key, "stuck", crate::model::ParkedBy::Human)
            .await
            .unwrap();
        let store = Arc::new(crate::daemon::overrides::OverrideStore::new(
            db.pool().clone(),
        ));
        crate::daemon::overrides::QueueOverrideSink::new(store.clone(), WorkQueue::new())
            .submit(Override {
                key: IssueKey(key.into()),
                kind: OverrideKind::Unpark,
                reason: None,
                actor: Some("Bob".into()),
            })
            .await
            .unwrap();
        crate::daemon::overrides::apply_pending(&db, &store, key, true)
            .await
            .unwrap();

        crate::runs::work_pods::insert_work_pod(
            &pool,
            &crate::runs::workpod::NewWorkPod {
                pod_name: "crucible-run-again".into(),
                kind: "run".into(),
                issue_key: Some(key.into()),
                state: WorkPodState::Running,
                cost_tag: "run".into(),
                cluster: testing::CLUSTER.into(),
            },
        )
        .await
        .unwrap();
        crate::runs::store::insert_run(
            &pool,
            &crate::NewRun {
                run_id: "run-again".into(),
                issue: Some(key.into()),
                identity_digest: None,
                status: "running".into(),
                pod: Some("crucible-run-again".into()),
                session_uri: None,
                cost_usd: None,
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE runs SET attributed_to = 'user:alice' WHERE run_id = 'run-again'")
            .execute(&pool)
            .await
            .unwrap();
        crate::runs::store::stamp_dispatcher(&pool, "run-again")
            .await
            .unwrap();
        bindings::bind(
            &pool,
            &bindings::run_pod(&pool, "run-again").await.unwrap(),
            &testing::binding("sbx-1"),
        )
        .await
        .unwrap();
        link(&pool, "alice-k8s").await;
        link_as(&pool, "sub-bob", "bob", "bob-k8s").await;

        let h = harness(pool).await;
        let svid = h
            .spire
            .svid(&Spire::claims_from("crucible-run-again", "sbx-1"));
        let (status, _, body) = post(&h.app, &form(&svid, &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let claims = claims_of(&body);
        assert_eq!(claims["sub"].as_str(), Some("bob"));
        assert_eq!(
            claims["kube_user"].as_str(),
            Some("crucible:run:crucible-run-again"),
            "the run's own identity, not bob's username"
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_deployment_without_a_sandbox_namespace_issues_nothing(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let unplaced = harness_with(
            pool,
            &PROFILE.replace("sandbox_namespace = \"sandboxes\"\n", ""),
        )
        .await;
        let svid = unplaced.spire.svid(&Spire::claims("sbx-1"));
        let (status, _, body) = post(&unplaced.app, &form(&svid, &[])).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("unauthorized_client")),
            "{body}"
        );
        assert!(body.get("access_token").is_none());
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn refusals_describe_nothing_beyond_the_error_code(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let h = harness(pool).await;
        let forged = testing::sign(&EcKey::generate(), "spire", &Spire::claims("sbx-1"));
        let (_, _, body) = post(&h.app, &form(&forged, &[])).await;
        assert_eq!(
            body,
            json!({"error": "invalid_client", "error_description": "the client assertion was not accepted"})
        );
        let unbound = h.spire.svid(&Spire::claims("sbx-unbound"));
        let (_, _, body) = post(&h.app, &form(&unbound, &[])).await;
        assert_eq!(
            body,
            json!({"error": "invalid_grant", "error_description": "no token can be issued for this caller"})
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_buildit_token_carries_buildits_scopes_and_the_sandbox(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let h = harness(pool).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        let (status, _, body) = post(&h.app, &form(&svid, &[("audience", testing::BUILDIT)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["scope"], "buildit.read buildit.build");
        let payload = body["access_token"]
            .as_str()
            .unwrap()
            .split('.')
            .nth(1)
            .unwrap();
        use base64::Engine;
        let claims: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["aud"], testing::BUILDIT);
        assert_eq!(claims["sandbox"], "ci-sbx-1");
        assert_eq!(claims["workdir"], "/sandbox/repo");

        let (status, _, body) = post(
            &h.app,
            &form(
                &svid,
                &[("audience", testing::BUILDIT), ("scope", "kueue.read")],
            ),
        )
        .await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_scope")),
            "a kueue scope is not grantable for buildit"
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn no_scope_requested_grants_what_the_role_allows(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let h = harness(pool).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        let (status, _, body) = post(&h.app, &form(&svid, &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["scope"], "kueue.read kueue.submit");
    }

    fn with(claims: Value, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Value {
        let mut claims = claims;
        edit(claims.as_object_mut().unwrap());
        claims
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn refusals_carry_the_oauth_error_code(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        running_run(
            &pool,
            "crucible-run-team",
            "run-team",
            Some("team:platform-administrators"),
        )
        .await;
        bindings::bind(
            &pool,
            &bindings::run_pod(&pool, "run-team").await.unwrap(),
            &testing::binding("sbx-team"),
        )
        .await
        .unwrap();
        let h = harness(pool).await;
        let good = h.spire.svid(&Spire::claims("sbx-1"));
        let svid = |edit: &dyn Fn(&mut serde_json::Map<String, Value>)| {
            h.spire.svid(&with(Spire::claims("sbx-1"), edit))
        };
        type Case = (
            &'static str,
            Vec<(String, String)>,
            StatusCode,
            &'static str,
        );
        let cases: Vec<Case> = vec![
            (
                "an SVID for another audience",
                form(
                    &svid(&|c| {
                        c.insert(
                            "aud".into(),
                            json!(["https://keycloak.example/realms/crucible"]),
                        );
                    }),
                    &[],
                ),
                StatusCode::UNAUTHORIZED,
                "invalid_client",
            ),
            (
                "an SVID from another trust domain",
                form(
                    &svid(&|c| {
                        c.insert(
                            "sub".into(),
                            json!("spiffe://evil.example/openshell/sandbox/sbx-1"),
                        );
                    }),
                    &[],
                ),
                StatusCode::UNAUTHORIZED,
                "invalid_client",
            ),
            (
                "an expired SVID",
                form(
                    &svid(&|c| {
                        c.insert("exp".into(), json!(now() - 120));
                    }),
                    &[],
                ),
                StatusCode::UNAUTHORIZED,
                "invalid_client",
            ),
            (
                "a forged SVID",
                form(
                    &testing::sign(&EcKey::generate(), "spire", &Spire::claims("sbx-1")),
                    &[],
                ),
                StatusCode::UNAUTHORIZED,
                "invalid_client",
            ),
            (
                "an unbound sandbox",
                form(&h.spire.svid(&Spire::claims("sbx-unbound")), &[]),
                StatusCode::BAD_REQUEST,
                "invalid_grant",
            ),
            (
                "a bound sandbox id claimed by a supervisor another run's gateway created",
                form(
                    &h.spire
                        .svid(&Spire::claims_from("crucible-run-team", "sbx-1")),
                    &[],
                ),
                StatusCode::BAD_REQUEST,
                "invalid_grant",
            ),
            (
                "an SVID without a gateway segment",
                form(
                    &svid(&|c| {
                        c.insert(
                            "sub".into(),
                            json!("spiffe://example.crucible/openshell/sandbox/sbx-1"),
                        );
                    }),
                    &[],
                ),
                StatusCode::UNAUTHORIZED,
                "invalid_client",
            ),
            (
                "an audience off the allowlist",
                form(&good, &[("audience", "https://other-mcp.example/mcp")]),
                StatusCode::BAD_REQUEST,
                "invalid_target",
            ),
            (
                "no audience",
                form(&good, &[("audience", "")]),
                StatusCode::BAD_REQUEST,
                "invalid_target",
            ),
            (
                "a scope the role does not grant",
                form(&good, &[("scope", "kueue.read kueue.admin")]),
                StatusCode::BAD_REQUEST,
                "invalid_scope",
            ),
            (
                "another grant type",
                form(&good, &[("grant_type", "password")]),
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
            ),
            (
                "another assertion type",
                form(
                    &good,
                    &[(
                        "client_assertion_type",
                        "urn:ietf:params:oauth:client-assertion-type:jwt-spiffe",
                    )],
                ),
                StatusCode::UNAUTHORIZED,
                "invalid_client",
            ),
            (
                "a client_id",
                form(&good, &[("client_id", "run-1")]),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "no assertion",
                form(&good, &[("client_assertion", "")]),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ];
        for (what, fields, want_status, want_error) in cases {
            let (status, cache, body) = post(&h.app, &fields).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (want_status, Some(want_error)),
                "{what}: {body}"
            );
            assert_eq!(cache.as_deref(), Some("no-store"), "{what}");
            assert!(body.get("access_token").is_none(), "{what}");
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_collected_runs_sandbox_gets_no_token(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let h = harness(pool.clone()).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        assert_eq!(post(&h.app, &form(&svid, &[])).await.0, StatusCode::OK);
        set_pod_state(&pool, "crucible-run-brave-otter", WorkPodState::Collected).await;
        let (status, _, body) = post(&h.app, &form(&svid, &[])).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_grant"))
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_run_on_another_cluster_than_the_svids_spire_gets_no_token(pool: PgPool) {
        bound(&pool, "sbx-1").await;
        let h = harness(pool.clone()).await;
        let svid = h.spire.svid(&Spire::claims("sbx-1"));
        assert_eq!(post(&h.app, &form(&svid, &[])).await.0, StatusCode::OK);
        sqlx::query("UPDATE work_pods SET cluster = 'elsewhere' WHERE pod_name = $1")
            .bind(POD)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = post(&h.app, &form(&svid, &[])).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_grant")),
            "{body}"
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn the_jwks_and_metadata_are_served(pool: PgPool) {
        let h = harness(pool).await;
        let get = |path: &'static str| {
            let app = h.app.clone();
            async move {
                let res = app
                    .oneshot(
                        axum::http::Request::get(path)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(res.status(), StatusCode::OK, "{path}");
                let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };
        assert_eq!(
            get(issuer::JWKS_PATH).await,
            serde_json::to_value(h.state.issuer.jwks()).unwrap()
        );
        assert_eq!(
            get(issuer::METADATA_PATH).await,
            serde_json::to_value(h.state.issuer.metadata(None)).unwrap()
        );
    }

    const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);

    /// Launch the registered playbook as `run-1`'s issue, with a pack whose tasks reach `servers`.
    async fn declare_task_servers(pool: &PgPool, servers: &[&str]) {
        let capabilities = match servers {
            [] => json!([]),
            names => json!([{"kind": "task-servers", "names": names}]),
        };
        crate::testing::pin_playbook(
            pool,
            crucible_contract::pack_tree::PackTree::from_pairs(&[(
                "crucible.toml",
                servers.join(",").as_bytes(),
            )])
            .unwrap(),
            &json!({"version": 1, "outputs": [], "capabilities": capabilities}),
        )
        .await;
        let key = format!("survey-{}", servers.join("-"));
        crate::testing::launch_playbook(pool, &key).await;
        sqlx::query("UPDATE runs SET issue = $1 WHERE run_id = 'run-1'")
            .bind(&key)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A running run launched by alice whose pack names kueue for its tasks, and its pod token.
    async fn run_with_pod_token(pool: &PgPool) -> String {
        running_run(pool, POD, "run-1", Some("user:alice")).await;
        declare_task_servers(pool, &["kueue"]).await;
        crate::runs::pod_token::mint(pool, "run-1", None, HOUR)
            .await
            .unwrap()
    }

    fn task_form(pod_token: &str, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut fields = vec![
            ("grant_type".to_string(), TOKEN_EXCHANGE_GRANT.to_string()),
            ("subject_token".to_string(), pod_token.to_string()),
            ("subject_token_type".to_string(), POD_TOKEN_TYPE.to_string()),
            ("audience".to_string(), KUEUE.to_string()),
            ("task".to_string(), "probe".to_string()),
        ];
        for (k, v) in extra {
            fields.retain(|(key, _)| key != k);
            if !v.is_empty() {
                fields.push((k.to_string(), v.to_string()));
            }
        }
        fields
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_runs_pod_token_is_exchanged_for_a_task_token(pool: PgPool) {
        let pod_token = run_with_pod_token(&pool).await;
        let h = harness(pool).await;
        let (status, cache, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["token_type"], "Bearer");
        assert_eq!(body["issued_token_type"], ACCESS_TOKEN_TYPE);
        assert_eq!(body["expires_in"], issuer::MIN_TOKEN_TTL_SECS);
        assert_eq!(body["scope"], "kueue.read kueue.submit");

        let jwks = serve_jwks(h.state.issuer.jwks()).await;
        let rs = crucible_mcp_auth::server::ResourceServer::with_jwks(
            crucible_mcp_auth::server::ResourceServerConfig {
                issuers: vec![crucible_mcp_auth::server::TrustedIssuer {
                    issuer: ISSUER.into(),
                    jwks_uri: jwks,
                    callers: crucible_mcp_auth::principal::Callers::Runs,
                }],
                resources: vec![url::Url::parse(KUEUE).unwrap()],
                required_scopes: vec!["kueue.read".into()],
                scopes_supported: Vec::new(),
                resource_name: None,
                cluster: None,
            },
            |t| crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone()),
        );
        let principal = rs
            .validate(body["access_token"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(principal.subject, "alice");
        assert_eq!(
            principal.presenter(),
            format!("crucible:run:{POD}:task:probe")
        );
        assert_eq!(principal.namespace.as_deref(), Some("crucible-kueue-e2e"));
        assert_eq!(principal.claims["run_id"], POD);
        assert_eq!(principal.claims["kube_user"], format!("crucible:run:{POD}"));
        assert_eq!(
            principal.claims["kube_groups"],
            json!(["crucible:runs", "crucible:user:alice"])
        );
        for absent in ["sandbox", "workdir"] {
            assert!(principal.claims.get(absent).is_none(), "{absent}");
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_task_token_is_scoped_as_requested(pool: PgPool) {
        let pod_token = run_with_pod_token(&pool).await;
        let h = harness(pool).await;
        let (status, _, body) =
            post(&h.app, &task_form(&pod_token, &[("scope", "kueue.read")])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(claims_of(&body)["scope"], "kueue.read");
        let (status, _, body) = post(
            &h.app,
            &task_form(&pod_token, &[("scope", "buildit.build")]),
        )
        .await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_scope"))
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_task_token_request_is_refused_by_its_oauth_error_code(pool: PgPool) {
        let pod_token = run_with_pod_token(&pool).await;
        let h = harness(pool.clone()).await;
        let forged = format!("{}x", pod_token);
        let long = "a".repeat(crucible_contract::task_servers::MAX_TASK_NAME_BYTES + 1);
        let cases = [
            (
                "another token type",
                task_form(&pod_token, &[("subject_token_type", ACCESS_TOKEN_TYPE)]),
                "invalid_request",
            ),
            (
                "no task",
                task_form(&pod_token, &[("task", "")]),
                "invalid_request",
            ),
            (
                "a task name with a space",
                task_form(&pod_token, &[("task", "two words")]),
                "invalid_request",
            ),
            (
                "a task name too long",
                task_form(&pod_token, &[("task", &long)]),
                "invalid_request",
            ),
            (
                "a field of another grant",
                task_form(&pod_token, &[("client_assertion", "x")]),
                "invalid_request",
            ),
            (
                "a bearer that is no pod token",
                task_form("not-a-pod-token", &[]),
                "invalid_grant",
            ),
            (
                "a pod token with a wrong secret",
                task_form(&forged, &[]),
                "invalid_grant",
            ),
            (
                "no audience",
                task_form(&pod_token, &[("audience", "")]),
                "invalid_target",
            ),
            (
                "an audience the run was not granted",
                task_form(&pod_token, &[("audience", "http://other.example/mcp")]),
                "invalid_target",
            ),
            (
                "an SVID where loop pods carry none",
                task_form(
                    &pod_token,
                    &[("actor_token", "x"), ("actor_token_type", JWT_TOKEN_TYPE)],
                ),
                "invalid_request",
            ),
            (
                "a server in the loop pod, whose tokens name a sandbox",
                task_form(&pod_token, &[("audience", testing::BUILDIT)]),
                "invalid_target",
            ),
        ];
        for (what, fields, code) in cases {
            let (status, cache, body) = post(&h.app, &fields).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::BAD_REQUEST, Some(code)),
                "{what}: {body}"
            );
            assert_eq!(cache.as_deref(), Some("no-store"), "{what}");
            assert!(body.get("access_token").is_none(), "{what}");
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_task_token_is_issued_only_for_a_server_the_runs_pack_declared(pool: PgPool) {
        running_run(&pool, POD, "run-1", Some("user:alice")).await;
        let pod_token = crate::runs::pod_token::mint(&pool, "run-1", None, HOUR)
            .await
            .unwrap();
        let h = harness(pool.clone()).await;
        let refused = |body: &Value| body["error"].as_str().map(str::to_string);

        let (status, _, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(
            (status, refused(&body).as_deref()),
            (StatusCode::BAD_REQUEST, Some("invalid_target")),
            "a run of no launch has no disclosure"
        );

        declare_task_servers(&pool, &[]).await;
        let (status, _, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(
            (status, refused(&body).as_deref()),
            (StatusCode::BAD_REQUEST, Some("invalid_target")),
            "a pack that names no servers, as every edition-1 pack must"
        );

        declare_task_servers(&pool, &["notes"]).await;
        let (status, _, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(
            (status, refused(&body).as_deref()),
            (StatusCode::BAD_REQUEST, Some("invalid_target")),
            "a pack that names another server"
        );

        declare_task_servers(&pool, &["notes", "kueue"]).await;
        let (status, _, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_collected_or_revoked_run_gets_no_task_token(pool: PgPool) {
        let pod_token = run_with_pod_token(&pool).await;
        let h = harness(pool.clone()).await;
        assert_eq!(
            post(&h.app, &task_form(&pod_token, &[])).await.0,
            StatusCode::OK
        );
        set_pod_state(&pool, POD, WorkPodState::Collected).await;
        let (status, _, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_grant")),
            "a collected run"
        );
        set_pod_state(&pool, POD, WorkPodState::Running).await;
        crate::runs::pod_token::revoke(&pool, "run-1")
            .await
            .unwrap();
        let (status, _, body) = post(&h.app, &task_form(&pod_token, &[])).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_grant")),
            "a revoked pod token"
        );
    }

    /// [`PROFILE`] on a cluster whose SPIRE gives loop pods an SVID.
    fn loop_svid_profile() -> String {
        PROFILE.replace("sandbox_driver", "loop_svid = true\nsandbox_driver")
    }

    /// The JWT-SVID claims of the loop pod `pod`.
    fn run_pod_claims(pod: &str) -> Value {
        let mut claims = Spire::claims("unused");
        claims["sub"] = json!(format!("spiffe://example.crucible/crucible/run/{pod}"));
        claims
    }

    fn with_svid(pod_token: &str, svid: &str) -> Vec<(String, String)> {
        task_form(
            pod_token,
            &[("actor_token", svid), ("actor_token_type", JWT_TOKEN_TYPE)],
        )
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn where_loop_pods_carry_an_svid_a_task_token_needs_the_runs_own(pool: PgPool) {
        let pod_token = run_with_pod_token(&pool).await;
        let h = harness_with(pool, &loop_svid_profile()).await;
        let own = h.spire.svid(&run_pod_claims(POD));
        let (status, _, body) = post(&h.app, &with_svid(&pod_token, &own)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let claims = claims_of(&body);
        assert_eq!(
            claims["act"]["sub"],
            format!("crucible:run:{POD}:task:probe")
        );
        assert_eq!(claims["kube_user"], format!("crucible:run:{POD}"));

        let mut wrong_type = with_svid(&pod_token, &own);
        wrong_type.retain(|(k, _)| k != "actor_token_type");
        let other_pod = h.spire.svid(&run_pod_claims("crucible-run-other"));
        let nested = h.spire.svid(&run_pod_claims(&format!("{POD}/x")));
        let sandbox = h.spire.svid(&Spire::claims("sbx-1"));
        let mut stale = run_pod_claims(POD);
        stale["exp"] = json!(now() - 3600);
        stale["iat"] = json!(now() - 3900);
        let stale = h.spire.svid(&stale);
        let cases = [
            ("no SVID", task_form(&pod_token, &[]), "invalid_grant"),
            ("no actor_token_type", wrong_type, "invalid_request"),
            (
                "another pod's SVID",
                with_svid(&pod_token, &other_pod),
                "invalid_grant",
            ),
            (
                "an ID with a segment after the pod",
                with_svid(&pod_token, &nested),
                "invalid_grant",
            ),
            (
                "a sandbox's SVID",
                with_svid(&pod_token, &sandbox),
                "invalid_grant",
            ),
            (
                "an expired SVID",
                with_svid(&pod_token, &stale),
                "invalid_grant",
            ),
            (
                "something that is no JWT",
                with_svid(&pod_token, "not-a-jwt"),
                "invalid_grant",
            ),
        ];
        for (what, fields, code) in cases {
            let (status, _, body) = post(&h.app, &fields).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::BAD_REQUEST, Some(code)),
                "{what}: {body}"
            );
            assert!(body.get("access_token").is_none(), "{what}");
        }
    }
}
