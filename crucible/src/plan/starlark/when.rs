//! A task's `when`: a route's answer, or a field of a task's output, and where each form lands.

use std::collections::BTreeMap;

use crucible_contract::decision::{
    ChoiceOption, CompiledQuestion, Label, NOUL_NO, NOUL_YES, Question, QuestionId, QuestionKind,
    UNCERTAIN,
};
use crucible_contract::emits::FieldType;

use crate::plan::diag;
use crate::plan::ir::predicate::{FieldPredicate, PredValue, Predicate};
use crate::plan::ir::{Declared, Emits, OutputField, OutputRef, Task, TaskName, When};
use crate::plan::starlark::error::CompileError;
use crate::plan::starlark::state::{
    CompileState, FieldRoute, Result, Value, at_task, each_task_mut, identifier, replaced,
    take_bool_default, take_labels, wrong_type,
};
use crate::plan::starlark::values::{
    AnswerRef, ConditionOperand, DeclaredOutput, Selection, Subject, resolve_output,
};

/// `when = gate.area.any_of(...)`, `when = gate.area.otherwise()`, or a bare `when = gate.area`,
/// which on a noul means `"yes"`. The deprecated `answers` and `otherwise` arguments select for a
/// bare question.
pub(crate) fn take_when(
    named: &mut BTreeMap<String, Value>,
    state: &CompileState,
    task: &TaskName,
) -> Result<Option<Predicate>> {
    let answers = take_labels(named, "answers")?;
    let otherwise = take_bool_default(named, "otherwise", false)?;
    match named.remove("when") {
        None | Some(Value::None) => match (answers, otherwise) {
            (Some(_), _) => Err(CompileError::AnswersWithoutWhen),
            (None, true) => Err(CompileError::OtherwiseWithoutWhen),
            (None, false) => Ok(None),
        },
        Some(Value::Answer(asked)) => {
            route_when(asked, answers, otherwise, state, task).map(|w| Some(Predicate::Route(w)))
        }
        Some(Value::Output(output)) => {
            let values = answers.map(|labels| {
                labels
                    .into_iter()
                    .map(|label| PredValue::Text(label.to_string()))
                    .collect()
            });
            field_when(output, values, otherwise, state, task).map(Some)
        }
        Some(Value::Compound(spec)) => {
            if answers.is_some() || otherwise {
                return Err(CompileError::CompoundOperand);
            }
            let parts = spec
                .operands
                .into_iter()
                .map(|operand| {
                    let value = match operand {
                        ConditionOperand::When(when) => Value::When(when),
                        ConditionOperand::Answer(answer) => Value::Answer(answer),
                        ConditionOperand::Output(output) => Value::Output(output),
                        ConditionOperand::Compound(spec) => Value::Compound(spec),
                    };
                    take_when(
                        &mut BTreeMap::from([("when".to_owned(), value)]),
                        state,
                        task,
                    )?
                    .ok_or(CompileError::CompoundOperand)
                })
                .collect::<Result<Vec<_>>>()?;
            let predicate = match spec.kind {
                crate::plan::starlark::values::ConditionKind::All => Predicate::All(parts),
                crate::plan::starlark::values::ConditionKind::Any => Predicate::Any(parts),
            };
            predicate.shape()?;
            Ok(Some(predicate))
        }
        Some(Value::When(spec)) => {
            if answers.is_some() {
                return Err(replaced("answers", "when = question.any_of(...)"));
            }
            if otherwise {
                return Err(replaced("otherwise", "when = question.otherwise()"));
            }
            let (values, otherwise) = match spec.selection {
                Selection::Otherwise => (None, true),
                Selection::NotLabels => return Err(wrong_type("any_of", "label strings")),
                Selection::Answers(values) => (Some(values), false),
            };
            match spec.subject {
                Subject::Question(asked) => {
                    let labels = values.map(|values| labels_of(values, false)).transpose()?;
                    route_when(asked, labels, otherwise, state, task)
                        .map(|w| Some(Predicate::Route(w)))
                }
                Subject::Field {
                    reference,
                    declared,
                } => field_when(
                    resolve_output(&reference, &declared)?,
                    values,
                    otherwise,
                    state,
                    task,
                )
                .map(Some),
            }
        }
        Some(_) => Err(CompileError::WhenNotAnAnswer),
    }
}

