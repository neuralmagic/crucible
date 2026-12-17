#![allow(clippy::disallowed_macros)]

use crate::client::Db;
use crate::config::ControllerCfg;
use crate::issues::model::{InputKind, split_issue_key};
use crate::model::{ParkReason, ParkedBy, Status};
use crate::runs::blob_store::objects::StorageUnavailable;
use crate::runs::ingest;
use crate::runs::workpod::RunDisposition;
use anyhow::Result;
use std::time::Duration;

/// Fold a finished run into the ledger and advance the issue: ingest the session log
/// (runs + per-candidate rows + the run's cost) then transition `running` → `pr-open` when the run
/// opened at least one draft PR, else `running` → `done`. Called by the pod-watch completion edge —
/// kept here so the ingest → advance logic is the reconcile module's, not the watcher's.
/// `pr-open` is record-only (a human merges the PR; [`reconcile_step`] takes no action on it), so
/// an issue resting there is waiting on a human, distinct from a `done` run that kept nothing.
///
/// `session` is the run's NDJSON, already persisted in the artifact store under `run_id`
/// ([`crate::runs::blob_store::put_run_session`]); the stored `session_uri` points there.
///
/// Returns how the run ended, so a caller that closes the pod ledger afterwards records the run's
/// real outcome instead of assuming the success path.
///
/// This is where the completion edge's span lives — the ingest is the work, whereas the
/// [`ingest_completion`] check that precedes it is a poll that finds nothing on almost every tick.
#[tracing::instrument(skip(db, session, emission), fields(issue_key = %key, %run_id))]
pub async fn complete_run(
    db: &Db,
    key: &str,
    scope_id: Option<i64>,
    run_id: &str,
    pod: Option<&str>,
    session: &str,
    emission: Option<&crate::launches::emission::EmissionCtx>,
) -> Result<RunDisposition> {
    let parsed = ingest_run(db, key, scope_id, run_id, pod, session).await?;
    // A run that ERRORED parks (retryable — `done` means solved-or-exhausted, and completing on an
    // error buried the first live loop failure as terminal; Will's call 2026-07-07). The engine's
    // own shutdown reason and the failing task's note ride the park so the next person needs no
    // session forensics. A playbook that hit its cost or time ceiling, or that a signal stopped,
    // parks the same way; a loop's `budget` is its exhausted end and completes.
    let parks = match parsed.outcome.as_deref() {
        Some("error") => true,
        Some("budget" | "stopped") => crate::issues::store::get_issue(db.pool(), key)
            .await?
            .is_some_and(|issue| matches!(issue.kind, InputKind::Playbook { .. })),
        _ => false,
    };
    if parks {
        let park_reason = ParkReason::RunErrored {
            engine_reason: parsed.outcome_reason.clone(),
            cause: parsed
                .failure_cause()
                .as_deref()
                .map(crate::model::truncate_chain),
        };
        crate::issues::transitions::park(
            db.pool(),
            db.events(),
            key,
            Status::Running,
            &park_reason,
            ParkedBy::Machine,
        )
        .await?;
        return Ok(RunDisposition::Errored);
    }
    // A run that opened draft PR(s) rests at `pr-open` (waiting on a human merge); one that kept
    // nothing lands `done`. The first opened PR is the transition's evidence pointer.
    let (to, reason, evidence) = match parsed.pr_links.first() {
        Some(pr) => (
            Status::PrOpen,
            "run finished; draft PR opened",
            Some(pr.url.as_str()),
        ),
        None => (Status::Done, "run finished; outcome ingested", None),
    };
    let reason = match parsed.transport_losses() {
        0 => reason.to_string(),
        1 => format!("{reason}; 1 task attempt died on transport"),
        n => format!("{reason}; {n} task attempts died on transport"),
    };
    let advanced = crate::issues::transitions::transition(
        db.pool(),
        db.events(),
        key,
        Status::Running,
        to,
        Some(&reason),
        evidence,
    )
    .await?;
    if advanced && processed_its_inputs(parsed.outcome.as_deref()) {
        crate::launches::schedules::ScheduleStore::new(db.clone())
            .advance_cursor(key, run_id, &parsed.result)
            .await?;
    }
    // File the tracker review trail (epic + one task per PR) AFTER the transition so a CAS loss
    // (duplicate completion enqueue) can't double-file. Best-effort: the run is complete either
    // way, and the emissions ledger makes a retry on the next reconcile safe.
    if let (Some(ctx), Some(scope_id)) = (emission, scope_id)
        && !parsed.pr_links.is_empty()
    {
        match crate::launches::emission::emit_for_completed_run(
            db,
            ctx,
            key,
            scope_id,
            run_id,
            &parsed.pr_links,
        )
        .await
        {
            Ok(out) if out.created > 0 || out.updated > 0 => {
                tracing::info!(
                    issue_key = %key,
                    created = out.created,
                    updated = out.updated,
                    "emission: review trail filed"
                )
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(
                error = format!("{e:#}"),
                issue_key = %key,
                "emission: review-trail filing failed (continuing)"
            ),
        }
    }
    Ok(RunDisposition::Finished)
}

/// Fold a terminal session into the ledger and book its cost, without deciding the issue's next
/// state. Completion advances the issue on the result; cancellation settles a run it is stopping.
#[tracing::instrument(skip(db, session), fields(issue_key = %key, %run_id))]
pub(crate) async fn ingest_run(
    db: &Db,
    key: &str,
    scope_id: Option<i64>,
    run_id: &str,
    pod: Option<&str>,
    session: &str,
) -> Result<ingest::ParsedRun> {
    crate::decisions::run_ended(db, run_id).await;
    let session_uri = crate::runs::blob_store::run_session_uri(run_id);
    let parsed = match ingest::ingest_session(
        db,
        &ingest::IngestTarget {
            run_id,
            scope_id,
            issue: Some(key),
            pod,
            session_uri: &session_uri,
        },
        session,
    )
    .await
    {
        Ok(parsed) => parsed,
        Err(e) => {
            if let Some(m) = db.metrics() {
                m.record_ingest_failure();
            }
            return Err(e);
        }
    };
    if let Some(m) = db.metrics() {
        // Repo (not the run id) is the run metric's bounded dimension.
        let repo = split_issue_key(key)
            .map(|(repo, _)| repo)
            .unwrap_or_else(|_| "unknown".to_string());
        let outcome = parsed.outcome.as_deref().unwrap_or("incomplete");
        let iterations = parsed
            .candidates
            .iter()
            .filter(|c| c.kind == "deep")
            .count() as u64;
        m.record_run(
            outcome,
            &repo,
            parsed.elapsed_secs,
            iterations,
            parsed.best_score,
        );
    }
    Ok(parsed)
}

fn processed_its_inputs(outcome: Option<&str>) -> bool {
    matches!(outcome, Some("finished" | "solved" | "complete"))
}

/// The pod-completion edge: if the live (`running`) run behind `key` has published a complete
/// session log, fold it into the ledger and advance `running` → `done`; if its pod vanished or
/// overran its deadline, fail the run. Runs on every reconcile whatever the issue's status, so a
/// run whose issue was parked mid-flight is still collected (the issue keeps its status). A run
/// whose log isn't stored yet returns `Ok(false)`. Idempotent: once the run leaves `running` there
/// is nothing to find, so a duplicate enqueue is a clean no-op. With no live run, any `running` run
/// pod row of `key` left behind by an already-terminal run is closed. Returns whether it ingested.
///
/// Not span-instrumented: this runs on every reconcile and answers "no" for the whole life of the
/// run, so a span here is a 0-second trace per tick. [`complete_run`] — the branch that actually
/// ingests — carries the span.
pub async fn ingest_completion(db: &Db, cfg: &ControllerCfg, key: &str) -> Result<bool> {
    match crate::runs::store::running_run_for_issue(db.pool(), key).await? {
        Some(run) => settle_run(db, cfg, key, &run).await,
        None => {
            close_left_over_run_pods(db, cfg, key).await?;
            Ok(false)
        }
    }
}

/// The deploy profile for collection's cleanup of an isolated gateway. A profile that cannot be
/// read leaves the gateway to the gateway sweep rather than failing the collection.
pub(crate) async fn collection_profile(
    cfg: &ControllerCfg,
) -> Option<std::sync::Arc<crucible::deploy::DeployProfile>> {
    match cfg.profile().await {
        Ok(profile) => profile,
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "reading the deploy profile for run pod cleanup failed"
            );
            None
        }
    }
}

