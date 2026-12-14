//! Named-argument DSL constructors and workflow assembly.

use std::collections::BTreeMap;

use crucible_contract::decision::{
    CompiledQuestion, DynamicChoice, OptionSource, Question, QuestionKind,
};
use starlark_syntax::codemap::FileSpan;

use crate::crucible::Direction;
use crate::knobs::{Harness, ReasoningEffort};
use crate::plan::ir::execution::{ContainerImage, Execution};
use crate::plan::ir::{
    Decider, Emits, EngineOp, Join, MAX_REPAIR_CEILING, OutputField, Revise, Stage, Task, TaskKind,
    TaskName,
};
use crate::plan::starlark::authored::{authored_join, authored_stage};
use crate::plan::starlark::block;
use crate::plan::starlark::call;
use crate::plan::starlark::error::{CompileError, MAX_CONSTRUCTED_TASKS, WarningKind};
use crate::plan::starlark::fanout::{self, check_fanout, take_fanout, take_keyed};
use crate::plan::starlark::idents;
use crate::plan::starlark::passes;
use crate::plan::starlark::state::{
    CompileState, Result, Value, at_task, check_task_count, each_list_mut, each_task_mut, engine,
    engine_task, imply_dependencies, is_valid_session_name, isolation, no_unknown_kwargs,
    note_explicit_knobs, replacement, revise_rounds, skill_prompt, take_bool_default, take_bound,
    take_choice, take_decider, take_declared_name, take_dependencies, take_described,
    take_emitted_files, take_int, take_labels, take_named_task_names, take_optional_history,
    take_optional_number, take_optional_string, take_optional_task_name, take_output_fields,
    take_pick_source, take_prompt, take_questions, take_repair, take_report_destination,
    take_revise, take_route_files, take_session, take_string, take_string_default, take_task_name,
    take_task_names, take_timeout, take_value, task_list, task_name_entry, task_names, wrong_type,
};
use crate::plan::starlark::values::{Bound, DeciderSpec, SessionDecl, TaskDefaults};
use crate::plan::starlark::when::{self, take_when};
use crate::plan::workflow::{WorkflowCfg, WorkflowType};

fn typed_literal<T: serde::de::DeserializeOwned>(
    value: Value,
    argument: &'static str,
) -> Result<T> {
    fn json(value: Value, argument: &'static str) -> Result<serde_json::Value> {
        Ok(match value {
            Value::String(value) => value.into(),
            Value::Int(value) => value.into(),
            Value::Map(entries) => serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| Ok((key, json(value, argument)?)))
                    .collect::<Result<_>>()?,
            ),
            Value::List(items) => serde_json::Value::Array(
                items
                    .into_iter()
                    .map(|value| json(value, argument))
                    .collect::<Result<_>>()?,
            ),
            Value::External(_) | Value::ParamRef { .. } => {
                return Err(CompileError::ExternalOutsidePrompt {
                    argument: argument.to_owned(),
                });
            }
            _ => {
                return Err(wrong_type(
                    argument,
                    "a literal string, integer, list, or dictionary",
                ));
            }
        })
    }
    serde_json::from_value(json(value, argument)?)
        .map_err(|source| CompileError::StructuredExecution { argument, source })
}

fn take_command(
    named: &mut BTreeMap<String, Value>,
) -> Result<crucible_contract::command::CommandSpec> {
    typed_literal(take_value(named, "run")?, "run")
}

