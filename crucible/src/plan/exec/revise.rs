//! A revise loop's body, run in rounds as a frame of its own.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::dispatch::{Held, run_one};
use crate::plan::exec::frame::{Frame, FrameId, FrameKind, ROOT};
use crate::plan::exec::handler;
use crate::plan::exec::inputs::{file_producers, inputs_for, settled_entry};
use crate::plan::exec::run_ledger::{RunLedger, Settles};
use crate::plan::exec::schedule::Schedule;
use crate::plan::exec::{
    TaskResult, completion_among, declared_completion, dependencies_allow, not_taken,
};
use crate::plan::ir::{OUTCOME_INPUT, REVISION_INPUT, ReviseLoop, Stage, Task, TaskName};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::{Staged, TaskRunner};
use crucible_contract::session::TaskStatus;

struct RoundRow<'p> {
    task: &'p Task,
    result: TaskResult,
    event: TaskEvent,
}

/// A revise loop in progress: the rounds it has run and where the current round stands.
pub(crate) struct ReviseFrame<'p> {
    body: ReviseLoop<'p>,
    spends: bool,
    prior: BTreeMap<TaskName, TaskResult>,
    rounds: Vec<Vec<RoundRow<'p>>>,
    rows: Vec<RoundRow<'p>>,
    pending: Vec<usize>,
    verdict: Option<TaskResult>,
    round: u32,
    next: Option<usize>,
    stopped: bool,
    entered: bool,
}

pub(crate) fn round_row(prefix: &str, t: &Task, round: u32) -> Task {
    Task {
        name: TaskName(format!("{prefix}{}", TaskName::round(&t.name, round))),
        revise: None,
        ..t.clone()
    }
}

pub(crate) fn open<'p>(
    parent: FrameId,
    body: &ReviseLoop<'p>,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<(), IllegalTransition> {
    let outer = ledger.frame(parent)?;
    // A round an interrupted run settled is replayed from its rows rather than run again.
    let mut state = ReviseFrame {
        body: ReviseLoop {
            reviewer: body.reviewer,
            body: body.body.clone(),
            max_rounds: body.max_rounds,
        },
        spends: body.spends(),
        prior: outer.results.clone(),
        rounds: Vec::new(),
        rows: Vec::new(),
        pending: Vec::new(),
        verdict: None,
        round: 1,
        next: None,
        stopped: false,
        entered: false,
    };
    state.entered = state.resumed(1);
    let frame = Frame::revise(parent, outer, state);
    if let FrameKind::Revise(state) = &frame.kind
        && state.entered
    {
        for b in state
            .body
            .body
            .iter()
            .filter(|b| !state.prior.contains_key(&b.name))
        {
            ledger
                .machine(parent, &b.name)?
                .advance(TaskEvent::RoundsStarted)?;
        }
    }
    ledger.frames.push(frame);
    Ok(())
}

pub(crate) fn is_open(ledger: &RunLedger<'_, '_>) -> bool {
    ledger
        .frames
        .last()
        .is_some_and(|frame| matches!(frame.kind, FrameKind::Revise(_)))
}

pub(crate) fn step<'p>(
    schedule: &Schedule<'p, '_>,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<(), IllegalTransition> {
    let Some(mut frame) = ledger.frames.pop() else {
        return Ok(());
    };
    let FrameKind::Revise(mut state) = std::mem::replace(&mut frame.kind, FrameKind::Root) else {
        ledger.frames.push(frame);
        return Ok(());
    };
    if state.step(&mut frame, schedule, runner, ledger)? {
        frame.kind = FrameKind::Revise(state);
        ledger.frames.push(frame);
    }
    Ok(())
}

impl<'p> ReviseFrame<'p> {
    fn resumed(&self, round: u32) -> bool {
        self.body
            .body
            .iter()
            .any(|t| self.folded(t, round).is_some())
    }

    fn folded(&self, t: &Task, round: u32) -> Option<TaskResult> {
        self.prior.get(&TaskName::round(&t.name, round)).cloned()
    }

