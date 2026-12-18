//! The controller's Prometheus surface: a [`Metrics`] context struct that owns one registry and
//! every metric family, hung on the [`crate::client::Db`] (the object already threaded through every
//! choke point) and rendered at `GET /metrics` on the existing axum server.
//!
//! Two kinds of metric live here, split by how they're kept fresh:
//!   * **Event metrics** (counters + histograms) are moved at the choke point that observes the
//!     event — spend at [`crate::client::Db::ledger_append`], verdicts in `apply_verdict`, runs in
//!     `complete_run`, turns + queue-wait in [`crate::runs::workpod`], reconcile duration around
//!     [`crate::issues::reconcile::reconcile`]. They live for the process's life and only ever go up.
//!   * **State gauges** that mirror the DB (workpods by kind/state, approvals pending, the day's spend
//!     and its ceiling) are recomputed on scrape in [`Metrics::gather`] — a single query per family
//!     beats sprinkling gauge writes across every transition and can never drift from the table.
//!
//! There is NO global registry: `Metrics` is Clone (an `Arc` inside) and passed explicitly. The
//! entrypoint builds one and attaches it to the ledger; tests build their own. A `Db` with no
//! metrics attached (every test that doesn't opt in) simply skips the increments.

use anyhow::{Context, Result};
use prometheus::{
    CounterVec, Encoder, Gauge, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec,
    IntGauge, IntGaugeVec, Opts, Registry, TextEncoder,
};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// The content type of the Prometheus text exposition format, echoed on the `/metrics` response.
pub(crate) const TEXT_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// The metric registry plus every family, behind one `Arc` so cloning a [`Db`] is cheap.
#[derive(Clone)]
pub struct Metrics(Arc<Inner>);

struct Inner {
    registry: Registry,

    // --- run + turn outcomes (moved at ingest / dispatch) -------------------------------------
    runs_total: IntCounterVec,
    run_duration_seconds: Histogram,
    turns_total: IntCounterVec,

    spend_usd_total: CounterVec,
    tokens_total: IntCounterVec,

    // --- reconcile + upstream ----------------------------------------------------------------
    reconcile_duration_seconds: HistogramVec,
    reconcile_inflight_seconds: Gauge,
    reconcile_started: Mutex<Option<Instant>>,
    ingest_failures_total: IntCounter,

    leader: IntGauge,
    policy_fallback: IntGauge,
    trigger_fires_total: IntCounterVec,

    kube_requests_total: IntCounterVec,
    kube_request_duration_seconds: HistogramVec,

    // --- live relay (read-only SSE over the loop-pod control bridge) --------------------------
    live_streams: prometheus::IntGauge,
    live_relay_errors_total: IntCounterVec,

    // --- report-site parity: artifact proxy + parquet exports ---------------------------------
    artifact_requests_total: IntCounterVec,

    // --- runtime config overrides (Lane O2) ---------------------------------------------------
    config_override_active: IntGaugeVec,
    config_reloads_total: IntCounterVec,

    // --- state gauges, set on scrape from the DB ---------------------------------------------
    daily_spend_usd: prometheus::Gauge,
    daily_ceiling_usd: prometheus::Gauge,
    daily_tokens: IntGaugeVec,
    workpods: IntGaugeVec,
    launches_pending: IntGaugeVec,
    launch_pending_oldest_seconds: Gauge,
    runs_running: IntGauge,
    runs_cap: IntGauge,
    schedules: IntGaugeVec,
    schedule_overdue_seconds: Gauge,
    federated_kueue: Mutex<String>,
}

/// Buckets sized minutes-to-hours: a loop run is a multi-minute-to-multi-hour affair.
fn run_duration_buckets() -> Vec<f64> {
    vec![
        30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0, 7200.0, 14400.0, 28800.0,
    ]
}

