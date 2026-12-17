//! Stopping a call's target run and settling the call as cancelled, for one call or for every
//! open call of a launch.

use crate::calls::{Backends, CallCtx, CallError, CallRecord, Outcome};

pub(crate) async fn reread(ctx: &CallCtx, record: CallRecord) -> anyhow::Result<CallRecord> {
    Ok(
        crate::calls::store::get(ctx.db.pool(), &record.parent_run, &record.id.0)
            .await?
            .unwrap_or(record),
    )
}

pub(crate) async fn stop_target(
    backends: &Backends,
    ctx: &CallCtx,
    record: &CallRecord,
) -> anyhow::Result<()> {
    if record.handle.is_none() {
        return Ok(());
    }
    let stopped = match backends.get(record.kind) {
        Ok(backend) => backend.cancel(ctx, record).await,
        Err(e) => Err(e),
    };
    match stopped {
        Ok(()) => Ok(()),
        Err(CallError::Internal(e)) => {
            tracing::warn!(call = %record.id, error = %format!("{e:#}"), "stopping a call's target run failed; the refresh loop asks again");
            crate::calls::store::owe_cancel(ctx.db.pool(), &record.id, true).await
        }
        Err(e) => {
            tracing::warn!(call = %record.id, error = %e.note(), "a call's target run cannot be stopped");
            Ok(())
        }
    }
}

pub(crate) async fn cancel_one(
    backends: &Backends,
    ctx: &CallCtx,
    record: CallRecord,
    note: &str,
) -> anyhow::Result<CallRecord> {
    if record.status.ended() {
        return Ok(record);
    }
    stop_target(backends, ctx, &record).await?;
    crate::calls::store::settle(
        ctx.db.pool(),
        &record.id,
        &Outcome::cancelled(note),
        &record.progress,
    )
    .await?;
    reread(ctx, record).await
}

pub(crate) async fn cancel_for_launch(
    db: &crate::client::Db,
    cfg: &crate::config::ControllerCfg,
    key: &str,
) -> anyhow::Result<usize> {
    let backends = Backends::following(cfg);
    let ctx = CallCtx::following(db.clone(), cfg)?;
    let open = crate::calls::store::open_for_launch(db.pool(), key).await?;
    let count = open.len();
    let mut failed = Vec::new();
    for record in open {
        let id = record.id.clone();
        if let Err(e) = cancel_one(&backends, &ctx, record, "cancelled with its calling run").await
        {
            tracing::warn!(call = %id, error = %format!("{e:#}"), "cancelling a call with its launch failed");
            failed.push(format!("{id}: {e:#}"));
        }
    }
    match failed.is_empty() {
        true => Ok(count),
        false => Err(CancelsFailed { count, failed }.into()),
    }
}

/// Some of a launch's calls could not be cancelled; the rest were.
#[derive(Debug, thiserror::Error)]
#[error("cancelling {} of {count} calls failed: {}", failed.len(), failed.join("; "))]
pub(crate) struct CancelsFailed {
    count: usize,
    failed: Vec<String>,
}
