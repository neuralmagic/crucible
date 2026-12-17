//! A tower layer on every cluster's kube client: counts and times each request by cluster, verb,
//! resource and outcome, and wraps it in a `kube.request` span tagged with the cluster.
//!
//! The span is exported only inside an action that is already traced. A request with no parent
//! (watches, sweeps) gets a debug span, so background polling never becomes a stream of root traces.

use crate::metrics::Metrics;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use tracing::Instrument as _;

pub(crate) fn client(
    config: kube::Config,
    cluster: &str,
    metrics: Option<&Metrics>,
) -> anyhow::Result<kube::Client> {
    let layer = KubeTelemetryLayer {
        cluster: Arc::from(cluster),
        metrics: metrics.cloned(),
    };
    Ok(kube::client::ClientBuilder::try_from(config)?
        .with_layer(&layer)
        .build())
}

#[derive(Clone)]
pub(crate) struct KubeTelemetryLayer {
    cluster: Arc<str>,
    metrics: Option<Metrics>,
}

impl<S> tower::Layer<S> for KubeTelemetryLayer {
    type Service = KubeTelemetry<S>;

    fn layer(&self, inner: S) -> Self::Service {
        KubeTelemetry {
            inner,
            cluster: self.cluster.clone(),
            metrics: self.metrics.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct KubeTelemetry<S> {
    inner: S,
    cluster: Arc<str>,
    metrics: Option<Metrics>,
}

type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

impl<S, B> tower::Service<http::Request<kube::client::Body>> for KubeTelemetry<S>
where
    S: tower::Service<http::Request<kube::client::Body>, Response = http::Response<B>>,
    S::Future: Send + 'static,
    S::Error: std::fmt::Display + AsErrorSource,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<Result<S::Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<kube::client::Body>) -> Self::Future {
        let route = Route::of(req.method(), req.uri());
        let span = if tracing::Span::current().is_none() {
            tracing::debug_span!(
                "kube.request",
                otel.name = %route.span_name(),
                otel.kind = "client",
                otel.status_code = tracing::field::Empty,
                cluster = %self.cluster,
                http.method = %req.method(),
                http.status_code = tracing::field::Empty,
                kube.resource = %route.resource,
            )
        } else {
            tracing::info_span!(
                "kube.request",
                otel.name = %route.span_name(),
                otel.kind = "client",
                otel.status_code = tracing::field::Empty,
                cluster = %self.cluster,
                http.method = %req.method(),
                http.status_code = tracing::field::Empty,
                kube.resource = %route.resource,
            )
        };
        let fut = self.inner.call(req);
        let cluster = self.cluster.clone();
        let metrics = self.metrics.clone();
        let recorded = span.clone();
        Box::pin(
            async move {
                let start = Instant::now();
                let res = fut.await;
                let outcome = match &res {
                    Ok(response) => {
                        let status = response.status();
                        recorded.record("http.status_code", status.as_u16());
                        Outcome::of_status(status)
                    }
                    Err(e) => Outcome::of_error(e.as_error_source()),
                };
                if outcome.failed() {
                    recorded.record("otel.status_code", "ERROR");
                }
                if outcome.is_unreachable() {
                    let error = res.as_ref().err().map(ToString::to_string);
                    tracing::warn!(
                        cluster = %cluster,
                        verb = route.verb,
                        resource = %route.resource,
                        outcome = %outcome,
                        error,
                        "kube request to the cluster failed"
                    );
                }
                if let Some(m) = &metrics {
                    m.record_kube_request(
                        &cluster,
                        route.verb,
                        &route.resource,
                        &outcome.to_string(),
                        start.elapsed().as_secs_f64(),
                    );
                }
                res
            }
            .instrument(span),
        )
    }
}

/// Reaches the `std::error::Error` behind a service error so its source chain can be classified.
pub(crate) trait AsErrorSource {
    fn as_error_source(&self) -> &(dyn std::error::Error + 'static);
}

impl AsErrorSource for Box<dyn std::error::Error + Send + Sync> {
    fn as_error_source(&self) -> &(dyn std::error::Error + 'static) {
        self.as_ref()
    }
}

/// The low-cardinality name of a request: its Kubernetes verb and resource (`pods`, `pods/log`),
/// never a namespace or object name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) verb: &'static str,
    pub(crate) resource: String,
}

impl Route {
    pub(crate) fn of(method: &http::Method, uri: &http::Uri) -> Route {
        let segs: Vec<&str> = uri.path().split('/').filter(|s| !s.is_empty()).collect();
        let rest: &[&str] = match segs.first().copied() {
            Some("api") => segs.get(2..).unwrap_or_default(),
            Some("apis") => segs.get(3..).unwrap_or_default(),
            Some(other) => {
                return Route {
                    verb: "get",
                    resource: other.to_string(),
                };
            }
            None => &[],
        };
        let rest = match rest {
            ["namespaces", _ns, tail @ ..] if !tail.is_empty() => tail,
            other => other,
        };
        let resource = match rest {
            [] => "discovery".to_string(),
            [res] | [res, _] => (*res).to_string(),
            [res, _, sub, ..] => format!("{res}/{sub}"),
        };
        let named = rest.len() >= 2;
        let watch = uri
            .query()
            .is_some_and(|q| q.split('&').any(|kv| kv == "watch=true" || kv == "watch=1"));
        let verb = match *method {
            http::Method::GET if watch => "watch",
            http::Method::GET if named => "get",
            http::Method::GET => "list",
            http::Method::POST => "create",
            http::Method::PUT => "update",
            http::Method::PATCH => "patch",
            http::Method::DELETE => "delete",
            _ => "other",
        };
        Route { verb, resource }
    }

