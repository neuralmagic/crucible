//! A block's body run as frames: opening a frame, settling it into the block's rows, and a loop's
//! next round, live and on resume.

use std::collections::BTreeSet;
use std::io::Write;
use std::time::Duration;

use crate::plan::exec::types::Results;
use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::fanout::{
    fan_out_keys, fanout_items, fold_event, fold_instances, instance_gate, instance_result,
    narrow_keyed, per_element_deps,
};
use crate::plan::exec::frame::{
    Body, Frame, FrameId, FrameKind, Settling, Unit, fails_frame, settled_before, settled_event,
};
use crate::plan::exec::handler;
use crate::plan::exec::inputs::result_source;
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::types::{
    ExecCfg, Settles, TaskResult, Walk, instance_task, measured_failure,
};
use crate::plan::ir::block::{Block, Loop, Section};
use crate::plan::ir::limits::PREV_INPUT;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{Isolation, ItemKey, Stage, Task, TaskName, ValidPlan};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::Staged;
use crucible_contract::frames::LoopStop;
use crucible_contract::session::{SessionEvent, TaskStatus};

/// Schedule interface a block uses to walk its child frames.
pub(crate) trait Walker<'p> {
    fn plan(&self) -> &'p ValidPlan;
    fn cfg(&self) -> ExecCfg<'_>;
    fn walk(
        &self,
        f: FrameId,
        ledger: &mut RunLedger<'p, '_>,
        dispatch: &mut Vec<Unit<'p>>,
    ) -> Result<Walk, IllegalTransition>;
}

/// Whether a frame starts anew, writing its start, or is entered again on resume.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Fresh,
    Resumed,
}

/// What a block frame opens with: its round or item, the round before, and what it reads.
#[derive(Default)]
struct Opening {
    round: Option<u32>,
    item: Option<ItemKey>,
    prev: Option<(Value, Option<Staged>)>,
    first: Option<jiff::Timestamp>,
    outer: Option<Results>,
}

/// What a settled round decides the next one on.
struct Round<'r> {
    number: u32,
    result: &'r TaskResult,
    again: bool,
    concluded: bool,
    failed_itself: bool,
    first: Option<jiff::Timestamp>,
}

pub(crate) fn open<'p>(
    schedule: &dyn Walker<'p>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let Some(block) = t.block() else {
        return Ok(Walk::On);
    };
    if t.over.is_some() {
        return open_items(schedule, f, t, ledger, dispatch);
    }
    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
    let opening = Opening {
        round: block.looping.as_ref().map(|_| 1),
        ..Opening::default()
    };
    start(schedule, f, t, opening, Start::Fresh, ledger)?;
    enter(schedule, f, t, ledger, dispatch)
}

fn open_items<'p>(
    schedule: &dyn Walker<'p>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let cfg = schedule.cfg();
    let Some(keys) = fan_out_keys(f, t, ledger, |keys, frame| {
        keys.iter()
            .filter(|key| {
                let name = TaskName::instance(&t.name, key);
                !frame.results.contains_key(&name)
                    && !cfg
                        .prior
                        .is_some_and(|prior| prior.frames.contains_key(&frame.path(&name)))
            })
            .count()
    })?
    else {
        return Ok(Walk::On);
    };
    let frame = ledger.frame(f)?;
    let items: Vec<(ItemKey, Task, bool)> = keys
        .into_iter()
        .filter_map(|key| {
            let item = instance_task(t, &key);
            if frame.results.contains_key(&item.name) {
                return None;
            }
            let path = frame.path(&item.name);
            let begun = cfg
                .prior
                .is_some_and(|prior| prior.frames.contains_key(&path));
            Some((key, item, begun))
        })
        .collect();
    ledger.machine(f, &t.name)?.advance(TaskEvent::FannedOut)?;
    let per_element = per_element_deps(&ledger.visible(schedule.plan(), f)?, t);
    let base = inherited(schedule.plan(), ledger.frame(f)?, t);
    for (key, item, begun) in items {
        if !begun {
            if let Some(reason) = ledger.stop_reason(f, t, t.task.spends()) {
                let r = TaskResult::blocked(&reason);
                ledger.record(f, &item, r, reason.event(), Settles::Item)?;
                continue;
            }
            if let Some((r, event)) = instance_gate(t, &key, ledger.results(f)?, &per_element) {
                ledger.record(f, &item, r, event, Settles::Item)?;
                continue;
            }
        }
        let outer = match narrowed(t, &key, &base, &per_element) {
            Ok(outer) => outer,
            Err(note) => {
                ledger
                    .machine(f, &item.name)?
                    .advance(TaskEvent::Dispatched)?;
                let r = measured_failure(note);
                ledger.record(f, &item, r, TaskEvent::Failed, Settles::Item)?;
                continue;
            }
        };
        let opening = Opening {
            item: Some(key),
            outer: Some(outer),
            ..Opening::default()
        };
        let how = match begun {
            true => Start::Resumed,
            false => Start::Fresh,
        };
        start(schedule, f, t, opening, how, ledger)?;
    }
    enter(schedule, f, t, ledger, dispatch)
}

