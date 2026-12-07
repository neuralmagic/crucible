//! Teardown and orphan sweep for active `buildit mcp` Jobs across namespaces.
//!
//! `buildit mcp` runs inside each run pod and submits `batch/v1` Jobs to `[buildit] namespace`,
//! which cannot carry a cross-namespace `ownerReference` to the run pod. Each Job carries
//! `crucible.dev/run-pod`; run cancel/collection deletes active Jobs for that run, and
//! [`BuilditSweep`] reaps any left behind by a killed pod or missed teardown.

use crate::runs::workpod::{PodDispatcher, WorkPodState};
use anyhow::{Context, Result};
use crucible::deploy::DeployProfile;
use crucible_contract::buildit::{
    LABEL_MANAGED_BY, LABEL_RUN_POD, MANAGED_BY, jobs_selector, run_jobs_selector, run_pod_label,
};

pub async fn teardown(
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    profile: &DeployProfile,
    run_pod: &str,
) -> Result<()> {
    let Some(buildit) = &profile.buildit else {
        return Ok(());
    };
    if !buildit.clusters.iter().any(|c| c == cluster) {
        return Ok(());
    }
    let selector = run_jobs_selector(run_pod);
    dispatcher
        .delete_jobs(cluster, buildit.namespace.as_str(), &selector)
        .await
        .with_context(|| format!("deleting active buildit Jobs of {run_pod}"))
}

/// A [`crate::daemon::queue::DiscoverySource`] that runs [`sweep_orphan_buildit_jobs`] on the
/// daemon's discovery tick, reaping active `buildit` Jobs whose run pod is no longer running.
pub(crate) struct BuilditSweep {
    db: crate::client::Db,
    cfg: crate::config::ControllerCfg,
    failing: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl BuilditSweep {
    pub(crate) fn new(db: crate::client::Db, cfg: crate::config::ControllerCfg) -> Self {
        Self {
            db,
            cfg,
            failing: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        }
    }
}

impl crate::daemon::queue::DiscoverySource for BuilditSweep {
    fn poll(
        &self,
        _queue: crate::daemon::queue::WorkQueue,
    ) -> crate::daemon::queue::BoxFuture<Result<()>> {
        let db = self.db.clone();
        let cfg = self.cfg.clone();
        let failing = self.failing.clone();
        Box::pin(async move {
            sweep_orphan_buildit_jobs_tracked(
                &db,
                cfg.runtime.dispatcher.as_ref(),
                &cfg,
                Some(&failing),
            )
            .await;
            Ok(())
        })
    }
}

#[cfg(test)]
pub(crate) async fn sweep_orphan_buildit_jobs(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
) {
    sweep_orphan_buildit_jobs_tracked(db, dispatcher, cfg, None).await;
}

async fn sweep_orphan_buildit_jobs_tracked(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
    failing: Option<&std::sync::Mutex<std::collections::HashSet<String>>>,
) {
    let profile = match cfg.profile().await {
        Ok(Some(profile)) => profile,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "buildit sweep: reading the deploy profile failed"
            );
            return;
        }
    };
    let Some(buildit) = &profile.buildit else {
        return;
    };
    let running_labels: std::collections::BTreeSet<String> =
        match crate::runs::work_pods::work_pods_in_states(db.pool(), &[WorkPodState::Running]).await
        {
            Ok(rows) => rows
                .into_iter()
                .map(|r| run_pod_label(&r.pod_name))
                .collect(),
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "buildit sweep: reading running run pods failed"
                );
                return;
            }
        };
    let ns = buildit.namespace.as_str();
    let selector = jobs_selector();
    for cluster in &buildit.clusters {
        if !dispatcher.reaches(cluster) {
            continue;
        }
        let runs = match dispatcher
            .active_job_label_values(cluster, ns, &selector, LABEL_RUN_POD)
            .await
        {
            Ok(runs) => {
                let recovered = failing
                    .and_then(|m| m.lock().ok())
                    .map(|mut s| s.remove(cluster))
                    .unwrap_or(false);
                if recovered {
                    tracing::info!(cluster, "buildit sweep: cluster recovered");
                }
                runs
            }
            Err(e) => {
                let first = failing
                    .and_then(|m| m.lock().ok())
                    .map(|mut s| s.insert(cluster.clone()))
                    .unwrap_or(true);
                if first {
                    tracing::warn!(
                        cluster,
                        error = format!("{e:#}"),
                        "buildit sweep: listing active Jobs failed"
                    );
                } else {
                    tracing::debug!(
                        cluster,
                        error = format!("{e:#}"),
                        "buildit sweep: listing active Jobs still failing"
                    );
                }
                continue;
            }
        };
        for run_pod in runs.difference(&running_labels) {
            let run_selector = format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_RUN_POD}={run_pod}");
            match dispatcher.delete_jobs(cluster, ns, &run_selector).await {
                Ok(()) => tracing::info!(
                    cluster,
                    run_pod,
                    "buildit sweep: removed active Jobs left by an ended run"
                ),
                Err(e) => tracing::warn!(
                    cluster,
                    run_pod,
                    error = format!("{e:#}"),
                    "buildit sweep: deleting active Jobs failed"
                ),
            }
        }
    }
}
