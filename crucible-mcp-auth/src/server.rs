//! Bearer-token validation and the MCP authorization challenges (MCP 2026-07-28, RFC 6750,
//! RFC 9728).
//!
//! | Outcome                         | Status | `WWW-Authenticate`                                   |
//! |---------------------------------|--------|------------------------------------------------------|
//! | no `Authorization: Bearer`      | 401    | `Bearer resource_metadata=".." , scope=".."`          |
//! | bad signature / iss / aud / exp | 401    | `Bearer error="invalid_token", resource_metadata=".."` |
//! | valid but missing a scope       | 403    | `Bearer error="insufficient_scope", scope=".."`       |

use crate::jwks::Jwks;
use crate::principal::{Callers, Principal};
use crate::verify::{TokenError, Verifier, unverified_claims, unverified_issuer};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use std::path::PathBuf;
use std::sync::Arc;
use url::Url;

/// An authorization server whose access tokens this server accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedIssuer {
    /// Tokens must carry exactly this `iss`.
    pub issuer: String,
    /// Where to fetch the issuer's signing keys.
    pub jwks_uri: Url,
    pub callers: Callers,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TrustedIssuerError {
    #[error("issuer {0:?} is not <issuer>=<jwks uri>")]
    Shape(String),
    #[error("issuer {issuer:?} is not a URL: {source}")]
    Issuer {
        issuer: String,
        source: url::ParseError,
    },
    #[error("JWKS URI {uri:?} is not a URL: {source}")]
    Jwks {
        uri: String,
        source: url::ParseError,
    },
}

impl TrustedIssuer {
    /// `<issuer>=<jwks uri>` for an issuer of `callers` tokens, the issuer kept verbatim. The
    /// issuer may not contain `=`; the JWKS URI may.
    pub fn parse(arg: &str, callers: Callers) -> Result<Self, TrustedIssuerError> {
        let (issuer, jwks_uri) = arg
            .split_once('=')
            .ok_or_else(|| TrustedIssuerError::Shape(arg.to_string()))?;
        Url::parse(issuer).map_err(|source| TrustedIssuerError::Issuer {
            issuer: issuer.to_string(),
            source,
        })?;
        let jwks_uri = Url::parse(jwks_uri).map_err(|source| TrustedIssuerError::Jwks {
            uri: jwks_uri.to_string(),
            source,
        })?;
        Ok(Self {
            issuer: issuer.to_string(),
            jwks_uri,
            callers,
        })
    }

    /// [`Self::parse`] for an issuer of run tokens.
    pub fn runs(arg: &str) -> Result<Self, TrustedIssuerError> {
        Self::parse(arg, Callers::Runs)
    }

    /// [`Self::parse`] for an issuer of people's tokens.
    pub fn people(arg: &str) -> Result<Self, TrustedIssuerError> {
        Self::parse(arg, Callers::People)
    }
}

/// How key sets are fetched. Plain http is accepted only for loopback hosts unless
/// `insecure_http` is set, since whoever can answer the JWKS fetch can mint accepted tokens.
#[derive(Debug, Clone, Default)]
pub struct JwksTls {
    /// PEM bundle of CAs trusted for JWKS hosts, beside the platform roots.
    pub ca_bundle: Option<PathBuf>,
    pub insecure_http: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error(
        "JWKS URI {uri} is plain http to a non-loopback host; serve it over https (trusting a private CA with a CA bundle) or allow insecure http explicitly"
    )]
    InsecureJwks { uri: Url },
    #[error("reading the JWKS CA bundle {path}: {source}")]
    CaRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the JWKS CA bundle {path} holds no usable certificate: {source}")]
    CaParse {
        path: PathBuf,
        #[source]
        source: reqwest::Error,
    },
    #[error("building the JWKS client: {0}")]
    Client(#[source] reqwest::Error),
}

#[derive(Debug, Clone)]
pub struct ResourceServerConfig {
    /// Each issuer is verified against its own JWKS; a token's `iss` picks which.
    pub issuers: Vec<TrustedIssuer>,
    /// This server's canonical URIs (RFC 8707 resource indicators), one per way clients reach
    /// it (Service DNS, Route). A token must name at least one in `aud`.
    pub resources: Vec<Url>,
    /// Scopes every request needs, before any per-tool requirement.
    pub required_scopes: Vec<String>,
    /// Advertised in the protected-resource metadata.
    pub scopes_supported: Vec<String>,
    pub resource_name: Option<String>,
    /// The cluster this server acts on. When set, a token's `kube_cluster` must name it, so a
    /// token minted for the same URL on another cluster is refused.
    pub cluster: Option<String>,
}

