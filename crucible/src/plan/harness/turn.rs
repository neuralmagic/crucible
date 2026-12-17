use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::turn::{TurnCost, TurnFailure};
use crate::args::{Args, Paths};
use crate::plan::admission::Lane;
use crate::plan::attempt::{Attempt, AttemptOutcome, TransportFailure};
use crate::plan::harness::prepare::RESULT_FILE;
use crate::plan::ir::Task;
use crate::plan::transcript::Transcript;
use crate::plan::turn_log::{Heartbeat, TurnLog};
use crate::plan::workspace_runner::{MAX_CAPTURED_BYTES, confined};
use crucible::deadline::Deadline;
use crucible_contract::TransportCause;
use crucible_contract::emits::DeclaredFile;
use crucible_contract::session::TaskRepair;

/// What one agent turn needs besides its prompt and session.
pub(crate) struct TurnCx<'a> {
    pub(crate) args: &'a Args,
    pub(crate) paths: &'a Paths,
    pub(crate) name: &'a str,
    pub(crate) deadline: Option<Deadline>,
    /// Whether the session is a named one whose ledger cursor advances after the turn. A task's
    /// own repair conversation is not, so a later attempt starts it fresh.
    pub(crate) ledgered: bool,
    pub(crate) lane: Option<&'a Lane<'a>>,
}

/// How one agent turn ended, before it is read as an attempt.
pub(crate) enum TurnEnd {
    Wrote(Value),
    Unreadable(String),
    Silent,
    TimedOut(Deadline),
    Transport(TransportFailure),
}

impl TurnEnd {
    pub(crate) fn into_attempt(self, cost: f64) -> Attempt {
        let outcome = match self {
            TurnEnd::Wrote(value) => AttemptOutcome::Pass(value),
            TurnEnd::Unreadable(note) => AttemptOutcome::fail(note),
            TurnEnd::Silent => AttemptOutcome::fail(format!(
                "turn ended without writing {RESULT_FILE} — nothing to grade"
            )),
            TurnEnd::TimedOut(deadline) => AttemptOutcome::TimedOut(deadline),
            TurnEnd::Transport(failure) => AttemptOutcome::Transport(failure),
        };
        Attempt {
            outcome,
            cost_usd: cost,
            repairs: Vec::new(),
        }
    }
}

/// Run one agent turn in `cx.paths.workspace` and read the result file it left. `banked` is what
/// the attempt spent on earlier turns, so the lane's running figure covers the whole attempt.
pub(crate) fn agent_turn(
    cx: &TurnCx<'_>,
    prompt: &str,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    banked: f64,
) -> (f64, TurnEnd) {
    let result_path = cx.paths.workspace.join(RESULT_FILE);
    // Drain any stale result so a pass can only come from THIS turn.
    let _ = std::fs::remove_file(&result_path);
    let mut transcript = Transcript::new(crate::turn_trace::redact_enabled());
    let (cost, stop) = stream_turn(cx, prompt, session, banked, &mut |_, _, ev| {
        if let (Some(lane), Some(ev)) = (cx.lane, ev) {
            for event in transcript.on_event(ev, Instant::now()) {
                lane.record(event);
            }
        }
    });
    if let Some(lane) = cx.lane {
        for event in transcript.finish() {
            lane.record(event);
        }
    }
    let transport_error = match stop {
        TurnStop::TimedOut(deadline) => {
            let _ = std::fs::remove_file(&result_path);
            return (cost, TurnEnd::TimedOut(deadline));
        }
        TurnStop::Transport(failure) | TurnStop::Reported(failure) => Some(failure),
        TurnStop::Clean => None,
    };
    let end = match std::fs::read_to_string(&result_path) {
        Ok(body) => {
            let _ = std::fs::remove_file(&result_path);
            match serde_json::from_str::<Value>(&body) {
                Ok(v) => TurnEnd::Wrote(v),
                Err(e) => TurnEnd::Unreadable(format!("{RESULT_FILE} is not valid JSON: {e}")),
            }
        }
        Err(_) => match transport_error {
            Some(failure) => TurnEnd::Transport(failure),
            None => TurnEnd::Silent,
        },
    };
    (cost, end)
}

/// How an agent turn's process ended, before anything it wrote is read.
enum TurnStop {
    Clean,
    TimedOut(Deadline),
    Transport(TransportFailure),
    /// The agent's own result said the turn failed, and nothing under it did.
    Reported(TransportFailure),
}

