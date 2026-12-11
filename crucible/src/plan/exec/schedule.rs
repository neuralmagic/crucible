//! The scan that walks a run's frames depth first and dispatches what is ready.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::attempt::BatchItem;
use crate::plan::exec::dispatch::{Exempt, Held, run_batch_with_retries, run_one};
use crate::plan::exec::fanout::{dispatch_node, per_element_deps, settle_stopped};
use crate::plan::exec::frame::{
    FrameId, Opened, ROOT, decision_failed, open_decision, poll_decision, settled_event,
};
use crate::plan::exec::halt::{Overrun, RunHalt};
use crate::plan::exec::inputs::{file_producers, inputs_for, note_unparsed, route_files};
use crate::plan::exec::run_ledger::{RunLedger, Settles};
use crate::plan::exec::{
    ExecCfg, TaskResult, completion_among, decide_from_output, dependencies_allow,
    measured_failure, not_taken, reduce_top_k,
};
use crate::plan::exec::{block, handler, revise};
use crate::plan::ir::block::Section;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{
    Decider, FILES_INPUT, OUTCOME_INPUT, ReviseLoop, Stage, Task, TaskKind, TaskName, ValidPlan,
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
    loop_of: BTreeMap<String, ReviseLoop<'p>>,
}

/// What a dispatched task is handed besides itself: the producers staged for it and its inputs.
#[derive(Default)]
pub(crate) struct Prepared {
    pub(crate) producers: Vec<Staged>,
    pub(crate) inputs: BTreeMap<TaskName, Value>,
}

/// Whether the walk goes on past the task it reached.
#[derive(PartialEq, Eq)]
pub(crate) enum Walk {
    On,
    Stop,
}

pub(crate) type Unit<'p> = (FrameId, &'p Task);

impl<'p, 'c> Schedule<'p, 'c> {
    pub(crate) fn new(plan: &'p ValidPlan, cfg: ExecCfg<'c>, runnable: BTreeSet<String>) -> Self {
        let mut loop_of = BTreeMap::new();
        for placed in plan.walk().iter().filter(|p| p.task.block().is_some()) {
            for section in [Section::Task, Section::Catch, Section::Ensure] {
                let list = ListId::Block {
                    path: placed.path.clone(),
                    section,
                };
                Self::add_loops(
                    plan,
                    &list,
                    &format!("{}/", placed.path),
                    &runnable,
                    &mut loop_of,
                );
            }
        }
        Self::add_loops(plan, &ListId::Root, "", &runnable, &mut loop_of);
        Schedule {
            plan,
            cfg,
            runnable,
            loop_of,
        }
    }