fn narrowed(
    block: &Task,
    key: &ItemKey,
    results: &Results,
    per_element: &BTreeSet<TaskName>,
) -> Result<Results, String> {
    let mut outer = results.clone();
    for d in per_element {
        let r = instance_result(d, key, results, per_element).into_owned();
        outer.retain(|name, _| !name.is_instance_of(d));
        outer.insert(d.clone(), r);
    }
    for reference in &block.keyed {
        if let Some(Value::Object(fields)) = outer
            .get_mut(&reference.task)
            .and_then(|r| r.output.as_mut())
        {
            narrow_keyed(fields, reference, key)?;
        }
    }
    Ok(outer)
}

fn fold(f: FrameId, t: &Task, ledger: &mut RunLedger<'_, '_>) -> Result<(), IllegalTransition> {
    let results = ledger.results(f)?;
    let settled: Vec<(ItemKey, TaskResult)> = fanout_items(t, results)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|key| {
            let r = results.get(&TaskName::instance(&t.name, &key))?.clone();
            Some((key, r))
        })
        .collect();
    let folded = fold_instances(settled);
    let event = fold_event(folded.status);
    ledger.record(f, t, folded, event, Settles::Node)
}

pub(crate) fn enter<'p>(
    schedule: &dyn Walker<'p>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let children = ledger
        .frame(f)?
        .open
        .get(&t.name)
        .cloned()
        .unwrap_or_default();
    for mut child in children {
        loop {
            if schedule.walk(child, ledger, dispatch)? == Walk::Stop {
                return Ok(Walk::Stop);
            }
            if !finished(schedule.plan(), ledger, child)? {
                break;
            }
            match close(schedule, f, t, child, ledger)? {
                Some(next) => child = next,
                None => break,
            }
        }
    }
    if t.over.is_some() && !ledger.frame(f)?.open.contains_key(&t.name) {
        fold(f, t, ledger)?;
    }
    Ok(Walk::On)
}

pub(crate) fn finished(
    plan: &ValidPlan,
    ledger: &RunLedger<'_, '_>,
    id: FrameId,
) -> Result<bool, IllegalTransition> {
    let frame = ledger.frame(id)?;
    Ok(frame.parked.is_empty()
        && frame.open.is_empty()
        && (ledger.concluded(id)
            || plan
                .topo_of(&frame.list)
                .all(|t| frame.results.contains_key(&t.name))))
}

