//! The controller as an OIDC issuer AWS IAM trusts, for clusters whose own service account issuer
//! AWS cannot reach. Discovery and keys are served under `<CONTROLLER_EXTERNAL_URL>/aws`.

use crate::oidc_mirror::external_url_from_env;
use crate::runs::clusters::ClusterClients;
use crate::signing::{self, KeyError, MintError, SigningKey, SigningKeys};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use jsonwebtoken::jwk::JwkSet;
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus};
use kube::api::{Api, PostParams};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use url::Url;

pub(crate) const ROLE_VAR: &str = "CONTROLLER_AWS_ROLE_ARN";
const ISSUER_PATH: &str = "/aws";
const DISCOVERY_PATH: &str = "/aws/.well-known/openid-configuration";
const JWKS_PATH: &str = "/aws/jwks.json";
const TOKEN_PATH: &str = "/aws/token";
const AUDIENCE: &str = "sts.amazonaws.com";
const SUBJECT: &str = "crucible-controller";
const TOKEN_TTL_SECS: u64 = 300;

#[derive(Debug, thiserror::Error)]
pub enum AwsIdentityError {
    #[error("{ROLE_VAR} {0:?} is not an IAM role ARN like arn:aws:iam::123456789012:role/name")]
    RoleArn(String),
    #[error("{ROLE_VAR} needs CONTROLLER_EXTERNAL_URL, where AWS fetches the signing keys")]
    NoExternalUrl,
    #[error("{ROLE_VAR} needs CONTROLLER_EXTERNAL_URL to be an https origin, got {0:?}")]
    ExternalUrl(String),
    #[error("{ROLE_VAR} needs a signing key in CONTROLLER_AGENT_SIGNING_KEY_FILE")]
    NoSigningKey,
    #[error(transparent)]
    Key(#[from] KeyError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleArn(String);

impl RoleArn {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RoleArn {
    type Err = AwsIdentityError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = raw.splitn(6, ':').collect();
        let valid = match parts.as_slice() {
            ["arn", partition, "iam", "", account, resource] => {
                partition.starts_with("aws")
                    && account.len() == 12
                    && account.bytes().all(|b| b.is_ascii_digit())
                    && resource
                        .strip_prefix("role/")
                        .is_some_and(|name| !name.is_empty() && !name.contains(char::is_whitespace))
            }
            _ => false,
        };
        match valid {
            true => Ok(Self(raw.to_string())),
            false => Err(AwsIdentityError::RoleArn(raw.to_string())),
        }
    }
}

#[derive(Debug)]
pub struct AwsIdentity {
    issuer: String,
    role: RoleArn,
    key: SigningKey,
    previous_key: Option<SigningKey>,
}

fn role_from_env() -> Option<String> {
    std::env::var(ROLE_VAR)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

pub(crate) fn configured() -> bool {
    role_from_env().is_some()
}

impl AwsIdentity {
    pub fn from_env() -> Result<Option<Self>, AwsIdentityError> {
        let Some(role) = role_from_env() else {
            return Ok(None);
        };
        let base = external_url_from_env().ok_or(AwsIdentityError::NoExternalUrl)?;
        let keys = SigningKeys::load(|var| std::env::var(var).ok())?
            .ok_or(AwsIdentityError::NoSigningKey)?;
        Self::new(role.trim(), &base, keys.current, keys.previous).map(Some)
    }

    fn new(
        role: &str,
        external_url: &str,
        key: SigningKey,
        previous_key: Option<SigningKey>,
    ) -> Result<Self, AwsIdentityError> {
        let refused = || AwsIdentityError::ExternalUrl(external_url.to_string());
        let url = Url::parse(external_url).map_err(|_| refused())?;
        let https_origin = url.scheme() == "https"
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none();
        if !https_origin {
            return Err(refused());
        }
        Ok(Self {
            issuer: format!("{}{ISSUER_PATH}", external_url.trim_end_matches('/')),
            role: role.parse()?,
            key,
            previous_key,
        })
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    fn token(&self, now: u64) -> Result<String, MintError> {
        self.token_for(SUBJECT, now)
    }

    fn token_for(&self, subject: &str, now: u64) -> Result<String, MintError> {
        self.key.sign(
            "JWT",
            &json!({
                "iss": self.issuer,
                "sub": subject,
                "aud": AUDIENCE,
                "iat": now,
                "exp": now.saturating_add(TOKEN_TTL_SECS),
                "jti": signing::token_id()?,
            }),
        )
    }

    fn discovery(&self) -> serde_json::Value {
        json!({
            "issuer": self.issuer,
            "jwks_uri": format!("{}/jwks.json", self.issuer),
            "authorization_endpoint": "urn:crucible:programmatic_authorization",
            "response_types_supported": ["id_token"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["ES256"],
            "claims_supported": ["iss", "sub", "aud", "iat", "exp", "jti"],
        })
    }

    fn jwks(&self) -> JwkSet {
        signing::published(&self.key, self.previous_key.as_ref())
    }

    pub async fn sdk_config(self: Arc<Self>) -> aws_config::SdkConfig {
        let role = self.role.as_str().to_string();
        crucible_crypto::aws::web_identity_config(role, SUBJECT.to_string(), move || {
            Ok(self.token(crate::clock::unix_secs())?)
        })
        .await
    }
}

pub(crate) trait SpokeTokenReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        cluster: &'a str,
        token: String,
        audience: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TokenReviewStatus, String>> + Send + 'a>>;
}

impl SpokeTokenReviewer for ClusterClients {
    fn review<'a>(
        &'a self,
        cluster: &'a str,
        token: String,
        audience: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TokenReviewStatus, String>> + Send + 'a>> {
        Box::pin(async move {
            let client = self
                .client(cluster)
                .await
                .map_err(|e| format!("connecting to cluster {cluster}: {e}"))?;
            let review = TokenReview {
                spec: TokenReviewSpec {
                    token: Some(token),
                    audiences: Some(vec![audience.to_string()]),
                },
                ..Default::default()
            };
            Api::<TokenReview>::all(client)
                .create(&PostParams::default(), &review)
                .await
                .map_err(|e| format!("TokenReview on {cluster} failed: {e}"))?
                .status
                .ok_or_else(|| format!("TokenReview on {cluster} returned no status"))
        })
    }
}

pub(crate) struct KueueFederation {
    clusters: BTreeSet<String>,
    allowed_users: BTreeSet<String>,
    reviewer: Arc<dyn SpokeTokenReviewer>,
}

impl KueueFederation {
    pub(crate) fn from_kueue(
        kueue: &crucible::deploy::profile::KueueCfg,
        reviewer: Arc<dyn SpokeTokenReviewer>,
    ) -> Self {
        let mut allowed_users = BTreeSet::new();
        allowed_users.insert(format!(
            "system:serviceaccount:{}:crucible-kueue",
            kueue.namespace
        ));
        if kueue.people {
            allowed_users.insert(format!(
                "system:serviceaccount:{}:crucible-kueue-people",
                kueue.namespace
            ));
        }
        Self {
            clusters: kueue.clusters.iter().cloned().collect(),
            allowed_users,
            reviewer,
        }
    }
}

#[derive(Clone)]
struct TokenState {
    identity: Arc<AwsIdentity>,
    kueue: Arc<KueueFederation>,
}

#[derive(Deserialize)]
struct TokenQuery {
    cluster: String,
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

async fn exchange_token(
    State(state): State<TokenState>,
    Query(query): Query<TokenQuery>,
    headers: HeaderMap,
) -> Response {
    if !state.kueue.clusters.contains(&query.cluster) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "cluster is not configured for kueue federation"})),
        )
            .into_response();
    }
    let Some(sa_token) = bearer(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing bearer service account token"})),
        )
            .into_response();
    };
    let status = match state
        .kueue
        .reviewer
        .review(
            &query.cluster,
            sa_token.to_string(),
            state.identity.issuer(),
        )
        .await
    {
        Ok(status) => status,
        Err(reason) => {
            tracing::warn!(cluster = %query.cluster, %reason, "kueue AWS token review failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "spoke token review unavailable"})),
            )
                .into_response();
        }
    };
    let username = status
        .authenticated
        .filter(|&ok| ok)
        .and(status.user)
        .and_then(|u| u.username);
    if !username
        .as_deref()
        .is_some_and(|u| state.kueue.allowed_users.contains(u))
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "service account is not authorized for kueue AWS federation"})),
        )
            .into_response();
    }
    let subject = format!("crucible-kueue:{}", query.cluster);
    match state
        .identity
        .token_for(&subject, crate::clock::unix_secs())
    {
        Ok(token) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"token": token, "expires_in": TOKEN_TTL_SECS})),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(cluster = %query.cluster, error = %err, "signing kueue AWS token failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "signing AWS token failed"})),
            )
                .into_response()
        }
    }
}

