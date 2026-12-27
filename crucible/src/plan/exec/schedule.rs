//! The scan that walks a run's frames depth first and dispatches what is ready.

mod continuous;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::attempt::BatchItem;
use crate::plan::exec::block;
use crate::plan::exec::dispatch::{Exempt, run_batch_with_retries, run_one, settle_result};
use crate::plan::exec::engine_settled::{decide_from_output, reduce_top_k, settles_in_engine};
use crate::plan::exec::fanout::{dispatch_node, per_element_deps, settle_stopped};
use crate::plan::exec::frame::{
    FrameId, Opened, ROOT, Unit, open_decision, poll_decision, settled_event,
};
use crate::plan::exec::halt::{Overrun, RunHalt};
use crate::plan::exec::handler;
use crate::plan::exec::inputs::{file_producers, inputs_for, note_unparsed, route_files};
use crate::plan::exec::revise;
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::types::{
    ExecCfg, Prepared, Settles, TaskResult, Walk, completion_among, dependencies_allow,
    measured_failure, not_taken,
};
use crate::plan::ir::block::Section;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{
    Decider, FILES_INPUT, ReviseLoop, Stage, Task, TaskKind, TaskName, ValidPlan,
    declared_questions,
};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::{Staged, TaskRunner};
use crucible_contract::decision_request::RunEvidence;
use crucible_contract::session::TaskStatus;

/// One run's plan and settings, with the revise loops its scan treats as one unit.
pub(crate) struct Schedule<'p, 'c> {
    pub(crate) plan: &'p ValidPlan,
    pub(crate) cfg: ExecCfg<'c>,
    runnable: BTreeSet<String>,
    lists: BTreeMap<ListId, Vec<&'p Task>>,
    loop_of: BTreeMap<String, ReviseLoop<'p>>,
}

impl<'p> block::Walker<'p> for Schedule<'p, '_> {
    fn plan(&self) -> &'p ValidPlan {
        self.plan
    }

    fn cfg(&self) -> ExecCfg<'_> {
        self.cfg
    }

    fn walk(
        &self,
        f: FrameId,
        ledger: &mut RunLedger<'p, '_>,
        dispatch: &mut Vec<Unit<'p>>,
    ) -> Result<Walk, IllegalTransition> {
        Schedule::walk(self, f, ledger, dispatch)
    }
}

impl<'p, 'c> Schedule<'p, 'c> {
    pub(crate) fn new(plan: &'p ValidPlan, cfg: ExecCfg<'c>, runnable: BTreeSet<String>) -> Self {
        let mut loop_of = BTreeMap::new();
        let blocks = plan
            .walk()
            .into_iter()
            .filter(|p| p.task.block().is_some())
            .flat_map(|p| {
                let prefix = format!("{}/", p.path);
                let path = p.path;
                [Section::Task, Section::Catch, Section::Ensure].map(move |section| {
                    (
                        ListId::Block {
                            path: path.clone(),
                            section,
                        },
                        prefix.clone(),
                    )
                })
            });
        for (list, prefix) in std::iter::once((ListId::Root, String::new())).chain(blocks) {
            let path = |t: &Task| format!("{prefix}{}", t.name);
            for l in plan.revise_loops_in(&list) {
                if !l.body.iter().all(|t| runnable.contains(&path(t))) {
                    continue;
                }
                for t in &l.body {
                    loop_of.insert(path(t), l.clone());
                }
            }
        }
        let mut ids = BTreeSet::from([ListId::Root]);
        for p in plan.walk().into_iter().filter(|p| p.task.block().is_some()) {
            for section in [Section::Task, Section::Catch, Section::Ensure] {
                ids.insert(ListId::Block {
                    path: p.path.clone(),
                    section,
                });
            }
        }
        let lists = ids
            .into_iter()
            .map(|id| {
                let tasks = plan.topo_of(&id).collect();
                (id, tasks)
            })
            .collect();
        Schedule {
            lists,
            plan,
            cfg,
            runnable,
            loop_of,
        }
    }

