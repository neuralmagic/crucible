//! Running attempts through the runner, with transport retries and declared-output checks.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use serde_json::Value;

use crate::plan::admission::{Admission, Refusal, lane_ceiling};
use crate::plan::attempt::{AttemptOutcome, BatchItem, TransportFailure, transient};
use crate::plan::exec::halt::Overrun;
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::transient::backoff;
use crate::plan::exec::{Echo, ExecCfg, TaskResult, emits_violations, note_refused_completion};
use crate::plan::ir::{TRANSIENT_FIELD, Task, TaskName};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::TaskRunner;
use crucible_contract::session::{TaskRepair, TaskStatus};

/// How the ensure grace and the dispatch ceiling hold one lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) graced: bool,
    pub(crate) capped: bool,
}

/// The lanes of one dispatch, by name, that the run's ceilings hold apart from the rest.
#[derive(Default)]
pub(crate) struct Exempt {
    graced: BTreeSet<TaskName>,
    uncapped: BTreeSet<TaskName>,
}

impl Exempt {
    pub(crate) fn hold(&mut self, run: &TaskName, held: Held) {
        if held.graced {
            self.graced.insert(run.clone());
        }
        if !held.capped {
            self.uncapped.insert(run.clone());
        }
    }
}

/// Declared-output check: a passing attempt whose JSON lacks a promised field is a
/// measured failure at the producing task, not a mystery downstream.
fn enforce_emits(task: &Task, outcome: AttemptOutcome) -> AttemptOutcome {
    // Declared fields are owed by a passing attempt only, so a task that settled itself skipped or
    // failed is read before they are checked: checking them would turn an honest skip into a
    // spurious failure and would replace a task's own verdict with a drift complaint.
    let value = match outcome.settle_declared(&task.task) {
        AttemptOutcome::Pass(value) => value,
        other => return other,
    };
    match emits_violation(&task.emits, &value) {
        None => AttemptOutcome::Pass(value),
        Some(note) => AttemptOutcome::Fail {
            note,
            output: Some(value),
        },
    }
}

/// The first way a passing output breaks its declared emits: a missing field, or a field whose
/// value is not of its declared type.
fn emits_violation(emits: &crate::plan::ir::Emits, value: &Value) -> Option<String> {
    emits_violations(emits, value, Echo::Label)
        .into_iter()
        .next()
}

/// A finished attempt as the task's result, or the transport note when it should be retried.
fn settle_attempt(
    outcome: AttemptOutcome,
    attempts: u32,
    cost_usd: f64,
    repairs: Vec<TaskRepair>,
) -> Result<(TaskResult, TaskEvent), TransportFailure> {
    let (status, output, note, event) = match outcome {
        AttemptOutcome::Pass(output) => (TaskStatus::Pass, Some(output), None, TaskEvent::Passed),
        AttemptOutcome::Skipped(output, note) => (
            TaskStatus::Skipped,
            Some(output),
            Some(note),
            TaskEvent::SkippedByTask,
        ),
        AttemptOutcome::Fail { note, output } => {
            (TaskStatus::Fail, output, Some(note), TaskEvent::Failed)
        }
        AttemptOutcome::TimedOut(deadline) => (
            TaskStatus::Fail,
            None,
            Some(deadline.note()),
            TaskEvent::Failed,
        ),
        AttemptOutcome::Transport(failure) => return Err(failure),
    };
    Ok((
        TaskResult {
            status,
            attempts,
            cost_usd,
            output,
            note,
            fanout: None,
            blocked: None,
            transport: None,
            repairs,
        },
        event,
    ))
}

/// A task that died on transport and will not be retried: the retries ran out, a retry could not
/// have fixed the failure, or a ceiling refused the next attempt with retries still allowed.
fn transport_result(
    attempts: u32,
    max_attempts: u32,
    cost_usd: f64,
    failure: &TransportFailure,
    cut: Option<Refusal>,
) -> (TaskResult, TaskEvent) {
    let (note, event) = match cut {
        Some(refusal) => (
            format!(
                "{} after transport attempt: {failure}",
                BlockedReason::from(refusal)
            ),
            match refusal {
                Refusal::CostCeiling => TaskEvent::TransportCutByBudget,
                Refusal::WallClockCeiling | Refusal::DispatchCeiling => {
                    TaskEvent::TransportExhausted
                }
            },
        ),
        None if failure.permanent => (
            format!("transport failure a retry cannot fix: {failure}"),
            TaskEvent::TransportExhausted,
        ),
        None => (
            format!("transport retries exhausted ({max_attempts} attempts): {failure}"),
            TaskEvent::TransportExhausted,
        ),
    };
    (
        TaskResult {
            status: TaskStatus::Transport,
            attempts,
            cost_usd,
            output: None,
            note: Some(note),
            fanout: None,
            blocked: None,
            transport: Some(failure.cause),
            repairs: Vec::new(),
        },
        event,
    )
}

