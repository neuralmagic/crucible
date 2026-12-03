//! One bounded chat call to a resolved model provider, and the genai target plumbing every
//! controller-side model call shares. The tier ranker and the watchdog's repair turn are the
//! callers; neither runs an agent or a subprocess.
//!
//! A provider is reached through the same [`ResolvedDispatch`] chain a run would use: Vertex on
//! the deployment's ADC, or a registered endpoint with a key read through the delivery path. A
//! key never reaches a Debug string.

#![allow(clippy::disallowed_macros)]

use crate::client::Db;
use crate::config::ControllerCfg;
use crate::playbooks::providers::{InferenceProtocol, ProviderKind, ResolvedDispatch};
use anyhow::{Context, Result, bail};
use genai::adapter::AdapterKind;
use genai::chat::{ChatOptions, ChatRequest};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ModelIden, ServiceTarget};

/// Vertex needs a `cloud-platform`-scoped OAuth2 access token (matches
/// `crucible::openshell::provider::mint_vertex_token`'s scope).
const VERTEX_SCOPES: &[&str] = &["https://www.googleapis.com/auth/cloud-platform"];

/// Where one call goes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// Vertex on the deployment's ADC. `model` is handed to genai as-is, so the ambient
    /// `vertex::`-namespaced string and a registered bare model ID both work.
    Vertex { model: String },
    /// Any adapter reached with a static key at a known base.
    Keyed {
        adapter: AdapterKind,
        base: String,
        key: String,
        model: String,
    },
}

impl Target {
    /// The model string the call addresses.
    pub(crate) fn model(&self) -> &str {
        match self {
            Target::Vertex { model } | Target::Keyed { model, .. } => model,
        }
    }
}

/// Never prints the key.
impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Vertex { model } => f.debug_struct("Vertex").field("model", model).finish(),
            Target::Keyed {
                adapter,
                base,
                model,
                ..
            } => f
                .debug_struct("Keyed")
                .field("adapter", adapter)
                .field("base", base)
                .field("model", model)
                .finish(),
        }
    }
}

/// One entry of a provider chain: what to call, and the name failures are reported under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub label: String,
    pub target: Target,
}

/// The adapter and base URL a provider is reached at, or `None` for Vertex, which is reached
/// through ADC rather than a base and a key.
pub(crate) fn keyed_route(dispatch: &ResolvedDispatch) -> Result<Option<(AdapterKind, String)>> {
    let provider = &dispatch.provider;
    Ok(Some(match provider.kind {
        ProviderKind::Vertex => return Ok(None),
        ProviderKind::Anthropic => (
            AdapterKind::Anthropic,
            "https://api.anthropic.com/v1/".to_string(),
        ),
        ProviderKind::OpenAi => (
            AdapterKind::OpenAI,
            "https://api.openai.com/v1/".to_string(),
        ),
        ProviderKind::Custom => {
            let endpoint = provider
                .endpoint
                .as_ref()
                .with_context(|| format!("custom provider {} has no endpoint", provider.id))?;
            match endpoint.protocol {
                InferenceProtocol::Messages => (
                    AdapterKind::Anthropic,
                    format!("{}v1/", custom_base(&endpoint.url)),
                ),
                InferenceProtocol::ChatCompletions => {
                    (AdapterKind::OpenAI, custom_base(&endpoint.url))
                }
                InferenceProtocol::Responses => {
                    (AdapterKind::OpenAIResp, custom_base(&endpoint.url))
                }
                InferenceProtocol::SystemOne | InferenceProtocol::Decisions => bail!(
                    "custom provider {} speaks {}, which a chat call cannot use",
                    provider.id,
                    endpoint.protocol.as_str()
                ),
            }
        }
    }))
}

