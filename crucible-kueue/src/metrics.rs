//! Prometheus metrics for `crucible-kueue`: an explicit [`Metrics`] registry threaded through the
//! HTTP router, MCP tool handler, auth middleware, concurrency hook, results uploader, and kube
//! client, rendered at `GET /metrics`.

use anyhow::{Context, Result};
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, Opts, Registry, TextEncoder,
};
use std::sync::Arc;

/// Prometheus text exposition content type returned by `GET /metrics`.
pub(crate) const TEXT_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// Metric registry and families for one `crucible-kueue` server instance.
#[derive(Clone)]
pub struct Metrics(Arc<Inner>);

struct Inner {
    registry: Registry,
    tool_calls_total: IntCounterVec,
    tool_duration_seconds: HistogramVec,
    auth_requests_total: IntCounterVec,
    kube_requests_total: IntCounterVec,
    kube_request_duration_seconds: HistogramVec,
    concurrency_decisions_total: IntCounterVec,
    concurrency_policy_reloads_total: IntCounterVec,
    concurrency_gc_total: IntCounterVec,
    results_uploads_total: IntCounterVec,
    results_upload_bytes_total: IntCounter,
}

impl Metrics {
    /// Build a fresh registry with every `crucible_kueue_*` family registered.
    pub fn new() -> Result<Self> {
        let registry = Registry::new();

        let tool_calls_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_tool_calls_total",
                "MCP tool calls, by tool name, outcome (ok/refused/rejected/not_found/error), and caller kind.",
            ),
            &["tool", "outcome", "caller_kind"],
        )?;
        let tool_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_tool_duration_seconds",
                "Wall-clock duration of an MCP tool call, by tool name.",
            )
            .buckets(vec![
                0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ]),
            &["tool"],
        )?;
        let auth_requests_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_auth_requests_total",
                "Authenticated HTTP requests, by outcome (ok/unauthorized/forbidden) and caller kind.",
            ),
            &["outcome", "caller_kind"],
        )?;
        let kube_requests_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_kube_requests_total",
                "Kubernetes API requests, by verb, resource, and outcome (ok, status code, auth/timeout/connect/tls/transport).",
            ),
            &["verb", "resource", "outcome"],
        )?;
        let kube_request_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_kube_request_duration_seconds",
                "Time to a Kubernetes API response or failure, by verb.",
            )
            .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0]),
            &["verb"],
        )?;
        let concurrency_decisions_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_concurrency_decisions_total",
                "Concurrency policy decisions, by pool, action (dynamic/static/passthrough/none), and outcome (allow/refused/error).",
            ),
            &["pool", "action", "outcome"],
        )?;
        let concurrency_policy_reloads_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_concurrency_policy_reloads_total",
                "Concurrency policy hot-reload attempts, by outcome (ok/error).",
            ),
            &["outcome"],
        )?;
        let concurrency_gc_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_concurrency_gc_total",
                "Concurrency-managed queue GC actions, by outcome (deleted/error).",
            ),
            &["outcome"],
        )?;
        let results_uploads_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_results_uploads_total",
                "Completed results upload attempts, by outcome (ok/refused/damaged/error).",
            ),
            &["outcome"],
        )?;
        let results_upload_bytes_total = IntCounter::new(
            "crucible_kueue_results_upload_bytes_total",
            "Total archive bytes published by results uploads.",
        )?;

        registry.register(Box::new(tool_calls_total.clone()))?;
        registry.register(Box::new(tool_duration_seconds.clone()))?;
        registry.register(Box::new(auth_requests_total.clone()))?;
        registry.register(Box::new(kube_requests_total.clone()))?;
        registry.register(Box::new(kube_request_duration_seconds.clone()))?;
        registry.register(Box::new(concurrency_decisions_total.clone()))?;
        registry.register(Box::new(concurrency_policy_reloads_total.clone()))?;
        registry.register(Box::new(concurrency_gc_total.clone()))?;
        registry.register(Box::new(results_uploads_total.clone()))?;
        registry.register(Box::new(results_upload_bytes_total.clone()))?;

        Ok(Metrics(Arc::new(Inner {
            registry,
            tool_calls_total,
            tool_duration_seconds,
            auth_requests_total,
            kube_requests_total,
            kube_request_duration_seconds,
            concurrency_decisions_total,
            concurrency_policy_reloads_total,
            concurrency_gc_total,
            results_uploads_total,
            results_upload_bytes_total,
        })))
    }

    pub(crate) fn record_tool_call(&self, tool: &str, outcome: &str, caller_kind: &str, secs: f64) {
        self.0
            .tool_calls_total
            .with_label_values(&[tool, outcome, caller_kind])
            .inc();
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .tool_duration_seconds
                .with_label_values(&[tool])
                .observe(secs);
        }
    }

    pub(crate) fn record_auth(&self, outcome: &str, caller_kind: &str) {
        self.0
            .auth_requests_total
            .with_label_values(&[outcome, caller_kind])
            .inc();
    }

    pub(crate) fn record_kube_request(&self, verb: &str, resource: &str, outcome: &str, secs: f64) {
        self.0
            .kube_requests_total
            .with_label_values(&[verb, resource, outcome])
            .inc();
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .kube_request_duration_seconds
                .with_label_values(&[verb])
                .observe(secs);
        }
    }

    pub(crate) fn record_concurrency_decision(&self, pool: &str, action: &str, outcome: &str) {
        self.0
            .concurrency_decisions_total
            .with_label_values(&[pool, action, outcome])
            .inc();
    }

    pub(crate) fn record_concurrency_reload(&self, outcome: &str) {
        self.0
            .concurrency_policy_reloads_total
            .with_label_values(&[outcome])
            .inc();
    }

    pub(crate) fn record_concurrency_gc(&self, outcome: &str) {
        self.0
            .concurrency_gc_total
            .with_label_values(&[outcome])
            .inc();
    }

    pub(crate) fn record_results_upload(&self, outcome: &str, bytes: u64) {
        self.0
            .results_uploads_total
            .with_label_values(&[outcome])
            .inc();
        if bytes > 0 {
            self.0.results_upload_bytes_total.inc_by(bytes);
        }
    }

    /// Encode the registry in the Prometheus text exposition format.
    pub fn gather(&self) -> Result<String> {
        let mut buf = Vec::new();
        let encoder = TextEncoder::new();
        encoder
            .encode(&self.0.registry.gather(), &mut buf)
            .context("encoding the Prometheus text exposition")?;
        String::from_utf8(buf).context("Prometheus text exposition was not UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use crate::metrics::Metrics;

    #[test]
    fn gather_renders_recorded_tool_auth_concurrency_and_upload_metrics() {
        let m = Metrics::new().expect("metrics");
        m.record_tool_call("workload_submit", "ok", "run", 0.25);
        m.record_auth("ok", "run");
        m.record_auth("unauthorized", "unknown");
        m.record_concurrency_decision("a100", "dynamic", "allow");
        m.record_concurrency_reload("ok");
        m.record_concurrency_gc("deleted");
        m.record_results_upload("ok", 4096);

        let text = m.gather().expect("gather");
        assert!(
            text.contains(
                r#"crucible_kueue_tool_calls_total{caller_kind="run",outcome="ok",tool="workload_submit"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_tool_duration_seconds_count{tool="workload_submit"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_auth_requests_total{caller_kind="run",outcome="ok"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_concurrency_decisions_total{action="dynamic",outcome="allow",pool="a100"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_concurrency_policy_reloads_total{outcome="ok"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_concurrency_gc_total{outcome="deleted"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_results_uploads_total{outcome="ok"} 1"#),
            "{text}"
        );
        assert!(
            text.contains("crucible_kueue_results_upload_bytes_total 4096"),
            "{text}"
        );
    }
}
