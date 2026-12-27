//! A mapped node's items, the instances it runs as, and the fold of what they did.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::plan::exec::types::Results;
use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::attempt::BatchItem;
use crate::plan::exec::dispatch::{Exempt, run_batch_with_retries, run_one, settle_result};
use crate::plan::exec::engine_settled::{decide_from_output, settles_in_engine};
use crate::plan::exec::frame::{Frame, FrameId, Visible};
use crate::plan::exec::halt::RunHalt;
use crate::plan::exec::inputs::{note_unparsed, route_files, settled_entry};
use crate::plan::exec::run_ledger::RunLedger;
use crate::plan::exec::types::{
    ExecCfg, FanoutSummary, Prepared, Settles, TaskResult, instance_task, measured_failure,
    satisfies_all,
};
use crate::plan::ir::over::Over;
use crate::plan::ir::{
    Decider, FILES_INPUT, ITEM_INPUT, ItemKey, Join, OutputRef, Task, TaskKind, TaskName, aligned,
    declared_questions,
};
use crate::plan::machine::{BlockedReason, TaskEvent};
use crate::plan::task_runner::{Staged, TaskRunner};
use crucible_contract::decision::{Question, QuestionId};
use crucible_contract::session::TaskStatus;

/// Read the items a mapped task fans out over, or say why it cannot.
pub(crate) fn fanout_items(node: &Task, results: &Results) -> Result<Vec<ItemKey>, String> {
    let reference = match node.over.as_ref() {
        None => return Err("not a mapped task".to_string()),
        Some(Over::Ref(reference)) => reference,
        Some(given) => {
            return given
                .given()
                .unwrap_or_else(|| Ok(Vec::new()))
                .map_err(|error| error.to_string());
        }
    };
    // A failure keeps its output, and a list read off a failed discovery is not a list.
    let produced = results
        .get(&reference.task)
        .filter(|r| r.status == TaskStatus::Pass)
        .and_then(|r| r.output.as_ref())
        .ok_or_else(|| format!("{} produced no output to map over", reference.task))?;
    let list = produced
        .get(&reference.field.0)
        .ok_or_else(|| format!("{reference} is absent from what {} emitted", reference.task))?
        .as_array()
        .ok_or_else(|| format!("{reference} is not a list"))?;
    if let Some(bound) = node.max_fanout
        && list.len() > bound as usize
    {
        return Err(format!(
            "{reference} has {} items; max_fanout is {bound}. A discovery that returns more than \
             expected is a fact about the discovery, not a licence to run wider",
            list.len()
        ));
    }
    let mut keys: Vec<ItemKey> = Vec::with_capacity(list.len());
    for (position, item) in list.iter().enumerate() {
        let key = item.as_str().ok_or_else(|| {
            format!("{reference}[{position}] is not a string; a mapped item is its own key")
        })?;
        let key = ItemKey::new(key).map_err(|why| {
            format!("{reference}[{position}] = {key:?} cannot name an instance: {why}")
        })?;
        if keys.contains(&key) {
            return Err(format!(
                "{reference} repeats {:?}; two instances cannot share a key",
                key.as_str()
            ));
        }
        keys.push(key);
    }
    Ok(keys)
}

/// The event a fan-out node settles on, given the status its instances folded to.
pub(crate) fn fold_event(status: TaskStatus) -> TaskEvent {
    match status {
        TaskStatus::Pass => TaskEvent::InstancesPassed,
        TaskStatus::NotTaken => TaskEvent::InstancesNotTaken,
        _ => TaskEvent::InstancesFailed,
    }
}

