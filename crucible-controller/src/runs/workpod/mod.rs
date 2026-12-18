//! The WorkPod dispatch primitive: the controller dispatches a **controller-owned run pod** per
//! launch, NON-BLOCKING: it creates the pod and returns, so the serial queue worker never parks on
//! a run. Collection is out-of-band: the shared pod-completion watch re-drives the launch on the
//! pod's terminal edge, the completion edge ingests its session, and the sweep GCs the pod.
//!
//! The run pod is rendered in-process through the linked `crucible` library
//! (`deploy::render_yaml`), so the engine's renderer stays the single source of truth for its shape.
//!
//! [`markers`] holds the marker/timeout constants, [`core`] the pod vocabulary and stamping,
//! [`scrape`] the log scraping, [`dispatcher`] the [`PodDispatcher`] trait boundary, [`run`] the run
//! pod's render and dispatch, [`kube_dispatcher`] the [`KubePodDispatcher`], [`sweep`] the failed
//! pod GC, and [`gateway`] an isolated run's gateway pod.

pub(crate) mod agent_servers;
pub mod buildit;
mod core;
pub(crate) mod dispatcher;
pub mod environments;
pub mod gateway;
mod git_sidecar;
mod jira_sidecar;
pub(crate) mod kube_dispatcher;
pub(crate) mod kueue_workloads;
mod markers;
pub mod registries;
pub(crate) mod retry;
mod run;
pub(crate) mod run_resources;
mod scrape;
mod sweep;
#[cfg(test)]
mod tests;
pub(crate) mod trace;

/// The cluster this issue's next pod dispatches onto, in precedence order: the target its launch
/// pinned, else the cluster its GPU-measured contract routes to, else the controller's configured
/// default. Resolved at each dispatch site rather than carried on the spec, so repointing the
/// default moves everything that never asked for a specific cluster.
pub(crate) async fn issue_dispatch_cluster(
    db: &crate::client::Db,
    cfg: &crate::config::ControllerCfg,
    issue_key: &str,
) -> anyhow::Result<String> {
    let routing = crate::issues::store::dispatch_target(db.pool(), issue_key).await?;
    if let Some(target) = routing.target {
        return Ok(target);
    }
    if let Some(contract) = routing.contract
        && let Some(cluster) = cfg.contract_clusters()?.get(&contract)
    {
        return Ok(cluster.clone());
    }
    Ok(cfg.dispatch_cluster.clone())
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

pub(crate) use core::*;
pub(crate) use markers::*;
pub(crate) use run::run_inputs;
pub(crate) use scrape::*;
pub(crate) use sweep::*;

pub(crate) use buildit::BuilditSweep;
pub(crate) use core::RUN_KIND;
pub use core::WorkPodState;
pub use dispatcher::{PodDispatcher, TerminalState, TurnPhase};
pub(crate) use environments::EnvironmentSweep;
pub(crate) use gateway::GatewaySweep;
pub use kube_dispatcher::KubePodDispatcher;
pub(crate) use kueue_workloads::KueueWorkloadSweep;
pub use run::{
    LaunchSecrets, RunAdmission, RunDisposition, RunDocs, RunRenderOpts, collect_run_pod,
    render_run_docs, run_pod_name, stamp_run_pod,
};
pub(crate) use run::{RUN_POD_TERMINATION_GRACE_SECS, dispatch_run, teardown_run_resources};
pub use sweep::reconcile_on_startup;
