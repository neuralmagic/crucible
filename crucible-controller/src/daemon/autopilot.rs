//! `crucible-controller autopilot --once`: the reconcile core run to quiescence by hand (the
//! dev/test/break-glass mode). It enqueues every non-terminal row and drains it — here, since the
//! real queue + sources live in the resident daemon, "enqueue + drain" is just: read
//! `non_terminal_keys`, reconcile each once, sequentially, exit. The daemon being the ledger's only writer makes the
//! serial pass trivially safe.
//!
//! A per-key reconcile error is logged and the drain continues (one issue's failure must not strand
//! the rest); the resident daemon turns that same failure into a backoff-requeue then a
//! park. `--once` has no queue to requeue into, so it just reports what failed.

use crate::client::Db;
use crate::config::ControllerCfg;
use crate::issues::reconcile::reconcile;
use anyhow::{Context, Result};

/// Open the ledger from `cfg` and run one drain pass. The entry point `crucible-controller autopilot --once`
/// calls (via a `block_on` in the binary).
pub async fn run_once(cfg: &ControllerCfg) -> Result<()> {
    cfg.validate_grounded()
        .context("validating the grounded-rank executor configuration")?;
    cfg.validate_scope()
        .context("validating the scope executor configuration")?;
    let db = cfg.open_db().await.context("opening ledger")?;
    run_once_with(&db, cfg).await?;
    Ok(())
}

/// One drain pass over an already-open ledger (the seam tests drive). Returns the number of keys
/// reconciled; per-key errors are counted and logged, not propagated, so the pass is best-effort.
pub async fn run_once_with(db: &Db, cfg: &ControllerCfg) -> Result<usize> {
    let keys = crate::issues::store::non_terminal_keys(db.pool())
        .await
        .context("collecting non-terminal keys")?;
    let mut failures = 0usize;
    for key in &keys {
        if let Err(e) = reconcile(db, cfg, key).await {
            failures += 1;
            tracing::warn!(target: "autopilot_once", %key, error = format!("{e:#}"), "reconcile failed");
        }
    }
    if failures > 0 {
        tracing::warn!(target: "autopilot_once", drained = keys.len(), failures, "drain finished with failures");
    }
    Ok(keys.len())
}

#[cfg(test)]
// The crate-wide `ENV_LOCK` (an async mutex) is held across the async drain on purpose — see the
// note in `reconcile::tests`.
mod tests {}
