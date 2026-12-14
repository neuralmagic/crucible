//! Passes over a compiled task list: field routes, `others()`, `otherwise`, revise bodies.

use std::collections::{BTreeMap, BTreeSet};

use crucible_contract::decision::{CompiledQuestion, Label, Question, QuestionId};

use crate::plan::ir::predicate::Predicate;
use crate::plan::ir::scope::{Placed, placed, resolve_path};
use crate::plan::ir::{Decider, EngineOp, Stage, Task, TaskKind, TaskName, When};
use crate::plan::starlark::error::CompileError;
use crate::plan::starlark::state::{CompileState, at_task, each_task_mut, engine};

type Result<T> = std::result::Result<T, CompileError>;

/// Add the route behind each `when` that reads a task's field, right after its producer.
pub(crate) fn add_field_routes(tasks: &mut Vec<Task>, state: &CompileState) -> Result<()> {
    let read: BTreeSet<TaskName> = tasks
        .iter()
        .flat_map(|task| {
            task.when
                .iter()
                .flat_map(Predicate::leaves)
                .filter_map(Predicate::route)
        })
        .map(|when| when.task.clone())
        .collect();
    let routes: Vec<(TaskName, TaskName, QuestionId, Question)> = state
        .context_mut()
        .field_routes
        .iter()
        .filter(|(name, _)| read.contains(*name))
        .map(|(name, route)| {
            (
                name.clone(),
                route.producer.clone(),
                route.question.clone(),
                route.asked.clone(),
            )
        })
        .collect();
    for (name, producer, question, asked) in routes.into_iter().rev() {
        let Some(at) = tasks.iter().position(|task| task.name == producer) else {
            continue;
        };
        if tasks[at].over.is_some() {
            let reader = tasks
                .iter()
                .find(|task| {
                    task.when.as_ref().is_some_and(|when| {
                        when.leaves().iter().any(|leaf| leaf.task() == Some(&name))
                    })
                })
                .map_or_else(|| producer.clone(), |task| task.name.clone());
            return Err(at_task(
                state,
                &reader,
                CompileError::WhenFieldOfMappedTask {
                    reference: format!("{producer}.{question}"),
                },
            ));
        }
        let route = Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(question, CompiledQuestion::Declared(asked))]),
                decider: Decider::Output {
                    task: producer.clone(),
                },
            },
            depends_on: vec![producer],
            required: tasks[at].required,
            stage: tasks[at].stage,
            ..engine(&name.0, EngineOp::Propose, None, Vec::new())
        };
        tasks.insert(at + 1, route);
    }
    Ok(())
}

