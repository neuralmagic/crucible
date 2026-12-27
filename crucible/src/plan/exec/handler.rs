//! A block's catch and ensure lists, run as frames after its body, and the block's row once
//! they settle.

use std::collections::BTreeSet;

use crate::plan::exec::types::Results;
use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::frame::{
    Frame, FrameId, FrameKind, Handler, Settling, body_failed, settled_before, settled_event,
};
use crate::plan::exec::inputs::{
    Reported, file_producers, handler_outcome, inputs_for, main_graph_outcome,
};
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::types::{ExecCfg, Prepared, fails};
use crate::plan::ir::block::Section;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{Isolation, OUTCOME_INPUT, Stage, Task, TaskName, ValidPlan};
use crate::plan::machine::BlockEvent;
use crate::plan::task_runner::Staged;

pub(crate) fn settle<'p>(
    plan: &'p ValidPlan,
    cfg: ExecCfg<'_>,
    f: FrameId,
    settling: Settling<'p>,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<Option<FrameId>, IllegalTransition> {
    let Some(block) = settling.block.block() else {
        return Ok(None);
    };
    let catch = !block.catch.is_empty() && failed_itself(ledger.frame(settling.body)?);
    let (event, section) = match (catch, block.ensure.is_empty()) {
        (true, _) => (BlockEvent::CatchBegun, Section::Catch),
        (false, false) => (BlockEvent::EnsureBegun, Section::Ensure),
        (false, true) => {
            let body = settling.body;
            return close(f, settling, body, ledger).map(|()| None);
        }
    };
    phase(ledger, f, &settling.row.name, event)?;
    let replacing = settling.body;
    open(plan, cfg, f, settling, section, replacing, ledger).map(Some)
}

pub(crate) fn next<'p>(
    plan: &'p ValidPlan,
    cfg: ExecCfg<'_>,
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
        return open(plan, cfg, f, settling, Section::Ensure, child, ledger).map(Some);
    }
    let handlers = [
        settling.catch,
        (section == Section::Ensure).then_some(child),
    ];
    let mut cost_usd = settling.result.cost_usd;
    for id in handlers.into_iter().flatten() {
        let frame = ledger.frame(id)?;
        cost_usd += plan
            .topo_of(&frame.list)
            .filter_map(|t| frame.results.get(&t.name))
            .map(|r| r.cost_usd)
            .sum::<f64>();
    }
    settling.result.cost_usd = cost_usd;
    close(f, settling, child, ledger)?;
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
    f: FrameId,
    settling: Settling<'_>,
    child: FrameId,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<(), IllegalTransition> {
    phase(ledger, f, &settling.row.name, BlockEvent::Closed)?;
    release(ledger, f, &settling.block.name, child)?;
    if fails(settling.result.status) && !failed_itself(ledger.frame(settling.body)?) {
        ledger
            .frame_mut(f)?
            .stopped
            .insert(settling.row.name.clone());
    }
    let event = settled_event(&settling.result);
    ledger.record(f, &settling.row, settling.result, event, settling.settles)?;
    let released = BTreeSet::from([Some(settling.body), settling.catch, Some(child)]);
    for id in released.into_iter().flatten() {
        ledger.release_frame(id)?;
    }
    Ok(())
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

pub(crate) fn failed_itself(body: &Frame<'_>) -> bool {
    body.block().and_then(Task::block).is_some_and(|block| {
        body_failed(block, &body.results, &|_, row| body.stopped.contains(row))
    })
}

fn open<'p>(
    plan: &'p ValidPlan,
    cfg: ExecCfg<'_>,
    f: FrameId,
    settling: Settling<'p>,
    section: Section,
    replacing: FrameId,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<FrameId, IllegalTransition> {
    let id = ledger.next_frame();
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
    let results = body.results.selected(|name| !inner.contains(&name.node()));
    let block = settling.block.name.clone();
    let isolation = match settling.block.isolation {
        Some(Isolation::Block) => body.isolation,
        own => own.or(parent.isolation),
    };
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
        worktree: body.worktree.clone(),
        ..Frame::root()
    };
    if let Some(prior) = cfg.prior {
        settled_before(&mut frame, id, plan, prior, cfg.early_completion);
    }
    ledger.push_frame(frame);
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
    results: &'l Results,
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

pub(crate) fn prepare<'p>(
    plan: &'p ValidPlan,
    cfg: ExecCfg<'_>,
    f: FrameId,
    t: &Task,
    results: &Results,
    extra: Vec<Staged>,
    ledger: &RunLedger<'p, '_>,
) -> Result<Prepared, IllegalTransition> {
    let visible = ledger.visible(plan, f)?;
    let frame = ledger.frame(f)?;
    let reported = reported(plan, ledger, f, t, results)?;
    let mut producers = file_producers(&visible, t, results, cfg.files, &ledger.rows, &reported);
    producers.extend(extra);
    producers.extend(frame.prev_files.clone());
    let mut inputs = inputs_for(&visible, t, results, &producers);
    if let crate::plan::ir::inputs::InputDelivery::Observed(names) = &t.inputs {
        let root = ledger.results(crate::plan::exec::frame::ROOT)?;
        for name in names {
            let row = root.get(name).or_else(|| {
                plan.get(name)?.block()?.looping.as_ref()?;
                let n = crate::plan::exec::inputs::last_round(root, name)?;
                root.get(&TaskName::round(name, n))
            });
            if let Some(row) = row
                && row.status == crucible_contract::session::TaskStatus::Pass
                && let Some(value) = &row.output
            {
                inputs.insert(name.clone(), value.clone());
            }
        }
    }
    cfg.add_run_inputs(t, &mut inputs);
    frame.add_inputs(&mut inputs);
    if let Some(outcome) = outcome(ledger, f, t, &reported, &producers)? {
        inputs.insert(TaskName::reserved(OUTCOME_INPUT), outcome);
    }
    Ok(Prepared { producers, inputs })
}