/// Close the `running` run pod rows of `key` whose run already reached a terminal status: a
/// collection that failed after the ingest leaves one behind, and nothing else revisits it.
async fn close_left_over_run_pods(db: &Db, cfg: &ControllerCfg, key: &str) -> Result<()> {
    for (pod, status) in
        crate::runs::work_pods::terminal_runs_with_running_pods(db.pool(), key).await?
    {
        let disposition = match status.as_str() {
            "error" => RunDisposition::Errored,
            _ => RunDisposition::Finished,
        };
        crate::runs::workpod::collect_run_pod(
            db,
            cfg.runtime.dispatcher.as_ref(),
            &cfg.pod_namespace,
            collection_profile(cfg).await.as_deref(),
            &pod,
            disposition,
        )
        .await?;
        tracing::info!(issue_key = %key, pod_name = %pod, run_status = %status, "run completion: closed a run pod row its terminal run left running");
    }
    Ok(())
}

async fn settle_run(
    db: &Db,
    cfg: &ControllerCfg,
    key: &str,
    run: &crate::runs::model::RunningRun,
) -> Result<bool> {
    // A pod run settles once its pod is terminal.
    let session = match run.pod.as_deref() {
        Some(pod) => pod_session(db, cfg, key, run, pod).await?,
        None => locate_session(db, run).await?,
    };
    let Some(session) = session else {
        return Ok(false); // no complete log yet — the run is still in flight
    };
    if let Err(e) = ingest::validate_terminal_session(&session) {
        fail_run_without_terminal_evidence(
            db,
            key,
            &run.run_id,
            run.pod.as_deref(),
            ParkReason::TerminalSessionInvalid {
                run_id: run.run_id.clone(),
                detail: e.to_string(),
            },
        )
        .await?;
        return Ok(false);
    }
    let emission = crate::launches::emission::EmissionCtx::from_cfg(cfg);
    let disposition = complete_run(
        db,
        key,
        run.scope,
        &run.run_id,
        run.pod.as_deref(),
        &session,
        emission.as_ref(),
    )
    .await?;
    crate::runs::pod_token::revoke(
        db.pool(),
        &crate::runs::pod_token::Subject::Run(run.run_id.clone()),
    )
    .await?;
    // The run's session is ingested and its cost booked (once, in `complete_run`'s ingest):
    // close the WorkPod ledger row + GC the run pod. Best-effort — a leaked pod is swept
    // later, never fatal to the completion.
    if let Some(pod) = run.pod.as_deref()
        && let Err(e) = crate::runs::workpod::collect_run_pod(
            db,
            cfg.runtime.dispatcher.as_ref(),
            &cfg.pod_namespace,
            collection_profile(cfg).await.as_deref(),
            pod,
            disposition,
        )
        .await
    {
        tracing::warn!(pod_name = %pod, issue_key = %key, error = format!("{e:#}"), "workpod: collecting run pod failed (continuing)");
    }
    Ok(true)
}

