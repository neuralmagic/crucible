//! `block()` and `loop()`, and the walks `workflow()` makes over every list of a compiled graph.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display};
use std::num::NonZeroU32;

use allocative::Allocative;
use starlark::collections::SmallMap;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::values::tuple::UnpackTuple;
use starlark::values::{NoSerialize, ProvidesStaticType, StarlarkValue, starlark_value};
use starlark::{starlark_module, starlark_simple_value};
use starlark_syntax::codemap::FileSpan;

use crate::duration::TaskTimeout;
use crate::plan::ir::block::{Block, Loop, every_task};
use crate::plan::ir::{Emits, Join, NEEDS_ANY, Stage, Task, TaskKind};
use crate::plan::starlark::authored::authored_join;
use crate::plan::starlark::error::{CompileError, MAX_TASKS, Site};
use crate::plan::starlark::fanout::{check_fanout, take_fanout, take_keyed};
use crate::plan::starlark::values::{Selection, Subject, WhenSpec, resolve_output};
use crate::plan::starlark::when::{field_predicate, take_when};
use crate::plan::starlark::{
    CompileState, Result, Value, globals, imply_dependencies, isolation, take_bool_default,
    take_declared_name, take_dependencies, take_optional_task_name, take_string_default,
    take_value, task_list, wrong_type,
};

pub(crate) const PLAYBOOK_FUNCTIONS: &[&str] = &["block", "loop"];

#[starlark_module]
pub(crate) fn playbook(builder: &mut GlobalsBuilder) {
    fn block<'v>(
        #[starlark(args)] args: UnpackTuple<starlark::values::Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, starlark::values::Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<starlark::values::Value<'v>> {
        globals::dispatch("block", args, kwargs, eval)
    }

    fn r#loop<'v>(
        #[starlark(args)] args: UnpackTuple<starlark::values::Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, starlark::values::Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<starlark::values::Value<'v>> {
        globals::dispatch("loop", args, kwargs, eval)
    }
}

/// `loop(again = task.field, rounds = N, duration = "8h")`.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct LoopValue(#[allocative(skip)] pub(crate) Loop);

starlark_simple_value!(LoopValue);

impl Display for LoopValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "loop(again = {})", self.0.again)
    }
}

#[starlark_value(type = "loop")]
impl<'v> StarlarkValue<'v> for LoopValue {}

pub(crate) fn block_task(
    named: &mut BTreeMap<String, Value>,
    state: &CompileState,
) -> Result<Task> {
    if let Some(legacy) = ["answers", "otherwise"]
        .into_iter()
        .find(|legacy| named.contains_key(*legacy))
    {
        return Err(CompileError::UnknownArgument {
            function: "block".to_owned(),
            argument: legacy.to_owned(),
            suggestion: None,
        });
    }
    let name = take_declared_name(named, "name")?;
    let body = match take_value(named, "tasks")? {
        Value::List(items) => task_list("block", items)?,
        _ => return Err(CompileError::BlockListNotTasks { argument: "tasks" }),
    };
    let catch = take_handlers(named, "catch")?;
    let ensure = take_handlers(named, "ensure")?;
    let result = take_optional_task_name(named, "result")?;
    let looping = match named.remove("loop") {
        None | Some(Value::None) => None,
        Some(Value::Loop(looping)) => Some(looping),
        Some(_) => return Err(wrong_type("loop", "loop(again = ...)")),
    };
    let when = take_when(named, state, &name)?;
    let (depends_on, optional) = take_dependencies(named, state, &name)?;
    let (over, max_fanout) = take_fanout(named)?;
    let mut task = Task {
        task: TaskKind::Block(Block {
            task: body,
            catch,
            ensure,
            result,
            looping,
        }),
        depends_on,
        optional,
        session: None,
        needs: NEEDS_ANY.to_owned(),
        required: take_bool_default(named, "required", true)?,
        isolation: isolation(take_bool_default(named, "isolated", false)?),
        join: authored_join(&take_string_default(named, "join", "all")?, state)?,
        stage: Stage::Iteration,
        emits: Emits::default(),
        emits_files: Vec::new(),
        over,
        max_fanout,
        keyed: take_keyed(named)?,
        when,
        revise: None,
        timeout: None,
        history: None,
        repair: 0,
        retry: None,
        name,
    };
    imply_dependencies(&mut task, state);
    check_fanout(&task)?;
    if task.join == Join::Finished && task.depends_on.is_empty() {
        return Err(CompileError::SettledJoinWithoutDependencies {
            task: task.name.0.clone(),
        });
    }
    Ok(task)
}