/// Replace `others()` with every main-graph task that no `others()` task feeds.
pub(crate) fn expand_others(tasks: &mut [Task], state: &CompileState) -> Result<()> {
    let others: BTreeSet<TaskName> = {
        let context = state.context_mut();
        tasks
            .iter()
            .filter(|task| context.others.contains(&task.name.0))
            .map(|task| task.name.clone())
            .collect()
    };
    if others.is_empty() {
        return Ok(());
    }
    if let Some(task) = tasks
        .iter()
        .find(|task| others.contains(&task.name) && task.stage == Stage::Epilogue)
    {
        return Err(at_task(
            state,
            &task.name,
            CompileError::OthersInEpilogue {
                task: task.name.0.clone(),
            },
        ));
    }
    let mut fed = others.clone();
    loop {
        let more: Vec<TaskName> = tasks
            .iter()
            .filter(|task| !fed.contains(&task.name))
            .filter(|task| task.depends_on.iter().any(|d| fed.contains(d)))
            .map(|task| task.name.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        fed.extend(more);
    }
    let rest: Vec<TaskName> = tasks
        .iter()
        .filter(|task| task.stage == Stage::Iteration && !fed.contains(&task.name))
        .map(|task| task.name.clone())
        .collect();
    for task in tasks.iter_mut().filter(|task| others.contains(&task.name)) {
        for name in &rest {
            if !task.depends_on.contains(name) {
                task.depends_on.push(name.clone());
            }
        }
    }
    Ok(())
}

/// A field's route drops every answer no `when` reads.
pub(crate) fn drop_unread_answers(tasks: &mut [Task], state: &CompileState) {
    let context = state.context_mut();
    let mut read: BTreeMap<TaskName, BTreeSet<Label>> = BTreeMap::new();
    for when in tasks.iter().flat_map(|task| {
        task.when
            .iter()
            .flat_map(Predicate::leaves)
            .filter_map(Predicate::route)
    }) {
        if context.field_routes.contains_key(&when.task) {
            read.entry(when.task.clone())
                .or_default()
                .extend(when.is.iter().cloned());
        }
    }
    for task in tasks.iter_mut() {
        let Some(read) = read.get(&task.name) else {
            continue;
        };
        let TaskKind::Route { questions, .. } = &mut task.task else {
            continue;
        };
        for asked in questions.values_mut() {
            if let CompiledQuestion::Declared(question) = asked {
                question.drop = question
                    .labels()
                    .into_iter()
                    .filter(|label| !read.contains(label))
                    .collect();
            }
        }
    }
}

/// Add to each `revise` every task on a path from one it names to the reviewer.
pub(crate) fn complete_revise_bodies(tasks: &mut [Task]) {
    let depends: BTreeMap<TaskName, Vec<TaskName>> = tasks
        .iter()
        .map(|task| (task.name.clone(), task.depends_on.clone()))
        .collect();
    let ancestors = |of: &TaskName| -> BTreeSet<TaskName> {
        let mut seen = BTreeSet::new();
        let mut pending = vec![of.clone()];
        while let Some(next) = pending.pop() {
            for dependency in depends.get(&next).into_iter().flatten() {
                if seen.insert(dependency.clone()) {
                    pending.push(dependency.clone());
                }
            }
        }
        seen
    };
    let order: Vec<TaskName> = tasks.iter().map(|task| task.name.clone()).collect();
    for task in tasks.iter_mut() {
        let Some(revise) = &mut task.revise else {
            continue;
        };
        let before_reviewer = ancestors(&task.name);
        let between: Vec<TaskName> = order
            .iter()
            .filter(|name| before_reviewer.contains(*name) && !revise.tasks.contains(name))
            .filter(|name| ancestors(name).iter().any(|a| revise.tasks.contains(a)))
            .cloned()
            .collect();
        revise.tasks.extend(between);
    }
}

/// Replace each `otherwise` with the labels no other `when` lists.
pub(crate) fn expand_otherwise(tasks: &mut [Task], state: &CompileState) -> Result<()> {
    let mut expanded = {
        let context = state.context_mut();
        if context.otherwise.is_empty() {
            return Ok(());
        }
        let placed = placed(tasks);
        let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
        let by_path: BTreeMap<&str, &Task> =
            placed.iter().map(|p| (p.path.as_str(), p.task)).collect();
        let pending = |p: &Placed<'_>| context.otherwise.contains(&p.task.name.0);
        let mut listed: BTreeMap<(String, QuestionId), BTreeSet<Label>> = BTreeMap::new();
        for (route, when) in placed
            .iter()
            .filter(|p| !pending(p))
            .flat_map(|p| read_routes(&every, p))
        {
            listed
                .entry((route, when.question.clone()))
                .or_default()
                .extend(when.is.iter().cloned());
        }
        let mut expanded: BTreeMap<String, (Vec<Label>, bool)> = BTreeMap::new();
        for reader in placed.iter().filter(|p| pending(p)) {
            let Some((path, when)) = read_route(&every, reader) else {
                continue;
            };
            let Some(route) = by_path.get(path.as_str()).copied() else {
                continue;
            };
            let TaskKind::Route { questions, .. } = &route.task else {
                continue;
            };
            let Some(asked) = questions.get(&when.question) else {
                continue;
            };
            let outer = path.rsplit_once('/').map(|(outer, _)| outer);
            let possible = crate::plan::ir::typed_answers(route, &when.question, |name| {
                resolve_path(&every, outer, name).and_then(|at| by_path.get(at.as_str()).copied())
            })
            .map(|(_, _, possible)| possible);
            let listed_here = listed.get(&(path.clone(), when.question.clone()));
            let rest: Vec<Label> = asked
                .labels()
                .into_iter()
                .chain([Label::uncertain()])
                .filter(|label| {
                    possible
                        .as_ref()
                        .is_none_or(|possible| possible.contains(label))
                })
                .filter(|label| !listed_here.is_some_and(|l| l.contains(label)))
                .filter(|label| !asked.drop().contains(label))
                .collect();
            let any_option = asked.options_from().is_some();
            if rest.is_empty() && !any_option {
                let error = CompileError::UnreachableOtherwise {
                    task: reader.task.name.0.clone(),
                    asked: format!("{}.{}", when.task, when.question),
                };
                return Err(match context.constructed_tasks.get(&reader.task.name.0) {
                    Some(site) => CompileError::At {
                        at: site.clone(),
                        inner: Box::new(error),
                    },
                    None => error,
                });
            }
            expanded.insert(reader.path.clone(), (rest, any_option));
        }
        expanded
    };
    each_task_mut(tasks, "", &mut |path, task| {
        if let Some((rest, any_option)) = expanded.remove(path)
            && let Some(when) = task.when.as_mut().and_then(Predicate::route_mut)
        {
            when.is = rest;
            when.any_option = any_option;
        }
        Ok(())
    })
}

fn read_routes<'a>(every: &BTreeSet<&str>, reader: &Placed<'a>) -> Vec<(String, &'a When)> {
    reader
        .task
        .when
        .iter()
        .flat_map(Predicate::leaves)
        .filter_map(Predicate::route)
        .filter_map(|when| {
            Some((
                resolve_path(every, reader.parent.as_deref(), &when.task)?,
                when,
            ))
        })
        .collect()
}

fn read_route<'a>(every: &BTreeSet<&str>, reader: &Placed<'a>) -> Option<(String, &'a When)> {
    let when = reader.task.when.as_ref().and_then(Predicate::route)?;
    Some((
        resolve_path(every, reader.parent.as_deref(), &when.task)?,
        when,
    ))
}
