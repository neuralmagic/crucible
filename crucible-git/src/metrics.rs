//! Prometheus metrics for `crucible-git`: an explicit [`Metrics`] registry threaded through the
//! auth middleware, smart-HTTP/MITM relay, and MCP server, rendered at `GET /metrics`.

use anyhow::{Context, Result};
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, IntGaugeVec, Opts, Registry, TextEncoder,
};
use std::sync::Arc;

pub(crate) const TEXT_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// Metric registry and families for one `crucible-git` sidecar instance.
#[derive(Clone)]
pub struct Metrics(Arc<Inner>);

struct Inner {
    registry: Registry,
    requests_total: IntCounterVec,
    request_duration_seconds: HistogramVec,
    refusals_total: IntCounterVec,
    auth_requests_total: IntCounterVec,
    mcp_calls_total: IntCounterVec,
    mcp_duration_seconds: HistogramVec,
}

impl Metrics {
    pub fn new() -> Result<Self> {
        let registry = Registry::new();

        let build_info = IntGaugeVec::new(
            Opts::new(
                "crucible_git_build_info",
                "Build version and git commit of this crucible-git binary.",
            ),
            &["version", "commit"],
        )?;
        build_info
            .with_label_values(&[env!("CARGO_PKG_VERSION"), env!("CRUCIBLE_GIT_SHA")])
            .set(1);

        let requests_total = IntCounterVec::new(
            Opts::new(
                "crucible_git_requests_total",
                "Relayed GitHub requests, by surface (smart_http/mitm_git/mitm_rest/mitm_graphql) and outcome.",
            ),
            &["surface", "outcome"],
        )?;
        let request_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_git_request_duration_seconds",
                "Wall-clock duration of a relayed GitHub request, by surface.",
            )
            .buckets(vec![
                0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ]),
            &["surface"],
        )?;
        let refusals_total = IntCounterVec::new(
            Opts::new(
                "crucible_git_refusals_total",
                "Refused git/GitHub requests, by surface and reason.",
            ),
            &["surface", "reason"],
        )?;
        let auth_requests_total = IntCounterVec::new(
            Opts::new(
                "crucible_git_auth_requests_total",
                "Sandbox authentication attempts, by outcome (ok/unauthorized/forbidden).",
            ),
            &["outcome"],
        )?;
        let mcp_calls_total = IntCounterVec::new(
            Opts::new(
                "crucible_git_mcp_calls_total",
                "Git MCP tool calls, by tool name and outcome (ok/refused/error).",
            ),
            &["tool", "outcome"],
        )?;
        let mcp_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_git_mcp_duration_seconds",
                "Wall-clock duration of a git MCP tool call, by tool name.",
            )
            .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0]),
            &["tool"],
        )?;

        registry.register(Box::new(build_info))?;
        registry.register(Box::new(requests_total.clone()))?;
        registry.register(Box::new(request_duration_seconds.clone()))?;
        registry.register(Box::new(refusals_total.clone()))?;
        registry.register(Box::new(auth_requests_total.clone()))?;
        registry.register(Box::new(mcp_calls_total.clone()))?;
        registry.register(Box::new(mcp_duration_seconds.clone()))?;

        Ok(Metrics(Arc::new(Inner {
            registry,
            requests_total,
            request_duration_seconds,
            refusals_total,
            auth_requests_total,
            mcp_calls_total,
            mcp_duration_seconds,
        })))
    }

    pub(crate) fn record_request(&self, surface: &str, outcome: &str, secs: f64) {
        self.0
            .requests_total
            .with_label_values(&[surface, outcome])
            .inc();
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .request_duration_seconds
                .with_label_values(&[surface])
                .observe(secs);
        }
    }

    pub(crate) fn record_refusal(&self, surface: &str, reason: &str) {
        self.0
            .refusals_total
            .with_label_values(&[surface, reason])
            .inc();
    }

    pub(crate) fn record_auth(&self, outcome: &str) {
        self.0
            .auth_requests_total
            .with_label_values(&[outcome])
            .inc();
    }

    pub(crate) fn record_mcp_call(&self, tool: &str, outcome: &str, secs: f64) {
        self.0
            .mcp_calls_total
            .with_label_values(&[tool, outcome])
            .inc();
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .mcp_duration_seconds
                .with_label_values(&[tool])
                .observe(secs);
        }
    }

    pub(crate) fn gather(&self) -> Result<String> {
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
    fn gather_renders_build_info_relay_refusal_auth_and_mcp_metrics() {
        let m = Metrics::new().expect("metrics");
        m.record_request("mitm_rest", "ok", 0.15);
        m.record_refusal("mitm_graphql", "policy");
        m.record_auth("ok");
        m.record_mcp_call("open_pr", "ok", 0.4);

        let text = m.gather().expect("gather");
        assert!(text.contains("crucible_git_build_info{"), "{text}");
        assert!(
            text.contains(r#"crucible_git_requests_total{outcome="ok",surface="mitm_rest"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_git_refusals_total{reason="policy",surface="mitm_graphql"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_git_auth_requests_total{outcome="ok"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_git_mcp_calls_total{outcome="ok",tool="open_pr"} 1"#),
            "{text}"
        );
    }
}