    fn loop_at(&self, f: FrameId, t: &Task, ledger: &RunLedger<'p, '_>) -> Option<&ReviseLoop<'p>> {
        let frame = ledger.frame(f).ok()?;
        self.loop_of.get(&frame.template(&t.name))
    }

    fn unit_spends(&self, f: FrameId, t: &Task, ledger: &RunLedger<'p, '_>) -> bool {
        self.loop_at(f, t, ledger)
            .map_or(t.task.spends(), |body| body.spends())
    }

    fn stopped(&self, f: FrameId, t: &Task, ledger: &RunLedger<'p, '_>) -> Option<BlockedReason> {
        match self.loop_at(f, t, ledger) {
            Some(body) => ledger.stop_reason(f, t, body.spends()),
            None => ledger.task_stop(f, t, t.task.spends()),
        }
    }

    pub(crate) fn run(
        &self,
        runner: &mut dyn TaskRunner,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<(), IllegalTransition> {
        // Readiness scan: repeated topo passes. Each pass settles everything decidable
        // without dispatch (halt-blocked, skipped, dep-failed, over-budget), then dispatches
        // the first ready task and restarts, or, when the first ready task is
        // isolation-marked, the whole simultaneously-ready isolated set as one batch. For a
        // plan with no isolated tasks this reproduces the serial topo walk exactly.
        loop {
            if self.cfg.stop_requested() {
                ledger.interrupted = true;
                break;
            }
            let settled_before = ledger.recorded;
            let mut dispatch: Vec<Unit<'p>> = Vec::new();
            self.walk(ROOT, ledger, &mut dispatch)?;
            dispatch.retain(|(f, t)| self.stopped(*f, t, ledger).is_none());
            if self.cfg.stop_requested() {
                ledger.interrupted = true;
                break;
            }
            if let Some(interval) = self.poll_parked(ledger, dispatch.is_empty(), settled_before)? {
                let action = match self.cfg.park {
                    Some(hook) => {
                        let waiting: Vec<TaskName> = ledger
                            .frames
                            .iter()
                            .flat_map(|frame| frame.parked.keys().cloned())
                            .collect();
                        hook.on_park(crate::plan::exec::types::ParkEvent {
                            waiting_tasks: &waiting,
                            poll_interval: interval,
                        })
                    }
                    None => crate::plan::exec::types::ParkAction::Sleep(interval),
                };
                match action {
                    crate::plan::exec::types::ParkAction::Sleep(d) => {
                        // Every runnable task waits on a request: wait for the next poll.
                        std::thread::sleep(d);
                        continue;
                    }
                    crate::plan::exec::types::ParkAction::Hibernate => {
                        ledger.interrupted = true;
                        break;
                    }
                }
            }
            let Some(&(f, first)) = dispatch.first() else {
                if ledger.recorded > settled_before {
                    continue;
                }
                // Nothing dispatchable and nothing left to settle: done.
                break;
            };
            if let Some(body) = self.loop_at(f, first, ledger) {
                revise::run(self.plan, self.cfg, f, body, runner, ledger)?;
                continue;
            }
            if self.continuous(&dispatch, runner, ledger)? {
                runner.keep_worktrees(&live_worktrees(ledger, self.cfg.prior));
                continue;
            }
            if self.dispatch(&dispatch, runner, ledger)? {
                self.conclude(&dispatch, ledger)?;
            }
            runner.keep_worktrees(&live_worktrees(ledger, self.cfg.prior));
        }
        let prior = ledger.interrupted.then_some(self.cfg.prior).flatten();
        runner.keep_worktrees(&live_worktrees(ledger, prior));
        Ok(())
    }

    pub(crate) fn walk(
        &self,
        f: FrameId,
        ledger: &mut RunLedger<'p, '_>,
        dispatch: &mut Vec<Unit<'p>>,
    ) -> Result<Walk, IllegalTransition> {
        let list = ledger.frame(f)?.list.clone();
        for &t in self.lists.get(&list).into_iter().flatten() {
            if self.visit(f, t, ledger, dispatch)? == Walk::Stop {
                return Ok(Walk::Stop);
            }
        }
        Ok(Walk::On)
    }

    fn visit(
        &self,
        f: FrameId,
        t: &'p Task,
        ledger: &mut RunLedger<'p, '_>,
        dispatch: &mut Vec<Unit<'p>>,
    ) -> Result<Walk, IllegalTransition> {
        let (plan, cfg) = (self.plan, self.cfg);
        let frame = ledger.frame(f)?;
        if frame.results.contains_key(&t.name) || frame.parked.contains_key(&t.name) {
            return Ok(Walk::On);
        }
        if frame.open.contains_key(&t.name) {
            return block::enter(self, f, t, ledger, dispatch);
        }
        if t.block().is_some() && block::resumed(self.cfg, f, t, ledger)? {
            return block::reenter(self, f, t, ledger, dispatch);
        }
        let concluded = ledger.concluded(f);
        if concluded && t.stage == Stage::Iteration {
            return Ok(Walk::On);
        }
        // An epilogue observes the settled main graph. Declaration order is not an
        // ordering primitive, so an independent epilogue task must not race ahead of it.
        if t.stage == Stage::Epilogue && self.main_graph_open(f, concluded, ledger)? {
            return Ok(Walk::On);
        }
        let spends = self.unit_spends(f, t, ledger);
        if let Some(reason) = self.stopped(f, t, ledger) {
            settle_stopped(f, t, &reason, ledger)?;
            return Ok(Walk::On);
        }
        if !self.runnable.contains(&ledger.frame(f)?.template(&t.name)) {
            let r = TaskResult::undispatched(TaskStatus::Skipped, "unrunnable on this substrate");
            ledger.record(f, t, r, TaskEvent::Unrunnable, Settles::Node)?;
            return Ok(Walk::On);
        }
        let revise = self.loop_at(f, t, ledger);
        let results = ledger.results(f)?;
        if let Some(body) = revise {
            // An interrupted run can have settled some of a loop's final rows and not the
            // rest, so the loop is entered at its first unsettled task.
            let ready = body
                .body
                .iter()
                .find(|b| !results.contains_key(&b.name))
                .is_some_and(|first| first.name == t.name)
                && body.body.iter().all(|b| {
                    b.depends_on
                        .iter()
                        .all(|d| body.contains(d) || results.contains_key(d))
                });
            if !ready {
                return Ok(Walk::On);
            }
            if dispatch.is_empty() {
                dispatch.push((f, t));
            }
            return Ok(Walk::Stop);
        }
        if t.depends_on.iter().any(|d| !results.contains_key(d)) {
            return Ok(Walk::On);
        }
        let per_element = match t.over {
            Some(_) => per_element_deps(&ledger.visible(plan, f)?, t),
            None => BTreeSet::new(),
        };
        let results = ledger.results(f)?;
        if let Some((event, note)) = not_taken(t, results, &per_element) {
            let r = TaskResult::undispatched(TaskStatus::NotTaken, note);
            ledger.record(f, t, r, event, Settles::Node)?;
            return Ok(Walk::On);
        }
        if !dependencies_allow(t, results, &per_element) {
            // Nothing runs on top of a failure (or a skip): advisory failures gate
            // their dependents even though they never gate validity.
            ledger.blocked(f, t, BlockedReason::DependencyDidNotPass, Settles::Node)?;
            return Ok(Walk::On);
        }
        if let Some(halt) = ledger.ceiling_reached(cfg.wall_clock, f, t, spends)
            && !(halt == RunHalt::Dispatch
                && cfg.prior.is_some_and(|prior| {
                    let path = frame.path(&t.name);
                    prior.child_holds.contains_key(&path)
                        || (t.over.is_some()
                            && prior
                                .child_holds
                                .keys()
                                .any(|key| key.is_instance_of(&path)))
                }))
        {
            ledger.halt(halt)?;
            if !(halt == RunHalt::Time && ledger.graced(f, t, spends)) {
                ledger.blocked(f, t, halt.blocked(), Settles::Node)?;
                return Ok(Walk::On);
            }
        }
        if t.block().is_some() {
            if !dispatch.is_empty() && !(f == ROOT && t.independent_loop()) {
                return Ok(Walk::Stop);
            }
            return block::open(self, f, t, ledger, dispatch);
        }
        if let TaskKind::Route {
            questions,
            decider: Decider::Human { review },
        } = &t.task
        {
            ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
            ledger.count_dispatch();
            let run = RunEvidence {
                spent_usd: ledger.spent,
                elapsed_secs: ledger.clock.elapsed().as_secs(),
                max_cost_usd: ledger.budget,
                max_time_secs: cfg.wall_clock.map(|d| d.as_secs()),
            };
            let visible = ledger.visible(plan, f)?;
            let results = ledger.results(f)?;
            let producers = file_producers(&visible, t, results, cfg.files, &ledger.rows, &[]);
            let inputs = inputs_for(&visible, t, results, &producers);
            match open_decision(
                &visible,
                t,
                questions,
                review.as_deref(),
                results,
                &inputs,
                run,
                &ledger.clock,
                cfg,
            ) {
                Opened::Parked(p) => {
                    ledger.frame_mut(f)?.parked.insert(t.name.clone(), p);
                }
                Opened::Settled(r) => {
                    let event = settled_event(&r);
                    ledger.record(f, t, r, event, Settles::Node)?;
                }
            }
            return Ok(Walk::On);
        }
        let worktree = ledger.frame(f)?.worktree.as_ref();
        let isolated = ledger.frame(f)?.isolated(t)
            || worktree.is_some()
            || matches!(t.task, TaskKind::Call { .. });
        if worktree.is_some() && !dispatch.is_empty() {
            let mut shared = false;
            for (g, _) in dispatch.iter() {
                shared |= ledger.frame(*g)?.worktree.as_ref() == worktree;
            }
            if shared {
                // One block execution's worktree runs one task at a time.
                return Ok(Walk::On);
            }
        }
        if dispatch.is_empty() {
            dispatch.push((f, t));
            if t.over.is_some() {
                // A mapped task is dispatched alone: its own instances are the batch.
                return Ok(Walk::Stop);
            }
            if !isolated {
                // Serial task: dispatch it alone, in strict topo position.
                return Ok(Walk::Stop);
            }
            // Isolated: keep scanning for other ready isolated tasks to batch.
        } else if isolated && t.over.is_none() {
            dispatch.push((f, t));
        } else {
            // A serial task is a barrier after the ready isolated prefix.
            // So is a mapped node: its own instances are its batch.
            return Ok(Walk::Stop);
        }
        Ok(Walk::On)
    }

    fn main_graph_open(
        &self,
        f: FrameId,
        concluded: bool,
        ledger: &RunLedger<'p, '_>,
    ) -> Result<bool, IllegalTransition> {
        let frame = ledger.frame(f)?;
        for main in self.plan.topo_of(&frame.list) {
            if main.stage != Stage::Iteration || frame.results.contains_key(&main.name) {
                continue;
            }
            let begun = frame.open.contains_key(&main.name)
                || (main.block().is_some() && block::resumed(self.cfg, f, main, ledger)?);
            if !concluded || begun {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn poll_parked(
        &self,
        ledger: &mut RunLedger<'p, '_>,
        idle: bool,
        settled_before: usize,
    ) -> Result<Option<Duration>, IllegalTransition> {
        let parked =
            |ledger: &RunLedger<'_, '_>| ledger.frames.iter().any(|frame| !frame.parked.is_empty());
        if !parked(ledger) {
            return Ok(None);
        }
        // A run that halted, or whose wall-clock ceiling fell while a request was open, fails
        // the waiting routes rather than answering them.
        if ledger.clock.past(self.cfg.wall_clock) {
            ledger.halt(RunHalt::Time)?;
        }
        let interval = self
            .cfg
            .decisions
            .map_or(Duration::from_secs(2), |desk| desk.interval());
        let active: Vec<_> = ledger.active_frames().collect();
        for f in active {
            let names: Vec<TaskName> = ledger.frame(f)?.parked.keys().cloned().collect();
            for name in names {
                let Some(t) = ledger.frame(f)?.task(self.plan, &name) else {
                    continue;
                };
                let graced = ledger.graced(f, t, t.task.spends());
                let stop = ledger.stop(f).filter(|r| match r {
                    BlockedReason::WallClockCeiling => !graced,
                    BlockedReason::DispatchCeiling => false,
                    _ => true,
                });
                let settled = match stop {
                    // The route is in flight, so it settles as a failure naming the halt, as
                    // an attempt the ceiling terminates does.
                    Some(reason) => Some((
                        measured_failure(format!("{reason} while the decision request was open")),
                        TaskEvent::Failed,
                    )),
                    None => poll_decision(t, &mut ledger.frame_mut(f)?.parked, self.cfg, interval)
                        .map(|r| {
                            let event = settled_event(&r);
                            (r, event)
                        }),
                };
                if let Some((r, event)) = settled {
                    ledger.frame_mut(f)?.parked.remove(&name);
                    ledger.record(f, t, r, event, Settles::Node)?;
                }
            }
        }
        let waiting = idle && ledger.recorded == settled_before && parked(ledger);
        Ok(waiting.then_some(interval))
    }

    fn dispatch(
        &self,
        dispatch: &[Unit<'p>],
        runner: &mut dyn TaskRunner,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<bool, IllegalTransition> {
        let (plan, cfg) = (self.plan, self.cfg);
        // Every dispatched task is staged, in its own right and with its own ancestors: batched
        // isolated tasks do not share an ancestor set, and a task with no producers still has to
        // say so, or the previous dispatch's inputs are still lying there when it runs.
        //
        // A settled entry's `files` key is read off this list, so the list is built first.
        let mut prepared: Vec<Prepared> = Vec::with_capacity(dispatch.len());
        for &(f, t) in dispatch {
            let p = handler::prepare(plan, cfg, f, t, ledger.results(f)?, Vec::new(), ledger)?;
            let staged: Vec<&Staged> = p.producers.iter().collect();
            if let Err(why) = runner.stage(&ledger.frame(f)?.named(t), &staged) {
                ledger.blocked(f, t, BlockedReason::StagingRefused(why), Settles::Node)?;
                return Ok(false);
            }
            prepared.push(p);
        }

        let mut prepared = prepared.into_iter();
        match dispatch {
            [(f, node)] if node.over.is_some() => dispatch_node(
                &ledger.visible(plan, *f)?,
                cfg,
                *f,
                node,
                prepared.next().unwrap_or_default(),
                runner,
                ledger,
            ),
            [(f, t)] => {
                let Prepared { producers, inputs } = prepared.next().unwrap_or_default();
                self.dispatch_one(*f, t, producers, inputs, runner, ledger)?;
                Ok(true)
            }
            _ => {
                // A concurrent batch of independent isolated tasks; results are recorded in
                // declaration order regardless of completion order, so the event stream
                // stays deterministic.
                let mut runs: Vec<Task> = Vec::with_capacity(dispatch.len());
                let mut exempt = Exempt::default();
                for &(f, t) in dispatch {
                    let run = ledger.frame(f)?.named(t).into_owned();
                    exempt.hold(&run.name, ledger.held(f, t, t.task.spends()));
                    runs.push(run);
                }
                let batch: Vec<BatchItem<'_>> = runs
                    .iter()
                    .zip(prepared)
                    .map(|(run, p)| BatchItem {
                        task: run,
                        attempt: 1,
                        inputs: p.inputs,
                    })
                    .collect();
                let (batch_results, overrun) =
                    run_batch_with_retries(batch, cfg, runner, ledger, &exempt);
                let stage = dispatch.first().map_or(Stage::Iteration, |(_, t)| t.stage);
                ledger.overrun(stage, overrun)?;
                for ((f, t), (run, mut result, mut event)) in dispatch.iter().zip(batch_results) {
                    if result.attempts > 0 {
                        ledger
                            .machine(*f, &t.name)?
                            .advance(TaskEvent::Dispatched)?;
                        settle_result(runner, run, &mut result, &mut event);
                    }
                    ledger.record(*f, t, result, event, Settles::Node)?;
                }
                Ok(true)
            }
        }
    }

    fn dispatch_one(
        &self,
        f: FrameId,
        t: &Task,
        producers: Vec<Staged>,
        mut inputs: BTreeMap<TaskName, Value>,
        runner: &mut dyn TaskRunner,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<(), IllegalTransition> {
        let cfg = self.cfg;
        let visible = ledger.visible(self.plan, f)?;
        let read_as = |d: &TaskName| visible.read_as(d);
        let unparsed = match route_files(t, &read_as, &producers, cfg.files) {
            Some((files, unparsed)) => {
                inputs.insert(TaskName::reserved(FILES_INPUT), files);
                unparsed
            }
            None => Vec::new(),
        };
        let run = ledger.frame(f)?.named(t);
        let (result, event, overrun) = match &t.task {
            TaskKind::Block(_) => {
                ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
                let note = format!(
                    "{} is a block, which runs as frames and never dispatches",
                    run.name
                );
                (
                    measured_failure(note),
                    TaskEvent::Failed,
                    Overrun::default(),
                )
            }
            TaskKind::TopK { k, direction } => {
                ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
                let reduced = reduce_top_k(&inputs, *k, *direction);
                let event = if reduced.status == TaskStatus::Pass {
                    TaskEvent::Passed
                } else {
                    TaskEvent::Failed
                };
                (reduced, event, Overrun::default())
            }
            TaskKind::Route {
                questions,
                decider: Decider::Output { task: source },
            } => {
                ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
                let decided = match declared_questions(&t.name, questions) {
                    Ok(questions) => decide_from_output(&inputs, &questions, source),
                    Err(e) => measured_failure(e.to_string()),
                };
                let event = if decided.status == TaskStatus::Pass {
                    TaskEvent::Passed
                } else {
                    TaskEvent::Failed
                };
                (decided, event, Overrun::default())
            }
            TaskKind::Route {
                decider: Decider::Model { .. } | Decider::Human { .. },
                ..
            }
            | TaskKind::Agent { .. }
            | TaskKind::Command { .. }
            | TaskKind::Evaluate { .. }
            | TaskKind::Report { .. }
            | TaskKind::Call { .. } => {
                let held = ledger.held(f, t, t.task.spends());
                let dispatched = run_one(&run, inputs, cfg, runner, ledger, held);
                if dispatched.0.attempts > 0 {
                    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
                }
                dispatched
            }
        };
        let mut result = result;
        let mut event = event;
        note_unparsed(&mut result, &unparsed);
        ledger.overrun(t.stage, overrun)?;
        let engine_settled = settles_in_engine(&t.task);
        if engine_settled {
            ledger.count_dispatch();
        }
        if engine_settled || result.attempts > 0 {
            settle_result(runner, &run, &mut result, &mut event);
        }
        ledger.record(f, t, result, event, Settles::Node)
    }

    fn conclude(
        &self,
        dispatch: &[Unit<'p>],
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<(), IllegalTransition> {
        if !self.cfg.early_completion {
            return Ok(());
        }
        for &(f, t) in dispatch.iter().filter(|(_, t)| t.stage == Stage::Iteration) {
            if ledger.concluded(f) {
                continue;
            }
            let results = ledger.results(f)?;
            let mut settled_now: Vec<(&Task, &TaskName)> = Vec::new();
            if t.over.is_some() {
                settled_now.extend(
                    results
                        .keys()
                        .filter(|n| n.is_instance_of(&t.name))
                        .map(|n| (t, n)),
                );
            }
            settled_now.push((t, &t.name));
            if let Some(completion) = completion_among(results, &settled_now) {
                ledger.complete(f, completion)?;
            }
        }
        Ok(())
    }
}

/// The block executions some open frame still runs in, plus any unsettled execution from an
/// interrupted run that the walk has not reentered yet.
fn live_worktrees(
    ledger: &RunLedger<'_, '_>,
    prior: Option<&crate::plan::exec::types::Prior>,
) -> BTreeSet<String> {
    let mut live: BTreeSet<String> = ledger
        .active_frames()
        .filter_map(|f| ledger.frame(f).ok()?.worktree.clone())
        .collect();
    if let Some(prior) = prior {
        for frame in prior.frames.keys() {
            let exec = match frame.0.rsplit_once("[round-") {
                Some((base, rest))
                    if rest.strip_suffix(']').is_some_and(|n| {
                        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                    }) =>
                {
                    TaskName(base.to_owned())
                }
                _ => frame.clone(),
            };
            if !ledger.rows.contains(&exec) && !prior.results.contains_key(&exec) {
                live.insert(exec.0);
            }
        }
        for exec in &prior.worktrees {
            if !ledger.rows.contains(exec) && !prior.results.contains_key(exec) {
                live.insert(exec.0.clone());
            }
        }
    }
    live
}