fn take_handlers(named: &mut BTreeMap<String, Value>, argument: &'static str) -> Result<Vec<Task>> {
    match named.remove(argument) {
        None | Some(Value::None) => Ok(Vec::new()),
        Some(Value::List(items)) => task_list("block", items),
        Some(_) => Err(CompileError::BlockListNotTasks { argument }),
    }
}

pub(crate) fn loop_value(named: &mut BTreeMap<String, Value>) -> Result<Value> {
    let again = match take_value(named, "again")? {
        Value::Output(output) => field_predicate(output, None)?,
        Value::When(WhenSpec {
            subject:
                Subject::Field {
                    reference,
                    declared,
                },
            selection,
        }) => {
            let output = resolve_output(&reference, &declared)?;
            match selection {
                Selection::Answers(values) => field_predicate(output, Some(values))?,
                Selection::Otherwise => {
                    return Err(CompileError::OtherwiseOnFieldPredicate {
                        reference: reference.to_string(),
                    });
                }
                Selection::NotLabels => {
                    return Err(wrong_type("any_of", "True, False, or label strings"));
                }
            }
        }
        _ => return Err(CompileError::LoopAgainNotField),
    };
    let rounds = match named.remove("rounds") {
        None | Some(Value::None) => None,
        Some(Value::Int(n)) => Some(
            u32::try_from(n)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or(CompileError::LoopRoundsOutOfRange { got: n })?,
        ),
        Some(_) => return Err(wrong_type("rounds", "a positive integer")),
    };
    let duration = match named.remove("duration") {
        None | Some(Value::None) => None,
        Some(Value::String(raw)) => match raw.parse::<TaskTimeout>() {
            Ok(duration) => Some(duration),
            Err(_) => return Err(CompileError::LoopDurationInvalid { raw }),
        },
        Some(_) => return Err(wrong_type("duration", "a duration string such as \"8h\"")),
    };
    Ok(Value::Loop(Loop {
        again,
        rounds,
        duration,
    }))
}

pub(crate) fn each_task_mut(tasks: &mut [Task], visit: &mut dyn FnMut(&mut Task)) {
    for task in tasks.iter_mut() {
        visit(task);
        if let TaskKind::Block(block) = &mut task.task {
            for list in [&mut block.task, &mut block.catch, &mut block.ensure] {
                each_task_mut(list, visit);
            }
        }
    }
}

