//! SPIFFE X.509-SVID Workload API watcher and OpenSSL 3 mTLS helpers.
//!
//! Peer identity is authenticated solely by the single `spiffe://` URI Subject Alternative Name
//! in the peer's X.509-SVID, verified against the SPIRE trust bundle.

use hyper_util::rt::TokioIo;
use openssl::pkey::{PKey, Private};
use openssl::ssl::{Ssl, SslAcceptor, SslConnector, SslMethod, SslRef, SslVerifyMode, SslVersion};
use openssl::x509::X509;
use openssl::x509::store::X509StoreBuilder;
use std::fmt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio_openssl::SslStream;
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, Endpoint, Uri};

const WORKLOAD_API_HEADER: &str = "workload.spiffe.io";
const FETCH_X509_SVID_PATH: &str = "/SpiffeWorkloadAPI/FetchX509SVID";
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum SpiffeMtlsError {
    #[error("invalid SPIFFE ID {got:?}: expected spiffe://<trust-domain>/<path>")]
    InvalidSpiffeId { got: String },
    #[error("invalid DER certificate bundle: {reason}")]
    InvalidDer { reason: &'static str },
    #[error("X.509-SVID certificate chain is empty")]
    EmptyChain,
    #[error("SPIRE trust bundle contains no CA certificates")]
    EmptyBundle,
    #[error("OpenSSL error: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),
    #[error("TLS handshake failed: {0}")]
    Handshake(#[source] openssl::ssl::Error),
    #[error("peer presented no X.509 certificate")]
    MissingPeerCert,
    #[error("peer certificate must carry exactly one spiffe:// URI SAN, found {found:?}")]
    InvalidPeerSan { found: Vec<String> },
    #[error("peer SPIFFE ID {got} is not authorized (expected one of {allowed:?})")]
    UnauthorizedPeer { got: String, allowed: Vec<String> },
    #[error("connecting to SPIFFE Workload API at {socket}: {reason}")]
    WorkloadApi { socket: String, reason: String },
    #[error("SPIFFE Workload API returned no X.509-SVID matching {expected:?} (got {available:?})")]
    NoMatchingSvid {
        expected: String,
        available: Vec<String>,
    },
}

/// A validated `spiffe://<trust-domain>/<path>` identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpiffeId(String);

impl SpiffeId {
    pub fn parse(raw: &str) -> Result<Self, SpiffeMtlsError> {
        let rest =
            raw.strip_prefix("spiffe://")
                .ok_or_else(|| SpiffeMtlsError::InvalidSpiffeId {
                    got: raw.to_string(),
                })?;
        let (trust_domain, path) = match rest.split_once('/') {
            Some((td, p)) => (td, p),
            None => (rest, ""),
        };
        if trust_domain.is_empty()
            || path.is_empty()
            || raw
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(SpiffeMtlsError::InvalidSpiffeId {
                got: raw.to_string(),
            });
        }
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `peer` is this ID or, when this one ends in `/`, one path segment under it:
    /// `spiffe://td/crucible/kueue/ns/run/` covers every workload of that run.
    pub fn covers(&self, peer: &SpiffeId) -> bool {
        match self.0.strip_suffix('/') {
            None => self == peer,
            Some(_) => peer
                .0
                .strip_prefix(&self.0)
                .is_some_and(|rest| !rest.is_empty() && !rest.contains('/')),
        }
    }
}

impl fmt::Display for SpiffeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An X.509-SVID certificate chain, private key, and SPIRE trust bundle.
#[derive(Clone)]
pub struct X509Material {
    spiffe_id: SpiffeId,
    cert_chain: Vec<X509>,
    private_key: PKey<Private>,
    bundle: Vec<X509>,
}

impl fmt::Debug for X509Material {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X509Material")
            .field("spiffe_id", &self.spiffe_id)
            .field("chain_len", &self.cert_chain.len())
            .field("bundle_len", &self.bundle.len())
            .finish()
    }
}

impl X509Material {
    pub fn from_der(
        spiffe_id: SpiffeId,
        cert_chain_der: &[u8],
        key_der: &[u8],
        bundle_der: &[u8],
    ) -> Result<Self, SpiffeMtlsError> {
        let cert_chain = parse_der_certs(cert_chain_der)?;
        if cert_chain.is_empty() {
            return Err(SpiffeMtlsError::EmptyChain);
        }
        let bundle = parse_der_certs(bundle_der)?;
        if bundle.is_empty() {
            return Err(SpiffeMtlsError::EmptyBundle);
        }
        let private_key = PKey::private_key_from_der(key_der)?;
        Ok(Self {
            spiffe_id,
            cert_chain,
            private_key,
            bundle,
        })
    }

    pub fn from_pem(
        spiffe_id: SpiffeId,
        cert_chain_pem: &[u8],
        key_pem: &[u8],
        bundle_pem: &[u8],
    ) -> Result<Self, SpiffeMtlsError> {
        let cert_chain = X509::stack_from_pem(cert_chain_pem)?;
        if cert_chain.is_empty() {
            return Err(SpiffeMtlsError::EmptyChain);
        }
        let bundle = X509::stack_from_pem(bundle_pem)?;
        if bundle.is_empty() {
            return Err(SpiffeMtlsError::EmptyBundle);
        }
        let private_key = PKey::private_key_from_pem(key_pem)?;
        Ok(Self {
            spiffe_id,
            cert_chain,
            private_key,
            bundle,
        })
    }

    pub fn spiffe_id(&self) -> &SpiffeId {
        &self.spiffe_id
    }
}

/// Live-updating source of X.509-SVID material for mTLS handshakes.
#[derive(Clone)]
pub struct SvidStore {
    rx: Arc<watch::Receiver<X509Material>>,
}

impl SvidStore {
    pub fn static_material(material: X509Material) -> Self {
        let (_tx, rx) = watch::channel(material);
        Self { rx: Arc::new(rx) }
    }

    pub async fn watch_workload_api(
        socket_path: &Path,
        expected_path_suffix: Option<String>,
    ) -> Result<Self, SpiffeMtlsError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let (mut stream, initial) = loop {
            let attempt = async {
                let mut s = open_x509_stream(socket_path).await?;
                let mat = next_matching_svid(&mut s, socket_path, expected_path_suffix.as_deref())
                    .await?;
                Ok::<_, SpiffeMtlsError>((s, mat))
            }
            .await;
            match attempt {
                Ok(pair) => break pair,
                Err(err) if tokio::time::Instant::now() < deadline => {
                    tracing::debug!(
                        socket = %socket_path.display(),
                        error = %err,
                        "waiting for SPIRE Workload API to issue matching X.509-SVID"
                    );
                    tokio::time::sleep(INITIAL_RETRY_BACKOFF).await;
                }
                Err(err) => return Err(err),
            }
        };
        let (tx, rx) = watch::channel(initial);
        let socket_owned = socket_path.to_path_buf();
        tokio::spawn(async move {
            let mut backoff = INITIAL_RETRY_BACKOFF;
            loop {
                match next_matching_svid(
                    &mut stream,
                    &socket_owned,
                    expected_path_suffix.as_deref(),
                )
                .await
                {
                    Ok(mat) => {
                        backoff = INITIAL_RETRY_BACKOFF;
                        if tx.send(mat).is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            socket = %socket_owned.display(),
                            error = %err,
                            backoff_secs = backoff.as_secs(),
                            "SPIFFE X.509-SVID stream interrupted; reconnecting"
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_RETRY_BACKOFF);
                        match open_x509_stream(&socket_owned).await {
                            Ok(new_stream) => stream = new_stream,
                            Err(conn_err) => {
                                tracing::warn!(
                                    socket = %socket_owned.display(),
                                    error = %conn_err,
                                    "failed to reconnect to SPIFFE Workload API"
                                );
                            }
                        }
                    }
                }
            }
        });
        Ok(Self { rx: Arc::new(rx) })
    }

    pub fn current(&self) -> X509Material {
        self.rx.borrow().clone()
    }

    pub fn build_acceptor(&self) -> Result<SslAcceptor, SpiffeMtlsError> {
        let mat = self.current();
        let mut builder = SslAcceptor::mozilla_modern_v5(SslMethod::tls_server())?;
        configure_ssl_ctx(
            &mut builder,
            &mat,
            SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
        )?;
        Ok(builder.build())
    }

    pub fn build_connector(&self) -> Result<SslConnector, SpiffeMtlsError> {
        let mat = self.current();
        let mut builder = SslConnector::builder(SslMethod::tls_client())?;
        configure_ssl_ctx(&mut builder, &mat, SslVerifyMode::PEER)?;
        Ok(builder.build())
    }
}