/// Run one task as a batch of one through [`run_batch_with_retries`].
pub(crate) fn run_one(
    t: &Task,
    inputs: BTreeMap<TaskName, Value>,
    cfg: ExecCfg<'_>,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'_, '_>,
    held: Held,
) -> (TaskResult, TaskEvent, Overrun) {
    let item = BatchItem {
        task: t,
        attempt: 1,
        inputs,
    };
    let mut exempt = Exempt::default();
    exempt.hold(&t.name, held);
    let (mut settled, overrun) = run_batch_with_retries(vec![item], cfg, runner, ledger, &exempt);
    match settled.pop() {
        Some((_, result, event)) => (result, event, overrun),
        None => {
            let note = format!("dispatching {} returned no result", t.name);
            let (result, event) = settle_attempt(AttemptOutcome::fail(note), 0, 0.0, Vec::new())
                .unwrap_or_else(|failure| transport_result(0, 0, 0.0, &failure, None));
            (result, event, overrun)
        }
    }
}

/// Run a batch of tasks, retrying the transport failures as a smaller wave until every task has
/// a result or retries run out. A batch of one runs through [`TaskRunner::run`], a wider one
/// through the runner's parallel path. Every lane of a
/// wave is admitted against the run's ceilings as it starts, under its own deadline; a lane the
/// ceilings refuse settles blocked, or, on a retry, as the transport failure it already had.
/// A rerun after a transient attempt waits out its backoff first, unless a ceiling falls sooner.
pub(crate) fn run_batch_with_retries<'a>(
    batch: Vec<BatchItem<'a>>,
    cfg: ExecCfg<'_>,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'_, '_>,
    exempt: &Exempt,
) -> (Vec<(&'a Task, TaskResult, TaskEvent)>, Overrun) {
    let max_attempts = |t: &Task| 1 + t.retry.unwrap_or(cfg.transport_retries);
    let single = batch.len() == 1;
    let mut done: BTreeMap<usize, (TaskResult, TaskEvent)> = BTreeMap::new();
    let mut cost_so_far: Vec<f64> = vec![0.0; batch.len()];
    let mut preemptions: Vec<u32> = vec![0; batch.len()];
    let order: Vec<&'a Task> = batch.iter().map(|b| b.task).collect();
    let mut pending: Vec<Rerun<'a>> = batch
        .into_iter()
        .enumerate()
        .map(|(idx, item)| Rerun {
            idx,
            item,
            after: None,
        })
        .collect();
    let mut overrun = Overrun::default();

    while !pending.is_empty() {
        let ceiling = |name: &TaskName| {
            lane_ceiling(
                ledger.run_ceiling,
                ledger.grace,
                exempt.graced.contains(name),
            )
            .map(|c| c.ends)
        };
        let waiting = |r: &Rerun<'_>, now| r.due().is_some_and(|due| due > now);
        if pending.iter().all(|r| waiting(r, cfg.pause.now())) {
            let wake = pending
                .iter()
                .filter_map(|r| {
                    let due = r.due()?;
                    Some(ceiling(&r.item.task.name).map_or(due, |ends| due.min(ends)))
                })
                .min();
            if let Some(wake) = wake {
                cfg.pause.until(wake);
            }
        }
        let now = cfg.pause.now();
        let (cut, held): (Vec<_>, Vec<_>) = pending.into_iter().partition(|r| {
            waiting(r, now) && ceiling(&r.item.task.name).is_some_and(|ends| ends <= now)
        });
        for r in cut {
            overrun.refused(Refusal::WallClockCeiling);
            done.insert(
                r.idx,
                r.refused(Refusal::WallClockCeiling, &cost_so_far, max_attempts),
            );
        }
        let (wave, later): (Vec<_>, Vec<_>) = held.into_iter().partition(|r| !waiting(r, now));
        pending = later;
        if wave.is_empty() {
            continue;
        }
        let items: Vec<BatchItem<'_>> = wave
            .iter()
            .map(|r| BatchItem {
                task: r.item.task,
                attempt: r.item.attempt,
                inputs: r.item.inputs.clone(),
            })
            .collect();
        let preempted: BTreeSet<TaskName> = wave
            .iter()
            .filter(|r| r.after.as_ref().is_some_and(|a| a.failure.transient()))
            .map(|r| r.item.task.name.clone())
            .collect();
        runner.budget_left(ledger.budget - ledger.spent);
        let admission = Admission::new(ledger.budget, ledger.spent, ledger.run_ceiling, cfg.width)
            .journaled(cfg.journal)
            .clocked(cfg.clock)
            .graced(ledger.grace, exempt.graced.clone())
            .counted(
                ledger.dispatches,
                ledger.dispatch_ceiling,
                exempt.uncapped.clone(),
            )
            .preempted(preempted);
        let attempts = match items.as_slice() {
            [only] if single => vec![admission.run(only, |lane| {
                runner.run(only.task, only.attempt, &only.inputs, Some(lane))
            })],
            _ => runner.run_many(&items, &admission),
        };
        ledger.dispatches = admission.dispatches();
        let mut attempted = Vec::new();
        for (r, a) in wave.into_iter().zip(attempts) {
            match a {
                Err(refusal) => {
                    overrun.refused(refusal);
                    done.insert(r.idx, r.refused(refusal, &cost_so_far, max_attempts));
                }
                Ok(a) => {
                    let Rerun { idx, item, .. } = r;
                    ledger.spent += a.cost_usd;
                    cost_so_far[idx] += a.cost_usd;
                    let outcome = enforce_emits(item.task, a.outcome);
                    overrun.time |= Overrun::of(&outcome).time;
                    attempted.push((idx, item, outcome, a.repairs));
                }
            }
        }
        let retry_budget_blocked = ledger.spent >= ledger.budget;
        overrun.budget |= ledger.spent > ledger.budget;
        for (idx, item, outcome, repairs) in attempted {
            match settle_attempt(outcome, item.attempt, cost_so_far[idx], repairs) {
                Ok((mut result, event)) => {
                    note_refused_completion(cfg, item.task, &mut result);
                    note_refused_transient(item.task, &mut result);
                    done.insert(idx, (result, event));
                }
                Err(failure) => {
                    let capped = !exempt.uncapped.contains(&item.task.name);
                    let cut = if item.task.task.spends() && retry_budget_blocked {
                        Some(Refusal::CostCeiling)
                    } else if failure.transient() && capped && !ledger.fits(1) {
                        Some(Refusal::DispatchCeiling)
                    } else {
                        None
                    };
                    let retryable = item.attempt < max_attempts(item.task) && !failure.permanent;
                    match cut.filter(|_| retryable) {
                        None if retryable => {
                            let due = failure.transient().then(|| {
                                preemptions[idx] += 1;
                                cfg.pause.now() + backoff(preemptions[idx])
                            });
                            pending.push(Rerun {
                                idx,
                                item: BatchItem {
                                    task: item.task,
                                    attempt: item.attempt + 1,
                                    inputs: item.inputs,
                                },
                                after: Some(Failed { failure, due }),
                            });
                        }
                        cut => {
                            if let Some(refusal) = cut {
                                overrun.refused(refusal);
                            }
                            done.insert(
                                idx,
                                transport_result(
                                    item.attempt,
                                    max_attempts(item.task),
                                    cost_so_far[idx],
                                    &failure,
                                    cut,
                                ),
                            );
                        }
                    }
                }
            }
        }
        pending.sort_by_key(|r| r.idx);
    }
    (
        done.into_iter()
            .map(|(idx, (r, event))| (order[idx], r, event))
            .collect(),
        overrun,
    )
}

/// One execution's next attempt, and the transport failure it reruns after.
struct Rerun<'a> {
    idx: usize,
    item: BatchItem<'a>,
    after: Option<Failed>,
}