/// Fold what the instances did into the one result the graph sees for the node.
///
/// The node is required or advisory as a whole, so every instance has to pass for it to pass. A
/// dependent that wants whatever survived says so with `join = "passed"`, which is the vocabulary
/// that already exists; a fan-out needs no join of its own.
pub(crate) fn fold_instances(settled: Vec<(ItemKey, TaskResult)>) -> TaskResult {
    let count = |status: TaskStatus| settled.iter().filter(|(_, r)| r.status == status).count();
    let passed = count(TaskStatus::Pass);
    let not_taken = count(TaskStatus::NotTaken);
    let failed = settled.len() - passed - not_taken;
    let cost: f64 = settled.iter().map(|(_, r)| r.cost_usd).sum();
    // Only passing instances feed a downstream join. A failed instance contributed nothing, and
    // a null under its key reads as "it ran and found nothing", which is a different claim.
    let outputs: serde_json::Map<String, Value> = settled
        .iter()
        .filter(|(_, r)| r.status == TaskStatus::Pass)
        .map(|(key, r)| (key.to_string(), r.output.clone().unwrap_or(Value::Null)))
        .collect();
    let note = (failed > 0).then(|| {
        let names: Vec<&str> = settled
            .iter()
            .filter(|(_, r)| !matches!(r.status, TaskStatus::Pass | TaskStatus::NotTaken))
            .map(|(key, _)| key.as_str())
            .collect();
        format!(
            "{failed} of {} instances failed: {}",
            settled.len(),
            names.join(", ")
        )
    });
    let status = if failed > 0 {
        TaskStatus::Fail
    } else if !settled.is_empty() && passed == 0 {
        TaskStatus::NotTaken
    } else {
        TaskStatus::Pass
    };
    TaskResult {
        attempts: 1,
        cost_usd: cost,
        output: Some(serde_json::json!({
            "instances": settled.len(),
            "passed": passed,
            "failed": failed,
            "not_taken": not_taken,
            "outputs": Value::Object(outputs),
        })),
        note,
        fanout: Some(FanoutSummary {
            instances: settled.len(),
            passed,
            failed,
            not_taken,
        }),
        ..TaskResult::undispatched(status, "")
    }
}

/// The dependencies `t` reads per element: those mapped over the same list it maps over.
pub(crate) fn per_element_deps(visible: &Visible<'_>, t: &Task) -> BTreeSet<TaskName> {
    if t.over.is_none() {
        return BTreeSet::new();
    }
    t.depends_on
        .iter()
        .filter(|d| visible.get(d).is_some_and(|dep| aligned(t, dep)))
        .cloned()
        .collect()
}

/// The status of `d` as instance `key` of a mapped task sees it: an aligned dependency's
/// instance for the same key, read as blocked when it has none unless its node was not taken.
pub(crate) fn status_for_instance(
    d: &TaskName,
    key: &ItemKey,
    results: &Results,
    per_element: &BTreeSet<TaskName>,
) -> TaskStatus {
    let node = results.get(d).map(|r| r.status);
    if !per_element.contains(d) {
        return node.unwrap_or(TaskStatus::Blocked);
    }
    match results.get(&TaskName::instance(d, key)) {
        Some(r) => r.status,
        None if node == Some(TaskStatus::NotTaken) => TaskStatus::NotTaken,
        None => TaskStatus::Blocked,
    }
}

/// What instance `key` of mapped `t` settles as without dispatch, read against the instances of
/// its aligned dependencies for the same key. `None` when it runs.
pub(crate) fn instance_gate(
    t: &Task,
    key: &ItemKey,
    results: &Results,
    per_element: &BTreeSet<TaskName>,
) -> Option<(TaskResult, TaskEvent)> {
    if per_element.is_empty() {
        return None;
    }
    let status = |d: &TaskName| status_for_instance(d, key, results, per_element);
    let not_taken =
        |event, note: String| Some((TaskResult::undispatched(TaskStatus::NotTaken, note), event));
    if let Some(
        when @ (crate::plan::ir::predicate::Predicate::All(_)
        | crate::plan::ir::predicate::Predicate::Any(_)),
    ) = &t.when
    {
        let sources: Vec<_> = when
            .leaves()
            .into_iter()
            .filter_map(|leaf| leaf.task())
            .collect();
        if sources.iter().any(|source| per_element.contains(*source))
            && (t.join != Join::All
                || sources.iter().all(|source| {
                    matches!(status(source), TaskStatus::Pass | TaskStatus::NotTaken)
                }))
            && let Some(note) = when.unmet(&mut |source| {
                let name = if per_element.contains(source) {
                    TaskName::instance(source, key)
                } else {
                    source.clone()
                };
                results
                    .get(&name)
                    .filter(|r| r.status == TaskStatus::Pass)
                    .and_then(|r| r.output.as_ref())
            })
        {
            return not_taken(TaskEvent::ConditionUnmet, note);
        }
    }
    if let Some(when) = t
        .when
        .as_ref()
        .filter(|w| w.task().is_some_and(|source| per_element.contains(source)))
        && let Some(task) = when.task()
    {
        let source = TaskName::instance(task, key);
        match status(task) {
            TaskStatus::NotTaken => {
                return not_taken(
                    TaskEvent::BranchNotTaken,
                    format!("{} {source} was not taken", when.source_noun()),
                );
            }
            TaskStatus::Pass => {
                let output = results.get(&source).and_then(|r| r.output.as_ref());
                if let Some(note) = when.renamed(&|_| source.clone()).unmet(&mut |_| output) {
                    return not_taken(TaskEvent::ConditionUnmet, note);
                }
            }
            _ if t.join != Join::All => {
                return not_taken(
                    TaskEvent::ConditionUnmet,
                    format!("{} {source} did not decide", when.source_noun()),
                );
            }
            _ => {}
        }
    }
    let blocked = || {
        let reason = BlockedReason::DependencyDidNotPass;
        Some((TaskResult::blocked(&reason), reason.event()))
    };
    match t.join {
        Join::All => {
            if let Some(d) = per_element
                .iter()
                .find(|d| !t.optional.contains(*d) && status(d) == TaskStatus::NotTaken)
            {
                return not_taken(
                    TaskEvent::BranchNotTaken,
                    format!("dependency {} was not taken", TaskName::instance(d, key)),
                );
            }
            if per_element.iter().any(|d| !satisfies_all(t, d, status(d))) {
                return blocked();
            }
        }
        Join::Passed => {
            let any = t.depends_on.iter().any(|d| {
                if per_element.contains(d) {
                    status(d) == TaskStatus::Pass
                } else {
                    results.get(d).is_some_and(TaskResult::contributed)
                }
            });
            if !any {
                return blocked();
            }
        }
        Join::Settled => {}
    }
    None
}