fn configure_ssl_ctx(
    ctx: &mut openssl::ssl::SslContextBuilder,
    mat: &X509Material,
    verify: SslVerifyMode,
) -> Result<(), SpiffeMtlsError> {
    ctx.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    ctx.set_verify(verify);
    let mut store = X509StoreBuilder::new()?;
    for ca in &mat.bundle {
        store.add_cert(ca.clone())?;
    }
    ctx.set_verify_cert_store(store.build())?;
    let Some((leaf, rest)) = mat.cert_chain.split_first() else {
        return Err(SpiffeMtlsError::EmptyChain);
    };
    ctx.set_certificate(leaf)?;
    for extra in rest {
        ctx.add_extra_chain_cert(extra.clone())?;
    }
    ctx.set_private_key(&mat.private_key)?;
    ctx.check_private_key()?;
    Ok(())
}

pub async fn accept_mtls<S>(
    store: &SvidStore,
    stream: S,
    allowed_peers: &[SpiffeId],
) -> Result<(SslStream<S>, SpiffeId), SpiffeMtlsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let acceptor = store.build_acceptor()?;
    let ssl = Ssl::new(acceptor.context())?;
    let mut tls = SslStream::new(ssl, stream)?;
    Pin::new(&mut tls)
        .accept()
        .await
        .map_err(SpiffeMtlsError::Handshake)?;
    let peer = verify_peer_spiffe_id(tls.ssl(), allowed_peers)?;
    Ok((tls, peer))
}

