//! The resident shell: `select!`s a discovery timer against the manual trigger and leadership,
//! and runs the [`WorkQueue`] worker, the launch loop, and the pod-completion watch alongside it.
//! Every source only ever calls [`WorkQueue::enqueue`].
//!
//! `crucible-controller autopilot` (no `--once`) builds a runtime, assembles the [`Wiring`], and calls
//! [`run`]; `--once` ([`crate::daemon::autopilot::run_once`]) enqueues non-terminal rows and drains
//! without a resident loop — same reconcile core, no sources needed.

#![allow(clippy::disallowed_macros)]

pub(crate) mod api;
pub mod autopilot;
#[cfg(feature = "autoresearch")]
pub mod autopilot_flag;
pub mod launch_loop;
pub mod leader;
pub mod overrides;
pub mod overrides_store;
pub mod queue;
pub mod runtime;

use crate::daemon::queue::TestSyncMarker;
use crate::daemon::queue::{
    BoxFuture, DiscoverySource, DueSource, IssueKey, ParkFn, Pass, QueueConfig, ReconcileFn,
    WorkQueue,
};
use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::Pod;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval};

/// A stream of completed-loop-pod issue keys the daemon enqueues (the pod-completion edge). Boxed so
/// `run` doesn't name a concrete stream type: production is [`kube_completion_stream`], the test
/// harness feeds a channel-backed one so the daemon runs for real without a cluster.
pub type CompletionStream = Pin<Box<dyn futures_util::Stream<Item = IssueKey> + Send>>;

/// A live fetch of the non-terminal issue keys (`Db::non_terminal_keys`), for the manual
/// reconcile-now pass — the startup re-enqueue's semantics, re-runnable at trigger time.
pub type NonTerminalFn = Arc<dyn Fn() -> BoxFuture<Result<Vec<String>>> + Send + Sync>;

/// Everything [`run`] plugs into its `select!` loop beyond the queue config: the reconcile core, the
/// park callback, the discovery sources, and the pod-completion stream. Bundled into one struct so
/// `run` stays a five-parameter call as the wiring grows.
pub struct Wiring {
    /// The work queue the worker drains. Passed in (not created inside [`run`]) so the caller can
    /// also hand its [`WorkQueue`] handle to the override sink — human overrides enqueue into the very
    /// queue the worker serves, composing with the sources instead of a second, disconnected one.
    queue: WorkQueue,
    reconcile: ReconcileFn,
    park: ParkFn,
    discovery: Arc<dyn DiscoverySource>,
    completions: CompletionStream,
    /// The due-time triggers the launch loop drives. `None` runs no launch loop.
    launches: Option<Arc<dyn DueSource>>,
    calls: Option<Arc<dyn DueSource>>,
    /// The development watchdog's sweep, when this build can repair drafts. The leader alone runs
    /// it, like every other loop.
    #[cfg(feature = "autoresearch")]
    watchdog: Option<WatchdogWiring>,
    /// Fresh non-terminal keys for the manual reconcile-now pass (the API's kick-it-now button):
    /// the pass runs a discovery poll AND a full re-enqueue, so stuck rows re-drive immediately
    /// instead of waiting out the cadence.
    reenqueue_all: NonTerminalFn,
}

/// The label the launch path sets on every loop pod it renders, mapping a pod back to
/// the issue key that spawned it. Recorded here as the source of truth for the launch path to
/// consume.
pub(crate) const ISSUE_KEY_LABEL: &str = "crucible.dev/issue-key";
/// The exact issue key (`owner/repo#N`, verbatim) — annotation because label values can't hold
/// `/` or `#`. The launch path stamps both; the watch reads this one.
pub const ISSUE_KEY_ANNOTATION: &str = "crucible.dev/issue-key";
/// The controller-minted run id a loop-run pod carries (`crate::runs::workpod::stamp_run_pod` stamps it),
/// mapping the pod back to its `runs` row + stored session. Distinct from the work-pod name.
pub const RUN_ID_ANNOTATION: &str = "crucible.dev/run-id";

/// The selector every rendered loop pod carries. The shared `key=value` literal lives in
/// `crucible-contract` (the `crucible` binary renders pods with it, this daemon watches on it).
pub use crucible_contract::MANAGED_BY_SELECTOR;