    fn span_name(&self) -> String {
        format!("kube {} {}", self.verb, self.resource)
    }
}

/// How a request ended: a status (`ok` for 2xx) or why no response came back.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    Status(u16),
    Timeout,
    Connect,
    Tls,
    Transport,
}

impl Outcome {
    fn of_status(status: http::StatusCode) -> Outcome {
        if status.is_success() {
            Outcome::Ok
        } else {
            Outcome::Status(status.as_u16())
        }
    }

    pub(crate) fn of_error(error: &(dyn std::error::Error + 'static)) -> Outcome {
        let mut source = Some(error);
        let mut text = String::new();
        while let Some(e) = source {
            if let Some(io) = e.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    std::io::ErrorKind::TimedOut => return Outcome::Timeout,
                    std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable => return Outcome::Connect,
                    _ => {}
                }
            }
            text.push_str(&e.to_string().to_ascii_lowercase());
            text.push('\n');
            source = e.source();
        }
        if text.contains("timed out") || text.contains("deadline") {
            Outcome::Timeout
        } else if text.contains("certificate") || text.contains("tls") || text.contains("ssl") {
            Outcome::Tls
        } else if text.contains("connect") || text.contains("dns") || text.contains("resolve") {
            Outcome::Connect
        } else {
            Outcome::Transport
        }
    }

    fn failed(&self) -> bool {
        !matches!(self, Outcome::Ok)
    }

    fn is_unreachable(&self) -> bool {
        match self {
            Outcome::Ok => false,
            Outcome::Status(code) => *code >= 500,
            Outcome::Timeout | Outcome::Connect | Outcome::Tls | Outcome::Transport => true,
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Ok => f.write_str("ok"),
            Outcome::Status(code) => write!(f, "{code}"),
            Outcome::Timeout => f.write_str("timeout"),
            Outcome::Connect => f.write_str("connect"),
            Outcome::Tls => f.write_str("tls"),
            Outcome::Transport => f.write_str("transport"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::metrics::Metrics;
    use crate::runs::kube_telemetry::{Outcome, Route, client};
    use http::Method;
    use k8s_openapi::api::core::v1::Pod;

    fn route(method: Method, uri: &str) -> Route {
        Route::of(&method, &uri.parse().expect("uri"))
    }

    #[test]
    fn routes_name_the_verb_and_resource_never_the_object() {
        let cases = [
            (
                Method::GET,
                "/api/v1/namespaces/runs/pods/run-a",
                "get",
                "pods",
            ),
            (Method::GET, "/api/v1/namespaces/runs/pods", "list", "pods"),
            (
                Method::GET,
                "/api/v1/namespaces/runs/pods?labelSelector=a%3Db&watch=true",
                "watch",
                "pods",
            ),
            (
                Method::GET,
                "/api/v1/namespaces/runs/pods/run-a/log",
                "get",
                "pods/log",
            ),
            (
                Method::POST,
                "/api/v1/namespaces/runs/configmaps",
                "create",
                "configmaps",
            ),
            (
                Method::PUT,
                "/apis/coordination.k8s.io/v1/namespaces/x/leases/leader",
                "update",
                "leases",
            ),
            (
                Method::PATCH,
                "/apis/batch/v1/namespaces/x/jobs/j/status",
                "patch",
                "jobs/status",
            ),
            (
                Method::DELETE,
                "/api/v1/namespaces/runs/secrets/s",
                "delete",
                "secrets",
            ),
            (Method::GET, "/api/v1/namespaces", "list", "namespaces"),
            (Method::GET, "/api/v1/namespaces/runs", "get", "namespaces"),
            (Method::GET, "/api/v1/nodes/n1", "get", "nodes"),
            (Method::GET, "/apis", "list", "discovery"),
            (Method::GET, "/api", "list", "discovery"),
            (Method::GET, "/version", "get", "version"),
        ];
        for (method, uri, verb, resource) in cases {
            assert_eq!(
                route(method, uri),
                Route {
                    verb,
                    resource: resource.to_string()
                },
                "{uri}"
            );
        }
    }

    #[test]
    fn transport_errors_classify_by_their_source_chain() {
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(Outcome::of_error(&refused), Outcome::Connect);
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert_eq!(Outcome::of_error(&timed_out), Outcome::Timeout);
        let tls = std::io::Error::other("invalid peer certificate: UnknownIssuer");
        assert_eq!(Outcome::of_error(&tls), Outcome::Tls);
        let dns = std::io::Error::other("dns error: failed to lookup address");
        assert_eq!(Outcome::of_error(&dns), Outcome::Connect);
        let other = std::io::Error::other("body write aborted");
        assert_eq!(Outcome::of_error(&other), Outcome::Transport);
    }

    fn scrape(metrics: &Metrics) -> String {
        metrics.gather(Default::default()).expect("gather")
    }

    #[tokio::test]
    async fn requests_count_by_cluster_verb_resource_and_status() {
        let app = axum::Router::new()
            .route(
                "/api/v1/namespaces/runs/pods",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": []
                    }))
                }),
            )
            .route(
                "/api/v1/namespaces/runs/pods/{name}",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        axum::Json(serde_json::json!({
                            "apiVersion": "v1", "kind": "Status", "status": "Failure",
                            "reason": "NotFound", "code": 404, "message": "pods not found"
                        })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let metrics = Metrics::new().expect("metrics");
        let config = kube::Config::new(format!("http://{addr}").parse().expect("url"));
        let kube = client(config, "spoke-a", Some(&metrics)).expect("client");
        let pods: kube::Api<Pod> = kube::Api::namespaced(kube, "runs");
        pods.list(&Default::default()).await.expect("list");
        assert!(pods.get("gone").await.is_err());

        let text = scrape(&metrics);
        assert!(
            text.contains(
                r#"crucible_kube_requests_total{cluster="spoke-a",outcome="ok",resource="pods",verb="list"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kube_requests_total{cluster="spoke-a",outcome="404",resource="pods",verb="get"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kube_request_duration_seconds_count{cluster="spoke-a",verb="list"} 1"#
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_unreachable_cluster_counts_as_connect() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let metrics = Metrics::new().expect("metrics");
        let mut config = kube::Config::new(format!("http://{addr}").parse().expect("url"));
        config.default_retry = false;
        let kube = client(config, "spoke-b", Some(&metrics)).expect("client");
        let pods: kube::Api<Pod> = kube::Api::namespaced(kube, "runs");
        assert!(pods.list(&Default::default()).await.is_err());

        let text = scrape(&metrics);
        assert!(
            text.contains(
                r#"crucible_kube_requests_total{cluster="spoke-b",outcome="connect",resource="pods",verb="list"} 1"#
            ),
            "{text}"
        );
    }
}
