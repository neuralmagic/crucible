//! `crucible-podman-kueue`: an MCP server exposing the `crucible-kueue` tool surface over remote
//! SSH hosts running Podman's Kubernetes compatibility REST API, with opportunistic GPU scheduling
//! and `canhazgpu` awareness.

pub mod acl;
pub mod auth;
pub mod caller;
pub mod config;
pub mod gpu_coord;
pub mod grpc;
pub mod hardware;
pub mod local_podman;
pub mod manifest;
pub mod podman;
pub mod results;
pub mod scheduler;
pub mod server;
pub mod ssh;
pub mod store;

use crate::acl::{AclReviewer, PodmanKueueRules};
use crate::scheduler::Scheduler;
use crate::server::{CallerSource, PodmanKueueMcp};
use crucible_mcp_auth::access::CallHook;
use crucible_mcp_auth::guard::PolicyGuard;
use crucible_mcp_auth::mount::{Mount, mcp_router, stateless_config};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::ResourceServer;
use std::sync::Arc;

pub const MCP_PATH: &str = "/mcp";

pub fn install_tls_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Everything a `crucible-podman-kueue` HTTP app is built from.
pub struct Options {
    pub oidc: Arc<ResourceServer>,
    pub policy: ToolPolicy,
    pub allowed_hosts: Vec<String>,
    pub hooks: Vec<Arc<dyn CallHook>>,
}

pub fn router(scheduler: Arc<Scheduler>, options: Options) -> axum::Router {
    let Options {
        oidc,
        policy,
        allowed_hosts,
        hooks,
    } = options;
    let acl = Arc::new(AclReviewer::new(
        scheduler.config.acl.clone(),
        scheduler.config.claims.clone(),
        scheduler.config.namespaces.clone(),
    ));
    let auth_state = Arc::new(auth::Auth {
        oidc: oidc.clone(),
        claims: scheduler.config.claims.clone(),
        acl: acl.clone(),
    });
    let guard = PolicyGuard {
        rules: Arc::new(PodmanKueueRules),
        policy,
        server: Some(oidc.clone()),
        reviewer: Some(acl.clone()),
        hooks,
    };
    mcp_router(
        move || {
            Ok(PodmanKueueMcp::new(
                scheduler.clone(),
                acl.clone(),
                CallerSource::HttpExtension,
            ))
        },
        axum::middleware::from_fn_with_state(auth_state, auth::authenticate),
        Mount {
            path: MCP_PATH,
            config: stateless_config(&allowed_hosts),
            guard,
            metadata: Some(oidc),
        },
    )
    .route("/healthz", axum::routing::get(|| async { "ok" }))
}
