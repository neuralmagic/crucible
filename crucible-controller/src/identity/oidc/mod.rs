//! The controller as an OIDC relying party against Keycloak.
//!
//! The browser login is minted here and nowhere else:
//!
//! ```text
//!   browser  -> /auth/login -> authorization code + PKCE + state + nonce -> /auth/callback
//!               -> ID token validated against the issuer's cached JWKS -> a native session
//! ```
//!
//! Discovery, the code exchange, and ID/access token validation run on `reqwest` and
//! `jsonwebtoken` (backed by system OpenSSL via `crucible-crypto`) over the issuer's cached JWKS.
//!
//! Everything in here is lazy. The issuer is a separate deployment that may be down when the
//! controller boots, so discovery happens on first use behind a single-flight TTL cache and a
//! failure is a 503 for that one request, never a failed startup.

pub mod claims_probe;
pub mod routes;
pub mod users;

#[cfg(test)]
mod keycloak_e2e;
#[cfg(test)]
pub(crate) mod tests;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use oauth2::{HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a discovery document and a JWKS are reused before they are fetched again. Short enough
/// that a key rotation heals on its own, long enough that a login is not a discovery round trip.
const DISCOVERY_TTL: Duration = Duration::from_secs(600);

/// The shortest gap between two JWKS re-fetches forced by a JWT naming a key the cached set does
/// not hold. Presenting such a JWT needs no credential, so without this an anonymous caller turns
/// every request into a request against the issuer.
const JWKS_MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// How far past its `exp` a token is still accepted, for clock skew between the issuer and
/// this process.
const EXPIRY_LEEWAY: Duration = Duration::from_secs(5);

const ACCEPTED_ALGORITHMS: &[jsonwebtoken::Algorithm] = &[
    jsonwebtoken::Algorithm::RS256,
    jsonwebtoken::Algorithm::RS384,
    jsonwebtoken::Algorithm::RS512,
    jsonwebtoken::Algorithm::PS256,
    jsonwebtoken::Algorithm::PS384,
    jsonwebtoken::Algorithm::PS512,
    jsonwebtoken::Algorithm::ES256,
    jsonwebtoken::Algorithm::ES384,
    jsonwebtoken::Algorithm::EdDSA,
];

/// The claim the controller reads group membership from, and the Keycloak-shaped fallback. A realm
/// that emits neither leaves every caller group-less, which is the difference between
/// `auth.operatorGroups` granting write access and granting nothing.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct GroupClaims {
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    realm_access: Option<RealmAccess>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct RealmAccess {
    #[serde(default)]
    roles: Vec<String>,
}

impl GroupClaims {
    /// The asserted groups, normalized exactly like [`crate::identity::auth::Groups`]: trimmed, lowercased,
    /// full paths kept, so an ownership check still compares whole paths.
    fn normalized(&self) -> Vec<String> {
        let source = if self.groups.is_empty() {
            self.realm_access
                .as_ref()
                .map(|r| r.roles.as_slice())
                .unwrap_or_default()
        } else {
            self.groups.as_slice()
        };
        source
            .iter()
            .map(|g| g.trim().to_lowercase())
            .filter(|g| !g.is_empty())
            .collect()
    }
}

/// OIDC discovery document (`/.well-known/openid-configuration`).
#[derive(Clone, Debug, Deserialize)]
struct DiscoveryDoc {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: Option<String>,
    jwks_uri: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    end_session_endpoint: Option<String>,
}

/// OAuth2 token endpoint response.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// The relying party's registration, read off the environment.
#[derive(Debug, Clone)]
pub struct OidcCfg {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    /// The callback URL registered with the issuer. Must be this controller's own
    /// `<external base>/auth/callback`.
    pub redirect_url: String,
    /// The scopes the authorization request asks for, verbatim. `groups` does NOT belong here unless
    /// the realm registered it as a scope, because an unregistered scope is `invalid_scope` and
    /// breaks login outright.
    pub scopes: Vec<String>,
    /// Where the issuer sends the browser after RP-initiated logout.
    pub post_logout_redirect: Option<String>,
}

/// The default scope set: what the relying party asks for when the deploy names none.
const DEFAULT_SCOPES: [&str; 3] = ["openid", "email", "profile"];

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl OidcCfg {
    /// Read the registration off the environment. `None` when no issuer is configured, which is
    /// what a local dev or machine-only deployment looks like.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(issuer) = env_value("CONTROLLER_OIDC_ISSUER") else {
            return Ok(None);
        };
        let client_id = env_value("CONTROLLER_OIDC_CLIENT_ID").context(
            "CONTROLLER_OIDC_ISSUER is set without CONTROLLER_OIDC_CLIENT_ID, so the controller has no registration to run the flow with",
        )?;
        let redirect_url = env_value("CONTROLLER_OIDC_REDIRECT_URL").context(
            "CONTROLLER_OIDC_ISSUER is set without CONTROLLER_OIDC_REDIRECT_URL, and a code flow cannot guess its own callback",
        )?;
        let scopes = env_value("CONTROLLER_OIDC_SCOPES")
            .map(|raw| {
                raw.split([',', ' '])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SCOPES.iter().map(|s| s.to_string()).collect());
        Ok(Some(OidcCfg {
            issuer,
            client_id,
            client_secret: env_value("CONTROLLER_OIDC_CLIENT_SECRET"),
            redirect_url,
            scopes,
            post_logout_redirect: env_value("CONTROLLER_OIDC_POST_LOGOUT_REDIRECT"),
        }))
    }
}

