//! The AWS SDK over system OpenSSL.

use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider, future};
use aws_smithy_runtime_api::client::result::ConnectorError;
use std::time::{Duration, SystemTime};

const READ_TIMEOUT: Duration = Duration::from_secs(120);

pub async fn sdk_config() -> aws_config::SdkConfig {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .http_client(http_client())
        .load()
        .await
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub async fn web_identity_config(
    role_arn: String,
    session_name: String,
    token: impl Fn() -> Result<String, BoxError> + Send + Sync + 'static,
) -> aws_config::SdkConfig {
    let base = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .http_client(http_client())
        .no_credentials()
        .load()
        .await;
    let provider = WebIdentity {
        sts: aws_sdk_sts::Client::new(&base),
        role_arn,
        session_name,
        token: Box::new(token),
    };
    base.into_builder()
        .credentials_provider(SharedCredentialsProvider::new(provider))
        .build()
}

struct WebIdentity {
    sts: aws_sdk_sts::Client,
    role_arn: String,
    session_name: String,
    token: Box<dyn Fn() -> Result<String, BoxError> + Send + Sync>,
}

impl std::fmt::Debug for WebIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebIdentity")
            .field("role_arn", &self.role_arn)
            .finish_non_exhaustive()
    }
}

impl WebIdentity {
    async fn assume(&self) -> Result<Credentials, CredentialsError> {
        let token = (self.token)().map_err(CredentialsError::provider_error)?;
        let credentials = self
            .sts
            .assume_role_with_web_identity()
            .role_arn(&self.role_arn)
            .role_session_name(&self.session_name)
            .web_identity_token(token)
            .send()
            .await
            .map_err(CredentialsError::provider_error)?
            .credentials
            .ok_or_else(|| CredentialsError::unhandled("STS returned no credentials"))?;
        let expiry =
            SystemTime::try_from(credentials.expiration).map_err(CredentialsError::unhandled)?;
        Ok(Credentials::new(
            credentials.access_key_id,
            credentials.secret_access_key,
            Some(credentials.session_token),
            Some(expiry),
            "WebIdentity",
        ))
    }
}

impl ProvideCredentials for WebIdentity {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(self.assume())
    }
}

pub fn http_client() -> aws_smithy_runtime_api::client::http::SharedHttpClient {
    aws_smithy_runtime_api::client::http::http_client_fn(|settings, _| {
        let mut builder = reqwest::Client::builder();
        if let Some(t) = settings.connect_timeout() {
            builder = builder.connect_timeout(t);
        }
        builder = builder.read_timeout(settings.read_timeout().unwrap_or(READ_TIMEOUT));
        let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        aws_smithy_runtime_api::client::http::SharedHttpConnector::new(ReqwestConnector(client))
    })
}

fn connector_error(e: reqwest::Error) -> ConnectorError {
    match e.is_timeout() {
        true => ConnectorError::timeout(e.into()),
        false => ConnectorError::io(e.into()),
    }
}

#[derive(Debug, Clone)]
struct ReqwestConnector(reqwest::Client);

impl aws_smithy_runtime_api::client::http::HttpConnector for ReqwestConnector {
    fn call(
        &self,
        request: aws_smithy_runtime_api::http::Request,
    ) -> aws_smithy_runtime_api::client::http::HttpConnectorFuture {
        let client = self.0.clone();
        aws_smithy_runtime_api::client::http::HttpConnectorFuture::new(async move {
            use http_body_util::BodyExt;

            let http_req = request
                .try_into_http1x()
                .map_err(|e| ConnectorError::other(e.into(), None))?;
            let (parts, body) = http_req.into_parts();
            let collected = body
                .collect()
                .await
                .map_err(|e| ConnectorError::other(e, None))?
                .to_bytes();
            let mut req_builder = client.request(parts.method, parts.uri.to_string());
            for (name, value) in &parts.headers {
                req_builder = req_builder.header(name, value);
            }
            let resp = req_builder
                .body(collected)
                .send()
                .await
                .map_err(connector_error)?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let bytes = resp.bytes().await.map_err(connector_error)?;
            let mut resp_builder =
                aws_smithy_runtime_api::http::Response::new(status.into(), bytes.into());
            for (name, value) in &headers {
                if let Ok(v) = value.to_str() {
                    resp_builder
                        .headers_mut()
                        .append(name.as_str().to_string(), v.to_string());
                }
            }
            Ok(resp_builder)
        })
    }
}
