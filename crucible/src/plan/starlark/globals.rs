//! The DSL global surface handed to the evaluator.
//!
//! Every constructor takes `*args, **kwargs` and marshals into the shared argument tables, so the
//! argument diagnostics stay the compiler's own rather than starlark's parameter-signature ones.

use allocative::Allocative;
use std::collections::BTreeMap;
use std::fmt::{self, Display};

use starlark::collections::SmallMap;
use starlark::environment::GlobalsBuilder;
use starlark::eval::{Arguments, Evaluator};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::dict::DictRef;
use starlark::values::float::StarlarkFloat;
use starlark::values::list::{AllocList, ListRef};
use starlark::values::tuple::{TupleRef, UnpackTuple};
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};
use starlark_syntax::codemap::FileSpan;

use crate::plan::diag;
use crate::plan::ir::TaskName;
use crate::plan::starlark::call::{BudgetValue, EnumValue, ItemValue, ParamRefValue, TargetValue};
use crate::plan::starlark::ctor::{assemble, constructor, validated};
use crate::plan::starlark::error::{CompileError, MAX_NESTING_DEPTH};
use crate::plan::starlark::state::{self as dsl, StateMissing};
use crate::plan::starlark::values::{
    AnswerRefValue, BoundValue, BrokenTask, CONVERTED, CallFileValue, CompoundValue, DeciderValue,
    DestinationValue, EachValue, ExternalText, LoopValue, MethodContext, MethodSubject,
    OptionalValue, OthersValue, OutputRefValue, PoisonValue, QuestionValue, SchemaValue,
    SendBackValue, SessionValue, TaskDefaultsValue, TaskValue, WhenValue, WorkflowValue,
};
use crate::plan::starlark::{namespaces, targets};
use crate::plan::workflow::{WorkflowCfg, WorkflowType};

/// Constructors that historically took one positional argument. Everything else is named-only.
const POSITIONAL: &[&str] = &[
    "prompt_file",
    "schema_file",
    "param",
    "optional",
    "workflow",
    "default_autoresearch",
];

/// Constructors whose one positional argument binds to a named one.
const LEADING: &[(&str, &str)] = &[
    ("param.Enum", "choices"),
    ("each", "list"),
    ("repeat", "times"),
    ("loop", "again"),
    ("block", "name"),
    ("send_back", "tasks"),
    ("at_least", "bound"),
    ("at_most", "bound"),
    ("output", "task"),
    ("agent", "name"),
    ("skill", "name"),
    ("command", "name"),
    ("evaluate", "name"),
    ("report", "name"),
    ("session", "name"),
    ("route", "name"),
    ("call", "name"),
    ("watch", "name"),
    ("propose", "name"),
    ("apply", "name"),
    ("measure", "name"),
    ("grade", "name"),
    ("decide", "name"),
    ("top_k", "name"),
];

/// The constructors every lane has.
#[starlark_module]
pub(crate) fn common(builder: &mut GlobalsBuilder) {
    fn each<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("each", args, kwargs, eval)
    }

    fn repeat<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("repeat", args, kwargs, eval)
    }

    fn others<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("others", args, kwargs, eval)
    }

    fn task_defaults<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("task_defaults", args, kwargs, eval)
    }

    fn send_back<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("send_back", args, kwargs, eval)
    }

    fn at_least<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("at_least", args, kwargs, eval)
    }

    fn at_most<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("at_most", args, kwargs, eval)
    }

    fn agent<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("agent", args, kwargs, eval)
    }

    fn command<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("command", args, kwargs, eval)
    }

    fn evaluate<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("evaluate", args, kwargs, eval)
    }

    fn param<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("param", args, kwargs, eval)
    }

    fn prompt_file<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("prompt_file", args, kwargs, eval)
    }

    fn schema_file<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("schema_file", args, kwargs, eval)
    }

    fn report<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("report", args, kwargs, eval)
    }

    fn skill<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("skill", args, kwargs, eval)
    }

    fn session<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("session", args, kwargs, eval)
    }

    fn workflow<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("workflow", args, kwargs, eval)
    }
}

/// Typed decisions, for the playbook and custom lanes.
#[starlark_module]
pub(crate) fn routed(builder: &mut GlobalsBuilder) {
    fn model<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("model", args, kwargs, eval)
    }

    fn human<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("human", args, kwargs, eval)
    }

    fn output<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("output", args, kwargs, eval)
    }

    fn choice<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("choice", args, kwargs, eval)
    }

    fn noul<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("noul", args, kwargs, eval)
    }

    fn optional<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("optional", args, kwargs, eval)
    }

    fn pick<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("pick", args, kwargs, eval)
    }

    fn budget<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("budget", args, kwargs, eval)
    }

    fn call<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("call", args, kwargs, eval)
    }

    fn watch<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("watch", args, kwargs, eval)
    }

    fn item<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("item", args, kwargs, eval)
    }

    fn route<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("route", args, kwargs, eval)
    }

    fn score<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("score", args, kwargs, eval)
    }
}

