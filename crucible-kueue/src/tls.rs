//! TLS listener for serving `crucible-kueue` over HTTPS using OpenSSL 3. Reloads the certificate
//! chain and private key when their modification times change so cluster-managed serving certs
//! rotate without restarting the server.

use anyhow::{Context, Result};
use openssl::ssl::{Ssl, SslAcceptor, SslFiletype, SslMethod};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_openssl::SslStream;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_QUEUE: usize = 128;

/// PEM certificate chain and private key files served by [`TlsListener`].
#[derive(Debug, Clone)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// An [`axum::serve::Listener`] that terminates TLS with OpenSSL and hot-reloads rotated PEMs.
pub struct TlsListener {
    local_addr: SocketAddr,
    rx: mpsc::Receiver<(SslStream<TcpStream>, SocketAddr)>,
    accept_task: JoinHandle<()>,
}

impl TlsListener {
    pub fn bind(listener: TcpListener, files: TlsFiles) -> Result<Self> {
        let local_addr = listener.local_addr().context("reading listener address")?;
        let mut acceptor = Arc::new(build_acceptor(&files)?);
        let mut stamp = file_stamp(&files);
        let (tx, rx) = mpsc::channel(ACCEPT_QUEUE);
        let accept_task = tokio::spawn(async move {
            loop {
                let (tcp, addr) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(error) => {
                        tracing::warn!(%error, "tls tcp accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let next_stamp = file_stamp(&files);
                if next_stamp != stamp {
                    match build_acceptor(&files) {
                        Ok(reloaded) => {
                            acceptor = Arc::new(reloaded);
                            stamp = next_stamp;
                            tracing::info!(
                                cert = %files.cert.display(),
                                "reloaded tls serving certificate"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                cert = %files.cert.display(),
                                "failed to reload tls serving certificate; keeping previous"
                            );
                        }
                    }
                }
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let ssl = match Ssl::new(acceptor.context()) {
                        Ok(ssl) => ssl,
                        Err(error) => {
                            tracing::debug!(%error, %addr, "failed to create ssl session");
                            return;
                        }
                    };
                    let mut stream = match SslStream::new(ssl, tcp) {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::debug!(%error, %addr, "failed to wrap tcp stream in ssl");
                            return;
                        }
                    };
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, Pin::new(&mut stream).accept())
                        .await
                    {
                        Ok(Ok(())) => {
                            let _ = tx.send((stream, addr)).await;
                        }
                        Ok(Err(error)) => {
                            tracing::debug!(%error, %addr, "tls handshake failed");
                        }
                        Err(_) => {
                            tracing::debug!(%addr, "tls handshake timed out");
                        }
                    }
                });
            }
        });
        Ok(Self {
            local_addr,
            rx,
            accept_task,
        })
    }
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = SslStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(pair) => pair,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

fn build_acceptor(files: &TlsFiles) -> Result<SslAcceptor> {
    let mut builder =
        SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).context("creating ssl acceptor")?;
    builder
        .set_certificate_chain_file(&files.cert)
        .with_context(|| format!("loading tls certificate {}", files.cert.display()))?;
    builder
        .set_private_key_file(&files.key, SslFiletype::PEM)
        .with_context(|| format!("loading tls private key {}", files.key.display()))?;
    builder
        .check_private_key()
        .context("verifying tls private key matches certificate")?;
    Ok(builder.build())
}

fn file_stamp(files: &TlsFiles) -> (Option<SystemTime>, Option<SystemTime>) {
    (mtime(&files.cert), mtime(&files.key))
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

#[cfg(test)]
mod tests {
    use crate::tls::{TlsFiles, TlsListener};
    use axum::Router;
    use axum::routing::get;
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::extension::{BasicConstraints, ExtendedKeyUsage, SubjectAlternativeName};
    use openssl::x509::{X509Builder, X509NameBuilder};

    fn self_signed_loopback() -> (Vec<u8>, Vec<u8>) {
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "127.0.0.1").unwrap();
        let name = name.build();
        let mut builder = X509Builder::new().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&pkey).unwrap();
        builder
            .set_not_before(Asn1Time::days_from_now(0).unwrap().as_ref())
            .unwrap();
        builder
            .set_not_after(Asn1Time::days_from_now(1).unwrap().as_ref())
            .unwrap();
        let bc = BasicConstraints::new().critical().ca().build().unwrap();
        builder.append_extension(bc).unwrap();
        let eku = ExtendedKeyUsage::new().server_auth().build().unwrap();
        builder.append_extension(eku).unwrap();
        let san = SubjectAlternativeName::new()
            .ip("127.0.0.1")
            .build(&builder.x509v3_context(None, None))
            .unwrap();
        builder.append_extension(san).unwrap();
        builder.sign(&pkey, MessageDigest::sha256()).unwrap();
        (
            builder.build().to_pem().unwrap(),
            pkey.private_key_to_pem_pkcs8().unwrap(),
        )
    }

    #[tokio::test]
    async fn tls_listener_serves_https_and_rejects_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert!(
            TlsListener::bind(
                missing,
                TlsFiles {
                    cert: dir.path().join("missing.crt"),
                    key: dir.path().join("missing.key"),
                },
            )
            .is_err()
        );

        let (cert_pem, key_pem) = self_signed_loopback();
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");
        std::fs::write(&cert_path, &cert_pem).unwrap();
        std::fs::write(&key_path, &key_pem).unwrap();

        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let tls = TlsListener::bind(
            tcp,
            TlsFiles {
                cert: cert_path,
                key: key_path,
            },
        )
        .unwrap();
        let app = Router::new().route("/healthz", get(|| async { "ok" }));
        let server = tokio::spawn(async move { axum::serve(tls, app).await });

        let cert = reqwest::Certificate::from_pem(&cert_pem).unwrap();
        let client = reqwest::Client::builder()
            .add_root_certificate(cert)
            .build()
            .unwrap();
        let resp = client
            .get(format!("https://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");
        server.abort();
    }
}
