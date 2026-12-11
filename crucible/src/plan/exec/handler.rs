//! A block's catch and ensure lists, run as frames after its body, and the block's row once
//! they settle.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::frame::{
    Frame, FrameId, FrameKind, Handler, Settling, settled_before, settled_event,
};
use crate::plan::exec::inputs::{Reported, handler_outcome, main_graph_outcome};
use crate::plan::exec::run_ledger::{RunLedger, fails};
use crate::plan::exec::schedule::Schedule;
use crate::plan::exec::{Prior, TaskResult};
use crate::plan::ir::block::Section;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{Stage, Task, TaskName, ValidPlan};
use crate::plan::machine::{BlockEvent, BlockedReason};
use crate::plan::task_runner::Staged;

pub(crate) fn settle<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    settling: Settling<'p>,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<Option<FrameId>, IllegalTransition> {
    let Some(block) = settling.block.block() else {
        return Ok(None);
    };
    let catch =
        !block.catch.is_empty() && failed_itself(schedule.plan, ledger.frame(settling.body)?);
    let (event, section) = match (catch, block.ensure.is_empty()) {
        (true, _) => (BlockEvent::CatchBegun, Section::Catch),
        (false, false) => (BlockEvent::EnsureBegun, Section::Ensure),
        (false, true) => {
            let body = settling.body;
            return close(schedule.plan, f, settling, body, ledger).map(|()| None);
        }
    };
    phase(ledger, f, &settling.row.name, event)?;
    let replacing = settling.body;
    open(schedule, f, settling, section, replacing, ledger).map(Some)
}

pub(crate) fn next<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    child: FrameId,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<Option<FrameId>, IllegalTransition> {
    let Some(handler) = ledger.frame(child)?.handler() else {
        return Ok(None);
    };
    let (section, mut settling) = (handler.section, handler.settling.clone());
    let ensure = settling.block.block().is_some_and(|b| !b.ensure.is_empty());
    if section == Section::Catch && ensure {
        settling.catch = Some(child);
        phase(ledger, f, &settling.row.name, BlockEvent::EnsureBegun)?;
        return open(schedule, f, settling, Section::Ensure, child, ledger).map(Some);
    }
    let handlers = [
        settling.catch,
        (section == Section::Ensure).then_some(child),
    ];
    let mut cost_usd = settling.result.cost_usd;
    for id in handlers.into_iter().flatten() {
        let frame = ledger.frame(id)?;
        cost_usd += schedule
            .plan
            .topo_of(&frame.list)
            .filter_map(|t| frame.results.get(&t.name))
            .map(|r| r.cost_usd)
            .sum::<f64>();
    }
    settling.result.cost_usd = cost_usd;
    close(schedule.plan, f, settling, child, ledger)?;
    Ok(None)
}

fn phase(
    ledger: &mut RunLedger<'_, '_>,
    f: FrameId,
    row: &TaskName,
    event: BlockEvent,
) -> Result<(), IllegalTransition> {
    ledger
        .frame_mut(f)?
        .phases
        .entry(row.clone())
        .or_default()
        .advance(event)
        .map(|_| ())
}

fn close(
    plan: &ValidPlan,
    f: FrameId,
    settling: Settling<'_>,
    child: FrameId,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<(), IllegalTransition> {
    phase(ledger, f, &settling.row.name, BlockEvent::Closed)?;
    release(ledger, f, &settling.block.name, child)?;
    if fails(settling.result.status) && !failed_itself(plan, ledger.frame(settling.body)?) {
        ledger
            .frame_mut(f)?
            .stopped
            .insert(settling.row.name.clone());
    }
    let event = settled_event(&settling.result);
    ledger.record(f, &settling.row, settling.result, event, settling.settles)
}

pub(crate) fn release(
    ledger: &mut RunLedger<'_, '_>,
    f: FrameId,
    block: &TaskName,
    child: FrameId,
) -> Result<(), IllegalTransition> {
    let parent = ledger.frame_mut(f)?;
    if let Some(open) = parent.open.get_mut(block) {
        open.retain(|id| *id != child);
        if open.is_empty() {
            parent.open.remove(block);
        }
    }
    Ok(())
}

fn failed_itself(plan: &ValidPlan, body: &Frame<'_>) -> bool {
    failed_of_itself(plan.topo_of(&body.list), &body.results, &|_, row| {
        body.stopped.contains(row)
    })
}

fn stopped_by(r: &TaskResult) -> bool {
    matches!(
        r.blocked,
        Some(
            BlockedReason::RequiredTaskFailed(_)
                | BlockedReason::BudgetCeiling
                | BlockedReason::WallClockCeiling
                | BlockedReason::DispatchCeiling
        )
    )
}

fn failed_of_itself<'t>(
    tasks: impl Iterator<Item = &'t Task>,
    results: &BTreeMap<TaskName, TaskResult>,
    stopped: &dyn Fn(&Task, &TaskName) -> bool,
) -> bool {
    tasks
        .filter(|t| t.required && t.stage == Stage::Iteration)
        .any(|t| {
            let Some(r) = results.get(&t.name) else {
                return false;
            };
            if !fails(r.status) || stopped_by(r) {
                return false;
            }
            if t.over.is_none() {
                return !stopped(t, &t.name);
            }
            let mut failing = results
                .iter()
                .filter(|(name, r)| name.is_instance_of(&t.name) && fails(r.status))
                .peekable();
            failing.peek().is_none() || failing.any(|(name, r)| !stopped_by(r) && !stopped(t, name))
        })
}