pub(crate) fn instance_result<'a>(
    d: &TaskName,
    key: &ItemKey,
    results: &'a Results,
    per_element: &BTreeSet<TaskName>,
) -> Cow<'a, TaskResult> {
    match results.get(&TaskName::instance(d, key)) {
        Some(r) => Cow::Borrowed(r),
        None => Cow::Owned(TaskResult::undispatched(
            status_for_instance(d, key, results, per_element),
            format!("{d} has no instance for {:?}", key.as_str()),
        )),
    }
}

pub(crate) fn narrow_keyed(
    fields: &mut serde_json::Map<String, Value>,
    reference: &OutputRef,
    key: &ItemKey,
) -> Result<(), String> {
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
    Ok(())
}

/// What instance `key` of mapped `node` reads: the node's inputs with each aligned dependency
/// replaced by its instance for the same key, each keyed field narrowed to the key's entry, and
/// the key itself under [`ITEM_INPUT`].
fn instance_inputs(
    node: &Task,
    key: &ItemKey,
    base: &BTreeMap<TaskName, Value>,
    results: &Results,
    per_element: &BTreeSet<TaskName>,
    staged: &[Staged],
) -> Result<BTreeMap<TaskName, Value>, String> {
    let mut inputs = base.clone();
    for d in per_element {
        let instance = TaskName::instance(d, key);
        inputs.remove(d);
        let r = instance_result(d, key, results, per_element);
        match if node.inputs.is_legacy() {
            node.join
        } else {
            Join::Settled
        } {
            Join::Settled => {
                let files = staged.iter().any(|p| p.name == instance);
                let mut entry = settled_entry(&r, files);
                if !node.inputs.is_legacy() {
                    entry.insert("key".to_owned(), Value::String(key.as_str().to_owned()));
                }
                inputs.insert(d.clone(), Value::Object(entry));
            }
            Join::All | Join::Passed => {
                if matches!(r.status, TaskStatus::Pass | TaskStatus::Skipped)
                    && let Some(output) = &r.output
                {
                    inputs.insert(d.clone(), output.clone());
                }
            }
        }
    }
    for reference in &node.keyed {
        let Some(entry) = inputs.get_mut(&reference.task) else {
            continue;
        };
        if !node.inputs.is_legacy()
            && node.join != Join::Settled
            && entry.get("status").and_then(Value::as_str) != Some("pass")
        {
            continue;
        }
        let output = match if node.inputs.is_legacy() {
            node.join
        } else {
            Join::Settled
        } {
            Join::Settled => entry.get_mut("output"),
            Join::All | Join::Passed => Some(entry),
        };
        if let Some(Value::Object(fields)) = output {
            narrow_keyed(fields, reference, key)?;
        }
    }
    inputs.insert(
        TaskName::reserved(ITEM_INPUT),
        Value::String(key.to_string()),
    );
    Ok(inputs)
}

