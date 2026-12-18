//! A revise loop's body, run in rounds.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::dispatch::{run_one, settle_result};
use crate::plan::exec::frame::FrameId;
use crate::plan::exec::handler;
use crate::plan::exec::inputs::settled_entry;
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::types::{
    ExecCfg, Held, Settles, TaskResult, completion_among, declared_completion, dependencies_allow,
    not_taken, round_row,
};
use crate::plan::ir::{REVISION_INPUT, ReviseLoop, Stage, Task, TaskName, ValidPlan};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::{Staged, TaskRunner};
use crucible_contract::session::TaskStatus;

struct RoundRow<'p> {
    task: &'p Task,
    result: TaskResult,
    event: TaskEvent,
}

pub(crate) fn run<'p>(
    plan: &'p ValidPlan,
    cfg: ExecCfg<'_>,
    parent: FrameId,
    body: &ReviseLoop<'p>,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<(), IllegalTransition> {
    let reviewer = body.reviewer;
    let spends = body.spends();
    // A round an interrupted run settled is replayed from its rows rather than run again.
    let prior = ledger.results(parent)?.clone();
    let folded = |t: &Task, round: u32| prior.get(&TaskName::round(&t.name, round)).cloned();
    let resumed = |round: u32| body.body.iter().any(|t| folded(t, round).is_some());

    let mut view = prior.clone();
    let mut rounds: Vec<Vec<RoundRow<'p>>> = Vec::new();
    let mut entered = resumed(1);
    if entered {
        for b in body.body.iter().filter(|b| !prior.contains_key(&b.name)) {
            ledger
                .machine(parent, &b.name)?
                .advance(TaskEvent::RoundsStarted)?;
        }
    }

    for round in 1..=body.max_rounds {
        if cfg.stop_requested() {
            ledger.interrupted = true;
            break;
        }
        let verdict = rounds
            .last()
            .and_then(|rows| rows.iter().find(|row| row.task.name == reviewer.name))
            .map(|row| row.result.clone());
        if verdict.is_some()
            && !resumed(round)
            && !ledger.may_go_on(cfg.wall_clock, parent, reviewer, spends)?
        {
            break;
        }
        let mut rows: Vec<RoundRow<'p>> = Vec::new();
        let mut pending: Vec<usize> = Vec::new();
        let mut stopped = false;

        for &t in &body.body {
            if stopped {
                break;
            }
            if cfg.stop_requested() {
                stopped = true;
                ledger.interrupted = true;
                break;
            }
            if let Some(result) = folded(t, round) {
                stopped |= cfg.early_completion
                    && t.stage == Stage::Iteration
                    && t.name != reviewer.name
                    && declared_completion(t, &result).is_some();
                view.insert(t.name.clone(), result.clone());
                rows.push(RoundRow {
                    task: t,
                    event: rounds_event(result.status),
                    result,
                });
                continue;
            }
            let settled = if let Some(reason) = ledger.stop_reason(parent, t, spends) {
                Err((TaskResult::blocked(&reason), reason.event()))
            } else if let Some((event, note)) = not_taken(t, &view, &BTreeSet::new()) {
                Err((TaskResult::undispatched(TaskStatus::NotTaken, note), event))
            } else if t.name == reviewer.name
                && !rows.is_empty()
                && rows
                    .iter()
                    .all(|row| row.result.status == TaskStatus::NotTaken)
            {
                let note = "nothing it revises was taken".to_owned();
                Err((
                    TaskResult::undispatched(TaskStatus::NotTaken, note),
                    TaskEvent::BranchNotTaken,
                ))
            } else if !dependencies_allow(t, &view, &BTreeSet::new()) {
                let reason = BlockedReason::DependencyDidNotPass;
                Err((TaskResult::blocked(&reason), reason.event()))
            } else if let Some(halt) = ledger.ceiling_reached(cfg.wall_clock, parent, t, spends) {
                let reason = halt.blocked();
                ledger.halt(halt)?;
                Err((TaskResult::blocked(&reason), reason.event()))
            } else {
                Ok(())
            };
            let (result, event) = match settled {
                Err((result, event)) => (result, event),
                Ok(()) => {
                    let is_target = t.name != reviewer.name;
                    let review = ledger.frame(parent)?.named(reviewer).into_owned();
                    let review_files = is_target
                        && verdict.is_some()
                        && ledger.files.is_some_and(|files| files.has(&review.name));
                    let extra = review_files
                        .then(|| Staged {
                            name: reviewer.name.clone(),
                            task: review,
                        })
                        .into_iter()
                        .collect();
                    let mut p = handler::prepare(plan, cfg, parent, t, &view, extra, ledger)?;
                    let staged: Vec<&Staged> = p.producers.iter().collect();
                    let run = ledger.frame(parent)?.named(t).into_owned();
                    match runner.stage(&run, &staged) {
                        Err(why) => {
                            let reason = BlockedReason::StagingRefused(why);
                            (TaskResult::blocked(&reason), reason.event())
                        }
                        Ok(()) => {
                            if let Some(verdict) = verdict.as_ref().filter(|_| is_target) {
                                p.inputs.insert(
                                    TaskName::reserved(REVISION_INPUT),
                                    serde_json::json!({
                                        "round": round,
                                        "max_rounds": body.max_rounds,
                                        "reviewer": reviewer.name.0,
                                        "review": Value::Object(settled_entry(verdict, review_files)),
                                    }),
                                );
                            }
                            if !entered {
                                entered = true;
                                for b in &body.body {
                                    ledger
                                        .machine(parent, &b.name)?
                                        .advance(TaskEvent::RoundsStarted)?;
                                }
                                for row in pending.drain(..).filter_map(|i| rows.get(i)) {
                                    ledger.record(
                                        parent,
                                        &round_row("", row.task, round),
                                        row.result.clone(),
                                        row.event,
                                        Settles::Item,
                                    )?;
                                }
                            }
                            let name = TaskName::round(&t.name, round);
                            let held = Held {
                                graced: false,
                                capped: ledger.capped(parent, t),
                            };
                            let (mut result, mut event, overrun) =
                                run_one(&run, p.inputs, cfg, runner, ledger, held);
                            ledger.overrun(t.stage, overrun)?;
                            if result.attempts > 0 {
                                ledger
                                    .machine(parent, &name)?
                                    .advance(TaskEvent::Dispatched)?;
                                settle_result(runner, &run, &mut result, &mut event);
                            }
                            if cfg.early_completion
                                && t.stage == Stage::Iteration
                                && t.name != reviewer.name
                                && declared_completion(t, &result).is_some()
                            {
                                stopped = true;
                            }
                            (result, event)
                        }
                    }
                }
            };
            view.insert(t.name.clone(), result.clone());
            if entered {
                ledger.record(
                    parent,
                    &round_row("", t, round),
                    result.clone(),
                    event,
                    Settles::Item,
                )?;
            } else {
                pending.push(rows.len());
            }
            rows.push(RoundRow {
                task: t,
                result,
                event,
            });
        }

        let again = rows
            .iter()
            .any(|row| row.task.name == reviewer.name && row.result.status == TaskStatus::Fail);
        rounds.push(rows);
        if stopped || !again {
            break;
        }
    }

    let Some(last) = rounds.last() else {
        return Ok(());
    };
    if cfg.stop_requested()
        && (ledger.interrupted || last.iter().any(|row| row.result.status != TaskStatus::Pass))
    {
        ledger.interrupted = true;
        return Ok(());
    }
    for row in last
        .iter()
        .filter(|row| !prior.contains_key(&row.task.name))
    {
        let (result, event) = if entered {
            let cost_usd = rounds
                .iter()
                .flatten()
                .filter(|r| r.task.name == row.task.name)
                .map(|r| r.result.cost_usd)
                .sum();
            let folded = TaskResult {
                attempts: row.result.attempts.min(1),
                cost_usd,
                ..row.result.clone()
            };
            let event = rounds_event(folded.status);
            (folded, event)
        } else {
            (row.result.clone(), row.event)
        };
        ledger.record(parent, row.task, result, event, Settles::Node)?;
    }
    if cfg.early_completion && !ledger.concluded(parent) {
        let names: Vec<(&Task, &TaskName)> = last
            .iter()
            .filter(|row| row.task.stage == Stage::Iteration)
            .map(|row| (row.task, &row.task.name))
            .collect();
        if let Some(completion) = completion_among(ledger.results(parent)?, &names) {
            ledger.complete(parent, completion)?;
        }
    }
    Ok(())
}