pub(crate) fn calls(builder: &mut GlobalsBuilder) {
    target_constructors(builder);
    for alias in namespaces::CALL_HELPERS {
        builder.set(alias.member, Constructor(alias));
    }
    for (name, _) in targets::ENUMS {
        builder.set(name, EnumValue(name));
    }
}

#[starlark_module]
fn target_constructors(builder: &mut GlobalsBuilder) {
    fn playbook<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("playbook", args, kwargs, eval)
    }

    fn github_workflow<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("github_workflow", args, kwargs, eval)
    }

    fn gitlab_pipeline<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("gitlab_pipeline", args, kwargs, eval)
    }

    fn tekton<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("tekton", args, kwargs, eval)
    }

    fn artifact_outputs<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("artifact_outputs", args, kwargs, eval)
    }

    fn job_outputs<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("job_outputs", args, kwargs, eval)
    }

    fn pipeline_run<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        target("pipeline_run", args, kwargs, eval)
    }
}

fn target<'v>(
    ctor: &'static str,
    args: UnpackTuple<Value<'v>>,
    kwargs: SmallMap<String, Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let (state, at) = compile_site(eval)?;
    let built = target_value(ctor, args, kwargs)
        .and_then(|value| {
            credential_declared(state, ctor, &value)?;
            Ok(value)
        })
        .map_err(|error| located(&at, error));
    match built {
        Ok(value) => Ok(alloc(eval.heap(), value, state.context_mut().lane)),
        Err(error) => Err(state.throw(error)),
    }
}

fn credential_declared(
    state: &dsl::CompileState,
    ctor: &'static str,
    value: &dsl::Value,
) -> dsl::Result<()> {
    let (argument, wanted) = match ctor {
        "gitlab_pipeline" => ("token", "gitlab_token"),
        "tekton" => ("kubeconfig", "tekton_kubeconfig"),
        _ => return Ok(()),
    };
    let dsl::Value::Target(built) = value else {
        return Ok(());
    };
    match built.json.get(argument) {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::String(name)) => state
            .context_mut()
            .call_credential(ctor, argument, name, wanted),
        Some(_) => Err(CompileError::CallTargetInvalid {
            detail: format!("{ctor}(): {argument} takes the name of a [[secret]]"),
        }),
    }
}

fn target_value<'v>(
    ctor: &'static str,
    args: UnpackTuple<Value<'v>>,
    kwargs: SmallMap<String, Value<'v>>,
) -> dsl::Result<dsl::Value> {
    let mut named = BTreeMap::new();
    match (targets::leading(ctor), args.items.as_slice()) {
        (_, []) => {}
        (Some(slot), [value]) => {
            named.insert(slot.to_owned(), convert(*value)?);
        }
        _ => {
            return Err(CompileError::PositionalArgument {
                function: ctor.to_owned(),
            });
        }
    }
    for (name, value) in kwargs {
        named.insert(name, convert(value)?);
    }
    crate::plan::starlark::call::construct(ctor, named)
}

/// The scored loop's own constructors. A playbook never sees these, so a playbook author
/// cannot name one and cannot be offered one by a did-you-mean.
#[starlark_module]
pub(crate) fn scored(builder: &mut GlobalsBuilder) {
    fn apply<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("apply", args, kwargs, eval)
    }

    fn decide<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("decide", args, kwargs, eval)
    }

    fn default_autoresearch<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("default_autoresearch", args, kwargs, eval)
    }

    fn grade<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("grade", args, kwargs, eval)
    }

    fn measure<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("measure", args, kwargs, eval)
    }

    fn propose<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("propose", args, kwargs, eval)
    }

    fn top_k<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("top_k", args, kwargs, eval)
    }
}

#[starlark_module]
pub(crate) fn playbook(builder: &mut GlobalsBuilder) {
    fn block<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("block", args, kwargs, eval)
    }

    fn r#loop<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        dispatch("loop", args, kwargs, eval)
    }
}

