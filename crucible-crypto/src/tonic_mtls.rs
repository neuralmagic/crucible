//! OpenSSL mTLS connector for `tonic` 0.14 channels, dynamically linked to system `libssl.so.3`.

use hyper_util::rt::TokioIo;
use openssl::pkey::PKey;
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use openssl::x509::X509;
use openssl::x509::store::X509StoreBuilder;
use std::pin::Pin;
use std::time::Duration;
use tokio::net::TcpStream;
use tonic::transport::{Channel, Endpoint};

#[derive(Debug, thiserror::Error)]
pub enum TonicTlsError {
    #[error("configuring OpenSSL mTLS connector: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),
    #[error("parsing tonic endpoint URI: {0}")]
    Endpoint(#[from] tonic::transport::Error),
}

pub fn connect_mtls_lazy(
    endpoint_uri: String,
    ca_pem: &[u8],
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
    connect_timeout: Duration,
) -> Result<Channel, TonicTlsError> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())?;
    builder.set_verify(SslVerifyMode::PEER);

    let mut store = X509StoreBuilder::new()?;
    for cert in X509::stack_from_pem(ca_pem)? {
        store.add_cert(cert)?;
    }
    builder.set_verify_cert_store(store.build())?;

    let mut chain = X509::stack_from_pem(client_cert_pem)?;
    if let Some(leaf) = chain.first() {
        builder.set_certificate(leaf)?;
        for extra in chain.drain(1..) {
            builder.add_extra_chain_cert(extra)?;
        }
    }
    let key = PKey::private_key_from_pem(client_key_pem)?;
    builder.set_private_key(&key)?;
    builder.set_alpn_protos(b"\x02h2")?;
    let connector = builder.build();

    let endpoint = Endpoint::from_shared(endpoint_uri)?.connect_timeout(connect_timeout);
    Ok(
        endpoint.connect_with_connector_lazy(tower::service_fn(move |uri: http::Uri| {
            let connector = connector.clone();
            async move {
                let host = uri
                    .host()
                    .ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing host")
                    })?
                    .to_owned();
                let port = uri.port_u16().unwrap_or(443);
                let tcp = TcpStream::connect((host.as_str(), port)).await?;
                let ssl = connector
                    .configure()
                    .map_err(std::io::Error::other)?
                    .into_ssl(&host)
                    .map_err(std::io::Error::other)?;
                let mut stream =
                    tokio_openssl::SslStream::new(ssl, tcp).map_err(std::io::Error::other)?;
                Pin::new(&mut stream)
                    .connect()
                    .await
                    .map_err(std::io::Error::other)?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        })),
    )
}

pub async fn connect_tls(
    endpoint_uri: String,
    ca_pem: Option<&[u8]>,
    tls_domain: Option<String>,
    connect_timeout: Duration,
    timeout: Duration,
) -> Result<Channel, TonicTlsError> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())?;
    builder.set_verify(SslVerifyMode::PEER);

    if let Some(pem) = ca_pem {
        let mut store = X509StoreBuilder::new()?;
        for cert in X509::stack_from_pem(pem)? {
            store.add_cert(cert)?;
        }
        builder.set_verify_cert_store(store.build())?;
    } else {
        builder.set_default_verify_paths()?;
    }
    builder.set_alpn_protos(b"\x02h2")?;
    let connector = builder.build();

    let endpoint = Endpoint::from_shared(endpoint_uri)?
        .connect_timeout(connect_timeout)
        .timeout(timeout);
    endpoint
        .connect_with_connector(tower::service_fn(move |uri: http::Uri| {
            let connector = connector.clone();
            let sni_override = tls_domain.clone();
            async move {
                let host = uri
                    .host()
                    .ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing host")
                    })?
                    .to_owned();
                let port = uri.port_u16().unwrap_or(443);
                let tcp = TcpStream::connect((host.as_str(), port)).await?;
                let server_name = sni_override.as_deref().unwrap_or(host.as_str());
                let ssl = connector
                    .configure()
                    .map_err(std::io::Error::other)?
                    .into_ssl(server_name)
                    .map_err(std::io::Error::other)?;
                let mut stream =
                    tokio_openssl::SslStream::new(ssl, tcp).map_err(std::io::Error::other)?;
                Pin::new(&mut stream)
                    .connect()
                    .await
                    .map_err(std::io::Error::other)?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await
        .map_err(TonicTlsError::Endpoint)
}