    fn step(
        &mut self,
        frame: &mut Frame<'p>,
        schedule: &Schedule<'p, '_>,
        runner: &mut dyn TaskRunner,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<bool, IllegalTransition> {
        let parent = frame.parent.unwrap_or(ROOT);
        let reviewer = self.body.reviewer;
        loop {
            let Some(next) = self.next else {
                if self.round > self.body.max_rounds {
                    self.finish(parent, schedule, ledger)?;
                    return Ok(false);
                }
                self.verdict = self
                    .rounds
                    .last()
                    .and_then(|rows| rows.iter().find(|row| row.task.name == reviewer.name))
                    .map(|row| row.result.clone());
                if self.verdict.is_some() && !self.resumed(self.round) {
                    if ledger.stop_reason(parent, reviewer, self.spends).is_some() {
                        self.finish(parent, schedule, ledger)?;
                        return Ok(false);
                    }
                    if let Some(halt) = ledger.ceiling_reached(
                        schedule.cfg.wall_clock,
                        parent,
                        reviewer,
                        self.spends,
                    ) {
                        ledger.halt(halt)?;
                        self.finish(parent, schedule, ledger)?;
                        return Ok(false);
                    }
                }
                self.pending.clear();
                self.stopped = false;
                self.next = Some(0);
                continue;
            };
            let t = match self.stopped {
                true => None,
                false => self.body.body.get(next).copied(),
            };
            let Some(t) = t else {
                let again = self.rows.iter().any(|row| {
                    row.task.name == reviewer.name && row.result.status == TaskStatus::Fail
                });
                self.rounds.push(std::mem::take(&mut self.rows));
                self.next = None;
                if self.stopped || !again {
                    self.finish(parent, schedule, ledger)?;
                    return Ok(false);
                }
                self.round += 1;
                continue;
            };
            self.next = Some(next + 1);
            if self.run(t, frame, schedule, runner, ledger)? {
                return Ok(true);
            }
        }
    }

    fn run(
        &mut self,
        t: &'p Task,
        frame: &mut Frame<'p>,
        schedule: &Schedule<'p, '_>,
        runner: &mut dyn TaskRunner,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<bool, IllegalTransition> {
        let (plan, cfg) = (schedule.plan, schedule.cfg);
        let parent = frame.parent.unwrap_or(ROOT);
        let reviewer = self.body.reviewer;
        let round = self.round;
        if let Some(result) = self.folded(t, round) {
            self.stopped |= cfg.early_completion
                && t.stage == Stage::Iteration
                && t.name != reviewer.name
                && declared_completion(t, &result).is_some();
            frame.results.insert(t.name.clone(), result.clone());
            self.rows.push(RoundRow {
                task: t,
                event: rounds_event(result.status),
                result,
            });
            return Ok(false);
        }
        let view = &frame.results;
        let settled = if let Some(reason) = ledger.stop_reason(parent, t, self.spends) {
            Err((TaskResult::blocked(&reason), reason.event()))
        } else if let Some((event, note)) = not_taken(t, view, &BTreeSet::new()) {
            Err((TaskResult::undispatched(TaskStatus::NotTaken, note), event))
        } else if !dependencies_allow(t, view, &BTreeSet::new()) {
            let reason = BlockedReason::DependencyDidNotPass;
            Err((TaskResult::blocked(&reason), reason.event()))
        } else if let Some(halt) = ledger.ceiling_reached(cfg.wall_clock, parent, t, self.spends) {
            let reason = halt.blocked();
            ledger.halt(halt)?;
            Err((TaskResult::blocked(&reason), reason.event()))
        } else {
            Ok(())
        };
        let mut dispatched = false;
        let (result, event) = match settled {
            Err((result, event)) => (result, event),
            Ok(()) => {
                let is_target = t.name != reviewer.name;
                let visible = ledger.visible(plan, parent)?;
                let reported = handler::reported(plan, ledger, parent, t, view)?;
                let mut producers =
                    file_producers(&visible, t, view, ledger.files, &ledger.rows, &reported);
                let review = frame.named(reviewer).into_owned();
                let review_files = is_target
                    && self.verdict.is_some()
                    && ledger.files.is_some_and(|files| files.has(&review.name));
                if review_files {
                    producers.push(Staged {
                        name: reviewer.name.clone(),
                        task: review,
                    });
                }
                producers.extend(frame.prev_files.clone());
                let staged: Vec<&Staged> = producers.iter().collect();
                let run = frame.named(t);
                match runner.stage(&run, &staged) {
                    Err(why) => {
                        let reason = BlockedReason::StagingRefused(why);
                        (TaskResult::blocked(&reason), reason.event())
                    }
                    Ok(()) => {
                        let mut inputs = inputs_for(&visible, t, view, &producers);
                        cfg.add_run_inputs(t, &mut inputs);
                        frame.add_inputs(&mut inputs);
                        if let Some(outcome) =
                            handler::outcome(ledger, parent, t, &reported, &producers)?
                        {
                            inputs.insert(TaskName::reserved(OUTCOME_INPUT), outcome);
                        }
                        if let Some(verdict) = self.verdict.as_ref().filter(|_| is_target) {
                            inputs.insert(
                                TaskName::reserved(REVISION_INPUT),
                                serde_json::json!({
                                    "round": round,
                                    "max_rounds": self.body.max_rounds,
                                    "reviewer": reviewer.name.0,
                                    "review": Value::Object(settled_entry(verdict, review_files)),
                                }),
                            );
                        }
                        if !self.entered {
                            self.enter(parent, ledger)?;
                        }
                        let name = TaskName::round(&t.name, round);
                        let held = Held {
                            graced: false,
                            capped: ledger.capped(parent, t),
                        };
                        let (result, event, overrun) =
                            run_one(&run, inputs, cfg, runner, ledger, held);
                        ledger.overrun(t.stage, overrun)?;
                        if result.attempts > 0 {
                            ledger
                                .machine(parent, &name)?
                                .advance(TaskEvent::Dispatched)?;
                            runner.settled(&run, result.status == TaskStatus::Pass);
                        }
                        if cfg.early_completion
                            && t.stage == Stage::Iteration
                            && t.name != reviewer.name
                            && declared_completion(t, &result).is_some()
                        {
                            self.stopped = true;
                        }
                        dispatched = true;
                        (result, event)
                    }
                }
            }
        };
        frame.results.insert(t.name.clone(), result.clone());
        if self.entered {
            ledger.record(
                parent,
                &round_row("", t, round),
                result.clone(),
                event,
                Settles::Item,
            )?;
        } else {
            self.pending.push(self.rows.len());
        }
        self.rows.push(RoundRow {
            task: t,
            result,
            event,
        });
        Ok(dispatched)
    }

    fn enter(
        &mut self,
        parent: FrameId,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<(), IllegalTransition> {
        self.entered = true;
        for b in &self.body.body {
            ledger
                .machine(parent, &b.name)?
                .advance(TaskEvent::RoundsStarted)?;
        }
        for row in std::mem::take(&mut self.pending)
            .into_iter()
            .filter_map(|i| self.rows.get(i))
        {
            ledger.record(
                parent,
                &round_row("", row.task, self.round),
                row.result.clone(),
                row.event,
                Settles::Item,
            )?;
        }
        Ok(())
    }

    fn finish(
        &self,
        parent: FrameId,
        schedule: &Schedule<'p, '_>,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<(), IllegalTransition> {
        let Some(last) = self.rounds.last() else {
            return Ok(());
        };
        for row in last
            .iter()
            .filter(|row| !self.prior.contains_key(&row.task.name))
        {
            let (result, event) = if self.entered {
                let cost_usd = self
                    .rounds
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
        if schedule.cfg.early_completion && !ledger.concluded(parent) {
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
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use crate::plan::exec::frame::{FrameKind, ROOT};
    use crate::plan::exec::revise::{is_open, open, round_row};
    use crate::plan::exec::run_ledger::RunLedger;
    use crate::plan::exec::{Clock, TaskResult};
    use crate::plan::ir::scope::tests::command;
    use crate::plan::ir::{ItemKey, ReviseLoop, Task, TaskName};
    use crate::plan::machine::{PlanEvent, TaskState};
    use crucible_contract::session::TaskStatus;

    fn named(name: &str) -> Task {
        serde_json::from_value(command(name, &[])).unwrap()
    }

    fn passed() -> TaskResult {
        TaskResult {
            note: None,
            attempts: 1,
            ..TaskResult::undispatched(TaskStatus::Pass, "")
        }
    }

    fn opened(rows: &[&str], body: &ReviseLoop<'_>, check: impl FnOnce(&RunLedger<'_, '_>)) {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let clock = Clock {
            started: Instant::now(),
            before: Duration::ZERO,
        };
        let mut ledger = RunLedger::new(
            1.0,
            clock,
            None,
            Duration::ZERO,
            u64::MAX,
            None,
            &mut on_result,
        );
        ledger.plan.advance(PlanEvent::Started).unwrap();
        let root = ledger.frame_mut(ROOT).unwrap();
        root.results = rows
            .iter()
            .map(|r| (TaskName::from(*r), passed()))
            .collect();
        root.item = Some(ItemKey::new("cfg-a").unwrap());
        root.round = Some(2);
        root.prev = Some(json!({"go": true}));
        assert!(!is_open(&ledger));
        open(ROOT, body, &mut ledger).unwrap();
        assert!(is_open(&ledger));
        check(&ledger);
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

    #[test]
    fn a_revise_frame_opens_inside_its_parent_with_the_parents_rows_and_inputs() {
        let (draft, review) = (named("draft"), named("review"));
        let body = ReviseLoop {
            reviewer: &review,
            body: vec![&draft, &review],
            max_rounds: 3,
        };
        opened(&["seed"], &body, |ledger| {
            let [root, frame] = ledger.frames.as_slice() else {
                panic!("one revise frame inside the root");
            };
            assert!(matches!(frame.kind, FrameKind::Revise(_)));
            assert_eq!(frame.parent, Some(ROOT));
            assert_eq!(frame.prefix, root.prefix);
            assert_eq!(frame.list, root.list);
            assert_eq!(frame.results, root.results);
            assert_eq!(frame.item, root.item);
            assert_eq!(frame.round, root.round);
            assert_eq!(frame.prev, root.prev);
            assert!(frame.machines.is_empty() && frame.parked.is_empty());
            assert!(root.machines.is_empty());
        });
    }

    #[test]
    fn a_resumed_revise_frame_starts_its_rounds_on_the_tasks_with_no_final_row() {
        let (draft, edit, review) = (named("draft"), named("edit"), named("review"));
        let body = ReviseLoop {
            reviewer: &review,
            body: vec![&draft, &edit, &review],
            max_rounds: 3,
        };
        opened(&["draft[round-1]", "edit"], &body, |ledger| {
            let states: BTreeMap<&str, TaskState> = ledger.frames[0]
                .machines
                .iter()
                .map(|(name, m)| (name.as_str(), m.state()))
                .collect();
            assert_eq!(
                states,
                BTreeMap::from([
                    ("draft", TaskState::Revising),
                    ("review", TaskState::Revising)
                ])
            );
        });
    }
}