/// Assemble the production [`Wiring`] from an open ledger + config: the reconcile core with the
/// human-override drain in front, the machine park callback, the three approval polls + upstream
/// watermark as one [`MultiDiscovery`]. The binary's daemon and the
/// integration harness both call this, so the daemon under test IS the assembled daemon — the
/// harness substitutes only the two cluster edges ([`CompletionStream`] and the
/// [`crate::runs::workpod::PodDispatcher`]).
pub async fn assemble(
    db: &crate::client::Db,
    cfg: &crate::config::ControllerCfg,
    queue: WorkQueue,
    overrides: Arc<crate::daemon::overrides::OverrideStore>,
    completions: CompletionStream,
    policy: crate::authz::policy::ActivePolicy,
) -> Wiring {
    // A failed reconcile that exhausts its retry budget parks the issue with the last error as the
    // reason (machine park — a human sweep or an upstream change can revive it).
    // `park_issue` is async; the `ParkFn` boundary is sync, so it's spawned.
    let park_db = db.clone();
    let park: ParkFn = Arc::new(move |key: IssueKey, reason: String| {
        let db = park_db.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::issues::transitions::park_and_purge(
                db.pool(),
                &key.0,
                &reason,
                crate::model::ParkedBy::Machine,
            )
            .await
            {
                tracing::error!(issue_key = %key.0, error = format!("{e:#}"), "daemon: failed to park issue");
            }
        });
    });

    // The reconcile core with the pending human override drained first, so an
    // operator's park/unpark/bump composes with claims instead of racing them.
    let rec_db = db.clone();
    // A collection that frees a slot re-drives the eldest queued issue through this queue.
    let mut rec_cfg = cfg.clone();
    rec_cfg.runtime.queue = Some(queue.clone());
    let reconcile: ReconcileFn = Arc::new(move |key: IssueKey| {
        let db = rec_db.clone();
        let cfg = rec_cfg.clone();
        let store = overrides.clone();
        Box::pin(async move {
            let applied = crate::daemon::overrides::apply_pending(
                &db,
                &store,
                &key.0,
                cfg.issues_run_tokens(),
            )
            .await?;
            if let Some(ov) = applied
                && ov.kind == crate::daemon::queue::OverrideKind::Cancel
            {
                crate::runs::cancel::cancel_runs(&db, &cfg, &key.0, ov.actor.as_deref()).await?;
            }
            crate::issues::reconcile::reconcile(&db, &cfg, &key.0).await
        })
    });

    let trigger_sweep = |triggers: Vec<Arc<dyn crate::launches::standing::LaunchTrigger>>| {
        crate::launches::standing::TriggerSweep::new(
            db.clone(),
            triggers,
            cfg.schedule_auto_disable_failures,
            Some(policy.clone()),
        )
    };
    // Every launch trigger claims its row and mints the launch in one transaction, then enqueues
    // the key. The ones with a due time run on the launch loop; the watches poll a tracker, so
    // they stay on the discovery cadence. Launches minted on any replica, the standby's included,
    // reach this queue through the pending-launch source.
    let launches: Arc<dyn DueSource> = Arc::new(MultiDue::new(vec![
        Arc::new(trigger_sweep(vec![
            Arc::new(crate::launches::one_shots::OneShotTrigger),
            Arc::new(crate::launches::schedules::ScheduleTrigger::new(
                db.clone(),
                cfg.overrides.clone(),
            )),
            Arc::new(crate::launches::webhooks::trigger::WebhookTrigger),
        ])),
        Arc::new(crate::launches::pending::PendingLaunches::new(
            db.pool().clone(),
        )),
        Arc::new(crate::daemon::overrides::PendingOverrides::new(
            db.pool().clone(),
        )),
    ]));
    let calls: Arc<dyn DueSource> =
        Arc::new(crate::calls::refresh::CallRefresh::new(db.clone(), cfg));
    let mut sources: Vec<Arc<dyn DiscoverySource>> = vec![
        Arc::new(trigger_sweep(vec![Arc::new(
            crate::launches::watches::WatchTrigger::new(crate::launches::jira::trackers(
                cfg.jira_config(),
            )),
        )])),
        Arc::new(crate::launches::webhooks::trigger::WebhookHousekeeping::new(db.clone())),
        Arc::new(crate::runs::workpod::RunPodResync::new(db.clone())),
    ];
    sources.extend(agent_sources(db, cfg).await);
    #[cfg(feature = "autoresearch")]
    if cfg.autoresearch_enabled() {
        // The approvals: the upstream watermark poll re-drives changed rows through reconcile (so
        // the staleness + upstream-close edges fire), the `upstream_updated_at` backfill stamps
        // pre-migration-0007 rows (self-quiescing — zero GitHub calls once none are NULL), the
        // closed-upstream repair retires contaminated rows (self-quiescing per repo via
        // `closed_repaired_at`), the approval poll flips `awaiting-approval` rows on the approval
        // signal, and the review-comment poll reseeds the next run. All no-op without their config
        // (repos / `CONTROLLER_PACK_REPO` / `CONTROLLER_APPROVERS` / GitHub creds).
        let authz = crate::issues::github::Authz::from_env();
        let bot_user = std::env::var("CONTROLLER_BOT_USER").unwrap_or_default();
        let autoresearch: [Arc<dyn DiscoverySource>; 6] = [
            Arc::new(crate::issues::approvals::UpstreamPoll::new(db.clone())),
            Arc::new(crate::issues::approvals::BackfillPoll::new(db.clone())),
            Arc::new(crate::issues::approvals::ClosedRepairPoll::new(db.clone())),
            Arc::new(crate::issues::approvals::ApprovalPoll::new(
                db.clone(),
                cfg.clone(),
                authz.clone(),
            )),
            Arc::new(crate::issues::approvals::ReviewCommentPoll::new(
                db.clone(),
                authz,
                bot_user,
            )),
            // Out-of-band turn-deadline enforcement: non-blocking dispatch no longer awaits a turn, so a
            // hung pod is reaped here (and its issue re-driven) instead of wedging its row forever.
            Arc::new(crate::runs::workpod::TurnTimeoutPoll::new(
                db.clone(),
                cfg.clone(),
            )),
        ];
        sources.extend(autoresearch);
    }
    let discovery: Arc<dyn DiscoverySource> = Arc::new(MultiDiscovery::new(sources));

    let reenq_db = db.clone();
    let reenqueue_all: NonTerminalFn = Arc::new(move || {
        let db = reenq_db.clone();
        Box::pin(async move { crate::issues::store::non_terminal_keys(db.pool()).await })
    });

    Wiring {
        queue,
        reconcile,
        park,
        discovery,
        completions,
        launches: Some(launches),
        calls: Some(calls),
        #[cfg(feature = "autoresearch")]
        watchdog: Some(WatchdogWiring {
            db: db.clone(),
            cfg: cfg.clone(),
        }),
        reenqueue_all,
    }
}

/// What the watchdog sweep needs: the ledger, the provider/config pin resolution, and the queue a
/// relaunch enqueues into (the queue itself is the daemon's own handle).
#[cfg(feature = "autoresearch")]
pub struct WatchdogWiring {
    pub db: crate::client::Db,
    pub cfg: crate::config::ControllerCfg,
}

/// The sources the deploy profile's agent features add: the sweep of isolated gateways, only when
/// the profile isolates them. A profile that cannot be read keeps the sweep, which rereads it.
pub(crate) async fn agent_sources(
    db: &crate::client::Db,
    cfg: &crate::config::ControllerCfg,
) -> Vec<Arc<dyn DiscoverySource>> {
    let isolated = match cfg.profile().await {
        Ok(profile) => profile.is_some_and(|p| crucible::deploy::render::gateway::isolated(&p)),
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "reading the deploy profile failed; the gateway sweep runs and rereads it"
            );
            true
        }
    };
    match isolated {
        true => vec![Arc::new(crate::runs::workpod::GatewaySweep::new(
            db.clone(),
            cfg.clone(),
        ))],
        false => Vec::new(),
    }
}

/// Poll several sources in sequence on each timer tick (the upstream watermark, the approval gate,
/// the review-comment reseed). A source's error is logged and the rest still run — one flaky forge
/// call must not starve the others.
pub struct MultiDiscovery {
    sources: Vec<Arc<dyn DiscoverySource>>,
}

impl MultiDiscovery {
    fn new(sources: Vec<Arc<dyn DiscoverySource>>) -> Self {
        MultiDiscovery { sources }
    }
}

