//! The session event a plan run opens with: the admitted graph, task by task. A viewer that folds
//! a run's session can fold this to show a plan before anything runs.

use std::collections::{BTreeMap, BTreeSet};

use crucible_contract::session::PlanTaskWire;

use crate::plan::ir::over::Over;
use crate::plan::ir::predicate::{FieldPredicate, Predicate};
use crate::plan::ir::scope::{Placed, placed, resolve_path};
use crate::plan::ir::{OutputRef, Task, TaskKind, TaskName, ValidPlan, When};

/// `history_record` is the playbook's record task, which lives on the workflow rather than the
/// plan; a scored loop has none.
pub fn plan_admitted(
    plan: &ValidPlan,
    history_record: Option<&TaskName>,
) -> crucible_contract::session::SessionEvent {
    let p = plan.plan();
    let definitions = crate::plan::rerun::definition_digests(plan);
    crucible_contract::session::SessionEvent::PlanAdmitted {
        plan_version: p.version,
        reason: p.reason.clone().unwrap_or_default(),
        budget_usd: p.budget.usd,
        tasks: plan
            .tasks_topo()
            .map(|t| {
                wire(
                    t,
                    &t.name.0,
                    definitions.get(&t.name).cloned().unwrap_or_default(),
                )
            })
            .collect(),
        history_record: history_record.map(|t| t.0.clone()).unwrap_or_default(),
        nested: nested(&plan.walk(), &crate::plan::rerun::nested_digests(plan)),
    }
}

pub fn plan_sketched(tasks: &[Task]) -> crucible_contract::session::SessionEvent {
    crucible_contract::session::SessionEvent::PlanAdmitted {
        plan_version: 2,
        reason: String::new(),
        budget_usd: 0.0,
        tasks: tasks
            .iter()
            .map(|t| wire(t, &t.name.0, String::new()))
            .collect(),
        history_record: String::new(),
        nested: nested(&placed(tasks), &BTreeMap::new()),
    }
}

