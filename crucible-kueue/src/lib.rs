//! `crucible-kueue`: an MCP server through which sandboxed agents submit, inspect, and control
//! Kueue workloads. It holds the Kubernetes credentials; callers hold only an access token, a
//! run's or a person's, from the crucible controller or another OIDC issuer it trusts.

pub mod access;
pub mod auth;
pub mod caller;
pub mod collector;
pub mod concurrency;
pub mod config;
#[cfg(feature = "environments")]
pub mod environment;
pub mod hardware;
pub mod kinds;
pub mod kube_telemetry;
pub mod kueue;
pub mod lifecycle;
pub mod manifest;
pub mod metrics;
pub mod namespaces;
pub mod profile;
pub mod quantity;
pub mod queue;
pub mod report;
pub mod results;
pub mod server;
pub mod skill;
pub mod status;
pub mod task;
pub mod telemetry_sweep;
pub mod tls;
pub mod tunnel;

use crucible_mcp_auth::access::{AccessReview, CallHook};
use crucible_mcp_auth::guard::PolicyGuard;
use crucible_mcp_auth::mount::{Mount, mcp_router, stateless_config};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::ResourceServer;
use std::sync::Arc;

pub const MCP_PATH: &str = "/mcp";

/// How often the results store drops the files of Jobs that are gone.
const SWEEP_PERIOD: std::time::Duration = std::time::Duration::from_secs(300);

pub fn install_tls_provider() {
    crucible_crypto::jwt::install_default();
}

/// Everything a crucible-kueue app is built from. The binary fills it from flags; a host that
/// embeds the server fills it in code.
pub struct Options {
    /// Validates every access token, runs' and people's, against the issuers it trusts.
    pub oidc: Arc<ResourceServer>,
    /// Mutate and validate rules for tool arguments; [`ToolPolicy::default`] has none. Which
    /// calls exist, their scopes and their access checks are [`access::KueueRules`].
    pub policy: ToolPolicy,
    /// Reviews access checks (Kubernetes RBAC) for callers carrying a Kubernetes user. People's
    /// tokens are accepted only with a reviewer.
    pub reviewer: Option<Arc<dyn AccessReview>>,
    /// Host header values to accept besides loopback, e.g. the Service DNS name.
    pub allowed_hosts: Vec<String>,
    /// The Kueue API version the cluster serves; see [`kueue::KueueVersion::discover`].
    pub kueue: kueue::KueueVersion,
    /// The served kinds the cluster has installed; see [`kinds::installed`].
    pub kinds: Vec<manifest::WorkloadKind>,
    /// Labels, ownership, allowlist, claim names, queue verb, lifetimes and hardware.
    /// [`config::Config::default`] is crucible's deployment.
    pub config: config::Config,
    pub hooks: Vec<Arc<dyn CallHook>>,
    pub metrics: Option<metrics::Metrics>,
}