pub(crate) fn dispatch<'v>(
    function: &'static str,
    args: UnpackTuple<Value<'v>>,
    kwargs: SmallMap<String, Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let (state, at) = compile_site(eval)?;
    let heap = eval.heap();
    let broken = TASKS
        .contains(&function)
        .then(|| {
            kwargs
                .get("name")
                .or_else(|| args.items.first())
                .and_then(|value| value.unpack_str())
        })
        .flatten()
        .and_then(|name| TaskName::declared(name).ok());
    let written: Vec<TaskName> = kwargs
        .get("depends_on")
        .and_then(|listed| ListRef::from_value(*listed))
        .map(|listed| listed.iter().filter_map(task_named).collect())
        .unwrap_or_default();
    let failed = |heap: Heap<'v>| match broken.clone() {
        Some(name) => {
            state.sketch_broken(&name, written.clone());
            heap.alloc(BrokenTask(name))
        }
        None => heap.alloc(PoisonValue),
    };
    let follows_an_error = args
        .items
        .iter()
        .chain(kwargs.values())
        .any(|value| tainted(*value, 0))
        || (ENDS.contains(&function) && state.has_errors());
    if follows_an_error {
        return Ok(failed(heap));
    }
    match call(function, args, kwargs, state, &at) {
        Ok(value) => Ok(alloc(heap, value, state.context_mut().lane)),
        Err(error) => {
            if let Some(name) = &broken {
                state.mark_broken(name, error.message());
            }
            state.record(error);
            Ok(failed(heap))
        }
    }
}

fn invoke_method<'v>(
    subject: &MethodSubject,
    methods: MethodContext,
    args: &Arguments<'v, '_>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let (state, at) = compile_site(eval)?;
    let has_positional = args.positions(eval.heap())?.next().is_some();
    let named: SmallMap<String, Value<'v>> = args
        .names_map()?
        .into_iter()
        .map(|(name, value)| (name.as_str().to_owned(), value))
        .collect();
    let (function, allowed): (&str, &[&str]) = match subject {
        MethodSubject::Each { .. } => ("each", &["max"]),
        MethodSubject::Optional(_) => ("optional", &[]),
        MethodSubject::OutputCall {
            reference,
            declared,
        } => {
            let error = if methods.lane != WorkflowType::Autoresearch
                && reference.field.0 == "optional"
                && matches!(
                    declared.field("optional"),
                    crate::plan::ir::Declared::Typed(_) | crate::plan::ir::Declared::Untyped
                ) {
                let edition = state.context_mut().edition_at(&at);
                let edition = edition.map_err(|error| state.throw(error))?;
                CompileError::OptionalFieldCollision {
                    helper: if edition == crate::manifest::edition::Edition::Three {
                        "task.Optional"
                    } else {
                        "optional"
                    },
                    task: reference.task.0.clone(),
                }
            } else {
                CompileError::OutputNotCallable {
                    reference: reference.to_string(),
                }
            };
            state.record(located(&at, error));
            return Ok(eval.heap().alloc(PoisonValue));
        }
    };
    let error = if has_positional {
        Some(CompileError::MethodPositional {
            method: function.to_owned(),
        })
    } else {
        named
            .keys()
            .filter(|name| !allowed.contains(&name.as_str()))
            .min()
            .map(|name| CompileError::UnknownArgument {
                function: function.to_owned(),
                argument: name.clone(),
                suggestion: diag::suggest(name, allowed.iter().copied()).map(str::to_owned),
            })
    };
    if let Some(error) = error {
        state.record(located(&at, error));
        return Ok(eval.heap().alloc(PoisonValue));
    }
    let (function, receiver) = match subject {
        MethodSubject::Each {
            reference,
            declared,
        } => (
            "each",
            eval.heap().alloc(OutputRefValue {
                reference: reference.clone(),
                declared: declared.clone(),
                methods,
            }),
        ),
        MethodSubject::Optional(name) => ("optional", eval.heap().alloc(name.0.as_str())),
        MethodSubject::OutputCall { .. } => return Ok(eval.heap().alloc(PoisonValue)),
    };
    dispatch(
        function,
        UnpackTuple {
            items: vec![receiver],
        },
        named,
        eval,
    )
}

fn task_named(entry: Value<'_>) -> Option<TaskName> {
    if let Some(task) = TaskValue::from_value(entry) {
        return Some(task.0.name.clone());
    }
    if let Some(broken) = BrokenTask::from_value(entry) {
        return Some(broken.0.clone());
    }
    OptionalValue::from_value(entry).map(|optional| optional.0.clone())
}

const TASKS: &[&str] = &[
    "agent", "skill", "command", "evaluate", "route", "report", "call", "watch", "top_k", "block",
    "propose", "apply", "measure", "grade", "decide",
];

