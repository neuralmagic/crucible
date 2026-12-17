//! Tower layer on the server's Kubernetes client that counts and times requests by verb,
//! resource, and outcome.

use crate::metrics::Metrics;
use std::task::{Context, Poll};
use std::time::Instant;

/// Build a [`kube::Client`] wrapped with request-level Prometheus telemetry.
pub fn client(config: kube::Config, metrics: Option<&Metrics>) -> anyhow::Result<kube::Client> {
    let layer = KubeTelemetryLayer {
        metrics: metrics.cloned(),
    };
    Ok(kube::client::ClientBuilder::try_from(config)?
        .with_layer(&layer)
        .build())
}

#[derive(Clone)]
struct KubeTelemetryLayer {
    metrics: Option<Metrics>,
}

impl<S> tower::Layer<S> for KubeTelemetryLayer {
    type Service = KubeTelemetry<S>;

    fn layer(&self, inner: S) -> Self::Service {
        KubeTelemetry {
            inner,
            metrics: self.metrics.clone(),
        }
    }
}

#[derive(Clone)]
struct KubeTelemetry<S> {
    inner: S,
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
        let start = Instant::now();
        let fut = self.inner.call(req);
        let metrics = self.metrics.clone();
        Box::pin(async move {
            let res = fut.await;
            let outcome = match &res {
                Ok(response) => Outcome::of_status(response.status()),
                Err(e) => Outcome::of_error(e.as_error_source()),
            };
            if outcome.is_unreachable() {
                let error = res.as_ref().err().map(ToString::to_string);
                tracing::warn!(
                    verb = route.verb,
                    resource = %route.resource,
                    outcome = %outcome,
                    error,
                    "kube request failed"
                );
            }
            if let Some(m) = &metrics {
                m.record_kube_request(
                    route.verb,
                    &route.resource,
                    &outcome.to_string(),
                    start.elapsed().as_secs_f64(),
                );
            }
            res
        })
    }
}

trait AsErrorSource {
    fn as_error_source(&self) -> &(dyn std::error::Error + 'static);
}

impl AsErrorSource for Box<dyn std::error::Error + Send + Sync> {
    fn as_error_source(&self) -> &(dyn std::error::Error + 'static) {
        self.as_ref()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Route {
    verb: &'static str,
    resource: String,
}

impl Route {
    fn of(method: &http::Method, uri: &http::Uri) -> Route {
        let segs: Vec<&str> = uri.path().split('/').filter(|s| !s.is_empty()).collect();
        let rest: &[&str] = match segs.first().copied() {
            Some("api") => segs.get(2..).unwrap_or_default(),
            Some("apis") => segs.get(3..).unwrap_or_default(),
            Some(other) => {
                return Route {
                    verb: method_verb(method, false, true),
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
        Route {
            verb: method_verb(method, watch, named),
            resource,
        }
    }
}

fn method_verb(method: &http::Method, watch: bool, named: bool) -> &'static str {
    match *method {
        http::Method::GET if watch => "watch",
        http::Method::GET if named => "get",
        http::Method::GET => "list",
        http::Method::POST => "create",
        http::Method::PUT => "update",
        http::Method::PATCH => "patch",
        http::Method::DELETE => "delete",
        _ => "other",
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ok,
    Status(u16),
    Auth,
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

    fn of_error(error: &(dyn std::error::Error + 'static)) -> Outcome {
        let mut source = Some(error);
        let mut text = String::new();
        while let Some(e) = source {
            if e.downcast_ref::<kube::client::AuthError>().is_some() {
                return Outcome::Auth;
            }
            if let Some(io) = e.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    std::io::ErrorKind::TimedOut => return Outcome::Timeout,
                    std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable => return Outcome::Connect,
                    std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe => return Outcome::Transport,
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

    fn is_unreachable(&self) -> bool {
        match self {
            Outcome::Ok => false,
            Outcome::Status(code) => *code >= 500,
            Outcome::Auth
            | Outcome::Timeout
            | Outcome::Connect
            | Outcome::Tls
            | Outcome::Transport => true,
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Ok => f.write_str("ok"),
            Outcome::Status(code) => write!(f, "{code}"),
            Outcome::Auth => f.write_str("auth"),
            Outcome::Timeout => f.write_str("timeout"),
            Outcome::Connect => f.write_str("connect"),
            Outcome::Tls => f.write_str("tls"),
            Outcome::Transport => f.write_str("transport"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kube_telemetry::{Outcome, Route, client};
    use crate::metrics::Metrics;
    use http::Method;
    use k8s_openapi::api::core::v1::Pod;

    fn route(method: Method, uri: &str) -> Route {
        Route::of(&method, &uri.parse().expect("uri"))
    }

    #[test]
    fn routes_extract_verb_and_resource_without_object_names() {
        let cases = [
            (Method::GET, "/api/v1/namespaces/ml/pods/p1", "get", "pods"),
            (Method::GET, "/api/v1/namespaces/ml/pods", "list", "pods"),
            (
                Method::GET,
                "/api/v1/namespaces/ml/pods?watch=true",
                "watch",
                "pods",
            ),
            (
                Method::GET,
                "/api/v1/namespaces/ml/pods/p1/log",
                "get",
                "pods/log",
            ),
            (
                Method::POST,
                "/apis/kueue.x-k8s.io/v1beta1/namespaces/ml/localqueues",
                "create",
                "localqueues",
            ),
            (Method::GET, "/version", "get", "version"),
        ];
        for (method, uri, verb, resource) in cases {
            assert_eq!(
                route(method, uri),
                Route {
                    verb,
                    resource: resource.to_string(),
                },
                "{uri}"
            );
        }
    }

    #[test]
    fn transport_errors_classify_by_source_chain() {
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(Outcome::of_error(&refused), Outcome::Connect);
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert_eq!(Outcome::of_error(&reset), Outcome::Transport);
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert_eq!(Outcome::of_error(&timed_out), Outcome::Timeout);
        let tls = std::io::Error::other("invalid peer certificate");
        assert_eq!(Outcome::of_error(&tls), Outcome::Tls);
    }

    #[tokio::test]
    async fn requests_record_counts_and_durations() {
        let app = axum::Router::new().route(
            "/api/v1/namespaces/ml/pods",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": []
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let metrics = Metrics::new().expect("metrics");
        let config = kube::Config::new(format!("http://{addr}").parse().expect("url"));
        let kube = client(config, Some(&metrics)).expect("client");
        let pods: kube::Api<Pod> = kube::Api::namespaced(kube, "ml");
        pods.list(&Default::default()).await.expect("list");

        let text = metrics.gather().expect("gather");
        assert!(
            text.contains(
                r#"crucible_kueue_kube_requests_total{outcome="ok",resource="pods",verb="list"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_kube_request_duration_seconds_count{verb="list"} 1"#),
            "{text}"
        );
    }
}
