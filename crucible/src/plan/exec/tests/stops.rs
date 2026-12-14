//! How the first stop of a run without blocks holds against the stops that come after it.

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::frames::{dispatched, run};
use crate::plan::exec::tests::{ScriptRunner, agent, task, valid};
use crate::plan::exec::{ExecCfg, PlanExit};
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
