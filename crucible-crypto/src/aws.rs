//! The AWS SDK over system OpenSSL.

pub async fn sdk_config() -> aws_config::SdkConfig {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .http_client(http_client())
        .load()
        .await
}

pub fn http_client() -> aws_smithy_runtime_api::client::http::SharedHttpClient {
    aws_smithy_runtime_api::client::http::http_client_fn(|settings, _| {
        let mut builder = reqwest::Client::builder();
        if let Some(t) = settings.connect_timeout() {
            builder = builder.connect_timeout(t);
        }
        if let Some(t) = settings.read_timeout() {
            builder = builder.read_timeout(t);
        }
        let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        aws_smithy_runtime_api::client::http::SharedHttpConnector::new(ReqwestConnector(client))
    })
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
            use aws_smithy_runtime_api::client::result::ConnectorError;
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
                .map_err(|e| ConnectorError::io(e.into()))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| ConnectorError::io(e.into()))?;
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
