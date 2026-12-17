//! How the first stop of a run without blocks holds against the stops that come after it.

use std::cell::Cell;

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::frames::{Ran, dispatched, plan_of, run};
use crate::plan::exec::tests::{ScriptRunner, agent, reviewing, task, valid};
use crate::plan::exec::{ExecCfg, PlanExit};
use crate::plan::ir::scope::tests::{command, with};
use crate::plan::ir::{Stage, Task};
use crate::plan::machine::BlockedReason;
use crucible_contract::session::TaskStatus;

#[test]
fn a_stop_signal_dispatches_nothing_and_ends_the_run_stopped() {
    let plan = valid(vec![agent("explore", &[], "any", true)], 10.0);
    let mut r = ScriptRunner::new();
    let stop = || true;
    let ran = run(
        &plan,
        ExecCfg {
            stop: Some(&stop),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(ran.out.exit, PlanExit::Stopped);
    assert_eq!(ran.out.exit.shutdown_token(), "stopped");
    assert!(!ran.out.valid);
    assert!(dispatched(&r).is_empty());
}

#[test]
fn a_required_task_the_cost_ceiling_blocks_leaves_work_that_cannot_spend_running() {
    let plan = valid(
        vec![
            agent("explore", &[], "any", true),
            agent("refine", &[], "any", true),
            task("measure", &[], "any", true),
        ],
        0.1,
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
    assert!(!ran.out.valid);
    assert_eq!(dispatched(&r), ["explore", "measure"]);
    assert_eq!(ran.blocked("refine"), Some(BlockedReason::BudgetCeiling));
    assert_eq!(ran.status("measure"), Some(TaskStatus::Pass));
}

#[test]
fn a_ceiling_reached_after_a_short_circuit_does_not_change_how_the_run_ended() {
    let ep = |name: &str| Task {
        stage: Stage::Epilogue,
        ..agent(name, &[], "any", true)
    };
    let plan = valid(
        vec![
            task("check", &[], "any", true),
            agent("explore", &["check"], "any", true),
            ep("report"),
            ep("notify"),
        ],
        0.1,
    );
    let mut r = ScriptRunner::new();
    r.on("check", 1, || AttemptOutcome::fail("broken"), 0.0);
    r.on("report", 1, || AttemptOutcome::Pass(json!({})), 0.5);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.out.exit,
        PlanExit::ShortCircuit {
            task: "check".into()
        }
    );
    assert_eq!(dispatched(&r), ["check", "report"]);
    assert_eq!(
        ran.blocked("explore"),
        Some(BlockedReason::RequiredTaskFailed("check".into()))
    );
    assert_eq!(ran.blocked("notify"), Some(BlockedReason::BudgetCeiling));
}

thread_local! {
    static STOPPED: Cell<bool> = const { Cell::new(false) };
}

fn pass_then_stop() -> AttemptOutcome {
    STOPPED.set(true);
    AttemptOutcome::Pass(json!({}))
}

fn fail_then_stop() -> AttemptOutcome {
    STOPPED.set(true);
    AttemptOutcome::fail("rejected")
}

fn stoppable(plan: &crate::plan::ir::ValidPlan, r: &mut ScriptRunner) -> Ran {
    STOPPED.set(false);
    let stop = || STOPPED.get();
    run(
        plan,
        ExecCfg {
            stop: Some(&stop),
            ..ExecCfg::default()
        },
        r,
    )
}

#[test]
fn a_fan_out_stopped_between_items_leaves_its_node_unsettled() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            with(
                command("fan", &["seed"]),
                json!({"over": {"task": "seed", "field": "items"}}),
            ),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["a", "b", "c"]}));
    r.on("fan[a]", 1, pass_then_stop, 0.0);
    let ran = stoppable(&plan, &mut r);
    assert_eq!(ran.out.exit, PlanExit::Stopped);
    assert_eq!(dispatched(&r), ["seed", "fan[a]"]);
    assert_eq!(ran.status("fan[a]"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("fan"), None);
}

#[test]
fn a_revise_loop_stopped_before_approval_leaves_its_tasks_unsettled() {
    let rejected: fn() -> AttemptOutcome = || AttemptOutcome::fail("rejected");
    let drafted: fn() -> AttemptOutcome = || AttemptOutcome::Pass(json!({}));
    let cases: [(&[fn() -> AttemptOutcome], &[fn() -> AttemptOutcome], usize); 3] = [
        (&[pass_then_stop], &[], 1),
        (&[drafted], &[fail_then_stop], 2),
        (&[drafted, drafted], &[rejected, fail_then_stop], 4),
    ];
    for (author, review, dispatches) in cases {
        let plan = valid(
            vec![
                task("author", &[], "any", true),
                reviewing("review", &["author"], "author", 2),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.rounds("author", author);
        r.rounds("review", review);
        let ran = stoppable(&plan, &mut r);
        assert_eq!(ran.out.exit, PlanExit::Stopped);
        assert_eq!(dispatched(&r).len(), dispatches);
        assert_eq!(ran.status("author"), None, "{:?}", ran.names());
        assert_eq!(ran.status("review"), None, "{:?}", ran.names());
    }
}

#[test]
fn a_revise_loop_approved_as_the_stop_arrives_settles() {
    let plan = valid(
        vec![
            task("author", &[], "any", true),
            reviewing("review", &["author"], "author", 3),
        ],
        10.0,
    );
    let mut r = ScriptRunner::new();
    r.rounds("review", &[pass_then_stop]);
    let ran = stoppable(&plan, &mut r);
    assert_eq!(ran.out.exit, PlanExit::Stopped);
    assert_eq!(ran.status("author"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("review"), Some(TaskStatus::Pass));
}
