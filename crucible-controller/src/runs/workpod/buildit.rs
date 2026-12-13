//! Teardown and orphan sweep for active `buildit mcp` Jobs across namespaces.
//!
//! `buildit mcp` runs inside each run pod and submits `batch/v1` Jobs to `[buildit] namespace`,
//! which cannot carry a cross-namespace `ownerReference` to the run pod. Each Job carries
//! `crucible.dev/run-pod`; run cancel/collection deletes active Jobs for that run, and
//! [`BuilditSweep`] reaps any left behind by a killed pod or missed teardown.

use crate::runs::workpod::PodDispatcher;
use crate::runs::workpod::run_resources::{self, RunResource, RunResourceSweep};
use anyhow::Result;
use async_trait::async_trait;
use crucible::deploy::DeployProfile;
use crucible_contract::buildit::{
    LABEL_MANAGED_BY, LABEL_RUN_POD, MANAGED_BY, jobs_selector, run_pod_label,
};
use std::collections::BTreeSet;

/// Active `buildit` Jobs owned by a run pod in `[buildit] namespace`.
#[derive(Default)]
pub struct BuilditJobs;

#[async_trait]
impl RunResource for BuilditJobs {
    fn name(&self) -> &'static str {
        "active buildit Jobs"
    }

    fn targets(&self, profile: &DeployProfile) -> Vec<(String, String)> {
        let Some(buildit) = &profile.buildit else {
            return Vec::new();
        };
        buildit
            .clusters
            .iter()
            .map(|c| (c.clone(), buildit.namespace.to_string()))
            .collect()
    }

    fn running_key(&self, pod_name: &str) -> String {
        run_pod_label(pod_name)
    }

    async fn list_run_keys(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
    ) -> Result<BTreeSet<String>> {
        dispatcher
            .active_job_label_values(cluster, namespace, &jobs_selector(), LABEL_RUN_POD)
            .await
    }

    async fn delete_for_run(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
        run_key: &str,
    ) -> Result<()> {
        let selector = format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_RUN_POD}={run_key}");
        dispatcher.delete_jobs(cluster, namespace, &selector).await
    }
}

/// A [`crate::daemon::queue::DiscoverySource`] that reaps active `buildit` Jobs whose run pod is
/// no longer running.
pub(crate) type BuilditSweep = RunResourceSweep<BuilditJobs>;

pub async fn teardown(
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    profile: &DeployProfile,
    run_pod: &str,
) -> Result<()> {
    run_resources::teardown(&BuilditJobs, dispatcher, cluster, profile, run_pod).await
}

#[cfg(test)]
pub(crate) async fn sweep_orphan_buildit_jobs(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
) {
    run_resources::sweep_orphans(&BuilditJobs, db, dispatcher, cfg).await;
}