/// What a validated credential says about the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedClaims {
    pub sub: String,
    pub login: String,
    pub email: Option<String>,
    pub groups: Vec<String>,
}

/// Why a credential was refused. Split so the callers can answer 401 for a bad credential and 503
/// for an issuer that could not be reached — never the other way around.
#[derive(Debug, Clone, thiserror::Error)]
pub enum OidcError {
    #[error("the identity provider could not be reached: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Rejected(String),
}

impl OidcError {
    fn rejected(what: impl std::fmt::Display) -> Self {
        OidcError::Rejected(what.to_string())
    }
}

/// A discovered issuer's endpoints and identifier.
struct Discovered {
    authorization_endpoint: String,
    token_endpoint: Option<String>,
    end_session_endpoint: Option<String>,
    userinfo_endpoint: Option<String>,
    jwks_uri: String,
    issuer: String,
}

/// The relying party. One per process, shared by the auth middleware and the `/auth/*` routes.
pub struct OidcProvider {
    cfg: OidcCfg,
    http: reqwest::Client,
    discovery: moka::future::Cache<(), Arc<Discovered>>,
    jwks: moka::future::Cache<(), Arc<jsonwebtoken::jwk::JwkSet>>,
    forced_jwks_refresh: tokio::sync::watch::Sender<Option<Instant>>,
}

/// The HTTP bridge's error for `oauth2` callers.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("oidc http request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("oidc http response was malformed: {0}")]
    Response(#[from] axum::http::Error),
}

pub(crate) type BridgeFuture =
    Pin<Box<dyn Future<Output = Result<HttpResponse, BridgeError>> + Send>>;

/// `oauth2` over this crate's own reqwest client. Redirects are never followed: an
/// authorization server that 302s a token request is not one whose answer may be trusted.
pub(crate) fn bridge(client: reqwest::Client) -> impl Fn(HttpRequest) -> BridgeFuture {
    move |req: HttpRequest| {
        let client = client.clone();
        Box::pin(async move {
            let (parts, body) = req.into_parts();
            let mut builder = client.request(parts.method, parts.uri.to_string());
            for (name, value) in parts.headers.iter() {
                builder = builder.header(name, value);
            }
            let res = builder.body(body).send().await?;
            let status = res.status();
            let headers = res.headers().clone();
            let bytes = res.bytes().await?;
            let mut out = axum::http::Response::builder().status(status);
            if let Some(existing) = out.headers_mut() {
                *existing = headers;
            }
            Ok(out.body(bytes.to_vec())?)
        })
    }
}

