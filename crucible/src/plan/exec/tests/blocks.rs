//! What the executor does with block runnability and truncation.

use crate::plan::exec::Substrate;
use crate::plan::exec::runnable::{runnable_paths, runnable_set, truncated_at};
use crate::plan::exec::tests::{any_substrate, task, valid};
use crate::plan::ir::block::Block;
use crate::plan::ir::{Task, TaskKind, TaskName};

fn block(name: &str, deps: &[&str], required: bool, body: Vec<Task>) -> Task {
    Task {
        task: TaskKind::Block(Block {
            task: body,
            ..Block::default()
        }),
        ..task(name, deps, "any", required)
    }
}

#[test]
fn runnability_propagates_through_blocks_and_truncation_requires_every_enclosing_block() {
    let plan = valid(
        vec![
            task("seed", &[], "fp8-tc", false),
            block(
                "search",
                &["seed"],
                false,
                vec![
                    task("a", &["seed"], "any", false),
                    task("b", &["a"], "any", false),
                ],
            ),
            block("free", &[], false, vec![task("c", &[], "any", false)]),
        ],
        10.0,
    );
    assert_eq!(
        runnable_paths(&plan, &any_substrate())
            .into_iter()
            .collect::<Vec<_>>(),
        ["free", "free/c"]
    );
    let gpu = Substrate {
        caps: ["fp8-tc".to_owned()].into(),
    };
    assert_eq!(runnable_paths(&plan, &gpu).len(), 6);
    assert_eq!(
        runnable_set(&plan, &gpu)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>(),
        [TaskName::from("free"), "search".into(), "seed".into()]
    );
    for (outer_req, inner_req) in [(false, true), (true, false)] {
        let p = valid(
            vec![block(
                "search",
                &[],
                outer_req,
                vec![task("x", &[], "fp8-tc", inner_req)],
            )],
            10.0,
        );
        assert_eq!(
            truncated_at(&p, &runnable_paths(&p, &any_substrate())),
            None
        );
    }
}