pub async fn connect_mtls<S>(
    store: &SvidStore,
    stream: S,
    expected_peer: &SpiffeId,
) -> Result<(SslStream<S>, SpiffeId), SpiffeMtlsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let connector = store.build_connector()?;
    let mut cfg = connector.configure()?;
    cfg.set_verify_hostname(false);
    let ssl = cfg.into_ssl("spiffe")?;
    let mut tls = SslStream::new(ssl, stream)?;
    Pin::new(&mut tls)
        .connect()
        .await
        .map_err(SpiffeMtlsError::Handshake)?;
    let peer = verify_peer_spiffe_id(tls.ssl(), std::slice::from_ref(expected_peer))?;
    Ok((tls, peer))
}

pub fn verify_peer_spiffe_id(
    ssl: &SslRef,
    allowed: &[SpiffeId],
) -> Result<SpiffeId, SpiffeMtlsError> {
    let cert = ssl
        .peer_certificate()
        .ok_or(SpiffeMtlsError::MissingPeerCert)?;
    let uris: Vec<String> = cert
        .subject_alt_names()
        .into_iter()
        .flatten()
        .filter_map(|san| san.uri().map(str::to_string))
        .filter(|uri| uri.starts_with("spiffe://"))
        .collect();
    if uris.len() != 1 {
        return Err(SpiffeMtlsError::InvalidPeerSan { found: uris });
    }
    let peer = SpiffeId::parse(&uris[0])?;
    if !allowed.iter().any(|a| a.covers(&peer)) {
        return Err(SpiffeMtlsError::UnauthorizedPeer {
            got: peer.to_string(),
            allowed: allowed.iter().map(ToString::to_string).collect(),
        });
    }
    Ok(peer)
}

