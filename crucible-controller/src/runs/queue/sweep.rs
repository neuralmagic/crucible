//! The discovery-tick sweep that counts running runs' time queued from Kueue's Workloads and
//! renews the gateway certificates of runs whose time queued outgrew them.

use crate::runs::queue::count;
use crate::runs::workpod::{PodDispatcher, WorkPodState};
use anyhow::{Context, Result};
use crucible_kueue::queue::Wait;
use jiff::Timestamp;
use std::collections::BTreeMap;

/// Count every running run's time queued from the Workloads in the deploy profile's Kueue
/// namespaces. A namespace that cannot be read skips the whole count, so no run's wait there is
/// passed over.
pub(crate) async fn sweep(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    targets: &[(String, String)],
) -> Result<()> {
    let mut waits: BTreeMap<String, Vec<Wait>> = BTreeMap::new();
    for (cluster, namespace) in targets {
        if !dispatcher.reaches(cluster) {
            continue;
        }
        for (pod, found) in dispatcher
            .kueue_run_waits(cluster, namespace)
            .await
            .with_context(|| format!("reading run workloads' waits in {cluster}/{namespace}"))?
        {
            waits.entry(pod).or_default().extend(found);
        }
    }
    let now = Timestamp::now();
    let running =
        crate::runs::work_pods::work_pods_in_states(db.pool(), &[WorkPodState::Running]).await?;
    for pod in running {
        let found = waits.get(&pod.pod_name).map_or(&[][..], Vec::as_slice);
        count(db.pool(), &pod.pod_name, found, now).await?;
    }
    Ok(())
}

/// The discovery-tick source that keeps running runs' time queued counted.
pub(crate) struct QueueSweep {
    db: crate::client::Db,
    cfg: crate::config::ControllerCfg,
}

impl QueueSweep {
    pub(crate) fn new(db: crate::client::Db, cfg: crate::config::ControllerCfg) -> Self {
        Self { db, cfg }
    }
}

impl crate::daemon::queue::DiscoverySource for QueueSweep {
    fn poll(
        &self,
        _queue: crate::daemon::queue::WorkQueue,
    ) -> crate::daemon::queue::BoxFuture<Result<()>> {
        let db = self.db.clone();
        let cfg = self.cfg.clone();
        Box::pin(async move {
            let Some(profile) = cfg.profile().await? else {
                return Ok(());
            };
            let targets = crate::runs::workpod::environments::kueue_targets(&profile);
            if let Err(e) = sweep(&db, cfg.runtime.dispatcher.as_ref(), &targets).await {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "counting runs' time queued failed"
                );
            }
            if let Some(vault) = cfg.runtime.vault.as_deref()
                && let Err(e) = crate::runs::workpod::gateway::renew(
                    &db,
                    &cfg,
                    cfg.runtime.dispatcher.as_ref(),
                    vault,
                    jiff::Timestamp::now(),
                )
                .await
            {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "renewing runs' gateway certificates failed"
                );
            }
            Ok(())
        })
    }
}