pub(crate) fn each_list_mut(
    tasks: &mut [Task],
    visit: &mut dyn FnMut(&mut [Task]) -> Result<()>,
) -> Result<()> {
    visit(tasks)?;
    for task in tasks.iter_mut() {
        if let TaskKind::Block(block) = &mut task.task {
            for list in [&mut block.task, &mut block.catch, &mut block.ensure] {
                each_list_mut(list, visit)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn task_at_mut<'a>(tasks: &'a mut [Task], path: &str) -> Option<&'a mut Task> {
    let (head, rest) = match path.split_once('/') {
        Some((head, rest)) => (head, Some(rest)),
        None => (path, None),
    };
    let task = tasks.iter_mut().find(|task| task.name.0 == head)?;
    let Some(rest) = rest else {
        return Some(task);
    };
    let TaskKind::Block(block) = &mut task.task else {
        return None;
    };
    let inner = rest.split('/').next().unwrap_or(rest);
    let list = [&mut block.task, &mut block.catch, &mut block.ensure]
        .into_iter()
        .find(|list| list.iter().any(|task| task.name.0 == inner))?;
    task_at_mut(list, rest)
}

pub(crate) fn count_tasks(tasks: &[Task]) -> Result<()> {
    let count = every_task(tasks).len();
    if count > MAX_TASKS {
        return Err(CompileError::TooManyTasks {
            function: "workflow".to_owned(),
            count,
        });
    }
    Ok(())
}

pub(crate) fn dropped(constructed: &BTreeMap<String, FileSpan>, tasks: &[Task]) -> Vec<Site> {
    let included: BTreeSet<&str> = every_task(tasks)
        .into_iter()
        .map(|(_, task)| task.name.0.as_str())
        .collect();
    constructed
        .iter()
        .filter(|(name, _)| !included.contains(name.as_str()))
        .map(|(name, at)| Site {
            name: name.clone(),
            at: at.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use crate::plan::ir::Task;
    use crate::plan::ir::block::every_task;
    use crate::plan::starlark::error::CompileError;
    use crate::plan::starlark::{
        CompiledWorkflow, EXTERNAL_OPEN, compile_source, compile_source_with,
    };

    fn compile_with(source: &str, supplied: &[(&str, &str)]) -> CompiledWorkflow {
        let pack = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(pack.path().join("prompts")).expect("prompts");
        std::fs::write(pack.path().join("prompts/inner.md"), "Inner words.\n").expect("prompt");
        let supplied: BTreeMap<String, String> = supplied
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        compile_source_with(
            source,
            &pack.path().join("workflow.star"),
            pack.path(),
            &supplied,
        )
        .unwrap_or_else(|error| panic!("{}", crate::errors::report(&error)))
    }

    fn compile(source: &str) -> CompiledWorkflow {
        compile_with(source, &[])
    }

    fn refused(source: &str) -> CompileError {
        let pack = tempfile::tempdir().expect("tempdir");
        compile_source(source, &pack.path().join("workflow.star"), pack.path())
            .err()
            .unwrap_or_else(|| panic!("compiled: {source}"))
    }

    fn task<'a>(compiled: &'a CompiledWorkflow, path: &str) -> &'a Task {
        every_task(&compiled.workflow.tasks)
            .into_iter()
            .find(|(at, _)| at == path)
            .map(|(_, task)| task)
            .unwrap_or_else(|| panic!("no task {path}"))
    }

    fn json_of(compiled: &CompiledWorkflow, path: &str) -> Value {
        serde_json::to_value(task(compiled, path)).expect("serialize")
    }

    fn names(value: &Value) -> Vec<String> {
        value
            .as_array()
            .expect("a list")
            .iter()
            .map(|task| task["name"].as_str().expect("name").to_owned())
            .collect()
    }

    fn position(source: &str, needle: &str) -> (u32, u32) {
        let at = source
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} not in source"));
        let before = &source[..at];
        let line = before.matches('\n').count() as u32 + 1;
        let column = (at - before.rfind('\n').map_or(0, |n| n + 1)) as u32 + 1;
        (line, column)
    }

    fn assert_refused_at(source: &str, needle: &str, message: &str) {
        let error = refused(source);
        let report = crate::errors::report(&error);
        assert!(report.contains(message), "{report}");
        let anchor = error
            .anchor()
            .unwrap_or_else(|| panic!("unanchored: {report}"));
        assert_eq!(
            (anchor.span.begin_line, anchor.span.begin_column),
            position(source, needle),
            "{report}"
        );
    }

    const SEARCH: &str = r#"setup = command(name = "setup", run = "./up.sh")
analyze = command(name = "analyze", run = "./analyze.sh", emits = {"configs": "list"})
trial = command(name = "trial", run = "./trial.sh", emits = {"score": "number"})
screen = block(name = "screen", depends_on = [analyze], over = each(analyze.configs),
               result = trial, tasks = [trial])
decide = command(name = "decide", run = "./decide.sh", depends_on = [screen],
                 emits = {"go": "boolean"})
teardown = command(name = "teardown", run = "./down.sh")

workflow(type = "playbook", tasks = [
    setup,
    block(name = "search", depends_on = [setup], result = decide,
          loop = loop(again = decide.go, rounds = 60),
          tasks = [analyze, screen, decide],
          ensure = [teardown]),
])
"#;

    #[test]
    fn a_block_compiles_its_lists_result_and_loop_into_the_task_it_builds() {
        let compiled = compile(SEARCH);
        let root: Vec<&str> = compiled
            .workflow
            .tasks
            .iter()
            .map(|t| t.name.0.as_str())
            .collect();
        assert_eq!(root, ["setup", "search"]);
        let search = json_of(&compiled, "search");
        assert_eq!(search["kind"], "block");
        assert_eq!(names(&search["task"]), ["analyze", "screen", "decide"]);
        assert_eq!(names(&search["ensure"]), ["teardown"]);
        assert!(search.get("catch").is_none(), "{search}");
        assert_eq!(search["result"], "decide");
        assert_eq!(
            search["loop"],
            json!({"again": {"task": "decide", "field": "go"}, "rounds": 60})
        );
        assert_eq!(search["depends_on"], json!(["setup"]));
        let screen = json_of(&compiled, "search/screen");
        assert_eq!(
            screen["over"],
            json!({"task": "analyze", "field": "configs"})
        );
        assert!(screen.get("max_fanout").is_none(), "{screen}");
        assert_eq!(names(&screen["task"]), ["trial"]);
        assert_eq!(
            json_of(&compiled, "search/decide")["depends_on"],
            json!(["screen"])
        );
    }

    #[test]
    fn a_block_value_stands_wherever_a_task_does_and_reads_as_its_result() {
        let compiled = compile(
            r#"scan = command(name = "scan", run = "true")
probe = command(name = "probe", run = "true", emits = {"advance": "boolean", "hits": "list"})
screen = block(name = "screen", depends_on = [scan], tasks = [probe], result = probe)
ship = command(name = "ship", run = "true", when = screen.advance)
fan = command(name = "fan", run = "true", over = screen.hits)
after = command(name = "after", run = "true", depends_on = [screen])
workflow(type = "playbook", tasks = [scan, screen, ship, fan, after])
"#,
        );
        let root: Vec<&str> = compiled
            .workflow
            .tasks
            .iter()
            .map(|t| t.name.0.as_str())
            .collect();
        assert_eq!(root, ["scan", "screen", "ship", "fan", "after"], "no route");
        let ship = json_of(&compiled, "ship");
        assert_eq!(ship["when"], json!({"task": "screen", "field": "advance"}));
        assert_eq!(ship["depends_on"], json!(["screen"]));
        let fan = json_of(&compiled, "fan");
        assert_eq!(fan["over"], json!({"task": "screen", "field": "hits"}));
        assert_eq!(fan["depends_on"], json!(["screen"]));
        assert_eq!(json_of(&compiled, "after")["depends_on"], json!(["screen"]));

        let undeclared = refused(
            r#"probe = command(name = "probe", run = "true", emits = {"advance": "boolean"})
screen = block(name = "screen", tasks = [probe])
ship = command(name = "ship", run = "true", when = screen.advance)
workflow(type = "playbook", tasks = [screen, ship])
"#,
        );
        assert!(
            crate::errors::report(&undeclared).contains("declares no emits at all"),
            "a block with no result declares no field: {}",
            crate::errors::report(&undeclared)
        );
    }

    const CHECKED: &str = r#"check = command(name = "check", run = "true", emits = {"ok": "boolean", "verdict": ["ship", "hold", "drop"], "note": "string", "count": "integer"})
"#;

    #[test]
    fn a_when_inside_a_block_compiles_to_a_field_predicate_on_the_producer() {
        let compiled = compile(&format!(
            r#"{CHECKED}go = command(name = "go", run = "true", when = check.ok)
no = command(name = "no", run = "true", depends_on = [check], when = check.ok.any_of(False))
nay = command(name = "nay", run = "true", when = check.ok.any_of("no"))
ship = command(name = "ship", run = "true", when = check.verdict.any_of("ship", "hold"))
said = command(name = "said", run = "true", when = check.note.any_of("done"))
body = block(name = "body", tasks = [check, go, no, nay, ship, said])
workflow(type = "playbook", tasks = [body])
"#
        ));
        assert_eq!(
            names(&json_of(&compiled, "body")["task"]),
            ["check", "go", "no", "nay", "ship", "said"],
            "a field predicate needs no route"
        );
        for (path, when) in [
            ("body/go", json!({"task": "check", "field": "ok"})),
            (
                "body/no",
                json!({"task": "check", "field": "ok", "is": [false]}),
            ),
            (
                "body/nay",
                json!({"task": "check", "field": "ok", "is": [false]}),
            ),
            (
                "body/ship",
                json!({"task": "check", "field": "verdict", "is": ["ship", "hold"]}),
            ),
            (
                "body/said",
                json!({"task": "check", "field": "note", "is": ["done"]}),
            ),
        ] {
            let task = json_of(&compiled, path);
            assert_eq!(task["when"], when, "{path}");
            assert_eq!(task["depends_on"], json!(["check"]), "{path}");
        }
        let refusal = refused(&format!(
            r#"{CHECKED}counted = command(name = "counted", run = "true", when = check.count)
body = block(name = "body", tasks = [check, counted])
workflow(type = "playbook", tasks = [body])
"#
        ));
        let report = crate::errors::report(&refusal);
        assert!(report.contains("check.count"), "{report}");
        assert!(report.contains("integer"), "{report}");
    }

    #[test]
    fn a_when_on_a_root_task_keeps_its_route_unless_a_block_reads_or_is_read() {
        let compiled = compile(&format!(
            r#"{CHECKED}x = command(name = "x", run = "true")
go = command(name = "go", run = "true", when = check.ok)
gated = block(name = "gated", tasks = [x], when = check.ok)
workflow(type = "playbook", tasks = [check, go, gated])
"#
        ));
        let root: Vec<&str> = compiled
            .workflow
            .tasks
            .iter()
            .map(|t| t.name.0.as_str())
            .collect();
        assert_eq!(root, ["check", "check-ok", "go", "gated"]);
        assert_eq!(
            json_of(&compiled, "go")["when"],
            json!({"task": "check-ok", "question": "ok", "is": ["yes"]})
        );
        let gated = json_of(&compiled, "gated");
        assert_eq!(gated["when"], json!({"task": "check", "field": "ok"}));
        assert_eq!(gated["depends_on"], json!(["check"]));
    }

    #[test]
    fn otherwise_is_refused_where_a_when_compiles_to_a_field_predicate() {
        let source = format!(
            r#"{CHECKED}ship = command(name = "ship", run = "true", when = check.verdict.any_of("ship"))
rest = command(name = "rest", run = "true", when = check.verdict.otherwise())
body = block(name = "body", tasks = [check, ship, rest])
workflow(type = "playbook", tasks = [body])
"#
        );
        assert_refused_at(
            &source,
            "when = check.verdict.otherwise()",
            "check.verdict.otherwise() has no meaning here",
        );
        let source = format!(
            r#"{CHECKED}maybe = command(name = "maybe", run = "true", when = check.verdict.any_of("uncertain"))
body = block(name = "body", tasks = [check, maybe])
workflow(type = "playbook", tasks = [body])
"#
        );
        assert_refused_at(
            &source,
            "when = check.verdict.any_of(\"uncertain\")",
            "cannot hold on \"uncertain\"",
        );
    }

    #[test]
    fn otherwise_on_a_route_inside_a_block_expands_to_the_labels_its_list_leaves() {
        let compiled = compile(
            r#"check = command(name = "check", run = "true", emits = {"verdict": ["ship", "hold", "drop"]})
gate = route(name = "gate", decider = output(check), depends_on = [check], questions = {"verdict": choice(ask = "v?", options = ["ship", "hold", "drop"])})
ship = command(name = "ship", run = "true", when = gate.verdict.any_of("ship"))
rest = command(name = "rest", run = "true", when = gate.verdict.otherwise())
body = block(name = "body", tasks = [check, gate, ship, rest])
workflow(type = "playbook", tasks = [body])
"#,
        );
        assert_eq!(
            json_of(&compiled, "body/rest")["when"],
            json!({"task": "gate", "question": "verdict", "is": ["hold", "drop"]})
        );
    }

    const LOOPED: &str = r#"step = command(name = "step", run = "true", emits = {"more": "boolean", "state": ["go", "stop", "wait"], "note": "string"})
search = block(name = "search", tasks = [step], result = step, loop = LOOP)
workflow(type = "playbook", tasks = [search])
"#;

    #[test]
    fn loop_compiles_its_condition_and_optional_bounds() {
        for (written, compiled) in [
            (
                "loop(step.more)",
                json!({"again": {"task": "step", "field": "more"}}),
            ),
            (
                "loop(again = step.more.any_of(\"yes\"), rounds = 3)",
                json!({"again": {"task": "step", "field": "more", "is": [true]}, "rounds": 3}),
            ),
            (
                "loop(again = step.state.any_of(\"go\", \"wait\"), duration = \"8h\")",
                json!({"again": {"task": "step", "field": "state", "is": ["go", "wait"]}, "duration": "8h"}),
            ),
            (
                "loop(again = step.note.any_of(\"again\"), rounds = 2, duration = \"90m\")",
                json!({"again": {"task": "step", "field": "note", "is": ["again"]}, "rounds": 2, "duration": "90m"}),
            ),
        ] {
            let source = LOOPED.replace("LOOP", written);
            assert_eq!(
                json_of(&compile(&source), "search")["loop"],
                compiled,
                "{written}"
            );
        }
    }

    #[test]
    fn a_loop_is_refused_at_the_argument_that_breaks_it() {
        for (written, needle, message) in [
            (
                "loop(again = step.more, rounds = 0)",
                "rounds = 0",
                "loop rounds = 0 must be a positive integer",
            ),
            (
                "loop(again = step.more, duration = \"soon\")",
                "duration = \"soon\"",
                "is not a positive duration",
            ),
            (
                "loop(again = \"step.more\")",
                "again = \"step.more\"",
                "loop \"again\" must be a field",
            ),
            (
                "loop(again = step.more.otherwise())",
                "again = step.more.otherwise()",
                "step.more.otherwise() has no meaning here",
            ),
            (
                "loop(again = step.state)",
                "loop = loop(again = step.state)",
                "boolean",
            ),
            (
                "loop(again = step.state.any_of(\"run\"))",
                "loop = loop(again = step.state.any_of(\"run\"))",
                "run",
            ),
        ] {
            let source = LOOPED.replace("LOOP", written);
            assert_refused_at(&source, needle, message);
        }
        let outside = r#"gate = command(name = "gate", run = "true", emits = {"more": "boolean"})
step = command(name = "step", run = "true")
search = block(name = "search", depends_on = [gate], tasks = [step], loop = loop(gate.more))
workflow(type = "playbook", tasks = [gate, search])
"#;
        assert_refused_at(outside, "loop = loop(gate.more)", "not in its task list");
        let mapped = r#"scan = command(name = "scan", run = "true", emits = {"items": "list"})
step = command(name = "step", run = "true", emits = {"more": "boolean"})
search = block(name = "search", over = each(scan.items), tasks = [step], loop = loop(step.more))
workflow(type = "playbook", tasks = [scan, search])
"#;
        assert_refused_at(mapped, "loop = loop(step.more)", "both loop and over");
    }

    #[test]
    fn over_takes_a_given_list_a_repeat_or_a_field_with_an_optional_width() {
        let compiled = compile(
            r#"a = command(name = "a", run = "true", over = ["x", "y"])
b = command(name = "b", run = "true", over = each(["x"], max = 2))
c = command(name = "c", run = "true", over = repeat(3))
scan = command(name = "scan", run = "true", emits = {"items": "list"})
d = command(name = "d", run = "true", over = each(scan.items))
e = block(name = "e", tasks = [command(name = "inner", run = "true")], over = repeat(times = 2))
workflow(type = "playbook", tasks = [a, b, c, scan, d, e])
"#,
        );
        for (path, over, width) in [
            ("a", json!(["x", "y"]), Value::Null),
            ("b", json!(["x"]), json!(2)),
            ("c", json!({"repeat": 3}), Value::Null),
            ("d", json!({"task": "scan", "field": "items"}), Value::Null),
            ("e", json!({"repeat": 2}), Value::Null),
        ] {
            let task = json_of(&compiled, path);
            assert_eq!(task["over"], over, "{path}");
            assert_eq!(task["max_fanout"], width, "{path}");
        }
        assert_eq!(json_of(&compiled, "a")["depends_on"], json!([]));

        let listed = compile_with(
            r#"params = {"targets": {"type": "list<string>", "required": True}}
a = command(name = "a", run = "true", over = param("targets"))
workflow(type = "playbook", tasks = [a])
"#,
            &[("targets", "one,two")],
        );
        assert_eq!(json_of(&listed, "a")["over"], json!(["one", "two"]));

        for (written, needle, message) in [
            ("over = [1]", "over = [1]", "holds item strings"),
            (
                "over = repeat(0)",
                "",
                "repeat(0) must repeat at least once",
            ),
            (
                "over = [\"a\", \"a\"]",
                "over = [\"a\", \"a\"]",
                "given list",
            ),
            (
                "over = each([\"a\", \"b\", \"c\"], max = 2)",
                "over = each([\"a\", \"b\", \"c\"], max = 2)",
                "more than its max_fanout 2",
            ),
        ] {
            let source = format!(
                "a = command(name = \"a\", run = \"true\", {written})\nworkflow(type = \"playbook\", tasks = [a])\n"
            );
            if needle.is_empty() {
                let report = crate::errors::report(&refused(&source));
                assert!(report.contains(message), "{report}");
            } else {
                assert_refused_at(&source, needle, message);
            }
        }
    }

    #[test]
    fn retry_compiles_on_a_task_and_is_refused_out_of_range_or_on_a_block() {
        let compiled = compile(
            r#"c = command(name = "c", run = "true", retry = 3)
a = agent(name = "a", prompt = "p", retry = 0)
plain = command(name = "plain", run = "true")
inner = evaluate(name = "inner", run = "true", retry = 10)
b = block(name = "b", tasks = [inner])
workflow(type = "playbook", tasks = [c, a, plain, b])
"#,
        );
        assert_eq!(json_of(&compiled, "c")["retry"], 3);
        assert_eq!(json_of(&compiled, "a")["retry"], 0);
        assert!(json_of(&compiled, "plain").get("retry").is_none());
        assert_eq!(json_of(&compiled, "b/inner")["retry"], 10);

        for (written, message) in [
            ("retry = 11", "retry = 11 is outside 0..=10"),
            ("retry = -1", "retry = -1 is outside 0..=10"),
            ("retry = \"2\"", "\"retry\" must be an integer"),
        ] {
            let source = format!(
                "c = command(name = \"c\", run = \"true\", {written})\nworkflow(type = \"playbook\", tasks = [c])\n"
            );
            assert_refused_at(&source, written, message);
        }
        let block = "x = command(name = \"x\", run = \"true\")\nb = block(name = \"b\", tasks = [x], retry = 1)\nworkflow(type = \"playbook\", tasks = [b])\n";
        let report = crate::errors::report(&refused(block));
        assert!(
            report.contains("unknown argument \"retry\"") && report.contains("block()"),
            "{report}"
        );
    }

    #[test]
    fn join_finished_and_join_settled_compile_to_one_graph() {
        let source = |join: &str| {
            format!(
                "a = command(name = \"a\", run = \"true\")\nx = command(name = \"x\", run = \"true\")\nb = block(name = \"b\", depends_on = [a], tasks = [x], join = \"{join}\")\nc = command(name = \"c\", run = \"true\", depends_on = [b], join = \"{join}\")\nworkflow(type = \"playbook\", tasks = [a, b, c])\n"
            )
        };
        let finished = compile(&source("finished"));
        let settled = compile(&source("settled"));
        assert_eq!(finished.canonical_json, settled.canonical_json);
        assert_eq!(json_of(&finished, "b")["join"], "settled");
    }

    #[test]
    fn the_task_limit_counts_every_list_at_every_depth() {
        let source = |root: usize| {
            format!(
                "inner = [command(name = \"i%d\" % n, run = \"true\") for n in range(40)]\n\
                 outer = [command(name = \"r%d\" % n, run = \"true\") for n in range({root})]\n\
                 b = block(name = \"b\", tasks = inner[:20], ensure = inner[20:])\n\
                 workflow(type = \"playbook\", tasks = outer + [b])\n"
            )
        };
        assert_eq!(every_task(&compile(&source(87)).workflow.tasks).len(), 128);
        let report = crate::errors::report(&refused(&source(88)));
        assert!(
            report.contains("workflow expands to 129 tasks; maximum is 128"),
            "{report}"
        );
    }

    #[test]
    fn every_compile_time_check_applies_inside_a_block() {
        let marked = compile_with(
            r#"params = {"topic": {"type": "string", "required": True}}
inner = agent(name = "inner", prompt = "Look at " + param("topic") + ".\n")
embedded = agent(name = "embedded", prompt = prompt_file("prompts/inner.md"))
b = block(name = "b", tasks = [inner, embedded])
workflow(type = "playbook", tasks = [b])
"#,
            &[("topic", "the outside")],
        );
        let prompt = |path: &str| {
            json_of(&marked, path)["prompt"]
                .as_str()
                .expect("prompt")
                .to_owned()
        };
        assert!(
            prompt("b/inner").contains(EXTERNAL_OPEN),
            "{}",
            prompt("b/inner")
        );
        assert_eq!(prompt("b/embedded"), "Inner words.\n");
        assert!(
            marked
                .prompt_files
                .iter()
                .any(|path| path.ends_with("prompts/inner.md")),
            "{:?}",
            marked.prompt_files
        );

        let session = compile(
            r#"s = session(name = "s")
a = agent(name = "a", prompt = "p", session = s)
b = block(name = "b", tasks = [a])
workflow(type = "playbook", tasks = [b])
"#,
        );
        assert_eq!(json_of(&session, "b/a")["session"], "s");

        for (source, needle, message) in [
            (
                "x = command(name = \"x\", run = \"true\", emits_files = [\"../out.txt\"])\nb = block(name = \"b\", tasks = [x])\nworkflow(type = \"playbook\", tasks = [b])\n",
                "command(name = \"x\"",
                "is not workspace-relative",
            ),
            (
                "x = command(name = \"x\", run = \"true\", depends_on = [\"outcome\"])\nb = block(name = \"b\", tasks = [x])\nworkflow(type = \"playbook\", tasks = [b])\n",
                "command(name = \"x\"",
                "a key the engine writes",
            ),
            (
                "scan = command(name = \"scan\", run = \"true\", emits = {\"items\": \"list\"})\ns = session(name = \"s\")\na = agent(name = \"a\", prompt = \"p\", session = s)\nb = block(name = \"b\", over = each(scan.items), tasks = [a])\nworkflow(type = \"playbook\", tasks = [scan, b])\n",
                "session = s",
                "inside mapped block",
            ),
            (
                "s = session(name = \"s\")\na = agent(name = \"a\", prompt = \"p\", session = s)\nc = agent(name = \"c\", prompt = \"p\", session = s)\nb = block(name = \"b\", tasks = [a])\nworkflow(type = \"playbook\", tasks = [b, c])\n",
                "session = s)\nc",
                "are in different lists",
            ),
            (
                "prev = command(name = \"prev\", run = \"true\")\nx = command(name = \"x\", run = \"true\", depends_on = [prev], emits = {\"more\": \"boolean\"})\nb = block(name = \"b\", tasks = [prev, x], loop = loop(x.more))\nworkflow(type = \"playbook\", tasks = [b])\n",
                "depends_on = [prev]",
                "prev",
            ),
            (
                "x = command(name = \"x\", run = \"true\", stage = \"epilogue\")\nb = block(name = \"b\", tasks = [x])\nworkflow(type = \"playbook\", tasks = [b])\n",
                "stage = \"epilogue\"",
                "declares stage",
            ),
        ] {
            assert_refused_at(source, needle, message);
        }
    }

    #[test]
    fn a_reference_out_of_scope_is_refused_at_the_nested_task_that_makes_it() {
        let source = r#"a = command(name = "a", run = "true")
x = command(name = "x", run = "true", depends_on = [a])
b = block(name = "b", tasks = [x])
workflow(type = "playbook", tasks = [a, b])
"#;
        assert_refused_at(source, "depends_on = [a]", "\"a\"");
        let into = r#"x = command(name = "x", run = "true")
b = block(name = "b", tasks = [x])
c = command(name = "c", run = "true", depends_on = [x])
workflow(type = "playbook", tasks = [b, c])
"#;
        assert_refused_at(into, "depends_on = [x]", "depend on the block");
        let empty =
            "b = block(name = \"b\", tasks = [])\nworkflow(type = \"playbook\", tasks = [b])\n";
        assert_refused_at(empty, "tasks = []", "lists no tasks");
        let result = "x = command(name = \"x\", run = \"true\")\ny = command(name = \"y\", run = \"true\")\nb = block(name = \"b\", tasks = [x], ensure = [y], result = y)\nworkflow(type = \"playbook\", tasks = [b])\n";
        assert_refused_at(result, "result = y", "not in its task list");
        let not_list = "b = block(name = \"b\", tasks = [command(name = \"x\", run = \"true\")], catch = 3)\nworkflow(type = \"playbook\", tasks = [b])\n";
        assert_refused_at(not_list, "catch = 3", "\"catch\" must be a list of tasks");
    }

    #[test]
    fn a_task_built_and_listed_in_no_list_at_any_depth_is_dropped() {
        let report = crate::errors::report(&refused(
            r#"x = command(name = "x", run = "true")
lost = command(name = "lost", run = "true")
b = block(name = "b", tasks = [x])
workflow(type = "playbook", tasks = [b])
"#,
        ));
        assert!(report.contains("\"lost\""), "{report}");
        assert!(!report.contains("\"x\""), "{report}");
    }

    #[test]
    fn task_defaults_reach_tasks_inside_a_block() {
        let compiled = compile(
            r#"x = command(name = "x", run = "true")
y = command(name = "y", run = "true", required = True)
b = block(name = "b", tasks = [x, y])
workflow(type = "playbook", tasks = [b], defaults = task_defaults(required = False))
"#,
        );
        assert_eq!(json_of(&compiled, "b/x")["required"], false);
        assert_ne!(json_of(&compiled, "b/y")["required"], false);
        assert_ne!(json_of(&compiled, "b")["required"], false);
    }

    #[test]
    fn block_and_loop_exist_only_in_a_playbook() {
        for lane in ["custom", "autoresearch"] {
            let report = crate::errors::report(&refused(&format!(
                "x = command(name = \"x\", run = \"true\")\nb = block(name = \"b\", tasks = [x])\nworkflow(type = \"{lane}\", tasks = [b])\n"
            )));
            assert!(report.contains("block"), "{lane}: {report}");
            assert!(
                crate::plan::starlark::dsl_functions(
                    crate::plan::workflow::WorkflowType::parse(lane).expect("lane")
                )
                .iter()
                .all(|name| !crate::plan::starlark::block::PLAYBOOK_FUNCTIONS.contains(name)),
                "{lane}"
            );
        }
    }
}