fn random_token(len: usize) -> Result<String, OidcError> {
    let mut bytes = vec![0u8; len];
    crucible_crypto::fill_random(&mut bytes)
        .map_err(|e| OidcError::Unavailable(format!("csprng failed: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl OidcProvider {
    pub fn new(cfg: OidcCfg) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .context("building the oidc http client")?;
        Ok(OidcProvider {
            cfg,
            http,
            discovery: moka::future::Cache::builder()
                .max_capacity(1)
                .time_to_live(DISCOVERY_TTL)
                .build(),
            jwks: moka::future::Cache::builder()
                .max_capacity(1)
                .time_to_live(DISCOVERY_TTL)
                .build(),
            forced_jwks_refresh: tokio::sync::watch::Sender::new(None),
        })
    }

    /// `None` when the configured redirect URL does not parse as an absolute URL with a path.
    /// The path component of the configured redirect URL: where the issuer sends the browser back,
    /// and therefore where this controller must answer.
    pub fn callback_path(&self) -> Option<String> {
        reqwest::Url::parse(&self.cfg.redirect_url)
            .ok()
            .map(|u| u.path().to_string())
            .filter(|p| p.starts_with('/'))
    }

    pub fn from_env() -> anyhow::Result<Option<Arc<Self>>> {
        OidcCfg::from_env()?
            .map(|cfg| OidcProvider::new(cfg).map(Arc::new))
            .transpose()
    }

    pub fn cfg(&self) -> &OidcCfg {
        &self.cfg
    }

    /// The discovery document, fetched at most once per [`DISCOVERY_TTL`] and single-flighted
    /// across concurrent logins.
    async fn discovered(&self) -> Result<Arc<Discovered>, OidcError> {
        self.discovery
            .try_get_with((), async {
                let parsed = reqwest::Url::parse(&self.cfg.issuer)
                    .map_err(|e| OidcError::Rejected(format!("CONTROLLER_OIDC_ISSUER: {e}")))?;
                reqwest::Url::parse(&self.cfg.redirect_url).map_err(|e| {
                    OidcError::Rejected(format!("CONTROLLER_OIDC_REDIRECT_URL: {e}"))
                })?;
                let discovery_url = format!(
                    "{}/.well-known/openid-configuration",
                    parsed.as_str().trim_end_matches('/')
                );
                let res = self
                    .http
                    .get(&discovery_url)
                    .send()
                    .await
                    .map_err(|e| OidcError::Unavailable(format!("discovery: {e}")))?;
                if !res.status().is_success() {
                    return Err(OidcError::Unavailable(format!(
                        "discovery: HTTP {}",
                        res.status()
                    )));
                }
                let doc: DiscoveryDoc = res
                    .json()
                    .await
                    .map_err(|e| OidcError::Unavailable(format!("discovery: {e}")))?;
                if doc.issuer.trim_end_matches('/') != self.cfg.issuer.trim_end_matches('/') {
                    return Err(OidcError::Unavailable(format!(
                        "discovery: issuer mismatch (expected {}, got {})",
                        self.cfg.issuer, doc.issuer
                    )));
                }
                Ok::<_, OidcError>(Arc::new(Discovered {
                    authorization_endpoint: doc.authorization_endpoint,
                    token_endpoint: doc.token_endpoint,
                    end_session_endpoint: doc.end_session_endpoint,
                    userinfo_endpoint: doc.userinfo_endpoint,
                    jwks_uri: doc.jwks_uri,
                    issuer: doc.issuer,
                }))
            })
            .await
            .map_err(|e: Arc<OidcError>| e.as_ref().clone())
    }

    /// The issuer's key set, by kid. `refresh` forces a re-fetch, which is what an unknown kid
    /// (a rotation inside the TTL) asks for, subject to [`Self::claim_forced_jwks_refresh`].
    async fn jwks(&self, refresh: bool) -> Result<Arc<jsonwebtoken::jwk::JwkSet>, OidcError> {
        if refresh {
            self.jwks.invalidate(&()).await;
        }
        let uri = self.discovered().await?.jwks_uri.clone();
        let http = self.http.clone();
        self.jwks
            .try_get_with((), async move {
                let res = http
                    .get(&uri)
                    .send()
                    .await
                    .map_err(|e| OidcError::Unavailable(format!("fetching the jwks: {e}")))?;
                if !res.status().is_success() {
                    return Err(OidcError::Unavailable(format!(
                        "the jwks endpoint answered {}",
                        res.status()
                    )));
                }
                let set: jsonwebtoken::jwk::JwkSet = res
                    .json()
                    .await
                    .map_err(|e| OidcError::Unavailable(format!("parsing the jwks: {e}")))?;
                Ok::<_, OidcError>(Arc::new(set))
            })
            .await
            .map_err(|e: Arc<OidcError>| e.as_ref().clone())
    }

    /// Take the right to force a JWKS re-fetch, granted at most once per
    /// [`JWKS_MIN_REFRESH_INTERVAL`]. Taking it stamps the clock whether or not the fetch that
    /// follows succeeds: the limit bounds requests sent, not requests answered.
    fn claim_forced_jwks_refresh(&self, now: Instant) -> bool {
        self.forced_jwks_refresh
            .send_if_modified(|last| match *last {
                Some(at) if now.duration_since(at) < JWKS_MIN_REFRESH_INTERVAL => false,
                _ => {
                    *last = Some(now);
                    true
                }
            })
    }

    /// The issuer's RP-initiated logout endpoint, when it publishes one.
    pub async fn end_session_endpoint(&self) -> Result<Option<String>, OidcError> {
        Ok(self.discovered().await?.end_session_endpoint.clone())
    }

    async fn resolve_key(&self, kid: Option<&str>) -> Result<jsonwebtoken::DecodingKey, OidcError> {
        let mut set = self.jwks(false).await?;
        let jwk = match kid {
            Some(kid) => {
                if set.find(kid).is_none() && self.claim_forced_jwks_refresh(Instant::now()) {
                    set = self.jwks(true).await?;
                }
                set.find(kid).ok_or_else(|| {
                    OidcError::rejected("the JWT is signed by a key the issuer does not publish")
                })?
            }
            None => match set.keys.as_slice() {
                [only] => only,
                _ => {
                    return Err(OidcError::rejected("the JWT names no signing key (kid)"));
                }
            },
        };
        jsonwebtoken::DecodingKey::from_jwk(jwk)
            .map_err(|e| OidcError::rejected(format!("the issuer's key is unusable: {e}")))
    }
}

/// The claims read off the access token the code exchange returns. Everything the spec-shaped
/// verifier does not check (`typ`, `azp`) is checked by hand below, because those two are what
/// separate this client's access token from an ID token or a token minted for a different
/// application on the same realm.
#[derive(Debug, Deserialize)]
struct AccessTokenClaims {
    #[serde(default)]
    typ: Option<String>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(flatten)]
    groups: GroupClaims,
}

/// The claims verified on an OIDC ID token.
#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    sub: String,
    #[serde(default)]
    aud: AudienceClaim,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(flatten)]
    groups: GroupClaims,
}