fn nested(placed: &[Placed<'_>], definitions: &BTreeMap<String, String>) -> Vec<PlanTaskWire> {
    let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
    placed
        .iter()
        .filter_map(|p| {
            let parent = p.parent.as_deref()?;
            let path = |name: &TaskName| {
                resolve_path(&every, Some(parent), name).unwrap_or_else(|| name.0.clone())
            };
            let paths = |names: &[TaskName]| names.iter().map(path).collect::<Vec<_>>();
            let reference = |r: &OutputRef| format!("{}.{}", path(&r.task), r.field.0);
            let definition = definitions.get(&p.path).cloned().unwrap_or_default();
            let mut wire = wire(p.task, &p.path, definition);
            wire.depends_on = paths(&p.task.depends_on);
            wire.optional = paths(&p.task.optional);
            if let Some(Over::Ref(over)) = &p.task.over {
                wire.over = reference(over);
            }
            wire.inputs = (!p.task.inputs.is_legacy()).then(|| {
                p.task
                    .inputs
                    .bindings()
                    .map(|(name, r)| (name.as_str().to_owned(), reference(r)))
                    .collect()
            });
            wire.keyed = p.task.keyed.iter().map(reference).collect();
            if let Some(when) = &p.task.when {
                wire.when = naming(when, &|task| TaskName(path(task))).to_string();
                wire.when_sources = when
                    .leaves()
                    .into_iter()
                    .filter_map(Predicate::task)
                    .filter(|_| when.task().is_none())
                    .map(path)
                    .filter({
                        let mut seen = BTreeSet::new();
                        move |path| seen.insert(path.clone())
                    })
                    .collect();
            }
            if let Some(revise) = &p.task.revise {
                wire.revise = paths(&revise.tasks);
            }
            wire.parent = parent.to_owned();
            wire.section = p.section.map(|s| s.as_str().to_owned()).unwrap_or_default();
            Some(wire)
        })
        .collect()
}

fn naming(when: &Predicate, name: &impl Fn(&TaskName) -> TaskName) -> Predicate {
    match when {
        Predicate::All(parts) => Predicate::All(parts.iter().map(|p| naming(p, name)).collect()),
        Predicate::Any(parts) => Predicate::Any(parts.iter().map(|p| naming(p, name)).collect()),
        Predicate::Route(route) => Predicate::Route(When {
            task: name(&route.task),
            ..route.clone()
        }),
        Predicate::Field(field) => Predicate::Field(FieldPredicate {
            task: name(&field.task),
            ..field.clone()
        }),
    }
}

fn wire(t: &Task, path: &str, definition: String) -> PlanTaskWire {
    let block = t.block();
    let looping = block.and_then(|b| b.looping.as_ref());
    PlanTaskWire {
        name: path.to_owned(),
        execution: t.execution.clone(),
        kind: t.task.label().to_string(),
        depends_on: t.depends_on.iter().map(|d| d.0.clone()).collect(),
        optional: t.optional.iter().map(|d| d.0.clone()).collect(),
        session: t.session.clone().unwrap_or_default(),
        needs: t.needs.clone(),
        required: t.required,
        join: t.join.as_str().to_string(),
        stage: t.stage.as_str().to_string(),
        over: t
            .over
            .as_ref()
            .and_then(Over::reference)
            .map(ToString::to_string)
            .unwrap_or_default(),
        max_fanout: t.max_fanout.unwrap_or_default(),
        when: t.when.as_ref().map(ToString::to_string).unwrap_or_default(),
        inputs: (!t.inputs.is_legacy()).then(|| {
            t.inputs
                .bindings()
                .map(|(name, reference)| (name.as_str().to_owned(), reference.to_string()))
                .collect()
        }),
        when_sources: t
            .when
            .iter()
            .filter(|when| when.task().is_none())
            .flat_map(Predicate::leaves)
            .filter_map(Predicate::task)
            .map(ToString::to_string)
            .filter({
                let mut seen = BTreeSet::new();
                move |path| seen.insert(path.clone())
            })
            .collect(),
        keyed: t.keyed.iter().map(ToString::to_string).collect(),
        revise: t
            .revise
            .as_ref()
            .map(|r| r.tasks.iter().map(|task| task.0.clone()).collect())
            .unwrap_or_default(),
        max_rounds: t.revise.as_ref().map_or(0, |r| r.max_rounds),
        emits: t
            .effective_emits()
            .unwrap_or_default()
            .fields()
            .into_iter()
            .map(|(field, ty)| crucible_contract::emits::EmitWire {
                field: field.0.clone(),
                ty: ty.cloned(),
            })
            .collect(),
        emits_files: t.emits_files.clone(),
        timeout: t
            .timeout
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        history_depth: t.history.unwrap_or_default(),
        definition,
        command: match &t.task {
            TaskKind::Command { command } | TaskKind::Evaluate { command, .. } => command.clone(),
            _ => Default::default(),
        },
        call: match &t.task {
            TaskKind::Call {
                alias,
                target,
                bindings,
                ..
            } => Some(crucible_contract::session::PlanCallWire {
                alias: alias.clone(),
                target: *target,
                params: bindings
                    .iter()
                    .filter_map(|(param, binding)| {
                        binding
                            .producer()
                            .map(|producer| (param.clone(), producer.0.clone()))
                    })
                    .collect(),
            }),
            _ => None,
        },
        parent: String::new(),
        section: String::new(),
        result: block
            .and_then(|b| b.result.as_ref())
            .map(|result| format!("{path}/{result}"))
            .unwrap_or_default(),
        exports: block
            .into_iter()
            .flat_map(|b| b.exports.iter())
            .map(|(field, reference)| (field.0.clone(), format!("{path}/{reference}")))
            .collect(),
        loop_again: looping
            .map(|l| format!("{path}/{}", l.again))
            .unwrap_or_default(),
        loop_rounds: looping.and_then(|l| l.rounds).map(|n| n.get()),
        loop_duration: looping
            .and_then(|l| l.duration.as_ref())
            .map(ToString::to_string)
            .unwrap_or_default(),
        over_items: match &t.over {
            Some(Over::Items(items)) => items.clone(),
            _ => Vec::new(),
        },
        repeat: match &t.over {
            Some(Over::Repeat(n)) => Some(n.repeat.get()),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use crucible_contract::path::Blocks;
    use crucible_contract::session::{PlanTaskWire, SessionEvent};
    use serde_json::json;

    use crate::plan::admitted::{plan_admitted, plan_sketched};
    use crate::plan::ir::scope::tests::{block, command, decide, looping, plan, seed, with};

    fn admitted(event: SessionEvent) -> (Vec<PlanTaskWire>, Vec<PlanTaskWire>) {
        match event {
            SessionEvent::PlanAdmitted { tasks, nested, .. } => (tasks, nested),
            other => panic!("not a plan_admitted event: {other:?}"),
        }
    }

    #[test]
    fn a_plan_without_blocks_admits_no_nested_tasks() {
        let valid = plan(json!([seed(), command("tip", &["seed"])]))
            .validate()
            .unwrap();
        let (tasks, nested) = admitted(plan_admitted(&valid, None));
        assert_eq!(tasks.len(), 2);
        assert!(nested.is_empty());
        assert!(
            !crucible_contract::session::encode(&plan_admitted(&valid, None)).contains("nested")
        );
    }

    #[test]
    fn tasks_inside_blocks_are_admitted_under_nested_by_template_path() {
        let valid = plan(json!([
            seed(),
            with(
                block(
                    "search",
                    &["seed"],
                    json!([
                        command("a", &["seed"]),
                        with(
                            looping(json!([decide(&["a"])])),
                            json!({"name": "inner", "depends_on": ["a"], "result": "decide"}),
                        ),
                    ]),
                ),
                json!({"catch": [command("c", &[])], "over": ["x", "y"]}),
            ),
            with(command("tip", &["search"]), json!({"over": {"repeat": 2}})),
            with(
                looping(json!([decide(&[])])),
                json!({"name": "timed", "depends_on": ["tip"], "result": "decide", "loop": {"again": {"task": "decide", "field": "go"}, "duration": "2h"}}),
            ),
        ]))
        .validate()
        .unwrap();
        let (tasks, nested) = admitted(plan_admitted(&valid, None));
        assert_eq!(
            tasks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["seed", "search", "tip", "timed"]
        );
        assert_eq!(
            (
                tasks[1].kind.as_str(),
                tasks[1].over.as_str(),
                tasks[1].over_items.as_slice()
            ),
            ("block", "", &["x".to_owned(), "y".to_owned()][..])
        );
        assert_eq!(tasks[2].repeat, Some(2));
        assert_eq!(
            (
                tasks[3].result.as_str(),
                tasks[3].loop_again.as_str(),
                tasks[3].loop_rounds,
                tasks[3].loop_duration.as_str()
            ),
            ("timed/decide", "timed/decide.go", None, "2h")
        );

        let placed: Vec<(&str, &str, &str, Vec<&str>)> = nested
            .iter()
            .map(|t| {
                (
                    t.name.as_str(),
                    t.parent.as_str(),
                    t.section.as_str(),
                    t.depends_on.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            placed,
            [
                ("search/a", "search", "task", vec!["seed"]),
                ("search/inner", "search", "task", vec!["search/a"]),
                (
                    "search/inner/decide",
                    "search/inner",
                    "task",
                    vec!["search/a"]
                ),
                ("search/c", "search", "catch", vec![]),
                ("timed/decide", "timed", "task", vec![]),
            ]
        );
        assert_eq!(
            (
                nested[1].result.as_str(),
                nested[1].loop_again.as_str(),
                nested[1].loop_rounds
            ),
            ("search/inner/decide", "search/inner/decide.go", Some(3))
        );
        let blocks = Blocks::from_admitted(&tasks, &nested);
        assert!(
            blocks.contains("search")
                && blocks.contains("search/inner")
                && !blocks.contains("search/a")
        );
        let (_, sketched) = admitted(plan_sketched(&valid.plan().tasks));
        assert_eq!(
            sketched.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            [
                "search/a",
                "search/inner",
                "search/inner/decide",
                "search/c",
                "timed/decide"
            ]
        );
    }

    #[test]
    fn a_nested_task_names_its_when_over_and_keyed_producers_by_template_path() {
        let valid = plan(json!([
            with(
                command("seed", &[]),
                json!({"emits": {"go": "boolean", "items": "list"}})
            ),
            with(
                block(
                    "search",
                    &["seed"],
                    json!([
                        with(
                            command("probe", &[]),
                            json!({"emits": {"go": "boolean", "notes": "object", "items": "list"}})
                        ),
                        with(
                            command("act", &["probe", "seed"]),
                            json!({
                                "when": {"task": "probe", "field": "go"},
                                "over": {"task": "probe", "field": "items"},
                                "keyed": [{"task": "probe", "field": "notes"}],
                            }),
                        ),
                        with(
                            command("gated", &["seed"]),
                            json!({"when": {"task": "seed", "field": "go", "is": [true]}})
                        ),
                    ]),
                ),
                json!({"when": {"task": "seed", "field": "go"}}),
            ),
        ]))
        .validate()
        .unwrap();
        let (tasks, nested) = admitted(plan_admitted(&valid, None));
        assert_eq!(tasks[1].when, "seed.go");
        let act = nested.iter().find(|t| t.name == "search/act").unwrap();
        assert_eq!(
            (act.when.as_str(), act.over.as_str(), act.keyed.as_slice()),
            (
                "search/probe.go",
                "search/probe.items",
                &["search/probe.notes".to_owned()][..]
            )
        );
        assert_eq!(
            nested
                .iter()
                .find(|t| t.name == "search/gated")
                .unwrap()
                .when,
            "seed.go in true"
        );
    }

    #[test]
    fn compound_admission_sources_are_unique_at_root_and_inside_blocks() {
        let tasks = json!([
            with(
                command("source", &[]),
                json!({"emits":{"a":"boolean","b":"boolean"}})
            ),
            with(
                command("consumer", &["source"]),
                json!({"when":{"all":[{"task":"source","field":"a"},{"task":"source","field":"b"}]}})
            )
        ]);
        for nested in [false, true] {
            let tasks = if nested {
                json!([block("root", &[], tasks.clone())])
            } else {
                tasks.clone()
            };
            let valid = plan(tasks).validate().unwrap();
            let (tasks, children) = admitted(plan_admitted(&valid, None));
            let list = if nested { children } else { tasks };
            let consumer = list
                .iter()
                .find(|task| task.name.ends_with("consumer"))
                .unwrap();
            assert_eq!(
                consumer.when_sources,
                if nested {
                    vec!["root/source"]
                } else {
                    vec!["source"]
                }
            );
        }
    }
}
