//! A mapped block's item frames: one per item, each item's row, and the node's fold.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::exec::block::{Opening, Start, finished, settled, start};
use crate::plan::exec::fanout::{
    fanout_items, fold_event, fold_instances, instance_gate, instance_task, past_ceiling,
    per_element_deps, status_for_instance,
};
use crate::plan::exec::frame::{FrameId, Settling};
use crate::plan::exec::handler;
use crate::plan::exec::run_ledger::{RunLedger, Settles};
use crate::plan::exec::schedule::{Schedule, Unit, Walk};
use crate::plan::exec::{Prior, TaskResult, measured_failure};
use crate::plan::ir::{ItemKey, Task, TaskName};
use crate::plan::machine::TaskEvent;
use crucible_contract::session::TaskStatus;

pub(crate) fn open<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    ledger: &mut RunLedger<'p, '_>,
    dispatch: &mut Vec<Unit<'p>>,
) -> Result<Walk, IllegalTransition> {
    let keys = match fanout_items(t, ledger.results(f)?) {
        Ok(keys) => keys,
        Err(why) => {
            let r = TaskResult {
                attempts: 1,
                ..TaskResult::undispatched(TaskStatus::Fail, why)
            };
            ledger.record(f, t, r, TaskEvent::FanoutItemsInvalid, Settles::Node)?;
            return Ok(Walk::On);
        }
    };
    let begun = |key: &ItemKey| {
        let path = ledger
            .frame(f)
            .map(|frame| frame.path(&TaskName::instance(&t.name, key)));
        schedule
            .cfg
            .prior
            .zip(path.ok())
            .is_some_and(|(prior, path)| prior.frames.contains_key(&path))
    };
    let results = ledger.results(f)?;
    let fresh = keys
        .iter()
        .filter(|key| !results.contains_key(&TaskName::instance(&t.name, key)) && !begun(key))
        .count();
    if let Some(r) = past_ceiling(ledger, f, t, fresh) {
        ledger.record(f, t, r, TaskEvent::FanoutPastCeiling, Settles::Node)?;
        return Ok(Walk::On);
    }
    ledger.machine(f, &t.name)?.advance(TaskEvent::FannedOut)?;
    let per_element = per_element_deps(&ledger.visible(schedule.plan, f)?, t);
    for key in &keys {
        let item = instance_task(t, key);
        let results = ledger.results(f)?;
        if results.contains_key(&item.name) {
            continue;
        }
        let path = ledger.frame(f)?.path(&item.name);
        let begun = schedule
            .cfg
            .prior
            .is_some_and(|prior| prior.frames.contains_key(&path));
        if !begun {
            if let Some(reason) = ledger.stop_reason(f, t, t.task.spends()) {
                let r = TaskResult::blocked(&reason);
                ledger.record(f, &item, r, reason.event(), Settles::Item)?;
                continue;
            }
            if let Some((r, event)) = instance_gate(t, key, results, &per_element) {
                ledger.record(f, &item, r, event, Settles::Item)?;
                continue;
            }
        }
        let outer = match narrowed(t, key, results, &per_element) {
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
            item: Some(key.clone()),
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
    results: &BTreeMap<TaskName, TaskResult>,
    per_element: &BTreeSet<TaskName>,
) -> Result<BTreeMap<TaskName, TaskResult>, String> {
    let mut outer = results.clone();
    for d in per_element {
        let r = match results.get(&TaskName::instance(d, key)) {
            Some(r) => r.clone(),
            None => TaskResult::undispatched(
                status_for_instance(d, key, results, per_element),
                format!("{d} has no instance for {:?}", key.as_str()),
            ),
        };
        outer.retain(|name, _| !name.is_instance_of(d));
        outer.insert(d.clone(), r);
    }
    for reference in &block.keyed {
        let Some(Value::Object(fields)) = outer
            .get_mut(&reference.task)
            .and_then(|r| r.output.as_mut())
        else {
            continue;
        };
        let Some(field) = fields.get_mut(&reference.field.0) else {
            return Err(format!(
                "keyed {reference} is absent from what {} emitted",
                reference.task
            ));
        };
        let Value::Object(by_key) = field else {
            return Err(format!(
                "keyed {reference} is not an object keyed by element"
            ));
        };
        let Some(entry) = by_key.remove(key.as_str()) else {
            return Err(format!(
                "keyed {reference} has no entry for {:?}",
                key.as_str()
            ));
        };
        *field = entry;
    }
    Ok(outer)
}

pub(crate) fn enter<'p>(
    schedule: &Schedule<'p, '_>,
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
            if !finished(schedule.plan, ledger, child)? {
                break;
            }
            match close(schedule, f, t, child, ledger)? {
                Some(next) => child = next,
                None => break,
            }
        }
    }
    if !ledger.frame(f)?.open.contains_key(&t.name) {
        fold(f, t, ledger)?;
    }
    Ok(Walk::On)
}

fn close<'p>(
    schedule: &Schedule<'p, '_>,
    f: FrameId,
    t: &'p Task,
    child: FrameId,
    ledger: &mut RunLedger<'p, '_>,
) -> Result<Option<FrameId>, IllegalTransition> {
    if ledger.frame(child)?.handler().is_some() {
        return handler::next(schedule, f, child, ledger);
    }
    let (Some(block), Some(key)) = (t.block(), ledger.frame(child)?.item.clone()) else {
        return Ok(None);
    };
    let result = settled(schedule.plan, block, child, ledger.frame(child)?);
    let settling = Settling {
        block: t,
        row: instance_task(t, &key),
        settles: Settles::Item,
        result,
        body: child,
        catch: None,
    };
    handler::settle(schedule, f, settling, ledger)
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

pub(crate) fn resumed(
    prior: &Prior,
    f: FrameId,
    t: &Task,
    ledger: &RunLedger<'_, '_>,
) -> Result<bool, IllegalTransition> {
    let frame = ledger.frame(f)?;
    Ok(fanout_items(t, &frame.results).is_ok_and(|keys| {
        keys.iter().any(|key| {
            prior
                .frames
                .contains_key(&frame.path(&TaskName::instance(&t.name, key)))
        })
    }))
}