#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
enum AudienceClaim {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl AudienceClaim {
    fn contains(&self, client_id: &str) -> bool {
        match self {
            Self::None => false,
            Self::One(a) => a == client_id,
            Self::Many(list) => list.iter().any(|a| a == client_id),
        }
    }

    fn is_multiple(&self) -> bool {
        matches!(self, Self::Many(list) if list.len() > 1)
    }
}

impl OidcProvider {
    /// The groups on the access token this relying party was just issued at the code exchange.
    /// Signature, issuer, and expiry are checked against the JWKS, and it must name this client as
    /// its authorized party.
    async fn own_access_token_groups(&self, token: &str) -> Result<Vec<String>, OidcError> {
        let claims = self.decode_access_token(token).await?;
        if claims.azp.as_deref() != Some(self.cfg.client_id.as_str()) {
            return Err(OidcError::rejected(format!(
                "the access token names {:?} as its authorized party, not this client",
                claims.azp
            )));
        }
        Ok(claims.groups.normalized())
    }

    /// Signature, issuer, and expiry against the issuer's JWKS, then the one claim that makes it
    /// an access token at all: `typ=Bearer`.
    async fn decode_access_token(&self, token: &str) -> Result<AccessTokenClaims, OidcError> {
        crucible_crypto::jwt::install_default();
        let header = jsonwebtoken::decode_header(token)
            .map_err(|e| OidcError::rejected(format!("not a JWT: {e}")))?;
        if !ACCEPTED_ALGORITHMS.contains(&header.alg) {
            return Err(OidcError::rejected(format!(
                "unsupported JWT algorithm {:?}",
                header.alg
            )));
        }
        let kid = header
            .kid
            .as_deref()
            .ok_or_else(|| OidcError::rejected("the JWT names no signing key (kid)"))?;
        let issuer = self.discovered().await?.issuer.clone();
        let key = self.resolve_key(Some(kid)).await?;

        let mut validation = jsonwebtoken::Validation::new(header.alg);
        validation.set_issuer(&[issuer.as_str()]);
        validation.leeway = EXPIRY_LEEWAY.as_secs();
        validation.validate_aud = false;
        let claims = jsonwebtoken::decode::<AccessTokenClaims>(token, &key, &validation)
            .map_err(|e| OidcError::rejected(format!("the JWT did not validate: {e}")))?
            .claims;
        if claims.typ.as_deref() != Some("Bearer") {
            return Err(OidcError::rejected(
                "the token the code exchange returned is not an access token (typ=Bearer)",
            ));
        }
        Ok(claims)
    }