const ENDS: &[&str] = &["workflow", "default_autoresearch"];

fn tainted(value: Value<'_>, depth: usize) -> bool {
    if depth > MAX_NESTING_DEPTH {
        return false;
    }
    if PoisonValue::from_value(value).is_some() {
        return true;
    }
    let inside = |value: Value<'_>| tainted(value, depth + 1);
    if let Some(list) = ListRef::from_value(value) {
        return list.iter().any(inside);
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return tuple.iter().any(inside);
    }
    if let Some(dict) = DictRef::from_value(value) {
        return dict.iter().any(|(key, value)| inside(key) || inside(value));
    }
    false
}

/// The compile state on the evaluator, and the call being evaluated.
fn compile_site<'a>(
    eval: &'a Evaluator<'_, '_, '_>,
) -> starlark::Result<(&'a dsl::CompileState, FileSpan)> {
    let Some(state) = eval
        .extra
        .and_then(|extra| extra.downcast_ref::<dsl::CompileState>())
    else {
        return Err(starlark::Error::new_native(anyhow::Error::new(
            StateMissing,
        )));
    };
    let at = eval
        .call_stack_top_location()
        .unwrap_or_else(|| state.site());
    Ok((state, at))
}

/// Attach the call site to an error that does not already carry a location.
fn located(at: &FileSpan, error: CompileError) -> CompileError {
    match error {
        located @ CompileError::At { .. } => located,
        error => CompileError::At {
            at: at.clone(),
            inner: Box::new(error),
        },
    }
}

fn call<'v>(
    function: &'static str,
    args: UnpackTuple<Value<'v>>,
    kwargs: SmallMap<String, Value<'v>>,
    state: &dsl::CompileState,
    at: &FileSpan,
) -> dsl::Result<dsl::Value> {
    let edition = state
        .context_mut()
        .edition_at(at)
        .map_err(|error| located(at, error))?;
    if edition == crate::manifest::edition::Edition::Three {
        for name in kwargs.keys() {
            if let Some((_, replacement)) = dsl::replacement(function, name) {
                return Err(located(
                    at,
                    CompileError::EditionArgument {
                        function: function.to_owned(),
                        argument: name.to_owned(),
                        replacement: namespaces::modern_replacement(replacement),
                    },
                ));
            }
        }
        if let Some(name) = kwargs
            .keys()
            .find(|name| !dsl::known_kwargs(function).contains(&name.as_str()))
        {
            return Err(located(
                at,
                CompileError::UnknownArgument {
                    function: function.to_owned(),
                    argument: name.to_owned(),
                    suggestion: diag::suggest(
                        name,
                        dsl::known_kwargs(function)
                            .iter()
                            .copied()
                            .filter(|argument| dsl::replacement(function, argument).is_none()),
                    )
                    .map(str::to_owned),
                },
            ));
        }
        if function == "report"
            && kwargs
                .get("destination")
                .is_some_and(|value| DictRef::from_value(*value).is_some())
        {
            return Err(located(
                at,
                CompileError::EditionArgument {
                    function: function.to_owned(),
                    argument: "destination".to_owned(),
                    replacement: "destination = report.Slack()".to_owned(),
                },
            ));
        }
    }
    if POSITIONAL.contains(&function) && kwargs.is_empty() {
        let one_positional = || {
            located(
                at,
                CompileError::NotOnePositional {
                    function: function.to_owned(),
                },
            )
        };
        let [argument] = args.items.as_slice() else {
            return Err(one_positional());
        };
        let argument = convert(*argument).map_err(|error| located(at, error))?;
        let value = match (function, argument) {
            ("prompt_file", dsl::Value::String(path)) => state
                .context_mut()
                .prompt_file(&path, at)
                .map(dsl::Value::String),
            ("schema_file", dsl::Value::String(path)) => state
                .context_mut()
                .schema_file(&path, at)
                .map(dsl::Value::Schema),
            ("param", dsl::Value::String(name)) => state.context_mut().param(&name),
            ("optional", dsl::Value::Task(task)) => Ok(dsl::Value::Optional(task.name)),
            ("optional", dsl::Value::String(name)) => Ok(dsl::Value::Optional(TaskName(name))),
            ("workflow", dsl::Value::List(tasks)) => dsl::task_list("workflow", tasks)
                .and_then(|tasks| assemble(tasks, Default::default(), state))
                .and_then(|tasks| {
                    let workflow = WorkflowCfg {
                        workflow_type: WorkflowType::Autoresearch,
                        result: None,
                        tasks,
                        file: None,
                        resolved_from: None,
                        edition: Default::default(),
                        params: BTreeMap::new(),
                        env: crate::host_env::DeclaredEnv::default(),
                        servers: Vec::new(),
                        history_record: None,
                    };
                    validated(workflow, state)
                }),
            ("default_autoresearch", dsl::Value::List(tasks)) => {
                dsl::task_list("default_autoresearch", tasks)
                    .and_then(dsl::default_autoresearch)
                    .map(dsl::Value::Workflow)
            }
            _ => Err(CompileError::WrongPositionalType {
                function: function.to_owned(),
            }),
        };
        return value.map_err(|error| located(at, error));
    }
    let leading = LEADING
        .iter()
        .find(|(name, _)| *name == function)
        .map(|(_, argument)| *argument);
    let leading = match (leading, args.items.as_slice()) {
        (_, []) => None,
        (Some(argument), [value]) if !kwargs.contains_key(argument) => Some((argument, *value)),
        _ => {
            return Err(located(
                at,
                CompileError::PositionalArgument {
                    function: function.to_owned(),
                },
            ));
        }
    };
    let named = kwargs
        .into_iter()
        .map(|(name, value)| {
            let value = if SOURCE_ORDERED.contains(&(function, name.as_str())) {
                convert_ordered(value)?
            } else {
                convert(value)?
            };
            Ok((name, value))
        })
        .chain(leading.map(|(argument, value)| Ok((argument.to_owned(), convert(value)?))))
        .collect::<dsl::Result<BTreeMap<String, dsl::Value>>>()
        .map_err(|error| located(at, error))?;
    constructor(function, named, state, at).map_err(|error| located(at, error))
}

