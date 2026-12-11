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
use crate::plan::diag;
use crate::plan::ir::block::{Block, Loop, every_task};
use crate::plan::ir::{Task, TaskKind};
use crate::plan::starlark::error::{CompileError, Site};
use crate::plan::starlark::values::{Selection, Subject, WhenSpec, resolve_output};
use crate::plan::starlark::when::field_predicate;
use crate::plan::starlark::{
    CompileState, Result, Value, dsl_task, globals, known_kwargs, take_declared_name,
    take_optional_task_name, take_value, task_list, wrong_type,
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
    let known = known_kwargs("block");
    if let Some(unknown) = named.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(CompileError::UnknownArgument {
            function: "block".to_owned(),
            argument: unknown.clone(),
            suggestion: diag::suggest(unknown, known.iter().copied()).map(str::to_owned),
        });
    }
    let name = take_declared_name(named, "name")?;
    let body = take_task_list(named, "tasks", true)?;
    let catch = take_task_list(named, "catch", false)?;
    let ensure = take_task_list(named, "ensure", false)?;
    let result = take_optional_task_name(named, "result")?;
    let looping = match named.remove("loop") {
        None | Some(Value::None) => None,
        Some(Value::Loop(looping)) => Some(looping),
        Some(_) => return Err(wrong_type("loop", "loop(again = ...)")),
    };
    let kind = TaskKind::Block(Block {
        task: body,
        catch,
        ensure,
        result,
        looping,
    });
    dsl_task(named, state, name, kind, None)
}