    async fn verify_id_token(
        &self,
        discovered: &Discovered,
        raw_id_token: &str,
        expected_nonce: &str,
    ) -> Result<VerifiedClaims, OidcError> {
        crucible_crypto::jwt::install_default();
        let header = jsonwebtoken::decode_header(raw_id_token)
            .map_err(|e| OidcError::rejected(format!("the ID token did not validate: {e}")))?;
        if !ACCEPTED_ALGORITHMS.contains(&header.alg) {
            return Err(OidcError::rejected(format!(
                "the ID token did not validate: unsupported signing algorithm {:?}",
                header.alg
            )));
        }
        let key = self.resolve_key(header.kid.as_deref()).await?;
        let mut validation = jsonwebtoken::Validation::new(header.alg);
        validation.set_issuer(&[discovered.issuer.as_str()]);
        validation.leeway = EXPIRY_LEEWAY.as_secs();
        validation.validate_aud = false;
        validation.set_required_spec_claims(&["exp", "iss", "sub"]);
        let claims = jsonwebtoken::decode::<IdTokenClaims>(raw_id_token, &key, &validation)
            .map_err(|e| OidcError::rejected(format!("the ID token did not validate: {e}")))?
            .claims;

        if !claims.aud.contains(&self.cfg.client_id) {
            return Err(OidcError::rejected(
                "the ID token did not validate: audience does not include this client",
            ));
        }
        if claims.aud.is_multiple() && claims.azp.as_deref() != Some(self.cfg.client_id.as_str()) {
            return Err(OidcError::rejected(
                "the ID token did not validate: multiple audiences without matching azp",
            ));
        }
        let Some(nonce) = claims.nonce.as_deref() else {
            return Err(OidcError::rejected(
                "the ID token did not validate: missing nonce",
            ));
        };
        if !crucible_crypto::constant_time_eq(nonce.as_bytes(), expected_nonce.as_bytes()) {
            return Err(OidcError::rejected(
                "the ID token did not validate: nonce does not match",
            ));
        }

        let email = verified_email(claims.email, claims.email_verified);
        let login = login_from(&claims.preferred_username, &email, &claims.sub);
        Ok(VerifiedClaims {
            sub: claims.sub,
            login,
            email,
            groups: claims.groups.normalized(),
        })
    }
}

/// The email a login may be known by: none when the issuer says it is unverified, which an
/// email-claim cluster rule would otherwise hand to Kubernetes as the person's username. An absent
/// `email_verified` counts as verified, as the Kubernetes OIDC authenticator treats it.
fn verified_email(email: Option<String>, verified: Option<bool>) -> Option<String> {
    email.filter(|_| verified != Some(false))
}

fn login_from(preferred: &Option<String>, email: &Option<String>, sub: &str) -> String {
    preferred
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| email.as_deref().map(str::trim).filter(|v| !v.is_empty()))
        .unwrap_or(sub)
        .to_lowercase()
}

