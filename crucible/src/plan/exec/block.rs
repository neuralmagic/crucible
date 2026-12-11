//! A block's body run as frames: opening a frame, settling it into the block's rows, and a loop's
//! next round, live and on resume.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::time::Duration;

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::frame::{Body, Frame, FrameId, FrameKind};
use crate::plan::exec::inputs::result_source;
use crate::plan::exec::items;
use crate::plan::exec::run_ledger::{RunLedger, Settles, fails_frame};
use crate::plan::exec::schedule::{Schedule, Unit, Walk};
use crate::plan::exec::{
    Completion, ExecCfg, Prior, TaskResult, declared_completion, measured_failure,
};
use crate::plan::files::CapturedFiles;
use crate::plan::ir::block::{Block, Loop, Section};
use crate::plan::ir::limits::PREV_INPUT;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{ItemKey, Stage, Task, TaskName, ValidPlan};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::Staged;
use crucible_contract::session::{SessionEvent, TaskStatus};

/// Whether a frame starts anew, writing its start, or is entered again on resume.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    Fresh,
    Resumed,
}

/// The frame of a block a start opens: a loop's round or a mapped block's item, the round
/// before's output and files, when the loop's first round began, and what an item reads.
#[derive(Default)]
pub(crate) struct Opening {
    pub(crate) round: Option<u32>,
    pub(crate) item: Option<ItemKey>,
    pub(crate) prev: Option<(Value, Option<Staged>)>,
    pub(crate) first: Option<jiff::Timestamp>,
    pub(crate) outer: Option<BTreeMap<TaskName, TaskResult>>,
}

/// What a settled round decides the next one on.
struct Round<'r> {
    number: u32,
    result: &'r TaskResult,
    again: bool,
    concluded: bool,
    first: Option<jiff::Timestamp>,
}

pub(crate) fn open<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let Some(block) = t.block() else {
        return Ok(Walk::On);
    };
    let refused = unsupported(block);
    if t.over.is_some() && refused.is_none() {
        return items::open(schedule, f, t, ledger, dispatch);
    }
    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
    if let Some(why) = refused {
        let note = format!(
            "{} {why}, which this engine does not run",
            ledger.frame(f)?.path(&t.name)
        );
        ledger.record(
            f,
            t,
            measured_failure(note),
            TaskEvent::Failed,
            Settles::Node,
        )?;
        return Ok(Walk::On);
    }
    let opening = Opening {
        round: block.looping.as_ref().map(|_| 1),
        ..Opening::default()
    };
    start(schedule, f, t, opening, Start::Fresh, ledger)?;
    enter(schedule, f, t, ledger, dispatch)
}

fn unsupported(block: &Block) -> Option<&'static str> {
    if !block.catch.is_empty() {
        Some("declares catch")
    } else if !block.ensure.is_empty() {
        Some("declares ensure")
    } else {
        None
    }
}

pub(crate) fn enter<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    if t.over.is_some() {
        return items::enter(schedule, f, t, ledger, dispatch);
    }
    let Some(&first) = ledger
        .frame(f)?
        .open
        .get(&t.name)
        .and_then(|open| open.first())
    else {
        return Ok(Walk::On);
    };
    let mut child = first;
    loop {
        if schedule.walk(child, ledger, dispatch)? == Walk::Stop {
            return Ok(Walk::Stop);
        }
        if !finished(schedule.plan, ledger.frame(child)?) {
            return Ok(Walk::On);
        }
        match close(schedule, f, t, child, ledger)? {
            Some(next) => child = next,
            None => return Ok(Walk::On),
        }
    }
}

pub(crate) fn finished(plan: &ValidPlan, frame: &Frame<'_>) -> bool {
    frame.parked.is_empty()
        && (frame.concluded.is_some()
            || (frame.open.is_empty()
                && plan
                    .topo_of(&frame.list)
                    .all(|t| frame.results.contains_key(&t.name))))
}