pub(crate) fn router(identity: Arc<AwsIdentity>, kueue: Option<KueueFederation>) -> Router {
    let discovery = identity.discovery();
    let jwks = identity.jwks();
    let router = Router::new()
        .route(
            DISCOVERY_PATH,
            get(move || async move { public(Json(discovery)) }),
        )
        .route(JWKS_PATH, get(move || async move { public(Json(jwks)) }));
    match kueue {
        Some(kueue) => router.route(
            TOKEN_PATH,
            post(exchange_token).with_state(TokenState {
                identity,
                kueue: Arc::new(kueue),
            }),
        ),
        None => router,
    }
}

fn public(body: impl IntoResponse) -> Response {
    ([(header::CACHE_CONTROL, "public, max-age=60")], body).into_response()
}

#[cfg(test)]
mod tests {
    use crate::agent_auth::testing::{EcKey, now};
    use crate::aws_identity::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
    use tower::ServiceExt;

    const ROLE: &str = "arn:aws:iam::123456789012:role/crucible";
    const BASE: &str = "https://controller.example.com";

    fn key() -> SigningKey {
        SigningKey::from_pem(EcKey::generate().pem().as_bytes()).unwrap()
    }

    async fn body(router: &Router, path: &str) -> Vec<u8> {
        let res = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        to_bytes(res.into_body(), 1 << 20).await.unwrap().to_vec()
    }