pub(crate) fn check_compound(operands: &[ConditionOperand]) -> Result<(usize, usize)> {
    use crate::plan::ir::predicate::PredicateError;
    if !(2..=32).contains(&operands.len()) {
        return Err(PredicateError::Arity {
            count: operands.len(),
        }
        .into());
    }
    let mut nodes = 1;
    let mut depth = 1;
    for operand in operands {
        let (count, levels) = match operand {
            ConditionOperand::Compound(spec) => check_compound(&spec.operands)?,
            ConditionOperand::When(spec) if matches!(spec.selection, Selection::Otherwise) => {
                return Err(CompileError::CompoundOperand);
            }
            ConditionOperand::When(_)
            | ConditionOperand::Answer(_)
            | ConditionOperand::Output(_) => (1, 1),
        };
        nodes += count;
        depth = depth.max(levels + 1);
        if nodes > 64 || depth > 8 {
            return Err(PredicateError::Bound { nodes, depth }.into());
        }
    }
    Ok((nodes, depth))
}

fn labels_of(values: Vec<PredValue>, noul: bool) -> Result<Vec<Label>> {
    values
        .into_iter()
        .map(|value| match value {
            PredValue::Text(text) => identifier("any_of", Label::new(text)),
            PredValue::Bool(flag) if noul => {
                identifier("any_of", Label::new(if flag { NOUL_YES } else { NOUL_NO }))
            }
            PredValue::Bool(_) => Err(wrong_type("any_of", "label strings")),
        })
        .collect()
}

fn field_when(
    output: DeclaredOutput,
    values: Option<Vec<PredValue>>,
    otherwise: bool,
    state: &CompileState,
    task: &TaskName,
) -> Result<Predicate> {
    if let Some(kind) = route_kind(output.ty.as_ref()) {
        let noul = kind == QuestionKind::Noul;
        let asked = field_question(output.reference, kind, state)?;
        let labels = values.map(|values| labels_of(values, noul)).transpose()?;
        return route_when(asked, labels, otherwise, state, task).map(Predicate::Route);
    }
    if otherwise {
        return Err(not_answerable(&output.reference, output.ty.as_ref()));
    }
    field_predicate(output, values).map(Predicate::Field)
}

pub(crate) fn field_predicate(
    output: DeclaredOutput,
    values: Option<Vec<PredValue>>,
) -> Result<FieldPredicate> {
    if values.as_ref().is_some_and(Vec::is_empty) {
        return Err(CompileError::EmptyAnswers);
    }
    let boolean = output.ty == Some(FieldType::Boolean);
    let is = values
        .unwrap_or_default()
        .into_iter()
        .map(|value| match value {
            PredValue::Text(text) if boolean && text == NOUL_YES => PredValue::Bool(true),
            PredValue::Text(text) if boolean && text == NOUL_NO => PredValue::Bool(false),
            value => value,
        })
        .collect();
    Ok(FieldPredicate {
        task: output.reference.task,
        field: output.reference.field,
        is,
    })
}

fn route_kind(ty: Option<&FieldType>) -> Option<QuestionKind> {
    match ty {
        Some(FieldType::Boolean) => Some(QuestionKind::Noul),
        Some(FieldType::OneOf(labels)) if labels.len() >= 2 => Some(QuestionKind::Choice {
            options: labels
                .iter()
                .map(|label| ChoiceOption {
                    label: label.clone(),
                    description: None,
                })
                .collect(),
            multiple: false,
        }),
        _ => None,
    }
}

fn not_answerable(reference: &OutputRef, ty: Option<&FieldType>) -> CompileError {
    CompileError::WhenFieldNotAnswerable {
        reference: reference.to_string(),
        declared: ty.map_or_else(|| "untyped".to_owned(), ToString::to_string),
    }
}

