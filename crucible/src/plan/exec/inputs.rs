//! What a dispatched task reads: its dependencies' outputs and the files staged for it.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::plan::exec::{PlanExit, TaskResult};
use crate::plan::files::CapturedFiles;
use crate::plan::ir::{
    Decider, ItemKey, Join, PARAMS_INPUT, Stage, Task, TaskKind, TaskName, ValidPlan,
};
use crucible_contract::session::TaskStatus;

/// Every task reachable backwards from `task`, in topological order.
///
/// Declared files stage from every ancestor, not only direct dependencies: a pipeline whose
/// third stage needs the first stage's artifact is the ordinary case, and requiring each hop to
/// re-emit what it received would reproduce by hand the state files this replaces.
fn ancestors<'a>(plan: &'a ValidPlan, task: &Task) -> Vec<&'a Task> {
    let mut wanted: BTreeSet<&TaskName> = task.depends_on.iter().collect();
    let mut found = Vec::new();
    for candidate in plan.tasks_topo().collect::<Vec<_>>().into_iter().rev() {
        if wanted.contains(&candidate.name) {
            wanted.extend(candidate.depends_on.iter());
            found.push(candidate);
        }
    }
    found.reverse();
    found
}

/// Which producers' declared files are staged into `t` for this dispatch.
///
/// A passing ancestor contributes, as it always has. A direct dependency that settled failing
/// contributes to a consumer joining `settled`, and to no one else: staging a failed
/// grandparent's evidence into a consumer that has no envelope entry for it would read as the
/// grandparent having passed.
///
/// A mapped ancestor is expanded into one stand-in per contributing instance, so a consumer is
/// handed `inputs/node[key]/<declared>` and the runner never has to know what `over` is.
pub(crate) fn file_producers(
    plan: &ValidPlan,
    t: &Task,
    results: &BTreeMap<TaskName, TaskResult>,
    files: Option<&CapturedFiles>,
) -> Vec<Task> {
    let epilogue = t.stage == Stage::Epilogue;
    let contributes = |node: &Task, candidate: &Task, r: &TaskResult| match r.status {
        TaskStatus::Pass => true,
        TaskStatus::Fail => {
            let reads_failures = (t.join == Join::Finished && t.depends_on.contains(&node.name))
                || (epilogue && node.stage == Stage::Iteration);
            reads_failures && files.is_some_and(|files| files.has(&candidate.name))
        }
        _ => false,
    };
    let main_graph = plan
        .tasks_topo()
        .filter(|p| epilogue && p.stage == Stage::Iteration);
    let mut producers: Vec<Task> = Vec::new();
    for p in main_graph.chain(ancestors(plan, t)) {
        if p.emits_files.is_empty() {
            continue;
        }
        if p.over.is_some() {
            for (name, r) in results
                .iter()
                .filter(|(name, _)| name.is_instance_of(&p.name))
            {
                let instance = Task {
                    name: name.clone(),
                    over: None,
                    max_fanout: None,
                    when: None,
                    revise: None,
                    ..p.clone()
                };
                if contributes(p, &instance, r) {
                    producers.push(instance);
                }
            }
        } else if let Some(r) = results.get(&p.name)
            && contributes(p, p, r)
        {
            producers.push(p.clone());
        }
    }
    producers
}

/// What a dispatched task reads, as JSON: its dependencies' contributions and, for a command or
/// evaluate task, the plan's bound parameters under [`PARAMS_INPUT`].
pub(crate) fn inputs_for(
    plan: &ValidPlan,
    t: &Task,
    results: &BTreeMap<TaskName, TaskResult>,
    staged: &[Task],
) -> BTreeMap<TaskName, Value> {
    let mut inputs = dependency_inputs(plan, t, results, staged);
    if matches!(
        t.task,
        TaskKind::Command { .. } | TaskKind::Evaluate { .. } | TaskKind::Call { .. }
    ) {
        let params = plan
            .plan()
            .params
            .iter()
            .map(|(name, value)| (name.clone(), value.json()))
            .collect();
        inputs.insert(TaskName::reserved(PARAMS_INPUT), Value::Object(params));
    }
    inputs
}

/// What a dispatched task reads from its dependencies, as JSON.
///
/// Under `all` and `passed` a dependency contributes its output directly, under its own name. A
/// failure keeps its output, so the selection is by status; a mapped node is exempt, because a
/// fold that settled `Fail` is what `join = "passed"` reduces over.
///
/// Under `settled` every declared dependency contributes one entry carrying its status, note,
/// output and staged-file flag, whatever it settled as. `staged` is the producer list this
/// dispatch is about to hand the runner, which is what makes the `files` flag mean "staged for
/// this consumer, in this run".
fn dependency_inputs(
    plan: &ValidPlan,
    t: &Task,
    results: &BTreeMap<TaskName, TaskResult>,
    staged: &[Task],
) -> BTreeMap<TaskName, Value> {
    if t.join != Join::Finished {
        return t
            .depends_on
            .iter()
            .filter_map(|d| {
                results
                    .get(d)
                    .filter(|r| !(r.status == TaskStatus::NotTaken && t.optional.contains(d)))
                    .filter(|r| {
                        r.fanout.is_some()
                            || matches!(r.status, TaskStatus::Pass | TaskStatus::Skipped)
                    })
                    .and_then(|r| r.output.clone())
                    .map(|v| (d.clone(), v))
            })
            .collect();
    }
    t.depends_on
        .iter()
        .filter_map(|d| {
            let entry = settled_node_entry(plan, d, results, staged)?;
            Some((d.clone(), Value::Object(entry)))
        })
        .collect()
}

