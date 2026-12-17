//! What a run settles as it goes: its frames, its spend and clock, and how dispatch stopped.

use crate::plan::exec::types::Results;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::deadline::RunCeiling;
use crate::diagram::IllegalTransition;
use crate::plan::exec::frame::{Frame, FrameId, Level, ROOT, Visible, fails_frame};
use crate::plan::exec::halt::{Overrun, RunHalt};
use crate::plan::exec::types::{
    Clock, Completion, Held, PlanExit, Prior, Settles, TaskResult, declared_completion, settle,
};
use crate::plan::files::CapturedFiles;
use crate::plan::ir::block::Section;
use crate::plan::ir::{Stage, Task, TaskName, ValidPlan};
use crate::plan::machine::{BlockedReason, PlanEvent, PlanMachine, TaskEvent, TaskMachine};
use crucible_contract::session::TaskStatus;

/// Everything the executor settles as it walks the plan: each task's result and cursor, the
/// plan's cursor, the halt and early completion fixed so far, and what the run has spent.
pub(crate) struct RunLedger<'p, 'a> {
    pub(crate) frames: Vec<Frame<'p>>,
    vacant: BTreeSet<FrameId>,
    pub(crate) plan: PlanMachine,
    pub(crate) halt: Option<RunHalt>,
    pub(crate) spent: f64,
    pub(crate) budget: f64,
    pub(crate) clock: Clock,
    pub(crate) run_ceiling: Option<RunCeiling>,
    pub(crate) grace: Duration,
    pub(crate) dispatches: u64,
    pub(crate) dispatch_ceiling: u64,
    pub(crate) files: Option<&'a CapturedFiles>,
    pub(crate) on_result: &'a mut dyn FnMut(&Task, &TaskResult),
    pub(crate) recorded: usize,
    pub(crate) rows: BTreeSet<TaskName>,
    /// A stop signal ended dispatch before the plan settled naturally.
    pub(crate) interrupted: bool,
}

impl<'p, 'a> RunLedger<'p, 'a> {
    pub(crate) fn new(
        budget: f64,
        clock: Clock,
        run_ceiling: Option<RunCeiling>,
        grace: Duration,
        dispatch_ceiling: u64,
        files: Option<&'a CapturedFiles>,
        on_result: &'a mut dyn FnMut(&Task, &TaskResult),
    ) -> Self {
        RunLedger {
            frames: vec![Frame::root()],
            vacant: BTreeSet::new(),
            plan: PlanMachine::new(),
            halt: None,
            spent: 0.0,
            budget,
            clock,
            run_ceiling,
            grace,
            dispatches: 0,
            dispatch_ceiling,
            files,
            on_result,
            recorded: 0,
            rows: BTreeSet::new(),
            interrupted: false,
        }
    }