pub(crate) fn start<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    opening: Opening,
    how: Start,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<FrameId, IllegalTransition> {
    let (plan, cfg) = (schedule.plan, schedule.cfg);
    let id = FrameId(ledger.frames.len());
    let parent = ledger.frame(f)?;
    let name = match (opening.round, &opening.item) {
        (Some(n), _) => TaskName::round(&t.name, n),
        (None, Some(key)) => TaskName::instance(&t.name, key),
        (None, None) => t.name.clone(),
    };
    let path = parent.path(&name);
    let list = ListId::Block {
        path: parent.template(&t.name),
        section: Section::Task,
    };
    let tasks = plan.list(&list).unwrap_or_default();
    let own: BTreeSet<&TaskName> = tasks.iter().map(|t| &t.name).collect();
    let results: BTreeMap<TaskName, TaskResult> = opening
        .outer
        .as_ref()
        .unwrap_or(&parent.results)
        .iter()
        .filter(|(name, _)| !own.contains(&name.node()))
        .map(|(name, r)| (name.clone(), r.clone()))
        .collect();
    let at = jiff::Timestamp::now();
    let first = match opening.round {
        Some(1) if how == Start::Fresh => Some(at),
        Some(_) => opening.first,
        None => None,
    };
    let (prev, prev_files) = match (opening.round, opening.prev) {
        (None, _) => (parent.prev.clone(), parent.prev_files.clone()),
        (Some(_), Some((value, files))) => (Some(value), files),
        (Some(_), None) => (None, None),
    };
    let mut frame = Frame {
        parent: Some(f),
        prefix: format!("{path}/"),
        list,
        kind: FrameKind::Body(Body { block: t, first }),
        results,
        item: opening.item.clone().or_else(|| parent.item.clone()),
        round: opening.round.or(parent.round),
        prev,
        prev_files,
        ..Frame::root()
    };
    if let Some(prior) = cfg.prior {
        settled_before(&mut frame, id, tasks, prior, cfg);
    }
    if how == Start::Fresh {
        journal(
            cfg,
            &SessionEvent::FrameStarted {
                task: path.0,
                at: at.to_string(),
            },
        );
    }
    if opening.round.is_some() || opening.item.is_some() {
        ledger.machine(f, &name)?.advance(TaskEvent::Dispatched)?;
    }
    ledger.frames.push(frame);
    ledger
        .frame_mut(f)?
        .open
        .entry(t.name.clone())
        .or_default()
        .push(id);
    Ok(id)
}

fn settled_before(frame: &mut Frame<'_>, id: FrameId, tasks: &[Task], prior: &Prior, cfg: ExecCfg) {
    for (local, r) in prior.rows_in(&frame.prefix) {
        if let Some(task) = tasks.iter().find(|t| t.name == local)
            && task.stage == Stage::Iteration
        {
            if frame.failed.is_none() && task.required && fails_frame(id, r.status) {
                frame.failed = Some(frame.path(&local));
            }
            if cfg.early_completion
                && frame.concluded.is_none()
                && let Some(reason) = declared_completion(task, r)
            {
                frame.concluded = Some(Completion {
                    task: frame.path(&local),
                    reason,
                });
            }
        }
        frame.results.insert(local, r.clone());
    }
}

fn journal(cfg: ExecCfg<'_>, event: &SessionEvent) {
    let Some(mut file) = cfg.journal else {
        return;
    };
    let line = crucible_contract::session::encode(event);
    if let Err(error) = writeln!(file, "{line}").and_then(|()| file.sync_data()) {
        tracing::warn!(%error, "journaling a frame start failed");
    }
}

fn close<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    child: FrameId,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<Option<FrameId>, IllegalTransition> {
    let Some(block) = t.block() else {
        return Ok(None);
    };
    let frame = ledger.frame(child)?;
    let r = settled(schedule.plan, block, child, frame);
    let looping = block.looping.as_ref();
    let again = looping.is_some_and(|l| {
        l.again
            .holds(passed_output(frame.results.get(&l.again.task)))
    });
    let concluded = frame.concluded.is_some();
    let first = frame.body().and_then(|body| body.first);
    let round = frame.round;
    let prev_files = block.result_task().and_then(|result| {
        let passed = frame
            .results
            .get(&result.name)
            .is_some_and(|r| r.status == TaskStatus::Pass);
        let source = result_source(t, frame.prefix.trim_end_matches('/'), &ledger.rows)?;
        prev_set(source, passed, ledger.files)
    });
    ledger.frame_mut(f)?.open.remove(&t.name);
    let (Some(looping), Some(number)) = (looping, round) else {
        let event = settled_event(r.status);
        ledger.record(f, t, r, event, Settles::Node)?;
        return Ok(None);
    };
    ledger.record(
        f,
        &round_task(t, number),
        r.clone(),
        settled_event(r.status),
        Settles::Item,
    )?;
    let settled = Round {
        number,
        result: &r,
        again,
        concluded,
        first,
    };
    if !next_round(schedule, f, t, looping, &settled, ledger)? {
        finish_loop(f, t, number, ledger)?;
        return Ok(None);
    }
    let opening = Opening {
        round: Some(number + 1),
        prev: Some((r.output.clone().unwrap_or(Value::Null), prev_files)),
        first,
        ..Opening::default()
    };
    start(schedule, f, t, opening, Start::Fresh, ledger).map(Some)
}

