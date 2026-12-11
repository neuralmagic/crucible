//! A block: a task that runs lists of tasks as a scope of its own.

use std::num::NonZeroU32;

use crucible_contract::emits::DeclaredFile;
use serde::{Deserialize, Serialize};

use crate::duration::TaskTimeout;
use crate::plan::ir::error::PlanError;
use crate::plan::ir::predicate::FieldPredicate;
use crate::plan::ir::scope::Scope;
use crate::plan::ir::{Declared, Emits, NEEDS_ANY, OutputRef, Stage, Task, TaskKind, TaskName};

/// What a block runs: its body, its handlers, and how often the body runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Block {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task: Vec<Task>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catch: Vec<Task>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ensure: Vec<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TaskName>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub looping: Option<Loop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand: Option<OutputRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt: String,
}

/// A loop's condition and optional bounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loop {
    pub again: FieldPredicate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<TaskTimeout>,
}

/// Which of a block's lists holds a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Task,
    Catch,
    Ensure,
}

impl Section {
    pub fn as_str(self) -> &'static str {
        match self {
            Section::Task => "task",
            Section::Catch => "catch",
            Section::Ensure => "ensure",
        }
    }
}

impl Block {
    pub fn lists(&self) -> [(Section, &[Task]); 3] {
        [
            (Section::Task, &self.task),
            (Section::Catch, &self.catch),
            (Section::Ensure, &self.ensure),
        ]
    }

    pub fn result_task(&self) -> Option<&Task> {
        let result = self.result.as_ref()?;
        self.task.iter().find(|t| &t.name == result)
    }

    pub fn spends(&self) -> bool {
        self.expand.is_some()
            || self
                .lists()
                .iter()
                .any(|(_, list)| list.iter().any(|t| t.task.spends()))
    }
}

impl Task {
    pub fn block(&self) -> Option<&Block> {
        match &self.task {
            TaskKind::Block(block) => Some(block),
            _ => None,
        }
    }

    pub fn effective_emits(&self) -> Option<&Emits> {
        match &self.task {
            TaskKind::Block(block) if block.expand.is_some() => Some(&self.emits),
            TaskKind::Block(block) => block.result_task()?.effective_emits(),
            _ => Some(&self.emits),
        }
    }

    pub fn effective_files(&self) -> &[DeclaredFile] {
        match &self.task {
            TaskKind::Block(block) => block
                .result_task()
                .map_or(&[][..], |result| result.effective_files()),
            _ => &self.emits_files,
        }
    }
}