/// A starlark argument as the constructor tables see it. Anything outside the DSL's own value
/// space becomes [`dsl::Value::Opaque`], which every `take_*` helper reports as a wrong type.
fn convert(value: Value<'_>) -> dsl::Result<dsl::Value> {
    convert_at(value, 0)
}

/// Arguments whose dict keeps the order the source wrote it in.
const SOURCE_ORDERED: &[(&str, &str)] = &[("score", "levels")];

fn convert_ordered(value: Value<'_>) -> dsl::Result<dsl::Value> {
    let Some(dict) = DictRef::from_value(value) else {
        return convert(value);
    };
    dict.iter()
        .map(|(key, value)| match key.unpack_str() {
            Some(key) => Ok((plain(key)?, convert_at(value, 1)?)),
            None => Err(CompileError::DictKeyNotString),
        })
        .collect::<dsl::Result<Vec<_>>>()
        .map(dsl::Value::Ordered)
}

/// Marshal one argument, refusing a value nested deeper than a source is allowed to nest.
///
/// A loop can build a value far deeper than any literal: `for i in range(3000): x = [x]` is four
/// shallow lines. Both this and [`alloc`] recurse once per level, so an unbounded value
/// overflows the native stack and aborts the process while every declared budget is still
/// satisfied. A value deeper than [`dsl::MAX_NESTING_DEPTH`] has no legitimate origin, since a
/// source may not nest that far either.
fn convert_at(value: Value<'_>, depth: usize) -> dsl::Result<dsl::Value> {
    if depth > MAX_NESTING_DEPTH {
        return Err(CompileError::ValueTooDeep { depth });
    }
    if value.is_none() {
        return Ok(dsl::Value::None);
    }
    if let Some(boolean) = value.unpack_bool() {
        return Ok(dsl::Value::Bool(boolean));
    }
    if let Some(integer) = value.unpack_i32() {
        return Ok(dsl::Value::Int(integer));
    }
    if value.get_type() == "int" {
        return Err(CompileError::IntegerTooWide);
    }
    if let Some(float) = value.downcast_ref::<StarlarkFloat>() {
        return Ok(dsl::Value::Float(float.0));
    }
    if let Some(text) = value.unpack_str() {
        return plain(text).map(dsl::Value::String);
    }
    if let Some(list) = ListRef::from_value(value) {
        return list
            .iter()
            .map(|item| convert_at(item, depth + 1))
            .collect::<dsl::Result<Vec<_>>>()
            .map(dsl::Value::List);
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return tuple
            .iter()
            .map(|item| convert_at(item, depth + 1))
            .collect::<dsl::Result<Vec<_>>>()
            .map(dsl::Value::List);
    }
    if let Some(dict) = DictRef::from_value(value) {
        // Ordered by key, so two compiles of one source render a prompt identically and the
        // frozen artifact's hash does not move for a reason nobody wrote.
        return dict
            .iter()
            .map(|(key, value)| match key.unpack_str() {
                Some(key) => Ok((plain(key)?, convert_at(value, depth + 1)?)),
                None => Err(CompileError::DictKeyNotString),
            })
            .collect::<dsl::Result<BTreeMap<String, dsl::Value>>>()
            .map(dsl::Value::Map);
    }
    if let Some(external) = ExternalText::from_value(value) {
        for segment in external.0.iter().filter(|segment| !segment.external) {
            plain(&segment.text)?;
        }
        return Ok(dsl::Value::External(external.0.clone()));
    }
    if let Some(task) = TaskValue::from_value(value) {
        return Ok(dsl::Value::Task(Box::new(task.0.clone())));
    }
    if let Some(broken) = BrokenTask::from_value(value) {
        return Ok(dsl::Value::Task(Box::new(dsl::placeholder(&broken.0))));
    }
    if let Some(output) = OutputRefValue::from_value(value) {
        return output.resolve().map(dsl::Value::Output);
    }
    if let Some(session) = SessionValue::from_value(value) {
        return Ok(dsl::Value::Session(session.0.clone()));
    }
    if let Some(question) = QuestionValue::from_value(value) {
        return Ok(dsl::Value::Question(question.0.clone()));
    }
    if let Some(answer) = AnswerRefValue::from_value(value) {
        return Ok(dsl::Value::Answer(answer.0.clone()));
    }
    if let Some(workflow) = WorkflowValue::from_value(value) {
        return Ok(dsl::Value::Workflow(workflow.0.clone()));
    }
    if let Some(schema) = SchemaValue::from_value(value) {
        return Ok(dsl::Value::Schema(schema.0.clone()));
    }
    if let Some(optional) = OptionalValue::from_value(value) {
        return Ok(dsl::Value::Optional(optional.0.clone()));
    }
    if let Some(compound) = CompoundValue::from_value(value) {
        return Ok(dsl::Value::Compound(compound.0.clone()));
    }
    if let Some(when) = WhenValue::from_value(value) {
        return Ok(dsl::Value::When(when.0.clone()));
    }
    if let Some(each) = EachValue::from_value(value) {
        return Ok(dsl::Value::Each(each.0.clone()));
    }
    if let Some(looping) = LoopValue::from_value(value) {
        return Ok(dsl::Value::Loop(looping.0.clone()));
    }
    if let Some(send_back) = SendBackValue::from_value(value) {
        return Ok(dsl::Value::SendBack(send_back.0.clone()));
    }
    if let Some(bound) = BoundValue::from_value(value) {
        return Ok(dsl::Value::Bound(bound.0));
    }
    if let Some(decider) = DeciderValue::from_value(value) {
        return Ok(dsl::Value::Decider(decider.0.clone()));
    }
    if OthersValue::from_value(value).is_some() {
        return Ok(dsl::Value::Others);
    }
    if let Some(defaults) = TaskDefaultsValue::from_value(value) {
        return Ok(dsl::Value::Defaults(defaults.0.clone()));
    }
    if let Some(param) = ParamRefValue::from_value(value) {
        return Ok(dsl::Value::ParamRef {
            name: param.name.clone(),
            ty: param.ty,
            shown: param.shown.clone(),
        });
    }
    if let Some(file) = CallFileValue::from_value(value) {
        return Ok(dsl::Value::CallFile(file.0.clone()));
    }
    if ItemValue::from_value(value).is_some() {
        return Ok(dsl::Value::Item);
    }
    if let Some(budget) = BudgetValue::from_value(value) {
        return Ok(dsl::Value::Budget(budget.0));
    }
    if let Some(destination) = DestinationValue::from_value(value) {
        return Ok(dsl::Value::Destination(destination.0));
    }
    if let Some(target) = TargetValue::from_value(value) {
        return Ok(dsl::Value::Target(target.0.clone()));
    }
    Ok(dsl::Value::Opaque)
}