/// An attempt's transport failure, and when a rerun after a transient one may start.
struct Failed {
    failure: TransportFailure,
    due: Option<Instant>,
}

impl Rerun<'_> {
    fn due(&self) -> Option<Instant> {
        self.after.as_ref().and_then(|a| a.due)
    }

    fn refused(
        &self,
        refusal: Refusal,
        cost_so_far: &[f64],
        max_attempts: impl Fn(&Task) -> u32,
    ) -> (TaskResult, TaskEvent) {
        match &self.after {
            Some(after) => transport_result(
                self.item.attempt.saturating_sub(1),
                max_attempts(self.item.task),
                cost_so_far.get(self.idx).copied().unwrap_or_default(),
                &after.failure,
                Some(refusal),
            ),
            None => {
                let reason = BlockedReason::from(refusal);
                (TaskResult::blocked(&reason), reason.event())
            }
        }
    }
}

fn note_refused_transient(task: &Task, r: &mut TaskResult) {
    if task.task.may_report_transient() || r.output.as_ref().and_then(transient).is_none() {
        return;
    }
    let refusal = format!(
        "{} task {} reported \"{TRANSIENT_FIELD}\": true, which only a command or evaluate task \
         may do; the attempt settles as if it had not",
        task.task.label(),
        task.name
    );
    r.note = Some(match r.note.take() {
        Some(note) => format!("{note}; {refusal}"),
        None => refusal,
    });
}
