//! The AWS SDK over system OpenSSL.

use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider, future};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_types::body::SdkBody;
use bytes::Bytes;
use futures_util::{Stream, TryStreamExt};
use http_body::Frame;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

const READ_TIMEOUT: Duration = Duration::from_secs(120);

pub async fn sdk_config() -> aws_config::SdkConfig {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .http_client(http_client())
        .load()
        .await
}

pub fn static_config(
    endpoint: impl Into<String>,
    region: &'static str,
    access_key: impl Into<String>,
    secret_key: impl Into<String>,
) -> aws_config::SdkConfig {
    let creds = Credentials::new(access_key, secret_key, None, None, "static");
    aws_config::SdkConfig::builder()
        .endpoint_url(endpoint)
        .region(aws_config::Region::new(region))
        .credentials_provider(SharedCredentialsProvider::new(creds))
        .behavior_version(aws_config::BehaviorVersion::latest())
        .http_client(http_client())
        .build()
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type TokenFuture = Pin<Box<dyn std::future::Future<Output = Result<String, BoxError>> + Send>>;

pub async fn web_identity_config(
    role_arn: String,
    session_name: String,
    token: impl Fn() -> Result<String, BoxError> + Send + Sync + 'static,
) -> aws_config::SdkConfig {
    let token = std::sync::Arc::new(token);
    web_identity_config_async(role_arn, session_name, move || {
        let res = token();
        Box::pin(async move { res })
    })
    .await
}

pub async fn web_identity_config_async(
    role_arn: String,
    session_name: String,
    token: impl Fn() -> TokenFuture + Send + Sync + 'static,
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
    token: Box<dyn Fn() -> TokenFuture + Send + Sync>,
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
        let token = (self.token)()
            .await
            .map_err(CredentialsError::provider_error)?;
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
            let stream = resp.bytes_stream().map_err(connector_error);
            let body = SdkBody::from_body_1_x(ResponseBody(Mutex::new(Box::pin(stream))));
            let mut resp_builder = aws_smithy_runtime_api::http::Response::new(status.into(), body);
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

type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes, ConnectorError>> + Send>>;

struct ResponseBody(Mutex<ResponseStream>);

impl http_body::Body for ResponseBody {
    type Data = Bytes;
    type Error = ConnectorError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let stream = self
            .get_mut()
            .0
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());
        match stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}
