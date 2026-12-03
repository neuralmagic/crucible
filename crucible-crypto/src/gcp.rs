//! GCP Application Default Credentials (ADC) access-token minting backed by system OpenSSL
//! (RS256 service-account JWTs) and `reqwest` (`native-tls`), replacing `gcp_auth` (which links
//! `ring`/`rustls`).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use serde::Deserialize;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";

#[derive(Debug, thiserror::Error)]
pub enum GcpAuthError {
    #[error("reading GCP credentials file {}: {source}", path.display())]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing GCP credentials JSON: {0}")]
    ParseCreds(#[from] serde_json::Error),
    #[error("unsupported GCP credential type {0:?}")]
    UnsupportedType(String),
    #[error("signing service-account JWT with OpenSSL: {0}")]
    Sign(#[from] openssl::error::ErrorStack),
    #[error("requesting GCP access token: {0}")]
    Http(#[from] reqwest::Error),
    #[error("GCP token endpoint returned {status}: {body}")]
    TokenEndpoint { status: u16, body: String },
    #[error("system clock precedes UNIX epoch")]
    Clock,
    #[error(
        "no GCP ADC found via GOOGLE_APPLICATION_CREDENTIALS, gcloud well-known path, or GCE metadata"
    )]
    NoCredentials,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum AdcFile {
    #[serde(rename = "service_account")]
    ServiceAccount {
        client_email: String,
        private_key: String,
        #[serde(default)]
        token_uri: Option<String>,
    },
    #[serde(rename = "authorized_user")]
    AuthorizedUser {
        client_id: String,
        client_secret: String,
        refresh_token: String,
        #[serde(default)]
        token_uri: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

pub async fn mint_access_token(scopes: &[&str]) -> Result<String, GcpAuthError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;

    if let Ok(path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
        && !path.trim().is_empty()
    {
        return mint_from_file(&client, PathBuf::from(path), scopes).await;
    }

    if let Some(path) = well_known_adc_path()
        && path.exists()
    {
        return mint_from_file(&client, path, scopes).await;
    }

    mint_from_metadata(&client, scopes).await
}

fn well_known_adc_path() -> Option<PathBuf> {
    if let Ok(cfg) = std::env::var("CLOUDSDK_CONFIG")
        && !cfg.trim().is_empty()
    {
        return Some(PathBuf::from(cfg).join("application_default_credentials.json"));
    }
    let home = std::env::var("HOME").ok()?;
    if home.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config/gcloud/application_default_credentials.json"))
}

async fn mint_from_file(
    client: &reqwest::Client,
    path: PathBuf,
    scopes: &[&str],
) -> Result<String, GcpAuthError> {
    let raw =
        std::fs::read_to_string(&path).map_err(|source| GcpAuthError::ReadFile { path, source })?;
    let creds: AdcFile = serde_json::from_str(&raw)?;
    match creds {
        AdcFile::ServiceAccount {
            client_email,
            private_key,
            token_uri,
        } => {
            let uri = token_uri.as_deref().unwrap_or(DEFAULT_TOKEN_URI);
            let assertion = sign_service_account_jwt(&client_email, &private_key, uri, scopes)?;
            let resp = client
                .post(uri)
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    ("assertion", assertion.as_str()),
                ])
                .send()
                .await?;
            parse_token_response(resp).await
        }
        AdcFile::AuthorizedUser {
            client_id,
            client_secret,
            refresh_token,
            token_uri,
        } => {
            let uri = token_uri.as_deref().unwrap_or(DEFAULT_TOKEN_URI);
            let resp = client
                .post(uri)
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", client_id.as_str()),
                    ("client_secret", client_secret.as_str()),
                    ("refresh_token", refresh_token.as_str()),
                ])
                .send()
                .await?;
            parse_token_response(resp).await
        }
        AdcFile::Other => Err(GcpAuthError::UnsupportedType("unknown".to_string())),
    }
}

async fn mint_from_metadata(
    client: &reqwest::Client,
    scopes: &[&str],
) -> Result<String, GcpAuthError> {
    let url = if scopes.is_empty() {
        METADATA_TOKEN_URL.to_string()
    } else {
        format!("{METADATA_TOKEN_URL}?scopes={}", scopes.join(","))
    };
    let resp = client
        .get(&url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
        .map_err(|_| GcpAuthError::NoCredentials)?;
    parse_token_response(resp).await
}

async fn parse_token_response(resp: reqwest::Response) -> Result<String, GcpAuthError> {
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(GcpAuthError::TokenEndpoint {
            status: status.as_u16(),
            body,
        });
    }
    let parsed: TokenResponse = resp.json().await?;
    Ok(parsed.access_token)
}

fn sign_service_account_jwt(
    client_email: &str,
    private_key_pem: &str,
    token_uri: &str,
    scopes: &[&str],
) -> Result<String, GcpAuthError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| GcpAuthError::Clock)?
        .as_secs();
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = serde_json::json!({
        "iss": client_email,
        "scope": scopes.join(" "),
        "aud": token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?);
    let signing_input = format!("{header}.{payload}");

    let pkey = PKey::private_key_from_pem(private_key_pem.as_bytes())?;
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey)?;
    signer.update(signing_input.as_bytes())?;
    let sig = signer.sign_to_vec()?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

#[cfg(test)]
mod tests {
    use crate::gcp::sign_service_account_jwt;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::sign::Verifier;

    #[test]
    fn service_account_jwt_verifies_with_openssl_rs256() {
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();
        let priv_pem = String::from_utf8(pkey.private_key_to_pem_pkcs8().unwrap()).unwrap();

        let jwt = sign_service_account_jwt(
            "svc@proj.iam.gserviceaccount.com",
            &priv_pem,
            "https://oauth2.googleapis.com/token",
            &["https://www.googleapis.com/auth/cloud-platform"],
        )
        .unwrap();

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let mut verifier = Verifier::new(MessageDigest::sha256(), &pkey).unwrap();
        assert!(
            verifier
                .verify_oneshot(&sig, signing_input.as_bytes())
                .unwrap()
        );
    }
}
