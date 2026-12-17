use crate::agent::harness::SandboxAuth;
use crate::agent::sandbox_env::{EnvSource, SandboxEnv};
use crate::args::SandboxTurn;
use crate::knobs::Harness;
use crate::openshell::grpc::Gateway;
use crate::openshell::run::error::{InferenceKeyError, OpenshellCliError};
use crate::openshell::{grpc, provider};
use anyhow::{Context, Result};
use crucible::harness::{ApiFamily, AuthProvider};
use crucible::openshell::endpoint::Endpoint;
use crucible_harness::redact::Redactor;
use tokio_util::sync::CancellationToken;

const DEFAULT_CODEX_API_KEY_ENV: &str = "OPENAI_API_KEY";

/// Where a named `[agent.codex].api_key` is carried today: the deployment injects it as
/// `OPENAI_API_KEY_<name>` ([[secret_env]] in the deploy profile), and the unnamed default is
/// `OPENAI_API_KEY`. This is the one place a manifest's key name becomes a carrier, so an
/// openshell provider that can deliver the credential replaces this function rather than the
/// manifest schema.
fn codex_api_key_env(selected: Option<&str>) -> String {
    match selected {
        Some(name) => format!("{DEFAULT_CODEX_API_KEY_ENV}_{name}"),
        None => DEFAULT_CODEX_API_KEY_ENV.to_string(),
    }
}

