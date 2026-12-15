//! The controller as an OIDC issuer AWS IAM trusts, for clusters whose own service account issuer
//! AWS cannot reach. Discovery and keys are served under `<CONTROLLER_EXTERNAL_URL>/aws`.

use crate::oidc_mirror::external_url_from_env;
use crate::signing::{self, KeyError, MintError, SigningKey, SigningKeys};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, http::header, routing::get};
use jsonwebtoken::jwk::JwkSet;
use serde_json::json;
use std::str::FromStr;
use std::sync::Arc;
use url::Url;

pub(crate) const ROLE_VAR: &str = "CONTROLLER_AWS_ROLE_ARN";
const ISSUER_PATH: &str = "/aws";
const DISCOVERY_PATH: &str = "/aws/.well-known/openid-configuration";
const JWKS_PATH: &str = "/aws/jwks.json";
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
        self.key.sign(
            "JWT",
            &json!({
                "iss": self.issuer,
                "sub": SUBJECT,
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

pub(crate) fn router(identity: &AwsIdentity) -> Router {
    let discovery = identity.discovery();
    let jwks = identity.jwks();
    Router::new()
        .route(
            DISCOVERY_PATH,
            get(move || async move { public(Json(discovery)) }),
        )
        .route(JWKS_PATH, get(move || async move { public(Json(jwks)) }))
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
        let identity = AwsIdentity::new(ROLE, BASE, key(), Some(previous)).unwrap();
        let router = router(&identity);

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
        let app = router(&identity);
        tokio::spawn(async move { axum::serve(listener, app).await });

        let s3 = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::from(&identity.sdk_config().await)
                .force_path_style(true)
                .build(),
        );
        let bucket = format!("aws-identity-{}", uuid::Uuid::now_v7().simple());
        s3.create_bucket().bucket(&bucket).send().await.unwrap();
        s3.put_object()
            .bucket(&bucket)
            .key("k")
            .body(b"evidence".to_vec().into())
            .send()
            .await
            .unwrap();
        let got = s3.get_object().bucket(&bucket).key("k").send().await;
        let got = got.unwrap().body.collect().await.unwrap().into_bytes();
        assert_eq!(got.as_ref(), b"evidence");
    }
}
