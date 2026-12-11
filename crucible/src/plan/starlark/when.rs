//! A task's `when`: a route's answer, or a field of a task's output, and where each form lands.

use std::collections::BTreeMap;

use crucible_contract::decision::{
    ChoiceOption, CompiledQuestion, Label, NOUL_NO, NOUL_YES, Question, QuestionId, QuestionKind,
    UNCERTAIN,
};
use crucible_contract::emits::FieldType;

use crate::plan::diag;
use crate::plan::ir::predicate::{FieldPredicate, PredValue, Predicate};
use crate::plan::ir::{Declared, Emits, OutputField, OutputRef, Task, TaskKind, TaskName, When};
use crate::plan::starlark::error::CompileError;
use crate::plan::starlark::values::{
    AnswerRef, DeclaredOutput, Selection, Subject, resolve_output,
};
use crate::plan::starlark::{
    CompileState, FieldRoute, Result, Value, at_task, identifier, replaced, take_bool_default,
    take_labels, wrong_type,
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
    place(tasks, Some(&plain), state)
}

fn place(
    tasks: &mut [Task],
    root: Option<&BTreeMap<TaskName, Emits>>,
    state: &CompileState,
) -> Result<()> {
    for task in tasks.iter_mut() {
        let plain = root.filter(|_| task.block().is_none());
        place_one(task, plain, state)?;
        if let TaskKind::Block(block) = &mut task.task {
            for list in [&mut block.task, &mut block.catch, &mut block.ensure] {
                place(list, None, state)?;
            }
        }
    }
    Ok(())
}

fn place_one(
    task: &mut Task,
    root: Option<&BTreeMap<TaskName, Emits>>,
    state: &CompileState,
) -> Result<()> {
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