fn settled_node_entry(
    plan: &ValidPlan,
    node: &TaskName,
    results: &BTreeMap<TaskName, TaskResult>,
    staged: &[Task],
) -> Option<serde_json::Map<String, Value>> {
    let r = results.get(node)?;
    let mut entry = settled_entry(r, node_staged(staged, node));
    if plan.get(node).is_some_and(|t| t.over.is_some()) {
        let per_instance: serde_json::Map<String, Value> = results
            .iter()
            .filter_map(|(name, r)| {
                let (_, key) = name.instance_of().filter(|(n, _)| *n == node.0)?;
                let files = staged.iter().any(|p| &p.name == name);
                Some((key.to_owned(), Value::Object(settled_entry(r, files))))
            })
            .collect();
        entry.insert("per_instance".to_string(), Value::Object(per_instance));
    }
    Some(entry)
}

fn node_staged(staged: &[Task], node: &TaskName) -> bool {
    staged
        .iter()
        .any(|p| &p.name == node || p.name.is_instance_of(node))
}

/// One dependency's entry in a settled join's inputs. The entry carries the output rather than
/// being it, so a consumer cannot read a failed dependency's reading without stepping past its
/// status.
pub(crate) fn settled_entry(r: &TaskResult, files: bool) -> serde_json::Map<String, Value> {
    let mut entry = serde_json::Map::new();
    entry.insert("status".to_string(), Value::from(r.status.as_str()));
    entry.insert(
        "note".to_string(),
        r.note.clone().map_or(Value::Null, Value::String),
    );
    entry.insert(
        "output".to_string(),
        r.output.clone().unwrap_or(Value::Null),
    );
    entry.insert("files".to_string(), Value::Bool(files));
    entry
}

/// What an epilogue task is told about the run it reports on: how dispatch ended, and one entry
/// per settled main-graph task. An epilogue task has no dependencies to read, so this is the
/// only channel by which it learns what happened.
pub(crate) fn main_graph_outcome(
    plan: &ValidPlan,
    results: &BTreeMap<TaskName, TaskResult>,
    exit: &PlanExit,
    staged: &[Task],
) -> Value {
    let tasks: serde_json::Map<String, Value> = plan
        .tasks_topo()
        .filter(|t| t.stage == Stage::Iteration)
        .filter_map(|t| {
            let entry = settled_node_entry(plan, &t.name, results, staged)?;
            Some((t.name.0.clone(), Value::Object(entry)))
        })
        .collect();
    serde_json::json!({
        "exit": exit.shutdown_token(),
        "tasks": Value::Object(tasks),
    })
}

/// The parsed declared files a model-decided route reads, under each dependency that has one
/// staged for it, and the files that did not parse. `None` for a task that reads no files.
pub(crate) fn route_files(
    t: &Task,
    key: Option<&ItemKey>,
    per_element: &BTreeSet<TaskName>,
    staged: &[Task],
    captured: Option<&CapturedFiles>,
) -> Option<(Value, Vec<String>)> {
    let TaskKind::Route {
        decider: Decider::Model { files, .. },
        ..
    } = &t.task
    else {
        return None;
    };
    if files.is_empty() {
        return None;
    }
    let mut by_task = serde_json::Map::new();
    let mut unparsed = Vec::new();
    for d in &t.depends_on {
        let producer = match key {
            Some(key) if per_element.contains(d) => TaskName::instance(d, key),
            _ => d.clone(),
        };
        let Some(staged_task) = staged.iter().find(|p| p.name == producer) else {
            continue;
        };
        let mut entry = serde_json::Map::new();
        for path in files
            .iter()
            .filter(|path| staged_task.emits_files.iter().any(|f| &f.path == *path))
        {
            let Some(bytes) = captured.and_then(|captured| captured.read(&producer, path)) else {
                continue;
            };
            let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                unparsed.push(format!("{producer}/{path}"));
                Value::Null
            });
            entry.insert(path.clone(), value);
        }
        if !entry.is_empty() {
            by_task.insert(d.0.clone(), Value::Object(entry));
        }
    }
    Some((Value::Object(by_task), unparsed))
}

/// Adds the files a route read but could not parse to its result's note.
pub(crate) fn note_unparsed(result: &mut TaskResult, unparsed: &[String]) {
    if unparsed.is_empty() {
        return;
    }
    let line = format!("files not JSON, read as null: {}", unparsed.join(", "));
    result.note = Some(match result.note.take() {
        Some(note) => format!("{note}; {line}"),
        None => line,
    });
}