/// A string the source built, refused if it holds external text that a conversion turned
/// into [`CONVERTED`] placeholders.
fn plain(text: &str) -> dsl::Result<String> {
    if text.contains(CONVERTED) {
        return Err(CompileError::ExternalConverted);
    }
    Ok(text.to_owned())
}

fn alloc<'v>(heap: Heap<'v>, value: dsl::Value, lane: WorkflowType) -> Value<'v> {
    alloc_at(
        heap,
        value,
        0,
        MethodContext {
            lane,
            invoke: invoke_method,
        },
    )
}

/// The mirror of [`convert_at`]. A value that reached the tables is already bounded, so a level
/// past the bound means the tables themselves built one and the list is truncated rather than
/// the process aborted.
fn alloc_at<'v>(
    heap: Heap<'v>,
    value: dsl::Value,
    depth: usize,
    methods: MethodContext,
) -> Value<'v> {
    if depth > MAX_NESTING_DEPTH {
        return Value::new_none();
    }
    match value {
        dsl::Value::None | dsl::Value::Opaque => Value::new_none(),
        dsl::Value::Bool(boolean) => Value::new_bool(boolean),
        dsl::Value::Int(integer) => heap.alloc(integer),
        dsl::Value::Float(float) => heap.alloc(float),
        dsl::Value::String(text) => heap.alloc(text),
        dsl::Value::List(items) => {
            let items: Vec<Value<'v>> = items
                .into_iter()
                .map(|item| alloc_at(heap, item, depth + 1, methods))
                .collect();
            heap.alloc(AllocList(items))
        }
        dsl::Value::External(segments) => heap.alloc(ExternalText(segments)),
        // A dictionary never travels back out: the constructors consume it.
        dsl::Value::Map(_) | dsl::Value::Ordered(_) => Value::new_none(),
        dsl::Value::Task(task) => heap.alloc(TaskValue(*task, methods)),
        dsl::Value::Output(output) => heap.alloc(OutputRefValue {
            methods,
            declared: match output.ty {
                None => crate::plan::ir::Emits::Fields(vec![output.reference.field.clone()]),
                Some(ty) => crate::plan::ir::Emits::Typed(BTreeMap::from([(
                    output.reference.field.clone(),
                    ty,
                )])),
            },
            reference: output.reference,
        }),
        dsl::Value::Session(session) => heap.alloc(SessionValue(session)),
        dsl::Value::Question(question) => heap.alloc(QuestionValue(question)),
        dsl::Value::Answer(answer) => heap.alloc(AnswerRefValue(answer, methods)),
        dsl::Value::Workflow(workflow) => heap.alloc(WorkflowValue(workflow)),
        dsl::Value::Schema(schema) => heap.alloc(SchemaValue(schema)),
        dsl::Value::Optional(name) => heap.alloc(OptionalValue(name)),
        dsl::Value::Compound(compound) => heap.alloc(CompoundValue(compound)),
        dsl::Value::When(when) => heap.alloc(WhenValue(when)),
        dsl::Value::Each(each) => heap.alloc(EachValue(each)),
        dsl::Value::Loop(looping) => heap.alloc(LoopValue(looping)),
        dsl::Value::SendBack(revise) => heap.alloc(SendBackValue(revise)),
        dsl::Value::Bound(bound) => heap.alloc(BoundValue(bound)),
        dsl::Value::Decider(decider) => heap.alloc(DeciderValue(decider)),
        dsl::Value::Others => heap.alloc(OthersValue),
        dsl::Value::Defaults(defaults) => heap.alloc(TaskDefaultsValue(defaults)),
        dsl::Value::ParamRef { name, ty, shown } => heap.alloc(ParamRefValue { name, ty, shown }),
        dsl::Value::CallFile(file) => heap.alloc(CallFileValue(file)),
        dsl::Value::Item => heap.alloc(ItemValue),
        dsl::Value::Budget(budget) => heap.alloc(BudgetValue(budget)),
        dsl::Value::Destination(destination) => heap.alloc(DestinationValue(destination)),
        dsl::Value::Target(built) => heap.alloc(TargetValue(built)),
        dsl::Value::Poison => heap.alloc(PoisonValue),
    }
}

