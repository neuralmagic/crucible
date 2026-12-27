//! Dispatch independent work against one snapshot until the next workspace barrier.

use std::collections::{BTreeSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;

use crate::diagram::IllegalTransition;
use crate::plan::admission::Admission;
use crate::plan::attempt::{Attempt, BatchItem, TransportFailure};
use crate::plan::exec::block;
use crate::plan::exec::dispatch::{enforce_emits, settle_attempt, transport_result};
use crate::plan::exec::engine_settled::decide_from_output;
use crate::plan::exec::frame::{FrameId, ROOT, Unit, settled_event};
use crate::plan::exec::halt::Overrun;
use crate::plan::exec::handler;
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::schedule::Schedule;
use crate::plan::exec::types::{
    Prepared, Settles, TaskResult, measured_failure, note_refused_completion,
};
use crate::plan::ir::{Decider, Stage, Task, TaskKind, declared_questions};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::TaskRunner;

struct Work<'p> {
    unit: Unit<'p>,
    run: Task,
    prepared: Prepared,
    attempt: u32,
    cost: f64,
    failure: Option<TransportFailure>,
}

impl<'p> Schedule<'p, '_> {
    fn independent(
        &self,
        f: FrameId,
        t: &Task,
        ledger: &RunLedger<'p, '_>,
    ) -> Result<bool, IllegalTransition> {
        let frame = ledger.frame(f)?;
        Ok(t.stage == Stage::Iteration
            && !frame.ensures()
            && frame.worktree.is_none()
            && t.over.is_none()
            && self.loop_at(f, t, ledger).is_none()
            && matches!(
                t.task,
                TaskKind::Agent { .. }
                    | TaskKind::Evaluate { .. }
                    | TaskKind::Command { .. }
                    | TaskKind::Call { .. }
            )
            && (frame.isolated(t) || matches!(t.task, TaskKind::Call { .. })))
    }

    pub(super) fn continuous(
        &self,
        initial: &[Unit<'p>],
        runner: &dyn TaskRunner,
        ledger: &mut RunLedger<'p, '_>,
    ) -> Result<bool, IllegalTransition> {
        let cfg = self.cfg;
        if initial.len() < 2 || cfg.width.get() < 2 {
            return Ok(false);
        }
        for &(f, t) in initial {
            if !self.independent(f, t, ledger)? {
                return Ok(false);
            }
        }
        let Some(execute) = runner.isolated() else {
            return Ok(false);
        };
        let admission = Admission::new(
            ledger.budget,
            ledger.spent,
            ledger.run_ceiling.clone(),
            cfg.width,
        )
        .children(
            initial.len(),
            cfg.prior.map(|p| &p.child_holds),
            &ledger.rows,
        )
        .journaled(cfg.journal)
        .clocked(cfg.clock)
        .counted(ledger.dispatches, ledger.dispatch_ceiling, BTreeSet::new());
        let (tx, rx) = mpsc::channel();
        let mut queue = VecDeque::from(initial.to_vec());
        let mut retries = VecDeque::<Work<'p>>::new();
        let mut active = BTreeSet::new();
        for &(f, t) in initial {
            active.insert(ledger.frame(f)?.path(&t.name));
        }
        let mut running = 0;
        let max = cfg.transport_retries + 1;
        admission.with_journal_flusher(|| {
            std::thread::scope(|scope| {
                loop {
                    let mut cohort = Vec::new();
                    while running < cfg.width.get() {
                        let job = if let Some(retry) = retries.pop_front() {
                            retry
                        } else {
                            if cfg.stop_requested() {
                                break;
                            }
                            let Some((f, t)) = queue.pop_front() else {
                                break;
                            };
                            if self.stopped(f, t, ledger).is_some() || ledger.concluded(f) {
                                continue;
                            }
                            let prepared = handler::prepare(
                                self.plan,
                                cfg,
                                f,
                                t,
                                ledger.results(f)?,
                                Vec::new(),
                                ledger,
                            )?;
                            let run = ledger.frame(f)?.named(t).into_owned();
                            Work {
                                unit: (f, t),
                                run,
                                prepared,
                                attempt: 1,
                                cost: 0.0,
                                failure: None,
                            }
                        };
                        let (f, t) = job.unit;
                        let admitted = admission.admit_task(&job.run, job.attempt);
                        ledger.dispatches = admission.dispatches();
                        match admitted {
                            Err(reason) => {
                                active.remove(&job.run.name);
                                let mut overrun = Overrun::default();
                                overrun.refused(reason);
                                ledger.overrun(t.stage, overrun)?;
                                let (result, event) = if let Some(failure) = job.failure {
                                    transport_result(
                                        job.attempt - 1,
                                        max,
                                        job.cost,
                                        &failure,
                                        Some(reason),
                                    )
                                } else {
                                    let reason = BlockedReason::from(reason);
                                    (TaskResult::blocked(&reason), reason.event())
                                };
                                ledger.record(f, t, result, event, Settles::Node)?;
                            }
                            Ok(lane) => {
                                if job.attempt == 1 {
                                    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
                                }
                                running += 1;
                                cohort.push((job, lane));
                            }
                        }
                    }
                    for (mut job, lane) in cohort {
                        let tx = tx.clone();
                        let execute = &execute;
                        let left = ledger.budget - ledger.spent;
                        scope.spawn(move || {
                            let item = BatchItem {
                                task: &job.run,
                                attempt: job.attempt,
                                inputs: std::mem::take(&mut job.prepared.inputs),
                            };
                            let attempt = catch_unwind(AssertUnwindSafe(|| {
                                execute(&item, &job.prepared.producers, &lane, left)
                            }))
                            .unwrap_or_else(|_| {
                                Attempt::failed(
                                    lane.reservation.unwrap_or_default(),
                                    "task thread panicked".to_owned(),
                                )
                            });
                            job.prepared.inputs = item.inputs;
                            let _ = tx.send((job, lane, attempt));
                        });
                    }
                    if running == 0 {
                        break;
                    }
                    let Ok((mut job, lane, attempt)) = rx.recv() else {
                        break;
                    };
                    admission.settle(lane, &attempt);
                    running -= 1;
                    let (f, t) = job.unit;
                    job.cost += attempt.cost_usd;
                    ledger.spent += attempt.cost_usd;
                    let outcome = enforce_emits(&job.run, attempt.outcome);
                    let mut overrun = Overrun::of(&outcome);
                    overrun.budget = ledger.spent > ledger.budget;
                    ledger.overrun(t.stage, overrun)?;
                    let (mut result, event) =
                        match settle_attempt(outcome, job.attempt, job.cost, attempt.repairs) {
                            Ok(pair) => pair,
                            Err(failure)
                                if !failure.permanent
                                    && job.attempt < max
                                    && !cfg.stop_requested() =>
                            {
                                job.failure = Some(failure);
                                job.attempt += 1;
                                retries.push_back(job);
                                continue;
                            }
                            Err(failure) => {
                                transport_result(job.attempt, max, job.cost, &failure, None)
                            }
                        };
                    active.remove(&job.run.name);
                    note_refused_completion(cfg, &job.run, &mut result);
                    ledger.record(f, t, result, event, Settles::Node)?;
                    self.conclude(&[job.unit], ledger)?;
                    if running == 0 || cfg.stop_requested() || ledger.concluded(f) {
                        continue;
                    }
                    let frame = ledger.frame(f)?;
                    let f = if frame.parent == Some(ROOT)
                        && let Some(owner) = frame.block()
                        && owner.independent_loop()
                        && block::finished(self.plan, ledger, f)?
                    {
                        let next = block::close(self, ROOT, owner, f, ledger)?;
                        admission.sync_dispatches(ledger.dispatches);
                        let Some(next) = next else { continue };
                        next
                    } else {
                        f
                    };
                    for &next in self.lists.get(&ledger.frame(f)?.list).into_iter().flatten() {
                        let frame = ledger.frame(f)?;
                        if frame.results.contains_key(&next.name)
                            || active.contains(&frame.path(&next.name))
                            || next
                                .depends_on
                                .iter()
                                .any(|d| !frame.results.contains_key(d))
                        {
                            continue;
                        }
                        if let TaskKind::Route {
                            questions,
                            decider: Decider::Output { task: source },
                        } = &next.task
                            && next.over.is_none()
                            && next.stage == Stage::Iteration
                            && self.loop_at(f, next, ledger).is_none()
                        {
                            let mut ready = Vec::new();
                            self.visit(f, next, ledger, &mut ready)?;
                            if !ready.is_empty() {
                                let prepared = handler::prepare(
                                    self.plan,
                                    cfg,
                                    f,
                                    next,
                                    ledger.results(f)?,
                                    Vec::new(),
                                    ledger,
                                )?;
                                ledger
                                    .machine(f, &next.name)?
                                    .advance(TaskEvent::Dispatched)?;
                                let result = match declared_questions(&next.name, questions) {
                                    Ok(q) => decide_from_output(&prepared.inputs, &q, source),
                                    Err(e) => measured_failure(e.to_string()),
                                };
                                let event = settled_event(&result);
                                ledger.count_dispatch();
                                admission.sync_dispatches(ledger.dispatches);
                                ledger.record(f, next, result, event, Settles::Node)?;
                            }
                            continue;
                        }
                        if !self.independent(f, next, ledger)? {
                            break;
                        }
                        let mut ready = Vec::new();
                        self.visit(f, next, ledger, &mut ready)?;
                        for (g, task) in ready {
                            active.insert(ledger.frame(g)?.path(&task.name));
                            queue.push_back((g, task));
                        }
                    }
                }
                Ok(true)
            })
        })
    }
}
