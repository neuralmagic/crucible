//! A block: a task that runs lists of tasks as a scope of its own.

use crate::plan::ir::error::PlanError;
use crate::plan::ir::scope::placed;
use crate::plan::ir::task::Task;
pub use crate::plan::ir::task::{Block, Loop, Section};
use crate::plan::ir::types::Declared;

pub fn every_task(root: &[Task]) -> Vec<(String, &Task)> {
    placed(root).into_iter().map(|p| (p.path, p.task)).collect()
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
    match producer.output_field(field) {
        Some(declared) => Ok(declared),
        None => Err(PlanError::BlockFieldNoResult {
            task: reader.to_owned(),
            block: producer_path.to_owned(),
            field: field.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use crucible_contract::emits::FieldType;
    use serde_json::json;

    use crate::plan::ir::block::{every_task, refuse_blocks};
    use crate::plan::ir::error::PlanError;
    use crate::plan::ir::scope::lists_of;
    use crate::plan::ir::scope::tests::{
        block, command, decide, looping, mapped, plan, refused, seed, with,
    };
    use crate::plan::ir::{Declared, Plan};

    #[test]
    fn a_block_takes_none_of_the_fields_its_tasks_carry() {
        for (field, value) in [
            ("emits", json!(["go"])),
            ("emits", json!({"go": "boolean"})),
            ("session", json!("s")),
            ("needs", json!("gpu")),
            ("emits_files", json!(["out.json"])),
            ("timeout", json!("10m")),
            ("revise", json!({"task": "x", "max_rounds": 2})),
            ("history", json!(2)),
            ("repair", json!(1)),
            ("stage", json!("epilogue")),
        ] {
            let tasks = json!([with(
                block("search", &[], json!([command("x", &[])])),
                json!({ field: value })
            )]);
            assert_eq!(
                refused(tasks),
                PlanError::BlockField {
                    task: "search".into(),
                    field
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
            ("decider", json!({"kind": "output", "task": "x"})),
            ("op", json!("measure")),
            ("prompt", json!("write the body")),
            ("bogus", json!(true)),
        ] {
            let task = with(
                block("search", &[], json!([command("x", &[])])),
                json!({ field: value }),
            );
            let raw = json!({"version": 1, "budget": {"usd": 1.0}, "task": [task]}).to_string();
            let err = format!("{:#}", Plan::from_json_str(&raw).unwrap_err());
            assert!(
                err.contains(&format!("unknown field `{field}`")),
                "{field}: {err}"
            );
        }
        let nested = json!({"version": 1, "budget": {"usd": 1.0}, "task": [block(
            "outer",
            &[],
            json!([with(block("inner", &[], json!([command("x", &[])])), json!({"command": "make"}))]),
        )]})
        .to_string();
        assert!(
            format!("{:#}", Plan::from_json_str(&nested).unwrap_err())
                .contains("unknown field `command`")
        );
        let toml = "version = 1\nbudget = { usd = 1.0 }\n[[task]]\nname = \"search\"\nkind = \"block\"\ncommand = \"make\"\n\
                    [[task.task]]\nname = \"x\"\nkind = \"command\"\ncommand = \"true\"\n";
        assert!(
            format!("{:#}", Plan::from_toml_str(toml).unwrap_err())
                .contains("unknown field `command`")
        );
    }

    #[test]
    fn a_block_validates_its_body_result_and_loop_bounds() {
        assert_eq!(
            refused(json!([{"name": "search", "kind": "block"}])),
            PlanError::BlockWithoutBody {
                task: "search".into()
            }
        );
        assert_eq!(
            refused(json!([{"name": "search", "kind": "block", "task": []}])),
            PlanError::BlockWithoutBody {
                task: "search".into()
            }
        );
        assert_eq!(
            refused(json!([
                seed(),
                with(
                    looping(json!([decide(&[])])),
                    json!({"depends_on": ["seed"], "over": {"task": "seed", "field": "items"}, "max_fanout": 4})
                ),
            ])),
            PlanError::BlockLoopAndOver {
                task: "search".into()
            }
        );
        assert_eq!(
            refused(json!([with(
                block("search", &[], json!([command("x", &[])])),
                json!({"result": "y", "catch": [command("y", &[])]})
            )])),
            PlanError::ResultNotInBody {
                task: "search".into(),
                result: "y".into()
            }
        );
        assert_eq!(
            refused(json!([looping(json!([command("x", &[])]))])),
            PlanError::AgainNotInBody {
                task: "search".into(),
                again: "decide".into()
            }
        );
        assert_eq!(
            refused(json!([looping(json!([
                with(command("list", &[]), json!({"emits": {"items": "list"}})),
                with(
                    decide(&["list"]),
                    json!({"over": {"task": "list", "field": "items"}, "max_fanout": 2})
                ),
            ]))])),
            PlanError::AgainMapped {
                task: "search".into(),
                again: "decide".into()
            }
        );
        assert_eq!(
            refused(json!([looping(json!([with(
                command("decide", &[]),
                json!({"emits": {"go": "string"}})
            )]))])),
            PlanError::PredicateType {
                task: "search".into(),
                predicate: "decide.go".into(),
                declared: Box::new(FieldType::String),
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
                field: "go".into()
            }
        );
        let valid = plan(json!([
            with(block("search", &[], body), json!({"result": "decide"})),
            gated
        ]))
        .validate()
        .unwrap();
        let search = valid.by_template("search").unwrap();
        assert_eq!(
            search.effective_emits().unwrap().field("go"),
            Declared::Typed(&FieldType::Boolean)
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
    fn a_block_spends_and_walks_every_depth() {
        let commands = plan(json!([block("b", &[], json!([command("x", &[])]))]));
        assert!(!commands.tasks[0].task.spends());
        let agents = plan(json!([with(
            block("b", &[], json!([command("x", &[])])),
            json!({"catch": [{"name": "y", "kind": "agent", "prompt": "go"}]}),
        )]));
        assert!(agents.tasks[0].task.spends());
        assert_eq!(agents.tasks[0].task.label(), "block");

        let p = plan(json!([
            seed(),
            mapped(
                "each",
                json!([block("inner", &[], json!([command("x", &[])]))])
            )
        ]));
        let lists: Vec<String> = lists_of(&p.tasks)
            .into_iter()
            .filter(|l| !l.list.is_empty())
            .map(|l| l.block_path)
            .collect();
        assert_eq!(lists, ["", "each", "each/inner"]);
        assert_eq!(
            every_task(&p.tasks)
                .into_iter()
                .map(|(p, _)| p)
                .collect::<Vec<_>>(),
            ["seed", "each", "each/inner", "each/inner/x"]
        );
        assert_eq!(
            refuse_blocks(&p.tasks),
            Err(PlanError::BlockOutsidePlaybook {
                task: "each".into()
            })
        );
        assert_eq!(refuse_blocks(&plan(json!([seed()])).tasks), Ok(()));
    }
    #[test]
    fn exports_reject_unknown_untyped_mapped_and_outside_sources() {
        for (source, extra) in [
            ("missing", json!({})),
            ("value", json!({})),
            (
                "value",
                json!({"emits": {"score": "number"}, "over": ["x"]}),
            ),
            ("cleanup", json!({"emits": {"score": "number"}})),
        ] {
            let error = refused(json!([{
                "name": "bundle", "kind": "block",
                "task": [with(command("value", &[]), extra)],
                "ensure": [with(command("cleanup", &[]), json!({"emits": {"score": "number"}}))],
                "exports": {"score": {"task": source, "field": "score"}}
            }]));
            assert!(matches!(error, PlanError::BlockExport { .. }), "{error:?}");
        }
    }
}
