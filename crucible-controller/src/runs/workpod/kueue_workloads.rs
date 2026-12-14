//! Teardown and orphan sweep for workloads explicitly bound to a controller run.

use crate::runs::workpod::PodDispatcher;
use crate::runs::workpod::environments::KueueEnvironments;
use crate::runs::workpod::run_resources::{RunResource, RunResourceSweep};
use anyhow::Result;
use async_trait::async_trait;
use crucible::deploy::DeployProfile;
use std::collections::BTreeSet;

#[derive(Default)]
pub struct KueueWorkloads;

#[async_trait]
impl RunResource for KueueWorkloads {
    fn name(&self) -> &'static str {
        "run-bound kueue workloads"
    }

    fn targets(&self, profile: &DeployProfile) -> Vec<(String, String)> {
        KueueEnvironments.targets(profile)
    }

    async fn list_run_keys(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
    ) -> Result<BTreeSet<String>> {
        dispatcher.kueue_workload_run_keys(cluster, namespace).await
    }

    async fn delete_for_run(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
        run_key: &str,
    ) -> Result<()> {
        dispatcher
            .delete_run_kueue_workloads(cluster, namespace, run_key)
            .await
    }
}

pub(crate) type KueueWorkloadSweep = RunResourceSweep<KueueWorkloads>;