/// Locate a run's published session log: its recorded `session_uri` if it names the artifact store
/// or a readable local file, else the store keyed by the run id (the seam a local launcher — or a
/// dispatcher fake — publishes through). `None` means no log exists yet (the run hasn't finished
/// publishing). An S3 URI is out of v1's scope (the controller targets local/GitWorld domains
/// first), so it's a hard error, not a silent skip.
async fn locate_session(db: &Db, run: &crate::runs::model::RunningRun) -> Result<Option<String>> {
    if let Some(uri) = run.session_uri.as_deref() {
        if uri.starts_with("s3://") {
            anyhow::bail!(
                "run {} published to S3 ({uri}); S3 completion ingest is not wired in v1 \
                 (local/GitWorld domains only)",
                run.run_id
            );
        }
        if crate::runs::blob_store::run_id_of_session_uri(uri).is_none() {
            let p = std::path::Path::new(uri);
            if p.exists() {
                return Ok(Some(
                    std::fs::read_to_string(p)
                        .map_err(|e| anyhow::anyhow!("reading session log {uri}: {e}"))?,
                ));
            }
        }
    }
    crate::runs::blob_store::get_run_session(db.blobs(), &run.run_id).await
}

/// The pod leg of the completion edge: peek the pod's phase and, once terminal, keep its log and
/// take the session it uploaded as the run's evidence (RFC-0004:C-RUN-EVIDENCE), or scrape the
/// dump its wrapper `cat`s behind a delimiter when it had no controller to upload to
/// ([`crate::runs::workpod::extract_run_session_logs`]). A scraped session is persisted as the
/// run's artifact first ([`crate::runs::blob_store::put_run_session`]), so a restarted daemon finds
/// it in the store once the pod is gone.
///
/// Outcomes: `Some(session)` — recovered, ingest proceeds. `None` quietly — the pod is still
/// running (or its phase/logs were momentarily unreadable; the next completion event or startup
/// re-enqueue re-drives). A TERMINAL pod whose logs carry no session material is the loud path:
/// the logs will never grow one, so machine-park the issue with the reason (the
/// `run_scope_and_transition` dead-proposal discipline — visible in the UI, never a silent
/// `running` forever), stamp the run row `no-session`, and retain the pod as `failed` for
/// `kubectl logs`.
async fn pod_session(
    db: &Db,
    cfg: &ControllerCfg,
    key: &str,
    run: &crate::runs::model::RunningRun,
    pod: &str,
) -> Result<Option<String>> {
    use crate::runs::workpod::TurnPhase;

    let dispatcher = cfg.runtime.dispatcher.clone();
    // The work_pods row records the pod's cluster; a run predating the ledger has no row and
    // only ever ran on the hub.
    let work_pod = crate::runs::work_pods::get_work_pod(db.pool(), pod).await?;
    let cluster = work_pod
        .as_ref()
        .map(|row| row.cluster.clone())
        .unwrap_or_else(|| crate::runs::clusters::HUB_CLUSTER.to_string());
    let Some(ns) =
        crate::runs::workpod::row_namespace(dispatcher.as_ref(), &cluster, &cfg.pod_namespace)
            .await
    else {
        return Ok(None);
    };
    // A zero-timeout peek: one GET, current phase or TimedOut (still running).
    match dispatcher
        .await_terminal(&cluster, &ns, pod, std::time::Duration::ZERO)
        .await
    {
        Ok(t) if t.phase != TurnPhase::TimedOut => {}
        Ok(t) => {
            if let Some(row) = &work_pod {
                let queued = crate::runs::queue::counted(db.pool(), &run.run_id).await?;
                if let Some(max_queue) = queue_wait_exceeded(db, key, queued).await? {
                    if !crate::runs::workpod::delete_for_sweep(
                        dispatcher.as_ref(),
                        &cluster,
                        &ns,
                        pod,
                    )
                    .await
                    {
                        return Ok(None);
                    }
                    tracing::warn!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, queued_secs = queued.secs, %max_queue, "run completion: the run waited longer than its max_queue for admission; deleted its pod");
                    fail_run_without_terminal_evidence(
                        db,
                        key,
                        &run.run_id,
                        Some(pod),
                        ParkReason::QueueWaitExceeded {
                            run_id: run.run_id.clone(),
                            max_queue: max_queue.to_string(),
                        },
                    )
                    .await?;
                    return Ok(None);
                }
                let deadline = run_pod_deadline(db, cfg, key, queued).await?;
                if run_pod_overran(&row.created_at, deadline) {
                    if !crate::runs::workpod::delete_for_sweep(
                        dispatcher.as_ref(),
                        &cluster,
                        &ns,
                        pod,
                    )
                    .await
                    {
                        return Ok(None);
                    }
                    tracing::warn!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, deadline_secs = deadline.as_secs(), "run completion: run pod overran its deadline; deleted it");
                    fail_run_without_terminal_evidence(
                        db,
                        key,
                        &run.run_id,
                        Some(pod),
                        ParkReason::RunPodOverran {
                            run_id: run.run_id.clone(),
                            pod: pod.to_string(),
                            deadline_secs: deadline.as_secs(),
                            last_observation: t
                                .waiting_detail()
                                .map(str::to_string)
                                .or_else(|| row.error.clone()),
                        },
                    )
                    .await?;
                    return Ok(None);
                }
            }
            if let Some(detail) = t.waiting_detail() {
                crate::runs::work_pods::set_work_pod_state(
                    db.pool(),
                    pod,
                    crate::runs::workpod::WorkPodState::Running,
                    None,
                    Some(detail),
                )
                .await?;
            }
            return Ok(None);
        }
        Err(e) => {
            if matches!(
                crate::runs::workpod::retry::classify_chain(&e),
                Some(crate::runs::workpod::retry::KubeFailure::Gone)
            ) {
                if let Some(session) = locate_session(db, run).await? {
                    return Ok(Some(session));
                }
                fail_run_without_terminal_evidence(
                    db,
                    key,
                    &run.run_id,
                    Some(pod),
                    ParkReason::RunPodLost {
                        run_id: run.run_id.clone(),
                        pod: pod.to_string(),
                        last_observation: work_pod.and_then(|row| row.error),
                    },
                )
                .await?;
                return Ok(None);
            }
            tracing::warn!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, error = format!("{e:#}"), "run completion: pod phase unreadable; retrying on the next completion event");
            return Ok(None);
        }
    }
    let logs = keep_engine_log(db, dispatcher.as_ref(), &cluster, &ns, pod, &run.run_id).await;
    match locate_session(db, run).await {
        Ok(Some(session)) => return Ok(Some(session)),
        Ok(None) => {}
        Err(e) if e.is::<StorageUnavailable>() => return Err(e),
        Err(e) => {
            tracing::warn!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, error = format!("{e:#}"), "run completion: the uploaded session is unreadable; falling back to the log scrape");
        }
    }
    let Some(logs) = logs else {
        tracing::warn!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, "run completion: no pod log to scrape the session from; retrying on the next completion event");
        return Ok(None);
    };
    use crate::runs::workpod::RunSessionScrape;
    let reason = match crate::runs::workpod::extract_run_session_logs(&logs) {
        RunSessionScrape::Found(payload) => {
            crate::runs::blob_store::put_run_session(db.blobs(), &run.run_id, payload.as_bytes())
                .await?;
            tracing::info!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, "run completion: session log scraped from the finished pod's logs");
            return Ok(Some(payload));
        }
        // Both no-session outcomes are the loud path (machine-park, run `no-session`, retain the pod
        // as `failed`), but with an HONEST reason: the delimiter-but-empty case is a loop that died
        // before publishing (its rc + pre-delimiter tail ARE the failure), distinct from a missing
        // delimiter (rotation/truncation). The evidence rides the park reason so the next person reads
        // it in the UI instead of running `kubectl logs` on a since-GC'd pod.
        RunSessionScrape::DelimiterButNoSession { rc, tail } => ParkReason::NoSessionEmpty {
            run_id: run.run_id.clone(),
            rc,
            tail,
        },
        RunSessionScrape::NoDelimiter { tail } => ParkReason::NoSessionDelimiter {
            run_id: run.run_id.clone(),
            tail,
        },
    };
    tracing::warn!(issue_key = %key, run_id = %run.run_id, pod_name = %pod, "run completion: {reason}");
    crate::issues::transitions::park_failed_run(
        db.pool(),
        db.events(),
        key,
        &reason,
        &run.run_id,
        "no-session",
        Some(pod),
    )
    .await?;
    Ok(None)
}