/// Stream one agent turn to its end under `cx.deadline`, showing every output line to `on_line`,
/// and advance a ledgered session only when the turn neither failed nor reported failing.
fn stream_turn(
    cx: &TurnCx<'_>,
    prompt: &str,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    banked: f64,
    on_line: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> (f64, TurnStop) {
    let paths = cx.paths;
    let name = cx.name.to_string();
    let mut transport_error: Option<TransportFailure> = None;
    let mut reported = false;
    let log = Arc::new(Mutex::new(TurnLog::new(Instant::now())));
    let interactive = cx.args.interactive.is_some();
    let heartbeat = {
        let name = name.clone();
        Heartbeat::spawn(Arc::clone(&log), move |line| {
            if interactive {
                tracing::info!(task = %name, heartbeat = %line, "task heartbeat");
            } else {
                eprintln!("[{name}] {line}");
            }
        })
    };
    let mut live = TurnCost::new(cx.args.pricing());
    let turn = crate::agent::run_turn_with_session(
        cx.args,
        paths,
        prompt,
        false,
        session,
        cx.deadline.clone(),
        |line, stream, ev| {
            if !line.trim().is_empty() && stream == RawStream::Stderr {
                if interactive {
                    tracing::info!(task = %name, line = %line, "task stderr");
                } else {
                    eprintln!("[{name}] {line}");
                }
            }
            if let Some(ev) = ev
                && let Ok(mut log) = log.lock()
            {
                for progress in log.on_event(ev, Instant::now()) {
                    if interactive {
                        tracing::info!(task = %name, progress = %progress, "task progress");
                    } else {
                        eprintln!("[{name}] {progress}");
                    }
                }
            }
            if let (Some(lane), Some(ev)) = (cx.lane, ev) {
                report_spend(lane, banked, &mut live, ev);
            }
            if let Some(failure) = ev.and_then(agent_transport_error) {
                reported = matches!(ev, Some(AgentEvent::Result { .. }));
                transport_error = Some(failure);
            }
            on_line(line, stream, ev);
        },
    );
    drop(heartbeat);
    let cost = turn.cost_usd;
    if let Some(TurnFailure::DeadlineExceeded(deadline)) = turn.failure() {
        return (cost, TurnStop::TimedOut(deadline.clone()));
    }
    if let Some(failure) = turn.failure() {
        reported = false;
        transport_error = Some(TransportFailure::new(
            failure.transport_cause(),
            failure.to_string(),
        ));
    }
    if let Some(note) = crate::agent::agent_session::commit_if_ok(
        &paths.state,
        session.filter(|_| cx.ledgered),
        transport_error.is_none(),
    ) {
        reported = false;
        transport_error = Some(TransportFailure::new(TransportCause::Workspace, note));
    }
    match transport_error {
        Some(failure) if reported => (cost, TurnStop::Reported(failure)),
        Some(failure) => (cost, TurnStop::Transport(failure)),
        None => (cost, TurnStop::Clean),
    }
}

/// Fold `ev` into the turn's running cost and report the lane's spend as the turn would settle
/// it now, on top of what its earlier turns `banked`. Only a cost- or token-bearing event can
/// move the figure, so the shared tally is touched only on those.
pub(crate) fn report_spend(lane: &Lane<'_>, banked: f64, live: &mut TurnCost, ev: &AgentEvent) {
    if live.observe(ev) {
        lane.spent_so_far(banked + live.total());
    }
}

/// Resume `session` to fix a passing attempt whose output breaks the task's declared emits or
/// files, for at most `task.repair` turns. Each turn is told what broke, in the masked notes
/// validation produced, and its result replaces the attempt's; a turn that writes no result
/// leaves the previous one standing. Repairs stop when the output holds, when the attempt has
/// spent `budget_left`, or when a turn does not end in a result to check.
pub(crate) fn repaired(
    cx: &TurnCx<'_>,
    task: &Task,
    mut session: crate::agent::agent_session::SessionTurn,
    mut attempt: Attempt,
    budget_left: f64,
) -> Attempt {
    for round in 1..=task.repair {
        attempt.outcome = attempt.outcome.settle_declared();
        let AttemptOutcome::Pass(output) = &attempt.outcome else {
            break;
        };
        let notes = drift(task, &cx.paths.workspace, output);
        if notes.is_empty() || attempt.cost_usd >= budget_left {
            break;
        }
        if let Some(deadline) = &cx.deadline
            && Instant::now() >= deadline.at()
        {
            attempt.outcome = AttemptOutcome::TimedOut(deadline.clone());
            break;
        }
        let previous = output.clone();
        session = match (&task.session, cx.ledgered) {
            (Some(name), true) => match crate::agent::agent_session::prepare(&cx.paths.state, name)
            {
                Ok(next) => next,
                Err(e) => {
                    attempt.outcome = AttemptOutcome::Fail {
                        note: format!(
                            "{}; repair {round}/{} could not resume the session: {e:#}",
                            notes.join("; "),
                            task.repair
                        ),
                        output: Some(previous),
                    };
                    break;
                }
            },
            _ => crate::agent::agent_session::SessionTurn {
                completed_turns: round,
                ..session
            },
        };
        let label = format!("{} repair {round}/{}", task.name, task.repair);
        eprintln!("[{}] {label}: {}", task.name, notes.join("; "));
        let (cost, end) = agent_turn(
            cx,
            &repair_prompt(round, task.repair, &notes),
            Some(&session),
            attempt.cost_usd,
        );
        attempt.cost_usd += cost;
        attempt.repairs.push(TaskRepair {
            label,
            round,
            of: task.repair,
            cost_usd: cost,
            notes: notes.clone(),
        });
        attempt.outcome = match end {
            TurnEnd::Wrote(value) => AttemptOutcome::Pass(value),
            TurnEnd::Silent => AttemptOutcome::Pass(previous),
            TurnEnd::Unreadable(note) => AttemptOutcome::Fail {
                note,
                output: Some(previous),
            },
            TurnEnd::TimedOut(deadline) => AttemptOutcome::TimedOut(deadline),
            TurnEnd::Transport(failure) => AttemptOutcome::Fail {
                note: format!(
                    "{}; repair {round}/{} did not complete: {failure}",
                    notes.join("; "),
                    task.repair
                ),
                output: Some(previous),
            },
        };
    }
    attempt
}

/// Every way a passing output and the workspace break what the task declares, as the masked
/// notes a repair turn is shown.
fn drift(task: &Task, workspace: &Path, output: &Value) -> Vec<String> {
    let mut notes =
        crate::plan::exec::emits_violations(&task.emits, output, crate::plan::exec::Echo::Masked);
    notes.extend(
        task.emits_files
            .iter()
            .filter_map(|file| file_drift(workspace, file)),
    );
    notes
}

fn file_drift(workspace: &Path, file: &DeclaredFile) -> Option<String> {
    let declared = &file.path;
    let from = match confined(workspace, declared) {
        Ok(from) => from,
        Err(why) => return Some(why),
    };
    let size = match std::fs::metadata(&from) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => return Some(format!("declared file {declared:?} is not a regular file")),
        Err(_) => return Some(format!("declared file {declared:?} is absent")),
    };
    file.schema.as_ref()?;
    if size > MAX_CAPTURED_BYTES {
        return Some(format!(
            "declared file {declared:?} exceeds {MAX_CAPTURED_BYTES} bytes"
        ));
    }
    match std::fs::read(&from) {
        Ok(bytes) => file.refusal(&bytes),
        Err(error) => Some(format!("reading declared file {declared:?}: {error}")),
    }
}