impl Metrics {
    /// Build a fresh registry and register every family. Fallible only in principle (the names are
    /// static and valid, the registry is fresh, so a duplicate/format error can't happen at
    /// runtime) — surfaced as a `Result` so the caller never has to `unwrap`.
    pub fn new() -> Result<Self> {
        let registry = Registry::new();

        let build_info = IntGaugeVec::new(
            Opts::new(
                "crucible_build_info",
                "Build version and git commit of this controller binary.",
            ),
            &["version", "commit"],
        )?;
        build_info
            .with_label_values(&[env!("CARGO_PKG_VERSION"), env!("CRUCIBLE_GIT_SHA")])
            .set(1);

        let runs_total = IntCounterVec::new(
            Opts::new(
                "crucible_runs_total",
                "Loop runs ingested, by outcome and repo.",
            ),
            &["outcome", "repo"],
        )?;
        let run_duration_seconds = Histogram::with_opts(
            HistogramOpts::new(
                "crucible_run_duration_seconds",
                "Wall-clock duration of an ingested loop run.",
            )
            .buckets(run_duration_buckets()),
        )?;
        let turns_total = IntCounterVec::new(
            Opts::new(
                "crucible_turns_total",
                "Controller-dispatched work turns, by kind and outcome.",
            ),
            &["kind", "outcome"],
        )?;

        let spend_usd_total = CounterVec::new(
            Opts::new("crucible_spend_usd_total", "USD ledgered, by cost tag."),
            &["cost_tag"],
        )?;
        let tokens_total = IntCounterVec::new(
            Opts::new(
                "crucible_tokens_total",
                "Tokens ledgered from ingested runs, by harness, model, and kind.",
            ),
            &["harness", "model", "kind"],
        )?;

        let reconcile_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_reconcile_duration_seconds",
                "Duration of one reconcile step, by outcome.",
            )
            .buckets(vec![
                0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 15.0, 30.0, 60.0, 120.0,
            ]),
            &["outcome"],
        )?;
        let reconcile_inflight_seconds = Gauge::new(
            "crucible_reconcile_inflight_seconds",
            "How long the reconcile step now running has been running; 0 when idle.",
        )?;
        let ingest_failures_total = IntCounter::new(
            "crucible_ingest_failures_total",
            "Run-completion ingests that failed to fold a session log.",
        )?;

        let leader = IntGauge::new(
            "crucible_leader",
            "1 on the replica holding the leader lease and fence, else 0.",
        )?;
        let policy_fallback = IntGauge::new(
            "crucible_policy_fallback",
            "1 when the active policy set failed to load and the shipped default is in force.",
        )?;
        let trigger_fires_total = IntCounterVec::new(
            Opts::new(
                "crucible_trigger_fires_total",
                "Standing-trigger sweep results, by trigger and outcome (fired/skipped/error).",
            ),
            &["trigger", "outcome"],
        )?;

        let kube_requests_total = IntCounterVec::new(
            Opts::new(
                "crucible_kube_requests_total",
                "Kube API requests, by cluster, verb, resource and outcome (ok, status code, connect/timeout/tls/transport).",
            ),
            &["cluster", "verb", "resource", "outcome"],
        )?;
        let kube_request_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "crucible_kube_request_duration_seconds",
                "Time to a kube API response or failure, by cluster and verb.",
            )
            .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0]),
            &["cluster", "verb"],
        )?;

        let live_streams = prometheus::IntGauge::new(
            "crucible_live_streams",
            "Open read-only live-relay SSE streams dialing loop-pod control bridges.",
        )?;
        let live_relay_errors_total = IntCounterVec::new(
            Opts::new(
                "crucible_live_relay_errors_total",
                "Live-relay failures, by reason (connect/resolve/io).",
            ),
            &["reason"],
        )?;

        let artifact_requests_total = IntCounterVec::new(
            Opts::new(
                "crucible_artifact_requests_total",
                "Run-artifact proxy requests, by outcome (ok/rejected/not_found/fetch_error/…).",
            ),
            &["outcome"],
        )?;

        let config_override_active = IntGaugeVec::new(
            Opts::new(
                "crucible_config_override_active",
                "1 when a config knob is currently set by a runtime override, else 0, by knob.",
            ),
            &["knob"],
        )?;
        let config_reloads_total = IntCounterVec::new(
            Opts::new(
                "crucible_config_reloads_total",
                "Overrides ConfigMap reloads, by outcome (ok/invalid/error).",
            ),
            &["outcome"],
        )?;

        let daily_spend_usd = prometheus::Gauge::new(
            "crucible_daily_spend_usd",
            "USD ledgered so far on the current UTC day (refreshed on scrape).",
        )?;
        let daily_ceiling_usd = prometheus::Gauge::new(
            "crucible_daily_ceiling_usd",
            "The global daily spend ceiling in USD (refreshed on scrape).",
        )?;
        let daily_tokens = IntGaugeVec::new(
            Opts::new(
                "crucible_daily_tokens",
                "Tokens ledgered so far on the current UTC day, by harness, model, and kind.",
            ),
            &["harness", "model", "kind"],
        )?;
        let workpods = IntGaugeVec::new(
            Opts::new(
                "crucible_workpods",
                "Work pods tracked in the ledger, by kind and state (queued = queue depth).",
            ),
            &["kind", "state"],
        )?;
        let launches_pending = IntGaugeVec::new(
            Opts::new(
                "crucible_launches_pending",
                "Playbook launches at new, not yet dispatched, by playbook.",
            ),
            &["playbook"],
        )?;
        let launch_pending_oldest_seconds = Gauge::new(
            "crucible_launch_pending_oldest_seconds",
            "Age of the oldest playbook launch still at new; 0 when none wait.",
        )?;
        let runs_running = IntGauge::new(
            "crucible_runs_running",
            "Launches at running, the count the concurrency cap admits against.",
        )?;
        let runs_cap = IntGauge::new(
            "crucible_runs_cap",
            "The effective max_concurrent_pods cap.",
        )?;
        let schedules = IntGaugeVec::new(
            Opts::new(
                "crucible_schedules",
                "Recurring schedules, by target kind and whether enabled.",
            ),
            &["target_kind", "enabled"],
        )?;
        let schedule_overdue_seconds = Gauge::new(
            "crucible_schedule_overdue_seconds",
            "How far past due the most overdue enabled schedule is; 0 when none are.",
        )?;

        registry.register(Box::new(build_info))?;
        registry.register(Box::new(runs_total.clone()))?;
        registry.register(Box::new(run_duration_seconds.clone()))?;
        registry.register(Box::new(turns_total.clone()))?;
        registry.register(Box::new(spend_usd_total.clone()))?;
        registry.register(Box::new(tokens_total.clone()))?;
        registry.register(Box::new(reconcile_duration_seconds.clone()))?;
        registry.register(Box::new(reconcile_inflight_seconds.clone()))?;
        registry.register(Box::new(ingest_failures_total.clone()))?;
        registry.register(Box::new(leader.clone()))?;
        registry.register(Box::new(policy_fallback.clone()))?;
        registry.register(Box::new(trigger_fires_total.clone()))?;
        registry.register(Box::new(kube_requests_total.clone()))?;
        registry.register(Box::new(kube_request_duration_seconds.clone()))?;
        registry.register(Box::new(live_streams.clone()))?;
        registry.register(Box::new(live_relay_errors_total.clone()))?;
        registry.register(Box::new(artifact_requests_total.clone()))?;
        registry.register(Box::new(config_override_active.clone()))?;
        registry.register(Box::new(config_reloads_total.clone()))?;
        registry.register(Box::new(daily_spend_usd.clone()))?;
        registry.register(Box::new(daily_ceiling_usd.clone()))?;
        registry.register(Box::new(daily_tokens.clone()))?;
        registry.register(Box::new(workpods.clone()))?;
        registry.register(Box::new(launches_pending.clone()))?;
        registry.register(Box::new(launch_pending_oldest_seconds.clone()))?;
        registry.register(Box::new(runs_running.clone()))?;
        registry.register(Box::new(runs_cap.clone()))?;
        registry.register(Box::new(schedules.clone()))?;
        registry.register(Box::new(schedule_overdue_seconds.clone()))?;

        Ok(Metrics(Arc::new(Inner {
            registry,
            runs_total,
            run_duration_seconds,
            turns_total,
            spend_usd_total,
            tokens_total,
            reconcile_duration_seconds,
            reconcile_inflight_seconds,
            reconcile_started: Mutex::new(None),
            ingest_failures_total,
            leader,
            policy_fallback,
            trigger_fires_total,
            kube_requests_total,
            kube_request_duration_seconds,
            live_streams,
            live_relay_errors_total,
            artifact_requests_total,
            config_override_active,
            config_reloads_total,
            daily_spend_usd,
            daily_ceiling_usd,
            daily_tokens,
            workpods,
            launches_pending,
            launch_pending_oldest_seconds,
            runs_running,
            runs_cap,
            schedules,
            schedule_overdue_seconds,
            federated_kueue: Mutex::new(String::new()),
        })))
    }

    /// A run-artifact proxy request finished with `outcome` (ok/rejected/run_not_found/not_found/
    /// no_evidence/not_modified/fetch_error).
    pub(crate) fn record_artifact_request(&self, outcome: &str) {
        self.0
            .artifact_requests_total
            .with_label_values(&[outcome])
            .inc();
    }

    // --- choke-point moves --------------------------------------------------------------------

    pub(crate) fn record_run(&self, outcome: &str, repo: &str, duration_secs: Option<f64>) {
        self.0.runs_total.with_label_values(&[outcome, repo]).inc();
        if let Some(d) = duration_secs.filter(|d| d.is_finite() && *d >= 0.0) {
            self.0.run_duration_seconds.observe(d);
        }
    }

    /// A controller-dispatched work turn reached an outcome (`crate::runs::workpod` dispatch).
    pub(crate) fn record_turn(&self, kind: &str, outcome: &str) {
        self.0.turns_total.with_label_values(&[kind, outcome]).inc();
    }

    /// USD was ledgered under `cost_tag` ([`crate::client::Db::ledger_append`]).
    pub(crate) fn record_spend(&self, cost_tag: &str, usd: f64) {
        // A counter can't decrease; a capped/zero row moves nothing, a negative would panic.
        if usd.is_finite() && usd > 0.0 {
            self.0
                .spend_usd_total
                .with_label_values(&[cost_tag])
                .inc_by(usd);
        }
    }

    pub(crate) fn record_tokens(&self, entry: &crate::ledger::TokenLedgerEntry) {
        for (kind, count) in [
            ("input", entry.input_tokens),
            ("output", entry.output_tokens),
            ("cache_read", entry.cache_read_tokens),
            ("cache_write", entry.cache_write_tokens),
        ] {
            if count > 0 {
                self.0
                    .tokens_total
                    .with_label_values(&[entry.harness.as_str(), entry.model.as_str(), kind])
                    .inc_by(count);
            }
        }
    }

    /// One reconcile step finished (`ok`/`error`) in `secs`.
    pub(crate) fn observe_reconcile(&self, outcome: &str, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .reconcile_duration_seconds
                .with_label_values(&[outcome])
                .observe(secs);
        }
    }

    pub(crate) fn reconcile_guard(&self) -> ReconcileGuard {
        *self
            .0
            .reconcile_started
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        ReconcileGuard(self.clone())
    }

    pub fn set_leader(&self, leading: bool) {
        self.0.leader.set(i64::from(leading));
    }

    pub fn set_policy_fallback(&self, fallback: bool) {
        self.0.policy_fallback.set(i64::from(fallback));
    }

    pub fn set_federated_kueue(&self, text: String) {
        *self
            .0
            .federated_kueue
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = text;
    }

    pub(crate) fn record_trigger_fires(&self, trigger: &str, outcome: &str, n: usize) {
        if n > 0 {
            self.0
                .trigger_fires_total
                .with_label_values(&[trigger, outcome])
                .inc_by(u64::try_from(n).unwrap_or(u64::MAX));
        }
    }

    pub(crate) fn record_kube_request(
        &self,
        cluster: &str,
        verb: &str,
        resource: &str,
        outcome: &str,
        secs: f64,
    ) {
        self.0
            .kube_requests_total
            .with_label_values(&[cluster, verb, resource, outcome])
            .inc();
        if secs.is_finite() && secs >= 0.0 {
            self.0
                .kube_request_duration_seconds
                .with_label_values(&[cluster, verb])
                .observe(secs);
        }
    }

    /// A run-completion ingest failed to fold its session log.
    pub(crate) fn record_ingest_failure(&self) {
        self.0.ingest_failures_total.inc();
    }

    /// A read-only live-relay SSE stream opened (dialing a loop-pod control bridge).
    pub(crate) fn live_stream_opened(&self) {
        self.0.live_streams.inc();
    }

    /// A live-relay SSE stream closed (client disconnected or the bridge ended). Paired with
    /// [`Metrics::live_stream_opened`] via a drop guard so the gauge can never leak.
    pub(crate) fn live_stream_closed(&self) {
        self.0.live_streams.dec();
    }

    /// Open a live-relay stream on the gauge and hand back the guard that closes it on drop, so a
    /// disconnect or any early return can never leak the count.
    pub(crate) fn live_stream_guard(&self) -> LiveStreamGuard {
        self.live_stream_opened();
        LiveStreamGuard(self.clone())
    }

    /// A live relay failed for `reason` (`connect`/`resolve`/`io`).
    pub(crate) fn record_live_error(&self, reason: &str) {
        self.0
            .live_relay_errors_total
            .with_label_values(&[reason])
            .inc();
    }

    /// A runtime overrides ConfigMap reload finished (`ok`/`invalid`/`error`).
    pub(crate) fn record_config_reload(&self, outcome: &str) {
        self.0
            .config_reloads_total
            .with_label_values(&[outcome])
            .inc();
    }

    /// Set the override-active gauge for `knob` (1 when overridden, else 0). Moved on every override
    /// swap so the gauge mirrors the live override set.
    pub(crate) fn set_config_override_active(&self, knob: &str, active: bool) {
        self.0
            .config_override_active
            .with_label_values(&[knob])
            .set(i64::from(active));
    }

    // --- scrape -------------------------------------------------------------------------------

    /// Set the DB-mirrored gauges from `state` and encode the whole registry in the Prometheus
    /// text format. The `/metrics` route reads the state and calls this on every scrape.
    pub(crate) fn gather(&self, state: GaugeState) -> Result<String> {
        self.0.daily_spend_usd.set(state.daily_spend_usd);
        if let Some(c) = state.daily_ceiling_usd {
            self.0.daily_ceiling_usd.set(c);
        }
        self.0.daily_tokens.reset();
        for row in &state.daily_tokens {
            for (kind, count) in [
                ("input", row.input_tokens),
                ("output", row.output_tokens),
                ("cache_read", row.cache_read_tokens),
                ("cache_write", row.cache_write_tokens),
            ] {
                if count > 0 {
                    self.0
                        .daily_tokens
                        .with_label_values(&[row.harness.as_str(), row.model.as_str(), kind])
                        .set(count);
                }
            }
        }
        // Reset each vec so a family that dropped to zero disappears, then set every observed pair.
        self.0.workpods.reset();
        for (kind, pod_state, n) in &state.workpods {
            self.0
                .workpods
                .with_label_values(&[kind.as_str(), pod_state])
                .set(*n);
        }
        self.0.launches_pending.reset();
        for (playbook, n) in &state.launches_pending {
            self.0
                .launches_pending
                .with_label_values(&[playbook.as_str()])
                .set(*n);
        }
        self.0
            .launch_pending_oldest_seconds
            .set(state.launch_pending_oldest_seconds);
        self.0.runs_running.set(state.runs_running);
        if let Some(cap) = state.runs_cap {
            self.0.runs_cap.set(i64::from(cap));
        }
        self.0.schedules.reset();
        for (target_kind, enabled, n) in &state.schedules {
            let enabled = if *enabled { "true" } else { "false" };
            self.0
                .schedules
                .with_label_values(&[target_kind.as_str(), enabled])
                .set(*n);
        }
        self.0
            .schedule_overdue_seconds
            .set(state.schedule_overdue_seconds);
        let started = *self
            .0
            .reconcile_started
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.0
            .reconcile_inflight_seconds
            .set(started.map_or(0.0, |at| at.elapsed().as_secs_f64()));
        let mut buf = Vec::new();
        let encoder = TextEncoder::new();
        encoder
            .encode(&self.0.registry.gather(), &mut buf)
            .context("encoding the Prometheus text exposition")?;
        let mut text =
            String::from_utf8(buf).context("Prometheus text exposition was not UTF-8")?;
        let federated = self
            .0
            .federated_kueue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if !federated.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&federated);
        }
        Ok(text)
    }

    #[cfg(test)]
    pub(crate) fn registry(&self) -> &Registry {
        &self.0.registry
    }
}