impl DiscoverySource for MultiDiscovery {
    fn poll(&self, queue: WorkQueue) -> BoxFuture<Result<()>> {
        let sources = self.sources.clone();
        Box::pin(async move {
            for src in &sources {
                if let Err(e) = src.poll(queue.clone()).await {
                    tracing::warn!(
                        error = format!("{e:#}"),
                        "daemon: a discovery source failed (continuing)"
                    );
                }
            }
            Ok(())
        })
    }
}

/// Several due sources as one: the earliest due time across them, and a pass over all of them. A
/// source's error is logged and the rest still run.
pub struct MultiDue {
    sources: Vec<Arc<dyn DueSource>>,
}

impl MultiDue {
    fn new(sources: Vec<Arc<dyn DueSource>>) -> Self {
        MultiDue { sources }
    }
}

impl DueSource for MultiDue {
    fn next_due(&self, held: Vec<String>) -> BoxFuture<Result<Option<jiff::Timestamp>>> {
        let sources = self.sources.clone();
        Box::pin(async move {
            let probes = futures_util::future::join_all(
                sources.iter().map(|src| src.next_due(held.clone())),
            )
            .await;
            let mut earliest: Option<jiff::Timestamp> = None;
            for probe in probes {
                match probe {
                    Ok(Some(due)) => earliest = Some(earliest.map_or(due, |e| e.min(due))),
                    Ok(None) => {}
                    Err(e) => tracing::warn!(
                        error = format!("{e:#}"),
                        "daemon: a due source probe failed (continuing)"
                    ),
                }
            }
            Ok(earliest)
        })
    }

    fn pass(&self, queue: WorkQueue, held: Vec<String>) -> BoxFuture<Result<Pass>> {
        let sources = self.sources.clone();
        Box::pin(async move {
            let mut total = Pass::default();
            for src in &sources {
                match src.pass(queue.clone(), held.clone()).await {
                    Ok(pass) => {
                        total.claimed += pass.claimed;
                        total.held.extend(pass.held);
                    }
                    Err(e) => tracing::warn!(
                        error = format!("{e:#}"),
                        "daemon: a due source pass failed (continuing)"
                    ),
                }
            }
            Ok(total)
        })
    }
}

/// A live source of the current discovery cadence (Lane O2): a runtime override can retune it
/// without a restart, so the loop re-reads it each tick rather than freezing the startup value.
pub type DiscoveryIntervalFn = Arc<dyn Fn() -> Duration + Send + Sync>;

/// Everything [`run`] needs beyond the queue/discovery/reconcile plumbing.
pub struct DaemonConfig {
    pub queue: QueueConfig,
    /// The initial discovery cadence (the first timer period).
    pub discovery_interval: Duration,
    /// A live source of the current discovery cadence, re-read each tick so a runtime override to
    /// `discovery_secs` takes effect without a restart. `None` keeps `discovery_interval` fixed.
    pub discovery_interval_fn: Option<DiscoveryIntervalFn>,
    /// The manual reconcile trigger (`POST /api/reconcile` fires it with `notify_one`). Each fire
    /// runs one discovery poll plus a full non-terminal re-enqueue and wakes the launch loop; the
    /// permit semantics coalesce clicks that land while a pass is running. `None` (tests without
    /// an API) never fires.
    pub reconcile_now: Option<Arc<tokio::sync::Notify>>,
    /// How often the launch loop re-reads the due times ([`launch_loop::PROBE_INTERVAL`] in
    /// production).
    pub launch_probe: Duration,
}

/// Project a watched `Pod` event into the issue key to reconcile, or `None` if it isn't a
/// completion (still running) or carries no [`ISSUE_KEY_ANNOTATION`]. Pure and unit-testable
/// without a cluster — the same discipline `crucible ps`'s `pod_to_row` uses.
///
/// The exact key rides an ANNOTATION, not the label: real keys (`owner/repo#42`) contain
/// characters that are illegal in label values, so the label carries only a lossy sanitized
/// hint for humans/selectors and can never round-trip. Annotation values are unrestricted.
fn pod_completion_key(pod: &Pod) -> Option<IssueKey> {
    let phase = pod.status.as_ref()?.phase.as_deref()?;
    if phase != "Succeeded" && phase != "Failed" {
        return None;
    }
    let key = pod
        .metadata
        .annotations
        .as_ref()?
        .get(ISSUE_KEY_ANNOTATION)?;
    Some(IssueKey(key.clone()))
}

/// One cluster's completion watch: an endless stream of that cluster's completed pods' issue keys.
pub type ClusterCompletions = Pin<Box<dyn futures_util::Stream<Item = IssueKey> + Send>>;

/// The cluster edge of the completion watch: which clusters to watch, and how to open one of them.
/// Production is [`KubeWatchSource`] (a namespaced kube pod watch per cluster); tests substitute
/// channel-backed streams so the supervisor runs for real without a cluster.
pub trait ClusterWatchSource: Send + Sync + 'static {
    /// The clusters that should currently be watched. Re-read on every rescan, so a spoke
    /// registered after boot is picked up without a restart.
    fn clusters(&self) -> Vec<String>;
    /// Open one cluster's watch. An `Err` leaves that cluster unwatched until the next rescan.
    fn open(&self, cluster: String) -> BoxFuture<Result<ClusterCompletions>>;
}

/// How often [`watch_completions`] re-reads the cluster set and retries the clusters it has no
/// live watch on.
pub const CLUSTER_RESCAN_INTERVAL: Duration = Duration::from_secs(60);

/// The production [`ClusterWatchSource`]: every cluster the controller dispatches to, each watched
/// in its own loop-pod namespace.
pub struct KubeWatchSource {
    clusters: Arc<crate::runs::clusters::ClusterClients>,
    hub_namespace: String,
}

impl KubeWatchSource {
    pub fn new(
        clusters: Arc<crate::runs::clusters::ClusterClients>,
        hub_namespace: String,
    ) -> Self {
        KubeWatchSource {
            clusters,
            hub_namespace,
        }
    }
}

impl ClusterWatchSource for KubeWatchSource {
    fn clusters(&self) -> Vec<String> {
        self.clusters.names()
    }

    fn open(&self, cluster: String) -> BoxFuture<Result<ClusterCompletions>> {
        let clusters = self.clusters.clone();
        let hub_namespace = self.hub_namespace.clone();
        Box::pin(async move {
            let client = clusters
                .client(&cluster)
                .await
                .with_context(|| format!("connecting to cluster `{cluster}` for the pod watch"))?;
            let namespace = clusters
                .pod_namespace(&cluster, &hub_namespace)
                .await
                .with_context(|| format!("resolving the loop namespace on cluster `{cluster}`"))?;
            Ok(pod_completion_watch(client, &namespace, &cluster))
        })
    }
}

