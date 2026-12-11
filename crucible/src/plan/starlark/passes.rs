//! Passes over a compiled task list: field routes, `others()`, `otherwise`, revise bodies.

use std::collections::{BTreeMap, BTreeSet};

use crucible_contract::decision::{CompiledQuestion, Label, Question, QuestionId};

use crate::plan::ir::predicate::Predicate;
use crate::plan::ir::{Decider, EngineOp, Stage, Task, TaskKind, TaskName};
use crate::plan::starlark::error::CompileError;
use crate::plan::starlark::{CompileState, at_task, engine};

type Result<T> = std::result::Result<T, CompileError>;

/// Add the route behind each `when` that reads a task's field, right after its producer.
pub(crate) fn add_field_routes(tasks: &mut Vec<Task>, state: &CompileState) -> Result<()> {
    let read: BTreeSet<TaskName> = tasks
        .iter()
        .filter_map(|task| task.when.as_ref().map(|when| when.task().clone()))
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
                .find(|task| task.when.as_ref().is_some_and(|when| when.task() == &name))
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
    for when in tasks
        .iter()
        .filter_map(|task| task.when.as_ref().and_then(Predicate::route))
    {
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
    let context = state.context_mut();
    if context.otherwise.is_empty() {
        return Ok(());
    }
    let pending = |task: &Task| context.otherwise.contains(&task.name.0);
    let mut listed: BTreeMap<(TaskName, QuestionId), BTreeSet<Label>> = BTreeMap::new();
    for task in tasks.iter().filter(|task| !pending(task)) {
        if let Some(when) = task.when.as_ref().and_then(Predicate::route) {
            listed
                .entry((when.task.clone(), when.question.clone()))
                .or_default()
                .extend(when.is.iter().cloned());
        }
    }
    let mut expanded: Vec<(usize, Vec<Label>, bool)> = Vec::new();
    for (index, task) in tasks.iter().enumerate().filter(|(_, task)| pending(task)) {
        let Some(when) = task.when.as_ref().and_then(Predicate::route) else {
            continue;
        };
        let asked = tasks.iter().find_map(|route| match &route.task {
            TaskKind::Route { questions, .. } if route.name == when.task => {
                questions.get(&when.question)
            }
            _ => None,
        });
        let Some(asked) = asked else { continue };
        let listed_here = listed.get(&(when.task.clone(), when.question.clone()));
        let possible = tasks
            .iter()
            .find(|route| route.name == when.task)
            .and_then(|route| {
                crate::plan::ir::typed_answers(route, &when.question, |name| {
                    tasks.iter().find(|task| &task.name == name)
                })
            })
            .map(|(_, _, possible)| possible);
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
                task: task.name.0.clone(),
                asked: format!("{}.{}", when.task, when.question),
            };
            return Err(match context.constructed_tasks.get(&task.name.0) {
                Some(site) => CompileError::At {
                    at: site.clone(),
                    inner: Box::new(error),
                },
                None => error,
            });
        }
        expanded.push((index, rest, any_option));
    }
    drop(context);
    for (index, rest, any_option) in expanded {
        if let Some(when) = tasks[index].when.as_mut().and_then(Predicate::route_mut) {
            when.is = rest;
            when.any_option = any_option;
        }
    }
    Ok(())
}