pub struct ResourceServer {
    config: ResourceServerConfig,
    issuers: Vec<Issuer>,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("no bearer token")]
    Missing,
    #[error("bearer token not recognized")]
    Unrecognized,
    #[error(transparent)]
    Invalid(#[from] TokenError),
    #[error("token lacks scope {}", missing.join(" "))]
    InsufficientScope { missing: Vec<String> },
}

impl AuthError {
    /// What the caller is told. The specific reason is logged, never returned: it can describe the
    /// server's keys and issuers to whoever probes it.
    pub fn public_description(&self) -> &'static str {
        match self {
            Self::Missing => "a bearer token is required",
            Self::Unrecognized | Self::Invalid(_) => "the access token is invalid or expired",
            Self::InsufficientScope { .. } => "the access token lacks a required scope",
        }
    }
}

/// A trusted issuer's verifier and the kind of caller its tokens stand for.
struct Issuer {
    verifier: Verifier,
    callers: Callers,
}

impl ResourceServer {
    /// A server fetching each issuer's keys over `tls`, without following redirects.
    pub fn new(config: ResourceServerConfig, tls: &JwksTls) -> Result<Self, SetupError> {
        for trusted in &config.issuers {
            if trusted.jwks_uri.scheme() == "https" || is_loopback(&trusted.jwks_uri) {
                continue;
            }
            if !tls.insecure_http {
                return Err(SetupError::InsecureJwks {
                    uri: trusted.jwks_uri.clone(),
                });
            }
            tracing::warn!(issuer = %trusted.issuer, jwks_uri = %trusted.jwks_uri,
                "fetching signing keys over plain http: anyone on that path can mint accepted tokens");
        }
        let http = jwks_client(tls)?;
        Ok(Self::with_jwks(config, |trusted| {
            Jwks::new(http.clone(), trusted.jwks_uri.clone())
        }))
    }

    /// A server whose key sets `jwks` builds, one per configured issuer.
    ///
    /// An issuer trusted for runs is the crucible controller, which types every access token it
    /// mints, so every token under its `iss` must carry `typ: at+jwt`, a person's included. An
    /// issuer trusted only for people (an OIDC realm) is not held to it.
    pub fn with_jwks(config: ResourceServerConfig, jwks: impl Fn(&TrustedIssuer) -> Jwks) -> Self {
        let mints_run_tokens = |issuer: &str| {
            config
                .issuers
                .iter()
                .any(|t| t.issuer == issuer && t.callers == Callers::Runs)
        };
        let issuers = config
            .issuers
            .iter()
            .map(|trusted| {
                let verifier = Verifier::new(trusted.issuer.clone(), jwks(trusted));
                Issuer {
                    verifier: match mints_run_tokens(&trusted.issuer) {
                        true => verifier.typed_access_tokens(),
                        false => verifier,
                    },
                    callers: trusted.callers,
                }
            })
            .collect();
        Self { config, issuers }
    }

    pub fn config(&self) -> &ResourceServerConfig {
        &self.config
    }

    /// Validate a compact JWS access token and return its principal. An issuer trusted for both
    /// runs and people speaks for a run in a token carrying `act` (the sandbox presenting it),
    /// and for a person otherwise.
    pub async fn validate(&self, token: &str) -> Result<Principal, TokenError> {
        let issuer = unverified_issuer(token)?;
        let mut matching = self
            .issuers
            .iter()
            .filter(|i| i.verifier.issuer() == issuer);
        let first = matching
            .next()
            .ok_or_else(|| TokenError::UnknownIssuer(issuer.clone()))?;
        let trusted = match matching.next() {
            None => first,
            Some(second) => {
                let presented = match unverified_claims(token)?.contains_key("act") {
                    true => Callers::Runs,
                    false => Callers::People,
                };
                [first, second]
                    .into_iter()
                    .find(|i| i.callers == presented)
                    .unwrap_or(first)
            }
        };
        let audiences: Vec<&str> = self.config.resources.iter().map(Url::as_str).collect();
        let claims = trusted.verifier.verify(token, &audiences).await?;
        if let Some(expected) = &self.config.cluster {
            let presented = claims
                .get("kube_cluster")
                .and_then(serde_json::Value::as_str);
            if presented != Some(expected.as_str()) {
                return Err(TokenError::Cluster {
                    expected: expected.clone(),
                    presented: presented.map(str::to_string),
                });
            }
        }
        Ok(Principal::from_claims(claims, trusted.callers)?)
    }

    /// The bearer token's principal, with the server-wide scopes checked.
    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<Principal, AuthError> {
        let token = bearer_token(headers).ok_or(AuthError::Missing)?;
        let principal = self.validate(token).await?;
        self.require_scopes(&principal, &self.config.required_scopes)?;
        Ok(principal)
    }

    pub fn require_scopes(
        &self,
        principal: &Principal,
        required: &[String],
    ) -> Result<(), AuthError> {
        let missing = principal.missing_scopes(required);
        if missing.is_empty() {
            return Ok(());
        }
        Err(AuthError::InsufficientScope {
            missing: missing.into_iter().map(str::to_string).collect(),
        })
    }