pub(crate) fn register_namespaces(
    builder: &mut GlobalsBuilder,
    lane: WorkflowType,
    edition: crate::manifest::edition::Edition,
) {
    for namespace in ["task", "pack", "scored", "bound", "condition"] {
        if !namespaces::ALIASES
            .iter()
            .any(|alias| alias.namespace == namespace && alias.lane.includes(lane))
        {
            continue;
        }
        builder.namespace(namespace, |builder| {
            for alias in namespaces::ALIASES
                .iter()
                .filter(|alias| alias.namespace == namespace && alias.lane.includes(lane))
            {
                builder.set(alias.member, Constructor(alias));
            }
        });
    }
    builder.set("param", NamespaceValue(NamespaceKind::Param, edition));
    builder.set("workflow", NamespaceValue(NamespaceKind::Workflow, edition));
    builder.set("report", NamespaceValue(NamespaceKind::Report, edition));
    if lane != WorkflowType::Autoresearch {
        builder.set("route", NamespaceValue(NamespaceKind::Route, edition));
    }
}

#[derive(Clone, Copy, Debug)]
enum NamespaceKind {
    Param,
    Report,
    Route,
    Workflow,
}

impl NamespaceKind {
    fn name(self) -> &'static str {
        match self {
            Self::Param => "param",
            Self::Report => "report",
            Self::Route => "route",
            Self::Workflow => "workflow",
        }
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
struct NamespaceValue(
    #[allocative(skip)] NamespaceKind,
    #[allocative(skip)] crate::manifest::edition::Edition,
);

starlark_simple_value!(NamespaceValue);

impl Display for NamespaceValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.name())
    }
}