/// What a repair turn is told: the notes, and what to do about them.
fn repair_prompt(round: u32, of: u32, notes: &[String]) -> String {
    let listed: Vec<String> = notes.iter().map(|note| format!("- {note}")).collect();
    format!(
        "Your last turn finished, but its result does not match what this task declares:\n\n\
         {}\n\nFix it in place: correct each declared file listed, and write {RESULT_FILE} again \
         with the complete result object. This is repair {round} of {of}.\n",
        listed.join("\n")
    )
}

/// An agent-stream error the turn cannot recover from. A typed `Error` event is the provider or
/// the CLI refusing the turn, permanent when the provider refused the request itself; an errored
/// `Result` is the agent itself ending badly.
pub(crate) fn agent_transport_error(event: &AgentEvent) -> Option<TransportFailure> {
    match event {
        AgentEvent::Error {
            error_type,
            message,
        } => {
            let note = format!("{error_type}: {message}");
            Some(
                if crucible_harness::provider_error::is_refusal(error_type, message) {
                    TransportFailure::permanent(TransportCause::Provider, note)
                } else {
                    TransportFailure::new(TransportCause::Provider, note)
                },
            )
        }
        AgentEvent::Result {
            is_error: true,
            error,
            ..
        } => Some(TransportFailure::new(
            TransportCause::Agent,
            error
                .as_deref()
                .unwrap_or("agent turn ended with an unspecified error"),
        )),
        _ => None,
    }
}