pub(crate) fn constructor(
    function: &str,
    mut named: BTreeMap<String, Value>,
    state: &CompileState,
    at: &FileSpan,
) -> Result<Value> {
    state.context_mut().call = Some(at.clone());
    for argument in named.keys() {
        if let Some((argument, replacement)) = replacement(function, argument) {
            state.warn(WarningKind::DeprecatedArgument {
                argument,
                replacement,
            });
        }
    }
    match function {
        "call" | "watch" => {}
        "agent" => call::refuse_param_refs(&named, &["prompt"])?,
        "skill" => call::refuse_param_refs(&named, &["args"])?,
        _ => call::refuse_param_refs(&named, &[])?,
    }
    if function == "workflow" {
        let workflow_type = match take_string_default(&mut named, "type", "autoresearch")?.as_str()
        {
            "autoresearch" => WorkflowType::Autoresearch,
            "custom" => WorkflowType::Custom,
            "playbook" => WorkflowType::Playbook,
            other => {
                return Err(CompileError::UnknownWorkflowType {
                    got: other.to_owned(),
                });
            }
        };
        let defaults = match named.remove("defaults") {
            None | Some(Value::None) => TaskDefaults::default(),
            Some(Value::Defaults(defaults)) => defaults,
            Some(_) => return Err(wrong_type("defaults", "task_defaults(...)")),
        };
        let result = take_optional_task_name(&mut named, "result")?;
        let tasks = match named.remove("tasks") {
            Some(Value::List(tasks)) => assemble(task_list("workflow", tasks)?, defaults, state)?,
            None if workflow_type == WorkflowType::Playbook => {
                infer_tasks(result.as_ref(), defaults, state)?
            }
            None => {
                return Err(CompileError::MissingArgument {
                    argument: "tasks".to_owned(),
                });
            }
            Some(_) => return Err(CompileError::TasksNotList),
        };
        let history_record = take_optional_task_name(&mut named, "history_record")?;
        no_unknown_kwargs(function, &named)?;
        let workflow = WorkflowCfg {
            workflow_type,
            result,
            tasks,
            file: None,
            resolved_from: None,
            edition: Default::default(),
            params: BTreeMap::new(),
            env: crate::host_env::DeclaredEnv::default(),
            servers: Vec::new(),
            history_record,
        };
        return validated(workflow, state);
    }
    if function == "session" {
        let name = take_string(&mut named, "name")?;
        if !is_valid_session_name(&name) {
            return Err(CompileError::InvalidSessionName { name });
        }
        let decl = SessionDecl {
            harness: take_choice(&mut named, "harness")?,
            model: take_optional_string(&mut named, "model")?,
            effort: take_choice(&mut named, "effort")?,
            name,
        };
        no_unknown_kwargs(function, &named)?;
        let mut context = state.context_mut();
        if let Some((_, first)) = context.sessions.get(&decl.name) {
            return Err(CompileError::DuplicateSession {
                name: decl.name.clone(),
                first: first.clone(),
            });
        }
        context
            .sessions
            .insert(decl.name.clone(), (decl.clone(), at.clone()));
        return Ok(Value::Session(decl));
    }
    if matches!(function, "noul" | "choice" | "score" | "pick") {
        let instructions = take_string(&mut named, "ask")?;
        let options_from = match (function, named.get("options")) {
            ("choice", Some(Value::Output(output))) => Some(OptionSource {
                task: output.reference.task.0.clone(),
                field: output.reference.field.0.clone(),
            }),
            _ => None,
        };
        let question = match options_from {
            Some(options_from) => {
                named.remove("options");
                CompiledQuestion::Dynamic(DynamicChoice {
                    instructions,
                    options_from,
                    drop: take_labels(&mut named, "drop")?.unwrap_or_default(),
                })
            }
            None => {
                let kind = match function {
                    "noul" => QuestionKind::Noul,
                    "choice" => QuestionKind::Choice {
                        options: take_described(&mut named, "options")?,
                        multiple: take_bool_default(&mut named, "multiple", false)?,
                    },
                    "score" => QuestionKind::Score {
                        levels: take_described(&mut named, "levels")?,
                    },
                    _ => QuestionKind::Pick {
                        source: take_pick_source(&mut named)?,
                        multiple: take_bool_default(&mut named, "multiple", false)?,
                    },
                };
                let drop = if function == "pick" {
                    Vec::new()
                } else {
                    take_labels(&mut named, "drop")?.unwrap_or_default()
                };
                CompiledQuestion::Declared(Question {
                    instructions,
                    kind,
                    drop,
                })
            }
        };
        no_unknown_kwargs(function, &named)?;
        question
            .validate()
            .map_err(|error| CompileError::InvalidQuestion { error })?;
        return Ok(Value::Question(question));
    }
    if let Some(value) = value_constructor(function, &mut named, state, at)? {
        no_unknown_kwargs(function, &named)?;
        return Ok(value);
    }
    if matches!(
        function,
        "prompt_file" | "schema_file" | "param" | "optional" | "default_autoresearch"
    ) {
        return Err(CompileError::NotOnePositional {
            function: function.to_owned(),
        });
    }

    if named.contains_key("inputs")
        && state.context_mut().edition_at(at)? != crate::manifest::edition::Edition::Three
    {
        return Err(CompileError::NamedInputsEdition);
    }
    let task = match function {
        "agent" | "skill" => {
            let name = take_declared_name(&mut named, "name")?;
            let prompt = if function == "skill" {
                skill_prompt(&mut named, state, &name.0, at)?
            } else {
                take_prompt(&mut named, "prompt")?
            };
            let mut harness: Option<Harness> = take_choice(&mut named, "harness")?;
            let mut model = take_optional_string(&mut named, "model")?;
            let mut effort: Option<ReasoningEffort> = take_choice(&mut named, "effort")?;
            if named.contains_key("sandbox") {
                state
                    .context_mut()
                    .explicit_knobs
                    .entry(name.0.clone())
                    .or_default()
                    .sandbox = true;
            }
            let sandbox = take_optional_string(&mut named, "sandbox")?;
            let keep_open = take_bool_default(&mut named, "keep_open", false)?;
            let interactive = take_bool_default(&mut named, "interactive", false)? || keep_open;
            let session = take_session(&mut named, state, at)?;
            if let Some(decl) = &session {
                let conflict =
                    |knob, mine: &str, theirs: &str| CompileError::SessionConfigConflict {
                        task: name.0.clone(),
                        knob,
                        mine: mine.to_owned(),
                        session: decl.name.clone(),
                        theirs: theirs.to_owned(),
                    };
                match (harness, decl.harness) {
                    (Some(mine), Some(theirs)) if mine != theirs => {
                        return Err(conflict("harness", mine.as_str(), theirs.as_str()));
                    }
                    (None, theirs) => harness = theirs,
                    _ => {}
                }
                match (&model, &decl.model) {
                    (Some(mine), Some(theirs)) if mine != theirs => {
                        return Err(conflict("model", mine, theirs));
                    }
                    (None, theirs) => model = theirs.clone(),
                    _ => {}
                }
                match (effort, decl.effort) {
                    (Some(mine), Some(theirs)) if mine != theirs => {
                        return Err(conflict("effort", mine.as_flag(), theirs.as_flag()));
                    }
                    (None, theirs) => effort = theirs,
                    _ => {}
                }
            }
            let kind = TaskKind::Agent {
                prompt,
                harness,
                model,
                effort,
                sandbox,
                interactive,
                keep_open,
            };
            dsl_task(&mut named, state, name, kind, session.map(|decl| decl.name))?
        }
        "command" => {
            let name = take_declared_name(&mut named, "name")?;
            let kind = TaskKind::Command {
                command: take_command(&mut named)?,
            };
            dsl_task(&mut named, state, name, kind, None)?
        }
        "call" => call::call_task(&mut named, state)?,
        "block" => {
            let (name, kind) = block::block_kind(&mut named)?;
            dsl_task(&mut named, state, name, kind, None)?
        }
        "watch" => call::watch_task(&mut named, state)?,
        "evaluate" => {
            let name = take_declared_name(&mut named, "name")?;
            let command = take_command(&mut named)?;
            let (threshold, direction) = take_bound(&mut named)?;
            let kind = TaskKind::Evaluate {
                command,
                threshold,
                direction,
            };
            dsl_task(&mut named, state, name, kind, None)?
        }
        "report" => Task {
            inputs: Default::default(),
            bounded_outputs: false,
            name: take_declared_name(&mut named, "name")?,
            task: TaskKind::Report {
                destination: take_report_destination(&mut named)?,
                template: {
                    let path = take_string(&mut named, "template")?;
                    state.context_mut().prompt_file(&path, at)?
                },
                result: take_optional_task_name(&mut named, "result")?,
                severity_field: take_optional_string(&mut named, "severity_field")?
                    .map(OutputField),
            },
            depends_on: Vec::new(),
            session: None,
            needs: "any".to_owned(),
            required: take_bool_default(&mut named, "required", true)?,
            execution: None,
            isolation: None,
            join: Join::All,
            stage: Stage::Epilogue,
            emits: Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        },
        "top_k" => {
            let k = take_int(&mut named, "k")?;
            if k <= 0 {
                return Err(CompileError::TopKZero);
            }
            let direction = match take_string(&mut named, "direction")?.as_str() {
                "lower" => Direction::Lower,
                "higher" => Direction::Higher,
                other => {
                    return Err(CompileError::UnknownTopKDirection {
                        got: other.to_owned(),
                    });
                }
            };
            let depends_on = take_task_names(&mut named)?;
            if depends_on.is_empty() {
                return Err(CompileError::TopKWithoutDependencies);
            }
            Task {
                inputs: Default::default(),
                bounded_outputs: false,
                name: take_declared_name(&mut named, "name")?,
                task: TaskKind::TopK {
                    k: k as u32,
                    direction,
                },
                depends_on,
                session: None,
                needs: "any".to_owned(),
                required: take_bool_default(&mut named, "required", true)?,
                execution: None,
                isolation: None,
                join: Join::Passed,
                stage: Stage::Iteration,
                emits: Emits::default(),
                emits_files: Vec::new(),
                over: None,
                max_fanout: None,
                keyed: Vec::new(),
                revise: None,
                timeout: None,
                when: None,
                history: None,
                repair: 0,
                optional: Vec::new(),
            }
        }
        "route" => {
            let name = take_declared_name(&mut named, "name")?;
            let questions = take_questions(&mut named)?;
            let DeciderSpec { decider, timeout } = take_decider(&mut named, state, &name, at)?;
            let needs = match decider {
                Decider::Model { .. } => crate::plan::ir::NEEDS_DECISION,
                Decider::Output { .. } => "any",
                Decider::Human { .. } => crate::plan::ir::NEEDS_HUMAN,
            };
            let (depends_on, optional) = take_dependencies(&mut named, state, &name)?;
            let (over, max_fanout) = take_fanout(&mut named)?;
            note_explicit_knobs(&named, state, &name);
            let mut task = Task {
                inputs: Default::default(),
                bounded_outputs: false,
                task: TaskKind::Route { questions, decider },
                depends_on,
                optional,
                session: None,
                needs: needs.to_owned(),
                required: take_bool_default(&mut named, "required", true)?,
                execution: None,
                isolation: None,
                join: authored_join(&take_string_default(&mut named, "join", "all")?, state)?,
                stage: authored_stage(
                    &take_string_default(&mut named, "stage", "iteration")?,
                    state,
                )?,
                emits: Emits::default(),
                emits_files: Vec::new(),
                over,
                max_fanout,
                keyed: take_keyed(&mut named)?,
                revise: None,
                timeout,
                when: take_when(&mut named, state, &name)?,
                name,
                history: None,
                repair: 0,
            };
            imply_dependencies(&mut task, state);
            check_fanout(&task)?;
            task
        }
        "propose" => {
            let session = take_session(&mut named, state, at)?;
            if let Some(decl) = &session
                && decl.has_defaults()
            {
                return Err(CompileError::ProposeSessionDefaults {
                    name: decl.name.clone(),
                });
            }
            let mut task = engine_task(&mut named, EngineOp::Propose, None)?;
            task.session = session.map(|decl| decl.name);
            task
        }
        "apply" => engine_task(&mut named, EngineOp::Apply, None)?,
        "measure" => engine_task(&mut named, EngineOp::Measure, None)?,
        "grade" => {
            let source = take_task_name(&mut named, "score")?;
            let tiebreak = take_optional_task_name(&mut named, "tiebreak")?;
            let mut evidence = take_named_task_names(&mut named, "evidence")?;
            if !evidence.contains(&source) {
                evidence.push(source.clone());
            }
            if let Some(t) = &tiebreak
                && !evidence.contains(t)
            {
                evidence.push(t.clone());
            }
            let mut task = engine(
                &take_string(&mut named, "name")?,
                EngineOp::Grade,
                Some(source),
                evidence,
            );
            if let TaskKind::Engine { tiebreak: slot, .. } = &mut task.task {
                *slot = tiebreak;
            }
            task.join =
                match authored_join(&take_string_default(&mut named, "join", "passed")?, state)? {
                    Join::Settled => return Err(CompileError::SettledJoinOnGrade),
                    join => join,
                };
            task
        }
        "decide" => {
            let source = take_task_name(&mut named, "measurement")?;
            let depends_on = match named.remove("depends_on") {
                None => vec![source.clone()],
                Some(value) => task_names("depends_on", value)?,
            };
            engine(
                &take_string(&mut named, "name")?,
                EngineOp::Decide,
                Some(source),
                depends_on,
            )
        }
        _ => {
            return Err(CompileError::UnknownFunction {
                function: function.to_owned(),
                suggestion: None,
            });
        }
    };
    no_unknown_kwargs(function, &named)?;
    let constructed = {
        let mut context = state.context_mut();
        context
            .constructed_tasks
            .insert(task.name.0.clone(), at.clone());
        if context.sketch.len() < MAX_CONSTRUCTED_TASKS {
            context.sketch.push(task.clone());
        }
        context.constructed_tasks.len()
    };
    if constructed > MAX_CONSTRUCTED_TASKS {
        return Err(CompileError::TooManyTasks {
            function: function.to_owned(),
            count: constructed,
        });
    }
    Ok(Value::Task(Box::new(task)))
}