/// One element of a mapped output-decided route. An aligned source answers from its instance;
/// any other source answers from an object keyed by element under each question id.
fn decide_instance(
    questions: &BTreeMap<QuestionId, Question>,
    source: &TaskName,
    key: &ItemKey,
    inputs: &BTreeMap<TaskName, Value>,
    per_element: &BTreeSet<TaskName>,
    join: Join,
) -> TaskResult {
    let output = match (inputs.get(source), join) {
        (Some(entry), Join::Settled) => entry.get("output").cloned(),
        (output, _) => output.cloned(),
    };
    let Some(output) = output.filter(|o| !o.is_null()) else {
        return measured_failure(format!("source {source} contributed no output"));
    };
    if per_element.contains(source) {
        return decide_from_output(
            &BTreeMap::from([(source.clone(), output)]),
            questions,
            source,
        );
    }
    let mut answers = serde_json::Map::new();
    for id in questions.keys() {
        match output.get(id.as_str()) {
            Some(Value::Object(by_key)) => match by_key.get(key.as_str()) {
                Some(answer) => {
                    answers.insert(id.to_string(), answer.clone());
                }
                None => {
                    return measured_failure(format!(
                        "{source}.{id} has no entry for {:?}",
                        key.as_str()
                    ));
                }
            },
            Some(other) => {
                return measured_failure(format!(
                    "{source}.{id} is {other}, not an object keyed by element"
                ));
            }
            None => return measured_failure(format!("{source} emitted no field {id:?}")),
        }
    }
    decide_from_output(
        &BTreeMap::from([(source.clone(), Value::Object(answers))]),
        questions,
        source,
    )
}

fn past_ceiling(
    ledger: &RunLedger<'_, '_>,
    f: FrameId,
    node: &Task,
    items: usize,
) -> Option<TaskResult> {
    let items = u64::try_from(items).unwrap_or(u64::MAX);
    if !ledger.capped(f, node) || ledger.fits(items) {
        return None;
    }
    Some(measured_failure(format!(
        "{} has {items} items to run, which would take the run past its dispatch ceiling of {} \
         ({} dispatched so far)",
        node.name, ledger.dispatch_ceiling, ledger.dispatches
    )))
}