fn passed_output(r: Option<&TaskResult>) -> Option<&Value> {
    r.filter(|r| r.status == TaskStatus::Pass)
        .and_then(|r| r.output.as_ref())
}

pub(crate) fn settled(
    plan: &ValidPlan,
    block: &Block,
    id: FrameId,
    frame: &Frame<'_>,
) -> TaskResult {
    let tasks: Vec<&Task> = plan.topo_of(&frame.list).collect();
    let failing: Vec<(&Task, &TaskResult)> = tasks
        .iter()
        .filter(|t| t.required && t.stage == Stage::Iteration)
        .filter_map(|t| Some((*t, frame.results.get(&t.name)?)))
        .filter(|(_, r)| fails_frame(id, r.status))
        .collect();
    let caused: Vec<&Task> = failing
        .iter()
        .filter(|(_, r)| !matches!(r.blocked, Some(BlockedReason::RequiredTaskFailed(_))))
        .map(|(t, _)| *t)
        .collect();
    let named: Vec<String> = match caused.is_empty() {
        true => failing.iter().map(|(t, _)| frame.path(&t.name).0).collect(),
        false => caused.iter().map(|t| frame.path(&t.name).0).collect(),
    };
    let output = block
        .result
        .as_ref()
        .and_then(|name| frame.results.get(name))
        .and_then(|r| r.output.clone());
    let cost_usd = tasks
        .iter()
        .filter_map(|t| frame.results.get(&t.name))
        .map(|r| r.cost_usd)
        .sum();
    TaskResult {
        status: match named.is_empty() {
            true => TaskStatus::Pass,
            false => TaskStatus::Fail,
        },
        attempts: 1,
        cost_usd,
        output,
        note: (!named.is_empty()).then(|| format!("required tasks failed: {}", named.join(", "))),
        fanout: None,
        blocked: None,
        transport: None,
        repairs: Vec::new(),
    }
}

pub(crate) fn settled_event(status: TaskStatus) -> TaskEvent {
    match status {
        TaskStatus::Pass => TaskEvent::Passed,
        _ => TaskEvent::Failed,
    }
}

fn round_task(t: &Task, round: u32) -> Task {
    Task {
        name: TaskName::round(&t.name, round),
        ..t.clone()
    }
}

fn prev_set(source: Task, passed: bool, files: Option<&CapturedFiles>) -> Option<Staged> {
    let captured = files.is_some_and(|files| files.has(&source.name));
    (!source.emits_files.is_empty() && (passed || captured)).then(|| Staged {
        name: TaskName::reserved(PREV_INPUT),
        task: source,
    })
}

fn next_round(
    schedule: &Schedule<'_, '_>,
    f: FrameId,
    t: &Task,
    looping: &Loop,
    round: &Round<'_>,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<bool, IllegalTransition> {
    if round.result.status != TaskStatus::Pass || !round.again || round.concluded {
        return Ok(false);
    }
    if looping.rounds.is_some_and(|max| round.number >= max.get()) {
        return Ok(false);
    }
    if let (Some(limit), Some(first)) = (looping.duration, round.first)
        && past(first, limit.get())
    {
        return Ok(false);
    }
    let spends = t.task.spends();
    if ledger.stop_reason(f, Stage::Iteration, spends).is_some() || ledger.concluded(f) {
        return Ok(false);
    }
    if let Some(halt) = ledger.ceiling_reached(schedule.cfg.wall_clock, spends) {
        ledger.halt(halt)?;
        return Ok(false);
    }
    Ok(true)
}

fn past(first: jiff::Timestamp, limit: Duration) -> bool {
    match jiff::SignedDuration::try_from(limit) {
        Ok(limit) => jiff::Timestamp::now().duration_since(first) >= limit,
        Err(_) => false,
    }
}