const POD_WATCH_TIMEOUT_SECS: u32 = 25;

/// A namespaced pod watch over [`MANAGED_BY_SELECTOR`], mapped to completed pods' issue keys via
/// [`pod_completion_key`]. Endless: `default_backoff` reconnects internally; routine 410-Expired
/// relists log at debug and repeated identical errors warn only on transition.
fn pod_completion_watch(
    client: kube::Client,
    namespace: &str,
    cluster: &str,
) -> ClusterCompletions {
    use futures_util::StreamExt;
    use kube::Api;
    use kube::runtime::{WatchStreamExt, watcher};

    let api: Api<Pod> = Api::namespaced(client, namespace);
    let cfg = watcher::Config::default()
        .labels(MANAGED_BY_SELECTOR)
        .timeout(POD_WATCH_TIMEOUT_SECS);
    let cluster = cluster.to_string();
    let last_error: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    Box::pin(
        watcher(api, cfg)
            .default_backoff()
            .applied_objects()
            .filter_map(move |res| {
                let cluster = cluster.clone();
                let last_error = last_error.clone();
                async move {
                    match res {
                        Ok(pod) => {
                            let recovered =
                                last_error.lock().ok().and_then(|mut g| g.take()).is_some();
                            if recovered {
                                tracing::info!(%cluster, "daemon: pod watch recovered");
                            }
                            pod_completion_key(&pod)
                        }
                        Err(watcher::Error::WatchError(ref status)) if status.code == 410 => {
                            tracing::debug!(
                                %cluster,
                                error = format!("{status}"),
                                "daemon: pod watch resource version expired; relisting"
                            );
                            None
                        }
                        Err(e) => {
                            let msg = format!("{e:#}");
                            let changed = last_error
                                .lock()
                                .ok()
                                .map(|mut g| {
                                    if g.as_deref() == Some(msg.as_str()) {
                                        false
                                    } else {
                                        *g = Some(msg.clone());
                                        true
                                    }
                                })
                                .unwrap_or(true);
                            if changed {
                                tracing::warn!(
                                    %cluster,
                                    error = msg,
                                    "daemon: pod watch error (reconnecting)"
                                );
                            } else {
                                tracing::debug!(
                                    %cluster,
                                    error = msg,
                                    "daemon: pod watch error unchanged (reconnecting)"
                                );
                            }
                            None
                        }
                    }
                }
            }),
    )
}

/// The production [`CompletionStream`] the binary hands [`run`]: one pod watch per cluster the
/// controller dispatches to, merged, so a spoke turn's terminal edge re-drives its issue exactly
/// like a hub turn's.
pub fn kube_completion_stream(
    clusters: Arc<crate::runs::clusters::ClusterClients>,
    hub_namespace: &str,
) -> CompletionStream {
    watch_completions(
        Arc::new(KubeWatchSource::new(clusters, hub_namespace.to_string())),
        CLUSTER_RESCAN_INTERVAL,
    )
}

/// One cluster's completion stream tagged with the cluster it came from.
type TaggedCompletions = Pin<Box<dyn futures_util::Stream<Item = (String, ClusterEvent)> + Send>>;

/// What one watched cluster's tagged stream yields.
enum ClusterEvent {
    Completed(IssueKey),
    /// The cluster's watch stream finished; the supervisor reopens it on the next rescan.
    Ended,
}

/// Merge every cluster's completion watch into one [`CompletionStream`], rescanning on `rescan` so
/// a cluster that is unregistered-at-boot, unreachable, or whose watch ended is picked up (or
/// retried) without a restart. Per-cluster failures are isolated: opening one cluster's watch can
/// fail without disturbing the others.
pub fn watch_completions(
    source: Arc<dyn ClusterWatchSource>,
    rescan: Duration,
) -> CompletionStream {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(supervise_watches(source, rescan, tx));
    Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|key| (key, rx))
    }))
}

/// The supervisor behind [`watch_completions`]. Exits when the receiver is dropped.
async fn supervise_watches(
    source: Arc<dyn ClusterWatchSource>,
    rescan: Duration,
    tx: tokio::sync::mpsc::Sender<IssueKey>,
) {
    use futures_util::StreamExt;
    use std::collections::HashSet;

    let mut merged: futures_util::stream::SelectAll<TaggedCompletions> =
        futures_util::stream::SelectAll::new();
    let mut watched: HashSet<String> = HashSet::new();
    let mut failing: HashSet<String> = HashSet::new();
    let mut rescan_timer = interval(rescan.max(Duration::from_millis(1)));
    rescan_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = rescan_timer.tick() => {
                for cluster in source.clusters() {
                    if watched.contains(&cluster) {
                        continue;
                    }
                    match source.open(cluster.clone()).await {
                        Ok(stream) => {
                            if failing.remove(&cluster) {
                                tracing::info!(%cluster, "daemon: pod-completion watch recovered");
                            }
                            tracing::info!(%cluster, "daemon: watching pod completions");
                            watched.insert(cluster.clone());
                            merged.push(tag_cluster(cluster, stream));
                        }
                        Err(e) => {
                            if failing.insert(cluster.clone()) {
                                tracing::warn!(
                                    %cluster,
                                    error = format!("{e:#}"),
                                    "daemon: cannot open the pod-completion watch; retrying on the next rescan"
                                );
                            }
                        }
                    }
                }
            }
            Some((cluster, event)) = merged.next(), if !merged.is_empty() => {
                match event {
                    ClusterEvent::Completed(key) => {
                        if tx.send(key).await.is_err() {
                            return;
                        }
                    }
                    ClusterEvent::Ended => {
                        watched.remove(&cluster);
                        tracing::warn!(
                            %cluster,
                            "daemon: pod-completion watch ended; reopening on the next rescan"
                        );
                    }
                }
            }
            _ = tx.closed() => return,
        }
    }
}

/// Tag one cluster's keys with its name and append the [`ClusterEvent::Ended`] sentinel, so the
/// supervisor learns which cluster's watch it has to reopen.
fn tag_cluster(cluster: String, stream: ClusterCompletions) -> TaggedCompletions {
    use futures_util::StreamExt;
    let ended = cluster.clone();
    Box::pin(
        stream
            .map(move |key| (cluster.clone(), ClusterEvent::Completed(key)))
            .chain(futures_util::stream::once(async move {
                (ended, ClusterEvent::Ended)
            })),
    )
}