#[starlark_value(type = "function")]
impl<'v> StarlarkValue<'v> for NamespaceValue {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        namespaces::ALIASES
            .iter()
            .find(|alias| alias.namespace == self.0.name() && alias.member == attribute)
            .map(|alias| heap.alloc(Constructor(alias)))
    }

    fn dir_attr(&self) -> Vec<String> {
        namespaces::ALIASES
            .iter()
            .filter(|alias| alias.namespace == self.0.name())
            .map(|alias| alias.member.to_owned())
            .collect()
    }

    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        if self.1 == crate::manifest::edition::Edition::Three {
            let (state, at) = compile_site(eval)?;
            let lane = state.context_mut().lane;
            return Err(state.throw(located(
                &at,
                CompileError::EditionSyntax {
                    syntax: format!("{}(...)", self.0.name()),
                    replacement: namespaces::modern_name(self.0.name(), lane)
                        .unwrap_or(self.0.name())
                        .to_owned(),
                },
            )));
        }
        let positional = UnpackTuple {
            items: args.positions(eval.heap())?.collect(),
        };
        let named = args
            .names_map()?
            .into_iter()
            .map(|(name, value)| (name.as_str().to_owned(), value))
            .collect();
        dispatch(self.0.name(), positional, named, eval)
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
struct Constructor(#[allocative(skip)] &'static namespaces::Alias);

starlark_simple_value!(Constructor);

impl Display for Constructor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.target.function())
    }
}

#[starlark_value(type = "workflow_constructor")]
impl<'v> StarlarkValue<'v> for Constructor {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let mut positional = UnpackTuple {
            items: args.positions(eval.heap())?.collect(),
        };
        let mut named: SmallMap<String, Value<'v>> = args
            .names_map()?
            .into_iter()
            .map(|(name, value)| (name.as_str().to_owned(), value))
            .collect();
        if self.0.namespace == "condition" {
            let (state, at) = compile_site(eval)?;
            if let Some(argument) = named.keys().next() {
                return Err(state.throw(located(
                    &at,
                    CompileError::UnknownArgument {
                        function: self.0.name.to_owned(),
                        argument: argument.clone(),
                        suggestion: None,
                    },
                )));
            }
            if !(2..=32).contains(&positional.items.len()) {
                return Err(state.throw(located(
                    &at,
                    CompileError::CompoundShape(
                        crate::plan::ir::predicate::PredicateError::Arity {
                            count: positional.items.len(),
                        },
                    ),
                )));
            }
            named.insert(
                "conditions".to_owned(),
                eval.heap()
                    .alloc(AllocList(std::mem::take(&mut positional.items))),
            );
        }
        if let namespaces::Target::Workflow(lane) = self.0.target {
            let failure = if named.contains_key("type") {
                Some(CompileError::FixedWorkflowType {
                    constructor: self.0.name,
                    lane: namespaces::workflow_name(lane),
                })
            } else if !positional.items.is_empty()
                && (positional.items.len() != 1 || named.contains_key("tasks"))
            {
                Some(CompileError::WorkflowTasks {
                    constructor: self.0.name,
                })
            } else {
                let known = dsl::known_kwargs("workflow");
                named
                    .keys()
                    .filter(|name| !known.contains(&name.as_str()))
                    .min()
                    .map(|unknown| CompileError::UnknownArgument {
                        function: self.0.name.to_owned(),
                        argument: unknown.clone(),
                        suggestion: diag::suggest(
                            unknown,
                            known.iter().copied().filter(|name| *name != "type"),
                        )
                        .map(str::to_owned),
                    })
            };
            if let Some(error) = failure {
                let (state, at) = compile_site(eval)?;
                state.record(located(&at, error));
                return Ok(eval.heap().alloc(PoisonValue));
            }
            if let Some(tasks) = positional.items.pop() {
                named.insert("tasks".to_owned(), tasks);
            }
            named.insert(
                "type".to_owned(),
                eval.heap().alloc(namespaces::workflow_name(lane)),
            );
        }
        dispatch(self.0.target.function(), positional, named, eval)
    }
}