/// Read `pod`'s log and keep the engine's own output in it as run `run_id`'s engine log, returning
/// the log. Called before the pod is deleted: the pod's log is the only copy of the engine's
/// output (gateway boot, agent stderr, the wrapper's exit). Best-effort: a failure is logged.
pub(crate) async fn keep_engine_log(
    db: &Db,
    dispatcher: &dyn crate::runs::workpod::PodDispatcher,
    cluster: &str,
    namespace: &str,
    pod: &str,
    run_id: &str,
) -> Option<String> {
    let logs = match dispatcher.logs(cluster, namespace, pod).await {
        Ok(logs) => logs,
        Err(e) => {
            tracing::warn!(%run_id, pod_name = %pod, error = format!("{e:#}"), "reading the run pod's logs failed");
            return None;
        }
    };
    let engine = crate::runs::workpod::engine_log_of(&logs);
    if !engine.trim().is_empty()
        && let Err(e) =
            crate::runs::blob_store::put_run_engine_log(db.blobs(), run_id, &engine).await
    {
        tracing::warn!(%run_id, pod_name = %pod, error = format!("{e:#}"), "keeping the run pod's engine log failed");
    }
    Some(logs)
}

/// Slack past a playbook run's own `max_time` for scheduling, image pulls, and init before its
/// pod counts as overrun.
const RUN_POD_STARTUP_MARGIN: Duration = Duration::from_secs(60 * 60);