/// The resident daemon loop. Fetches `non_terminal_keys` from `db` for the startup re-enqueue,
/// then `select!`s the discovery timer against the pod watch until `shutdown` fires, driving the
/// queue's worker loop alongside them. Every source only ever calls `queue.enqueue`.
///
/// `sync` is `None` in production; tests pass a [`TestSyncMarker`] to await real drain instead of
/// sleeping. `shutdown` lets tests (and, eventually, a signal handler) request a graceful stop —
/// dropping sources, draining the queue, and returning once the worker has joined.
pub async fn run(
    non_terminal_keys: Vec<String>,
    cfg: DaemonConfig,
    wiring: Wiring,
    shutdown: Arc<tokio::sync::Notify>,
    sync: Option<Arc<TestSyncMarker>>,
) -> Result<()> {
    run_led(non_terminal_keys, cfg, wiring, shutdown, sync, None).await
}

/// [`run`] under leadership (ADR-0049 §1): the daemon holds the advisory-lock fence and the
/// lease through `leadership`, and losing either is an immediate step-down — the loop returns
/// an error, the process exits, and the kubelet restart rejoins as a standby.
pub async fn run_led(
    non_terminal_keys: Vec<String>,
    cfg: DaemonConfig,
    wiring: Wiring,
    shutdown: Arc<tokio::sync::Notify>,
    sync: Option<Arc<TestSyncMarker>>,
    leadership: Option<crate::daemon::leader::Leadership>,
) -> Result<()> {
    let Wiring {
        queue,
        reconcile,
        park,
        discovery,
        completions,
        launches,
        calls,
        #[cfg(feature = "autoresearch")]
        watchdog,
        reenqueue_all,
    } = wiring;

    queue.reenqueue_startup(non_terminal_keys);

    // A pod completion wakes the launch loop once its reconcile has freed the slot.
    let launch_wake = Arc::new(tokio::sync::Notify::new());
    let completed: Arc<std::sync::Mutex<std::collections::HashSet<String>>> = Arc::default();
    let reconcile: ReconcileFn = {
        let completed = completed.clone();
        let wake = launch_wake.clone();
        Arc::new(move |key: IssueKey| {
            let completed = completed.clone();
            let wake = wake.clone();
            let reconciled = reconcile(key.clone());
            Box::pin(async move {
                let result = reconciled.await;
                if completed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key.0)
                {
                    wake.notify_one();
                }
                result
            })
        })
    };

    let worker_queue = queue.clone();
    let worker = tokio::spawn(async move {
        worker_queue.run(reconcile, park, cfg.queue, sync).await;
    });

    let mut sources = tokio::task::JoinSet::new();
    let completion_queue = queue.clone();
    sources.spawn(async move {
        use futures_util::StreamExt;
        let mut completions = completions;
        while let Some(key) = completions.next().await {
            completed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.0.clone());
            completion_queue.enqueue(key);
        }
    });
    if let Some(launches) = launches {
        let hold = match cfg.discovery_interval_fn.clone() {
            Some(f) => f,
            None => {
                let fixed = cfg.discovery_interval;
                Arc::new(move || fixed)
            }
        };
        sources.spawn(launch_loop::run(
            launches,
            queue.clone(),
            launch_loop::LaunchLoopCfg {
                probe: cfg.launch_probe,
                hold,
            },
            launch_wake.clone(),
        ));
    }
    #[cfg(feature = "autoresearch")]
    if let Some(watchdog) = watchdog {
        let watchdog_queue = queue.clone();
        sources.spawn(async move {
            crate::playbooks::watchdog::sweep::run(watchdog.db, watchdog.cfg, watchdog_queue).await;
        });
    }
    if let Some(calls) = calls {
        let hold = match cfg.discovery_interval_fn.clone() {
            Some(f) => f,
            None => {
                let fixed = cfg.discovery_interval;
                Arc::new(move || fixed)
            }
        };
        sources.spawn(launch_loop::run(
            calls,
            queue.clone(),
            launch_loop::LaunchLoopCfg {
                probe: cfg.launch_probe,
                hold,
            },
            Arc::new(tokio::sync::Notify::new()),
        ));
    }

    let mut discovery_period = cfg.discovery_interval;
    let discovery_interval_fn = cfg.discovery_interval_fn.clone();
    let mut discovery_timer = interval(discovery_period);
    discovery_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Stagger the first tick so a fleet of daemons (or several sources within one) don't all
    // fire together and hammer the same endpoints at once.
    discovery_timer.reset_after(stagger_offset(discovery_period));

    // One pinned, eagerly-enabled shutdown future for the whole loop. A fresh `notified()` per
    // select iteration loses any `notify_waiters` that fires while an arm body runs (a discovery
    // poll can occupy most of the tick on a slow machine) — the daemon would then wait forever.
    let shutdown_signal = shutdown.notified();
    tokio::pin!(shutdown_signal);
    shutdown_signal.as_mut().enable();

    // Leadership loss is a select source like any other; `pending()` when the daemon runs
    // unelected (tests, `--once`, local dev without a cluster).
    let mut leadership = leadership;
    let stepped_down = async {
        match leadership.as_mut() {
            Some(l) => l.lost().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(stepped_down);

    loop {
        tokio::select! {
            reason = stepped_down.as_mut() => {
                shutdown.notify_waiters();
                sources.shutdown().await;
                queue.shut_down();
                let _ = worker.await;
                anyhow::bail!("stepping down: {reason}");
            }
            _ = discovery_timer.tick() => {
                discovery.poll(queue.clone()).await.context("discovery poll")?;
                // Re-read the effective cadence: a runtime override to `discovery_secs` retunes the
                // timer live (rebuilt only when the period actually changed, so a stable config is
                // a cheap comparison).
                if let Some(f) = &discovery_interval_fn {
                    let want = f();
                    if want != discovery_period && !want.is_zero() {
                        discovery_period = want;
                        discovery_timer = interval(discovery_period);
                        discovery_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
                        discovery_timer.reset_after(discovery_period);
                    }
                }
            }
            // The manual pass: a discovery poll (what a tick does) plus a full non-terminal
            // re-enqueue (what startup does), so stuck rows re-drive without waiting out the
            // cadence, and a launch-loop probe. Best-effort — a button press must never take the
            // daemon down. A fresh `notified()` each iteration is safe here (unlike shutdown's
            // `notify_waiters`): `notify_one` stores a permit, so a fire mid-arm is consumed next
            // iteration, and several fires while a pass runs coalesce into one.
            _ = manual_trigger(cfg.reconcile_now.as_ref()) => {
                tracing::info!("daemon: manual reconcile triggered");
                launch_wake.notify_one();
                if let Err(e) = discovery.poll(queue.clone()).await {
                    tracing::warn!(error = format!("{e:#}"), "daemon: manual reconcile discovery poll failed");
                }
                match (reenqueue_all)().await {
                    Ok(keys) => queue.reenqueue_startup(keys),
                    Err(e) => tracing::warn!(error = format!("{e:#}"), "daemon: manual reconcile re-enqueue failed"),
                }
                // The manual pass just did a tick's work — push the next scheduled one a full
                // period out instead of letting it double-fire right behind us.
                discovery_timer.reset();
            }
            _ = shutdown_signal.as_mut() => break,
        }
    }

    // Stop the sources, signal the queue to drain, and join the worker.
    sources.shutdown().await;
    queue.shut_down();
    worker.await.context("joining the queue worker")?;
    Ok(())
}

/// Await the manual reconcile trigger, or never when no API is wired (`None` keeps the select arm
/// permanently pending instead of needing an `if` guard).
async fn manual_trigger(trigger: Option<&Arc<tokio::sync::Notify>>) {
    match trigger {
        Some(n) => n.notified().await,
        None => std::future::pending().await,
    }
}

/// A small deterministic stagger (a quarter of the interval, floored at 1s) rather than a fixed
/// constant — scales down for fast test intervals and up for the real multi-minute cadence.
fn stagger_offset(interval: Duration) -> Duration {
    (interval / 4).max(Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::PodStatus;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn pod(phase: Option<&str>, key: Option<&str>) -> Pod {
        let mut labels = BTreeMap::new();
        let mut annotations = BTreeMap::new();
        if let Some(k) = key {
            // The launch path stamps both: exact key as annotation, lossy hint as label.
            annotations.insert(ISSUE_KEY_ANNOTATION.to_string(), k.to_string());
            labels.insert(
                ISSUE_KEY_LABEL.to_string(),
                crate::runs::engine::issue_key_label_value(k),
            );
        }
        Pod {
            metadata: ObjectMeta {
                labels: Some(labels),
                annotations: Some(annotations),
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: phase.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn completion_key_fires_on_succeeded_or_failed_with_the_exact_annotation() {
        assert_eq!(
            pod_completion_key(&pod(Some("Succeeded"), Some("owner/repo#1"))),
            Some(IssueKey("owner/repo#1".into())),
            "the annotation round-trips the real key, slashes and hash intact"
        );
        assert_eq!(
            pod_completion_key(&pod(Some("Failed"), Some("owner/repo#2"))),
            Some(IssueKey("owner/repo#2".into()))
        );
    }

    #[test]
    fn completion_key_ignores_a_label_only_pod() {
        // Label values are lossy (`owner-repo-1`) and must never be mistaken for a key.
        let mut p = pod(Some("Succeeded"), None);
        p.metadata
            .labels
            .get_or_insert_with(BTreeMap::new)
            .insert(ISSUE_KEY_LABEL.to_string(), "owner-repo-1".to_string());
        assert_eq!(pod_completion_key(&p), None);
    }

    #[test]
    fn completion_key_is_none_while_running_or_pending() {
        assert_eq!(
            pod_completion_key(&pod(Some("Running"), Some("owner/repo#1"))),
            None
        );
        assert_eq!(
            pod_completion_key(&pod(Some("Pending"), Some("owner/repo#1"))),
            None
        );
        assert_eq!(pod_completion_key(&pod(None, Some("owner/repo#1"))), None);
    }

    #[test]
    fn completion_key_is_none_without_the_label() {
        assert_eq!(pod_completion_key(&pod(Some("Succeeded"), None)), None);
    }

    #[test]
    fn stagger_offset_scales_with_interval_and_floors_at_one_second() {
        assert_eq!(
            stagger_offset(Duration::from_secs(300)),
            Duration::from_secs(75)
        );
        assert_eq!(
            stagger_offset(Duration::from_millis(40)),
            Duration::from_secs(1)
        );
    }

    /// A [`ClusterWatchSource`] backed by real channels — the same seam the daemon harness uses for
    /// the kube watch. Each cluster gets a scripted list of openings, replayed in order: `Some(rx)`
    /// hands out a live stream, `None` fails the open. An exhausted list keeps failing.
    struct TestWatchSource {
        clusters: Mutex<Vec<String>>,
        openings: Mutex<
            std::collections::HashMap<
                String,
                std::collections::VecDeque<Option<tokio::sync::mpsc::Receiver<IssueKey>>>,
            >,
        >,
        opened: Arc<Mutex<Vec<String>>>,
    }

    impl TestWatchSource {
        fn new(clusters: &[&str]) -> Self {
            TestWatchSource {
                clusters: Mutex::new(clusters.iter().map(|c| c.to_string()).collect()),
                openings: Mutex::new(std::collections::HashMap::new()),
                opened: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// Script one opening for `cluster`: a live stream whose sender is returned.
        fn script_stream(&self, cluster: &str) -> tokio::sync::mpsc::Sender<IssueKey> {
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            self.openings
                .lock()
                .expect("lock")
                .entry(cluster.to_string())
                .or_default()
                .push_back(Some(rx));
            tx
        }

        /// Script one opening for `cluster` that fails.
        fn script_failure(&self, cluster: &str) {
            self.openings
                .lock()
                .expect("lock")
                .entry(cluster.to_string())
                .or_default()
                .push_back(None);
        }
    }

    impl ClusterWatchSource for TestWatchSource {
        fn clusters(&self) -> Vec<String> {
            self.clusters.lock().expect("lock").clone()
        }

        fn open(&self, cluster: String) -> BoxFuture<Result<ClusterCompletions>> {
            self.opened.lock().expect("lock").push(cluster.clone());
            let next = self
                .openings
                .lock()
                .expect("lock")
                .get_mut(&cluster)
                .and_then(|q| q.pop_front())
                .flatten();
            Box::pin(async move {
                let rx = next.ok_or_else(|| {
                    anyhow::anyhow!("cluster `{cluster}` is unreachable in this test")
                })?;
                let stream: ClusterCompletions =
                    Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|key| (key, rx))
                    }));
                Ok(stream)
            })
        }
    }

    /// The rescan cadence every supervisor test runs at: short enough that a retry lands inside the
    /// test's timeout, long enough that a pass never depends on a single tick's timing.
    const TEST_RESCAN: Duration = Duration::from_millis(20);

    /// The next key off the merged stream, with a bound so a regression fails instead of hanging.
    async fn next_key(stream: &mut CompletionStream) -> IssueKey {
        use futures_util::StreamExt;
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("a completion arrived")
            .expect("the merged stream is still open")
    }

    #[tokio::test]
    async fn every_cluster_s_completions_reach_the_merged_stream() {
        let source = Arc::new(TestWatchSource::new(&["hub", "wharf"]));
        let hub = source.script_stream("hub");
        let wharf = source.script_stream("wharf");
        let mut merged = watch_completions(source.clone(), TEST_RESCAN);

        wharf
            .send(IssueKey("owner/repo#1".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#1");
        hub.send(IssueKey("owner/repo#2".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#2");
    }

    #[tokio::test]
    async fn an_unreachable_cluster_leaves_the_others_watched_and_is_retried() {
        let source = Arc::new(TestWatchSource::new(&["hub", "wharf"]));
        let hub = source.script_stream("hub");
        source.script_failure("wharf");
        let wharf = source.script_stream("wharf");
        let mut merged = watch_completions(source.clone(), TEST_RESCAN);

        // The hub's watch is live even though the spoke's first open failed.
        hub.send(IssueKey("owner/repo#1".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#1");

        // The retry on a later rescan picks the spoke up without a restart.
        wharf
            .send(IssueKey("owner/repo#2".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#2");
        assert!(
            source
                .opened
                .lock()
                .expect("lock")
                .iter()
                .filter(|c| *c == "wharf")
                .count()
                >= 2,
            "the failed spoke was reopened"
        );
    }

    #[tokio::test]
    async fn a_watch_that_ends_is_reopened_on_the_next_rescan() {
        let source = Arc::new(TestWatchSource::new(&["wharf"]));
        let first = source.script_stream("wharf");
        let second = source.script_stream("wharf");
        let mut merged = watch_completions(source.clone(), TEST_RESCAN);

        first
            .send(IssueKey("owner/repo#1".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#1");
        // Ending the first watch must not end the merged stream.
        drop(first);

        second
            .send(IssueKey("owner/repo#2".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#2");
    }

    #[tokio::test]
    async fn a_cluster_registered_after_boot_is_watched_on_the_next_rescan() {
        let source = Arc::new(TestWatchSource::new(&["hub"]));
        let hub = source.script_stream("hub");
        let wharf = source.script_stream("wharf");
        let mut merged = watch_completions(source.clone(), TEST_RESCAN);

        hub.send(IssueKey("owner/repo#1".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#1");

        source.clusters.lock().expect("lock").push("wharf".into());
        wharf
            .send(IssueKey("owner/repo#2".into()))
            .await
            .expect("send");
        assert_eq!(next_key(&mut merged).await.0, "owner/repo#2");
    }

    #[tokio::test]
    async fn dropping_the_merged_stream_stops_the_supervisor() {
        // Nothing is scripted, so every rescan retries the open and the count keeps growing until
        // the supervisor stops.
        let source = Arc::new(TestWatchSource::new(&["hub"]));
        let merged = watch_completions(source.clone(), TEST_RESCAN);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            source.opened.lock().expect("lock").len() > 1,
            "the failing open is retried while the stream lives"
        );
        drop(merged);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let opens = source.opened.lock().expect("lock").len();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            source.opened.lock().expect("lock").len(),
            opens,
            "the supervisor exited with its receiver"
        );
    }

    /// The daemon shell without a live cluster: swap the kube pod watch for a channel-backed
    /// discovery source, drive one full cycle, then request shutdown and assert the worker
    /// joined (the leak-detecting finish pattern) — everything except the actual kube watch
    /// wiring, which compiles but needs a cluster to exercise.
    struct CountingDiscovery {
        polls: Arc<AtomicU32>,
        key: IssueKey,
    }

    impl DiscoverySource for CountingDiscovery {
        fn poll(&self, queue: WorkQueue) -> BoxFuture<Result<()>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            queue.enqueue(self.key.clone());
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn discovery_timer_enqueues_and_the_worker_reconciles_it() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cl = seen.clone();
        let reconcile: ReconcileFn = Arc::new(move |key: IssueKey| {
            let seen = seen_cl.clone();
            Box::pin(async move {
                seen.lock().expect("lock").push(key.0);
                Ok(())
            })
        });
        let park: ParkFn = Arc::new(|_key, _reason| {});
        let discovery = Arc::new(CountingDiscovery {
            polls: Arc::new(AtomicU32::new(0)),
            key: IssueKey("owner/repo#9".into()),
        });
        let sync = Arc::new(TestSyncMarker::new());

        // No pod watch in this test — drive the reconcile side directly through the queue
        // instead of `run` (which requires a live/reachable kube API for the watch stream; the
        // watch wiring itself is exercised by compile + `pod_completion_key`'s unit tests above).
        let queue = WorkQueue::new();
        let worker_queue = queue.clone();
        let sync_cl = sync.clone();
        let worker = tokio::spawn(async move {
            worker_queue
                .run(reconcile, park, QueueConfig::default(), Some(sync_cl))
                .await;
        });

        discovery.poll(queue.clone()).await.expect("poll");
        sync.wait_for_count(1).await;
        queue.shut_down();
        worker.await.expect("worker joined");

        assert_eq!(*seen.lock().expect("lock"), vec!["owner/repo#9"]);
        assert_eq!(discovery.polls.load(Ordering::SeqCst), 1);
    }

    /// A full `run` with intervals parked in the far future, a pending completions stream, and a
    /// recording reconcile — only the manual trigger can drive work.
    struct ManualRig {
        seen: Arc<Mutex<Vec<String>>>,
        polls: Arc<AtomicU32>,
        sync: Arc<TestSyncMarker>,
        shutdown: Arc<tokio::sync::Notify>,
        handle: tokio::task::JoinHandle<Result<()>>,
    }

    /// `notify` is passed in (not minted here) so a test can fire it BEFORE the loop starts
    /// listening — the deterministic way to prove stacked fires coalesce into one permit.
    fn manual_rig(
        reenqueue_keys: Vec<String>,
        notify: Arc<tokio::sync::Notify>,
        launches: Option<Arc<dyn DueSource>>,
    ) -> ManualRig {
        rig_with(
            reenqueue_keys,
            notify,
            launches,
            Box::pin(futures_util::stream::pending()),
        )
    }

    fn rig_with(
        reenqueue_keys: Vec<String>,
        notify: Arc<tokio::sync::Notify>,
        launches: Option<Arc<dyn DueSource>>,
        completions: CompletionStream,
    ) -> ManualRig {
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cl = seen.clone();
        let reconcile: ReconcileFn = Arc::new(move |key: IssueKey| {
            let seen = seen_cl.clone();
            Box::pin(async move {
                seen.lock().expect("lock").push(key.0);
                Ok(())
            })
        });
        let park: ParkFn = Arc::new(|_key, _reason| {});
        let polls = Arc::new(AtomicU32::new(0));
        let discovery = Arc::new(CountingDiscovery {
            polls: polls.clone(),
            key: IssueKey("owner/repo#1".into()),
        });
        let wiring = Wiring {
            queue: WorkQueue::new(),
            reconcile,
            park,
            discovery,
            completions,
            launches,
            calls: None,
            #[cfg(feature = "autoresearch")]
            watchdog: None,
            reenqueue_all: Arc::new(move || {
                let keys = reenqueue_keys.clone();
                Box::pin(async move { Ok(keys) })
            }),
        };
        // An hour-scale cadence (first tick ~15min out after the stagger): the scheduled timers
        // can never fire inside the test — every observed pass came from the trigger.
        let cfg = DaemonConfig {
            queue: QueueConfig::default(),
            discovery_interval: Duration::from_secs(3600),
            discovery_interval_fn: None,
            reconcile_now: Some(notify),
            launch_probe: Duration::from_millis(5),
        };
        let sync = Arc::new(TestSyncMarker::new());
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let handle = tokio::spawn(run(
            Vec::new(),
            cfg,
            wiring,
            shutdown.clone(),
            Some(sync.clone()),
        ));
        ManualRig {
            seen,
            polls,
            sync,
            shutdown,
            handle,
        }
    }

    /// A due source with one launch: due until its first pass fires it, then idle. Counts probes.
    struct OneLaunch {
        key: IssueKey,
        fired: std::sync::atomic::AtomicBool,
        probes: Arc<AtomicU32>,
    }

    impl OneLaunch {
        fn new(key: &str) -> (Arc<Self>, Arc<AtomicU32>) {
            let probes = Arc::new(AtomicU32::new(0));
            let source = Arc::new(OneLaunch {
                key: IssueKey(key.into()),
                fired: std::sync::atomic::AtomicBool::new(false),
                probes: probes.clone(),
            });
            (source, probes)
        }
    }

    impl DueSource for OneLaunch {
        fn next_due(&self, _held: Vec<String>) -> BoxFuture<Result<Option<jiff::Timestamp>>> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let due = (!self.fired.load(Ordering::SeqCst))
                .then(|| jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1));
            Box::pin(async move { Ok(due) })
        }

        fn pass(&self, queue: WorkQueue, _held: Vec<String>) -> BoxFuture<Result<queue::Pass>> {
            let claimed = if self.fired.swap(true, Ordering::SeqCst) {
                0
            } else {
                queue.enqueue_urgent(self.key.clone());
                1
            };
            Box::pin(async move {
                Ok(queue::Pass {
                    claimed,
                    held: Vec::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn a_due_launch_reconciles_without_waiting_for_discovery() {
        let (source, _) = OneLaunch::new("playbook:p:1");
        let rig = manual_rig(
            Vec::new(),
            Arc::new(tokio::sync::Notify::new()),
            Some(source),
        );
        rig.sync.wait_for_count(1).await;
        rig.shutdown.notify_waiters();
        rig.handle.await.expect("join").expect("run");

        assert_eq!(*rig.seen.lock().expect("lock"), vec!["playbook:p:1"]);
        assert_eq!(rig.polls.load(Ordering::SeqCst), 0, "no discovery pass ran");
    }

    #[tokio::test]
    async fn a_completion_reaches_the_worker_from_its_own_task() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IssueKey>();
        let completions: CompletionStream =
            Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|key| (key, rx))
            }));
        let rig = rig_with(
            Vec::new(),
            Arc::new(tokio::sync::Notify::new()),
            None,
            completions,
        );
        tx.send(IssueKey("owner/repo#7".into())).expect("send");
        rig.sync.wait_for_count(1).await;
        rig.shutdown.notify_waiters();
        rig.handle.await.expect("join").expect("run");

        assert_eq!(*rig.seen.lock().expect("lock"), vec!["owner/repo#7"]);
    }

    #[tokio::test]
    async fn the_launch_loop_stops_with_the_daemon() {
        let (source, probes) = OneLaunch::new("playbook:p:1");
        let rig = manual_rig(
            Vec::new(),
            Arc::new(tokio::sync::Notify::new()),
            Some(source),
        );
        rig.sync.wait_for_count(1).await;
        rig.shutdown.notify_waiters();
        rig.handle.await.expect("join").expect("run");

        let stopped_at = probes.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            probes.load(Ordering::SeqCst),
            stopped_at,
            "no probe after run returned"
        );
    }

    #[tokio::test]
    async fn manual_trigger_runs_a_discovery_poll_plus_a_full_reenqueue() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let rig = manual_rig(
            vec!["owner/repo#2".into(), "owner/repo#3".into()],
            notify.clone(),
            None,
        );
        notify.notify_one();
        rig.sync.wait_for_count(3).await;
        rig.shutdown.notify_waiters();
        rig.handle.await.expect("join").expect("run");

        let mut seen = rig.seen.lock().expect("lock").clone();
        seen.sort();
        assert_eq!(seen, vec!["owner/repo#1", "owner/repo#2", "owner/repo#3"]);
        assert_eq!(rig.polls.load(Ordering::SeqCst), 1, "exactly one pass");
    }

    #[tokio::test]
    async fn manual_trigger_coalesces_stacked_fires_and_refires_cleanly() {
        // Three clicks before the loop is even listening: `notify_one` stores at most one permit,
        // so they collapse into a single pass.
        let notify = Arc::new(tokio::sync::Notify::new());
        notify.notify_one();
        notify.notify_one();
        notify.notify_one();
        let rig = manual_rig(Vec::new(), notify.clone(), None);
        rig.sync.wait_for_count(1).await;
        assert_eq!(
            rig.polls.load(Ordering::SeqCst),
            1,
            "stacked fires coalesce"
        );

        // A later click still works — the permit was consumed, not the trigger.
        notify.notify_one();
        rig.sync.wait_for_count(2).await;
        assert_eq!(rig.polls.load(Ordering::SeqCst), 2);

        rig.shutdown.notify_waiters();
        rig.handle.await.expect("join").expect("run");
    }
}