pub fn every_list(root: &[Task]) -> Vec<(String, &[Task])> {
    fn add<'a>(prefix: String, list: &'a [Task], out: &mut Vec<(String, &'a [Task])>) {
        out.push((prefix.clone(), list));
        for t in list {
            if let Some(block) = t.block() {
                for (_, inner) in block.lists().into_iter().filter(|(_, l)| !l.is_empty()) {
                    add(format!("{prefix}{}/", t.name), inner, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    add(String::new(), root, &mut out);
    out
}

pub fn every_task(root: &[Task]) -> Vec<(String, &Task)> {
    crate::plan::ir::scope::placed(root)
        .into_iter()
        .map(|p| (p.path, p.task))
        .collect()
}

pub fn refuse_blocks(tasks: &[Task]) -> Result<(), PlanError> {
    match tasks.iter().find(|t| t.block().is_some()) {
        Some(block) => Err(PlanError::BlockOutsidePlaybook {
            task: block.name.0.clone(),
        }),
        None => Ok(()),
    }
}

pub(crate) fn declared<'a>(
    reader: &str,
    producer: &'a Task,
    producer_path: &str,
    field: &str,
) -> Result<Declared<'a>, PlanError> {
    match producer.effective_emits() {
        Some(emits) => Ok(emits.field(field)),
        None => Err(PlanError::BlockFieldNoResult {
            task: reader.to_owned(),
            block: producer_path.to_owned(),
            field: field.to_owned(),
        }),
    }
}

pub(crate) fn check_block(t: &Task, block: &Block, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let task = || scope.path(t);
    let refused = |field: &'static str| {
        Err(PlanError::BlockField {
            task: task(),
            field,
        })
    };
    if t.session.is_some() {
        return refused("session");
    }
    if t.needs != NEEDS_ANY {
        return refused("needs");
    }
    if !t.emits_files.is_empty() {
        return refused("emits_files");
    }
    if t.timeout.is_some() {
        return refused("timeout");
    }
    if t.revise.is_some() {
        return refused("revise");
    }
    if t.history.is_some() {
        return refused("history");
    }
    if t.repair > 0 {
        return refused("repair");
    }
    if t.retry.is_some() {
        return refused("retry");
    }
    if t.stage != Stage::Iteration {
        return refused("stage");
    }
    if block.looping.is_some() && t.over.is_some() {
        return Err(PlanError::BlockLoopAndOver { task: task() });
    }
    match &block.expand {
        None => {
            let without_expand = |field: &'static str| {
                Err(PlanError::ExpandFieldWithoutExpand {
                    task: task(),
                    field,
                })
            };
            if !t.emits.is_empty() {
                return without_expand("emits");
            }
            if !block.commands.is_empty() {
                return without_expand("commands");
            }
            if !block.prompt.is_empty() {
                return without_expand("prompt");
            }
            if block.task.is_empty() {
                return Err(PlanError::BlockWithoutBody { task: task() });
            }
        }
        Some(reference) => {
            if !block.task.is_empty() {
                return Err(PlanError::ExpandWithBody { task: task() });
            }
            if block.looping.is_some() {
                return Err(PlanError::ExpandWithLoopOrOver {
                    task: task(),
                    field: "loop",
                });
            }
            if t.over.is_some() {
                return Err(PlanError::ExpandWithLoopOrOver {
                    task: task(),
                    field: "over",
                });
            }
            if block.result.is_none() {
                return Err(PlanError::ExpandIncomplete {
                    task: task(),
                    field: "result",
                });
            }
            if t.emits.is_empty() {
                return Err(PlanError::ExpandIncomplete {
                    task: task(),
                    field: "emits",
                });
            }
            let producer = t
                .depends_on
                .contains(&reference.task)
                .then(|| scope.lookup(&reference.task))
                .flatten();
            let Some(producer) = producer else {
                return Err(PlanError::ExpandNotADependency {
                    task: task(),
                    reference: reference.to_string(),
                });
            };
            if declared(&task(), producer.task, &producer.path, &reference.field.0)?
                == Declared::Omitted
            {
                return Err(PlanError::FieldNotDeclared {
                    task: task(),
                    producer: reference.task.0.clone(),
                    field: reference.field.0.clone(),
                });
            }
            return Ok(());
        }
    }
    if let Some(result) = &block.result
        && !block.task.iter().any(|b| &b.name == result)
    {
        return Err(PlanError::ResultNotInBody {
            task: task(),
            result: result.0.clone(),
        });
    }
    if let Some(looping) = &block.looping {
        let again = &looping.again;
        let Some(target) = block.task.iter().find(|b| b.name == again.task) else {
            return Err(PlanError::AgainNotInBody {
                task: task(),
                again: again.task.0.clone(),
            });
        };
        if target.over.is_some() {
            return Err(PlanError::AgainMapped {
                task: task(),
                again: again.task.0.clone(),
            });
        }
        let target_path = format!("{}/{}", task(), target.name);
        crate::plan::ir::check_route::check_field_predicate(&task(), again, target, &target_path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::plan::ir::Declared;
    use crate::plan::ir::block::{every_list, every_task, refuse_blocks};
    use crate::plan::ir::error::PlanError;
    use crate::plan::ir::scope::tests::{
        block, command, decide, looping, mapped, plan, refused, seed, with,
    };

    #[test]
    fn a_block_takes_none_of_the_fields_its_tasks_carry() {
        for (field, value) in [
            ("session", json!("s")),
            ("needs", json!("gpu")),
            ("emits_files", json!(["out.json"])),
            ("timeout", json!("10m")),
            ("revise", json!({"task": "x", "max_rounds": 2})),
            ("history", json!(2)),
            ("repair", json!(1)),
            ("retry", json!(1)),
            ("stage", json!("epilogue")),
        ] {
            let tasks = json!([with(
                block("search", &[], json!([command("x", &[])])),
                json!({ field: value }),
            )]);
            assert_eq!(
                refused(tasks),
                PlanError::BlockField {
                    task: "search".into(),
                    field,
                },
                "{field}"
            );
        }
    }

    #[test]
    fn a_block_refuses_the_fields_of_other_kinds_by_name() {
        for (field, value) in [
            ("command", json!("make")),
            ("model", json!("m")),
            ("harness", json!("claude")),
            ("sandbox", json!("box")),
            ("threshold", json!(0.5)),
            ("template", json!("done")),
            ("k", json!(2)),
            ("decider", json!({"kind": "output", "task": "x"})),
            ("op", json!("measure")),
            ("alias", json!("x")),
            ("bogus", json!(true)),
        ] {
            let task = with(
                block("search", &[], json!([command("x", &[])])),
                json!({ field: value }),
            );
            let plan = json!({"version": 1, "budget": {"usd": 1.0}, "task": [task]}).to_string();
            let error = format!(
                "{:#}",
                crate::plan::ir::Plan::from_json_str(&plan)
                    .expect_err("a block kept a field of another kind")
            );
            assert!(
                error.contains(&format!("unknown field `{field}`")),
                "{field}: {error}"
            );
        }
        let nested = json!({"version": 1, "budget": {"usd": 1.0}, "task": [block(
            "outer",
            &[],
            json!([with(block("inner", &[], json!([command("x", &[])])), json!({"command": "make"}))]),
        )]})
        .to_string();
        let error = format!(
            "{:#}",
            crate::plan::ir::Plan::from_json_str(&nested)
                .expect_err("a nested block kept a field of another kind")
        );
        assert!(error.contains("unknown field `command`"), "{error}");
        let toml = "version = 1\nbudget = { usd = 1.0 }\n[[task]]\nname = \"search\"\nkind = \"block\"\ncommand = \"make\"\n\
                    [[task.task]]\nname = \"x\"\nkind = \"command\"\ncommand = \"true\"\n";
        let error = format!(
            "{:#}",
            crate::plan::ir::Plan::from_toml_str(toml)
                .expect_err("a TOML block kept a field of another kind")
        );
        assert!(error.contains("unknown field `command`"), "{error}");
    }

    #[test]
    fn a_plain_block_needs_a_body_and_declares_no_expansion() {
        assert_eq!(
            refused(json!([{"name": "search", "kind": "block"}])),
            PlanError::BlockWithoutBody {
                task: "search".into()
            }
        );
        for (field, value) in [
            ("emits", json!(["go"])),
            ("commands", json!(["make"])),
            ("prompt", json!("write the body")),
        ] {
            assert_eq!(
                refused(json!([with(
                    block("search", &[], json!([command("x", &[])])),
                    json!({ field: value }),
                )])),
                PlanError::ExpandFieldWithoutExpand {
                    task: "search".into(),
                    field,
                },
                "{field}"
            );
        }
    }

    #[test]
    fn a_block_loops_or_maps_but_not_both() {
        assert_eq!(
            refused(json!([
                seed(),
                with(
                    looping(json!([decide(&[])])),
                    json!({"depends_on": ["seed"], "over": {"task": "seed", "field": "items"}, "max_fanout": 4}),
                ),
            ])),
            PlanError::BlockLoopAndOver {
                task: "search".into()
            }
        );
    }

    #[test]
    fn an_expanding_block_reads_its_body_from_a_declared_field_of_a_dependency() {
        let producer = with(command("plan", &[]), json!({"emits": {"body": "object"}}));
        let expanding = |extra| {
            with(
                json!({
                    "name": "run",
                    "kind": "block",
                    "depends_on": ["plan"],
                    "expand": {"task": "plan", "field": "body"},
                    "result": "verdict",
                    "emits": {"ok": "boolean"},
                    "commands": ["make check"],
                }),
                extra,
            )
        };
        plan(json!([producer.clone(), expanding(json!({}))]))
            .validate()
            .unwrap();
        let cases = [
            (
                json!({"task": [command("x", &[])]}),
                PlanError::ExpandWithBody { task: "run".into() },
            ),
            (
                json!({"loop": {"again": {"task": "x", "field": "go"}}}),
                PlanError::ExpandWithLoopOrOver {
                    task: "run".into(),
                    field: "loop",
                },
            ),
            (
                json!({"over": ["a", "b"]}),
                PlanError::ExpandWithLoopOrOver {
                    task: "run".into(),
                    field: "over",
                },
            ),
            (
                json!({"result": null}),
                PlanError::ExpandIncomplete {
                    task: "run".into(),
                    field: "result",
                },
            ),
            (
                json!({"emits": []}),
                PlanError::ExpandIncomplete {
                    task: "run".into(),
                    field: "emits",
                },
            ),
            (
                json!({"depends_on": []}),
                PlanError::ExpandNotADependency {
                    task: "run".into(),
                    reference: "plan.body".into(),
                },
            ),
            (
                json!({"expand": {"task": "plan", "field": "steps"}}),
                PlanError::FieldNotDeclared {
                    task: "run".into(),
                    producer: "plan".into(),
                    field: "steps".into(),
                },
            ),
        ];
        for (extra, error) in cases {
            assert_eq!(refused(json!([producer.clone(), expanding(extra)])), error);
        }
    }

    #[test]
    fn a_result_and_a_loop_condition_name_a_task_in_the_body() {
        assert_eq!(
            refused(json!([with(
                block("search", &[], json!([command("x", &[])])),
                json!({"result": "y", "catch": [command("y", &[])]}),
            )])),
            PlanError::ResultNotInBody {
                task: "search".into(),
                result: "y".into(),
            }
        );
        assert_eq!(
            refused(json!([looping(json!([command("x", &[])]))])),
            PlanError::AgainNotInBody {
                task: "search".into(),
                again: "decide".into(),
            }
        );
        assert_eq!(
            refused(json!([looping(json!([
                with(command("list", &[]), json!({"emits": {"items": "list"}})),
                with(
                    decide(&["list"]),
                    json!({"over": {"task": "list", "field": "items"}, "max_fanout": 2}),
                ),
            ]))])),
            PlanError::AgainMapped {
                task: "search".into(),
                again: "decide".into(),
            }
        );
        assert_eq!(
            refused(json!([looping(json!([with(
                command("decide", &[]),
                json!({"emits": {"go": "string"}}),
            )]))])),
            PlanError::PredicateType {
                task: "search".into(),
                predicate: "decide.go".into(),
                declared: Box::new(crucible_contract::emits::FieldType::String),
                why: "a predicate without values holds on true, so its field must be a boolean"
                    .into(),
            }
        );
        plan(json!([looping(json!([decide(&[])]))]))
            .validate()
            .unwrap();
    }

    #[test]
    fn a_block_declares_what_its_result_declares() {
        let body = json!([decide(&[])]);
        let gated = with(
            command("tip", &["search"]),
            json!({"when": {"task": "search", "field": "go"}}),
        );
        assert_eq!(
            refused(json!([block("search", &[], body.clone()), gated.clone()])),
            PlanError::BlockFieldNoResult {
                task: "tip".into(),
                block: "search".into(),
                field: "go".into(),
            }
        );
        let valid = plan(json!([
            with(block("search", &[], body), json!({"result": "decide"})),
            gated,
        ]))
        .validate()
        .unwrap();
        let search = valid.by_template("search").unwrap();
        assert_eq!(
            search.effective_emits().unwrap().field("go"),
            Declared::Typed(&crucible_contract::emits::FieldType::Boolean)
        );
        assert!(search.effective_files().is_empty());
        assert_eq!(
            search
                .block()
                .unwrap()
                .result_task()
                .map(|t| t.name.as_str()),
            Some("decide")
        );
    }

    #[test]
    fn a_block_spends_when_any_task_in_it_spends() {
        let commands = plan(json!([block("b", &[], json!([command("x", &[])]))]));
        assert!(!commands.tasks[0].task.spends());
        let agents = plan(json!([with(
            block("b", &[], json!([command("x", &[])])),
            json!({"catch": [{"name": "y", "kind": "agent", "prompt": "go"}]}),
        )]));
        assert!(agents.tasks[0].task.spends());
        assert_eq!(agents.tasks[0].task.label(), "block");
    }

    #[test]
    fn every_list_and_every_task_reach_every_depth() {
        let p = plan(json!([
            seed(),
            mapped(
                "each",
                json!([block("inner", &[], json!([command("x", &[])]))])
            ),
        ]));
        let lists: Vec<String> = every_list(&p.tasks).into_iter().map(|(p, _)| p).collect();
        assert_eq!(lists, ["", "each/", "each/inner/"]);
        let tasks: Vec<String> = every_task(&p.tasks).into_iter().map(|(p, _)| p).collect();
        assert_eq!(tasks, ["seed", "each", "each/inner", "each/inner/x"]);
        assert_eq!(
            refuse_blocks(&p.tasks),
            Err(PlanError::BlockOutsidePlaybook {
                task: "each".into()
            })
        );
        assert_eq!(refuse_blocks(&plan(json!([seed()])).tasks), Ok(()));
    }
}
