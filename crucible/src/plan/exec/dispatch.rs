//! Running attempts through the runner, with transport retries and declared-output checks.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::plan::admission::{Admission, Refusal};
use crate::plan::attempt::{AttemptOutcome, BatchItem, TransportFailure};
use crate::plan::exec::halt::Overrun;
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::{Echo, ExecCfg, TaskResult, emits_violations, note_refused_completion};
use crate::plan::ir::{Task, TaskName};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::TaskRunner;
use crucible_contract::session::{TaskRepair, TaskStatus};

/// Declared-output check: a passing attempt whose JSON lacks a promised field is a
/// measured failure at the producing task, not a mystery downstream.
fn enforce_emits(task: &Task, outcome: AttemptOutcome) -> AttemptOutcome {
    // Declared fields are owed by a passing attempt only, so a task that settled itself skipped or
    // failed is read before they are checked: checking them would turn an honest skip into a
    // spurious failure and would replace a task's own verdict with a drift complaint.
    let value = match outcome.settle_declared() {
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
                Refusal::WallClockCeiling => TaskEvent::TransportExhausted,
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
    graced: bool,
) -> (TaskResult, TaskEvent, Overrun) {
    let item = BatchItem {
        task: t,
        attempt: 1,
        inputs,
    };
    let graced = match graced {
        true => BTreeSet::from([t.name.clone()]),
        false => BTreeSet::new(),
    };
    let (mut settled, overrun) = run_batch_with_retries(vec![item], cfg, runner, ledger, graced);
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
pub(crate) fn run_batch_with_retries<'a>(
    batch: Vec<BatchItem<'a>>,
    cfg: ExecCfg<'_>,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'_, '_>,
    graced: BTreeSet<TaskName>,
) -> (Vec<(&'a Task, TaskResult, TaskEvent)>, Overrun) {
    let max_attempts = |t: &Task| 1 + t.retry.unwrap_or(cfg.transport_retries);
    let single = batch.len() == 1;
    let mut done: BTreeMap<usize, (TaskResult, TaskEvent)> = BTreeMap::new();
    let mut cost_so_far: Vec<f64> = vec![0.0; batch.len()];
    let order: Vec<&'a Task> = batch.iter().map(|b| b.task).collect();
    let mut wave: Vec<(usize, BatchItem<'a>, Option<TransportFailure>)> = batch
        .into_iter()
        .enumerate()
        .map(|(idx, item)| (idx, item, None))
        .collect();
    let mut overrun = Overrun::default();

    while !wave.is_empty() {
        let items: Vec<BatchItem<'_>> = wave
            .iter()
            .map(|(_, b, _)| BatchItem {
                task: b.task,
                attempt: b.attempt,
                inputs: b.inputs.clone(),
            })
            .collect();
        runner.budget_left(ledger.budget - ledger.spent);
        let admission = Admission::new(ledger.budget, ledger.spent, ledger.run_ceiling, cfg.width)
            .journaled(cfg.journal)
            .clocked(cfg.clock)
            .graced(ledger.grace, graced.clone());
        let attempts = match items.as_slice() {
            [only] if single => vec![admission.run(only, |lane| {
                runner.run(only.task, only.attempt, &only.inputs, Some(lane))
            })],
            _ => runner.run_many(&items, &admission),
        };
        let mut attempted = Vec::new();
        for ((idx, item, previous), a) in wave.into_iter().zip(attempts) {
            match a {
                Err(refusal) => {
                    overrun.refused(refusal);
                    let settled = match &previous {
                        Some(failure) => transport_result(
                            item.attempt.saturating_sub(1),
                            max_attempts(item.task),
                            cost_so_far[idx],
                            failure,
                            Some(refusal),
                        ),
                        None => {
                            let reason = BlockedReason::from(refusal);
                            (TaskResult::blocked(&reason), reason.event())
                        }
                    };
                    done.insert(idx, settled);
                }
                Ok(a) => {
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
        let mut next: Vec<(usize, BatchItem<'a>, Option<TransportFailure>)> = Vec::new();
        for (idx, item, outcome, repairs) in attempted {
            match settle_attempt(outcome, item.attempt, cost_so_far[idx], repairs) {
                Ok((mut result, event)) => {
                    note_refused_completion(cfg, item.task, &mut result);
                    done.insert(idx, (result, event));
                }
                Err(failure) => {
                    let cut_by_budget = item.task.task.spends() && retry_budget_blocked;
                    let retryable = item.attempt < max_attempts(item.task) && !failure.permanent;
                    if retryable && !cut_by_budget {
                        next.push((
                            idx,
                            BatchItem {
                                task: item.task,
                                attempt: item.attempt + 1,
                                inputs: item.inputs,
                            },
                            Some(failure),
                        ));
                    } else {
                        let cut = retryable.then_some(Refusal::CostCeiling);
                        overrun.budget |= cut.is_some();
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
        wave = next;
    }
    (
        done.into_iter()
            .map(|(idx, (r, event))| (order[idx], r, event))
            .collect(),
        overrun,
    )
}
