//! A crucible-kueue served on loopback with a kube client whose API server never answers, and a
//! signer for task tokens it accepts.

#![allow(dead_code)]

use crucible_mcp_auth::access::{AccessCheck, AccessReview, ReviewFuture};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::principal::Principal;
use crucible_mcp_auth::server::ResourceServer;
use crucible_mcp_auth::testing::{self, JwksServer};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Allows every check in team-e2e, standing in for the run's RBAC.
struct TeamE2e;

impl AccessReview for TeamE2e {
    fn review<'a>(&'a self, _: &'a Principal, check: &'a AccessCheck) -> ReviewFuture<'a> {
        let allowed = check.namespace == "team-e2e";
        Box::pin(async move { Ok(allowed) })
    }
}

/// Serve crucible-kueue on the current runtime and return its MCP URL.
pub async fn serve() -> String {
    crucible_kueue::install_tls_provider();
    let kube =
        kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap())).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    serve_on(listener, kube, config()).await
}

/// The configuration [`serve`] serves: namespaces team-e2e and team-b.
pub fn config() -> crucible_kueue::config::Config {
    crucible_kueue::config::Config {
        namespaces: vec!["team-e2e".into(), "team-b".into()],
        ..crucible_kueue::config::Config::default()
    }
}

/// Serve crucible-kueue with `kube` and `config` on `listener` and return its MCP URL.
pub async fn serve_on(
    listener: tokio::net::TcpListener,
    kube: kube::Client,
    config: crucible_kueue::config::Config,
) -> String {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let server = ResourceServer::with_jwks(testing::config(jwks.url.clone()), |t| {
        crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
            .with_timing(Duration::from_secs(300), Duration::from_secs(1))
    });
    crucible_kueue::install_tls_provider();
    let app = crucible_kueue::router(
        kube,
        crucible_kueue::Options {
            oidc: Arc::new(server),
            policy: ToolPolicy::from_toml(include_str!(
                "../../../../crucible-kueue/deploy/kueue-policy.toml"
            ))
            .unwrap(),
            reviewer: Some(Arc::new(TeamE2e) as Arc<dyn AccessReview>),
            kueue: crucible_kueue::kueue::KueueVersion::default(),
            allowed_hosts: Vec::new(),
            kinds: crucible_kueue::manifest::WorkloadKind::ALL.to_vec(),
            config,
            hooks: Vec::new(),
            metrics: None,
        },
    );
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _jwks = jwks;
        axum::serve(listener, app).await
    });
    format!("http://{addr}{}", crucible_kueue::MCP_PATH)
}

/// A task token for the run in team-e2e, as the controller mints one.
pub fn task_token() -> String {
    let mut claims = testing::run_claims();
    claims["kube_user"] = json!("crucible:run:crucible-run-brave-otter");
    claims["act"] = json!({"sub": "crucible:run:crucible-run-brave-otter:task:probe"});
    testing::sign("a", &claims)
}

pub fn status(code: u16, body: serde_json::Value) -> http::Response<kube::client::Body> {
    http::Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

/// Writes `len` bytes that do not compress to `path`, a megabyte at a time.
pub fn noise(path: &std::path::Path, len: usize) {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut left = len;
    while left > 0 {
        let mut block = Vec::with_capacity(1 << 20);
        while block.len() < (1 << 20) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            block.extend_from_slice(&state.to_le_bytes());
        }
        block.truncate(left.min(1 << 20));
        left -= block.len();
        std::io::Write::write_all(&mut file, &block).unwrap();
    }
    std::io::Write::flush(&mut file).unwrap();
}

pub fn digest(path: &std::path::Path) -> Vec<u8> {
    let mut hash = <sha2::Sha256 as sha2::Digest>::new();
    std::io::copy(&mut std::fs::File::open(path).unwrap(), &mut hash).unwrap();
    sha2::Digest::finalize(hash).to_vec()
}

pub fn same_files(a: &std::path::Path, b: &std::path::Path, paths: &[std::path::PathBuf]) {
    for path in paths {
        assert!(
            digest(&a.join(path)) == digest(&b.join(path)),
            "{} differs",
            path.display()
        );
    }
}