    /// The configured resource the request addressed, matched on its `Host` header. Never
    /// derived from the header itself, so a forged Host cannot steer clients elsewhere.
    pub fn resource_for(&self, headers: &HeaderMap) -> Option<&Url> {
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
        let by_host = host.and_then(|host| {
            self.config
                .resources
                .iter()
                .find(|r| authority(r).eq_ignore_ascii_case(host))
        });
        by_host.or_else(|| self.config.resources.first())
    }

    /// The RFC 9728 metadata URL for `resource`: the well-known path inserted before the
    /// resource's own path.
    pub fn metadata_url(resource: &Url) -> Url {
        let mut url = resource.clone();
        let path = resource.path().trim_end_matches('/');
        url.set_path(&format!("/.well-known/oauth-protected-resource{path}"));
        url.set_query(None);
        url.set_fragment(None);
        url
    }

    /// The 401/403 response for `error`, its challenge pointing at this server's metadata.
    pub fn challenge(&self, headers: &HeaderMap, error: &AuthError) -> Response {
        let metadata = self.resource_for(headers).map(Self::metadata_url);
        let mut params: Vec<(&str, String)> = Vec::new();
        let (status, code) = match error {
            AuthError::Missing => (StatusCode::UNAUTHORIZED, None),
            AuthError::Invalid(_) | AuthError::Unrecognized => {
                (StatusCode::UNAUTHORIZED, Some("invalid_token"))
            }
            AuthError::InsufficientScope { .. } => {
                (StatusCode::FORBIDDEN, Some("insufficient_scope"))
            }
        };
        if let Some(code) = code {
            params.push(("error", code.to_string()));
            params.push(("error_description", error.public_description().to_string()));
        }
        if let Some(url) = &metadata {
            params.push(("resource_metadata", url.to_string()));
        }
        let scope = match error {
            AuthError::InsufficientScope { missing } => missing.join(" "),
            _ => self.config.required_scopes.join(" "),
        };
        if !scope.is_empty() {
            params.push(("scope", scope));
        }
        let challenge = format!(
            "Bearer {}",
            params
                .iter()
                .map(|(k, v)| format!("{k}=\"{}\"", quoted(v)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let body = serde_json::json!({
            "error": code.unwrap_or("unauthorized"),
            "error_description": error.public_description(),
        });
        let mut response = (status, axum::Json(body)).into_response();
        if let Ok(value) = HeaderValue::from_str(&challenge) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }
}

/// Middleware: refuse requests without a valid bearer token, otherwise put the [`Principal`] in
/// the request extensions, where rmcp hands it to tool handlers inside `http::request::Parts`.
pub async fn require_bearer(
    State(server): State<Arc<ResourceServer>>,
    mut req: Request,
    next: Next,
) -> Response {
    match server.authenticate(req.headers()).await {
        Ok(principal) => {
            tracing::debug!(sub = %principal.subject, presenter = principal.presenter(), "bearer accepted");
            req.extensions_mut().insert(principal);
            next.run(req).await
        }
        Err(error) => {
            tracing::info!(%error, "bearer refused");
            server.challenge(req.headers(), &error)
        }
    }
}

/// The HTTP client key sets are fetched with: bounded timeouts, no redirects, and `tls`'s CA
/// bundle trusted beside the platform roots.
pub fn jwks_client(tls: &JwksTls) -> Result<reqwest::Client, SetupError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(path) = &tls.ca_bundle {
        let pem = std::fs::read(path).map_err(|source| SetupError::CaRead {
            path: path.clone(),
            source,
        })?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|source| SetupError::CaParse {
                path: path.clone(),
                source,
            })?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().map_err(SetupError::Client)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// The token in `Authorization: Bearer <token>`, scheme matched case-insensitively.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn authority(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        _ => String::new(),
    }
}

/// RFC 7230 quoted-string content: backslash-escape `"` and `\`, drop control characters.
fn quoted(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(|c| match c {
            '"' | '\\' => vec!['\\', c],
            c => vec![c],
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::jwks::JwksError;
    use crate::server::*;
    use crate::testing::{self, JwksServer, jwk, run_claims, sign};
    use axum::body::{Body, to_bytes};
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use serde_json::json;
    use serde_json::{Map, Value};
    use std::time::Duration;
    use tower::ServiceExt;

    const LONG: Duration = Duration::from_secs(600);

    fn bearer(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        h
    }

    async fn server_with(keys: Vec<Value>) -> (JwksServer, ResourceServer) {
        crucible_crypto::jwt::install_default();
        let jwks = JwksServer::start(keys).await;
        let rs = testing::resource_server(&jwks, LONG, Duration::ZERO);
        (jwks, rs)
    }

    fn with(claims: Value, edit: impl FnOnce(&mut Map<String, Value>)) -> Value {
        let mut claims = claims;
        edit(claims.as_object_mut().unwrap());
        claims
    }

    #[tokio::test]
    async fn a_realm_token_yields_the_delegated_principal() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let p = rs
            .authenticate(&bearer(&sign("a", &run_claims())))
            .await
            .unwrap();
        assert_eq!(p.subject, "alice");
        assert_eq!(
            p.presenter(),
            "spiffe://example.crucible/openshell/sandbox/auth-spike"
        );
        assert_eq!(p.namespace.as_deref(), Some("team-e2e"));
        assert_eq!(p.claims["queues"], json!(["crucible-e2e"]));
    }

    /// A server bound to a cluster takes only tokens naming it in `kube_cluster`.
    #[tokio::test]
    async fn a_server_bound_to_a_cluster_refuses_tokens_for_another() {
        let jwks = JwksServer::start(vec![jwk("a")]).await;
        let mut config = testing::config(jwks.url.clone());
        config.cluster = Some("spoke-a".into());
        let rs = ResourceServer::with_jwks(config, |t| {
            crate::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
                .with_timing(LONG, Duration::ZERO)
        });
        let for_cluster = |cluster: Option<&str>| {
            with(run_claims(), |c| match cluster {
                Some(cluster) => {
                    c.insert("kube_cluster".into(), json!(cluster));
                }
                None => {
                    c.remove("kube_cluster");
                }
            })
        };
        rs.validate(&sign("a", &for_cluster(Some("spoke-a"))))
            .await
            .unwrap();
        for other in [Some("spoke-b"), None] {
            assert!(
                matches!(
                    rs.validate(&sign("a", &for_cluster(other))).await,
                    Err(TokenError::Cluster { .. })
                ),
                "{other:?}"
            );
        }
        let (_jwks, unbound) = server_with(vec![jwk("a")]).await;
        unbound
            .validate(&sign("a", &for_cluster(Some("spoke-b"))))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn one_matching_audience_is_enough() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let claims = with(run_claims(), |c| {
            c.insert("aud".into(), json!(testing::RESOURCE_ROUTE));
        });
        rs.validate(&sign("a", &claims)).await.unwrap();
    }

    #[tokio::test]
    async fn tokens_failing_any_registered_claim_are_invalid() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let cases: Vec<(&str, Value)> = vec![
            (
                "other issuer",
                with(run_claims(), |c| {
                    c.insert("iss".into(), json!("https://evil.example/realms/crucible"));
                }),
            ),
            (
                "other audience",
                with(run_claims(), |c| {
                    c.insert("aud".into(), json!("https://other.example/mcp"));
                }),
            ),
            (
                "no audience",
                with(run_claims(), |c| {
                    c.remove("aud");
                }),
            ),
            (
                "expired",
                with(run_claims(), |c| {
                    c.insert("exp".into(), json!(testing::now() - 120));
                }),
            ),
            (
                "no exp",
                with(run_claims(), |c| {
                    c.remove("exp");
                }),
            ),
            (
                "not yet valid",
                with(run_claims(), |c| {
                    c.insert("nbf".into(), json!(testing::now() + 600));
                }),
            ),
            (
                "no sub",
                with(run_claims(), |c| {
                    c.remove("sub");
                }),
            ),
            (
                "bad act",
                with(run_claims(), |c| {
                    c.insert("act".into(), json!({"iss": "x"}));
                }),
            ),
        ];
        for (what, claims) in cases {
            let err = rs
                .authenticate(&bearer(&sign("a", &claims)))
                .await
                .unwrap_err();
            assert!(matches!(err, AuthError::Invalid(_)), "{what}: {err}");
        }
    }

    #[tokio::test]
    async fn a_token_signed_by_an_unpublished_key_is_refused() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("key-a".into());
        header.typ = Some(crate::verify::ACCESS_TOKEN_TYP.into());
        let forged =
            jsonwebtoken::encode(&header, &run_claims(), &testing::signing_key("b")).unwrap();
        let err = rs.validate(&forged).await.unwrap_err();
        assert!(matches!(err, TokenError::Rejected(_)), "{err}");
    }

