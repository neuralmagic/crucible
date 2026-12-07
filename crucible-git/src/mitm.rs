//! GitHub, as the run's tasks see it, so they use plain `gh` and `git`. The pod maps GitHub's
//! hostnames to loopback, where this listener answers with a leaf certificate from a CA minted for
//! this run; the decrypted request is decided by [`crate::policy`] and leaves with the run's token
//! in place of the placeholder the task holds. No other host reaches `crucible-git`.
//!
//! ```text
//!   task ──https://api.github.com──▶ 127.0.0.1:443 (run CA) ─▶ policy ─▶ token swapped ─▶ GitHub
//!   task ──https://pypi.org────────▶ pypi.org
//! ```

use crate::relay::{Caller, Relay};
use anyhow::{Context, Result};
use axum::body::Body;
use crucible_crypto::x509::{MlDsaCa, OpenSslP384KeyPair, random_serial_number};
use hyper_util::rt::TokioIo;
use openssl::ssl::{NameType, SniError, Ssl, SslAcceptor, SslContext, SslMethod};
use openssl::x509::X509;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyUsagePurpose, SanType,
};
use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crucible_contract::git::GITHUB_HOSTS as INTERCEPTED;

/// Where an image keeps the system's trusted roots, first match wins.
const SYSTEM_ROOTS: [&str; 3] = [
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/ssl/cert.pem",
];

#[derive(Debug, thiserror::Error)]
#[error("the certificate cache lock is poisoned")]
struct CachePoisoned;

/// The run's CA and the server contexts it has issued, one per intercepted host.
pub struct Mitm {
    ca: CertifiedIssuer<'static, OpenSslP384KeyPair>,
    ca_x509: X509,
    ml_dsa_ca: Option<MlDsaCa>,
    contexts: Mutex<HashMap<String, SslContext>>,
    relay: Arc<Relay>,
}