/// Holds one open live-relay stream on the gauge; dropping it closes the stream. Built through
/// [`Metrics::live_stream_guard`].
pub(crate) struct LiveStreamGuard(Metrics);

impl Drop for LiveStreamGuard {
    fn drop(&mut self) {
        self.0.live_stream_closed();
    }
}

/// Holds the reconcile step in flight; dropping it marks the worker idle. Built through
/// [`Metrics::reconcile_guard`].
pub(crate) struct ReconcileGuard(Metrics);

impl Drop for ReconcileGuard {
    fn drop(&mut self) {
        *self
            .0
            .0
            .reconcile_started
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// The DB-mirrored gauge values one scrape sets before rendering. Read by the `/metrics` route,
/// which owns the queries; the registry itself never touches the database.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct GaugeState {
    pub(crate) daily_spend_usd: f64,
    pub(crate) daily_ceiling_usd: Option<f64>,
    pub(crate) daily_tokens: Vec<crate::ledger::TokenDayRow>,
    /// `(kind, state, count)` for every observed work-pod pair.
    pub(crate) workpods: Vec<(String, &'static str, i64)>,
    pub(crate) launches_pending: Vec<(String, i64)>,
    pub(crate) launch_pending_oldest_seconds: f64,
    pub(crate) runs_running: i64,
    pub(crate) runs_cap: Option<u32>,
    pub(crate) schedules: Vec<(String, bool, i64)>,
    pub(crate) schedule_overdue_seconds: f64,
}

#[cfg(test)]
mod tests {
    use crate::client::Db;
    use crate::metrics::{Metrics, TEXT_CONTENT_TYPE};
    use prometheus::{Encoder, TextEncoder};

    /// The `/metrics` route returns 200, the Prometheus text content type, and a rendered family —
    /// with a DB-mirrored gauge (the ceiling) reflecting the caps on the state.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn metrics_route_renders_text_exposition(pool: sqlx::PgPool) -> anyhow::Result<()> {
        use tower::ServiceExt;
        let metrics = Metrics::new()?;
        let db = Db::new(pool).with_metrics(metrics.clone());
        // Book some spend so a counter family is non-empty.
        db.ledger_append(None, "rank", 0.05).await?;

        let state = crate::api::state::ApiState {
            caps: Some(crate::api::state::Caps {
                max_concurrent_pods: 2,
                daily_cost_ceiling: 50.0,
            }),
            ..crate::api::state::ApiState::test(db)
        };
        let app = crate::api::metrics::router(state);
        let res = app
            .oneshot(
                axum::http::Request::get("/metrics")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("route");
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(TEXT_CONTENT_TYPE)
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(
            text.contains(r#"crucible_spend_usd_total{cost_tag="rank"} 0.05"#),
            "{text}"
        );
        // The scrape-time gauge picked up the ceiling from the caps on the state.
        assert!(text.contains("crucible_daily_ceiling_usd 50"), "{text}");
        Ok(())
    }

    #[test]
    fn spend_counter_ignores_zero_and_negative() {
        let m = Metrics::new().expect("metrics build");
        m.record_spend("capped", 0.0);
        m.record_spend("weird", -1.0);
        m.record_spend("rank", 0.25);
        let text = {
            let encoder = TextEncoder::new();
            let mut buf = Vec::new();
            encoder
                .encode(&m.registry().gather(), &mut buf)
                .expect("encode");
            String::from_utf8(buf).expect("utf8")
        };
        // Only the positive move created a series.
        assert!(
            text.contains(r#"crucible_spend_usd_total{cost_tag="rank"} 0.25"#),
            "{text}"
        );
        assert!(!text.contains(r#"cost_tag="capped""#));
        assert!(!text.contains(r#"cost_tag="weird""#));
    }
}