/// The question a `when` asks of `producer.field`: yes or no of a boolean, one of the labels of a
/// label list. The route that answers it from the producer's output is added in `workflow()`.
fn field_question(
    reference: OutputRef,
    kind: QuestionKind,
    state: &CompileState,
) -> Result<AnswerRef> {
    let question = identifier("when", QuestionId::new(reference.field.0.clone()))?;
    let route = TaskName::declared(&format!("{}-{}", reference.task, reference.field.0))?;
    let asked = Question {
        instructions: reference.to_string(),
        kind,
        drop: Vec::new(),
    };
    state.context_mut().field_routes.insert(
        route.clone(),
        FieldRoute {
            producer: reference.task,
            question: question.clone(),
            asked: asked.clone(),
        },
    );
    Ok(AnswerRef {
        task: route,
        question,
        asked: CompiledQuestion::Declared(asked),
    })
}

fn route_when(
    asked: AnswerRef,
    answers: Option<Vec<Label>>,
    otherwise: bool,
    state: &CompileState,
    task: &TaskName,
) -> Result<When> {
    if otherwise {
        if answers.is_some() {
            return Err(CompileError::OtherwiseWithAnswers);
        }
        state.context_mut().otherwise.insert(task.0.clone());
        return Ok(When {
            task: asked.task,
            question: asked.question,
            is: Vec::new(),
            any_option: false,
        });
    }
    if answers.as_ref().is_some_and(Vec::is_empty) {
        return Err(CompileError::EmptyAnswers);
    }
    let is = match (answers, asked.asked.declared().map(|q| &q.kind)) {
        (_, Some(QuestionKind::Pick { .. })) => return Err(CompileError::WhenNotAnAnswer),
        (Some(answers), _) => answers,
        (None, Some(QuestionKind::Noul)) => vec![identifier("answers", Label::new(NOUL_YES))?],
        (None, Some(QuestionKind::Choice { .. } | QuestionKind::Score { .. }) | None) => {
            return Err(CompileError::MissingArgument {
                argument: "answers".to_owned(),
            });
        }
    };
    if asked.asked.options_from().is_some()
        && let Some(label) = is.iter().find(|label| !label.is_uncertain())
    {
        return Err(CompileError::AnswerNamesDynamicOption {
            asked: format!("{}.{}", asked.task, asked.question),
            label: label.to_string(),
        });
    }
    if let Some(label) = is.iter().find(|label| !asked.asked.resolves_to(label)) {
        let declared: Vec<String> = asked
            .asked
            .labels()
            .iter()
            .map(ToString::to_string)
            .chain([UNCERTAIN.to_owned()])
            .collect();
        return Err(CompileError::UnknownAnswer {
            asked: format!("{}.{}", asked.task, asked.question),
            label: label.to_string(),
            suggestion: diag::suggest(label.as_str(), declared.iter().map(String::as_str))
                .map(str::to_owned),
            declared: declared.join(", "),
        });
    }
    Ok(When {
        task: asked.task,
        question: asked.question,
        is,
        any_option: false,
    })
}

pub(crate) fn place_field_predicates(tasks: &mut [Task], state: &CompileState) -> Result<()> {
    let plain: BTreeMap<TaskName, Emits> = tasks
        .iter()
        .filter(|task| task.block().is_none())
        .map(|task| (task.name.clone(), task.emits.clone()))
        .collect();
    each_task_mut(tasks, "", &mut |path, task| {
        let root = (!path.contains('/') && task.block().is_none()).then_some(&plain);
        place_one(task, root, state)
    })
}