/// The HTTP app: the MCP endpoint behind authentication and the guard; plus an
/// unauthenticated `/healthz` and the RFC 9728 protected-resource metadata.
pub fn router(client: kube::Client, options: Options) -> axum::Router {
    let Options {
        oidc,
        policy,
        reviewer,
        allowed_hosts,
        kueue,
        kinds,
        config,
        hooks,
        metrics,
    } = options;
    let people = reviewer.is_some();
    let namespaces = Arc::new(namespaces::Namespaces::new(
        client.clone(),
        kueue,
        config.namespaces.clone(),
        reviewer.clone(),
    ));
    let auth = Arc::new(auth::Auth {
        oidc: oidc.clone(),
        people,
        claims: config.claims.clone(),
        namespaces: namespaces.clone(),
        metrics: metrics.clone(),
    });
    let rules = access::KueueRules {
        queue_verb: config.queue_verb,
    };
    let cfg = Arc::new(config);
    let kinds = Arc::new(kinds);
    let guard = PolicyGuard {
        rules: Arc::new(rules),
        policy,
        server: Some(oidc.clone()),
        reviewer: reviewer.clone(),
        hooks,
    };
    #[cfg(feature = "environments")]
    let proxy_router = environment::proxy::router(environment::proxy::ProxyState {
        mcp: Arc::new(server::KueueMcp::new(
            client.clone(),
            kueue,
            cfg.clone(),
            kinds.clone(),
            namespaces.clone(),
        )),
        reviewer: reviewer.clone(),
    })
    .layer(axum::middleware::from_fn_with_state(
        auth.clone(),
        auth::authenticate,
    ));
    let collecting = cfg.results.clone().map(|collector| {
        tokio::spawn(collector.store.clone().sweep_every(
            client.clone(),
            cfg.guest_api,
            SWEEP_PERIOD,
            collector.abandoned_after(),
        ));
        let uploads = results::upload::router(Arc::new(results::upload::Uploads {
            client: client.clone(),
            namespaces: namespaces.clone(),
            store: collector.store.clone(),
            audience: collector.upload_url(),
            max_bytes: collector.max_bytes,
            guest_api: cfg.guest_api,
            metrics: metrics.clone(),
        }));
        let downloads = server::results::download_router(server::results::Downloads {
            mcp: Arc::new(server::KueueMcp::new(
                client.clone(),
                kueue,
                cfg.clone(),
                kinds.clone(),
                namespaces.clone(),
            )),
            reviewer: reviewer.clone(),
        })
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            auth::authenticate,
        ));
        uploads.merge(downloads)
    });
    if let Some(m) = metrics.clone() {
        tokio::spawn(telemetry_sweep::sweep_loop(
            client.clone(),
            kueue,
            namespaces.clone(),
            cfg.labels.clone(),
            m,
        ));
    }
    let mcp_metrics = metrics.clone();
    let app = mcp_router(
        move || {
            Ok(server::KueueMcp::new(
                client.clone(),
                kueue,
                cfg.clone(),
                kinds.clone(),
                namespaces.clone(),
            )
            .with_metrics(mcp_metrics.clone()))
        },
        axum::middleware::from_fn_with_state(auth, auth::authenticate),
        Mount {
            path: MCP_PATH,
            config: stateless_config(&allowed_hosts),
            guard,
            metadata: Some(oidc),
        },
    )
    .route("/healthz", axum::routing::get(|| async { "ok" }))
    .route(
        "/metrics",
        axum::routing::get(move || {
            let metrics = metrics.clone();
            async move { metrics_response(metrics.as_ref()) }
        }),
    );
    #[cfg(feature = "environments")]
    let app = app.merge(proxy_router);
    match collecting {
        Some(routes) => app.merge(routes),
        None => app,
    }
}

fn metrics_response(metrics: Option<&metrics::Metrics>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(m) = metrics else {
        return (
            http::StatusCode::SERVICE_UNAVAILABLE,
            "metrics not initialized\n",
        )
            .into_response();
    };
    match m.gather() {
        Ok(body) => (
            [(http::header::CONTENT_TYPE, metrics::TEXT_CONTENT_TYPE)],
            body,
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "encoding /metrics failed");
            (http::StatusCode::INTERNAL_SERVER_ERROR, "metrics error\n").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::metrics::{Metrics, TEXT_CONTENT_TYPE};
    use crate::metrics_response;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn metrics_response_returns_503_when_uninitialized_and_prometheus_text_when_enabled() {
        let missing = metrics_response(None);
        assert_eq!(missing.status(), http::StatusCode::SERVICE_UNAVAILABLE);

        let metrics = Metrics::new().expect("metrics");
        metrics.record_auth("ok", "run");
        let ok = metrics_response(Some(&metrics));
        assert_eq!(ok.status(), http::StatusCode::OK);
        assert_eq!(
            ok.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(TEXT_CONTENT_TYPE)
        );
        let body = to_bytes(ok.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(
            text.contains(
                r#"crucible_kueue_auth_requests_total{caller_kind="run",outcome="ok"} 1"#
            ),
            "{text}"
        );
    }
}
