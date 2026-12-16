//! The reconcile function: the pure, at-most-one-transition step the queue drives per issue key.
//! It reads the row's current status + the world, performs a single status flip in lockstep with
//! one event-log line, and returns — it never loops, sleeps, or enqueues (that's the queue's
//! job). Overlapping work can't double-act because every flip is a compare-and-set claim
//! (`from` → `to`): claim first, act only if won.
//!
//! The four caps are enforced at the decision points, not around them: a scope turn
//! checks the daily ceiling + scopes/day before it spends; a launch checks the concurrent-pod cap.
//! Crossing a cap declines new spend and records a `capped` ledger row — it parks nothing (parking
//! is for a run that can't proceed, not for a budget that's full).
//!
//! The engine actions themselves (`scope --propose`, the draft-PR approval, the pod launch) are
//! subprocesses to the `crucible` binary ([`crate::issues::engine`]) run under `spawn_blocking`, because
//! this library is a *dependency* of that binary and can't call back into it as a library.

#[cfg(test)]
// The crate-wide `ENV_LOCK` (an async mutex) is held across the async reconcile so the
// `CRUCIBLE_BIN` subprocess override stays stable for the whole call.
mod tests;

use crate::client::Db;
use crate::config::ControllerCfg;
use crate::model::Status;
use anyhow::Result;

/// One reconcile step for `key`: dispatch on the row's current status and perform at most one
/// transition. An untracked key is a no-op (a stale queue hint — an event is a hint to
/// look, never a payload to trust).
///
/// Deliberately NOT span-instrumented. A tick is a poll, not a unit of work: every enqueue (the
/// discovery timer, the pod watch, the comment poll, a startup re-enqueue) drives one, and the
/// overwhelming majority decide there is nothing to do. A span here made each of those an
/// exported ROOT trace — an idle daemon shipping identical 0-second `reconcile` traces forever,
/// which is what buries real traces in Tempo's search. The spans live on the ACTIONS instead
/// (`spawn_turn_pod`, [`crate::runs::workpod::dispatch_run`], the adopt entries, [`complete_run`]), so a
/// trace exists exactly when the controller moved something. Events in here carry `issue_key`
/// themselves, so the logs keep their context without the span.
pub(crate) async fn reconcile(db: &Db, cfg: &ControllerCfg, key: &str) -> Result<()> {
    let start = std::time::Instant::now();
    let res = reconcile_step(db, cfg, key).await;
    if let Some(m) = db.metrics() {
        let outcome = if res.is_ok() { "ok" } else { "error" };
        m.observe_reconcile(outcome, start.elapsed().as_secs_f64());
    }
    res
}

/// One reconcile step's actual work (timed + span-wrapped by [`reconcile`]).
async fn reconcile_step(db: &Db, cfg: &ControllerCfg, key: &str) -> Result<()> {
    let Some(issue) = crate::issues::store::get_issue(db.pool(), key).await? else {
        return Ok(());
    };
    // The run-completion edge, whatever the status: a run pod outlives a park of its issue, and its
    // ingest, loss, or overrun must still close the run.
    match crate::runs::completion::ingest_completion(db, cfg, key).await {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) if e.is::<crate::runs::blob_store::objects::StorageUnavailable>() => return Err(e),
        Err(e) => {
            tracing::warn!(issue_key = %key, error = format!("{e:#}"), "ingest: completion check failed")
        }
    }
    match issue.status {
        // A playbook launch has no scope turn ahead of it: the pack is registered and pinned, and
        // the validated POST that wrote its launch row is the authorization.
        Status::New if matches!(issue.kind, crate::issues::model::InputKind::Playbook { .. }) => {
            crate::runs::launch::launch(db, cfg, &issue).await
        }
        Status::Running => Ok(()),
        // `pr-open` waits on a human merge, `done` is terminal — record only, no action.
        Status::PrOpen | Status::Done => Ok(()),
        _ => {
            tracing::debug!(issue_key = %key, status = %issue.status.as_str(), "autoresearch off, leaving the row");
            Ok(())
        }
    }
}
