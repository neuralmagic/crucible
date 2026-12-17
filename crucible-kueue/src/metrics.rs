//! Prometheus metrics for `crucible-kueue`: an explicit [`Metrics`] registry threaded through the
//! HTTP router, MCP tool handler, auth middleware, concurrency hook, results uploader, background
//! workload/pod telemetry sweep, and kube client, rendered at `GET /metrics`.

use anyhow::{Context, Result};
use prometheus::{
    Encoder, GaugeVec, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGaugeVec, Opts,
    Registry, TextEncoder,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) const TEXT_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// Metric registry and families for one `crucible-kueue` server instance.
#[derive(Clone)]
pub struct Metrics(Arc<Inner>);

struct Inner {
    registry: Registry,
    gauge_lock: Mutex<()>,
    tool_calls_total: IntCounterVec,
    tool_duration_seconds: HistogramVec,
    refusals_total: IntCounterVec,
    auth_requests_total: IntCounterVec,
    kube_requests_total: IntCounterVec,
    kube_request_duration_seconds: HistogramVec,
    concurrency_decisions_total: IntCounterVec,
    concurrency_policy_reloads_total: IntCounterVec,
    concurrency_gc_total: IntCounterVec,
    results_uploads_total: IntCounterVec,
    results_upload_bytes_total: IntCounter,
    workloads_pending: IntGaugeVec,
    workloads_partially_admitted: IntGaugeVec,
    workload_pending_oldest_seconds: GaugeVec,
    workload_admission_wait_seconds: HistogramVec,
    workload_quota_reserved_wait_seconds: HistogramVec,
    pods_stuck: IntGaugeVec,
    pod_image_pull_seconds: HistogramVec,
    pod_init_duration_seconds: HistogramVec,
    pod_startup_seconds: HistogramVec,
}

/// Point-in-time workload and pod gauges refreshed by the background telemetry sweep.
#[derive(Debug, Default)]
pub(crate) struct SweepGauges {
    pub(crate) workloads_pending: BTreeMap<(String, String), i64>,
    pub(crate) workloads_partially_admitted: BTreeMap<String, i64>,
    pub(crate) workload_pending_oldest_seconds: BTreeMap<String, f64>,
    pub(crate) pods_stuck: BTreeMap<&'static str, i64>,
}