fn infer_tasks(
    result: Option<&TaskName>,
    defaults: TaskDefaults,
    state: &CompileState,
) -> Result<Vec<Task>> {
    let result = result.ok_or(CompileError::InferredTasksNeedResult)?;
    let constructed = {
        let context = state.context_mut();
        if !context.others.is_empty() {
            return Err(CompileError::InferredTasksWithOthers);
        }
        context.sketch.clone()
    };
    let mut names = std::collections::BTreeSet::new();
    for task in &constructed {
        if !names.insert(&task.name) {
            return Err(CompileError::InferredTasksAmbiguousName {
                name: task.name.to_string(),
            });
        }
    }
    let nested: std::collections::BTreeSet<_> = constructed
        .iter()
        .filter_map(Task::block)
        .flat_map(|block| block.lists())
        .flat_map(|(_, tasks)| crate::plan::ir::block::every_task(tasks))
        .map(|(_, task)| task.name.clone())
        .collect();
    let roots = constructed
        .into_iter()
        .filter(|task| !nested.contains(&task.name))
        .collect();
    let tasks = assemble(roots, defaults, state)?;
    let mut wanted = std::collections::BTreeSet::from([result.clone()]);
    loop {
        let before = wanted.len();
        for task in &tasks {
            if wanted.contains(&task.name) {
                wanted.extend(task.depends_on.iter().cloned());
            }
        }
        if wanted.len() == before {
            break;
        }
    }
    Ok(tasks
        .into_iter()
        .filter(|task| wanted.contains(&task.name))
        .collect())
}