    fn add_loops(
        plan: &'p ValidPlan,
        list: &ListId,
        prefix: &str,
        runnable: &BTreeSet<String>,
        loop_of: &mut BTreeMap<String, ReviseLoop<'p>>,
    ) {
        let path = |t: &Task| format!("{prefix}{}", t.name);
        for l in plan.revise_loops_in(list) {
            if !l.body.iter().all(|t| runnable.contains(&path(t))) {
                continue;
            }
            for t in &l.body {
                loop_of.insert(
                    path(t),
                    ReviseLoop {
                        reviewer: l.reviewer,
                        body: l.body.clone(),
                        max_rounds: l.max_rounds,
                    },
                );
            }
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

    fn eligible(&self, f: FrameId, t: &Task, ledger: &RunLedger<'p, '_>) -> bool {
        self.loop_at(f, t, ledger).is_none() && ledger.eligible(f, t, t.task.spends())
    }

    fn held(&self, f: FrameId, t: &Task, ledger: &RunLedger<'p, '_>) -> Held {
        Held {
            graced: self.eligible(f, t, ledger),
            capped: ledger.capped(f, t),
        }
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
            if revise::is_open(ledger) {
                revise::step(self, runner, ledger)?;
                continue;
            }
            let settled_before = ledger.recorded;
            let mut dispatch: Vec<Unit<'p>> = Vec::new();
            self.walk(ROOT, ledger, &mut dispatch)?;
            dispatch.retain(|(f, t)| self.stopped(*f, t, ledger).is_none());
            if let Some(interval) = self.poll_parked(ledger, dispatch.is_empty(), settled_before)? {
                // Every runnable task waits on a request: wait for the next poll.
                std::thread::sleep(interval);
                continue;
            }
            let Some(&(f, first)) = dispatch.first() else {
                if ledger.recorded > settled_before {
                    continue;
                }
                // Nothing dispatchable and nothing left to settle: done.
                break;
            };
            if let Some(body) = self.loop_at(f, first, ledger) {
                revise::open(f, body, ledger)?;
                continue;
            }
            if self.dispatch(&dispatch, runner, ledger)? {
                self.conclude(&dispatch, ledger)?;
            }
        }
        Ok(())
    }

    pub(crate) fn walk(
        &self,
        f: FrameId,
        ledger: &mut RunLedger<'p, '_>,
        dispatch: &mut Vec<Unit<'p>>,
    ) -> Result<Walk, IllegalTransition> {
        let list = ledger.frame(f)?.list.clone();
        let tasks: Vec<&'p Task> = self.plan.topo_of(&list).collect();
        for t in tasks {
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
        if t.block().is_some() && block::resumed(self, f, t, ledger)? {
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
        if spends && ledger.spent >= ledger.budget {
            ledger.halt(RunHalt::Budget)?;
            ledger.blocked(f, t, BlockedReason::BudgetCeiling, Settles::Node)?;
            return Ok(Walk::On);
        }
        // Elapsed time is known continuously, unlike a cost total, so the ceiling is
        // checked before every dispatch rather than after an attempt settles.
        if ledger.clock.past(cfg.wall_clock) {
            ledger.halt(RunHalt::Time)?;
            if !(self.eligible(f, t, ledger) && ledger.in_grace()) {
                ledger.blocked(f, t, BlockedReason::WallClockCeiling, Settles::Node)?;
                return Ok(Walk::On);
            }
        }
        if ledger.capped(f, t) && !ledger.fits(1) {
            ledger.halt(RunHalt::Dispatch)?;
            ledger.blocked(f, t, BlockedReason::DispatchCeiling, Settles::Node)?;
            return Ok(Walk::On);
        }
        if t.block().is_some() {
            if !dispatch.is_empty() {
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
            ledger.dispatches += 1;
            let run = RunEvidence {
                spent_usd: ledger.spent,
                elapsed_secs: ledger.clock.elapsed().as_secs(),
                max_cost_usd: ledger.budget,
                max_time_secs: cfg.wall_clock.map(|d| d.as_secs()),
            };
            match open_decision(
                &ledger.visible(plan, f)?,
                t,
                questions,
                review.as_deref(),
                ledger.results(f)?,
                &ledger.rows,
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
        if dispatch.is_empty() {
            dispatch.push((f, t));
            if t.over.is_some() {
                // A mapped task is dispatched alone: its own instances are the batch.
                return Ok(Walk::Stop);
            }
            if t.isolation.is_none() {
                // Serial task: dispatch it alone, in strict topo position.
                return Ok(Walk::Stop);
            }
            // Isolated: keep scanning for other ready isolated tasks to batch.
        } else if t.isolation.is_some() && t.over.is_none() {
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
                || (main.block().is_some() && block::resumed(self, f, main, ledger)?);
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
        for id in 0..ledger.frames.len() {
            let f = FrameId(id);
            let names: Vec<TaskName> = ledger.frame(f)?.parked.keys().cloned().collect();
            for name in names {
                let Some(t) = ledger.frame(f)?.task(self.plan, &name) else {
                    continue;
                };
                let graced = self.eligible(f, t, ledger) && ledger.in_grace();
                let stop = ledger
                    .stop(f)
                    .filter(|r| !(graced && *r == BlockedReason::WallClockCeiling));
                let settled = match stop {
                    // The route is in flight, so it settles as a failure naming the halt, as
                    // an attempt the ceiling terminates does.
                    Some(reason) => Some((
                        decision_failed(format!("{reason} while the decision request was open")),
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
            let visible = ledger.visible(plan, f)?;
            let results = ledger.results(f)?;
            let frame = ledger.frame(f)?;
            let reported = handler::reported(plan, ledger, f, t, results)?;
            let mut producers =
                file_producers(&visible, t, results, cfg.files, &ledger.rows, &reported);
            let mut inputs = inputs_for(&visible, t, results, &producers);
            cfg.add_run_inputs(t, &mut inputs);
            frame.add_inputs(&mut inputs);
            if let Some(outcome) = handler::outcome(ledger, f, t, &reported, &producers)? {
                inputs.insert(TaskName::reserved(OUTCOME_INPUT), outcome);
            }
            producers.extend(frame.prev_files.clone());
            let staged: Vec<&Staged> = producers.iter().collect();
            if let Err(why) = runner.stage(&frame.named(t), &staged) {
                ledger.blocked(f, t, BlockedReason::StagingRefused(why), Settles::Node)?;
                return Ok(false);
            }
            prepared.push(Prepared { producers, inputs });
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
                    exempt.hold(&run.name, self.held(f, t, ledger));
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
                for ((f, t), (run, result, event)) in dispatch.iter().zip(batch_results) {
                    if result.attempts > 0 {
                        ledger
                            .machine(*f, &t.name)?
                            .advance(TaskEvent::Dispatched)?;
                        runner.settled(run, result.status == TaskStatus::Pass);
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
                ledger.dispatches += 1;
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
                ledger.dispatches += 1;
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
            | TaskKind::Call { .. }
            | TaskKind::Engine { .. } => {
                let held = self.held(f, t, ledger);
                let dispatched = run_one(&run, inputs, cfg, runner, ledger, held);
                if dispatched.0.attempts > 0 {
                    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
                }
                dispatched
            }
        };
        let mut result = result;
        note_unparsed(&mut result, &unparsed);
        ledger.overrun(t.stage, overrun)?;
        let engine_settled = matches!(
            t.task,
            TaskKind::TopK { .. }
                | TaskKind::Route {
                    decider: Decider::Output { .. },
                    ..
                }
        );
        if engine_settled || result.attempts > 0 {
            runner.settled(&run, result.status == TaskStatus::Pass);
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