fn finish_loop(
    f: FrameId,
    t: &Task,
    rounds: u32,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<(), IllegalTransition> {
    let results = ledger.results(f)?;
    let Some(last) = results.get(&TaskName::round(&t.name, rounds)).cloned() else {
        return Ok(());
    };
    let cost_usd = (1..=rounds)
        .filter_map(|n| results.get(&TaskName::round(&t.name, n)))
        .map(|r| r.cost_usd)
        .sum();
    let event = settled_event(last.status);
    ledger.record(f, t, TaskResult { cost_usd, ..last }, event, Settles::Node)
}

pub(crate) fn resumed(
    schedule: &Schedule<'_, '_>,
    f: FrameId,
    t: &Task,
    ledger: &RunLedger<'_, '_>,
) -> Result<bool, IllegalTransition> {
    let Some(prior) = schedule.cfg.prior else {
        return Ok(false);
    };
    if t.over.is_some() {
        return items::resumed(prior, f, t, ledger);
    }
    let first = match t.block().and_then(|block| block.looping.as_ref()) {
        Some(_) => TaskName::round(&t.name, 1),
        None => t.name.clone(),
    };
    Ok(prior.frames.contains_key(&ledger.frame(f)?.path(&first)))
}

pub(crate) fn reenter<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let (Some(prior), Some(block)) = (schedule.cfg.prior, t.block()) else {
        return Ok(Walk::On);
    };
    if t.over.is_some() {
        return items::open(schedule, f, t, ledger, dispatch);
    }
    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
    let Some(looping) = &block.looping else {
        start(schedule, f, t, Opening::default(), Start::Resumed, ledger)?;
        return enter(schedule, f, t, ledger, dispatch);
    };
    let parent = ledger.frame(f)?;
    let frame_of = |n: u32| parent.path(&TaskName::round(&t.name, n));
    let begun = (1..=u32::MAX)
        .take_while(|n| prior.frames.contains_key(&frame_of(*n)))
        .last()
        .unwrap_or(1);
    let first = prior
        .frames
        .get(&frame_of(1))
        .and_then(|at| at.parse::<jiff::Timestamp>().ok());
    let output_of = |n: u32| {
        prior
            .results
            .get(&frame_of(n))
            .and_then(|r| r.output.clone())
            .unwrap_or(Value::Null)
    };
    let files_of = |n: u32| {
        block.result_task().and_then(|result| {
            let frame = frame_of(n);
            let passed = prior
                .results
                .get(&TaskName(format!("{frame}/{}", result.name)))
                .is_some_and(|r| r.status == TaskStatus::Pass);
            let source = result_source(t, frame.as_str(), &ledger.rows)?;
            prev_set(source, passed, ledger.files)
        })
    };
    let Some(row) = prior.results.get(&frame_of(begun)).cloned() else {
        let opening = Opening {
            round: Some(begun),
            prev: (begun > 1).then(|| (output_of(begun - 1), files_of(begun - 1))),
            first,
            ..Opening::default()
        };
        start(schedule, f, t, opening, Start::Resumed, ledger)?;
        return enter(schedule, f, t, ledger, dispatch);
    };
    let prefix = format!("{}/", frame_of(begun));
    let again = looping.again.holds(passed_output(
        prior
            .results
            .get(&TaskName(format!("{prefix}{}", looping.again.task))),
    ));
    let tasks = schedule
        .plan
        .list(&ListId::Block {
            path: parent.template(&t.name),
            section: Section::Task,
        })
        .unwrap_or_default();
    let concluded = schedule.cfg.early_completion
        && prior.rows_in(&prefix).any(|(local, r)| {
            tasks.iter().any(|task| {
                task.name == local
                    && task.stage == Stage::Iteration
                    && declared_completion(task, r).is_some()
            })
        });
    let prev = (output_of(begun), files_of(begun));
    let settled = Round {
        number: begun,
        result: &row,
        again,
        concluded,
        first,
    };
    if !next_round(schedule, f, t, looping, &settled, ledger)? {
        finish_loop(f, t, begun, ledger)?;
        return Ok(Walk::On);
    }
    let opening = Opening {
        round: Some(begun + 1),
        prev: Some(prev),
        first,
        ..Opening::default()
    };
    start(schedule, f, t, opening, Start::Fresh, ledger)?;
    enter(schedule, f, t, ledger, dispatch)
}