fn value_constructor(
    function: &str,
    named: &mut BTreeMap<String, Value>,
    state: &CompileState,
    at: &FileSpan,
) -> Result<Option<Value>> {
    if let Some(ty) = crate::plan::starlark::params::constructor_type(function) {
        if let Some(unknown) = named.keys().find(|key| {
            !crate::plan::starlark::state::known_kwargs(function).contains(&key.as_str())
        }) {
            return Err(CompileError::UnknownArgument {
                function: function.to_owned(),
                argument: unknown.clone(),
                suggestion: None,
            });
        }
        let mut fields = std::mem::take(named);
        fields.insert("type".to_owned(), Value::String(ty.as_str().to_owned()));
        return Ok(Some(Value::Map(fields)));
    }
    let value = match function {
        "condition.All" | "condition.Any" => {
            let Value::List(operands) = take_value(named, "conditions")? else {
                return Err(wrong_type("conditions", "predicate operands"));
            };
            use crate::plan::starlark::values::ConditionOperand;
            let operands = operands
                .into_iter()
                .map(|value| match value {
                    Value::When(when) => Ok(ConditionOperand::When(when)),
                    Value::Answer(answer) => Ok(ConditionOperand::Answer(answer)),
                    Value::Output(output) => Ok(ConditionOperand::Output(output)),
                    Value::Compound(spec) => Ok(ConditionOperand::Compound(spec)),
                    _ => Err(CompileError::CompoundOperand),
                })
                .collect::<Result<Vec<_>>>()?;
            crate::plan::starlark::when::check_compound(&operands)?;
            Value::Compound(crate::plan::starlark::values::CompoundSpec {
                kind: if function == "condition.All" {
                    crate::plan::starlark::values::ConditionKind::All
                } else {
                    crate::plan::starlark::values::ConditionKind::Any
                },
                operands,
            })
        }
        "each" => fanout::each_value(named)?,
        "repeat" => fanout::repeat_value(named)?,
        "loop" => block::loop_value(named)?,
        "send_back" => {
            let tasks = match take_value(named, "tasks")? {
                list @ Value::List(_) => task_names("tasks", list)?,
                single => vec![task_name_entry("tasks", single)?],
            };
            if tasks.is_empty() {
                return Err(CompileError::ReviseNamesNoTask);
            }
            let max_rounds =
                revise_rounds(Some(take_value(named, "rounds")?))?.ok_or_else(|| {
                    CompileError::MissingArgument {
                        argument: "rounds".to_owned(),
                    }
                })?;
            Value::SendBack(Revise { tasks, max_rounds })
        }
        "report.Slack" => Value::Destination(crate::plan::ir::ReportDestination::Slack(
            crate::plan::ir::SlackDestination::default(),
        )),
        "others" => Value::Others,
        "item" => Value::Item,
        "budget" => call::budget(named)?,
        "task_defaults" => {
            let required = match named.remove("required") {
                None | Some(Value::None) => None,
                Some(Value::Bool(required)) => Some(required),
                Some(_) => return Err(wrong_type("required", "True or False")),
            };
            let isolated = match named.remove("isolated") {
                None | Some(Value::None) => None,
                Some(Value::Bool(isolated)) => Some(isolated),
                Some(_) => return Err(wrong_type("isolated", "True or False")),
            };
            let timeout = take_timeout(named)?;
            let repair = match named.remove("repair") {
                None | Some(Value::None) => None,
                Some(Value::Int(n)) => match u32::try_from(n) {
                    Ok(rounds) if rounds <= MAX_REPAIR_CEILING => Some(rounds),
                    _ => return Err(CompileError::RepairOutOfRange { got: n }),
                },
                Some(_) => return Err(CompileError::RepairNotInteger),
            };
            let sandbox = take_optional_string(named, "sandbox")?;
            let join = match named.remove("join") {
                None | Some(Value::None) => None,
                Some(Value::String(raw)) => Some(authored_join(&raw, state)?),
                Some(_) => return Err(wrong_type("join", "a string")),
            };
            Value::Defaults(TaskDefaults {
                required,
                isolated,
                timeout,
                repair,
                sandbox,
                join,
            })
        }
        "at_least" | "at_most" => {
            let threshold = match take_value(named, "bound")? {
                Value::Int(value) => f64::from(value),
                Value::Float(value) => value,
                _ => return Err(wrong_type("bound", "a number")),
            };
            let direction = if function == "at_least" {
                Direction::Higher
            } else {
                Direction::Lower
            };
            Value::Bound(Bound {
                threshold,
                direction,
            })
        }
        "model" => {
            let min_confidence =
                take_optional_number(named, "min_confidence")?.ok_or_else(|| {
                    CompileError::MissingArgument {
                        argument: "min_confidence".to_owned(),
                    }
                })?;
            Value::Decider(DeciderSpec {
                decider: Decider::Model {
                    min_confidence,
                    files: take_route_files(named)?,
                },
                timeout: None,
            })
        }
        "human" => {
            let review = match take_optional_string(named, "review")? {
                Some(path) => Some(state.context_mut().prompt_file(&path, at)?),
                None => None,
            };
            Value::Decider(DeciderSpec {
                decider: Decider::Human { review },
                timeout: take_timeout(named)?,
            })
        }
        "output" => Value::Decider(DeciderSpec {
            decider: Decider::Output {
                task: take_task_name(named, "task")?,
            },
            timeout: None,
        }),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn dsl_task(
    named: &mut BTreeMap<String, Value>,
    state: &CompileState,
    name: TaskName,
    kind: TaskKind,
    session: Option<String>,
) -> Result<Task> {
    note_explicit_knobs(named, state, &name);
    let inputs = match named.remove("inputs") {
        None => crate::plan::ir::inputs::InputDelivery::Legacy,
        Some(Value::Map(entries)) => {
            let mut bindings = BTreeMap::new();
            for (name, value) in entries {
                let Value::Output(output) = value else {
                    return Err(CompileError::NamedInputReference { name });
                };
                bindings.insert(
                    crate::plan::ir::inputs::InputName::try_from(name)?,
                    output.reference,
                );
            }
            crate::plan::ir::inputs::InputDelivery::named(bindings)
        }
        Some(_) => {
            return Err(CompileError::NamedInputReference {
                name: "inputs".to_owned(),
            });
        }
    };
    let when = take_when(named, state, &name)?;
    let repair = take_repair(named, &kind)?;
    let (depends_on, optional) = take_dependencies(named, state, &name)?;
    let (over, max_fanout) = take_fanout(named)?;
    let image = take_optional_string(named, "image")?;
    let execution = match named.remove("execution") {
        Some(value) if !matches!(value, Value::None) => {
            if image.is_some() {
                return Err(CompileError::ExecutionWithImage);
            }
            Some(typed_literal(value, "execution")?)
        }
        _ => image
            .map(|image| {
                ContainerImage::try_from(image).map(|image| Execution::Container {
                    image,
                    working_dir: None,
                    resources: None,
                })
            })
            .transpose()?,
    };
    let mut task = Task {
        name,
        task: kind,
        inputs,
        bounded_outputs: false,
        depends_on,
        optional,
        session,
        needs: take_string_default(named, "needs", "any")?,
        required: take_bool_default(named, "required", true)?,
        execution,
        isolation: isolation(take_bool_default(named, "isolated", false)?),
        join: authored_join(&take_string_default(named, "join", "all")?, state)?,
        stage: authored_stage(&take_string_default(named, "stage", "iteration")?, state)?,
        emits: take_output_fields(named)?,
        emits_files: take_emitted_files(named)?,
        over,
        max_fanout,
        keyed: take_keyed(named)?,
        when,
        revise: take_revise(named)?,
        timeout: take_timeout(named)?,
        history: take_optional_history(named)?,
        repair,
    };
    imply_dependencies(&mut task, state);
    check_fanout(&task)?;
    let others = state.context_mut().others.contains(&task.name.0);
    if task.join == Join::Settled && task.depends_on.is_empty() && !others {
        return Err(CompileError::SettledJoinWithoutDependencies {
            task: task.name.0.clone(),
        });
    }
    if let Some(reserved) = task
        .depends_on
        .iter()
        .find(|d| crate::plan::ir::RESERVED_INPUTS.contains(&d.0.as_str()))
    {
        return Err(CompileError::ReservedDependencyName {
            task: task.name.0.clone(),
            dependency: reserved.0.clone(),
        });
    }
    Ok(task)
}

pub(crate) fn validated(workflow: WorkflowCfg, state: &CompileState) -> Result<Value> {
    use crate::plan::ir::error::PlanError;
    use crate::plan::workflow::WorkflowError;
    let (tasks, error) = match workflow.validate_located() {
        Ok(()) => return Ok(Value::Workflow(workflow)),
        Err(boxed) => *boxed,
    };
    let errors = match error {
        WorkflowError::Plan(PlanError::Many { errors }) => errors,
        error => {
            let message = error.to_string();
            for task in &tasks {
                state.mark_broken(task, message.clone());
            }
            let error = CompileError::from(error);
            let blocks = workflow.tasks.iter().any(|t| t.block().is_some());
            return Err(match tasks.as_slice() {
                [task] if blocks || idents::block_arguments(&error).is_some() => {
                    at_task(state, task, error)
                }
                _ => error,
            });
        }
    };
    for (task, error) in errors {
        state.mark_broken(&task, error.to_string());
        let error = CompileError::Workflow(WorkflowError::Plan(error));
        state.record(at_task(state, &task, error));
    }
    Ok(Value::Poison)
}

pub(crate) fn assemble(
    mut tasks: Vec<Task>,
    defaults: TaskDefaults,
    state: &CompileState,
) -> Result<Vec<Task>> {
    check_task_count("workflow", crate::plan::ir::block::every_task(&tasks).len())?;
    apply_defaults(&mut tasks, defaults, state);
    when::place_field_predicates(&mut tasks, state)?;
    passes::add_field_routes(&mut tasks, state)?;
    each_list_mut(&mut tasks, &mut |list| passes::expand_others(list, state))?;
    passes::expand_otherwise(&mut tasks, state)?;
    passes::drop_unread_answers(&mut tasks, state);
    each_list_mut(&mut tasks, &mut |list| {
        passes::complete_revise_bodies(list);
        Ok(())
    })?;
    Ok(tasks)
}

fn apply_defaults(tasks: &mut [Task], defaults: TaskDefaults, state: &CompileState) {
    let context = state.context_mut();
    let _ = each_task_mut(tasks, "", &mut |_, task| {
        let explicit = context
            .explicit_knobs
            .get(&task.name.0)
            .copied()
            .unwrap_or_default();
        let is_core = matches!(
            task.task,
            TaskKind::Agent { .. } | TaskKind::Command { .. } | TaskKind::Evaluate { .. }
        );
        let is_routed = is_core || matches!(task.task, TaskKind::Route { .. });
        if is_routed
            && let Some(required) = defaults.required
            && !explicit.required
        {
            task.required = required;
        }
        if is_routed
            && let Some(join) = defaults.join
            && !explicit.join
            && (!task.depends_on.is_empty() || context.others.contains(&task.name.0))
        {
            task.join = join;
        }
        if is_core
            && let Some(isolated) = defaults.isolated
            && !explicit.isolated
        {
            task.isolation = isolation(isolated);
        }
        if is_core
            && let Some(timeout) = defaults.timeout
            && !explicit.timeout
        {
            task.timeout = Some(timeout);
        }
        if let TaskKind::Agent { sandbox, .. } = &mut task.task {
            if let Some(repair) = defaults.repair
                && !explicit.repair
            {
                task.repair = repair;
            }
            if let Some(default_sandbox) = &defaults.sandbox
                && !explicit.sandbox
            {
                *sandbox = Some(default_sandbox.clone());
            }
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::compile_source;

    #[test]
    fn inferred_playbooks_preserve_explicit_graphs_and_block_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for (body, tasks, result) in [
            (
                "a = task.Command(\"a\", run = \"true\")\nb = task.Command(\"b\", run = \"true\", depends_on = [a])",
                "a, b",
                "b",
            ),
            (
                "a = task.Command(\"a\", run = \"true\")\ncleanup = task.Command(\"cleanup\", run = \"true\")\nb = task.Block(\"b\", tasks = [a], result = a, ensure = [cleanup])",
                "b",
                "b",
            ),
            (
                "a = task.Command(\"a\", run = \"true\", emits = {\"ready\": \"boolean\"})\nb = task.Command(\"b\", run = \"true\", when = a.ready)\nc = task.Command(\"c\", run = \"true\", depends_on = [b], join = \"settled\")",
                "a, b, c",
                "c",
            ),
        ] {
            let inferred = format!("{body}\nworkflow.Playbook(result = {result})\n");
            let explicit =
                format!("{body}\nworkflow.Playbook(tasks = [{tasks}], result = {result})\n");
            assert_eq!(
                compile_source(&inferred, &file, dir.path())
                    .unwrap()
                    .canonical_json,
                compile_source(&explicit, &file, dir.path())
                    .unwrap()
                    .canonical_json
            );
        }
    }

    #[test]
    fn inferred_playbooks_refuse_omitted_work_and_ambiguous_roots() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for (source, message) in [
            ("workflow.Playbook()", "requires a result"),
            (
                "a = task.Command(\"a\", run = \"true\")\nb = task.Command(\"b\", run = \"true\")\nworkflow.Playbook(result = b)",
                "constructed",
            ),
            (
                "a = task.Command(\"a\", run = \"true\", depends_on = [task.Others()])\nworkflow.Playbook(result = a)",
                "explicit tasks list",
            ),
        ] {
            let error = compile_source(source, &file, dir.path()).unwrap_err();
            assert!(error.message().contains(message), "{}", error.message());
        }
    }
}