fn parse_der_certs(mut bytes: &[u8]) -> Result<Vec<X509>, SpiffeMtlsError> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let elem_len = der_tlv_len(bytes)?;
        let (elem, rest) = bytes.split_at(elem_len);
        out.push(X509::from_der(elem)?);
        bytes = rest;
    }
    Ok(out)
}

fn der_tlv_len(bytes: &[u8]) -> Result<usize, SpiffeMtlsError> {
    if bytes.len() < 2 {
        return Err(SpiffeMtlsError::InvalidDer {
            reason: "truncated DER header",
        });
    }
    if bytes[0] != 0x30 {
        return Err(SpiffeMtlsError::InvalidDer {
            reason: "expected SEQUENCE tag 0x30",
        });
    }
    let first_len = bytes[1];
    let (header_len, body_len) = if first_len & 0x80 == 0 {
        (2usize, usize::from(first_len))
    } else {
        let count = usize::from(first_len & 0x7f);
        if count == 0 || count > std::mem::size_of::<usize>() || bytes.len() < 2 + count {
            return Err(SpiffeMtlsError::InvalidDer {
                reason: "invalid DER length encoding",
            });
        }
        let mut len = 0usize;
        for &b in &bytes[2..2 + count] {
            len = (len << 8) | usize::from(b);
        }
        (2 + count, len)
    };
    let total = header_len
        .checked_add(body_len)
        .ok_or(SpiffeMtlsError::InvalidDer {
            reason: "DER length overflow",
        })?;
    if total > bytes.len() {
        return Err(SpiffeMtlsError::InvalidDer {
            reason: "DER length exceeds buffer",
        });
    }
    Ok(total)
}

#[derive(Clone, PartialEq, prost::Message)]
struct X509SvidRequest {}

