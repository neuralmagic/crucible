//! Decision requests (RFC-0002 C-HUMAN-DECISION, C-DECISION-EVIDENCE). A run opens and polls its
//! requests under `/api/runs/{run}/decisions` with its pod token; a person allowed `run:approve`
//! lists, reads, and answers them on the human API.

pub(crate) mod api;
pub(crate) mod store;

use crate::event_log::Event;

/// One live event per transition, keyed by the launch so a launch's page refreshes with it.
pub(crate) async fn publish(db: &crate::Db, d: &store::Decision, to: &str) {
    let key = d.launch_key.as_deref().unwrap_or(&d.run_id);
    if let Err(e) = db
        .events()
        .append(&Event::now(key, "decision", to, Some(&d.task), Some(&d.id)))
        .await
    {
        tracing::warn!(id = %d.id, error = format!("{e:#}"), "recording the decision event failed");
    }
}

/// A run reached a terminal state: its open requests are withdrawn and its pod tokens revoked.
pub(crate) async fn run_ended(db: &crate::Db, run_id: &str) {
    match store::withdraw_run(db.pool(), run_id).await {
        Ok(withdrawn) => {
            for d in &withdrawn {
                publish(db, d, "withdrawn").await;
            }
        }
        Err(e) => {
            tracing::warn!(%run_id, error = format!("{e:#}"), "withdrawing the run's decision requests failed")
        }
    }
    if let Err(e) = crate::runs::pod_token::revoke(db.pool(), run_id).await {
        tracing::warn!(%run_id, error = format!("{e:#}"), "revoking the run's pod tokens failed");
    }
}