/// The key a provider's registered secret holds, read through the same path a pod's delivery
/// takes. Empty for a provider that names no secret (an unauthenticated in-cluster endpoint
/// ignores the header).
pub(crate) async fn provider_key(
    db: &Db,
    cfg: &ControllerCfg,
    dispatch: &ResolvedDispatch,
) -> Result<String> {
    let key = crate::secrets::deliver::model_key(
        db.pool(),
        cfg.secret_provider.as_ref(),
        &dispatch.inference(),
    )
    .await?
    .map_err(|refusal| anyhow::anyhow!("{refusal}"))?;
    Ok(key.unwrap_or_default())
}

/// Resolve one chain entry into a callable candidate.
pub(crate) async fn candidate(
    db: &Db,
    cfg: &ControllerCfg,
    dispatch: &ResolvedDispatch,
) -> Result<Candidate> {
    let label = format!("{}/{}", dispatch.provider.id, dispatch.model);
    let target = match keyed_route(dispatch)? {
        None => Target::Vertex {
            model: dispatch.model.clone(),
        },
        Some((adapter, base)) => Target::Keyed {
            adapter,
            base,
            key: provider_key(db, cfg, dispatch).await?,
            model: dispatch.model.clone(),
        },
    };
    Ok(Candidate { label, target })
}

/// Run one prompt through genai's `exec_chat` and return the model's raw text response plus the
/// response's self-reported cost, if its raw `usage` object carried one. The raw body is captured
/// because genai's normalized `Usage` is token counts only — the `usage.cost`/`cost_usd` some
/// OpenAI-compatible servers report never survives normalization.
pub(crate) async fn chat_once(
    target: &Target,
    prompt: &str,
    options: &ChatOptions,
) -> Result<(String, Option<f64>)> {
    let model = target.model().to_string();
    type TargetFuture = std::pin::Pin<
        Box<dyn std::future::Future<Output = genai::resolver::Result<ServiceTarget>> + Send>,
    >;
    let resolved = target.clone();
    let client = Client::builder()
        .with_service_target_resolver(ServiceTargetResolver::from_resolver_async_fn(
            move |requested: ServiceTarget| -> TargetFuture {
                Box::pin(resolve_target(resolved.clone(), requested))
            },
        ))
        .build()
        .context("building the genai client")?;
    let res = client
        .exec_chat(&*model, ChatRequest::from_user(prompt), Some(options))
        .await
        .with_context(|| format!("chat call via genai (model `{model}`)"))?;
    let envelope_cost = res.captured_raw_body.as_ref().and_then(extract_usage_cost);
    let text = res
        .first_text()
        .with_context(|| format!("no text content in the model response: {res:?}"))?
        .to_string();
    Ok((text, envelope_cost))
}

/// Map a target onto genai's [`ServiceTarget`], minting a Vertex token only for a Vertex target.
async fn resolve_target(
    target: Target,
    requested: ServiceTarget,
) -> genai::resolver::Result<ServiceTarget> {
    match target {
        Target::Keyed {
            adapter,
            base,
            key,
            model,
        } => Ok(ServiceTarget {
            endpoint: Endpoint::from_owned(base),
            auth: AuthData::from_single(key),
            model: ModelIden::new(adapter, model),
        }),
        Target::Vertex { .. } => {
            let token = mint_vertex_token()
                .await
                .map_err(|e| genai::resolver::Error::Custom(format!("{e:#}")))?;
            Ok(ServiceTarget {
                endpoint: Endpoint::from_owned(vertex_base(&vertex_project(), &vertex_region())),
                auth: AuthData::from_single(token),
                model: ModelIden::new(AdapterKind::Vertex, requested.model.model_name),
            })
        }
    }
}

/// The Vertex AI base URL for a project/region. `global` uses the un-prefixed host (Google's
/// convention, and genai's); any other region uses the region-prefixed one. Trailing slash
/// because genai's adapters `Url::join` their path suffix onto the base.
pub(crate) fn vertex_base(project: &str, region: &str) -> String {
    if region == "global" {
        format!("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/")
    } else {
        format!(
            "https://{region}-aiplatform.googleapis.com/v1/projects/{project}/locations/{region}/"
        )
    }
}