impl Mitm {
    pub fn new(relay: Arc<Relay>) -> Result<Self> {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "crucible-git run CA");
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.serial_number = Some(random_serial_number()?);
        let ca = CertifiedIssuer::self_signed(params, OpenSslP384KeyPair::generate()?)
            .context("minting the run CA")?;
        let ca_x509 = X509::from_der(ca.der()).context("parsing the run CA certificate")?;
        let ml_dsa_ca = MlDsaCa::generate("crucible-git run CA (ML-DSA-65)")
            .context("minting ML-DSA run CA")?;
        Ok(Self {
            ca,
            ca_x509,
            ml_dsa_ca,
            contexts: Mutex::new(HashMap::new()),
            relay,
        })
    }

    /// Write the CA certificate, and a bundle of the system's roots plus it, into `dir`.
    pub fn write(&self, dir: &Path) -> Result<()> {
        let mut ca = self.ca.pem();
        if let Some(ml_ca) = &self.ml_dsa_ca {
            if !ca.ends_with('\n') {
                ca.push('\n');
            }
            ca.push_str(&ml_ca.pem().context("encoding ML-DSA run CA")?);
        }
        std::fs::write(dir.join(crucible_contract::git::CA_FILE_NAME), &ca)
            .with_context(|| format!("writing the run CA into {}", dir.display()))?;
        let mut bundle = SYSTEM_ROOTS
            .iter()
            .find_map(|p| std::fs::read_to_string(p).ok())
            .with_context(|| {
                format!(
                    "no system roots at any of {}; tasks would trust the run CA alone",
                    SYSTEM_ROOTS.join(", ")
                )
            })?;
        if !bundle.ends_with('\n') {
            bundle.push('\n');
        }
        bundle.push_str(&ca);
        std::fs::write(dir.join(crucible_contract::git::BUNDLE_FILE_NAME), bundle)
            .with_context(|| format!("writing the CA bundle into {}", dir.display()))
    }

    fn host_context(&self, host: &str) -> Result<SslContext> {
        let mut contexts = self.contexts.lock().map_err(|_| CachePoisoned)?;
        if let Some(ctx) = contexts.get(host) {
            return Ok(ctx.clone());
        }
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, host);
        params.distinguished_name = dn;
        params.subject_alt_names = vec![SanType::DnsName(host.try_into()?)];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.serial_number = Some(random_serial_number()?);
        let key = OpenSslP384KeyPair::generate()?;
        let cert = params.signed_by(&key, &self.ca)?;
        let leaf_x509 = X509::from_der(cert.der()).context("parsing minted leaf certificate")?;

        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server())
            .context("building OpenSSL server acceptor")?;
        builder
            .set_certificate(&leaf_x509)
            .context("setting leaf certificate")?;
        builder
            .add_extra_chain_cert(self.ca_x509.clone())
            .context("adding CA chain certificate")?;
        builder
            .set_private_key(key.as_pkey())
            .context("setting leaf private key")?;
        if let Some(ml_ca) = &self.ml_dsa_ca {
            let (ml_leaf, ml_key) = ml_ca
                .mint_server_leaf(host)
                .context("minting ML-DSA leaf certificate")?;
            builder
                .set_certificate(&ml_leaf)
                .context("setting ML-DSA leaf certificate")?;
            builder
                .set_private_key(&ml_key)
                .context("setting ML-DSA leaf private key")?;
        }
        builder.set_alpn_select_callback(|_, client| {
            openssl::ssl::select_next_proto(b"\x08http/1.1", client)
                .ok_or(openssl::ssl::AlpnError::NOACK)
        });
        let ctx = builder.build().into_context();
        contexts.insert(host.to_string(), ctx.clone());
        Ok(ctx)
    }

    fn base_acceptor(self: &Arc<Self>) -> Result<SslAcceptor> {
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server())
            .context("building OpenSSL SNI acceptor")?;
        let mitm = Arc::clone(self);
        builder.set_servername_callback(move |ssl, _alert| {
            let host = ssl
                .servername(NameType::HOST_NAME)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !INTERCEPTED.contains(&host.as_str()) {
                tracing::info!(%host, "refused TLS for a host crucible-git does not serve");
                return Err(SniError::ALERT_FATAL);
            }
            match mitm.host_context(&host) {
                Ok(ctx) => {
                    ssl.set_ssl_context(&ctx)
                        .map_err(|_| SniError::ALERT_FATAL)?;
                    Ok(())
                }
                Err(e) => {
                    tracing::warn!(%host, error = %e, "minting host TLS context failed");
                    Err(SniError::ALERT_FATAL)
                }
            }
        });
        Ok(builder.build())
    }
}

/// Serve GitHub over TLS on `listener`, which the pod's `hostAliases` point GitHub's hostnames
/// at: the ClientHello's SNI picks the host, and so the certificate and the policy.
pub async fn serve(mitm: Arc<Mitm>, listener: tokio::net::TcpListener) -> Result<()> {
    let acceptor = Arc::new(mitm.base_acceptor()?);
    loop {
        let (stream, _) = listener.accept().await?;
        let mitm = mitm.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            if let Err(e) = accept(mitm, acceptor, stream).await {
                tracing::debug!(error = %e, "TLS connection ended");
            }
        });
    }
}

async fn accept(
    mitm: Arc<Mitm>,
    acceptor: Arc<SslAcceptor>,
    stream: tokio::net::TcpStream,
) -> Result<()> {
    let ssl = Ssl::new(acceptor.context()).context("creating OpenSSL session")?;
    let mut tls = tokio_openssl::SslStream::new(ssl, stream).context("wrapping TCP stream")?;
    Pin::new(&mut tls)
        .accept()
        .await
        .context("completing TLS handshake")?;
    let host = tls
        .ssl()
        .servername(NameType::HOST_NAME)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !INTERCEPTED.contains(&host.as_str()) {
        return Ok(());
    }
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let mitm = mitm.clone();
        let host = host.clone();
        async move {
            Ok::<_, std::convert::Infallible>(
                mitm.relay
                    .relay(&host, req.map(Body::new), Caller::Task)
                    .await,
            )
        }
    });
    hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .await?;
    Ok(())
}