    #[tokio::test]
    async fn a_token_verifies_against_what_the_issuer_publishes() {
        let previous = key();
        let previous_kid = previous.kid().to_string();
        let identity = Arc::new(AwsIdentity::new(ROLE, BASE, key(), Some(previous)).unwrap());
        let router = router(identity.clone(), None);

        let discovery: serde_json::Value =
            serde_json::from_slice(&body(&router, DISCOVERY_PATH).await).unwrap();
        assert_eq!(discovery["issuer"], "https://controller.example.com/aws");
        let jwks_path = discovery["jwks_uri"]
            .as_str()
            .unwrap()
            .strip_prefix(BASE)
            .unwrap();
        let jwks: JwkSet = serde_json::from_slice(&body(&router, jwks_path).await).unwrap();
        assert!(jwks.find(&previous_kid).is_some());

        let token = identity.token(now()).unwrap();
        let header = decode_header(&token).unwrap();
        assert_eq!(header.typ.as_deref(), Some("JWT"));
        let jwk = jwks.find(&header.kid.unwrap()).unwrap();
        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_audience(&[AUDIENCE]);
        validation.set_issuer(&[identity.issuer()]);
        let claims =
            decode::<serde_json::Value>(&token, &DecodingKey::from_jwk(jwk).unwrap(), &validation)
                .unwrap()
                .claims;
        assert_eq!(claims["sub"], SUBJECT);
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            TOKEN_TTL_SECS
        );
    }

    #[test]
    fn only_iam_roles_and_https_origins_are_accepted() {
        for role in [
            "",
            "crucible",
            "arn:aws:iam::123:role/crucible",
            "arn:aws:iam::123456789012:user/crucible",
            "arn:aws:iam::123456789012:role/",
            "arn:aws:s3:::bucket",
        ] {
            assert!(AwsIdentity::new(role, BASE, key(), None).is_err(), "{role}");
        }
        for base in [
            "http://controller.example.com",
            "https://controller.example.com/path",
            "https://controller.example.com?x=1",
            "https://:secret@controller.example.com",
            "controller.example.com",
        ] {
            assert!(AwsIdentity::new(ROLE, base, key(), None).is_err(), "{base}");
        }
        assert!(
            AwsIdentity::new(
                "arn:aws-us-gov:iam::123456789012:role/a/b",
                BASE,
                key(),
                None
            )
            .is_ok()
        );
    }

    #[tokio::test]
    #[ignore = "needs an STS that trusts CRUCIBLE_TEST_AWS_ISSUER, at AWS_ENDPOINT_URL"]
    async fn a_real_sts_trades_the_token_for_bucket_access() {
        let issuer = std::env::var("CRUCIBLE_TEST_AWS_ISSUER").unwrap();
        let port = Url::parse(&issuer).unwrap().port().unwrap();
        let identity = Arc::new(AwsIdentity {
            issuer,
            role: RoleArn(std::env::var("CRUCIBLE_TEST_AWS_ROLE").unwrap()),
            key: key(),
            previous_key: None,
        });
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .unwrap();
        let app = router(identity.clone(), None);
        tokio::spawn(async move { axum::serve(listener, app).await });

        let bucket = format!("aws-identity-{}", uuid::Uuid::now_v7().simple());
        let objects = crucible_objects::ObjectStore::from_sdk_config(
            &identity.sdk_config().await,
            format!("s3://{bucket}").parse().unwrap(),
        );
        objects.create_bucket().await.unwrap();
        objects.put("k", b"evidence".to_vec()).await.unwrap();
        let got = objects.get("k").await.unwrap();
        assert_eq!(got, b"evidence");
    }

    struct StubReviewer {
        result: Result<TokenReviewStatus, String>,
    }

    impl SpokeTokenReviewer for StubReviewer {
        fn review<'a>(
            &'a self,
            _cluster: &'a str,
            _token: String,
            audience: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<TokenReviewStatus, String>> + Send + 'a>> {
            assert_eq!(audience, "https://controller.example.com/aws");
            let res = self.result.clone();
            Box::pin(async move { res })
        }
    }

    fn federation(result: Result<TokenReviewStatus, String>) -> KueueFederation {
        KueueFederation {
            clusters: BTreeSet::from(["pirate".to_string()]),
            allowed_users: BTreeSet::from([
                "system:serviceaccount:crucible-system:crucible-kueue".to_string(),
                "system:serviceaccount:crucible-system:crucible-kueue-people".to_string(),
            ]),
            reviewer: Arc::new(StubReviewer { result }),
        }
    }

    fn authenticated(username: &str) -> Result<TokenReviewStatus, String> {
        Ok(TokenReviewStatus {
            authenticated: Some(true),
            user: Some(k8s_openapi::api::authentication::v1::UserInfo {
                username: Some(username.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn kueue_service_accounts_exchange_spoke_tokens_for_aws_jwts() {
        let identity = Arc::new(AwsIdentity::new(ROLE, BASE, key(), None).unwrap());
        let app = router(
            identity.clone(),
            Some(federation(authenticated(
                "system:serviceaccount:crucible-system:crucible-kueue-people",
            ))),
        );
        let res = app
            .clone()
            .oneshot(
                Request::post("/aws/token?cluster=pirate")
                    .header(header::AUTHORIZATION, "Bearer spoke-sa-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let payload: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        let token = payload["token"].as_str().unwrap();
        let jwks: JwkSet = serde_json::from_slice(&body(&app, JWKS_PATH).await).unwrap();
        let header = decode_header(token).unwrap();
        let jwk = jwks.find(&header.kid.unwrap()).unwrap();
        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_audience(&[AUDIENCE]);
        validation.set_issuer(&[identity.issuer()]);
        let claims =
            decode::<serde_json::Value>(token, &DecodingKey::from_jwk(jwk).unwrap(), &validation)
                .unwrap()
                .claims;
        assert_eq!(claims["sub"], "crucible-kueue:pirate");
    }

    #[tokio::test]
    async fn kueue_token_exchange_refuses_unauthorized_callers_and_unknown_clusters() {
        let identity = Arc::new(AwsIdentity::new(ROLE, BASE, key(), None).unwrap());
        let app = router(
            identity.clone(),
            Some(federation(authenticated(
                "system:serviceaccount:crucible-system:other",
            ))),
        );
        let wrong_sa = app
            .clone()
            .oneshot(
                Request::post("/aws/token?cluster=pirate")
                    .header(header::AUTHORIZATION, "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_sa.status(), StatusCode::FORBIDDEN);

        let wrong_cluster = app
            .clone()
            .oneshot(
                Request::post("/aws/token?cluster=other")
                    .header(header::AUTHORIZATION, "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_cluster.status(), StatusCode::FORBIDDEN);

        let missing_auth = app
            .oneshot(
                Request::post("/aws/token?cluster=pirate")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_auth.status(), StatusCode::UNAUTHORIZED);

        let unavailable = router(identity, Some(federation(Err("spoke down".into()))))
            .oneshot(
                Request::post("/aws/token?cluster=pirate")
                    .header(header::AUTHORIZATION, "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
