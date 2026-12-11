//! Rules for route tasks and for the conditions a task's `when` sets.

use std::collections::BTreeSet;

use crucible_contract::decision::{OptionSource, QuestionId, QuestionKind, UNCERTAIN};
use crucible_contract::decision_request::DECISION_KEY;
use crucible_contract::emits::{DeclaredFile, FieldType};

use crate::plan::ir::block::declared;
use crate::plan::ir::error::{NeverAnswered, PlanError};
use crate::plan::ir::predicate::{FieldPredicate, PredValue, Predicate};
use crate::plan::ir::scope::{Found, Scope};
use crate::plan::ir::{
    Decider, Declared, FILES_INPUT, NEEDS_DECISION, NEEDS_HUMAN, Task, TaskKind, TaskName,
    answerable_types, answers, declared_questions, reads_keyed_source, typed_answers,
};

pub(crate) fn check_route(t: &Task, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let path = scope.path(t);
    let task = || path.clone();
    if let TaskKind::Route { questions, decider } = &t.task {
        if questions.is_empty() {
            return Err(PlanError::RouteWithoutQuestions { task: task() });
        }
        for (id, question) in questions {
            question
                .validate()
                .map_err(|error| PlanError::InvalidQuestion {
                    task: task(),
                    question: id.to_string(),
                    error,
                })?;
            let human = matches!(decider, Decider::Human { .. });
            if human && id.as_str() == DECISION_KEY {
                return Err(PlanError::ReservedQuestion {
                    task: task(),
                    question: id.to_string(),
                });
            }
            if let Some(what) = match question.declared().map(|q| &q.kind) {
                Some(QuestionKind::Pick { .. }) => Some("pick"),
                Some(QuestionKind::Choice { multiple: true, .. }) => Some("multiple choice"),
                _ => None,
            }
            .filter(|_| !human)
            {
                return Err(PlanError::HumanOnlyQuestion {
                    task: task(),
                    question: id.to_string(),
                    what,
                });
            }
            if let Some(source) = question.pick_source() {
                let reference = format!("{}.{}", source.task, source.field);
                let producer = TaskName(source.task.clone());
                if !t.depends_on.contains(&producer) {
                    return Err(PlanError::PickNotADependency {
                        task: task(),
                        question: id.to_string(),
                        field: reference,
                    });
                }
                let Some(found) = scope.lookup(&producer) else {
                    return Err(scope.misplaced(task(), &producer));
                };
                match declared(&task(), found.task, &found.path, &source.field)? {
                    Declared::Unchecked | Declared::Untyped => {}
                    Declared::Typed(declared) if declared.is_list() => {
                        if let Some(why) = declared.item_refusal() {
                            return Err(PlanError::PickItemsNotStrings {
                                task: task(),
                                question: id.to_string(),
                                field: reference,
                                declared: Box::new(declared.clone()),
                                why,
                            });
                        }
                    }
                    Declared::Omitted => {
                        return Err(PlanError::PickFieldOmitted {
                            task: task(),
                            question: id.to_string(),
                            field: reference,
                        });
                    }
                    Declared::Typed(declared) => {
                        return Err(PlanError::PickNotAList {
                            task: task(),
                            question: id.to_string(),
                            field: reference,
                            declared: Box::new(declared.clone()),
                        });
                    }
                }
            }
            if let Some(source) = question.options_from() {
                options_from(t, &task(), id, source, scope)?;
            }
        }
        match decider {
            Decider::Model { min_confidence, .. } => {
                if !(*min_confidence > 0.0 && *min_confidence <= 1.0) {
                    return Err(PlanError::MinConfidenceOutOfRange {
                        task: task(),
                        got: *min_confidence,
                    });
                }
                if t.needs != NEEDS_DECISION {
                    return Err(PlanError::RouteNeeds {
                        task: task(),
                        decider: "model",
                        want: NEEDS_DECISION,
                        got: t.needs.clone(),
                    });
                }
            }
            Decider::Human { .. } => {
                if t.needs != NEEDS_HUMAN {
                    return Err(PlanError::RouteNeeds {
                        task: task(),
                        decider: "human",
                        want: NEEDS_HUMAN,
                        got: t.needs.clone(),
                    });
                }
                if t.over.is_some() {
                    return Err(PlanError::HumanRouteWithOver { task: task() });
                }
            }
            Decider::Output { task: source } => {
                if !t.depends_on.contains(source) {
                    return Err(PlanError::RouteSourceNotADependency {
                        task: task(),
                        source_task: source.0.clone(),
                    });
                }
                let Some(found) = scope.lookup(source) else {
                    return Err(scope.misplaced(task(), source));
                };
                let source_task = found.task;
                let Some(emits) = source_task.effective_emits() else {
                    return Err(PlanError::BlockFieldNoResult {
                        task: task(),
                        block: found.path,
                        field: questions
                            .keys()
                            .next()
                            .map(ToString::to_string)
                            .unwrap_or_default(),
                    });
                };
                let keyed_source = t.over.is_some() && !scope.aligned(t, &found);
                if keyed_source && source_task.over.is_some() {
                    return Err(PlanError::RouteSourceMappedUnaligned {
                        task: task(),
                        source_task: source.0.clone(),
                    });
                }
                for (id, question) in &declared_questions(&t.name, questions)? {
                    if keyed_source {
                        if let Declared::Typed(declared) = emits.field(id.as_str())
                            && !declared.is_object()
                        {
                            return Err(PlanError::RouteSourceNotKeyed {
                                task: task(),
                                route_over: t
                                    .over
                                    .as_ref()
                                    .map(ToString::to_string)
                                    .unwrap_or_default(),
                                source_task: source.0.clone(),
                                question: id.to_string(),
                                declared: Box::new(declared.clone()),
                            });
                        }
                        if emits.field(id.as_str()) != Declared::Omitted {
                            continue;
                        }
                    }
                    match emits.field(id.as_str()) {
                        Declared::Unchecked | Declared::Untyped => {}
                        Declared::Omitted => {
                            return Err(PlanError::RouteSourceOmitsQuestion {
                                task: task(),
                                source_task: source.0.clone(),
                                question: id.to_string(),
                            });
                        }
                        Declared::Typed(declared) if answers(question, declared) => {}
                        Declared::Typed(declared) => {
                            return Err(PlanError::RouteSourceUnanswerable {
                                task: task(),
                                source_task: source.0.clone(),
                                question: id.to_string(),
                                declared: Box::new(declared.clone()),
                                expected: answerable_types(question),
                            });
                        }
                    }
                }
            }
        }
        if t.depends_on.iter().any(|d| d.0 == FILES_INPUT) {
            return Err(PlanError::RouteDependsOnFiles { task: task() });
        }
        if let Decider::Model { files, .. } = decider {
            for path in files {
                let declaring: Vec<(Found<'_>, &DeclaredFile)> = t
                    .depends_on
                    .iter()
                    .filter_map(|d| scope.lookup(d))
                    .filter_map(|d| {
                        let file = d.task.effective_files().iter().find(|f| &f.path == path)?;
                        Some((d, file))
                    })
                    .collect();
                if declaring.is_empty() {
                    return Err(PlanError::RouteFileUndeclared {
                        task: task(),
                        path: path.clone(),
                    });
                }
                if declaring.iter().all(|(_, f)| f.schema.is_none()) {
                    return Err(PlanError::RouteFileWithoutSchema {
                        task: task(),
                        path: path.clone(),
                    });
                }
                if declaring
                    .iter()
                    .all(|(d, _)| d.task.over.is_some() && !scope.aligned(t, d))
                {
                    return Err(PlanError::RouteFileFromUnaligned {
                        task: task(),
                        path: path.clone(),
                    });
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn check_when(t: &Task, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let path = scope.path(t);
    let task = || path.clone();
    let Some(predicate) = &t.when else {
        return Ok(());
    };
    let target = t
        .depends_on
        .contains(predicate.task())
        .then(|| scope.lookup(predicate.task()))
        .flatten();
    let Some(target) = target else {
        return Err(PlanError::WhenNotADependency {
            task: task(),
            route: predicate.task().0.clone(),
        });
    };
    let when = match predicate {
        Predicate::Field(field) => {
            if target.task.over.is_some() && !scope.aligned(t, &target) {
                return Err(PlanError::PredicateOnUnaligned {
                    task: task(),
                    producer: field.task.0.clone(),
                    over: target
                        .task
                        .over
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                });
            }
            return check_field_predicate(&task(), field, target.task, &target.path);
        }
        Predicate::Route(when) => when,
    };
    {
        let route = || when.task.0.clone();
        let question = || when.question.to_string();
        let route_list = target.list;
        let target = target.task;
        let TaskKind::Route { questions, .. } = &target.task else {
            return Err(PlanError::WhenNotARoute {
                task: task(),
                route: route(),
                kind: target.task.label(),
            });
        };
        if let Some(route_over) = &target.over
            && scope
                .lookup(&when.task)
                .is_none_or(|found| !scope.aligned(t, &found))
        {
            return Err(PlanError::WhenOnUnalignedRoute {
                task: task(),
                route: route(),
                route_over: route_over.to_string(),
                task_over: match &t.over {
                    Some(over) => format!("maps over {over}"),
                    None => "is not mapped".to_string(),
                },
            });
        }
        let Some(asked) = questions.get(&when.question) else {
            return Err(PlanError::WhenUnknownQuestion {
                task: task(),
                route: route(),
                question: question(),
                declared: questions.keys().map(ToString::to_string).collect(),
            });
        };
        if asked.pick_source().is_some() {
            return Err(PlanError::WhenOnPick {
                task: task(),
                route: route(),
                question: question(),
            });
        }
        if when.is.is_empty() && !when.any_option {
            return Err(PlanError::WhenWithoutLabels {
                task: task(),
                route: route(),
                question: question(),
            });
        }
        let dynamic = asked.options_from().is_some();
        if when.any_option && !dynamic {
            return Err(PlanError::WhenAnyOptionOnDeclared {
                task: task(),
                route: route(),
                question: question(),
            });
        }
        if dynamic && let Some(label) = when.is.iter().find(|l| !l.is_uncertain()) {
            return Err(PlanError::WhenNamesDynamicOption {
                task: task(),
                route: route(),
                question: question(),
                label: label.to_string(),
            });
        }
        let route_scope = scope.outer(route_list);
        let lookup = |name: &TaskName| route_scope.as_ref().and_then(|s| s.find(name));
        let typed = typed_answers(target, &when.question, lookup)
            .filter(|_| !reads_keyed_source(target, lookup));
        let mut listed = BTreeSet::new();
        for label in &when.is {
            if let Some((source, declared, possible)) = &typed
                && asked.resolves_to(label)
                && !possible.contains(label)
            {
                return Err(PlanError::WhenNeverAnswered(Box::new(NeverAnswered {
                    task: task(),
                    route: route(),
                    question: question(),
                    label: label.to_string(),
                    source_task: source.0.clone(),
                    declared: (*declared).clone(),
                    possible: possible.iter().map(ToString::to_string).collect(),
                })));
            }
            if !asked.resolves_to(label) {
                return Err(PlanError::WhenUnknownLabel {
                    task: task(),
                    route: route(),
                    question: question(),
                    label: label.to_string(),
                    declared: asked
                        .labels()
                        .iter()
                        .map(ToString::to_string)
                        .chain([UNCERTAIN.to_owned()])
                        .collect(),
                });
            }
            if !listed.insert(label) {
                return Err(PlanError::WhenRepeatedLabel {
                    task: task(),
                    route: route(),
                    question: question(),
                    label: label.to_string(),
                });
            }
        }
    }
    Ok(())
}

fn options_from(
    route: &Task,
    route_path: &str,
    question: &QuestionId,
    source: &OptionSource,
    scope: &Scope<'_, '_>,
) -> Result<(), PlanError> {
    let task = || route_path.to_owned();
    let question = || question.to_string();
    let reference = || source.to_string();
    let Some(producer) = route
        .depends_on
        .iter()
        .find(|d| d.0 == source.task)
        .and_then(|d| scope.lookup(d))
    else {
        return Err(PlanError::DynamicOptionsNotADependency {
            task: task(),
            question: question(),
            reference: reference(),
        });
    };
    if producer.task.over.is_some() {
        return Err(PlanError::DynamicOptionsFromMapped {
            task: task(),
            question: question(),
            reference: reference(),
        });
    }
    let (fits, expected): (fn(&FieldType) -> bool, &'static str) = if route.over.is_some() {
        (
            FieldType::is_object,
            "a mapped route reads each element's options from an object keyed by element",
        )
    } else {
        (
            FieldType::is_list,
            "an unmapped route reads its options from a list",
        )
    };
    match declared(&task(), producer.task, &producer.path, &source.field)? {
        Declared::Unchecked | Declared::Untyped => Ok(()),
        Declared::Omitted => Err(PlanError::DynamicOptionsUndeclared {
            task: task(),
            question: question(),
            producer: producer.task.name.0.clone(),
            field: source.field.clone(),
        }),
        Declared::Typed(declared) if fits(declared) => Ok(()),
        Declared::Typed(declared) => Err(PlanError::DynamicOptionsWrongType {
            task: task(),
            question: question(),
            reference: reference(),
            declared: Box::new(declared.clone()),
            expected,
        }),
    }
}

pub(crate) fn check_field_predicate(
    owner: &str,
    predicate: &FieldPredicate,
    target: &Task,
    target_path: &str,
) -> Result<(), PlanError> {
    let shown = || predicate.to_string();
    let mut seen = BTreeSet::new();
    if let Some(value) = predicate.is.iter().find(|value| !seen.insert(*value)) {
        return Err(PlanError::PredicateRepeatedValue {
            task: owner.to_owned(),
            predicate: shown(),
            value: value.to_string(),
        });
    }
    let declared = match declared(owner, target, target_path, &predicate.field.0)? {
        Declared::Omitted => {
            return Err(PlanError::FieldNotDeclared {
                task: owner.to_owned(),
                producer: predicate.task.0.clone(),
                field: predicate.field.0.clone(),
            });
        }
        Declared::Unchecked | Declared::Untyped => return Ok(()),
        Declared::Typed(declared) => declared,
    };
    let refused = |why: String| {
        Err(PlanError::PredicateType {
            task: owner.to_owned(),
            predicate: shown(),
            declared: Box::new(declared.clone()),
            why,
        })
    };
    let boolean = matches!(declared, FieldType::Boolean)
        || matches!(declared, FieldType::Schema(schema) if schema.coarse() == Some(FieldType::Boolean));
    let textual = matches!(declared, FieldType::String | FieldType::OneOf(_))
        || matches!(declared, FieldType::Schema(schema) if schema.coarse() == Some(FieldType::String));
    if predicate.is.is_empty() {
        if boolean {
            return Ok(());
        }
        return refused(
            "a predicate without values holds on true, so its field must be a boolean".to_owned(),
        );
    }
    if !boolean && !textual {
        return refused("a predicate compares a boolean, a string or a label".to_owned());
    }
    for value in &predicate.is {
        let json = match value {
            PredValue::Bool(b) => serde_json::Value::Bool(*b),
            PredValue::Text(s) => serde_json::Value::String(s.clone()),
        };
        if !declared.admits(&json) {
            return refused(format!("the field can never be {value}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crucible_contract::emits::FieldType;
    use serde_json::{Value, json};

    use crate::plan::ir::error::PlanError;
    use crate::plan::ir::scope::tests::{block, command, mapped, plan, refused, seed, with};

    fn probe(emits: Value) -> Value {
        with(command("probe", &[]), json!({ "emits": emits }))
    }

    fn reads(field: &str, is: Value) -> Value {
        with(
            command("tip", &["probe"]),
            json!({"when": {"task": "probe", "field": field, "is": is}}),
        )
    }

    #[test]
    fn a_field_predicate_compares_values_the_field_can_hold() {
        plan(json!([
            probe(json!({"state": ["ready", "stale"]})),
            reads("state", json!(["ready"]))
        ]))
        .validate()
        .unwrap();
        plan(json!([
            probe(json!({"go": "boolean"})),
            reads("go", json!([]))
        ]))
        .validate()
        .unwrap();
        plan(json!([
            probe(json!({"go": "boolean"})),
            reads("go", json!([false]))
        ]))
        .validate()
        .unwrap();
        plan(json!([probe(json!([])), reads("anything", json!(["x"]))]))
            .validate()
            .unwrap();
        let cases = [
            (
                json!({"state": "string"}),
                "state",
                json!(["ready", "ready"]),
                PlanError::PredicateRepeatedValue {
                    task: "tip".into(),
                    predicate: "probe.state in ready|ready".into(),
                    value: "ready".into(),
                },
            ),
            (
                json!({"other": "string"}),
                "state",
                json!(["ready"]),
                PlanError::FieldNotDeclared {
                    task: "tip".into(),
                    producer: "probe".into(),
                    field: "state".into(),
                },
            ),
            (
                json!({"state": "string"}),
                "state",
                json!([]),
                PlanError::PredicateType {
                    task: "tip".into(),
                    predicate: "probe.state".into(),
                    declared: Box::new(FieldType::String),
                    why: "a predicate without values holds on true, so its field must be a boolean"
                        .into(),
                },
            ),
            (
                json!({"items": "list"}),
                "items",
                json!(["a"]),
                PlanError::PredicateType {
                    task: "tip".into(),
                    predicate: "probe.items in a".into(),
                    declared: Box::new(FieldType::List),
                    why: "a predicate compares a boolean, a string or a label".into(),
                },
            ),
            (
                json!({"state": ["ready", "stale"]}),
                "state",
                json!(["gone"]),
                PlanError::PredicateType {
                    task: "tip".into(),
                    predicate: "probe.state in gone".into(),
                    declared: Box::new(FieldType::OneOf(vec![
                        crucible_contract::decision::Label::new("ready").unwrap(),
                        crucible_contract::decision::Label::new("stale").unwrap(),
                    ])),
                    why: "the field can never be gone".into(),
                },
            ),
            (
                json!({"go": "boolean"}),
                "go",
                json!(["yes"]),
                PlanError::PredicateType {
                    task: "tip".into(),
                    predicate: "probe.go in yes".into(),
                    declared: Box::new(FieldType::Boolean),
                    why: "the field can never be yes".into(),
                },
            ),
        ];
        for (emits, field, is, error) in cases {
            assert_eq!(refused(json!([probe(emits), reads(field, is)])), error);
        }
    }

    #[test]
    fn a_field_predicate_reads_a_dependency_aligned_with_the_reader() {
        let probe = with(
            command("probe", &["seed"]),
            json!({"over": {"task": "seed", "field": "items"}, "max_fanout": 4, "emits": {"go": "boolean"}}),
        );
        let gated = |name: &str, deps: &[&str]| {
            with(
                command(name, deps),
                json!({"when": {"task": "probe", "field": "go"}}),
            )
        };
        assert_eq!(
            refused(json!([seed(), probe.clone(), gated("tip", &["probe"])])),
            PlanError::PredicateOnUnaligned {
                task: "tip".into(),
                producer: "probe".into(),
                over: "seed.items".into(),
            }
        );
        plan(json!([
            seed(),
            probe.clone(),
            with(
                gated("tip", &["seed", "probe"]),
                json!({"over": {"task": "seed", "field": "items"}, "max_fanout": 4}),
            ),
        ]))
        .validate()
        .unwrap();
        plan(json!([
            seed(),
            probe.clone(),
            with(
                mapped("each", json!([gated("inner", &["probe"])])),
                json!({"depends_on": ["seed", "probe"]}),
            ),
        ]))
        .validate()
        .unwrap();
        assert_eq!(
            refused(json!([
                seed(),
                probe,
                block("each", &["probe"], json!([gated("inner", &["probe"])]))
            ])),
            PlanError::PredicateOnUnaligned {
                task: "each/inner".into(),
                producer: "probe".into(),
                over: "seed.items".into(),
            }
        );
        assert_eq!(
            refused(json!([
                with(command("probe", &[]), json!({"emits": {"go": "boolean"}})),
                gated("tip", &[]),
            ])),
            PlanError::WhenNotADependency {
                task: "tip".into(),
                route: "probe".into(),
            }
        );
    }

    #[test]
    fn a_field_predicate_on_or_inside_a_block_is_checked_against_declared_emits() {
        let truthy = json!({"task": "probe", "field": "state"});
        assert_eq!(
            refused(json!([
                probe(json!({"state": "string"})),
                with(
                    block("search", &["probe"], json!([command("a", &[])])),
                    json!({ "when": truthy }),
                ),
            ])),
            PlanError::PredicateType {
                task: "search".into(),
                predicate: "probe.state".into(),
                declared: Box::new(FieldType::String),
                why: "a predicate without values holds on true, so its field must be a boolean"
                    .into(),
            }
        );
        let inner = |emits: Value, result: bool| {
            let body = json!([with(command("r", &[]), json!({ "emits": emits }))]);
            match result {
                true => with(block("inner", &[], body), json!({"result": "r"})),
                false => block("inner", &[], body),
            }
        };
        let outer = |inner: Value, when: Value| {
            block(
                "outer",
                &[],
                json!([
                    inner,
                    with(command("tip", &["inner"]), json!({ "when": when }))
                ]),
            )
        };
        let reads_go = json!({"task": "inner", "field": "go"});
        plan(json!([outer(
            inner(json!({"go": "boolean"}), true),
            reads_go.clone()
        )]))
        .validate()
        .unwrap();
        assert_eq!(
            refused(json!([outer(
                inner(json!({"go": "string"}), true),
                reads_go.clone()
            )])),
            PlanError::PredicateType {
                task: "outer/tip".into(),
                predicate: "inner.go".into(),
                declared: Box::new(FieldType::String),
                why: "a predicate without values holds on true, so its field must be a boolean"
                    .into(),
            }
        );
        assert_eq!(
            refused(json!([outer(
                inner(json!({"go": "string"}), true),
                json!({"task": "inner", "field": "go", "is": [true]})
            )])),
            PlanError::PredicateType {
                task: "outer/tip".into(),
                predicate: "inner.go in true".into(),
                declared: Box::new(FieldType::String),
                why: "the field can never be true".into(),
            }
        );
        assert_eq!(
            refused(json!([outer(
                inner(json!({"go": "boolean"}), false),
                reads_go
            )])),
            PlanError::BlockFieldNoResult {
                task: "outer/tip".into(),
                block: "outer/inner".into(),
                field: "go".into(),
            }
        );
    }
}
