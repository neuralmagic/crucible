//! Shared teardown and orphan-sweep engine for run-scoped Kubernetes resources that live outside
//! the run pod's namespace and cannot carry a cross-namespace `ownerReference`.
//!
//! Each resource implements [`RunResource`] to declare its `(cluster, namespace)` targets, label
//! mapping, live-run listing, and per-run deletion. [`teardown`] runs on cancel and collection,
//! and [`RunResourceSweep`] reaps orphans on the daemon's discovery tick.

use crate::runs::workpod::{PodDispatcher, WorkPodState};
use anyhow::{Context, Result};
use async_trait::async_trait;
use crucible::deploy::DeployProfile;
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

/// A kind of run-scoped cluster resource that needs teardown on run end and periodic orphan sweep.
#[async_trait]
pub trait RunResource: Send + Sync + 'static {
    fn name(&self) -> &'static str;

    fn targets(&self, profile: &DeployProfile) -> Vec<(String, String)>;

    fn running_key(&self, pod_name: &str) -> String {
        pod_name.to_string()
    }

    async fn list_run_keys(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
    ) -> Result<BTreeSet<String>>;

    async fn delete_for_run(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        namespace: &str,
        run_key: &str,
    ) -> Result<()>;
}

#[derive(Debug, thiserror::Error)]
enum TeardownError {
    #[error("deleting {resource} for run {run} failed: {failures}")]
    Targets {
        resource: &'static str,
        run: String,
        failures: String,
    },
}

pub async fn teardown(
    resource: &dyn RunResource,
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    profile: &DeployProfile,
    run_pod: &str,
) -> Result<()> {
    let run_key = resource.running_key(run_pod);
    let mut failures = Vec::new();
    for (target_cluster, namespace) in resource.targets(profile) {
        if target_cluster != cluster {
            continue;
        }
        if let Err(error) = resource
            .delete_for_run(dispatcher, cluster, &namespace, &run_key)
            .await
            .with_context(|| {
                format!(
                    "deleting {} of {run_pod} in {cluster}/{namespace}",
                    resource.name()
                )
            })
        {
            failures.push(format!("{error:#}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(TeardownError::Targets {
            resource: resource.name(),
            run: run_pod.into(),
            failures: failures.join("; "),
        }
        .into())
    }
}

/// A [`crate::daemon::queue::DiscoverySource`] that reaps orphaned [`RunResource`] instances
/// whose run pod is no longer in [`WorkPodState::Running`].
pub(crate) struct RunResourceSweep<R: RunResource> {
    resource: Arc<R>,
    db: crate::client::Db,
    cfg: crate::config::ControllerCfg,
    failing: Arc<Mutex<HashSet<String>>>,
}

impl<R: RunResource + Default> RunResourceSweep<R> {
    pub(crate) fn new(db: crate::client::Db, cfg: crate::config::ControllerCfg) -> Self {
        Self {
            resource: Arc::new(R::default()),
            db,
            cfg,
            failing: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

impl<R: RunResource> crate::daemon::queue::DiscoverySource for RunResourceSweep<R> {
    fn poll(
        &self,
        _queue: crate::daemon::queue::WorkQueue,
    ) -> crate::daemon::queue::BoxFuture<Result<()>> {
        let resource = self.resource.clone();
        let db = self.db.clone();
        let cfg = self.cfg.clone();
        let failing = self.failing.clone();
        Box::pin(async move {
            sweep_tracked(
                resource.as_ref(),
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
pub(crate) async fn sweep_orphans(
    resource: &dyn RunResource,
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
) {
    sweep_tracked(resource, db, dispatcher, cfg, None).await;
}

async fn sweep_tracked(
    resource: &dyn RunResource,
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
    failing: Option<&Mutex<HashSet<String>>>,
) {
    let kind = resource.name();
    let profile = match cfg.profile().await {
        Ok(Some(profile)) => profile,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                resource = kind,
                error = format!("{e:#}"),
                "run resource sweep: reading the deploy profile failed"
            );
            return;
        }
    };
    let targets = resource.targets(&profile);
    if targets.is_empty() {
        return;
    }
    let running_keys: BTreeSet<String> = match crate::runs::work_pods::work_pods_in_states(
        db.pool(),
        &[WorkPodState::Running],
    )
    .await
    {
        Ok(rows) => rows
            .into_iter()
            .map(|r| resource.running_key(&r.pod_name))
            .collect(),
        Err(e) => {
            tracing::warn!(
                resource = kind,
                error = format!("{e:#}"),
                "run resource sweep: reading running run pods failed"
            );
            return;
        }
    };
    for (cluster, namespace) in targets {
        if !dispatcher.reaches(&cluster) {
            continue;
        }
        let target_key = format!("{cluster}/{namespace}");
        let active_keys = match resource
            .list_run_keys(dispatcher, &cluster, &namespace)
            .await
        {
            Ok(keys) => {
                let recovered = failing
                    .and_then(|m| m.lock().ok())
                    .map(|mut s| s.remove(&target_key))
                    .unwrap_or(false);
                if recovered {
                    tracing::info!(
                        resource = kind,
                        cluster,
                        namespace,
                        "run resource sweep: target recovered"
                    );
                }
                keys
            }
            Err(e) => {
                let first = failing
                    .and_then(|m| m.lock().ok())
                    .map(|mut s| s.insert(target_key))
                    .unwrap_or(true);
                if first {
                    tracing::warn!(
                        resource = kind,
                        cluster,
                        namespace,
                        error = format!("{e:#}"),
                        "run resource sweep: listing active resources failed"
                    );
                } else {
                    tracing::debug!(
                        resource = kind,
                        cluster,
                        namespace,
                        error = format!("{e:#}"),
                        "run resource sweep: listing active resources still failing"
                    );
                }
                continue;
            }
        };
        for run_key in active_keys.difference(&running_keys) {
            match resource
                .delete_for_run(dispatcher, &cluster, &namespace, run_key)
                .await
            {
                Ok(()) => tracing::info!(
                    resource = kind,
                    cluster,
                    namespace,
                    run_pod = run_key,
                    "run resource sweep: removed resources left by an ended run"
                ),
                Err(e) => tracing::warn!(
                    resource = kind,
                    cluster,
                    namespace,
                    run_pod = run_key,
                    error = format!("{e:#}"),
                    "run resource sweep: deleting resources failed"
                ),
            }
        }
    }
}