/// Resolve the API-key half of Codex's dual auth. `None` means the caller should use the ChatGPT
/// OAuth mint. The explicit modes never silently cross over; only `auto` falls back. The key name
/// is manifest-validated ([`crate::manifest::Manifest::load`]) and resolved by
/// [`codex_api_key_env`].
fn selected_codex_api_key(
    cfg: &crate::manifest::agent::CodexCfg,
    inference: &crate::agent::inference::InferenceEnv,
) -> Result<Option<String>> {
    use crate::manifest::agent::CodexAuthMode;

    if let (Some(_), Some(key)) = (&inference.selection, &inference.openai_key) {
        if cfg.api_key.is_some() || cfg.auth == CodexAuthMode::Chatgpt {
            tracing::info!(
                manifest_key = cfg.api_key.as_deref().unwrap_or(""),
                manifest_auth = ?cfg.auth,
                "the injected agent binding's credential replaces [agent.codex]'s own"
            );
        }
        return Ok(Some(key.clone()));
    }

    let env_name = codex_api_key_env(cfg.api_key.as_deref());
    let key = || {
        std::env::var(&env_name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    match cfg.auth {
        CodexAuthMode::Chatgpt => Ok(None),
        CodexAuthMode::Auto => Ok(key()),
        CodexAuthMode::Api => key().map(Some).with_context(|| {
            format!(
                "{env_name} unset or empty; [agent.codex].auth = \"api\" requires its selected API key"
            )
        }),
    }
}

pub(crate) fn load_inference(redactor: &Redactor) -> Result<crate::agent::inference::InferenceEnv> {
    let inference = crate::agent::inference::InferenceEnv::from_process_env()?;
    for key in [&inference.anthropic_key, &inference.openai_key]
        .into_iter()
        .flatten()
    {
        redactor.add(key);
    }
    Ok(inference)
}

pub(crate) async fn sandbox_auth(
    turn: &SandboxTurn<'_>,
    auth: AuthProvider,
    inference: &crate::agent::inference::InferenceEnv,
    gw: &Gateway,
    redactor: &Redactor,
) -> Result<SandboxAuth> {
    let harness = turn.agent.harness;
    let sandbox_auth = match auth {
        AuthProvider::Vertex => {
            let token = provider::mint_vertex_token()
                .await
                .context("minting the Vertex access token")?;
            redactor.add(&token);
            let vertex = crate::agent::inference::VertexConfig::from_env(turn.agent.env);
            ensure_provider(gw, &token, &vertex.project, &vertex.region).await?;
            SandboxAuth::Gateway
        }
        AuthProvider::AnthropicKey => SandboxAuth::AnthropicKey,
        AuthProvider::ApiKey => {
            if inference.openai_key.is_none() && inference.anthropic_key.is_none() {
                return Err(OpenshellCliError::NoApiKey {
                    harness: harness.as_str(),
                }
                .into());
            }
            SandboxAuth::ApiKey
        }
        AuthProvider::Codex => {
            SandboxAuth::Codex(match selected_codex_api_key(turn.agent.codex, inference)? {
                Some(key) => provider::CodexAuth::ApiKey(key),
                None => provider::CodexAuth::ChatGpt(
                    provider::mint_codex_token()
                        .await
                        .context("minting the codex ChatGPT access token")?,
                ),
            })
        }
    };
    match sandbox_auth.codex() {
        Some(provider::CodexAuth::ApiKey(key)) => redactor.add(key),
        Some(provider::CodexAuth::ChatGpt(token)) => {
            redactor.add(&token.access_token);
            redactor.add(&token.id_token);
        }
        None => {}
    }
    Ok(sandbox_auth)
}

pub(crate) async fn ensure_sandbox_s3_provider(gw: &Gateway) -> Result<bool> {
    match crate::openshell::gateway::aws_sandbox_role() {
        Some(arn) => {
            ensure_aws_provider(gw, &arn).await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Ensure the `google-cloud` profile, then probe the provider (`GetProvider`) → create on the
/// first turn, update (swap the token) thereafter. The token rides the request body, never an
/// argv or a log line.
async fn ensure_provider(gw: &Gateway, token: &str, project: &str, region: &str) -> Result<()> {
    gw.ensure_provider_profile(provider::google_cloud_profile())
        .await
        .context("importing the google-cloud provider profile")?;
    if !gw.provider_exists(provider::PROVIDER_NAME.as_str()).await
        && gw
            .create_provider(
                provider::PROVIDER_NAME.as_str(),
                provider::CRED_KEY,
                token,
                provider::PROVIDER_TYPE,
                project,
                region,
            )
            .await
            .context("creating the Vertex provider")?
            == grpc::provider::ProviderCreate::Created
    {
        return Ok(());
    }
    gw.update_provider(provider::PROVIDER_NAME.as_str(), provider::CRED_KEY, token)
        .await
        .context("updating the Vertex provider token")
}

#[derive(Debug, thiserror::Error)]
pub enum IssuedPlaceholderError {
    #[error(
        "the gateway issued no {key} placeholder to sandbox {sandbox}; an endpoint-bound \
         credential resolves only through the placeholder issued to the workload"
    )]
    Missing { key: &'static str, sandbox: String },
}

/// The placeholder the gateway issued the sandbox for provider credential `key`. Endpoint-bound
/// credentials resolve only through this revision-scoped value, never the canonical
/// `openshell:resolve:env:<key>` form, so seeded configs must carry what the workload was given.
async fn issued_placeholder(
    gw: &Gateway,
    sandbox: &str,
    key: &'static str,
    cancel: &CancellationToken,
) -> Result<String> {
    let command = vec!["printenv".to_string(), key.to_string()];
    let mut issued: Option<String> = None;
    gw.exec(sandbox, &command, cancel, |line| {
        let value = line.trim();
        if issued.is_none() && value.starts_with(openshell_core::secrets::PLACEHOLDER_PREFIX_PUBLIC)
        {
            issued = Some(value.to_string());
        }
    })
    .await
    .with_context(|| format!("reading the {key} placeholder issued to sandbox {sandbox}"))?;
    issued.ok_or_else(|| {
        IssuedPlaceholderError::Missing {
            key,
            sandbox: sandbox.to_string(),
        }
        .into()
    })
}

pub(crate) async fn issued_key_placeholder(
    gw: &Gateway,
    name: &str,
    sandbox_auth: &SandboxAuth,
    model_key: Option<&InferenceKey<'_>>,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    match (sandbox_auth, model_key) {
        (SandboxAuth::Codex(provider::CodexAuth::ApiKey(_)), Some(key)) => Ok(Some(
            issued_placeholder(gw, name, key.var.env(), cancel).await?,
        )),
        _ => Ok(None),
    }
}

/// An endpointless static-credential provider: its profile, its provider name, and the credential
/// key its placeholder resolves through.
pub(crate) struct StaticProvider {
    profile: openshell_core::proto::ProviderProfile,
    name: grpc::ProviderName,
    cred_key: &'static str,
}

impl StaticProvider {
    pub(crate) fn inference(var: provider::InferenceKeyVar) -> Self {
        Self {
            profile: var.profile(),
            name: var.provider_name().clone(),
            cred_key: var.env(),
        }
    }
}

/// The model API key a turn's harness sends, and the endpoint it sends it to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InferenceKey<'a> {
    pub(crate) var: provider::InferenceKeyVar,
    pub(crate) value: &'a str,
    endpoint: Endpoint,
}

impl<'a> InferenceKey<'a> {
    /// The key this turn authenticates to its model with, when it uses one: the direct Anthropic
    /// key, Codex's selected API key, or the key a provider-table harness's endpoint takes. `None`
    /// for Vertex, Codex's ChatGPT sign-in, and an endpoint the env names no key for.
    pub(crate) fn resolve(
        auth: AuthProvider,
        inference: &'a crate::agent::inference::InferenceEnv,
        sandbox_auth: &'a SandboxAuth,
        agent: &crate::args::TurnAgent<'_>,
    ) -> Result<Option<InferenceKey<'a>>> {
        use crate::agent::harness::ApiEndpoint;
        use crate::agent::inference::{ANTHROPIC_API_URL, OPENAI_API_URL, egress_endpoint};
        use provider::InferenceKeyVar::{Anthropic, OpenAi};
        let (var, value, base_url) = match auth {
            AuthProvider::Vertex => return Ok(None),
            AuthProvider::AnthropicKey => match &inference.anthropic_key {
                Some(key) => (
                    Anthropic,
                    key,
                    inference
                        .anthropic_base_url
                        .clone()
                        .unwrap_or_else(|| ANTHROPIC_API_URL.to_string()),
                ),
                None => return Ok(None),
            },
            AuthProvider::Codex => match sandbox_auth.codex() {
                Some(provider::CodexAuth::ApiKey(key)) => (
                    OpenAi,
                    key,
                    inference
                        .openai_base_url
                        .clone()
                        .unwrap_or_else(|| OPENAI_API_URL.to_string()),
                ),
                Some(provider::CodexAuth::ChatGpt(_)) | None => return Ok(None),
            },
            AuthProvider::ApiKey => {
                match crate::agent::harness::api_endpoint(agent.model, inference, agent.env) {
                    ApiEndpoint::OpenAi { base_url, .. } => match &inference.openai_key {
                        Some(key) => (OpenAi, key, base_url),
                        None => return Ok(None),
                    },
                    ApiEndpoint::Anthropic { base_url } => match &inference.anthropic_key {
                        Some(key) => (Anthropic, key, base_url),
                        None => return Ok(None),
                    },
                    ApiEndpoint::Vertex(_) => return Ok(None),
                }
            }
        };
        Ok(Some(InferenceKey {
            var,
            value,
            endpoint: egress_endpoint(&base_url)
                .with_context(|| format!("the inference endpoint {base_url:?}"))?,
        }))
    }

    /// The policy binding that has the proxy inject this key on its endpoint, which `endpoints`
    /// must name exactly and `tls_skip` must not.
    pub(crate) fn binding(
        &self,
        endpoints: &[String],
        tls_skip: &[String],
    ) -> Result<grpc::policy::EndpointCredentialBinding, InferenceKeyError> {
        let (host, port) = (&self.endpoint.host, self.endpoint.port);
        let names_it = |spec: &String| {
            spec.parse::<Endpoint>()
                .is_ok_and(|e| &e.host == host && e.port == port)
        };
        let endpoint = format!("{host}:{port}");
        if tls_skip.iter().any(names_it) {
            return Err(InferenceKeyError::TlsSkipped { endpoint });
        }
        if !endpoints.iter().any(names_it) {
            return Err(InferenceKeyError::NotAllowlisted { endpoint });
        }
        Ok(grpc::policy::EndpointCredentialBinding {
            host: host.clone(),
            port,
            provider: self.var.provider_name().clone(),
        })
    }
}

/// Import the endpointless profile and set this run's token on the provider, update-or-create like
/// the Vertex provider: the token changes every run, the provider object survives across runs on a
/// shared gateway.
pub(crate) async fn ensure_static_provider(
    gw: &Gateway,
    p: &StaticProvider,
    token: &str,
) -> Result<()> {
    let profile_id = p.profile.id.clone();
    gw.ensure_provider_profile(p.profile.clone())
        .await
        .with_context(|| format!("importing the {} provider profile", p.name))?;
    if !gw.provider_exists(p.name.as_str()).await
        && gw
            .create_static_provider(p.name.as_str(), p.cred_key, token, &profile_id)
            .await
            .with_context(|| format!("creating the {} provider", p.name))?
            == grpc::provider::ProviderCreate::Created
    {
        return Ok(());
    }
    gw.update_provider(p.name.as_str(), p.cred_key, token)
        .await
        .with_context(|| format!("updating the {} provider token", p.name))
}

/// Import a token-grant profile and create its provider `name`, which holds no secret: the
/// supervisor obtains each token itself. A provider already registered under the name on this
/// gateway is left as it is.
pub(crate) async fn ensure_token_grant_provider(
    gw: &Gateway,
    name: &str,
    profile: openshell_core::proto::ProviderProfile,
) -> Result<()> {
    let profile_id = profile.id.clone();
    gw.ensure_provider_profile(profile)
        .await
        .with_context(|| format!("importing the {name} token-grant profile"))?;
    gw.ensure_minted_provider(name, &profile_id)
        .await
        .with_context(|| format!("creating the {name} token-grant provider"))
}

/// Idempotent AWS provider setup: import the `aws-s3` profile, create the provider if absent,
/// (re)configure its STS `AssumeRole` refresh, then rotate once so the credentials exist BEFORE
/// the sandbox's first request, the proxy fails closed on unminted credentials and the refresh
/// worker's tick is up to 60s away. Re-configuring each turn keeps a rotated role ARN current.
/// The gateway's own identity is the same role (see `gateway::aws_sandbox_role`), so the mint
/// is a self-assume.
async fn ensure_aws_provider(gw: &Gateway, role_arn: &str) -> Result<()> {
    use openshell_core::proto::ProviderCredentialRefreshStrategy;
    gw.ensure_provider_profile(provider::aws_s3_profile())
        .await
        .context("importing the aws-s3 provider profile")?;
    gw.ensure_minted_provider(
        provider::AWS_PROVIDER_NAME.as_str(),
        provider::AWS_PROVIDER_TYPE,
    )
    .await
    .context("creating the aws-s3 provider")?;
    let mut material = std::collections::HashMap::from([
        ("role_arn".to_string(), role_arn.to_string()),
        ("session_name".to_string(), "crucible-sandbox".to_string()),
    ]);
    if let Ok(region) = std::env::var("CRUCIBLE_AWS_SANDBOX_REGION")
        && !region.trim().is_empty()
    {
        material.insert("aws_region".to_string(), region.trim().to_string());
    }
    gw.configure_provider_refresh(
        provider::AWS_PROVIDER_NAME.as_str(),
        provider::AWS_PRIMARY_CRED,
        ProviderCredentialRefreshStrategy::AwsStsAssumeRole,
        material,
    )
    .await
    .context("configuring the aws-s3 assume-role refresh")?;
    gw.rotate_provider_credential(
        provider::AWS_PROVIDER_NAME.as_str(),
        provider::AWS_PRIMARY_CRED,
    )
    .await
    .context("pre-warming the aws-s3 credentials")
}

/// The model-reach variables this turn's sandbox carries: base URLs, never a key. A direct
/// Anthropic key replaces the Vertex selectors the manifest set (Claude Code prefers Vertex
/// whenever they are present), and a custom base URL rides under the name its harness reads. The
/// gateway issues the placeholder for `key` under its variable, so a manifest entry of that name
/// is dropped rather than left to shadow it.
pub(crate) fn inference_env(
    env: &mut SandboxEnv,
    harness: Harness,
    auth: AuthProvider,
    inference: &crate::agent::inference::InferenceEnv,
    key: Option<provider::InferenceKeyVar>,
) {
    use crate::agent::inference::{ANTHROPIC_BASE_URL, OPENAI_BASE_URL};
    if auth == AuthProvider::AnthropicKey {
        env.remove(crate::agent::inference::VERTEX_SELECTORS);
    }
    if let Some(var) = key {
        env.remove(&[var.env()]);
    }
    let anthropic = (ANTHROPIC_BASE_URL, &inference.anthropic_base_url);
    let openai = (OPENAI_BASE_URL, &inference.openai_base_url);
    let urls = match harness.spec().api {
        ApiFamily::Anthropic => vec![anthropic],
        ApiFamily::OpenAi => vec![openai],
        ApiFamily::Both => vec![openai, anthropic],
    };
    for (var, url) in urls {
        if let Some(url) = url.as_deref() {
            env.set(EnvSource::Inference, var, url);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::harness::McpServer;
    use crate::openshell::run::credentials::*;
    use crate::openshell::run::*;

    #[test]
    fn an_injected_codex_key_replaces_the_manifests_in_every_auth_mode() {
        use crate::manifest::agent::{CodexAuthMode, CodexCfg};
        let injected = crate::agent::inference::InferenceEnv {
            openai_key: Some("sk-bound".into()),
            selection: Some(crate::agent::inference::AgentSelection {
                protocol: crucible_contract::inference::InferenceProtocol::Responses,
                model: "m".into(),
                price: None,
                limits: None,
            }),
            ..Default::default()
        };
        for auth in [
            CodexAuthMode::Auto,
            CodexAuthMode::Api,
            CodexAuthMode::Chatgpt,
        ] {
            let cfg = CodexCfg {
                auth,
                api_key: Some("CRUCIBLE_TEST_NEVER_SET".into()),
                ..CodexCfg::default()
            };
            assert_eq!(
                selected_codex_api_key(&cfg, &injected).unwrap().as_deref(),
                Some("sk-bound"),
                "{auth:?}"
            );
        }
    }

    #[test]
    fn an_ambient_openai_key_does_not_replace_the_manifests_codex_choice() {
        use crate::manifest::agent::{CodexAuthMode, CodexCfg};
        let ambient = crate::agent::inference::InferenceEnv {
            openai_key: Some("sk-ambient".into()),
            ..Default::default()
        };
        let cfg = CodexCfg {
            auth: CodexAuthMode::Chatgpt,
            ..CodexCfg::default()
        };
        assert_eq!(selected_codex_api_key(&cfg, &ambient).unwrap(), None);
    }

    #[test]
    fn codex_auth_selection_can_switch_between_named_keys_and_chatgpt() {
        let _guard = crucible::test_support::env_lock();
        const KEY: &str = "CRUCIBLE_TEST_WORK";
        let key_env = codex_api_key_env(Some(KEY));
        assert_eq!(key_env, "OPENAI_API_KEY_CRUCIBLE_TEST_WORK");
        assert_eq!(codex_api_key_env(None), DEFAULT_CODEX_API_KEY_ENV);
        unsafe { std::env::set_var(&key_env, "sk-work") };

        let mut cfg = crate::manifest::agent::CodexCfg {
            auth: crate::manifest::agent::CodexAuthMode::Api,
            api_key: Some(KEY.to_string()),
            ..Default::default()
        };
        assert_eq!(
            selected_codex_api_key(&cfg, &Default::default())
                .unwrap()
                .as_deref(),
            Some("sk-work")
        );

        cfg.auth = crate::manifest::agent::CodexAuthMode::Auto;
        assert_eq!(
            selected_codex_api_key(&cfg, &Default::default())
                .unwrap()
                .as_deref(),
            Some("sk-work")
        );

        cfg.auth = crate::manifest::agent::CodexAuthMode::Chatgpt;
        assert_eq!(
            selected_codex_api_key(&cfg, &Default::default()).unwrap(),
            None
        );
        unsafe { std::env::remove_var(&key_env) };

        cfg.auth = crate::manifest::agent::CodexAuthMode::Auto;
        assert_eq!(
            selected_codex_api_key(&cfg, &Default::default()).unwrap(),
            None
        );
    }

    #[test]
    fn explicit_api_auth_never_silently_falls_back_to_chatgpt() {
        let _guard = crucible::test_support::env_lock();
        const KEY: &str = "CRUCIBLE_TEST_MISSING";
        let key_env = codex_api_key_env(Some(KEY));
        unsafe { std::env::remove_var(&key_env) };
        let cfg = crate::manifest::agent::CodexCfg {
            auth: crate::manifest::agent::CodexAuthMode::Api,
            api_key: Some(KEY.to_string()),
            ..Default::default()
        };
        let err = selected_codex_api_key(&cfg, &Default::default())
            .expect_err("explicit API mode needs its key");
        assert!(err.to_string().contains(&key_env), "{err}");
    }

    const ANTHROPIC_KEY: &str = "sk-ant-real-0123456789abcdef";
    const OPENAI_KEY: &str = "sk-oai-real-0123456789abcdef";
    const CODEX_KEY: &str = "sk-codex-real-0123456789abcdef";
    const PLACEHOLDER: &str = "the-placeholder-the-gateway-issued";

    fn inference(
        anthropic_key: Option<&str>,
        anthropic_url: Option<&str>,
        openai_key: Option<&str>,
        openai_url: Option<&str>,
    ) -> crate::agent::inference::InferenceEnv {
        crate::agent::inference::InferenceEnv {
            anthropic_key: anthropic_key.map(str::to_string),
            anthropic_base_url: anthropic_url.map(str::to_string),
            openai_key: openai_key.map(str::to_string),
            openai_base_url: openai_url.map(str::to_string),
            ..Default::default()
        }
    }

    fn agent<'a>(
        harness: Harness,
        model: &'a str,
        codex: &'a crate::manifest::agent::CodexCfg,
    ) -> crate::args::TurnAgent<'a> {
        crate::args::TurnAgent {
            harness,
            model,
            reasoning_effort: None,
            disallowed_tools: &[],
            codex,
            env: &[],
        }
    }

    /// Every harness family on the auth it resolves for a keyed env: claude on a direct Anthropic
    /// key, codex on its API key, opencode and pi on the endpoint's key.
    fn keyed_turns() -> Vec<(Harness, AuthProvider, SandboxAuth)> {
        vec![
            (
                Harness::Claude,
                AuthProvider::AnthropicKey,
                SandboxAuth::AnthropicKey,
            ),
            (
                Harness::Codex,
                AuthProvider::Codex,
                SandboxAuth::Codex(provider::CodexAuth::ApiKey(CODEX_KEY.into())),
            ),
            (Harness::OpenCode, AuthProvider::ApiKey, SandboxAuth::ApiKey),
            (Harness::Pi, AuthProvider::ApiKey, SandboxAuth::ApiKey),
        ]
    }

    fn assert_no_real_key(text: &str) {
        for key in [ANTHROPIC_KEY, OPENAI_KEY, CODEX_KEY] {
            assert!(!text.contains(key), "{text}");
        }
    }

    #[test]
    fn a_direct_key_turn_drops_the_vertex_selectors_and_never_carries_the_key() {
        let mut env = SandboxEnv::from_manifest([
            ("CLAUDE_CODE_USE_VERTEX", "1"),
            ("ANTHROPIC_VERTEX_PROJECT_ID", "proj"),
            ("ANTHROPIC_API_KEY", "set-by-the-manifest"),
            ("KEEP_ME", "yes"),
        ]);
        let inference = inference(
            Some(ANTHROPIC_KEY),
            Some("https://claude.corp/v1"),
            None,
            None,
        );
        inference_env(
            &mut env,
            Harness::Claude,
            AuthProvider::AnthropicKey,
            &inference,
            Some(provider::InferenceKeyVar::Anthropic),
        );
        let get = |k: &str| env.get(k);
        assert_eq!(get("CLAUDE_CODE_USE_VERTEX"), None);
        assert_eq!(get("ANTHROPIC_VERTEX_PROJECT_ID"), None);
        assert_eq!(get("KEEP_ME"), Some("yes"));
        assert_eq!(
            get("ANTHROPIC_API_KEY"),
            None,
            "the gateway's placeholder is the only value the variable may hold"
        );
        assert_eq!(get("ANTHROPIC_BASE_URL"), Some("https://claude.corp/v1"));
    }

    #[test]
    fn no_harness_family_writes_a_key_into_the_env_script() {
        let codex = crate::manifest::agent::CodexCfg::default();
        let inference = inference(
            Some(ANTHROPIC_KEY),
            Some("https://claude.corp/v1"),
            Some(OPENAI_KEY),
            Some("http://vllm.internal:8000/v1"),
        );
        for (harness, auth, sandbox_auth) in keyed_turns() {
            let agent = agent(harness, "claude-opus-4-6", &codex);
            let key = InferenceKey::resolve(auth, &inference, &sandbox_auth, &agent)
                .unwrap()
                .unwrap_or_else(|| panic!("{harness:?} resolves a key"));
            let mut env = SandboxEnv::from_manifest([(key.var.env(), "manifest-value")]);
            inference_env(&mut env, harness, auth, &inference, Some(key.var));
            let script = env.script(harness.spec());
            assert_no_real_key(&script);
            assert!(!script.contains(key.var.env()), "{harness:?}: {script}");
            assert!(
                script.contains("https://claude.corp/v1")
                    || script.contains("http://vllm.internal:8000/v1"),
                "{harness:?}: {script}"
            );
        }
    }

    #[test]
    fn each_auth_resolves_the_key_its_harness_sends_and_where_it_sends_it() {
        use provider::InferenceKeyVar::{Anthropic, OpenAi};
        let codex = crate::manifest::agent::CodexCfg::default();
        let codex_key = SandboxAuth::Codex(provider::CodexAuth::ApiKey(CODEX_KEY.into()));
        let chatgpt = SandboxAuth::Codex(provider::CodexAuth::ChatGpt(provider::CodexToken {
            access_token: "at".into(),
            account_id: "acct".into(),
            id_token: "id".into(),
        }));
        let enmaas = Some("https://api.enmaas.devshift.net/v1");
        let vllm = Some("http://vllm.internal:8000/v1");
        let cases: Vec<(_, _, _, _, _, Option<(_, &str, &str)>)> = vec![
            (
                Harness::Claude,
                "claude-opus-4-6",
                AuthProvider::AnthropicKey,
                &SandboxAuth::AnthropicKey,
                inference(Some(ANTHROPIC_KEY), enmaas, None, None),
                Some((Anthropic, ANTHROPIC_KEY, "api.enmaas.devshift.net:443")),
            ),
            (
                Harness::Claude,
                "claude-opus-4-6",
                AuthProvider::AnthropicKey,
                &SandboxAuth::AnthropicKey,
                inference(Some(ANTHROPIC_KEY), None, None, None),
                Some((Anthropic, ANTHROPIC_KEY, "api.anthropic.com:443")),
            ),
            (
                Harness::Claude,
                "claude-opus-4-6",
                AuthProvider::Vertex,
                &SandboxAuth::Gateway,
                inference(None, None, None, None),
                None,
            ),
            (
                Harness::Codex,
                "gpt-5.6-sol",
                AuthProvider::Codex,
                &codex_key,
                inference(None, None, Some(OPENAI_KEY), vllm),
                Some((OpenAi, CODEX_KEY, "vllm.internal:8000")),
            ),
            (
                Harness::Codex,
                "gpt-5.6-sol",
                AuthProvider::Codex,
                &codex_key,
                inference(None, None, None, None),
                Some((OpenAi, CODEX_KEY, "api.openai.com:443")),
            ),
            (
                Harness::Codex,
                "gpt-5.6-sol",
                AuthProvider::Codex,
                &chatgpt,
                inference(None, None, None, None),
                None,
            ),
            (
                Harness::OpenCode,
                "rits/zai-org/glm-5-3",
                AuthProvider::ApiKey,
                &SandboxAuth::ApiKey,
                inference(Some(ANTHROPIC_KEY), None, Some(OPENAI_KEY), enmaas),
                Some((OpenAi, OPENAI_KEY, "api.enmaas.devshift.net:443")),
            ),
            (
                Harness::Pi,
                "claude-opus-4-6",
                AuthProvider::ApiKey,
                &SandboxAuth::ApiKey,
                inference(Some(ANTHROPIC_KEY), None, None, None),
                Some((Anthropic, ANTHROPIC_KEY, "api.anthropic.com:443")),
            ),
            (
                Harness::OpenCode,
                "claude-opus-4-6",
                AuthProvider::ApiKey,
                &SandboxAuth::ApiKey,
                inference(Some(ANTHROPIC_KEY), None, Some(OPENAI_KEY), None),
                Some((Anthropic, ANTHROPIC_KEY, "api.anthropic.com:443")),
            ),
            (
                Harness::Pi,
                "gpt-5.6-sol",
                AuthProvider::ApiKey,
                &SandboxAuth::ApiKey,
                inference(Some(ANTHROPIC_KEY), None, Some(OPENAI_KEY), None),
                Some((OpenAi, OPENAI_KEY, "api.openai.com:443")),
            ),
            (
                Harness::OpenCode,
                "rits/zai-org/glm-5-3",
                AuthProvider::ApiKey,
                &SandboxAuth::ApiKey,
                inference(Some(ANTHROPIC_KEY), None, None, vllm),
                None,
            ),
        ];
        for (harness, model, auth, sandbox_auth, inference, want) in &cases {
            let agent = agent(*harness, model, &codex);
            let got = InferenceKey::resolve(*auth, inference, sandbox_auth, &agent).unwrap();
            let got = got.map(|k| {
                (
                    k.var,
                    k.value,
                    format!("{}:{}", k.endpoint.host, k.endpoint.port),
                )
            });
            let want = want.map(|(var, value, at)| (var, value, at.to_string()));
            assert_eq!(got, want, "{harness:?} {auth:?} {model}");
        }
    }

    #[test]
    fn a_key_binds_only_to_an_exactly_allowlisted_endpoint_the_proxy_inspects() {
        let key = InferenceKey {
            var: provider::InferenceKeyVar::Anthropic,
            value: ANTHROPIC_KEY,
            endpoint: "api.anthropic.com:443:full".parse().unwrap(),
        };
        let allow = |specs: &[&str]| specs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let binding = key
            .binding(
                &allow(&["github.com:443:full", "api.anthropic.com:443:read-write"]),
                &[],
            )
            .expect("allowlisted");
        assert_eq!(binding.host, "api.anthropic.com");
        assert_eq!(binding.port, 443);
        assert_eq!(binding.provider, provider::ANTHROPIC_KEY_PROVIDER_NAME);
        let not_allowlisted = Err(InferenceKeyError::NotAllowlisted {
            endpoint: "api.anthropic.com:443".into(),
        });
        for endpoints in [
            allow(&[]),
            allow(&["*.anthropic.com:443:full"]),
            allow(&["api.anthropic.com:8443:full"]),
        ] {
            assert_eq!(
                key.binding(&endpoints, &[]).map(|b| b.provider),
                not_allowlisted.clone(),
                "{endpoints:?}"
            );
        }
        assert_eq!(
            key.binding(
                &allow(&["api.anthropic.com:443:full"]),
                &allow(&["api.anthropic.com:443"])
            )
            .map(|b| b.provider),
            Err(InferenceKeyError::TlsSkipped {
                endpoint: "api.anthropic.com:443".into(),
            })
        );
        assert!(
            key.binding(
                &allow(&["api.anthropic.com:443:full"]),
                &allow(&["registry.internal:443"])
            )
            .is_ok()
        );
    }

    #[test]
    fn no_seeded_file_carries_a_real_key_for_any_harness() {
        let codex = crate::manifest::agent::CodexCfg::default();
        let inference = inference(
            Some(ANTHROPIC_KEY),
            Some("https://claude.corp/v1"),
            Some(OPENAI_KEY),
            Some("http://vllm.internal:8000/v1"),
        );
        let servers = [McpServer {
            name: "jira",
            url: "http://host.openshell.internal:8850/mcp",
            token: Some(PLACEHOLDER),
        }];
        for (harness, _, sandbox_auth) in keyed_turns() {
            let agent = agent(harness, "claude-opus-4-6", &codex);
            for issued in [Some(PLACEHOLDER.to_string()), None] {
                let seeds = backend(harness).seed_files(
                    &agent,
                    &servers,
                    &sandbox_auth.seeded(issued.clone()),
                    &inference,
                );
                for seed in &seeds {
                    assert_no_real_key(&seed.content);
                }
                if harness == Harness::Codex && issued.is_some() {
                    let auth = seeds
                        .iter()
                        .find(|s| s.dest == crate::agent::harness::codex::AUTH)
                        .expect("codex seeds auth.json");
                    assert!(auth.content.contains(PLACEHOLDER), "{}", auth.content);
                }
            }
        }
    }

    #[test]
    fn a_failure_never_carries_a_registered_secret() {
        let redactor = Redactor::default();
        redactor.add(OPENAI_KEY);
        let orchestration = masked(
            TurnFailure::Orchestration {
                cause: TransportCause::Other,
                message: format!("openshell seed upload failed: {OPENAI_KEY}"),
            },
            &redactor,
        );
        let wedged = masked(
            TurnFailure::Stopped(StopReason::Wedged(crate::agent::tool_chain::Wedged {
                calls: vec![format!(
                    "Bash `$ curl -H 'Authorization: Bearer {OPENAI_KEY}'`"
                )],
                repeats: 25,
            })),
            &redactor,
        );
        let spawn = masked(TurnFailure::Spawn(OPENAI_KEY.into()), &redactor);
        for failure in [orchestration, wedged, spawn] {
            let shown = format!("{failure} {failure:?}");
            assert_no_real_key(&shown);
            assert!(shown.contains(crucible_harness::redact::MASK), "{shown}");
        }
    }
}