/// Normalize a registered endpoint into a genai endpoint base. genai's adapters append their path
/// (`chat/completions`, `messages`) with `Url::join`, whose RFC 3986 semantics *replace* the last
/// path segment unless the base ends in `/` — so `http://vllm:8000/v1` would silently become
/// `http://vllm:8000/chat/completions` without this.
pub(crate) fn custom_base(url: &str) -> String {
    format!("{}/", url.trim_end_matches('/'))
}

/// The Vertex project the deployment runs against (the same env the engine's headless turns use).
pub(crate) fn vertex_project() -> String {
    std::env::var("ANTHROPIC_VERTEX_PROJECT_ID").unwrap_or_default()
}

/// The Vertex region the deployment runs against.
pub(crate) fn vertex_region() -> String {
    std::env::var("CLOUD_ML_REGION").unwrap_or_else(|_| "global".to_string())
}

/// Mint a `cloud-platform`-scoped Vertex access token from ADC (genai's vertex adapter expects
/// a pre-minted bearer; it does not resolve ADC itself).
async fn mint_vertex_token() -> Result<String> {
    let provider = gcp_auth::provider().await.context(
        "resolve GCP ADC for the controller's model call (run `gcloud auth application-default \
         login`, or set GOOGLE_APPLICATION_CREDENTIALS to a service-account key)",
    )?;
    let token = provider
        .token(VERTEX_SCOPES)
        .await
        .context("mint a cloud-platform-scoped Vertex access token")?;
    Ok(token.as_str().to_string())
}

/// A USD cost from the response's `usage` object, if the server reports one (`usage.cost` or
/// `usage.cost_usd`).
pub(crate) fn extract_usage_cost(payload: &serde_json::Value) -> Option<f64> {
    let usage = payload.get("usage")?;
    usage
        .get("cost_usd")
        .and_then(|c| c.as_f64())
        .or_else(|| usage.get("cost").and_then(|c| c.as_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_usage_cost_reads_cost_usd_or_cost() {
        let with_cost = serde_json::json!({"usage": {"prompt_tokens": 10, "cost": 0.02}});
        assert_eq!(extract_usage_cost(&with_cost), Some(0.02));
        let tokens_only =
            serde_json::json!({"usage": {"prompt_tokens": 10, "completion_tokens": 5}});
        assert_eq!(extract_usage_cost(&tokens_only), None);
        assert_eq!(extract_usage_cost(&serde_json::json!({})), None);
    }

    #[test]
    fn vertex_base_prefixes_the_region_except_global() {
        assert_eq!(
            vertex_base("proj-x", "us-east5"),
            "https://us-east5-aiplatform.googleapis.com/v1/projects/proj-x/locations/us-east5/"
        );
        assert_eq!(
            vertex_base("proj-x", "global"),
            "https://aiplatform.googleapis.com/v1/projects/proj-x/locations/global/"
        );
    }

    #[test]
    fn custom_base_always_ends_with_one_slash() {
        // genai `Url::join`s `chat/completions` onto the base; without the trailing slash the
        // `/v1` segment would be silently replaced.
        assert_eq!(
            custom_base("http://vllm.local:8000/v1"),
            "http://vllm.local:8000/v1/"
        );
        assert_eq!(
            custom_base("http://vllm.local:8000/v1/"),
            "http://vllm.local:8000/v1/"
        );
        assert_eq!(
            custom_base("http://127.0.0.1:9999"),
            "http://127.0.0.1:9999/"
        );
    }

    #[test]
    fn target_debug_never_prints_the_key() {
        let t = Target::Keyed {
            adapter: AdapterKind::Anthropic,
            base: "https://gw/v1/".to_string(),
            key: "sk-secret".to_string(),
            model: "m".to_string(),
        };
        assert!(!format!("{t:?}").contains("sk-secret"));
    }
}