fn start<'p>(
    schedule: &dyn Walker<'p>,
    f: FrameId,
    t: &'p Task,
    opening: Opening,
    how: Start,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<FrameId, IllegalTransition> {
    let (plan, cfg) = (schedule.plan(), schedule.cfg());
    let id = ledger.next_frame();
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
    let results = match opening.outer {
        Some(outer) => outer,
        None => inherited(plan, parent, t),
    };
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
        isolation: match t.isolation {
            Some(Isolation::Block) => None,
            own => own.or(parent.isolation),
        },
        worktree: match t.isolation {
            Some(Isolation::Block) => Some(
                parent
                    .path(&match &opening.item {
                        Some(key) => TaskName::instance(&t.name, key),
                        None => t.name.clone(),
                    })
                    .0,
            ),
            _ => parent.worktree.clone(),
        },
        ..Frame::root()
    };
    if let Some(prior) = cfg.prior {
        settled_before(&mut frame, id, plan, prior, cfg.early_completion);
    }
    if how == Start::Fresh {
        ledger.count_dispatch();
        journal(
            cfg,
            &SessionEvent::FrameStarted {
                task: path.0,
                at: at.to_string(),
            },
        );
    }
    let settled = ledger.results(f)?.contains_key(&name);
    if (opening.round.is_some() || opening.item.is_some()) && !settled {
        ledger.machine(f, &name)?.advance(TaskEvent::Dispatched)?;
    }
    ledger.push_frame(frame);
    ledger
        .frame_mut(f)?
        .open
        .entry(t.name.clone())
        .or_default()
        .push(id);
    Ok(id)
}

fn inherited(plan: &ValidPlan, parent: &Frame<'_>, block: &Task) -> Results {
    parent
        .results
        .selected(|name| plan.inherits(&parent.list, &block.name, &name.node()))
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

pub(crate) fn close<'p>(
    schedule: &dyn Walker<'p>,
    f: FrameId,
    t: &'p Task,
    child: FrameId,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<Option<FrameId>, IllegalTransition> {
    let (plan, cfg) = (schedule.plan(), schedule.cfg());
    if ledger.frame(child)?.handler().is_some() {
        return handler::next(plan, cfg, f, child, ledger);
    }
    let Some(block) = t.block() else {
        return Ok(None);
    };
    let frame = ledger.frame(child)?;
    let r = settled(plan, block, child, frame);
    if t.over.is_some() {
        let Some(key) = frame.item.clone() else {
            return Ok(None);
        };
        let settling = Settling {
            block: t,
            row: instance_task(t, &key),
            settles: Settles::Item,
            result: r,
            body: child,
            catch: None,
        };
        return handler::settle(plan, cfg, f, settling, ledger);
    }
    let looping = block.looping.as_ref();
    let again = looping.is_some_and(|l| {
        l.again
            .holds(passed_output(frame.results.get(&l.again.task)))
    });
    let concluded = frame.concluded.is_some();
    let failed_itself = handler::failed_itself(frame);
    let first = frame.body().and_then(|body| body.first);
    let round = frame.round;
    let prev_files = prev_files(
        t,
        block,
        frame.prefix.trim_end_matches('/'),
        |name| {
            frame
                .results
                .get(name)
                .is_some_and(|r| r.status == TaskStatus::Pass)
        },
        ledger,
    );
    let (Some(looping), Some(number)) = (looping, round) else {
        return handler::settle(plan, cfg, f, settling(t, r, child), ledger);
    };
    let r = match ledger.results(f)?.get(&TaskName::round(&t.name, number)) {
        Some(row) => row.clone(),
        None => {
            let event = settled_event(&r);
            ledger.record(f, &round_task(t, number), r.clone(), event, Settles::Item)?;
            r
        }
    };
    let settled = Round {
        number,
        result: &r,
        again,
        concluded,
        failed_itself,
        first,
    };
    if let Some(reason) = next_round(cfg, f, t, looping, &settled, ledger)? {
        journal(
            cfg,
            &SessionEvent::LoopStopped {
                task: ledger.frame(f)?.path(&t.name).0,
                round: number,
                reason,
            },
        );
        let result = loop_result(ledger.results(f)?, t, number).unwrap_or(r);
        return handler::settle(plan, cfg, f, settling(t, result, child), ledger);
    }
    handler::release(ledger, f, &t.name, child)?;
    let opening = Opening {
        round: Some(number + 1),
        prev: Some((r.output.clone().unwrap_or(Value::Null), prev_files)),
        first,
        ..Opening::default()
    };
    ledger.release_frame(child)?;
    start(schedule, f, t, opening, Start::Fresh, ledger).map(Some)
}

fn settling<'p>(t: &'p Task, result: TaskResult, body: FrameId) -> Settling<'p> {
    Settling {
        block: t,
        row: t.clone(),
        settles: Settles::Node,
        result,
        body,
        catch: None,
    }
}