/// How long a run pod of `key` may stay non-terminal after dispatch: a playbook launch's
/// `max_time` plus [`RUN_POD_STARTUP_MARGIN`] plus the time it spent `queued`, else the
/// controller's loop-run bound.
pub(crate) async fn run_pod_deadline(
    db: &Db,
    cfg: &ControllerCfg,
    key: &str,
    queued: crate::runs::queue::Queued,
) -> Result<Duration> {
    Ok(
        match crate::launches::store::get_playbook_launch(db.pool(), key).await? {
            Some(launch) => {
                Duration::from_secs(launch.bounds.max_time.secs())
                    + RUN_POD_STARTUP_MARGIN
                    + queued.extension(launch.bounds.max_queue.as_ref())
            }
            None => Duration::from_secs(cfg.loop_run_max_age.secs()),
        },
    )
}

/// The `max_queue` of `key`'s launch, when its run has waited longer than that for admission.
async fn queue_wait_exceeded(
    db: &Db,
    key: &str,
    queued: crate::runs::queue::Queued,
) -> Result<Option<crate::model::MaxQueue>> {
    Ok(crate::launches::store::get_playbook_launch(db.pool(), key)
        .await?
        .and_then(|launch| launch.bounds.max_queue)
        .filter(|max_queue| queued.exceeds(Some(max_queue))))
}

