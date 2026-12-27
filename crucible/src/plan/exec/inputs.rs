//! What a dispatched task reads: its dependencies' outputs and the files staged for it.

use std::collections::{BTreeMap, BTreeSet};

use crate::plan::exec::types::Results;
use serde_json::Value;

use crate::plan::exec::frame::Visible;
use crate::plan::exec::types::{PlanExit, TaskResult, execution};
use crate::plan::files::CapturedFiles;
use crate::plan::ir::{Decider, Join, PARAMS_INPUT, Stage, Task, TaskKind, TaskName, ValidPlan};
use crate::plan::task_runner::Staged;
use crucible_contract::path::{Component, Key, TaskPath};
use crucible_contract::session::TaskStatus;

/// Which producers' declared files are staged into `t` for this dispatch, each under the name
/// `t` reads it by.
///
/// A passing ancestor contributes, as it always has. A direct dependency that settled failing
/// contributes to a consumer joining `settled`, and to no one else: staging a failed
/// grandparent's evidence into a consumer that has no envelope entry for it would read as the
/// grandparent having passed.
///
/// Declared files stage from every ancestor, not only direct dependencies: a pipeline whose
/// third stage needs the first stage's artifact is the ordinary case, and requiring each hop to
/// re-emit what it received would reproduce by hand the state files this replaces.
///
/// A mapped ancestor is expanded into one stand-in per contributing instance, so a consumer is
/// handed `inputs/node[key]/<declared>` and the runner never has to know what `over` is. A block
/// stages its result's set from the block's last frame.
pub(crate) fn file_producers(
    visible: &Visible<'_>,
    t: &Task,
    results: &Results,
    files: Option<&CapturedFiles>,
    rows: &BTreeSet<TaskName>,
    reported: &[Reported<'_>],
) -> Vec<Staged> {
    let epilogue = t.stage == Stage::Epilogue;
    let contributes = |node: &Task, source: &TaskName, r: &TaskResult, reads: bool| match r.status {
        TaskStatus::Pass => true,
        TaskStatus::Fail => {
            let reads_failures =
                (t.join == Join::Settled && t.depends_on.contains(&node.name)) || reads;
            reads_failures && files.is_some_and(|files| files.has(source))
        }
        _ => false,
    };
    let sources = reported
        .iter()
        .flat_map(|group| {
            group
                .tasks
                .iter()
                .map(move |p| (*p, group.prefix, group.results, true))
        })
        .chain(
            visible
                .ancestors(t)
                .into_iter()
                .map(|(p, prefix)| (p, prefix, results, epilogue && p.stage == Stage::Iteration)),
        );
    let instance = |p: &Task, row: String| match p.block() {
        Some(_) => result_source(p, &row, rows),
        None => Some(execution(p, TaskName(row))),
    };
    let mut producers: Vec<Staged> = Vec::new();
    for (p, prefix, results, reads) in sources {
        if p.effective_files().is_empty() {
            continue;
        }
        if let Some(key) = visible.narrowed(&p.name) {
            let name = TaskName::instance(&p.name, key);
            if let Some(r) = results.get(&p.name)
                && let Some(task) = instance(p, format!("{prefix}{name}"))
                && contributes(p, &task.name, r, reads)
            {
                producers.push(Staged { name, task });
            }
        } else if p.over.is_some() {
            for (name, r) in results
                .iter()
                .filter(|(name, _)| name.is_instance_of(&p.name))
            {
                let Some(task) = instance(p, format!("{prefix}{name}")) else {
                    continue;
                };
                if contributes(p, &task.name, r, reads) {
                    producers.push(Staged {
                        name: name.clone(),
                        task,
                    });
                }
            }
        } else if let Some(r) = results.get(&p.name) {
            let task = match p.block() {
                Some(_) => {
                    let frame = match last_round(results, &p.name) {
                        Some(round) => TaskName::round(&p.name, round),
                        None => p.name.clone(),
                    };
                    match result_source(p, &format!("{prefix}{frame}"), rows) {
                        Some(task) => task,
                        None => continue,
                    }
                }
                None if prefix.is_empty() => p.clone(),
                None => Task {
                    name: TaskName(format!("{prefix}{}", p.name)),
                    ..p.clone()
                },
            };
            if contributes(p, &task.name, r, reads) {
                producers.push(Staged {
                    name: p.name.clone(),
                    task,
                });
            }
        }
    }
    producers
}

pub(crate) fn result_source(block: &Task, frame: &str, rows: &BTreeSet<TaskName>) -> Option<Task> {
    let result = block.block()?.result_task()?;
    if result.over.is_some() {
        return None;
    }
    let path = format!("{frame}/{}", result.name);
    let Some(inner) = result.block() else {
        return Some(Task {
            name: TaskName(path),
            ..result.clone()
        });
    };
    let frame = match inner.looping {
        Some(_) => {
            let path = TaskName(path);
            let of = TaskPath::parse(path.as_str(), |_| true).ok()?;
            let first = TaskName(format!("{path}["));
            let last = rows
                .range(first.clone()..)
                .take_while(|row| row.as_str().starts_with(first.as_str()))
                .filter_map(|row| round_of(row, &of))
                .max()?;
            TaskName::round(&path, last).0
        }
        None => path,
    };
    result_source(result, &frame, rows)
}

pub(crate) fn last_round(results: &Results, block: &TaskName) -> Option<u32> {
    let of = TaskPath::root(Component::new(block.as_str()));
    results.keys().filter_map(|name| round_of(name, &of)).max()
}

fn round_of(row: &TaskName, of: &TaskPath) -> Option<u32> {
    let path = TaskPath::parse(row.as_str(), |_| true).ok()?;
    if path.parent() != of.parent() || path.last().name != of.last().name {
        return None;
    }
    match path.last().key {
        Some(Key::Round(n)) => Some(n),
        Some(Key::Item(_)) | None => None,
    }
}

/// What a dispatched task reads, as JSON: its dependencies' contributions and, for a command or
/// evaluate task, the plan's bound parameters under [`PARAMS_INPUT`].
pub(crate) fn inputs_for(
    visible: &Visible<'_>,
    t: &Task,
    results: &Results,
    staged: &[Staged],
) -> BTreeMap<TaskName, Value> {
    let plan = visible.plan();
    let mut inputs = dependency_inputs(visible, t, results, staged);
    if let crate::plan::ir::inputs::InputDelivery::Observed(names) = &t.inputs {
        for name in names {
            if let Some(row) = results.get(name)
                && row.status == TaskStatus::Pass
                && let Some(output) = &row.output
            {
                inputs.insert(name.clone(), output.clone());
            }
        }
    }
    if matches!(
        t.task,
        TaskKind::Command { .. } | TaskKind::Evaluate { .. } | TaskKind::Call { .. }
    ) {
        let bound = &plan.plan().params;
        let params = match &t.params {
            None => bound
                .iter()
                .map(|(name, value)| (name.clone(), value.json()))
                .collect(),
            Some(reads) => reads
                .iter()
                .filter_map(|name| bound.get(name).map(|value| (name.clone(), value.json())))
                .collect(),
        };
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
    visible: &Visible<'_>,
    t: &Task,
    results: &Results,
    staged: &[Staged],
) -> BTreeMap<TaskName, Value> {
    if t.join != Join::Settled && t.inputs.is_legacy() {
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
            let mapped =
                visible.get(d).is_some_and(|t| t.over.is_some()) && visible.narrowed(d).is_none();
            let mut entry = settled_node_entry(mapped, d, results, staged)?;
            if !t.inputs.is_legacy() {
                if let Some(key) = visible.narrowed(d) {
                    entry.insert("key".to_owned(), Value::String(key.as_str().to_owned()));
                }
                if mapped {
                    entry.insert(
                        "empty_fold".to_owned(),
                        Value::Bool(
                            results
                                .get(d)
                                .and_then(|r| r.fanout.as_ref())
                                .is_some_and(|f| f.instances == 0),
                        ),
                    );
                }
            }
            Some((d.clone(), Value::Object(entry)))
        })
        .collect()
}

fn settled_node_entry(
    mapped: bool,
    node: &TaskName,
    results: &Results,
    staged: &[Staged],
) -> Option<serde_json::Map<String, Value>> {
    let r = results.get(node)?;
    let mut entry = settled_entry(r, node_staged(staged, node));
    if mapped {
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

fn node_staged(staged: &[Staged], node: &TaskName) -> bool {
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

/// Tasks an epilogue or handler task is told about, with the frame they settled in.
pub(crate) struct Reported<'r> {
    pub(crate) tasks: Vec<&'r Task>,
    pub(crate) prefix: &'r str,
    pub(crate) results: &'r Results,
}

impl<'r> Reported<'r> {
    pub(crate) fn main_graph(plan: &'r ValidPlan, results: &'r Results) -> Self {
        Reported {
            tasks: plan
                .tasks_topo()
                .filter(|t| t.stage == Stage::Iteration)
                .collect(),
            prefix: "",
            results,
        }
    }
}

fn reported_entries(reported: &[Reported<'_>], staged: &[Staged]) -> Value {
    let tasks: serde_json::Map<String, Value> = reported
        .iter()
        .flat_map(|group| {
            group.tasks.iter().filter_map(|t| {
                let entry = settled_node_entry(t.over.is_some(), &t.name, group.results, staged)?;
                Some((t.name.0.clone(), Value::Object(entry)))
            })
        })
        .collect();
    Value::Object(tasks)
}

/// What an epilogue task is told about the run it reports on: how dispatch ended, and one entry
/// per settled main-graph task. An epilogue task has no dependencies to read, so this is the
/// only channel by which it learns what happened.
pub(crate) fn main_graph_outcome(
    reported: &[Reported<'_>],
    exit: &PlanExit,
    staged: &[Staged],
) -> Value {
    serde_json::json!({
        "exit": exit.shutdown_token(),
        "tasks": reported_entries(reported, staged),
    })
}

pub(crate) fn handler_outcome(
    status: TaskStatus,
    exit: Option<&str>,
    reported: &[Reported<'_>],
    staged: &[Staged],
) -> Value {
    serde_json::json!({
        "status": status.as_str(),
        "exit": exit,
        "tasks": reported_entries(reported, staged),
    })
}

/// The parsed declared files a model-decided route reads, under each dependency that has one
/// staged for it, and the files that did not parse. `None` for a task that reads no files.
pub(crate) fn route_files(
    t: &Task,
    read_as: &dyn Fn(&TaskName) -> TaskName,
    staged: &[Staged],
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
        let producer = read_as(d);
        let Some(staged) = staged.iter().find(|p| p.name == producer) else {
            continue;
        };
        let mut entry = serde_json::Map::new();
        for path in files
            .iter()
            .filter(|path| staged.task.emits_files.iter().any(|f| &f.path == *path))
        {
            let Some(bytes) = captured.and_then(|captured| captured.read(&staged.task.name, path))
            else {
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