fn passed_output(r: Option<&TaskResult>) -> Option<&Value> {
    r.filter(|r| r.status == TaskStatus::Pass)
        .and_then(|r| r.output.as_ref())
}

fn settled(plan: &ValidPlan, block: &Block, id: FrameId, frame: &Frame<'_>) -> TaskResult {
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
    let mut output = block
        .result
        .as_ref()
        .and_then(|name| frame.results.get(name))
        .and_then(|r| r.output.clone());
    let cost_usd = tasks
        .iter()
        .filter_map(|t| frame.results.get(&t.name))
        .map(|r| r.cost_usd)
        .sum();
    let mut export_error = None;
    if !block.exports.is_empty() {
        let mut fields = serde_json::Map::new();
        for (field, reference) in &block.exports {
            let value = passed_output(frame.results.get(&reference.task))
                .and_then(|value| value.get(&reference.field.0));
            match value {
                Some(value) => {
                    fields.insert(field.0.clone(), value.clone());
                }
                None => {
                    export_error = Some(format!(
                        "export {:?} requires a passing {} with field {:?}",
                        field.0, reference.task, reference.field.0
                    ));
                    break;
                }
            }
        }
        output = export_error.is_none().then_some(Value::Object(fields));
    }
    let status = match named.is_empty() && export_error.is_none() {
        true => TaskStatus::Pass,
        false => TaskStatus::Fail,
    };
    TaskResult {
        attempts: 1,
        cost_usd,
        output,
        note: export_error.or_else(|| {
            (!named.is_empty()).then(|| format!("required tasks failed: {}", named.join(", ")))
        }),
        ..TaskResult::undispatched(status, "")
    }
}

fn round_task(t: &Task, round: u32) -> Task {
    Task {
        name: TaskName::round(&t.name, round),
        ..t.clone()
    }
}

fn prev_files(
    t: &Task,
    block: &Block,
    frame_path: &str,
    passed: impl FnOnce(&TaskName) -> bool,
    ledger: &RunLedger<'_, '_>,
) -> Option<Staged> {
    let result = block.result_task()?;
    let source = result_source(t, frame_path, &ledger.rows)?;
    let captured = ledger.files.is_some_and(|files| files.has(&source.name));
    (!source.emits_files.is_empty() && (passed(&result.name) || captured)).then(|| Staged {
        name: TaskName::reserved(PREV_INPUT),
        task: source,
    })
}

fn next_round(
    cfg: ExecCfg<'_>,
    f: FrameId,
    t: &Task,
    looping: &Loop,
    round: &Round<'_>,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<Option<LoopStop>, IllegalTransition> {
    if round.result.status != TaskStatus::Pass {
        return Ok(Some(if round.failed_itself {
            LoopStop::Failure
        } else {
            enclosing_stop(ledger, f, t)
        }));
    }
    if round.concluded {
        return Ok(Some(LoopStop::Completed));
    }
    if !round.again {
        return Ok(Some(LoopStop::Condition));
    }
    if looping.rounds.is_some_and(|max| round.number >= max.get()) {
        return Ok(Some(LoopStop::Rounds));
    }
    if let (Some(limit), Some(first)) = (looping.duration, round.first)
        && past(first, limit.get())
    {
        return Ok(Some(LoopStop::Duration));
    }
    let spends = t.task.spends();
    if ledger.concluded(f) || ledger.stop_reason(f, t, spends).is_some() {
        return Ok(Some(enclosing_stop(ledger, f, t)));
    }
    if let Some(halt) = ledger.ceiling_reached(cfg.wall_clock, f, t, spends) {
        ledger.halt(halt)?;
        return Ok(Some(match halt {
            crate::plan::exec::halt::RunHalt::Budget => LoopStop::Budget,
            crate::plan::exec::halt::RunHalt::Time => LoopStop::Time,
            crate::plan::exec::halt::RunHalt::Dispatch => LoopStop::Dispatch,
        }));
    }
    Ok(None)
}

