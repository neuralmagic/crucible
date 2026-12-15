//! Teardown and orphan sweep for `crucible-kueue` `LLMWorkloadEnvironment`s across namespaces.
//!
//! Run pods create `LLMWorkloadEnvironment` objects in `[kueue] workload_namespaces`, which cannot
//! carry a cross-namespace `ownerReference` to the run pod. Each run environment carries
//! `crucible.dev/managed-by=crucible-kueue`, `crucible.dev/owner-kind=run`, and
//! `crucible.dev/run-id=<pod>`. Run cancel and collection delete environments for that run
//! immediately, and [`EnvironmentSweep`] reaps any left behind by a killed pod or missed teardown.

use crate::runs::workpod::PodDispatcher;
use crate::runs::workpod::run_resources::{self, RunResource, RunResourceSweep};
use anyhow::Result;
use async_trait::async_trait;
use crucible::deploy::DeployProfile;
use std::collections::BTreeSet;

pub const LABEL_MANAGED_BY: &str = "crucible.dev/managed-by";
pub const MANAGED_BY: &str = "crucible-kueue";
pub const LABEL_OWNER_KIND: &str = "crucible.dev/owner-kind";
pub const OWNER_RUN: &str = "run";
pub const LABEL_RUN_ID: &str = "crucible.dev/run-id";

pub fn run_environments_selector(run_pod: &str) -> String {
    format!(
        "{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_OWNER_KIND}={OWNER_RUN},{LABEL_RUN_ID}={run_pod}"
    )
}

pub fn environments_selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_OWNER_KIND}={OWNER_RUN}")
}

/// Every `(cluster, namespace)` the deploy profile's Kueue workloads run in.
pub(crate) fn kueue_targets(profile: &DeployProfile) -> Vec<(String, String)> {
    let Some(kueue) = &profile.kueue else {
        return Vec::new();
    };
    kueue
        .clusters
        .iter()
        .flat_map(|c| {
            kueue
                .workload_namespaces
                .iter()
                .map(move |ns| (c.clone(), ns.to_string()))
        })
        .collect()
}

/// `LLMWorkloadEnvironment` objects owned by a run pod in `[kueue] workload_namespaces`.
#[derive(Default)]
pub struct KueueEnvironments;

#[async_trait]
impl RunResource for KueueEnvironments {
    fn name(&self) -> &'static str {
        "kueue environments"
    }

    fn targets(&self, profile: &DeployProfile) -> Vec<(String, String)> {
        kueue_targets(profile)
    }

    async fn list_run_keys(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
    ) -> Result<BTreeSet<String>> {
        dispatcher
            .kueue_environment_label_values(
                cluster,
                namespace,
                &environments_selector(),
                LABEL_RUN_ID,
            )
            .await
    }

    async fn delete_for_run(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
        run_key: &str,
    ) -> Result<()> {
        let selector = run_environments_selector(run_key);
        dispatcher
            .delete_kueue_environments(cluster, namespace, &selector)
            .await
    }
}

/// A [`crate::daemon::queue::DiscoverySource`] that reaps `LLMWorkloadEnvironment`s whose run pod
/// is no longer running.
pub(crate) type EnvironmentSweep = RunResourceSweep<KueueEnvironments>;

pub async fn teardown(
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    profile: &DeployProfile,
    run_pod: &str,
) -> Result<()> {
    run_resources::teardown(&KueueEnvironments, dispatcher, cluster, profile, run_pod).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::workpod::TerminalState;
    use k8s_openapi::api::core::v1::Pod;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Default)]
    struct RecordingDispatcher {
        deleted: Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait]
    impl PodDispatcher for RecordingDispatcher {
        async fn create(&self, _cluster: &str, _namespace: &str, pod: Pod) -> Result<Pod> {
            Ok(pod)
        }
        async fn delete(&self, _cluster: &str, _namespace: &str, _name: &str) -> Result<()> {
            Ok(())
        }
        async fn await_terminal(
            &self,
            _cluster: &str,
            _namespace: &str,
            _name: &str,
            _timeout: Duration,
        ) -> Result<TerminalState> {
            unimplemented!()
        }
        async fn logs(&self, _cluster: &str, _namespace: &str, _name: &str) -> Result<String> {
            Ok(String::new())
        }
        async fn delete_kueue_environments(
            &self,
            cluster: &str,
            namespace: &str,
            selector: &str,
        ) -> Result<()> {
            self.deleted.lock().unwrap().push((
                cluster.to_string(),
                namespace.to_string(),
                selector.to_string(),
            ));
            Ok(())
        }
    }

    fn profile_with_kueue() -> DeployProfile {
        let toml = r#"
[cluster]
loop_namespace = "crucible-system"
rig_namespace = "rig"
service_account = "crucible-loop"
supervisor_image = "registry.example.com/openshell-supervisor:latest"

[image]
loop = "registry.example.com/crucible-loop:latest"
pull_secret = "quay-pull"

[kueue]
clusters = ["pirate"]
workload_namespaces = ["ns-a", "ns-b"]
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.toml");
        std::fs::write(&path, toml).unwrap();
        DeployProfile::load(&path).unwrap()
    }

    #[tokio::test]
    async fn teardown_deletes_run_environments_in_every_workload_namespace_on_served_cluster() {
        let dispatcher = RecordingDispatcher::default();
        let profile = profile_with_kueue();

        teardown(&dispatcher, "pirate", &profile, "crucible-run-abc")
            .await
            .unwrap();
        let expected_selector = run_environments_selector("crucible-run-abc");
        assert_eq!(
            *dispatcher.deleted.lock().unwrap(),
            vec![
                ("pirate".into(), "ns-a".into(), expected_selector.clone()),
                ("pirate".into(), "ns-b".into(), expected_selector),
            ]
        );
    }

    #[tokio::test]
    async fn teardown_skips_clusters_without_kueue() {
        let dispatcher = RecordingDispatcher::default();
        let profile = profile_with_kueue();

        teardown(&dispatcher, "pirate2", &profile, "crucible-run-abc")
            .await
            .unwrap();
        assert!(dispatcher.deleted.lock().unwrap().is_empty());
    }
}