impl OidcProvider {
    /// Start an authorization-code flow: the URL to send the browser to, and the state the callback
    /// needs to prove the response belongs to this request.
    ///
    /// `redirect_to` is carried in the session, not in the authorization request, so the issuer
    /// never echoes an attacker-chosen destination back.
    pub async fn authorize(
        &self,
        redirect_to: String,
    ) -> Result<(String, crate::identity::session::LoginFlow), OidcError> {
        let discovered = self.discovered().await?;
        let state = random_token(32)?;
        let nonce = random_token(32)?;
        let pkce_verifier = random_token(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(crucible_crypto::sha256(pkce_verifier.as_bytes()));

        let mut scopes = vec!["openid".to_string()];
        for scope in self.cfg.scopes.iter().filter(|s| s.as_str() != "openid") {
            scopes.push(scope.clone());
        }
        let scope_param = scopes.join(" ");

        let mut url = reqwest::Url::parse(&discovered.authorization_endpoint).map_err(|e| {
            OidcError::Unavailable(format!("invalid authorization_endpoint URL: {e}"))
        })?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.cfg.client_id)
            .append_pair("redirect_uri", &self.cfg.redirect_url)
            .append_pair("scope", &scope_param)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");

        Ok((
            url.to_string(),
            crate::identity::session::LoginFlow {
                state,
                nonce,
                pkce_verifier,
                redirect_to,
            },
        ))
    }