/// Whether a run pod dispatched at `created_at` has outlived `deadline`. An unparseable stamp
/// counts as overrun: a row with no usable clock cannot prove the pod is within its bound.
fn run_pod_overran(created_at: &str, deadline: Duration) -> bool {
    match crate::runs::workpod::parse_ts(created_at) {
        Ok(created) => std::time::SystemTime::now()
            .duration_since(created)
            .is_ok_and(|age| age >= deadline),
        Err(_) => true,
    }
}

async fn fail_run_without_terminal_evidence(
    db: &Db,
    key: &str,
    run_id: &str,
    pod: Option<&str>,
    reason: ParkReason,
) -> Result<()> {
    crate::issues::transitions::park_failed_run(
        db.pool(),
        db.events(),
        key,
        &reason,
        run_id,
        "infrastructure-error",
        pod,
    )
    .await?;
    crate::runs::pod_token::revoke(
        db.pool(),
        &crate::runs::pod_token::Subject::Run(run_id.to_string()),
    )
    .await
}

#[cfg(test)]
mod tests {
    use crate::runs::completion::processed_its_inputs;

    #[test]
    fn only_a_run_that_processed_its_inputs_advances_a_schedule() {
        for outcome in ["finished", "solved", "complete"] {
            assert!(processed_its_inputs(Some(outcome)), "{outcome}");
        }
        for outcome in ["budget", "stopped", "error", "escalated", "stalled"] {
            assert!(!processed_its_inputs(Some(outcome)), "{outcome}");
        }
        assert!(!processed_its_inputs(None));
    }
}