fn enclosing_stop(ledger: &RunLedger<'_, '_>, frame: FrameId, task: &Task) -> LoopStop {
    if ledger.concluded(frame) {
        return LoopStop::ParentCompleted;
    }
    match ledger.stop_reason(frame, task, task.task.spends()) {
        Some(BlockedReason::RequiredTaskFailed(_)) => LoopStop::ParentFailure,
        Some(BlockedReason::BudgetCeiling) => LoopStop::Budget,
        Some(BlockedReason::WallClockCeiling) => LoopStop::Time,
        Some(BlockedReason::DispatchCeiling) => LoopStop::Dispatch,
        _ => LoopStop::Failure,
    }
}

fn past(first: jiff::Timestamp, limit: Duration) -> bool {
    match jiff::SignedDuration::try_from(limit) {
        Ok(limit) => jiff::Timestamp::now().duration_since(first) >= limit,
        Err(_) => false,
    }
}

fn loop_result(results: &Results, t: &Task, rounds: u32) -> Option<TaskResult> {
    let last = results.get(&TaskName::round(&t.name, rounds))?.clone();
    let cost_usd = (1..=rounds)
        .filter_map(|n| results.get(&TaskName::round(&t.name, n)))
        .map(|r| r.cost_usd)
        .sum();
    Some(TaskResult { cost_usd, ..last })
}

pub(crate) fn resumed(
    cfg: ExecCfg<'_>,
    f: FrameId,
    t: &Task,
    ledger: &RunLedger<'_, '_>,
) -> Result<bool, IllegalTransition> {
    let Some(prior) = cfg.prior else {
        return Ok(false);
    };
    let frame = ledger.frame(f)?;
    if t.over.is_some() {
        return Ok(fanout_items(t, &frame.results).is_ok_and(|keys| {
            keys.iter().any(|key| {
                prior
                    .frames
                    .contains_key(&frame.path(&TaskName::instance(&t.name, key)))
            })
        }));
    }
    let first = match t.block().and_then(|block| block.looping.as_ref()) {
        Some(_) => TaskName::round(&t.name, 1),
        None => t.name.clone(),
    };
    Ok(prior.frames.contains_key(&frame.path(&first)))
}