    pub(crate) fn active_frames(&self) -> impl Iterator<Item = FrameId> + '_ {
        (0..self.frames.len())
            .map(FrameId)
            .filter(|id| !self.vacant.contains(id))
    }

    pub(crate) fn next_frame(&self) -> FrameId {
        self.vacant
            .last()
            .copied()
            .unwrap_or(FrameId(self.frames.len()))
    }

    pub(crate) fn push_frame(&mut self, frame: Frame<'p>) {
        match self
            .vacant
            .pop_last()
            .and_then(|id| self.frames.get_mut(id.0))
        {
            Some(slot) => *slot = frame,
            None => self.frames.push(frame),
        }
    }

    pub(crate) fn release_frame(&mut self, id: FrameId) -> Result<(), IllegalTransition> {
        if id == ROOT || self.vacant.contains(&id) {
            return Err(missing(id));
        }
        *self.frame_mut(id)? = Frame::root();
        self.vacant.insert(id);
        Ok(())
    }

    pub(crate) fn frame(&self, id: FrameId) -> Result<&Frame<'p>, IllegalTransition> {
        if self.vacant.contains(&id) {
            return Err(missing(id));
        }
        self.frames.get(id.0).ok_or_else(|| missing(id))
    }

    pub(crate) fn frame_mut(&mut self, id: FrameId) -> Result<&mut Frame<'p>, IllegalTransition> {
        if self.vacant.contains(&id) {
            return Err(missing(id));
        }
        self.frames.get_mut(id.0).ok_or_else(|| missing(id))
    }

    pub(crate) fn results(&self, id: FrameId) -> Result<&Results, IllegalTransition> {
        Ok(&self.frame(id)?.results)
    }

    pub(crate) fn machine(
        &mut self,
        id: FrameId,
        name: &TaskName,
    ) -> Result<&mut TaskMachine, IllegalTransition> {
        Ok(self
            .frame_mut(id)?
            .machines
            .entry(name.clone())
            .or_default())
    }

    pub(crate) fn into_results(
        mut self,
    ) -> Result<BTreeMap<TaskName, TaskResult>, IllegalTransition> {
        Ok(std::mem::take(&mut self.frame_mut(ROOT)?.results).into_owned())
    }

    /// Settle `t` on `r`: advance its cursor, drop a file set it did not earn, report it, and
    /// stop its frame when a required node failed.
    pub(crate) fn record(
        &mut self,
        frame: FrameId,
        t: &Task,
        r: TaskResult,
        event: TaskEvent,
        settles: Settles,
    ) -> Result<(), IllegalTransition> {
        settle(self.machine(frame, &t.name)?, &r, event)?;
        let failed = fails_frame(frame, r.status);
        let path = self.frame(frame)?.named(t);
        if matches!(
            r.status,
            TaskStatus::Skipped
                | TaskStatus::NotTaken
                | TaskStatus::Transport
                | TaskStatus::Blocked
        ) && let Some(files) = self.files
        {
            files.drop(&path);
        }
        (self.on_result)(&path, &r);
        self.rows.insert(path.name.clone());
        self.frame_mut(frame)?.results.insert(t.name.clone(), r);
        self.recorded += 1;
        if settles == Settles::Node
            && failed
            && t.required
            && t.stage == Stage::Iteration
            && !self.frame(frame)?.ensures()
        {
            self.fail(frame, &path.name)?;
        }
        Ok(())
    }

    pub(crate) fn visible<'v>(
        &self,
        plan: &'v ValidPlan,
        frame: FrameId,
    ) -> Result<Visible<'v>, IllegalTransition>
    where
        'p: 'v,
    {
        let mut levels = Vec::new();
        let mut at = Some(frame);
        while let Some(id) = at {
            let f = self.frame(id)?;
            at = f.parent;
            levels.push(Level {
                list: f.list.clone(),
                block: f.block(),
                prefix: f.prefix.clone(),
                item: f.item.clone(),
            });
        }
        Ok(Visible::new(plan, levels))
    }

    /// Settle `t` blocked on `reason`, undispatched.
    pub(crate) fn blocked(
        &mut self,
        frame: FrameId,
        t: &Task,
        reason: BlockedReason,
        settles: Settles,
    ) -> Result<(), IllegalTransition> {
        let event = reason.event();
        self.record(frame, t, TaskResult::blocked(&reason), event, settles)
    }

    fn stopped(&self) -> bool {
        self.halt.is_some()
            || self
                .frames
                .get(ROOT.0)
                .is_some_and(|root| root.failed.is_some())
    }

    fn fail(&mut self, frame: FrameId, task: &TaskName) -> Result<(), IllegalTransition> {
        if frame == ROOT {
            if self.stopped() || self.concluded(ROOT) {
                return Ok(());
            }
            self.plan.advance(PlanEvent::RequiredTaskFailed)?;
        }
        let frame = self.frame_mut(frame)?;
        if frame.failed.is_none() {
            frame.failed = Some(task.clone());
        }
        Ok(())
    }

    /// Fix the plan's exit on its first halt; later ceilings do not change how it ended.
    pub(crate) fn halt(&mut self, halt: RunHalt) -> Result<(), IllegalTransition> {
        if self.stopped() {
            return Ok(());
        }
        self.plan.advance(halt.event())?;
        self.halt = Some(halt);
        Ok(())
    }

    /// Halt on the ceilings one dispatch of `stage` ran past.
    pub(crate) fn overrun(
        &mut self,
        stage: Stage,
        overrun: Overrun,
    ) -> Result<(), IllegalTransition> {
        if overrun.budget {
            self.halt(RunHalt::Budget)?;
        }
        if overrun.time && stage == Stage::Iteration {
            self.halt(RunHalt::Time)?;
        }
        if overrun.dispatch {
            self.halt(RunHalt::Dispatch)?;
        }
        Ok(())
    }

    pub(crate) fn complete(
        &mut self,
        frame: FrameId,
        completion: Completion,
    ) -> Result<(), IllegalTransition> {
        if frame == ROOT {
            self.plan.advance(PlanEvent::EarlyCompletion)?;
        }
        self.frame_mut(frame)?.concluded = Some(completion);
        Ok(())
    }

    /// The ceiling a unit about to dispatch has reached. Only a unit that can spend is held to
    /// the cost ceiling, and only one the dispatch ceiling caps to that.
    pub(crate) fn ceiling_reached(
        &self,
        wall_clock: Option<Duration>,
        frame: FrameId,
        t: &Task,
        spends: bool,
    ) -> Option<RunHalt> {
        if spends && self.spent >= self.budget {
            Some(RunHalt::Budget)
        } else if self.clock.past(wall_clock) {
            Some(RunHalt::Time)
        } else if self.capped(frame, t) && !self.fits(1) {
            Some(RunHalt::Dispatch)
        } else {
            None
        }
    }

    pub(crate) fn capped(&self, frame: FrameId, t: &Task) -> bool {
        t.stage == Stage::Iteration
            && !(t.block().is_none() && self.frame(frame).is_ok_and(|f| f.ensures()))
    }

    pub(crate) fn count_dispatch(&mut self) {
        self.dispatches += 1;
    }

    pub(crate) fn fits(&self, more: u64) -> bool {
        self.dispatches.saturating_add(more) <= self.dispatch_ceiling
    }

    fn enclosing(&self, frame: FrameId) -> impl Iterator<Item = &Frame<'p>> {
        std::iter::successors(self.frames.get(frame.0), |f| {
            if f.handler().is_some_and(|h| h.section == Section::Ensure) {
                return None;
            }
            f.parent.and_then(|parent| self.frames.get(parent.0))
        })
    }

    fn in_catch(&self, frame: FrameId) -> bool {
        self.enclosing(frame)
            .any(|f| f.handler().is_some_and(|h| h.section == Section::Catch))
    }

    pub(crate) fn eligible(&self, frame: FrameId, t: &Task, spends: bool) -> bool {
        !spends
            && t.block().is_none()
            && t.stage == Stage::Iteration
            && self.frame(frame).is_ok_and(|f| f.ensures())
    }

    pub(crate) fn in_grace(&self) -> bool {
        self.run_ceiling.as_ref().is_some_and(|ceiling| {
            !ceiling
                .clone()
                .graced(self.grace)
                .unwrap_or_else(|| ceiling.clone())
                .reached()
        })
    }

    pub(crate) fn graced(&self, frame: FrameId, t: &Task, spends: bool) -> bool {
        self.eligible(frame, t, spends) && self.in_grace()
    }

    pub(crate) fn held(&self, frame: FrameId, t: &Task, spends: bool) -> Held {
        Held {
            graced: self.eligible(frame, t, spends),
            capped: self.capped(frame, t),
        }
    }

    pub(crate) fn may_go_on(
        &mut self,
        wall_clock: Option<Duration>,
        frame: FrameId,
        t: &Task,
        spends: bool,
    ) -> Result<bool, IllegalTransition> {
        if self.stop_reason(frame, t, spends).is_some() || self.concluded(frame) {
            return Ok(false);
        }
        if let Some(halt) = self.ceiling_reached(wall_clock, frame, t, spends) {
            self.halt(halt)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn stop(&self, frame: FrameId) -> Option<BlockedReason> {
        self.enclosing(frame)
            .find_map(|f| f.failed.clone())
            .map(BlockedReason::RequiredTaskFailed)
            .or_else(|| self.halt.map(RunHalt::blocked))
    }

    pub(crate) fn stop_reason(
        &self,
        frame: FrameId,
        t: &Task,
        spends: bool,
    ) -> Option<BlockedReason> {
        let failed = self
            .enclosing(frame)
            .find_map(|f| f.failed.clone())
            .filter(|_| t.stage != Stage::Epilogue);
        match failed {
            Some(task) => Some(BlockedReason::RequiredTaskFailed(task)),
            None => self
                .halt
                .filter(|halt| halt.stops(spends, self.capped(frame, t)) || self.in_catch(frame))
                .map(RunHalt::blocked),
        }
    }

    pub(crate) fn task_stop(
        &self,
        frame: FrameId,
        t: &Task,
        spends: bool,
    ) -> Option<BlockedReason> {
        self.stop_reason(frame, t, spends).filter(|reason| {
            !(*reason == BlockedReason::WallClockCeiling && self.graced(frame, t, spends))
        })
    }

    pub(crate) fn concluded(&self, frame: FrameId) -> bool {
        self.enclosing(frame).any(|f| f.concluded.is_some())
    }

    /// How the plan ended, as fixed so far.
    pub(crate) fn exit(&self) -> PlanExit {
        let root = self.frames.get(ROOT.0);
        match (
            root.and_then(|root| root.concluded.as_ref()),
            root.and_then(|root| root.failed.as_ref()),
            self.halt,
        ) {
            (Some(c), _, _) => PlanExit::CompletedEarly {
                task: c.task.clone(),
                reason: c.reason.clone(),
            },
            (None, Some(task), _) => PlanExit::ShortCircuit { task: task.clone() },
            (None, None, Some(halt)) => halt.exit(),
            (None, None, None) => PlanExit::Completed,
        }
    }

    /// What an interrupted run's settled results already decided about the plan as a whole: the halt
    /// it stopped on and the early completion it concluded on. Halts first, because the live run
    /// applied them as each result settled and checked for completion only once its batch had.
    pub(crate) fn replay(
        &mut self,
        plan: &ValidPlan,
        prior: &Prior,
        early_completion: bool,
    ) -> Result<(), IllegalTransition> {
        let settled: Vec<(&Task, &TaskResult)> = prior
            .order
            .iter()
            .filter_map(|name| Some((plan.get(name)?, prior.results.get(name)?)))
            .collect();
        for name in &prior.order {
            let Some(r) = prior.results.get(name) else {
                continue;
            };
            match r.blocked {
                Some(BlockedReason::BudgetCeiling) => self.halt(RunHalt::Budget)?,
                Some(BlockedReason::WallClockCeiling) => self.halt(RunHalt::Time)?,
                Some(BlockedReason::DispatchCeiling) => self.halt(RunHalt::Dispatch)?,
                _ => {}
            }
            let Some(t) = plan.get(name) else {
                continue;
            };
            let failed = !matches!(r.status, TaskStatus::Pass | TaskStatus::NotTaken);
            if failed && t.required && t.stage == Stage::Iteration {
                self.fail(ROOT, &t.name)?;
            }
        }
        if !early_completion {
            return Ok(());
        }
        let completion = settled.iter().find_map(|(t, r)| {
            (t.stage == Stage::Iteration).then_some(())?;
            Some(Completion {
                task: t.name.clone(),
                reason: declared_completion(t, r)?,
            })
        });
        match completion {
            Some(completion) => self.complete(ROOT, completion),
            None => Ok(()),
        }
    }
}

fn missing(id: FrameId) -> IllegalTransition {
    IllegalTransition {
        machine: "frame",
        from: format!("{id:?}"),
        event: "lookup of a frame the run never opened".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use crate::deadline::RunCeiling;
    use crate::plan::exec::frame::{Frame, FrameId, FrameKind, Handler, ROOT, Settling};
    use crate::plan::exec::halt::{Overrun, RunHalt};
    use crate::plan::exec::run_ledger::RunLedger;
    use crate::plan::exec::types::{Clock, Completion, PlanExit, Prior, Settles, TaskResult};
    use crate::plan::ir::block::Section;
    use crate::plan::ir::scope::ListId;
    use crate::plan::ir::scope::tests::{agent, block, command, plan, with};
    use crate::plan::ir::{Stage, Task};
    use crate::plan::machine::{BlockedReason, PlanEvent, PlanState};
    use crucible_contract::session::TaskStatus;

    fn fresh<'a>(on_result: &'a mut dyn FnMut(&Task, &TaskResult)) -> RunLedger<'static, 'a> {
        let clock = Clock {
            started: Instant::now(),
            before: Duration::ZERO,
            queued: None,
        };
        let mut ledger =
            RunLedger::new(1.0, clock, None, Duration::ZERO, u64::MAX, None, on_result);
        ledger.plan.advance(PlanEvent::Started).unwrap();
        ledger
    }

    fn required(name: &str) -> Task {
        serde_json::from_value(command(name, &[])).unwrap()
    }

    fn fail(ledger: &mut RunLedger<'_, '_>, frame: FrameId, t: &Task) {
        ledger
            .blocked(frame, t, BlockedReason::DependencyDidNotPass, Settles::Node)
            .unwrap();
    }

    fn nested(ledger: &mut RunLedger<'_, '_>, parent: FrameId) -> FrameId {
        ledger.frames.push(Frame {
            parent: Some(parent),
            ..Frame::root()
        });
        FrameId(ledger.frames.len() - 1)
    }

    fn handler(ledger: &mut RunLedger<'static, '_>, parent: FrameId, section: Section) -> FrameId {
        let task: &'static Task = Box::leak(Box::new(
            serde_json::from_value(block("b", &[], serde_json::json!([command("a", &[])])))
                .unwrap(),
        ));
        ledger.frames.push(Frame {
            parent: Some(parent),
            list: ListId::Block {
                path: "b".into(),
                section,
            },
            kind: FrameKind::Handler(Box::new(Handler {
                section,
                settling: Settling {
                    block: task,
                    row: task.clone(),
                    settles: Settles::Node,
                    result: TaskResult::undispatched(TaskStatus::Pass, ""),
                    body: parent,
                    catch: None,
                },
            })),
            ..Frame::root()
        });
        FrameId(ledger.frames.len() - 1)
    }

    fn completion(name: &str) -> Completion {
        Completion {
            task: name.into(),
            reason: Some("done".into()),
        }
    }

    #[test]
    fn a_frame_the_run_never_opened_is_an_illegal_transition() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(&mut on_result);
        let missing = FrameId(9);
        assert_eq!(
            ledger.frame(missing).err().map(|e| e.machine),
            Some("frame")
        );
        assert!(ledger.results(missing).is_err());
        assert!(ledger.machine(missing, &"a".into()).is_err());
        assert!(
            ledger
                .blocked(
                    missing,
                    &required("a"),
                    BlockedReason::DependencyDidNotPass,
                    Settles::Node
                )
                .is_err()
        );
        assert_eq!(ledger.stop(missing), None);
        assert!(!ledger.concluded(missing));
    }

    #[test]
    fn first_stop_and_completion_precedence_hold_against_later_events_and_epilogue_overruns() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(&mut on_result);
        fail(&mut ledger, ROOT, &required("a"));
        ledger.halt(RunHalt::Time).unwrap();
        assert_eq!(ledger.halt, None);
        assert_eq!(ledger.exit(), PlanExit::ShortCircuit { task: "a".into() });
        ledger.complete(ROOT, completion("b")).unwrap();
        assert_eq!(
            ledger.exit(),
            PlanExit::CompletedEarly {
                task: "b".into(),
                reason: Some("done".into())
            }
        );

        let mut ledger = fresh(&mut on_result);
        ledger.complete(ROOT, completion("done")).unwrap();
        fail(&mut ledger, ROOT, &required("late"));
        assert_eq!(ledger.frame(ROOT).unwrap().failed, None);
        assert_eq!(ledger.plan.state(), PlanState::Concluding);

        let mut ledger = fresh(&mut on_result);
        ledger
            .overrun(
                Stage::Epilogue,
                Overrun {
                    time: true,
                    ..Overrun::default()
                },
            )
            .unwrap();
        assert_eq!(ledger.halt, None);
        ledger.halt(RunHalt::Budget).unwrap();
        fail(&mut ledger, ROOT, &required("a"));
        ledger.halt(RunHalt::Time).unwrap();
        assert_eq!(ledger.halt, Some(RunHalt::Budget));
        assert_eq!(ledger.stop_reason(ROOT, &required("t"), false), None);
        assert_eq!(
            ledger.stop_reason(ROOT, &required("t"), true),
            Some(BlockedReason::BudgetCeiling)
        );
    }

    #[test]
    fn ensure_grace_and_dispatch_ceiling_invariants_gate_only_eligible_tasks() {
        let task = |v| serde_json::from_value::<Task>(v).unwrap();
        let (tidy, pay) = (task(command("tidy", &[])), task(agent("pay", &[])));
        let nested_block = task(block("n", &[], serde_json::json!([command("x", &[])])));
        let ep = Task {
            stage: Stage::Epilogue,
            ..tidy.clone()
        };
        let mut on_result = |_: &Task, _: &TaskResult| {};

        let mut ledger = fresh(&mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let ensure = handler(&mut ledger, outer, Section::Ensure);
        let inside = nested(&mut ledger, ensure);
        let catch = handler(&mut ledger, outer, Section::Catch);
        ledger.run_ceiling = RunCeiling::after(Instant::now(), Duration::ZERO, Duration::ZERO);
        ledger.grace = Duration::from_secs(60);
        ledger.halt(RunHalt::Time).unwrap();
        assert!(
            ledger.in_grace()
                && ledger.graced(ensure, &tidy, false)
                && !ledger.eligible(ensure, &ep, false)
        );
        assert_eq!(ledger.task_stop(ensure, &tidy, false), None);
        assert_eq!(
            ledger.task_stop(inside, &tidy, false),
            Some(BlockedReason::WallClockCeiling)
        );
        ledger.grace = Duration::ZERO;
        assert!(!ledger.in_grace());
        ledger.run_ceiling = None;
        assert!(!ledger.in_grace());

        ledger.dispatch_ceiling = 2;
        assert!(ledger.fits(2) && !ledger.fits(3));
        ledger.dispatches = 2;
        assert!(ledger.fits(0) && !ledger.fits(1));
        assert!(
            !ledger.capped(ensure, &tidy)
                && !ledger.capped(ensure, &pay)
                && !ledger.capped(ROOT, &ep)
        );
        assert!(ledger.capped(ensure, &nested_block) && ledger.capped(catch, &tidy));
    }

    #[test]
    fn replay_restores_first_stop_dispatch_ceiling_and_early_completion() {
        let valid = plan(serde_json::json!([
            command("a", &[]),
            with(command("b", &[]), serde_json::json!({"required": false})),
        ]))
        .validate()
        .unwrap();
        let row = |status, blocked| TaskResult {
            blocked,
            ..TaskResult::undispatched(status, "x")
        };
        let mut on_result = |_: &Task, _: &TaskResult| {};

        for (order, results, expected_halt, expected_exit) in [
            (
                vec!["b".into(), "a".into()],
                BTreeMap::from([
                    (
                        "b".into(),
                        row(TaskStatus::Blocked, Some(BlockedReason::BudgetCeiling)),
                    ),
                    ("a".into(), row(TaskStatus::Fail, None)),
                ]),
                Some(RunHalt::Budget),
                PlanExit::BudgetExceeded,
            ),
            (
                vec!["a".into(), "b".into()],
                BTreeMap::from([
                    ("a".into(), row(TaskStatus::Fail, None)),
                    (
                        "b".into(),
                        row(TaskStatus::Blocked, Some(BlockedReason::BudgetCeiling)),
                    ),
                ]),
                None,
                PlanExit::ShortCircuit { task: "a".into() },
            ),
            (
                vec!["a".into()],
                BTreeMap::from([(
                    "a".into(),
                    row(TaskStatus::Blocked, Some(BlockedReason::DispatchCeiling)),
                )]),
                Some(RunHalt::Dispatch),
                PlanExit::DispatchesExceeded,
            ),
        ] {
            let mut ledger = fresh(&mut on_result);
            ledger
                .replay(
                    &valid,
                    &Prior {
                        order,
                        results,
                        ..Prior::default()
                    },
                    true,
                )
                .unwrap();
            assert_eq!((ledger.halt, ledger.exit()), (expected_halt, expected_exit));
        }

        let complete = TaskResult::passed(serde_json::json!({"complete": true, "reason": "done"}));
        let prior = Prior {
            order: vec!["a".into()],
            results: BTreeMap::from([("a".into(), complete)]),
            ..Prior::default()
        };
        for (honoured, exit) in [
            (
                true,
                PlanExit::CompletedEarly {
                    task: "a".into(),
                    reason: Some("done".into()),
                },
            ),
            (false, PlanExit::Completed),
        ] {
            let mut ledger = fresh(&mut on_result);
            ledger.replay(&valid, &prior, honoured).unwrap();
            assert_eq!((ledger.exit(), ledger.concluded(ROOT)), (exit, honoured));
        }
    }
    #[test]
    fn finished_frames_reuse_storage_and_cannot_be_read_after_release() {
        use crate::plan::exec::frame::{Frame, ROOT};
        use crate::plan::exec::types::Clock;
        let mut on_result =
            |_: &crate::plan::ir::Task, _: &crate::plan::exec::types::TaskResult| {};
        let mut ledger = crate::plan::exec::run_ledger::RunLedger::new(
            1.0,
            Clock {
                started: std::time::Instant::now(),
                before: std::time::Duration::ZERO,
                queued: None,
            },
            None,
            std::time::Duration::ZERO,
            10_000,
            None,
            &mut on_result,
        );
        for _ in 0..1_000 {
            let id = ledger.next_frame();
            ledger.push_frame(Frame::root());
            assert!(ledger.frame(id).is_ok());
            ledger.release_frame(id).unwrap();
            assert!(ledger.frame(id).is_err());
            assert!(ledger.release_frame(id).is_err());
            assert_eq!(ledger.active_frames().collect::<Vec<_>>(), [ROOT]);
        }
        assert_eq!(ledger.frames.len(), 2);
    }
}