    #[tokio::test]
    async fn symmetric_and_unsigned_algorithms_are_refused_before_key_lookup() {
        let (jwks, rs) = server_with(vec![jwk("a")]).await;
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("key-a".into());
        let n = jwk("a")["n"].as_str().unwrap().to_string();
        let confused = jsonwebtoken::encode(
            &header,
            &run_claims(),
            &EncodingKey::from_secret(n.as_bytes()),
        )
        .unwrap();
        assert!(matches!(
            rs.validate(&confused).await,
            Err(TokenError::Algorithm(Algorithm::HS256))
        ));
        let none = format!(
            "{}.{}.",
            b64(&json!({"alg": "none", "kid": "key-a"})),
            b64(&run_claims())
        );
        assert!(matches!(
            rs.validate(&none).await,
            Err(TokenError::Malformed(_))
        ));
        assert_eq!(jwks.fetches(), 0);
    }

    fn b64(v: &Value) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
    }

    #[tokio::test]
    async fn a_token_without_kid_is_refused() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let token = jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &run_claims(),
            &testing::signing_key("a"),
        )
        .unwrap();
        assert!(matches!(rs.validate(&token).await, Err(TokenError::NoKid)));
    }

    #[tokio::test]
    async fn a_key_pinned_to_one_algorithm_refuses_another() {
        let mut pinned = jwk("a");
        pinned["alg"] = json!("RS512");
        let (_jwks, rs) = server_with(vec![pinned]).await;
        let err = rs.validate(&sign("a", &run_claims())).await.unwrap_err();
        assert!(
            matches!(
                err,
                TokenError::AlgorithmMismatch {
                    token: Algorithm::RS256,
                    key: Algorithm::RS512
                }
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_rotated_key_is_picked_up_on_first_sight() {
        let (jwks, rs) = server_with(vec![jwk("a")]).await;
        rs.validate(&sign("a", &run_claims())).await.unwrap();
        *jwks.keys.write().await = vec![jwk("a"), jwk("b")];
        rs.validate(&sign("b", &run_claims())).await.unwrap();
        assert_eq!(jwks.fetches(), 2);
        rs.validate(&sign("b", &run_claims())).await.unwrap();
        assert_eq!(jwks.fetches(), 2, "known kids are served from cache");
    }

    #[tokio::test]
    async fn unknown_kids_refetch_at_most_once_per_interval() {
        let jwks = JwksServer::start(vec![jwk("a")]).await;
        let rs = testing::resource_server(&jwks, LONG, Duration::from_secs(60));
        rs.validate(&sign("a", &run_claims())).await.unwrap();
        for _ in 0..5 {
            let err = rs.validate(&sign("b", &run_claims())).await.unwrap_err();
            assert!(
                matches!(err, TokenError::Key(JwksError::UnknownKid(_))),
                "{err}"
            );
        }
        assert_eq!(jwks.fetches(), 1);
    }

    #[tokio::test]
    async fn a_key_the_issuer_dropped_is_refused_on_the_refetch_that_drops_it() {
        let jwks = JwksServer::start(vec![jwk("a"), jwk("b")]).await;
        let rs = testing::resource_server(&jwks, Duration::ZERO, Duration::ZERO);
        rs.validate(&sign("a", &run_claims())).await.unwrap();
        *jwks.keys.write().await = vec![jwk("b")];
        let err = rs.validate(&sign("a", &run_claims())).await.unwrap_err();
        assert!(
            matches!(err, TokenError::Key(JwksError::UnknownKid(_))),
            "{err}"
        );
        rs.validate(&sign("b", &run_claims())).await.unwrap();
    }

    #[tokio::test]
    async fn an_issuer_outage_keeps_cached_keys_and_fails_closed_on_new_ones() {
        let jwks = JwksServer::start(vec![jwk("a")]).await;
        let rs = testing::resource_server(&jwks, Duration::ZERO, Duration::ZERO);
        rs.validate(&sign("a", &run_claims())).await.unwrap();
        jwks.down.store(true, std::sync::atomic::Ordering::SeqCst);
        rs.validate(&sign("a", &run_claims())).await.unwrap();
        let err = rs.validate(&sign("b", &run_claims())).await.unwrap_err();
        assert!(
            matches!(err, TokenError::Key(JwksError::Fetch { .. })),
            "{err}"
        );
    }

    const CONTROLLER: &str = "http://crucible-controller.crucible-system.svc:8080";

    fn realm_and_controller(realm: &JwksServer, controller: &JwksServer) -> ResourceServer {
        let mut cfg = testing::config(realm.url.clone());
        cfg.issuers.push(TrustedIssuer {
            issuer: CONTROLLER.to_string(),
            jwks_uri: controller.url.clone(),
            callers: Callers::Runs,
        });
        ResourceServer::with_jwks(cfg, |t| {
            Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
        })
    }

    fn from_controller() -> Value {
        with(run_claims(), |c| {
            c.insert("iss".into(), json!(CONTROLLER));
        })
    }

    #[tokio::test]
    async fn each_issuer_is_verified_against_its_own_keys() {
        let realm = JwksServer::start(vec![jwk("a")]).await;
        let controller = JwksServer::start(vec![jwk("b")]).await;
        let rs = realm_and_controller(&realm, &controller);
        rs.validate(&sign("a", &run_claims())).await.unwrap();
        let agent = rs.validate(&sign("b", &from_controller())).await.unwrap();
        assert_eq!(agent.claims["iss"], CONTROLLER);
        for (what, token) in [
            ("realm key, controller iss", sign("a", &from_controller())),
            ("controller key, realm iss", sign("b", &run_claims())),
        ] {
            let err = rs.validate(&token).await.unwrap_err();
            assert!(
                matches!(err, TokenError::Key(JwksError::UnknownKid(_))),
                "{what}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn an_untrusted_issuer_is_refused_before_any_key_lookup() {
        let realm = JwksServer::start(vec![jwk("a")]).await;
        let controller = JwksServer::start(vec![jwk("b")]).await;
        let rs = realm_and_controller(&realm, &controller);
        let claims = with(run_claims(), |c| {
            c.insert("iss".into(), json!("https://evil.example"));
        });
        let err = rs.validate(&sign("a", &claims)).await.unwrap_err();
        assert!(
            matches!(&err, TokenError::UnknownIssuer(iss) if iss == "https://evil.example"),
            "{err}"
        );
        let no_iss = with(run_claims(), |c| {
            c.remove("iss");
        });
        assert!(rs.validate(&sign("a", &no_iss)).await.is_err());
        assert_eq!(realm.fetches() + controller.fetches(), 0);
    }

    #[tokio::test]
    async fn the_metadata_names_every_trusted_issuer() {
        let realm = JwksServer::start(vec![]).await;
        let controller = JwksServer::start(vec![]).await;
        let rs = realm_and_controller(&realm, &controller);
        let resource = Url::parse(testing::RESOURCE_SVC).unwrap();
        assert_eq!(
            rs.metadata(&resource).authorization_servers,
            [testing::ISSUER, CONTROLLER]
        );
    }

    #[tokio::test]
    async fn server_wide_scopes_are_enforced() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let claims = with(run_claims(), |c| {
            c.insert("scope".into(), json!("kueue.submit"));
        });
        match rs.authenticate(&bearer(&sign("a", &claims))).await {
            Err(AuthError::InsufficientScope { missing }) => assert_eq!(missing, ["kueue.read"]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn trusted_issuers_parse_as_issuer_equals_jwks_uri_and_keep_the_issuer_verbatim() {
        let t = TrustedIssuer::runs("http://crucible-controller.crucible-system.svc:8080=http://crucible-controller.crucible-system.svc:8080/.well-known/jwks.json")
            .unwrap();
        assert_eq!(t.callers, Callers::Runs);
        assert_eq!(
            t.issuer,
            "http://crucible-controller.crucible-system.svc:8080"
        );
        assert_eq!(
            t.jwks_uri.as_str(),
            "http://crucible-controller.crucible-system.svc:8080/.well-known/jwks.json"
        );
        let q =
            TrustedIssuer::people("https://kc.example/realms/c=http://kc.auth.svc:8080/certs?x=1")
                .unwrap();
        assert_eq!(q.callers, Callers::People);
        assert_eq!(q.jwks_uri.as_str(), "http://kc.auth.svc:8080/certs?x=1");
        for bad in [
            "https://a.example",
            "not a url=https://a.example/keys",
            "https://a.example=keys",
        ] {
            assert!(TrustedIssuer::runs(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn bearer_tokens_parse_case_insensitively_and_reject_other_schemes() {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer abc"),
        );
        assert_eq!(bearer_token(&h), Some("abc"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(bearer_token(&h), None);
    }

    #[test]
    fn metadata_urls_insert_the_well_known_path_before_the_resource_path() {
        let cases = [
            (
                "https://kueue.apps.example/mcp",
                "https://kueue.apps.example/.well-known/oauth-protected-resource/mcp",
            ),
            (
                "http://h.svc:8850/mcp/",
                "http://h.svc:8850/.well-known/oauth-protected-resource/mcp",
            ),
            (
                "https://h/",
                "https://h/.well-known/oauth-protected-resource",
            ),
        ];
        for (resource, want) in cases {
            assert_eq!(
                ResourceServer::metadata_url(&Url::parse(resource).unwrap()).as_str(),
                want
            );
        }
    }

    #[tokio::test]
    async fn the_resource_is_chosen_by_host_and_never_taken_from_it() {
        let (_jwks, rs) = server_with(vec![]).await;
        let host = |h: &'static str| {
            let mut m = HeaderMap::new();
            m.insert(header::HOST, HeaderValue::from_static(h));
            m
        };
        assert_eq!(
            rs.resource_for(&host("kueue.apps.example"))
                .unwrap()
                .as_str(),
            testing::RESOURCE_ROUTE
        );
        assert_eq!(
            rs.resource_for(&host("KUEUE.crucible-system.svc.cluster.local:8850"))
                .unwrap()
                .as_str(),
            testing::RESOURCE_SVC
        );
        assert_eq!(
            rs.resource_for(&host("evil.example")).unwrap().as_str(),
            testing::RESOURCE_SVC
        );
    }

    async fn call(rs: Arc<ResourceServer>, headers: HeaderMap) -> Response {
        let app = axum::Router::new()
            .route(
                "/mcp",
                axum::routing::post(|req: Request| async move {
                    let p = req
                        .extensions()
                        .get::<crate::principal::Principal>()
                        .unwrap();
                    p.subject.clone()
                }),
            )
            .layer(axum::middleware::from_fn_with_state(rs, require_bearer));
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::empty())
            .unwrap();
        *req.headers_mut() = headers;
        app.oneshot(req).await.unwrap()
    }

    fn challenge(r: &Response) -> String {
        r.headers()
            .get(header::WWW_AUTHENTICATE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn the_middleware_challenges_per_mcp_authorization() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let rs = Arc::new(rs);
        let mut route = HeaderMap::new();
        route.insert(header::HOST, HeaderValue::from_static("kueue.apps.example"));

        let missing = call(rs.clone(), route.clone()).await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            challenge(&missing),
            r#"Bearer resource_metadata="https://kueue.apps.example/.well-known/oauth-protected-resource/mcp", scope="kueue.read""#
        );

        let mut bad = route.clone();
        bad.extend(bearer("not.a.jwt"));
        let invalid = call(rs.clone(), bad).await;
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
        assert!(
            challenge(&invalid).starts_with(r#"Bearer error="invalid_token", error_description=""#),
            "{}",
            challenge(&invalid)
        );

        let narrow = with(run_claims(), |c| {
            c.insert("scope".into(), json!("kueue.submit"));
        });
        let mut scoped = route.clone();
        scoped.extend(bearer(&sign("a", &narrow)));
        let forbidden = call(rs.clone(), scoped).await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        assert!(challenge(&forbidden).contains(r#"error="insufficient_scope""#));
        assert!(
            challenge(&forbidden).ends_with(r#"scope="kueue.read""#),
            "{}",
            challenge(&forbidden)
        );

        let mut ok = route;
        ok.extend(bearer(&sign("a", &run_claims())));
        let accepted = call(rs, ok).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(to_bytes(accepted.into_body(), 1024).await.unwrap(), "alice");
    }

    #[tokio::test]
    async fn protected_resource_metadata_is_served_at_both_well_known_forms() {
        let (_jwks, rs) = server_with(vec![]).await;
        let app = crate::metadata::router(Arc::new(rs));
        let get = |path: &'static str, host: &'static str| {
            Request::builder()
                .uri(path)
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap()
        };
        let body = |r: Response| async move {
            serde_json::from_slice::<Value>(&to_bytes(r.into_body(), 4096).await.unwrap()).unwrap()
        };
        let inserted = app
            .clone()
            .oneshot(get(
                "/.well-known/oauth-protected-resource/mcp",
                "kueue.apps.example",
            ))
            .await
            .unwrap();
        assert_eq!(
            body(inserted).await,
            json!({
                "resource": testing::RESOURCE_ROUTE,
                "authorization_servers": [testing::ISSUER],
                "scopes_supported": ["kueue.read", "kueue.submit"],
                "bearer_methods_supported": ["header"],
                "resource_name": "crucible-kueue",
            })
        );
        let root = app
            .clone()
            .oneshot(get(
                "/.well-known/oauth-protected-resource",
                "kueue.crucible-system.svc.cluster.local:8850",
            ))
            .await
            .unwrap();
        assert_eq!(body(root).await["resource"], testing::RESOURCE_SVC);
        let unknown = app
            .oneshot(get(
                "/.well-known/oauth-protected-resource/other",
                "kueue.apps.example",
            ))
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn challenge_values_are_quoted_strings() {
        assert_eq!(quoted(r#"a "b" \c"#), r#"a \"b\" \\c"#);
        assert_eq!(quoted("line\nbreak"), "linebreak");
    }

    fn issuer_with_jwks(jwks: &str) -> ResourceServerConfig {
        let mut cfg = testing::config(Url::parse("https://keys.example/certs").unwrap());
        cfg.issuers[0].jwks_uri = Url::parse(jwks).unwrap();
        cfg
    }

    #[test]
    fn jwks_over_plain_http_is_refused_unless_loopback_or_explicitly_insecure() {
        let remote = issuer_with_jwks("http://keycloak.auth.svc:8080/certs");
        assert!(matches!(
            ResourceServer::new(remote.clone(), &JwksTls::default()),
            Err(SetupError::InsecureJwks { .. })
        ));
        let insecure = JwksTls {
            insecure_http: true,
            ..JwksTls::default()
        };
        assert!(ResourceServer::new(remote, &insecure).is_ok());
        for loopback in [
            "http://127.0.0.1:9/certs",
            "http://localhost:9/certs",
            "http://[::1]:9/certs",
        ] {
            assert!(
                ResourceServer::new(issuer_with_jwks(loopback), &JwksTls::default()).is_ok(),
                "{loopback}"
            );
        }
        assert!(
            ResourceServer::new(
                issuer_with_jwks("https://keycloak.auth.svc/certs"),
                &JwksTls::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn a_ca_bundle_must_exist_and_hold_a_certificate() {
        let missing = JwksTls {
            ca_bundle: Some("/nonexistent/ca.pem".into()),
            ..JwksTls::default()
        };
        assert!(matches!(
            jwks_client(&missing),
            Err(SetupError::CaRead { .. })
        ));
        let dir = std::env::temp_dir().join(format!("jwks-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let junk = dir.join("junk.pem");
        std::fs::write(
            &junk,
            "-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let unusable = JwksTls {
            ca_bundle: Some(junk),
            ..JwksTls::default()
        };
        assert!(matches!(
            jwks_client(&unusable),
            Err(SetupError::CaParse { .. })
        ));
    }

    #[tokio::test]
    async fn the_issuer_decides_whether_a_token_speaks_for_a_run_or_a_person() {
        let jwks = JwksServer::start(vec![jwk("a")]).await;
        let mut cfg = testing::config(jwks.url.clone());
        cfg.issuers[0].callers = Callers::People;
        let rs = ResourceServer::with_jwks(cfg, |t| {
            Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
        });
        let p = rs.validate(&sign("a", &run_claims())).await.unwrap();
        assert_eq!(
            p.callers,
            Callers::People,
            "a run_id claim does not make a person's token a run"
        );
    }

    #[tokio::test]
    async fn one_issuer_trusted_for_runs_and_people_tells_them_apart_by_act() {
        let jwks = JwksServer::start(vec![jwk("a")]).await;
        let mut cfg = testing::config(jwks.url.clone());
        let mut people = cfg.issuers[0].clone();
        people.callers = Callers::People;
        cfg.issuers.insert(0, people);
        let rs = ResourceServer::with_jwks(cfg, |t| {
            Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
        });
        let run = rs.validate(&sign("a", &run_claims())).await.unwrap();
        assert_eq!(run.callers, Callers::Runs, "a sandbox presents run tokens");
        let mut person = run_claims();
        person.as_object_mut().unwrap().remove("act");
        let p = rs.validate(&sign("a", &person)).await.unwrap();
        assert_eq!(p.callers, Callers::People);
        assert!(
            rs.validate(&sign("b", &run_claims())).await.is_err(),
            "the choice of issuer entry never skips the signature"
        );
    }

    /// The controller types its access tokens, so under an issuer trusted for runs an untyped JWT
    /// (an ID token, an assertion) is refused, a person's token included; a realm trusted only for
    /// people is not held to it.
    #[tokio::test]
    async fn an_issuer_trusted_for_runs_accepts_only_typed_access_tokens() {
        let realm = JwksServer::start(vec![jwk("a")]).await;
        let controller = JwksServer::start(vec![jwk("b")]).await;
        let mut cfg = testing::config(realm.url.clone());
        cfg.issuers[0].callers = Callers::People;
        for callers in [Callers::Runs, Callers::People] {
            cfg.issuers.push(TrustedIssuer {
                issuer: CONTROLLER.to_string(),
                jwks_uri: controller.url.clone(),
                callers,
            });
        }
        let rs = ResourceServer::with_jwks(cfg, |t| {
            Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
        });
        let person = with(from_controller(), |c| {
            c.remove("act");
        });
        for claims in [from_controller(), person] {
            rs.validate(&sign("b", &claims)).await.unwrap();
            for typ in [None, Some("JWT")] {
                let err = rs
                    .validate(&testing::sign_typed("b", &claims, typ))
                    .await
                    .unwrap_err();
                assert!(matches!(err, TokenError::Typ(_)), "{typ:?}: {err}");
            }
        }
        rs.validate(&testing::sign_typed("a", &run_claims(), Some("JWT")))
            .await
            .expect("a realm token typed JWT, as Keycloak types its own");
    }

    #[tokio::test]
    async fn challenges_never_say_why_a_token_failed() {
        let (_jwks, rs) = server_with(vec![jwk("a")]).await;
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("no-such-kid".into());
        let token =
            jsonwebtoken::encode(&header, &run_claims(), &testing::signing_key("a")).unwrap();
        let error = rs.authenticate(&bearer(&token)).await.unwrap_err();
        let response = rs.challenge(&HeaderMap::new(), &error);
        let header = response.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            header.contains(r#"error_description="the access token is invalid or expired""#),
            "{header}"
        );
        assert!(!header.contains("no-such-kid"), "{header}");
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(
            body["error_description"],
            "the access token is invalid or expired"
        );
    }
}