    /// Finish the flow: exchange the code (proving the PKCE verifier) and validate the ID token that
    /// comes back — issuer, audience, expiry, signature, and the nonce this browser's request
    /// carried.
    pub async fn exchange(
        &self,
        code: String,
        flow: &crate::identity::session::LoginFlow,
    ) -> Result<Exchanged, OidcError> {
        let discovered = self.discovered().await?;
        let token_endpoint = discovered
            .token_endpoint
            .as_deref()
            .ok_or_else(|| OidcError::rejected("the issuer publishes no token endpoint"))?;

        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &self.cfg.redirect_url),
            ("code_verifier", &flow.pkce_verifier),
        ];
        let mut req = self.http.post(token_endpoint);
        if let Some(secret) = self.cfg.client_secret.as_deref() {
            req = req.basic_auth(&self.cfg.client_id, Some(secret));
        } else {
            form.push(("client_id", &self.cfg.client_id));
        }

        let res = req
            .form(&form)
            .send()
            .await
            .map_err(|e| OidcError::Unavailable(format!("the code exchange failed: {e}")))?;
        let status = res.status();
        let body = res
            .bytes()
            .await
            .map_err(|e| OidcError::Unavailable(format!("the code exchange failed: {e}")))?;
        if !status.is_success() {
            return Err(classify_token_error("the code exchange", status, &body));
        }
        let response: TokenResponse = serde_json::from_slice(&body)
            .map_err(|e| OidcError::Unavailable(format!("the code exchange failed: {e}")))?;

        let raw_id_token = response
            .id_token
            .clone()
            .ok_or_else(|| OidcError::rejected("the token response carried no ID token"))?;
        let claims = self
            .verify_id_token(&discovered, &raw_id_token, &flow.nonce)
            .await?;
        let claims = self.supplement_groups(&discovered, &response, claims).await;
        Ok(Exchanged {
            claims,
            id_token: raw_id_token,
        })
    }

    /// Where the issuer put group membership. RH SSO asserts it as realm roles on the ACCESS
    /// token (`realm_access.roles`), not on the ID token; other realms use a `groups` claim on
    /// either, or only answer it from userinfo. The ID token wins when it carries any, then the
    /// verified access token, then userinfo.
    async fn supplement_groups(
        &self,
        discovered: &Discovered,
        response: &TokenResponse,
        mut claims: VerifiedClaims,
    ) -> VerifiedClaims {
        let access = response.access_token.as_str();
        let mut source = "id_token";
        if claims.groups.is_empty() {
            match self.own_access_token_groups(access).await {
                Ok(groups) => {
                    claims.groups = groups;
                    source = "access_token";
                }
                Err(e) => {
                    tracing::warn!(error = %e, "oidc: the access token was not usable for groups")
                }
            }
        }
        if claims.groups.is_empty() {
            match self.userinfo(discovered, access).await {
                Ok(info) => {
                    claims.groups = info.groups.normalized();
                    source = "userinfo";
                }
                Err(e) => tracing::warn!(error = %e, "oidc: userinfo could not be read"),
            }
        }
        if claims.groups.is_empty() {
            source = "none";
        }
        log_claim_inventory(&claims, response, source);
        claims
    }

    async fn userinfo(
        &self,
        discovered: &Discovered,
        access_token: &str,
    ) -> Result<UserInfo, OidcError> {
        let endpoint = discovered
            .userinfo_endpoint
            .as_deref()
            .ok_or_else(|| OidcError::rejected("the issuer publishes no userinfo endpoint"))?;
        self.http
            .get(endpoint)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|e| OidcError::Unavailable(format!("userinfo: {e}")))?
            .error_for_status()
            .map_err(|e| OidcError::rejected(format!("userinfo: {e}")))?
            .json()
            .await
            .map_err(|e| OidcError::rejected(format!("userinfo: {e}")))
    }
}

/// What one authorization code produced.
#[derive(Debug, Clone)]
pub struct Exchanged {
    pub claims: VerifiedClaims,
    /// The serialized ID token, which RP-initiated logout sends back as `id_token_hint`.
    pub id_token: String,
}

/// The userinfo document, of which only the group claims matter here.
#[derive(Debug, Deserialize)]
struct UserInfo {
    #[serde(flatten)]
    groups: GroupClaims,
}

/// One line per login naming which source the groups came from and the claim NAMES each token
/// carried, never a value: enough to tell "the realm sends no groups" from "we read the wrong
/// claim" off the pod log.
fn log_claim_inventory(claims: &VerifiedClaims, response: &TokenResponse, source: &str) {
    let id_token = response
        .id_token
        .as_deref()
        .map(claim_names)
        .unwrap_or_default();
    let access_token = claim_names(&response.access_token);
    tracing::info!(
        login = %claims.login,
        groups = claims.groups.len(),
        groups_source = source,
        ?id_token,
        ?access_token,
        "oidc: login claims"
    );
}

/// Top-level claim names of a JWT payload, unverified: this only feeds the inventory log.
fn claim_names(jwt: &str) -> Vec<String> {
    let mut names: Vec<String> = claims_probe::decode_jwt_payload(jwt)
        .ok()
        .and_then(|p| p.as_object().map(|o| o.keys().cloned().collect()))
        .unwrap_or_default();
    names.sort();
    names
}

fn classify_token_error(what: &str, status: reqwest::StatusCode, body: &[u8]) -> OidcError {
    if let Ok(err) = serde_json::from_slice::<TokenErrorResponse>(body)
        && matches!(
            err.error.as_str(),
            "invalid_grant" | "invalid_client" | "unauthorized_client"
        )
    {
        let detail = err.error_description.as_deref().unwrap_or(&err.error);
        return OidcError::rejected(format!("{what} was refused: {} ({detail})", err.error));
    }
    OidcError::Unavailable(format!("{what} failed: HTTP {status}"))
}