pub(crate) fn reenter<'p>(
    schedule: &dyn Walker<'p>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let (Some(prior), Some(block)) = (schedule.cfg().prior, t.block()) else {
        return Ok(Walk::On);
    };
    if t.over.is_some() {
        return open_items(schedule, f, t, ledger, dispatch);
    }
    ledger.machine(f, &t.name)?.advance(TaskEvent::Dispatched)?;
    if block.looping.is_none() {
        start(schedule, f, t, Opening::default(), Start::Resumed, ledger)?;
        return enter(schedule, f, t, ledger, dispatch);
    }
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
        let frame = frame_of(n);
        prev_files(
            t,
            block,
            frame.as_str(),
            |name| {
                prior
                    .results
                    .get(&TaskName(format!("{frame}/{name}")))
                    .is_some_and(|r| r.status == TaskStatus::Pass)
            },
            ledger,
        )
    };
    let opening = Opening {
        round: Some(begun),
        prev: (begun > 1).then(|| (output_of(begun - 1), files_of(begun - 1))),
        first,
        ..Opening::default()
    };
    start(schedule, f, t, opening, Start::Resumed, ledger)?;
    enter(schedule, f, t, ledger, dispatch)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::plan::exec::block::inherited;
    use crate::plan::exec::frame::Frame;
    use crate::plan::exec::types::measured_failure;
    use crate::plan::ir::TaskName;
    use crate::plan::ir::scope::tests::{block, command, plan};

    #[test]
    fn a_block_frame_inherits_its_dependencies_their_ancestors_and_what_its_parent_inherited() {
        let valid = plan(json!([
            command("a", &[]),
            command("b", &["a"]),
            command("c", &[]),
            block("blk", &["b"], json!([command("x", &[])])),
        ]))
        .validate()
        .unwrap();
        let mut parent = Frame::root();
        for name in ["a", "b", "b[k]", "c", "c[k]", "outer"] {
            parent
                .results
                .insert(TaskName::from(name), measured_failure(name.into()));
        }
        let blk = valid.get(&TaskName::from("blk")).unwrap();
        let rows: Vec<String> = inherited(&valid, &parent, blk)
            .keys()
            .map(|name| name.0.clone())
            .collect();
        assert_eq!(rows, ["a", "b", "b[k]", "outer"]);
    }
    #[test]
    fn a_loop_names_the_scope_that_stopped_it_and_preserves_its_own_failure() {
        use crate::plan::exec::block::{Round, next_round};
        use crate::plan::exec::frame::ROOT;
        use crate::plan::exec::halt::RunHalt;
        use crate::plan::exec::run_ledger::RunLedger;
        use crate::plan::exec::types::{Clock, Completion, ExecCfg, TaskResult};
        use crucible_contract::frames::LoopStop;
        use crucible_contract::session::TaskStatus;
        use std::time::{Duration, Instant};
        let task = serde_json::from_value(command("loop", &[])).unwrap();
        let looping =
            serde_json::from_value(json!({"again":{"task":"step","field":"go"}})).unwrap();
        let mut sink = |_: &crate::plan::ir::Task, _: &TaskResult| {};
        let mut ledger = RunLedger::new(
            1.0,
            Clock {
                started: Instant::now(),
                before: Duration::ZERO,
                queued: None,
            },
            None,
            Duration::ZERO,
            100,
            None,
            &mut sink,
        );
        let result = TaskResult::undispatched(TaskStatus::Pass, "");
        let round = Round {
            number: 1,
            result: &result,
            again: true,
            concluded: false,
            failed_itself: false,
            first: None,
        };
        ledger.frame_mut(ROOT).unwrap().concluded = Some(Completion {
            task: TaskName::from("done"),
            reason: None,
        });
        assert_eq!(
            next_round(
                ExecCfg::default(),
                ROOT,
                &task,
                &looping,
                &round,
                &mut ledger
            )
            .unwrap(),
            Some(LoopStop::ParentCompleted)
        );
        ledger.frame_mut(ROOT).unwrap().concluded = None;
        ledger.frame_mut(ROOT).unwrap().failed = Some(TaskName::from("other"));
        assert_eq!(
            next_round(
                ExecCfg::default(),
                ROOT,
                &task,
                &looping,
                &round,
                &mut ledger
            )
            .unwrap(),
            Some(LoopStop::ParentFailure)
        );
        ledger.frame_mut(ROOT).unwrap().failed = None;
        ledger.halt = Some(RunHalt::Budget);
        ledger.dispatch_ceiling = 0;
        assert_eq!(
            next_round(
                ExecCfg::default(),
                ROOT,
                &task,
                &looping,
                &round,
                &mut ledger
            )
            .unwrap(),
            Some(LoopStop::Dispatch)
        );
        assert_eq!(ledger.halt, Some(RunHalt::Budget));
        let failed = TaskResult::undispatched(TaskStatus::Fail, "command failed");
        let round = Round {
            result: &failed,
            failed_itself: true,
            ..round
        };
        assert_eq!(
            next_round(
                ExecCfg::default(),
                ROOT,
                &task,
                &looping,
                &round,
                &mut ledger
            )
            .unwrap(),
            Some(LoopStop::Failure)
        );
    }
}