impl Metrics {
    pub fn new() -> Result<Self> {
        let registry = Registry::new();

        let build_info = IntGaugeVec::new(
            Opts::new(
                "crucible_kueue_build_info",
                "Build version and git commit of this crucible-kueue binary.",
            ),
            &["version", "commit"],
        )?;
        build_info
            .with_label_values(&[env!("CARGO_PKG_VERSION"), env!("CRUCIBLE_GIT_SHA")])
            .set(1);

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
        let refusals_total = IntCounterVec::new(
            Opts::new(
                "crucible_kueue_refusals_total",
                "Refused MCP tool calls, by tool name and refusal reason.",
            ),
            &["tool", "reason"],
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

        let wait_buckets = vec![
            1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0,
        ];
        let workloads_pending = IntGaugeVec::new(
            Opts::new(
                "crucible_kueue_workloads_pending",
                "Managed Kueue workloads currently waiting for admission, by queue and reason.",
            ),
            &["queue", "reason"],
        )?;
        let workloads_partially_admitted = IntGaugeVec::new(
            Opts::new(
                "crucible_kueue_workloads_partially_admitted",
                "Multi-workload owners with at least one workload admitted and at least one still pending, by queue.",
            ),
            &["queue"],
        )?;
        let workload_pending_oldest_seconds = GaugeVec::new(
            Opts::new(
                "crucible_kueue_workload_pending_oldest_seconds",
                "Age of the longest currently open Kueue admission wait, by queue.",
            ),
            &["queue"],
        )?;
        let workload_admission_wait_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_workload_admission_wait_seconds",
                "Time from workload creation to Kueue admission, by queue.",
            )
            .buckets(wait_buckets.clone()),
            &["queue"],
        )?;
        let workload_quota_reserved_wait_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_workload_quota_reserved_wait_seconds",
                "Time spent between QuotaReserved and Admitted on a managed workload, by queue.",
            )
            .buckets(wait_buckets),
            &["queue"],
        )?;

        let startup_buckets = vec![1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0];
        let pods_stuck = IntGaugeVec::new(
            Opts::new(
                "crucible_kueue_pods_stuck",
                "Managed workload pods currently in a stuck or failing state, by reason.",
            ),
            &["reason"],
        )?;
        let pod_image_pull_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_pod_image_pull_seconds",
                "Image pull duration observed from Pulling to Pulled pod events, by pod role.",
            )
            .buckets(vec![1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0]),
            &["role"],
        )?;
        let pod_init_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_pod_init_duration_seconds",
                "Init container duration on managed pods (model downloads and setup), by pod role.",
            )
            .buckets(startup_buckets.clone()),
            &["role"],
        )?;
        let pod_startup_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kueue_pod_startup_seconds",
                "Time from PodScheduled to ContainersReady on managed pods, by pod role.",
            )
            .buckets(startup_buckets),
            &["role"],
        )?;

        registry.register(Box::new(build_info))?;
        registry.register(Box::new(tool_calls_total.clone()))?;
        registry.register(Box::new(tool_duration_seconds.clone()))?;
        registry.register(Box::new(refusals_total.clone()))?;
        registry.register(Box::new(auth_requests_total.clone()))?;
        registry.register(Box::new(kube_requests_total.clone()))?;
        registry.register(Box::new(kube_request_duration_seconds.clone()))?;
        registry.register(Box::new(concurrency_decisions_total.clone()))?;
        registry.register(Box::new(concurrency_policy_reloads_total.clone()))?;
        registry.register(Box::new(concurrency_gc_total.clone()))?;
        registry.register(Box::new(results_uploads_total.clone()))?;
        registry.register(Box::new(results_upload_bytes_total.clone()))?;
        registry.register(Box::new(workloads_pending.clone()))?;
        registry.register(Box::new(workloads_partially_admitted.clone()))?;
        registry.register(Box::new(workload_pending_oldest_seconds.clone()))?;
        registry.register(Box::new(workload_admission_wait_seconds.clone()))?;
        registry.register(Box::new(workload_quota_reserved_wait_seconds.clone()))?;
        registry.register(Box::new(pods_stuck.clone()))?;
        registry.register(Box::new(pod_image_pull_seconds.clone()))?;
        registry.register(Box::new(pod_init_duration_seconds.clone()))?;
        registry.register(Box::new(pod_startup_seconds.clone()))?;

        Ok(Metrics(Arc::new(Inner {
            registry,
            gauge_lock: Mutex::new(()),
            tool_calls_total,
            tool_duration_seconds,
            refusals_total,
            auth_requests_total,
            kube_requests_total,
            kube_request_duration_seconds,
            concurrency_decisions_total,
            concurrency_policy_reloads_total,
            concurrency_gc_total,
            results_uploads_total,
            results_upload_bytes_total,
            workloads_pending,
            workloads_partially_admitted,
            workload_pending_oldest_seconds,
            workload_admission_wait_seconds,
            workload_quota_reserved_wait_seconds,
            pods_stuck,
            pod_image_pull_seconds,
            pod_init_duration_seconds,
            pod_startup_seconds,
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

    pub(crate) fn record_refusal(&self, tool: &str, reason: &str) {
        self.0
            .refusals_total
            .with_label_values(&[tool, reason])
            .inc();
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

    pub(crate) fn observe_admission_wait(&self, queue: &str, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .workload_admission_wait_seconds
                .with_label_values(&[queue])
                .observe(secs);
        }
    }

    pub(crate) fn observe_quota_reserved_wait(&self, queue: &str, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .workload_quota_reserved_wait_seconds
                .with_label_values(&[queue])
                .observe(secs);
        }
    }

    pub(crate) fn observe_pod_image_pull(&self, role: &str, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .pod_image_pull_seconds
                .with_label_values(&[role])
                .observe(secs);
        }
    }

    pub(crate) fn observe_pod_init_duration(&self, role: &str, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .pod_init_duration_seconds
                .with_label_values(&[role])
                .observe(secs);
        }
    }

    pub(crate) fn observe_pod_startup(&self, role: &str, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .pod_startup_seconds
                .with_label_values(&[role])
                .observe(secs);
        }
    }

    pub(crate) fn set_sweep_gauges(&self, gauges: &SweepGauges) {
        let _guard = self
            .0
            .gauge_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.0.workloads_pending.reset();
        for ((queue, reason), count) in &gauges.workloads_pending {
            self.0
                .workloads_pending
                .with_label_values(&[queue.as_str(), reason.as_str()])
                .set(*count);
        }
        self.0.workloads_partially_admitted.reset();
        for (queue, count) in &gauges.workloads_partially_admitted {
            self.0
                .workloads_partially_admitted
                .with_label_values(&[queue.as_str()])
                .set(*count);
        }
        self.0.workload_pending_oldest_seconds.reset();
        for (queue, secs) in &gauges.workload_pending_oldest_seconds {
            self.0
                .workload_pending_oldest_seconds
                .with_label_values(&[queue.as_str()])
                .set(*secs);
        }
        self.0.pods_stuck.reset();
        for (reason, count) in &gauges.pods_stuck {
            self.0.pods_stuck.with_label_values(&[*reason]).set(*count);
        }
    }

    pub fn gather(&self) -> Result<String> {
        let _guard = self
            .0
            .gauge_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
    use crate::metrics::{Metrics, SweepGauges};

    #[test]
    fn gather_renders_build_info_tool_auth_queue_pod_and_upload_metrics() {
        let m = Metrics::new().expect("metrics");
        m.record_tool_call("workload_submit", "ok", "run", 0.25);
        m.record_refusal("workload_submit", "rbac");
        m.record_auth("ok", "run");
        m.record_concurrency_decision("a100", "dynamic", "allow");
        m.record_concurrency_reload("ok");
        m.record_concurrency_gc("deleted");
        m.record_results_upload("ok", 4096);
        m.observe_admission_wait("gpu-default", 42.0);
        m.observe_quota_reserved_wait("gpu-default", 3.5);
        m.observe_pod_image_pull("worker", 18.0);
        m.observe_pod_init_duration("worker", 95.0);
        m.observe_pod_startup("worker", 130.0);

        let mut gauges = SweepGauges::default();
        gauges
            .workloads_pending
            .insert(("gpu-default".into(), "Inadmissible".into()), 2);
        gauges
            .workloads_partially_admitted
            .insert("gpu-default".into(), 1);
        gauges
            .workload_pending_oldest_seconds
            .insert("gpu-default".into(), 120.0);
        gauges.pods_stuck.insert("ImagePullBackOff", 1);
        m.set_sweep_gauges(&gauges);

        let text = m.gather().expect("gather");
        assert!(text.contains("crucible_kueue_build_info{"), "{text}");
        assert!(
            text.contains(
                r#"crucible_kueue_refusals_total{reason="rbac",tool="workload_submit"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_workloads_pending{queue="gpu-default",reason="Inadmissible"} 2"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_workloads_partially_admitted{queue="gpu-default"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_workload_admission_wait_seconds_count{queue="gpu-default"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_pods_stuck{reason="ImagePullBackOff"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_pod_init_duration_seconds_count{role="worker"} 1"#),
            "{text}"
        );
        assert!(
            text.contains("crucible_kueue_results_upload_bytes_total 4096"),
            "{text}"
        );
    }
}
