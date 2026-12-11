//! How the first stop of a run without blocks holds against the stops that come after it.

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::{ScriptRunner, agent, any_substrate, execute, task, valid};
use crate::plan::exec::{ExecCfg, PlanExit};
use crate::plan::ir::{Stage, Task, TaskName};
use crate::plan::machine::BlockedReason;
use crucible_contract::session::TaskStatus;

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
    let out = execute(
        &plan,
        &any_substrate(),
        ExecCfg::default(),
        &mut r,
        |_, _| {},
    );
    assert_eq!(out.exit, PlanExit::BudgetExceeded);
    assert!(!out.valid);
    let dispatched: Vec<&str> = r.dispatched.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(dispatched, ["explore", "measure"]);
    assert_eq!(
        out.results[&TaskName::from("refine")].blocked,
        Some(BlockedReason::BudgetCeiling)
    );
    assert_eq!(
        out.results[&TaskName::from("measure")].status,
        TaskStatus::Pass
    );
}

#[test]
fn a_ceiling_reached_after_a_short_circuit_does_not_change_how_the_run_ended() {
    let spending_epilogue = |name: &str| Task {
        stage: Stage::Epilogue,
        ..agent(name, &[], "any", true)
    };
    let plan = valid(
        vec![
            task("check", &[], "any", true),
            agent("explore", &["check"], "any", true),
            spending_epilogue("report"),
            spending_epilogue("notify"),
        ],
        0.1,
    );
    let mut r = ScriptRunner::new();
    r.on("check", 1, || AttemptOutcome::fail("broken"), 0.0);
    r.on("report", 1, || AttemptOutcome::Pass(json!({})), 0.5);
    let out = execute(
        &plan,
        &any_substrate(),
        ExecCfg::default(),
        &mut r,
        |_, _| {},
    );
    assert_eq!(
        out.exit,
        PlanExit::ShortCircuit {
            task: "check".into()
        }
    );
    let dispatched: Vec<&str> = r.dispatched.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(dispatched, ["check", "report"]);
    assert_eq!(
        out.results[&TaskName::from("explore")].blocked,
        Some(BlockedReason::RequiredTaskFailed("check".into()))
    );
    assert_eq!(
        out.results[&TaskName::from("notify")].blocked,
        Some(BlockedReason::BudgetCeiling)
    );
}