#[derive(Clone, PartialEq, prost::Message)]
struct X509SvidProto {
    #[prost(string, tag = "1")]
    spiffe_id: String,
    #[prost(bytes = "vec", tag = "2")]
    x509_svid: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    x509_svid_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    bundle: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct X509SvidResponse {
    #[prost(message, repeated, tag = "1")]
    svids: Vec<X509SvidProto>,
}

async fn connect_uds(socket_path: &Path) -> Result<Channel, SpiffeMtlsError> {
    let socket = PathBuf::from(socket_path);
    let display = socket.display().to_string();
    Endpoint::try_from("http://[::]:50051")
        .map_err(|e| SpiffeMtlsError::WorkloadApi {
            socket: display.clone(),
            reason: e.to_string(),
        })?
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let path = socket.clone();
            async move {
                let stream = UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await
        .map_err(|e| SpiffeMtlsError::WorkloadApi {
            socket: display,
            reason: e.to_string(),
        })
}

async fn open_x509_stream(
    socket_path: &Path,
) -> Result<tonic::Streaming<X509SvidResponse>, SpiffeMtlsError> {
    let channel = connect_uds(socket_path).await?;
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready()
        .await
        .map_err(|e| SpiffeMtlsError::WorkloadApi {
            socket: socket_path.display().to_string(),
            reason: e.to_string(),
        })?;
    let mut req = tonic::Request::new(X509SvidRequest {});
    req.metadata_mut()
        .insert(WORKLOAD_API_HEADER, MetadataValue::from_static("true"));
    let path = http::uri::PathAndQuery::from_static(FETCH_X509_SVID_PATH);
    let codec = tonic_prost::ProstCodec::<X509SvidRequest, X509SvidResponse>::default();
    let resp = grpc.server_streaming(req, path, codec).await.map_err(|e| {
        SpiffeMtlsError::WorkloadApi {
            socket: socket_path.display().to_string(),
            reason: e.to_string(),
        }
    })?;
    Ok(resp.into_inner())
}

async fn next_matching_svid(
    stream: &mut tonic::Streaming<X509SvidResponse>,
    socket_path: &Path,
    expected_path_suffix: Option<&str>,
) -> Result<X509Material, SpiffeMtlsError> {
    let resp = stream
        .message()
        .await
        .map_err(|e| SpiffeMtlsError::WorkloadApi {
            socket: socket_path.display().to_string(),
            reason: e.to_string(),
        })?
        .ok_or_else(|| SpiffeMtlsError::WorkloadApi {
            socket: socket_path.display().to_string(),
            reason: "stream closed before yielding an X.509-SVID".to_string(),
        })?;
    let chosen = match expected_path_suffix {
        Some(suffix) => resp
            .svids
            .iter()
            .find(|s| s.spiffe_id.ends_with(suffix))
            .ok_or_else(|| SpiffeMtlsError::NoMatchingSvid {
                expected: suffix.to_string(),
                available: resp.svids.iter().map(|s| s.spiffe_id.clone()).collect(),
            })?,
        None => resp
            .svids
            .first()
            .ok_or_else(|| SpiffeMtlsError::NoMatchingSvid {
                expected: "<any>".to_string(),
                available: Vec::new(),
            })?,
    };
    let id = SpiffeId::parse(&chosen.spiffe_id)?;
    X509Material::from_der(id, &chosen.x509_svid, &chosen.x509_svid_key, &chosen.bundle)
}

/// Self-signed CA that mints X.509-SVIDs backed by system OpenSSL for local testing.
pub struct TestCa {
    ca: X509,
    key: PKey<Private>,
    next_serial: std::sync::atomic::AtomicU32,
}

impl TestCa {
    pub fn generate() -> Result<Self, SpiffeMtlsError> {
        use openssl::asn1::{Asn1Integer, Asn1Time};
        use openssl::bn::BigNum;
        use openssl::ec::{EcGroup, EcKey};
        use openssl::hash::MessageDigest;
        use openssl::nid::Nid;
        use openssl::x509::extension::{BasicConstraints, KeyUsage};
        use openssl::x509::{X509Builder, X509NameBuilder};

        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let key = PKey::from_ec_key(EcKey::generate(&group)?)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", "test-spire-ca")?;
        let name = name.build();
        let mut b = X509Builder::new()?;
        b.set_version(2)?;
        let bn = BigNum::from_u32(1)?;
        let serial = Asn1Integer::from_bn(&bn)?;
        b.set_serial_number(&serial)?;
        b.set_subject_name(&name)?;
        b.set_issuer_name(&name)?;
        b.set_pubkey(&key)?;
        let not_before = Asn1Time::days_from_now(0)?;
        let not_after = Asn1Time::days_from_now(1)?;
        b.set_not_before(&not_before)?;
        b.set_not_after(&not_after)?;
        b.append_extension(BasicConstraints::new().critical().ca().build()?)?;
        b.append_extension(KeyUsage::new().critical().key_cert_sign().build()?)?;
        b.sign(&key, MessageDigest::sha256())?;
        Ok(Self {
            ca: b.build(),
            key,
            next_serial: std::sync::atomic::AtomicU32::new(2),
        })
    }

    pub fn issue(&self, spiffe_id: &str) -> Result<X509Material, SpiffeMtlsError> {
        use openssl::asn1::{Asn1Integer, Asn1Time};
        use openssl::bn::BigNum;
        use openssl::ec::{EcGroup, EcKey};
        use openssl::hash::MessageDigest;
        use openssl::nid::Nid;
        use openssl::x509::extension::{ExtendedKeyUsage, KeyUsage, SubjectAlternativeName};
        use openssl::x509::{X509Builder, X509NameBuilder};
        use std::sync::atomic::Ordering;

        let id = SpiffeId::parse(spiffe_id)?;
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let key = PKey::from_ec_key(EcKey::generate(&group)?)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", id.as_str())?;
        let name = name.build();
        let mut b = X509Builder::new()?;
        b.set_version(2)?;
        let num = self.next_serial.fetch_add(1, Ordering::Relaxed);
        let bn = BigNum::from_u32(num)?;
        let serial = Asn1Integer::from_bn(&bn)?;
        b.set_serial_number(&serial)?;
        b.set_subject_name(&name)?;
        b.set_issuer_name(self.ca.subject_name())?;
        b.set_pubkey(&key)?;
        let not_before = Asn1Time::days_from_now(0)?;
        let not_after = Asn1Time::days_from_now(1)?;
        b.set_not_before(&not_before)?;
        b.set_not_after(&not_after)?;
        b.append_extension(KeyUsage::new().critical().digital_signature().build()?)?;
        b.append_extension(
            ExtendedKeyUsage::new()
                .server_auth()
                .client_auth()
                .build()?,
        )?;
        let san = SubjectAlternativeName::new()
            .uri(id.as_str())
            .build(&b.x509v3_context(Some(&self.ca), None))?;
        b.append_extension(san)?;
        b.sign(&self.key, MessageDigest::sha256())?;
        let cert = b.build();
        X509Material::from_der(
            id,
            &cert.to_der()?,
            &key.private_key_to_pkcs8()?,
            &self.ca.to_der()?,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::spiffe_mtls::{
        SpiffeId, SpiffeMtlsError, SvidStore, TestCa, accept_mtls, connect_mtls,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[tokio::test]
    async fn mtls_handshake_succeeds_for_authorized_spiffe_peers_and_rejects_others() {
        let ca = TestCa::generate().unwrap();
        let server_id =
            SpiffeId::parse("spiffe://example.org/crucible/kueue/ns/run-1/vllm").unwrap();
        let client_id = SpiffeId::parse("spiffe://example.org/crucible/run/loop-1").unwrap();
        let intruder_id = SpiffeId::parse("spiffe://example.org/crucible/run/loop-2").unwrap();

        let server_store = SvidStore::static_material(ca.issue(server_id.as_str()).unwrap());
        let client_store = SvidStore::static_material(ca.issue(client_id.as_str()).unwrap());
        let intruder_store = SvidStore::static_material(ca.issue(intruder_id.as_str()).unwrap());

        let (srv_io, cli_io) = duplex(64 * 1024);
        let allowed = vec![client_id.clone()];
        let srv_store = server_store.clone();
        let expected_client = client_id.clone();
        let srv_task = tokio::spawn(async move {
            let (mut tls, peer) = accept_mtls(&srv_store, srv_io, &allowed).await.unwrap();
            assert_eq!(peer, expected_client);
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.unwrap();
            tls.write_all(&buf).await.unwrap();
        });

        let (mut tls, peer) = connect_mtls(&client_store, cli_io, &server_id)
            .await
            .unwrap();
        assert_eq!(peer, server_id);
        tls.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        srv_task.await.unwrap();

        let (srv_io2, cli_io2) = duplex(64 * 1024);
        let allowed2 = vec![client_id];
        let srv_task2 = tokio::spawn(async move {
            let err = accept_mtls(&server_store, srv_io2, &allowed2)
                .await
                .unwrap_err();
            assert!(matches!(err, SpiffeMtlsError::UnauthorizedPeer { .. }));
        });
        let _cli2 = connect_mtls(&intruder_store, cli_io2, &server_id).await;
        srv_task2.await.unwrap();
    }

    #[test]
    fn a_trailing_slash_id_covers_exactly_one_segment_under_it() {
        let run = SpiffeId::parse("spiffe://td/crucible/kueue/ns/run-1/").unwrap();
        let id = |raw: &str| SpiffeId::parse(raw).unwrap();
        assert!(run.covers(&id("spiffe://td/crucible/kueue/ns/run-1/lm-eval")));
        assert!(!run.covers(&id("spiffe://td/crucible/kueue/ns/run-12/lm-eval")));
        assert!(!run.covers(&id("spiffe://td/crucible/kueue/ns/run-1/a/b")));
        assert!(!run.covers(&run));
        let exact = id("spiffe://td/crucible/run/loop-1");
        assert!(exact.covers(&exact));
        assert!(!exact.covers(&id("spiffe://td/crucible/run/loop-1x")));
    }
}