fn place_one(
    task: &mut Task,
    root: Option<&BTreeMap<TaskName, Emits>>,
    state: &CompileState,
) -> Result<()> {
    if let Some(Predicate::All(parts) | Predicate::Any(parts)) = &task.when {
        let all = matches!(task.when, Some(Predicate::All(_)));
        let mut placed = Vec::new();
        for part in parts.clone() {
            task.when = Some(part);
            place_one(task, root, state)?;
            placed.push(task.when.take().ok_or(CompileError::CompoundOperand)?);
        }
        task.when = Some(if all {
            Predicate::All(placed)
        } else {
            Predicate::Any(placed)
        });
        return Ok(());
    }
    let route = match &task.when {
        None => return Ok(()),
        Some(Predicate::Field(field)) => {
            let Some(emits) = root.and_then(|plain| plain.get(&field.task)) else {
                return Ok(());
            };
            let ty = match emits.field(&field.field.0) {
                Declared::Typed(ty) => Some(ty.clone()),
                _ => None,
            };
            let reference = OutputRef {
                task: field.task.clone(),
                field: field.field.clone(),
            };
            let error = not_answerable(&reference, ty.as_ref());
            return Err(at_task(state, &task.name, error));
        }
        Some(Predicate::Route(when)) => when,
        Some(Predicate::All(_) | Predicate::Any(_)) => return Err(CompileError::CompoundOperand),
    };
    let (producer, question, noul, pending) = {
        let context = state.context_mut();
        let Some(field) = context.field_routes.get(&route.task) else {
            return Ok(());
        };
        if root.is_some_and(|plain| plain.contains_key(&field.producer)) {
            return Ok(());
        }
        (
            field.producer.clone(),
            field.question.clone(),
            field.asked.kind == QuestionKind::Noul,
            context.otherwise.contains(&task.name.0),
        )
    };
    let reference = format!("{producer}.{question}");
    if pending {
        let error = CompileError::OtherwiseOnFieldPredicate { reference };
        return Err(at_task(state, &task.name, error));
    }
    if route.is.iter().any(Label::is_uncertain) {
        let error = CompileError::UncertainOnFieldPredicate { reference };
        return Err(at_task(state, &task.name, error));
    }
    let is = match route.is.as_slice() {
        [only] if noul && only.as_str() == NOUL_YES => Vec::new(),
        labels if noul => labels
            .iter()
            .map(|label| PredValue::Bool(label.as_str() == NOUL_YES))
            .collect(),
        labels => labels
            .iter()
            .map(|label| PredValue::Text(label.to_string()))
            .collect(),
    };
    let synthetic = route.task.clone();
    if let Some(at) = task.depends_on.iter().position(|d| d == &synthetic) {
        if task.depends_on.contains(&producer) {
            task.depends_on.remove(at);
        } else if let Some(slot) = task.depends_on.get_mut(at) {
            *slot = producer.clone();
        }
    }
    task.when = Some(Predicate::Field(FieldPredicate {
        task: producer,
        field: OutputField(question.to_string()),
        is,
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::predicate::Predicate;
    use crate::plan::starlark::compile_source;

    #[test]
    fn compound_conditions_include_every_dependency_and_preserve_block_scope() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("crucible.toml"), "edition = 3\n").unwrap();
        let file = dir.path().join("workflow.star");
        for (constructor, nested) in [("All", false), ("Any", false), ("All", true)] {
            let body = format!(
                r#"a = task.Command("a", run = "true", emits = {{"ready": "boolean"}})
b = task.Command("b", run = "true", emits = {{"ready": "boolean"}})
c = task.Command("c", run = "true", when = condition.{constructor}(a.ready, b.ready))
"#
            );
            let source = if nested {
                format!(
                    "{body}root = task.Block(\"root\", tasks = [a, b, c])\nworkflow.Playbook(tasks = [root])"
                )
            } else {
                format!("{body}workflow.Playbook(tasks = [a, b, c])")
            };
            let compiled = compile_source(&source, &file, dir.path()).unwrap();
            let tasks = if nested {
                &compiled.workflow.tasks[0].block().unwrap().task
            } else {
                &compiled.workflow.tasks
            };
            let consumer = tasks.iter().find(|task| task.name.as_str() == "c").unwrap();
            assert_eq!(consumer.depends_on.len(), 2);
            let predicate = consumer.when.as_ref().unwrap();
            assert_eq!(predicate.leaves().len(), 2);
            assert_eq!(matches!(predicate, Predicate::All(_)), constructor == "All");
            for leaf in predicate.leaves() {
                assert_eq!(matches!(leaf, Predicate::Field(_)), nested);
            }
        }
    }

    #[test]
    fn compound_conditions_refuse_ambiguous_else_and_invalid_operands() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for expression in [
            "condition.All(a.ready)",
            "condition.Any(a.ready, True)",
            "condition.All(a.ready, a.ready.otherwise())",
        ] {
            let source = format!(
                "a = task.Command(\"a\", run = \"true\", emits = {{\"ready\": \"boolean\"}})\nc = task.Command(\"c\", run = \"true\", when = {expression})\nworkflow.Playbook(tasks = [a, c])"
            );
            assert!(
                compile_source(&source, &file, dir.path()).is_err(),
                "{expression}"
            );
        }
    }
}