fn take_task_list(
    named: &mut BTreeMap<String, Value>,
    argument: &'static str,
    required: bool,
) -> Result<Vec<Task>> {
    match named.remove(argument) {
        None if required => Err(CompileError::MissingArgument {
            argument: argument.to_owned(),
        }),
        None => Ok(Vec::new()),
        Some(Value::None) if !required => Ok(Vec::new()),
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

pub(crate) fn each_task_mut(
    tasks: &mut [Task],
    prefix: &str,
    visit: &mut dyn FnMut(&str, &mut Task) -> Result<()>,
) -> Result<()> {
    for task in tasks.iter_mut() {
        let path = if prefix.is_empty() {
            task.name.0.clone()
        } else {
            format!("{prefix}/{}", task.name)
        };
        visit(&path, task)?;
        if let TaskKind::Block(block) = &mut task.task {
            for list in block.lists_mut() {
                each_task_mut(list, &path, visit)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn each_list_mut(
    tasks: &mut [Task],
    visit: &mut dyn FnMut(&mut [Task]) -> Result<()>,
) -> Result<()> {
    visit(tasks)?;
    for task in tasks.iter_mut() {
        if let TaskKind::Block(block) = &mut task.task {
            for list in block.lists_mut() {
                each_list_mut(list, visit)?;
            }
        }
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

    use crate::plan::ir::block::every_task;
    use crate::plan::starlark::error::CompileError;
    use crate::plan::starlark::{
        CompiledWorkflow, EXTERNAL_OPEN, compile_source, compile_source_with,
    };

    const CHECKED: &str = "check = command(name = \"check\", run = \"true\", emits = {\"ok\": \"boolean\", \"verdict\": [\"ship\", \"hold\", \"drop\"], \"note\": \"string\", \"count\": \"integer\"})\n";
    const LOOPED: &str = "step = command(name = \"step\", run = \"true\", emits = {\"more\": \"boolean\", \"state\": [\"go\", \"stop\", \"wait\"], \"note\": \"string\"})\nsearch = block(name = \"search\", tasks = [step], result = step, loop = LOOP)\nworkflow(type = \"playbook\", tasks = [search])\n";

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

    fn json_of(compiled: &CompiledWorkflow, path: &str) -> Value {
        let task = every_task(&compiled.workflow.tasks)
            .into_iter()
            .find(|(at, _)| at == path)
            .map(|(_, task)| task)
            .unwrap_or_else(|| panic!("no task {path}"));
        serde_json::to_value(task).expect("serialize")
    }

    fn root_names(compiled: &CompiledWorkflow) -> Vec<&str> {
        compiled
            .workflow
            .tasks
            .iter()
            .map(|t| t.name.0.as_str())
            .collect()
    }

    fn names(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .expect("list")
            .iter()
            .map(|t| t["name"].as_str().expect("name"))
            .collect()
    }

    fn pb(body: &str, root: &str) -> String {
        format!("{body}\nworkflow(type = \"playbook\", tasks = [{root}])\n")
    }

    fn assert_refused(source: &str, needle: &str, message: &str) {
        let error = refused(source);
        let report = crate::errors::report(&error);
        assert!(report.contains(message), "{report}");
        if needle.is_empty() {
            return;
        }
        let at = source
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} not in source"));
        let before = &source[..at];
        let line = u32::try_from(before.matches('\n').count()).expect("line") + 1;
        let col = u32::try_from(at - before.rfind('\n').map_or(0, |n| n + 1)).expect("col") + 1;
        let anchor = error
            .anchor()
            .unwrap_or_else(|| panic!("unanchored: {report}"));
        assert_eq!(
            (anchor.span.begin_line, anchor.span.begin_column),
            (line, col),
            "{report}"
        );
    }

    #[test]
    fn block_compiles_nested_lists_result_loop_and_value_references() {
        let compiled = compile(
            r#"setup = command(name = "setup", run = "./up.sh")
analyze = command(name = "analyze", run = "./analyze.sh", emits = {"configs": "list"})
trial = command(name = "trial", run = "./trial.sh", emits = {"score": "number"})
screen = block(name = "screen", depends_on = [analyze], over = each(analyze.configs), result = trial, tasks = [trial])
decide = command(name = "decide", run = "./decide.sh", depends_on = [screen], emits = {"go": "boolean"})
teardown = command(name = "teardown", run = "./down.sh")
workflow(type = "playbook", tasks = [
    setup,
    block(name = "search", depends_on = [setup], result = decide, loop = loop(again = decide.go, rounds = 60), tasks = [analyze, screen, decide], ensure = [teardown]),
])
"#,
        );
        assert_eq!(root_names(&compiled), ["setup", "search"]);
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

        let refs = compile(
            r#"scan = command(name = "scan", run = "true")
probe = command(name = "probe", run = "true", emits = {"advance": "boolean", "hits": "list"})
screen = block(name = "screen", depends_on = [scan], tasks = [probe], result = probe)
ship = command(name = "ship", run = "true", when = screen.advance)
fan = command(name = "fan", run = "true", over = screen.hits)
after = command(name = "after", run = "true", depends_on = [screen])
workflow(type = "playbook", tasks = [scan, screen, ship, fan, after])
"#,
        );
        assert_eq!(
            root_names(&refs),
            ["scan", "screen", "ship", "fan", "after"]
        );
        assert_eq!(
            json_of(&refs, "ship")["when"],
            json!({"task": "screen", "field": "advance"})
        );
        assert_eq!(json_of(&refs, "ship")["depends_on"], json!(["screen"]));
        assert_eq!(
            json_of(&refs, "fan")["over"],
            json!({"task": "screen", "field": "hits"})
        );
        assert_eq!(json_of(&refs, "fan")["depends_on"], json!(["screen"]));
        assert_eq!(json_of(&refs, "after")["depends_on"], json!(["screen"]));
    }

    #[test]
    fn field_predicates_compile_in_blocks_and_keep_routes_at_root() {
        let compiled = compile(&format!(
            r#"{CHECKED}go = command(name = "go", run = "true", when = check.ok)
no = command(name = "no", run = "true", depends_on = [check], when = check.ok.any_of(False))
nay = command(name = "nay", run = "true", when = check.ok.any_of("no"))
ship = command(name = "ship", run = "true", when = check.verdict.any_of("ship", "hold"))
said = command(name = "said", run = "true", when = check.note.any_of("done"))
workflow(type = "playbook", tasks = [block(name = "body", tasks = [check, go, no, nay, ship, said])])
"#
        ));
        assert_eq!(
            names(&json_of(&compiled, "body")["task"]),
            ["check", "go", "no", "nay", "ship", "said"]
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

        let root = compile(&format!(
            "{CHECKED}x = command(name = \"x\", run = \"true\")\ngo = command(name = \"go\", run = \"true\", when = check.ok)\ngated = block(name = \"gated\", tasks = [x], when = check.ok)\nworkflow(type = \"playbook\", tasks = [check, go, gated])\n"
        ));
        assert_eq!(root_names(&root), ["check", "check-ok", "go", "gated"]);
        assert_eq!(
            json_of(&root, "go")["when"],
            json!({"task": "check-ok", "question": "ok", "is": ["yes"]})
        );
        assert_eq!(
            json_of(&root, "gated")["when"],
            json!({"task": "check", "field": "ok"})
        );
        assert_eq!(json_of(&root, "gated")["depends_on"], json!(["check"]));

        let routed = compile(
            r#"check = command(name = "check", run = "true", emits = {"verdict": ["ship", "hold", "drop"]})
gate = route(name = "gate", decider = output(check), depends_on = [check], questions = {"verdict": choice(ask = "v?", options = ["ship", "hold", "drop"])})
ship = command(name = "ship", run = "true", when = gate.verdict.any_of("ship"))
rest = command(name = "rest", run = "true", when = gate.verdict.otherwise())
workflow(type = "playbook", tasks = [block(name = "body", tasks = [check, gate, ship, rest])])
"#,
        );
        assert_eq!(
            json_of(&routed, "body/rest")["when"],
            json!({"task": "gate", "question": "verdict", "is": ["hold", "drop"]})
        );
    }

    #[test]
    fn loop_and_over_compile_all_supported_forms() {
        for (written, expected) in [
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
            assert_eq!(
                json_of(&compile(&LOOPED.replace("LOOP", written)), "search")["loop"],
                expected,
                "{written}"
            );
        }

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
            &pb(
                "params = {\"targets\": {\"type\": \"list<string>\", \"required\": True}}\na = command(name = \"a\", run = \"true\", over = param(\"targets\"))",
                "a",
            ),
            &[("targets", "one,two")],
        );
        assert_eq!(json_of(&listed, "a")["over"], json!(["one", "two"]));
    }

    #[test]
    fn compile_time_checks_task_limit_and_defaults_apply_inside_blocks() {
        let compiled = compile_with(
            r#"params = {"topic": {"type": "string", "required": True}}
s = session(name = "s")
inner = agent(name = "inner", prompt = "Look at " + param("topic") + ".\n", session = s)
embedded = agent(name = "embedded", prompt = prompt_file("prompts/inner.md"), required = True)
x = command(name = "x", run = "true")
workflow(type = "playbook", tasks = [block(name = "b", tasks = [inner, embedded, x])], defaults = task_defaults(required = False))
"#,
            &[("topic", "the outside")],
        );
        assert!(
            json_of(&compiled, "b/inner")["prompt"]
                .as_str()
                .expect("prompt")
                .contains(EXTERNAL_OPEN)
        );
        assert_eq!(json_of(&compiled, "b/inner")["session"], "s");
        assert_eq!(json_of(&compiled, "b/embedded")["prompt"], "Inner words.\n");
        assert!(
            compiled
                .prompt_files
                .iter()
                .any(|p| p.ends_with("prompts/inner.md"))
        );
        assert_eq!(json_of(&compiled, "b/x")["required"], false);
        assert_ne!(json_of(&compiled, "b/embedded")["required"], false);
        assert_ne!(json_of(&compiled, "b")["required"], false);

        let sized = |root: usize| {
            format!(
                "inner = [command(name = \"i%d\" % n, run = \"true\") for n in range(40)]\nouter = [command(name = \"r%d\" % n, run = \"true\") for n in range({root})]\nworkflow(type = \"playbook\", tasks = outer + [block(name = \"b\", tasks = inner[:20], ensure = inner[20:])])\n"
            )
        };
        assert_eq!(every_task(&compile(&sized(87)).workflow.tasks).len(), 128);
        assert_refused(
            &sized(88),
            "",
            "workflow expands to 129 tasks; maximum is 128",
        );
    }

    #[test]
    fn invalid_block_loop_over_and_predicate_uses_are_refused() {
        for (written, needle, msg) in [
            (
                "again = step.more, rounds = 0",
                "rounds = 0",
                "must be a positive integer",
            ),
            (
                "again = step.more, duration = \"soon\"",
                "duration = \"soon\"",
                "positive duration",
            ),
            (
                "again = \"step.more\"",
                "again = \"step.more\"",
                "must be a field",
            ),
            (
                "again = step.more.otherwise()",
                "again = step.more.otherwise()",
                "has no meaning",
            ),
            (
                "again = step.state",
                "loop = loop(again = step.state)",
                "boolean",
            ),
            (
                "again = step.state.any_of(\"run\")",
                "loop = loop(again = step.state.any_of(\"run\"))",
                "run",
            ),
        ] {
            assert_refused(
                &LOOPED.replace("LOOP", &format!("loop({written})")),
                needle,
                msg,
            );
        }

        for (written, needle, msg) in [
            ("[1]", "over = [1]", "holds item strings"),
            ("repeat(0)", "", "must repeat at least once"),
            ("[\"a\", \"a\"]", "over = [\"a\", \"a\"]", "given list"),
            (
                "each([\"a\", \"b\", \"c\"], max = 2)",
                "over = each([\"a\", \"b\", \"c\"], max = 2)",
                "max_fanout 2",
            ),
        ] {
            assert_refused(
                &pb(
                    &format!("a = command(name = \"a\", run = \"true\", over = {written})"),
                    "a",
                ),
                needle,
                msg,
            );
        }

        let cmd = |extra: &str| {
            pb(
                &format!("x = command(name = \"x\", run = \"true\", {extra})"),
                "block(name = \"b\", tasks = [x])",
            )
        };
        for (source, needle, msg) in [
            (
                pb(
                    "probe = command(name = \"probe\", run = \"true\", emits = {\"advance\": \"boolean\"})\nscreen = block(name = \"screen\", tasks = [probe])\nship = command(name = \"ship\", run = \"true\", when = screen.advance)",
                    "screen, ship",
                ),
                "",
                "declares no emits at all",
            ),
            (
                pb(
                    &format!(
                        "{CHECKED}c = command(name = \"c\", run = \"true\", when = check.count)"
                    ),
                    "block(name = \"body\", tasks = [check, c])",
                ),
                "",
                "integer",
            ),
            (
                pb(
                    &format!(
                        "{CHECKED}s = command(name = \"s\", run = \"true\", when = check.verdict.any_of(\"ship\"))\nr = command(name = \"r\", run = \"true\", when = check.verdict.otherwise())"
                    ),
                    "block(name = \"body\", tasks = [check, s, r])",
                ),
                "when = check.verdict.otherwise()",
                "has no meaning here",
            ),
            (
                pb(
                    &format!(
                        "{CHECKED}m = command(name = \"m\", run = \"true\", when = check.verdict.any_of(\"uncertain\"))"
                    ),
                    "block(name = \"body\", tasks = [check, m])",
                ),
                "when = check.verdict.any_of(\"uncertain\")",
                "cannot hold on \"uncertain\"",
            ),
            (
                pb(
                    "gate = command(name = \"gate\", run = \"true\", emits = {\"more\": \"boolean\"})\nstep = command(name = \"step\", run = \"true\")\nsearch = block(name = \"search\", depends_on = [gate], tasks = [step], loop = loop(gate.more))",
                    "gate, search",
                ),
                "loop = loop(gate.more)",
                "not in its task list",
            ),
            (
                pb(
                    "scan = command(name = \"scan\", run = \"true\", emits = {\"items\": \"list\"})\nstep = command(name = \"step\", run = \"true\", emits = {\"more\": \"boolean\"})\nsearch = block(name = \"search\", over = each(scan.items), tasks = [step], loop = loop(step.more))",
                    "scan, search",
                ),
                "loop = loop(step.more)",
                "both loop and over",
            ),
            (
                cmd("emits_files = [\"../out.txt\"]"),
                "command(name = \"x\"",
                "is not workspace-relative",
            ),
            (
                cmd("depends_on = [\"outcome\"]"),
                "command(name = \"x\"",
                "a key the engine writes",
            ),
            (
                cmd("stage = \"epilogue\""),
                "stage = \"epilogue\"",
                "declares stage",
            ),
            (
                pb(
                    "scan = command(name = \"scan\", run = \"true\", emits = {\"items\": \"list\"})\ns = session(name = \"s\")\na = agent(name = \"a\", prompt = \"p\", session = s)",
                    "scan, block(name = \"b\", over = each(scan.items), tasks = [a])",
                ),
                "session = s",
                "inside mapped block",
            ),
            (
                pb(
                    "s = session(name = \"s\")\na = agent(name = \"a\", prompt = \"p\", session = s)\nc = agent(name = \"c\", prompt = \"p\", session = s)",
                    "block(name = \"b\", tasks = [a]), c",
                ),
                "session = s)\nc",
                "are in different lists",
            ),
            (
                pb(
                    "prev = command(name = \"prev\", run = \"true\")\nx = command(name = \"x\", run = \"true\", depends_on = [prev], emits = {\"more\": \"boolean\"})",
                    "block(name = \"b\", tasks = [prev, x], loop = loop(x.more))",
                ),
                "depends_on = [prev]",
                "prev",
            ),
            (
                pb(
                    "a = command(name = \"a\", run = \"true\")\nx = command(name = \"x\", run = \"true\", depends_on = [a])",
                    "a, block(name = \"b\", tasks = [x])",
                ),
                "depends_on = [a]",
                "\"a\"",
            ),
            (
                pb(
                    "x = command(name = \"x\", run = \"true\")\nb = block(name = \"b\", tasks = [x])\nc = command(name = \"c\", run = \"true\", depends_on = [x])",
                    "b, c",
                ),
                "depends_on = [x]",
                "depend on the block",
            ),
            (
                pb("", "block(name = \"b\", tasks = [])"),
                "tasks = []",
                "lists no tasks",
            ),
            (
                pb(
                    "x = command(name = \"x\", run = \"true\")\ny = command(name = \"y\", run = \"true\")",
                    "block(name = \"b\", tasks = [x], ensure = [y], result = y)",
                ),
                "result = y",
                "not in its task list",
            ),
            (
                pb(
                    "",
                    "block(name = \"b\", tasks = [command(name = \"x\", run = \"true\")], catch = 3)",
                ),
                "catch = 3",
                "\"catch\" must be a list of tasks",
            ),
        ] {
            assert_refused(&source, needle, msg);
        }

        let dropped = crate::errors::report(&refused(&pb(
            "x = command(name = \"x\", run = \"true\")\nlost = command(name = \"lost\", run = \"true\")",
            "block(name = \"b\", tasks = [x])",
        )));
        assert!(
            dropped.contains("\"lost\"") && !dropped.contains("\"x\""),
            "{dropped}"
        );

        for lane in ["custom", "autoresearch"] {
            assert_refused(
                &format!(
                    "x = command(name = \"x\", run = \"true\")\nworkflow(type = \"{lane}\", tasks = [block(name = \"b\", tasks = [x])])\n"
                ),
                "",
                "block",
            );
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