fn rounds_event(status: TaskStatus) -> TaskEvent {
    match status {
        TaskStatus::Pass => TaskEvent::RoundsPassed,
        TaskStatus::Fail => TaskEvent::RoundsFailed,
        TaskStatus::Skipped => TaskEvent::RoundsSkipped,
        TaskStatus::Transport => TaskEvent::RoundsTransport,
        TaskStatus::NotTaken => TaskEvent::RoundsNotTaken,
        TaskStatus::Blocked | TaskStatus::Truncated => TaskEvent::RoundsBlocked,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::plan::exec::types::round_row;
    use crate::plan::ir::scope::tests::command;
    use crate::plan::ir::{Task, TaskName};

    fn named(name: &str) -> Task {
        serde_json::from_value(command(name, &[])).unwrap()
    }

    #[test]
    fn a_round_is_named_on_its_tasks_own_component_under_the_frame_prefix() {
        let mut reviewer = named("review");
        reviewer.revise =
            serde_json::from_value(json!({"tasks": ["draft"], "max_rounds": 3})).unwrap();
        let row = round_row("", &reviewer, 2);
        assert_eq!(row.name, TaskName::from("review[round-2]"));
        assert!(row.revise.is_none());
        assert_eq!(
            round_row("search[round-1]/", &reviewer, 3).name,
            TaskName::from("search[round-1]/review[round-3]")
        );
    }
}