pub(crate) fn stopped_only(prior: &Prior, prefix: &str, t: &Task, row: &TaskName) -> bool {
    let Some(block) = t.block() else {
        return false;
    };
    let path = TaskName(format!("{prefix}{row}"));
    let frame = match block.looping {
        Some(_) => match (1..)
            .take_while(|n| prior.results.contains_key(&TaskName::round(&path, *n)))
            .last()
        {
            Some(last) => TaskName::round(&path, last),
            None => return false,
        },
        None => path,
    };
    let body = format!("{frame}/");
    let results: BTreeMap<TaskName, TaskResult> = prior
        .rows_in(&body)
        .map(|(name, r)| (name, r.clone()))
        .collect();
    !failed_of_itself(block.task.iter(), &results, &|inner, row| {
        stopped_only(prior, &body, inner, row)
    })
}

fn open<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    settling: Settling<'p>,
    section: Section,
    replacing: FrameId,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<FrameId, IllegalTransition> {
    let (plan, cfg) = (schedule.plan, schedule.cfg);
    let id = FrameId(ledger.frames.len());
    let parent = ledger.frame(f)?;
    let body = ledger.frame(settling.body)?;
    let path = parent.template(&settling.block.name);
    let list = ListId::Block {
        path: path.clone(),
        section,
    };
    let inner: BTreeSet<TaskName> = settling
        .block
        .block()
        .map(|block| block.members().map(|t| t.name.clone()).collect())
        .unwrap_or_default();
    let results: BTreeMap<TaskName, TaskResult> = body
        .results
        .iter()
        .filter(|(name, _)| !inner.contains(&name.node()))
        .map(|(name, r)| (name.clone(), r.clone()))
        .collect();
    let block = settling.block.name.clone();
    let isolation = settling.block.isolation.or(parent.isolation);
    let mut frame = Frame {
        parent: Some(f),
        prefix: format!("{}/", parent.path(&settling.row.name)),
        list,
        kind: FrameKind::Handler(Box::new(Handler { section, settling })),
        results,
        item: body.item.clone(),
        round: parent.round,
        prev: parent.prev.clone(),
        prev_files: parent.prev_files.clone(),
        isolation,
        ..Frame::root()
    };
    if let Some(prior) = cfg.prior {
        settled_before(&mut frame, id, plan, prior, cfg.early_completion);
    }
    ledger.frames.push(frame);
    if let Some(open) = ledger.frame_mut(f)?.open.get_mut(&block)
        && let Some(slot) = open.iter_mut().find(|slot| **slot == replacing)
    {
        *slot = id;
    }
    Ok(id)
}

pub(crate) fn reported<'l>(
    plan: &'l ValidPlan,
    ledger: &'l RunLedger<'_, '_>,
    f: FrameId,
    t: &Task,
    results: &'l BTreeMap<TaskName, TaskResult>,
) -> Result<Vec<Reported<'l>>, IllegalTransition> {
    if t.stage == Stage::Epilogue {
        return Ok(vec![Reported::main_graph(plan, results)]);
    }
    let Some(handler) = ledger.frame(f)?.handler() else {
        return Ok(Vec::new());
    };
    let catch = match handler.section {
        Section::Ensure => handler.settling.catch,
        Section::Task | Section::Catch => None,
    };
    let mut out = Vec::new();
    for id in std::iter::once(handler.settling.body).chain(catch) {
        let frame = ledger.frame(id)?;
        out.push(Reported {
            tasks: plan.topo_of(&frame.list).collect(),
            prefix: &frame.prefix,
            results: &frame.results,
        });
    }
    Ok(out)
}

pub(crate) fn outcome(
    ledger: &RunLedger<'_, '_>,
    f: FrameId,
    t: &Task,
    reported: &[Reported<'_>],
    staged: &[Staged],
) -> Result<Option<Value>, IllegalTransition> {
    if t.stage == Stage::Epilogue {
        return Ok(Some(main_graph_outcome(reported, &ledger.exit(), staged)));
    }
    let Some(handler) = ledger.frame(f)?.handler() else {
        return Ok(None);
    };
    let exit = ledger.halt.map(|halt| halt.exit().shutdown_token());
    Ok(Some(handler_outcome(
        handler.settling.result.status,
        exit,
        reported,
        staged,
    )))
}
