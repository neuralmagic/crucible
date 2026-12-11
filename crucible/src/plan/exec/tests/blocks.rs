//! What the executor does with blocks, field predicates, and a task's own retry allowance.

use serde_json::json;

use crate::plan::attempt::{AttemptOutcome, TransportFailure};
use crate::plan::exec::runnable::{runnable_paths, runnable_set, truncated_at};
use crate::plan::exec::tests::{ScriptRunner, any_substrate, execute, task, valid};
use crate::plan::exec::{ExecCfg, PlanExit, Substrate};
use crate::plan::ir::block::Block;
use crate::plan::ir::predicate::{FieldPredicate, PredValue, Predicate};
use crate::plan::ir::{OutputField, Task, TaskKind, TaskName};
use crucible_contract::TransportCause;
use crucible_contract::session::TaskStatus;

fn block(name: &str, deps: &[&str], required: bool, body: Vec<Task>) -> Task {
    Task {
        task: TaskKind::Block(Block {
            task: body,
            ..Block::default()
        }),
        ..task(name, deps, "any", required)
    }
}

fn gated(name: &str, source: &str, is: Vec<PredValue>) -> Task {
    Task {
        when: Some(Predicate::Field(FieldPredicate {
            task: source.into(),
            field: OutputField("go".into()),
            is,
        })),
        ..task(name, &[source], "any", false)
    }
}

#[test]
fn runnability_follows_dependencies_into_and_out_of_blocks() {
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
    let paths = runnable_paths(&plan, &any_substrate());
    assert_eq!(
        paths.into_iter().collect::<Vec<_>>(),
        ["free", "free/c"],
        "nothing under a block runs when the block cannot"
    );
    let gpu = Substrate {
        caps: ["fp8-tc".to_owned()].into(),
    };
    assert_eq!(
        runnable_paths(&plan, &gpu).len(),
        6,
        "every task runs once the substrate has the capability"
    );
    assert_eq!(
        runnable_set(&plan, &gpu)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>(),
        [TaskName::from("free"), "search".into(), "seed".into()],
    );
}

#[test]
fn a_required_task_inside_a_required_block_truncates_the_plan() {
    let plan = valid(
        vec![
            task("cpu", &[], "any", true),
            block(
                "search",
                &["cpu"],
                true,
                vec![task("x", &[], "fp8-tc", true)],
            ),
        ],
        10.0,
    );
    let mut r = ScriptRunner::new();
    let out = execute(
        &plan,
        &any_substrate(),
        ExecCfg::default(),
        &mut r,
        |_, _| {},
    );
    assert!(!out.valid);
    assert_eq!(
        out.exit,
        PlanExit::Truncated {
            task: "search/x".into()
        }
    );
    assert!(r.dispatched.is_empty());
    assert!(
        out.results
            .values()
            .all(|t| t.status == TaskStatus::Truncated)
    );
}

#[test]
fn a_task_is_held_only_when_every_block_around_it_is_required() {
    let advisory = valid(
        vec![block(
            "search",
            &[],
            false,
            vec![task("x", &[], "fp8-tc", true)],
        )],
        10.0,
    );
    assert_eq!(
        truncated_at(&advisory, &runnable_paths(&advisory, &any_substrate())),
        None
    );
    let optional_inside = valid(
        vec![block(
            "search",
            &[],
            true,
            vec![task("x", &[], "fp8-tc", false)],
        )],
        10.0,
    );
    assert_eq!(
        truncated_at(
            &optional_inside,
            &runnable_paths(&optional_inside, &any_substrate())
        ),
        None
    );
}

#[test]
fn a_block_settles_failed_without_reaching_the_runner() {
    let plan = valid(
        vec![
            block("search", &[], false, vec![task("x", &[], "any", true)]),
            task("tip", &[], "any", true),
        ],
        10.0,
    );
    let mut r = ScriptRunner::new();
    let out = execute(
        &plan,
        &any_substrate(),
        ExecCfg::default(),
        &mut r,
        |_, _| {},
    );
    let search = &out.results[&TaskName::from("search")];
    assert_eq!(search.status, TaskStatus::Fail);
    assert_eq!(search.attempts, 0);
    assert_eq!(
        search.note.as_deref(),
        Some("search is a block, and this engine does not run blocks")
    );
    assert_eq!(r.dispatched, [("tip".to_owned(), 1)]);
}

#[test]
fn a_field_predicate_gates_a_task_on_its_source_output() {
    let plan = valid(
        vec![
            task("probe", &[], "any", true),
            gated("on", "probe", Vec::new()),
            gated("stale", "probe", vec![PredValue::Text("stale".into())]),
            gated("off", "probe", vec![PredValue::Bool(false)]),
        ],
        10.0,
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("probe".into(), json!({"go": true, "state": "ready"}));
    let out = execute(
        &plan,
        &any_substrate(),
        ExecCfg::default(),
        &mut r,
        |_, _| {},
    );
    let status = |name: &str| out.results[&TaskName::from(name)].status;
    assert_eq!(status("on"), TaskStatus::Pass);
    assert_eq!(status("stale"), TaskStatus::NotTaken);
    assert_eq!(status("off"), TaskStatus::NotTaken);
    assert_eq!(
        out.results[&TaskName::from("off")].note.as_deref(),
        Some("probe.go is true")
    );
    assert!(out.valid);
}

#[test]
fn a_task_reruns_transport_failures_up_to_its_own_retry() {
    let blip = || AttemptOutcome::Transport(TransportFailure::new(TransportCause::Other, "blip"));
    let plan = valid(
        vec![
            Task {
                retry: Some(0),
                ..task("once", &[], "any", false)
            },
            Task {
                retry: Some(4),
                ..task("often", &[], "any", false)
            },
        ],
        10.0,
    );
    let mut r = ScriptRunner::new();
    for attempt in 1..=5 {
        r.on("once", attempt, blip, 0.0);
        r.on("often", attempt, blip, 0.0);
    }
    let out = execute(
        &plan,
        &any_substrate(),
        ExecCfg::default(),
        &mut r,
        |_, _| {},
    );
    let once = &out.results[&TaskName::from("once")];
    assert_eq!(once.status, TaskStatus::Transport);
    assert_eq!(
        once.attempts, 1,
        "retry = 0 settles the first transport failure"
    );
    assert_eq!(out.results[&TaskName::from("often")].attempts, 5);
    assert_eq!(
        r.dispatched
            .iter()
            .filter(|(name, _)| name == "often")
            .count(),
        5
    );
}
