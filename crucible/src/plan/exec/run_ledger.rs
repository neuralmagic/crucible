//! What a run settles as it goes: its frames, its spend and clock, and how dispatch stopped.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::deadline::RunCeiling;
use crate::diagram::IllegalTransition;
use crate::plan::exec::dispatch::Held;
use crate::plan::exec::frame::{Frame, FrameId, Level, ROOT, Visible};
use crate::plan::exec::halt::{Overrun, RunHalt};
use crate::plan::exec::{
    Clock, Completion, PlanExit, Prior, TaskResult, declared_completion, settle,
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
}

/// What a recorded result settles: a node of the graph, whose failure can short-circuit the
/// plan, or one item of a node (a mapped instance, a revise round), whose failure folds into the
/// node's result and gates nothing by itself. Both are reported: a reader wants the row per item.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settles {
    Node,
    Item,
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
        }
    }

    pub(crate) fn frame(&self, id: FrameId) -> Result<&Frame<'p>, IllegalTransition> {
        self.frames.get(id.0).ok_or_else(|| missing(id))
    }

    pub(crate) fn frame_mut(&mut self, id: FrameId) -> Result<&mut Frame<'p>, IllegalTransition> {
        self.frames.get_mut(id.0).ok_or_else(|| missing(id))
    }

    pub(crate) fn results(
        &self,
        id: FrameId,
    ) -> Result<&BTreeMap<TaskName, TaskResult>, IllegalTransition> {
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
        Ok(std::mem::take(&mut self.frame_mut(ROOT)?.results))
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
        self.run_ceiling
            .is_some_and(|ceiling| !ceiling.graced(self.grace).unwrap_or(ceiling).reached())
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

pub(crate) fn fails_frame(frame: FrameId, status: TaskStatus) -> bool {
    if frame == ROOT {
        return !matches!(status, TaskStatus::Pass | TaskStatus::NotTaken);
    }
    fails(status)
}

pub(crate) fn fails(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Fail | TaskStatus::Transport | TaskStatus::Truncated | TaskStatus::Blocked
    )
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
    use crate::plan::exec::run_ledger::{RunLedger, Settles};
    use crate::plan::exec::{Clock, Completion, PlanExit, Prior, TaskResult};
    use crate::plan::ir::block::Section;
    use crate::plan::ir::scope::ListId;
    use crate::plan::ir::scope::tests::{agent, block, command, plan, with};
    use crate::plan::ir::{Stage, Task, TaskName};
    use crate::plan::machine::{BlockedReason, PlanEvent, PlanState};
    use crucible_contract::session::TaskStatus;

    fn clock() -> Clock {
        Clock {
            started: Instant::now(),
            before: Duration::ZERO,
        }
    }

    fn fresh<'a>(
        budget: f64,
        on_result: &'a mut dyn FnMut(&Task, &TaskResult),
    ) -> RunLedger<'static, 'a> {
        let mut ledger = RunLedger::new(
            budget,
            clock(),
            None,
            Duration::ZERO,
            u64::MAX,
            None,
            on_result,
        );
        ledger.plan.advance(PlanEvent::Started).unwrap();
        ledger
    }

    fn required(name: &str) -> Task {
        serde_json::from_value(command(name, &[])).unwrap()
    }

    fn advisory(name: &str) -> Task {
        Task {
            required: false,
            ..required(name)
        }
    }

    fn epilogue(name: &str) -> Task {
        Task {
            stage: Stage::Epilogue,
            ..required(name)
        }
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

    fn failed_on(name: &str) -> Option<BlockedReason> {
        Some(BlockedReason::RequiredTaskFailed(name.into()))
    }

    fn completion(name: &str) -> Completion {
        Completion {
            task: name.into(),
            reason: Some("done".into()),
        }
    }

    #[test]
    fn record_reports_each_row_into_its_frame_and_counts_it() {
        let mut seen = Vec::new();
        let mut on_result = |t: &Task, r: &TaskResult| seen.push((t.name.0.clone(), r.status));
        let mut ledger = fresh(1.0, &mut on_result);
        let inner = nested(&mut ledger, ROOT);
        fail(&mut ledger, ROOT, &advisory("a"));
        fail(&mut ledger, inner, &advisory("b"));
        assert_eq!(ledger.recorded, 2);
        assert!(
            ledger
                .results(ROOT)
                .unwrap()
                .contains_key(&TaskName::from("a"))
        );
        assert!(
            !ledger
                .results(ROOT)
                .unwrap()
                .contains_key(&TaskName::from("b"))
        );
        assert!(
            ledger
                .results(inner)
                .unwrap()
                .contains_key(&TaskName::from("b"))
        );
        assert_eq!(ledger.into_results().unwrap().len(), 1);
        assert_eq!(
            seen,
            [
                ("a".to_owned(), TaskStatus::Blocked),
                ("b".to_owned(), TaskStatus::Blocked)
            ]
        );
    }

    #[test]
    fn an_advisory_or_item_failure_stops_nothing() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        fail(&mut ledger, ROOT, &advisory("a"));
        ledger
            .blocked(
                ROOT,
                &required("b[x]"),
                BlockedReason::DependencyDidNotPass,
                Settles::Item,
            )
            .unwrap();
        fail(&mut ledger, ROOT, &epilogue("notify"));
        assert_eq!(ledger.stop(ROOT), None);
        assert_eq!(ledger.exit(), PlanExit::Completed);
        assert_eq!(ledger.plan.state(), PlanState::Dispatching);
    }

    #[test]
    fn a_required_root_failure_stops_the_main_graph_and_spares_the_epilogue() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        fail(&mut ledger, ROOT, &required("a"));
        fail(&mut ledger, ROOT, &required("b"));
        assert_eq!(
            ledger.stop_reason(ROOT, &required("t"), false),
            failed_on("a")
        );
        assert_eq!(ledger.stop_reason(ROOT, &epilogue("t"), true), None);
        assert_eq!(ledger.stop(ROOT), failed_on("a"));
        assert_eq!(ledger.exit(), PlanExit::ShortCircuit { task: "a".into() });
        assert_eq!(ledger.plan.state(), PlanState::Draining);
    }

    #[test]
    fn a_halt_after_a_root_failure_is_not_recorded() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        fail(&mut ledger, ROOT, &required("a"));
        ledger.halt(RunHalt::Time).unwrap();
        assert_eq!(ledger.halt, None);
        assert_eq!(ledger.stop_reason(ROOT, &epilogue("t"), true), None);
        assert_eq!(ledger.exit(), PlanExit::ShortCircuit { task: "a".into() });
    }

    #[test]
    fn a_required_root_failure_after_a_halt_does_not_stop_the_root_frame() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        ledger.halt(RunHalt::Budget).unwrap();
        fail(&mut ledger, ROOT, &required("a"));
        ledger.halt(RunHalt::Time).unwrap();
        assert_eq!(ledger.halt, Some(RunHalt::Budget));
        assert_eq!(ledger.stop_reason(ROOT, &required("t"), false), None);
        assert_eq!(
            ledger.stop_reason(ROOT, &required("t"), true),
            Some(BlockedReason::BudgetCeiling)
        );
        assert_eq!(ledger.stop(ROOT), Some(BlockedReason::BudgetCeiling));
        assert_eq!(ledger.exit(), PlanExit::BudgetExceeded);
        assert_eq!(ledger.plan.state(), PlanState::Draining);
    }

    #[test]
    fn a_failure_in_a_nested_frame_stops_that_frame_and_those_inside_it_only() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let inner = nested(&mut ledger, outer);
        let sibling = nested(&mut ledger, ROOT);
        fail(&mut ledger, outer, &required("a"));
        fail(&mut ledger, outer, &required("b"));
        for frame in [outer, inner] {
            assert_eq!(
                ledger.stop_reason(frame, &required("t"), false),
                failed_on("a")
            );
        }
        for frame in [ROOT, sibling] {
            assert_eq!(ledger.stop(frame), None);
        }
        assert_eq!(ledger.exit(), PlanExit::Completed);
        assert_eq!(ledger.plan.state(), PlanState::Dispatching);
        ledger.halt(RunHalt::Budget).unwrap();
        assert_eq!(ledger.exit(), PlanExit::BudgetExceeded);
        assert_eq!(ledger.stop(sibling), Some(BlockedReason::BudgetCeiling));
    }

    #[test]
    fn a_completion_concludes_its_frame_and_those_inside_it_only() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let inner = nested(&mut ledger, outer);
        let sibling = nested(&mut ledger, ROOT);
        ledger.complete(outer, completion("a")).unwrap();
        assert!(ledger.concluded(outer) && ledger.concluded(inner));
        assert!(!ledger.concluded(ROOT) && !ledger.concluded(sibling));
        assert_eq!(ledger.exit(), PlanExit::Completed);
        assert_eq!(ledger.plan.state(), PlanState::Dispatching);
        ledger.complete(ROOT, completion("b")).unwrap();
        assert!(ledger.concluded(sibling));
        assert_eq!(ledger.plan.state(), PlanState::Concluding);
    }

    #[test]
    fn an_early_completion_outranks_a_failure_in_the_exit() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        fail(&mut ledger, ROOT, &required("a"));
        ledger.complete(ROOT, completion("b")).unwrap();
        assert_eq!(
            ledger.exit(),
            PlanExit::CompletedEarly {
                task: "b".into(),
                reason: Some("done".into())
            }
        );
    }

    #[test]
    fn an_ensure_frame_is_stopped_by_nothing_around_it_and_a_catch_frame_by_any_halt() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let ensure = handler(&mut ledger, outer, Section::Ensure);
        let inside = nested(&mut ledger, ensure);
        let catch = handler(&mut ledger, outer, Section::Catch);
        let below_catch = nested(&mut ledger, catch);
        fail(&mut ledger, outer, &required("a"));
        ledger.complete(outer, completion("a")).unwrap();
        for frame in [ensure, inside] {
            assert_eq!(ledger.stop_reason(frame, &required("t"), true), None);
            assert_eq!(ledger.stop(frame), None);
            assert!(!ledger.concluded(frame));
        }
        for frame in [catch, below_catch] {
            assert_eq!(
                ledger.stop_reason(frame, &required("t"), false),
                failed_on("a")
            );
            assert!(ledger.concluded(frame));
        }

        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let ensure = handler(&mut ledger, outer, Section::Ensure);
        let catch = handler(&mut ledger, outer, Section::Catch);
        let below_catch = nested(&mut ledger, catch);
        ledger.halt(RunHalt::Budget).unwrap();
        for frame in [catch, below_catch] {
            assert_eq!(
                ledger.stop_reason(frame, &required("t"), false),
                Some(BlockedReason::BudgetCeiling),
                "the cost ceiling blocks every catch task"
            );
        }
        assert_eq!(ledger.stop_reason(ensure, &required("t"), false), None);
        assert_eq!(
            ledger.stop_reason(ensure, &required("t"), true),
            Some(BlockedReason::BudgetCeiling)
        );
        assert_eq!(ledger.stop_reason(outer, &required("t"), false), None);
    }

    #[test]
    fn the_ensure_grace_exempts_only_a_task_directly_in_ensure_that_cannot_spend() {
        let task = |v| serde_json::from_value::<Task>(v).unwrap();
        let (tidy, pay) = (task(command("tidy", &[])), task(agent("pay", &[])));
        let nested_block = task(block("n", &[], serde_json::json!([command("x", &[])])));
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let ensure = handler(&mut ledger, outer, Section::Ensure);
        let inside = nested(&mut ledger, ensure);
        let catch = handler(&mut ledger, outer, Section::Catch);
        ledger.run_ceiling = RunCeiling::after(Instant::now(), Duration::ZERO, Duration::ZERO);
        ledger.grace = Duration::from_secs(60);
        ledger.halt(RunHalt::Time).unwrap();
        let wall = Some(BlockedReason::WallClockCeiling);
        assert!(ledger.in_grace());
        assert_eq!(ledger.task_stop(ensure, &tidy, false), None);
        assert!(ledger.graced(ensure, &tidy, false));
        assert_eq!(ledger.task_stop(ensure, &pay, true), wall);
        assert_eq!(ledger.task_stop(ensure, &nested_block, false), wall);
        assert_eq!(ledger.task_stop(inside, &tidy, false), wall);
        assert_eq!(ledger.task_stop(catch, &tidy, false), wall);
        assert_eq!(ledger.task_stop(outer, &tidy, false), wall);
        let report = Task {
            stage: Stage::Epilogue,
            ..tidy.clone()
        };
        assert!(!ledger.eligible(ensure, &report, false));
        ledger.grace = Duration::ZERO;
        assert!(!ledger.in_grace());
        assert_eq!(ledger.task_stop(ensure, &tidy, false), wall);
        ledger.run_ceiling = None;
        assert!(!ledger.in_grace(), "no ceiling, no grace");
    }

    #[test]
    fn a_required_failure_in_an_ensure_frame_stops_nothing() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let ensure = handler(&mut ledger, outer, Section::Ensure);
        let catch = handler(&mut ledger, outer, Section::Catch);
        fail(&mut ledger, ensure, &required("tidy"));
        fail(&mut ledger, catch, &required("undo"));
        assert_eq!(ledger.frame(ensure).unwrap().failed, None);
        assert_eq!(ledger.stop(ensure), None);
        assert_eq!(ledger.stop(catch), failed_on("undo"));
        assert_eq!(ledger.stop(outer), None);
    }

    #[test]
    fn a_root_failure_after_the_root_concluded_changes_nothing() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        ledger.complete(ROOT, completion("done")).unwrap();
        fail(&mut ledger, ROOT, &required("late"));
        assert_eq!(ledger.frame(ROOT).unwrap().failed, None);
        assert_eq!(ledger.plan.state(), PlanState::Concluding);
        assert_eq!(
            ledger.exit(),
            PlanExit::CompletedEarly {
                task: "done".into(),
                reason: Some("done".into())
            }
        );
    }

    #[test]
    fn a_frame_the_run_never_opened_is_an_illegal_transition() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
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
                    &advisory("a"),
                    BlockedReason::DependencyDidNotPass,
                    Settles::Node
                )
                .is_err()
        );
        assert_eq!(ledger.stop(missing), None);
        assert!(!ledger.concluded(missing));
    }

    #[test]
    fn the_cost_ceiling_holds_only_what_can_spend_and_the_clock_holds_everything() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let t = required("t");
        assert_eq!(ledger.ceiling_reached(None, ROOT, &t, true), None);
        ledger.spent = 1.0;
        assert_eq!(
            ledger.ceiling_reached(None, ROOT, &t, true),
            Some(RunHalt::Budget)
        );
        assert_eq!(ledger.ceiling_reached(None, ROOT, &t, false), None);
        assert_eq!(
            ledger.ceiling_reached(Some(Duration::ZERO), ROOT, &t, false),
            Some(RunHalt::Time)
        );
    }

    #[test]
    fn the_dispatch_ceiling_stops_all_but_ensure_and_epilogue_tasks() {
        let task = |v| serde_json::from_value::<Task>(v).unwrap();
        let (tidy, pay) = (task(command("tidy", &[])), task(agent("pay", &[])));
        let nested_block = task(block("n", &[], serde_json::json!([command("x", &[])])));
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let outer = nested(&mut ledger, ROOT);
        let ensure = handler(&mut ledger, outer, Section::Ensure);
        let inside = nested(&mut ledger, ensure);
        let catch = handler(&mut ledger, outer, Section::Catch);
        ledger.dispatch_ceiling = 2;
        assert!(ledger.fits(2) && !ledger.fits(3));
        assert_eq!(ledger.ceiling_reached(None, ROOT, &tidy, false), None);
        ledger.dispatches = 2;
        assert!(ledger.fits(0) && !ledger.fits(1));
        assert_eq!(
            ledger.ceiling_reached(None, ROOT, &tidy, false),
            Some(RunHalt::Dispatch)
        );
        assert_eq!(ledger.ceiling_reached(None, ensure, &pay, true), None);
        assert_eq!(
            ledger.ceiling_reached(None, ensure, &nested_block, false),
            Some(RunHalt::Dispatch)
        );
        ledger
            .overrun(
                Stage::Iteration,
                Overrun {
                    dispatch: true,
                    ..Overrun::default()
                },
            )
            .unwrap();
        assert_eq!(ledger.halt, Some(RunHalt::Dispatch));
        assert_eq!(ledger.exit(), PlanExit::DispatchesExceeded);
        let reached = Some(BlockedReason::DispatchCeiling);
        assert!(!ledger.capped(ensure, &tidy) && !ledger.capped(ensure, &pay));
        assert!(!ledger.capped(ROOT, &epilogue("notify")));
        assert_eq!(ledger.task_stop(ensure, &tidy, false), None);
        assert_eq!(ledger.task_stop(ensure, &pay, true), None);
        assert_eq!(ledger.task_stop(ROOT, &epilogue("notify"), false), None);
        assert_eq!(ledger.task_stop(ensure, &nested_block, false), reached);
        assert_eq!(ledger.task_stop(inside, &tidy, false), reached);
        assert_eq!(ledger.task_stop(catch, &tidy, false), reached);
        assert_eq!(ledger.task_stop(outer, &tidy, false), reached);
        assert_eq!(ledger.task_stop(ROOT, &tidy, false), reached);
    }

    #[test]
    fn an_epilogue_attempt_past_the_clock_does_not_halt_the_run() {
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        let killed = Overrun {
            time: true,
            ..Overrun::default()
        };
        ledger.overrun(Stage::Epilogue, killed).unwrap();
        assert_eq!(ledger.halt, None);
        ledger.overrun(Stage::Iteration, killed).unwrap();
        assert_eq!(ledger.halt, Some(RunHalt::Time));
    }

    #[test]
    fn replay_restores_a_stop_on_the_dispatch_ceiling() {
        let valid = plan(serde_json::json!([command("a", &[])]))
            .validate()
            .unwrap();
        let prior = Prior {
            results: BTreeMap::from([(
                "a".into(),
                TaskResult {
                    blocked: Some(BlockedReason::DispatchCeiling),
                    ..TaskResult::undispatched(TaskStatus::Blocked, "dispatch ceiling reached")
                },
            )]),
            order: vec!["a".into()],
            ..Prior::default()
        };
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        ledger.replay(&valid, &prior, false).unwrap();
        assert_eq!(ledger.halt, Some(RunHalt::Dispatch));
        assert_eq!(ledger.exit(), PlanExit::DispatchesExceeded);
    }

    #[test]
    fn replay_restores_the_first_stop_and_the_completion_a_prior_run_settled() {
        let valid = plan(serde_json::json!([
            command("a", &[]),
            with(command("b", &[]), serde_json::json!({"required": false})),
        ]))
        .validate()
        .unwrap();
        let row = |status, blocked: Option<BlockedReason>| TaskResult {
            blocked,
            ..TaskResult::undispatched(status, "x")
        };
        let prior = Prior {
            results: BTreeMap::from([
                (
                    "b".into(),
                    row(TaskStatus::Blocked, Some(BlockedReason::BudgetCeiling)),
                ),
                ("a".into(), row(TaskStatus::Fail, None)),
            ]),
            order: vec!["b".into(), "a".into()],
            ..Prior::default()
        };
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        ledger.replay(&valid, &prior, true).unwrap();
        assert_eq!(ledger.halt, Some(RunHalt::Budget));
        assert_eq!(ledger.stop(ROOT), Some(BlockedReason::BudgetCeiling));
        assert_eq!(ledger.exit(), PlanExit::BudgetExceeded);

        let prior = Prior {
            order: vec!["a".into(), "b".into()],
            results: BTreeMap::from([
                ("a".into(), row(TaskStatus::Fail, None)),
                (
                    "b".into(),
                    row(TaskStatus::Blocked, Some(BlockedReason::BudgetCeiling)),
                ),
            ]),
            ..Prior::default()
        };
        let mut on_result = |_: &Task, _: &TaskResult| {};
        let mut ledger = fresh(1.0, &mut on_result);
        ledger.replay(&valid, &prior, true).unwrap();
        assert_eq!(ledger.halt, None);
        assert_eq!(ledger.exit(), PlanExit::ShortCircuit { task: "a".into() });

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
            let mut on_result = |_: &Task, _: &TaskResult| {};
            let mut ledger = fresh(1.0, &mut on_result);
            ledger.replay(&valid, &prior, honoured).unwrap();
            assert_eq!(ledger.exit(), exit);
            assert_eq!(ledger.concluded(ROOT), honoured);
        }
    }
}
