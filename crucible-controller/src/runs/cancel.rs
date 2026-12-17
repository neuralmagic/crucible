//! Cancelling a launch's runs: each `running` run on a pod has its engine log kept, is stopped so
//! its engine can settle and upload, and has its pod and gateway deleted on the cluster it ran on.
//! A playbook run stays `running` until its pod is gone; the reconcile that sees it folds the
//! settled session into the ledger and marks the run `cancelled`, so it is a finished parent for a
//! rerun. A local run's engine is interrupted, and its supervisor folds whatever session it wrote.
//! Every open call the launch's runs dispatched is cancelled with them.

use anyhow::Result;
use std::time::Duration;

use crate::client::Db;
use crate::config::ControllerCfg;
use crate::runs::workpod::{
    PodDispatcher, RUN_POD_TERMINATION_GRACE_SECS, TurnPhase, WorkPodState,
};

/// How long a cancelled playbook run may take to settle: its pod's termination grace, then room
/// for the kubelet to remove the pod.
const SETTLE_WAIT: Duration =
    Duration::from_secs(RUN_POD_TERMINATION_GRACE_SECS.unsigned_abs() + 60);

/// Cancel `key`'s running pod runs for `actor`. Returns how many it cancelled; a run whose cluster
/// did not answer the delete stays `running`, for a later cancel or the resync.
pub async fn cancel_runs(
    db: &Db,
    cfg: &ControllerCfg,
    key: &str,
    actor: Option<&str>,
) -> Result<usize> {
    let dispatcher = cfg.runtime.dispatcher.clone();
    let runs: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT run_id, pod FROM runs WHERE issue = $1 AND status = 'running' ORDER BY seq",
    )
    .bind(key)
    .fetch_all(db.pool())
    .await?;
    let note = format!("cancelled by {}", actor.unwrap_or("an operator"));
    match crate::calls::api::cancel_for_launch(db, cfg, key).await {
        Ok(0) => {}
        Ok(calls) => {
            tracing::info!(issue_key = %key, calls, "cancel: cancelled the launch's open calls")
        }
        Err(e) => {
            tracing::warn!(issue_key = %key, error = %format!("{e:#}"), "cancel: cancelling the launch's calls failed")
        }
    }
    let profile = crate::runs::completion::collection_profile(cfg).await;
    let playbook = crate::launches::store::get_playbook_launch(db.pool(), key)
        .await?
        .is_some();
    let mut cancelled = 0;
    for (run_id, pod) in runs {
        let Some(pod) = pod else {
            if crate::runs::local_run::interrupt(cfg.scratch_root(), &run_id) {
                tracing::info!(issue_key = %key, run_id = %run_id, "cancel: interrupted the local run");
                cancelled += 1;
            } else {
                tracing::warn!(issue_key = %key, run_id = %run_id, "cancel: a run with no pod and no local engine is not stopped here");
            }
            continue;
        };
        let row = crate::runs::work_pods::get_work_pod(db.pool(), &pod).await?;
        let cluster = row
            .as_ref()
            .map(|r| r.cluster.clone())
            .unwrap_or_else(|| crate::runs::clusters::HUB_CLUSTER.to_string());
        let Some(ns) =
            crate::runs::workpod::row_namespace(dispatcher.as_ref(), &cluster, &cfg.pod_namespace)
                .await
        else {
            continue;
        };
        crate::runs::completion::keep_engine_log(
            db,
            dispatcher.as_ref(),
            &cluster,
            &ns,
            &pod,
            &run_id,
        )
        .await;
        if !crate::runs::workpod::delete_for_sweep(dispatcher.as_ref(), &cluster, &ns, &pod).await {
            continue;
        }
        if playbook && row.is_some() {
            crate::runs::work_pods::set_work_pod_state(
                db.pool(),
                &pod,
                WorkPodState::Running,
                Some(&note),
                None,
            )
            .await?;
            tracing::info!(issue_key = %key, run_id = %run_id, pod_name = %pod, cluster = %cluster, "cancel: deleted the run's pod; the run settles once it is gone");
            cancelled += 1;
            continue;
        }
        close_cancelled(
            db,
            dispatcher.as_ref(),
            profile.as_deref(),
            &CancelledRun {
                run_id: &run_id,
                pod: &pod,
                cluster: &cluster,
                namespace: &ns,
                note: &note,
                ledgered: row.is_some(),
            },
        )
        .await?;
        tracing::info!(issue_key = %key, run_id = %run_id, pod_name = %pod, cluster = %cluster, "cancel: deleted the run's pod");
        cancelled += 1;
    }
    Ok(cancelled)
}