pub(crate) fn fan_out_keys(
    f: FrameId,
    node: &Task,
    ledger: &mut RunLedger<'_, '_>,
    fresh: impl FnOnce(&[ItemKey], &Frame<'_>) -> usize,
) -> Result<Option<Vec<ItemKey>>, IllegalTransition> {
    let keys = match fanout_items(node, ledger.results(f)?) {
        Ok(keys) => keys,
        Err(why) => {
            let r = measured_failure(why);
            ledger.record(f, node, r, TaskEvent::FanoutItemsInvalid, Settles::Node)?;
            return Ok(None);
        }
    };
    let count = fresh(&keys, ledger.frame(f)?);
    if let Some(r) = past_ceiling(ledger, f, node, count) {
        ledger.record(f, node, r, TaskEvent::FanoutPastCeiling, Settles::Node)?;
        return Ok(None);
    }
    Ok(Some(keys))
}

pub(crate) fn settle_stopped(
    f: FrameId,
    t: &Task,
    reason: &BlockedReason,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<(), IllegalTransition> {
    // A node whose lanes an interrupted run partly settled folds them as the live
    // run did.
    let results = ledger.results(f)?;
    let partial = fanout_items(t, results).ok().filter(|keys| {
        keys.iter()
            .any(|key| results.contains_key(&TaskName::instance(&t.name, key)))
    });
    let Some(keys) = partial else {
        let r = TaskResult::blocked(reason);
        return ledger.record(f, t, r, reason.event(), Settles::Node);
    };
    ledger.machine(f, &t.name)?.advance(TaskEvent::FannedOut)?;
    let mut settled = Vec::new();
    for key in keys {
        let instance = instance_task(t, &key);
        let found = ledger.results(f)?.get(&instance.name).cloned();
        let r = match found {
            Some(r) => r,
            None => {
                let r = TaskResult::blocked(reason);
                ledger.record(f, &instance, r.clone(), reason.event(), Settles::Item)?;
                r
            }
        };
        settled.push((key, r));
    }
    let folded = fold_instances(settled);
    let event = fold_event(folded.status);
    ledger.record(f, t, folded, event, Settles::Node)
}

pub(crate) fn dispatch_node(
    visible: &Visible<'_>,
    cfg: ExecCfg<'_>,
    f: FrameId,
    node: &Task,
    prepared: Prepared,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<bool, IllegalTransition> {
    let Prepared {
        producers: staged,
        inputs: base,
    } = prepared;
    let Some(keys) = fan_out_keys(f, node, ledger, |keys, frame| {
        keys.iter()
            .filter(|key| {
                let name = TaskName::instance(&node.name, key);
                !frame.results.contains_key(&name)
                    && !cfg
                        .prior
                        .is_some_and(|prior| prior.child_holds.contains_key(&frame.path(&name)))
            })
            .count()
    })?
    else {
        return Ok(true);
    };
    let instances: Vec<Task> = keys.iter().map(|key| instance_task(node, key)).collect();
    let frame = ledger.frame(f)?;
    let runs: Vec<Task> = instances
        .iter()
        .map(|instance| frame.named(instance).into_owned())
        .collect();
    // An instance an interrupted run already settled keeps that result and is
    // not dispatched again.
    let results = ledger.results(f)?;
    let mut folded: BTreeMap<&TaskName, TaskResult> = instances
        .iter()
        .filter_map(|instance| Some((&instance.name, results.get(&instance.name)?.clone())))
        .collect();
    // An instance is staged under its own name: it runs in its own root, and
    // the node itself never runs.
    let producers: Vec<&Staged> = staged.iter().collect();
    let aligned_deps = per_element_deps(visible, node);
    let refused = instances
        .iter()
        .zip(&runs)
        .zip(&keys)
        .filter(|((instance, _), _)| !folded.contains_key(&instance.name))
        .find_map(|((_, run), key)| {
            let own: Vec<&Staged> = producers
                .iter()
                .copied()
                .filter(|p| {
                    aligned_deps
                        .iter()
                        .all(|d| !p.name.is_instance_of(d) || p.name == TaskName::instance(d, key))
                })
                .collect();
            runner.stage(run, &own).err()
        });
    if let Some(why) = refused {
        ledger.blocked(f, node, BlockedReason::StagingRefused(why), Settles::Node)?;
        return Ok(false);
    }
    ledger
        .machine(f, &node.name)?
        .advance(TaskEvent::FannedOut)?;
    let per_element = aligned_deps;
    let staged: &[Staged] = &staged;
    // An instance its aligned dependencies gate, whose keyed inputs do not
    // narrow, or that an output-decided route answers settles here, undispatched.
    let mut prepared: BTreeMap<TaskName, BTreeMap<TaskName, Value>> = BTreeMap::new();
    let mut unparsed: BTreeMap<TaskName, Vec<String>> = BTreeMap::new();
    for (instance, key) in instances.iter().zip(&keys) {
        if folded.contains_key(&instance.name) {
            continue;
        }
        let results = ledger.results(f)?;
        let settled_here = match instance_gate(node, key, results, &per_element) {
            Some(gated) => Some(gated),
            None => match instance_inputs(node, key, &base, results, &per_element, staged) {
                Err(note) => Some((measured_failure(note), TaskEvent::Failed)),
                Ok(mut inputs) => match &node.task {
                    TaskKind::Route {
                        questions,
                        decider: Decider::Output { task: source },
                    } => {
                        let read = if per_element.contains(source) {
                            &inputs
                        } else {
                            &base
                        };
                        let r = match declared_questions(&node.name, questions) {
                            Ok(questions) => decide_instance(
                                &questions,
                                source,
                                key,
                                read,
                                &per_element,
                                node.join,
                            ),
                            Err(e) => measured_failure(e.to_string()),
                        };
                        let event = if r.status == TaskStatus::Pass {
                            TaskEvent::Passed
                        } else {
                            TaskEvent::Failed
                        };
                        Some((r, event))
                    }
                    _ => {
                        let read_as = |d: &TaskName| match per_element.contains(d) {
                            true => TaskName::instance(d, key),
                            false => d.clone(),
                        };
                        if let Some((files, bad)) = route_files(node, &read_as, staged, cfg.files) {
                            inputs.insert(TaskName::reserved(FILES_INPUT), files);
                            unparsed.insert(instance.name.clone(), bad);
                        }
                        prepared.insert(instance.name.clone(), inputs);
                        None
                    }
                },
            },
        };
        if let Some((r, event)) = settled_here {
            if r.attempts > 0 {
                ledger
                    .machine(f, &instance.name)?
                    .advance(TaskEvent::Dispatched)?;
                if settles_in_engine(&node.task) {
                    ledger.count_dispatch();
                }
            }
            ledger.record(f, instance, r.clone(), event, Settles::Item)?;
            folded.insert(&instance.name, r);
        }
    }
    let item_inputs = |name: &TaskName| prepared.get(name).cloned().unwrap_or_default();
    // Each instance settles in its own right, so a reader sees one row per item
    // rather than one row standing for all of them.
    let mut settled: Vec<(ItemKey, TaskResult)> = Vec::new();
    if ledger.frame(f)?.isolated(node) || matches!(node.task, TaskKind::Call { .. }) {
        let batch: Vec<BatchItem<'_>> = instances
            .iter()
            .zip(&runs)
            .filter(|(task, _)| !folded.contains_key(&task.name))
            .map(|(task, run)| BatchItem {
                task: run,
                attempt: 1,
                inputs: item_inputs(&task.name),
            })
            .collect();
        let held = ledger.held(f, node, node.task.spends());
        let mut exempt = Exempt::default();
        for run in &runs {
            exempt.hold(&run.name, held);
        }
        let (batch_results, overrun) = run_batch_with_retries(batch, cfg, runner, ledger, &exempt);
        ledger.overrun(node.stage, overrun)?;
        let mut live = batch_results.into_iter();
        for (instance, key) in instances.iter().zip(&keys) {
            if let Some(result) = folded.get(&instance.name) {
                settled.push((key.clone(), result.clone()));
                continue;
            }
            let Some((run, result, event)) = live.next() else {
                break;
            };
            let result =
                settle_instance(f, instance, run, (result, event), &unparsed, runner, ledger)?;
            settled.push((key.clone(), result));
        }
    } else {
        // Instances of a shared-workspace node are one serial task each: they
        // write the same tree and the same result file, so the next one is not
        // dispatched until this one has settled.
        for ((instance, run), key) in instances.iter().zip(&runs).zip(&keys) {
            if let Some(result) = folded.get(&instance.name) {
                settled.push((key.clone(), result.clone()));
                continue;
            }
            if cfg.stop_requested() {
                ledger.interrupted = true;
                return Ok(false);
            }
            let spends = node.task.spends();
            if spends && ledger.spent >= ledger.budget {
                ledger.halt(RunHalt::Budget)?;
            } else if ledger.clock.past(cfg.wall_clock) {
                ledger.halt(RunHalt::Time)?;
            }
            if let Some(reason) = ledger.task_stop(f, node, spends) {
                let r = TaskResult::blocked(&reason);
                settled.push((key.clone(), r.clone()));
                ledger.record(f, instance, r, reason.event(), Settles::Item)?;
                continue;
            }
            let held = ledger.held(f, node, spends);
            let (result, event, overrun) =
                run_one(run, item_inputs(&instance.name), cfg, runner, ledger, held);
            ledger.overrun(node.stage, overrun)?;
            let result =
                settle_instance(f, instance, run, (result, event), &unparsed, runner, ledger)?;
            settled.push((key.clone(), result));
        }
    }
    let folded = fold_instances(settled);
    let event = fold_event(folded.status);
    ledger.record(f, node, folded, event, Settles::Node)?;
    Ok(true)
}

fn settle_instance(
    f: FrameId,
    instance: &Task,
    run: &Task,
    (mut result, mut event): (TaskResult, TaskEvent),
    unparsed: &BTreeMap<TaskName, Vec<String>>,
    runner: &mut dyn TaskRunner,
    ledger: &mut RunLedger<'_, '_>,
) -> Result<TaskResult, IllegalTransition> {
    if result.attempts > 0 {
        ledger
            .machine(f, &instance.name)?
            .advance(TaskEvent::Dispatched)?;
        note_unparsed(
            &mut result,
            unparsed
                .get(&instance.name)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        );
        settle_result(runner, run, &mut result, &mut event);
    }
    ledger.record(f, instance, result.clone(), event, Settles::Item)?;
    Ok(result)
}