/// Settle the run of `key` that [`cancel_runs`] stopped, if there is one: fold the session its
/// engine uploaded into the ledger and mark it `cancelled`. Returns whether it is still settling. A
/// pod that goes away, or outlasts [`SETTLE_WAIT`], without a terminal session is cancelled
/// without one.
pub(crate) async fn settle_cancelled(db: &Db, cfg: &ControllerCfg, key: &str) -> Result<bool> {
    let Some(run) = crate::runs::store::running_run_for_issue(db.pool(), key).await? else {
        return Ok(false);
    };
    let Some(pod) = run.pod.as_deref() else {
        return Ok(false);
    };
    let Some(row) = crate::runs::work_pods::get_work_pod(db.pool(), pod).await? else {
        return Ok(false);
    };
    let Some(note) = row.cancellation() else {
        return Ok(false);
    };
    let dispatcher = cfg.runtime.dispatcher.clone();
    let Some(ns) =
        crate::runs::workpod::row_namespace(dispatcher.as_ref(), &row.cluster, &cfg.pod_namespace)
            .await
    else {
        return Ok(true);
    };
    let ended = pod_ended(dispatcher.as_ref(), &row.cluster, &ns, &row.pod_name).await
        || crate::runs::workpod::failed_pod_should_sweep(
            Some(&row.updated_at),
            &crate::clock::now_rfc3339(),
            SETTLE_WAIT,
        );
    let session = crate::runs::blob_store::get_run_session(db.blobs(), &run.run_id)
        .await?
        .filter(|session| crate::runs::ingest::validate_terminal_session(session).is_ok());
    match session {
        Some(session) => {
            if let Err(e) = crate::runs::completion::ingest_run(
                db,
                key,
                run.scope,
                &run.run_id,
                Some(&row.pod_name),
                &session,
            )
            .await
            {
                tracing::warn!(issue_key = %key, run_id = %run.run_id, error = format!("{e:#}"), "cancel: adopting the run's settled session failed");
            }
        }
        None if !ended => return Ok(true),
        None => {
            tracing::warn!(issue_key = %key, run_id = %run.run_id, "cancel: the run's pod ended without a settled session")
        }
    }
    let profile = crate::runs::completion::collection_profile(cfg).await;
    close_cancelled(
        db,
        dispatcher.as_ref(),
        profile.as_deref(),
        &CancelledRun {
            run_id: &run.run_id,
            pod: &row.pod_name,
            cluster: &row.cluster,
            namespace: &ns,
            note,
            ledgered: true,
        },
    )
    .await?;
    tracing::info!(issue_key = %key, run_id = %run.run_id, pod_name = %row.pod_name, "cancel: the run settled");
    Ok(false)
}

async fn pod_ended(dispatcher: &dyn PodDispatcher, cluster: &str, ns: &str, pod: &str) -> bool {
    match dispatcher
        .await_terminal(cluster, ns, pod, Duration::ZERO)
        .await
    {
        Ok(state) => state.phase != TurnPhase::TimedOut,
        Err(e) => matches!(
            crate::runs::workpod::retry::classify_chain(&e),
            Some(crate::runs::workpod::retry::KubeFailure::Gone)
        ),
    }
}

struct CancelledRun<'a> {
    run_id: &'a str,
    pod: &'a str,
    cluster: &'a str,
    namespace: &'a str,
    note: &'a str,
    ledgered: bool,
}

async fn close_cancelled(
    db: &Db,
    dispatcher: &dyn PodDispatcher,
    profile: Option<&crucible::deploy::DeployProfile>,
    run: &CancelledRun<'_>,
) -> Result<()> {
    crate::runs::workpod::teardown_run_resources(
        dispatcher,
        run.cluster,
        profile,
        run.pod,
        Some(run.namespace),
    )
    .await;
    if run.ledgered {
        crate::runs::work_pods::set_work_pod_state(
            db.pool(),
            run.pod,
            WorkPodState::Collected,
            Some(run.note),
            None,
        )
        .await?;
    }
    crate::runs::store::set_run_status(db.pool(), run.run_id, "cancelled").await?;
    crate::runs::pod_token::revoke(
        db.pool(),
        &crate::runs::pod_token::Subject::Run(run.run_id.to_string()),
    )
    .await
}
