//! The dispatch ceiling on the executor: what counts, what it stops, and what it exempts.

use std::num::NonZeroU64;

use serde_json::{Value, json};

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::block_resume::{cut_after, fold, frame, row};
use crate::plan::exec::tests::frames::{
    advisory, broken, dispatched, emitting, plan_of, run, run_on,
};
use crate::plan::exec::tests::handlers::handled;
use crate::plan::exec::tests::loops::looping;
use crate::plan::exec::tests::{
    Desk, ScriptRunner, answered, human_gated, human_substrate, open, passing_runner,
};
use crate::plan::exec::{ExecCfg, PlanExit, Prior};
use crate::plan::ir::scope::tests::{agent, block, command, decide, seed, with};
use crate::plan::machine::BlockedReason;
use crucible_contract::TransportCause;
use crucible_contract::session::{SessionEvent, TaskStatus};

fn ceiling(n: u64) -> ExecCfg<'static> {
    ExecCfg {
        dispatch_ceiling: NonZeroU64::new(n),
        early_completion: true,
        ..ExecCfg::default()
    }
}

fn mapped_command(name: &str) -> Value {
    with(
        command(name, &["seed"]),
        json!({"over": {"task": "seed", "field": "items"}}),
    )
}

#[test]
fn an_unbounded_loop_stops_on_the_dispatch_ceiling() {
    let plan = plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([command("work", &[]), decide(&["work"])]),
                json!({})
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    for n in 1..=4 {
        r.outputs
            .insert(format!("search[round-{n}]/decide"), json!({"go": true}));
    }
    let ran = run(&plan, ceiling(10), &mut r);
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(ran.out.exit.shutdown_token(), "budget");
    assert_eq!(ran.out.dispatches, 10);
    assert_eq!(dispatched(&r).len(), 6);
    assert_eq!(
        ran.blocked("search[round-4]/work"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(ran.blocked("tip"), Some(BlockedReason::DispatchCeiling));
}

#[test]
fn every_execution_frame_and_engine_settled_task_counts_once_and_nothing_else_does() {
    let plan = plan_of(
        10.0,
        json!([
            seed(),
            with(block("b", &["seed"], json!([command("a", &[])])), json!({"result": "a"})),
            {"name": "pick", "kind": "top_k", "k": 1, "direction": "higher", "depends_on": ["b"]},
            {
                "name": "gate",
                "kind": "route",
                "depends_on": ["verdict"],
                "decider": {"kind": "output", "task": "verdict"},
                "questions": {"ok": {"instructions": "Ship?", "type": "noul"}},
            },
            with(command("verdict", &[]), json!({"emits": {"ok": ["yes", "no"]}})),
            mapped_command("fan"),
            with(command("punt", &["gate"]), json!({"when": {"task": "gate", "question": "ok", "is": ["no"]}})),
            with(command("ship", &["gate"]), json!({"when": {"task": "gate", "question": "ok", "is": ["yes"]}})),
            command("flaky", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["x", "y"]}));
    r.outputs.insert("verdict".into(), json!({"ok": "yes"}));
    r.on(
        "flaky",
        1,
        || {
            AttemptOutcome::Transport(crate::plan::attempt::TransportFailure::new(
                TransportCause::Command,
                "connection reset",
            ))
        },
        0.0,
    );
    let ran = run(&plan, ceiling(10_000), &mut r);
    assert!(ran.out.valid, "{:?}", ran.out.exit);
    assert_eq!(ran.status("punt"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.row("flaky").attempts, 2);
    assert_eq!(ran.out.dispatches, 10);
    let starts: Vec<u32> = ran
        .events()
        .into_iter()
        .filter_map(|e| match e {
            SessionEvent::TaskStarted { task, attempt, .. } if task == "flaky" => Some(attempt),
            _ => None,
        })
        .collect();
    assert_eq!(starts, [1, 2]);
}

#[test]
fn a_dispatch_ceiling_at_the_count_holds_the_last_wave_lane_and_halts() {
    let iso = |name: &str| with(command(name, &[]), json!({"isolation": "worktree"}));
    let plan = plan_of(
        10.0,
        json!([iso("a"), iso("b"), iso("c"), command("d", &[])]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ceiling(2), &mut r);
    assert_eq!(r.batches, [["a", "b", "c"]]);
    assert_eq!(dispatched(&r), ["a", "b"]);
    assert_eq!(ran.blocked("c"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(ran.blocked("d"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
}

#[test]
fn mapped_tasks_and_blocks_that_exceed_the_ceiling_fail_up_front_while_the_run_continues() {
    let task_plan = plan_of(
        10.0,
        json!([
            seed(),
            advisory(mapped_command("fan")),
            command("after", &[])
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["x", "y", "z"]}));
    let ran = run(&task_plan, ceiling(3), &mut r);
    assert_eq!(dispatched(&r), ["seed", "after"]);
    assert_eq!(ran.status("fan"), Some(TaskStatus::Fail));
    assert_eq!(ran.out.exit, PlanExit::Completed);
    assert_eq!(ran.out.dispatches, 2);

    let block_plan = plan_of(
        10.0,
        json!([
            advisory(with(
                block("each", &[], json!([command("a", &[])])),
                json!({"over": ["x", "y", "z"]})
            )),
            command("after", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&block_plan, ceiling(2), &mut r);
    assert_eq!(dispatched(&r), ["after"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert_eq!(ran.out.exit, PlanExit::Completed);

    let mut r = ScriptRunner::new();
    let ran = run(&block_plan, ceiling(4), &mut r);
    assert_eq!(dispatched(&r), ["each[x]/a"]);
    assert_eq!(
        ran.blocked("each[y]/a"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
}

#[test]
fn ensure_tasks_and_the_epilogue_run_past_the_dispatch_ceiling_and_nothing_else_does() {
    let plan = plan_of(
        10.0,
        json!([
            handled(
                block("b", &[], json!([command("a", &[])])),
                json!([command("undo", &[])]),
                json!([
                    command("tidy", &[]),
                    agent("pay", &[]),
                    block("nested", &[], json!([command("x", &[])])),
                ]),
            ),
            with(command("report", &[]), json!({"stage": "epilogue"})),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, broken, 0.0);
    let ran = run(&plan, ceiling(2), &mut r);
    assert_eq!(dispatched(&r), ["b/a", "b/tidy", "b/pay", "report"]);
    assert_eq!(ran.blocked("b/undo"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(
        ran.blocked("b/nested"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(ran.out.dispatches, 5);
}

#[test]
fn a_resumed_run_restores_prior_dispatch_counts_and_ceiling_stops() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            {"name": "pick", "kind": "top_k", "k": 1, "direction": "higher", "depends_on": ["seed"]},
            with(block("b", &["pick"], json!([command("a", &[]), command("c", &["a"])])), json!({"result": "c"})),
            command("tip", &["b"]),
        ]),
    );
    let whole = run(&plan, ceiling(10_000), &mut ScriptRunner::new());
    let prior: Prior = fold(&cut_after(&whole.log, row("b/a")), &plan);
    assert_eq!(prior.dispatches, 4);
    assert_eq!(
        fold(&cut_after(&whole.log, frame("b")), &plan).dispatches,
        3
    );

    let mut r = ScriptRunner::new();
    let resumed = run(
        &plan,
        ExecCfg {
            prior: Some(&prior),
            ..ceiling(5)
        },
        &mut r,
    );
    assert_eq!(dispatched(&r), ["b/c"]);
    assert_eq!(resumed.blocked("tip"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(resumed.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(resumed.out.dispatches, 5);

    let stopped = run(&plan, ceiling(1), &mut ScriptRunner::new());
    let prior = fold(&stopped.log, &plan);
    let mut r = ScriptRunner::new();
    let resumed = run(
        &plan,
        ExecCfg {
            prior: Some(&prior),
            ..ceiling(1)
        },
        &mut r,
    );
    assert!(r.dispatched.is_empty());
    assert_eq!(resumed.out.exit, PlanExit::DispatchesExceeded);
}

#[test]
fn a_human_route_counts_when_opened_and_settles_if_already_open_at_the_ceiling() {
    let plan = human_gated(None);
    let desk = Desk::scripted(vec![answered("approve")]);
    let ran = run_on(
        &plan,
        &human_substrate(),
        ExecCfg {
            decisions: Some(&desk),
            ..ceiling(10_000)
        },
        &mut passing_runner(),
    );
    assert_eq!(ran.out.dispatches, 4);
    assert_eq!(fold(&ran.log, &plan).dispatches, 4);
    assert_eq!(fold(&cut_after(&ran.log, row("gate")), &plan).dispatches, 2);

    let desk = Desk::scripted(vec![open(), answered("approve")]);
    let ran = run_on(
        &plan,
        &human_substrate(),
        ExecCfg {
            decisions: Some(&desk),
            ..ceiling(2)
        },
        &mut passing_runner(),
    );
    assert_eq!(ran.blocked("side"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(ran.status("gate"), Some(TaskStatus::Pass));
    assert_eq!(ran.blocked("launch"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
}

#[test]
fn an_item_that_fails_on_its_keyed_entry_before_dispatch_does_not_count() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(
                command("seed", &[]),
                json!({"items": "list", "notes": "object"})
            ),
            advisory(with(
                mapped_command("fan"),
                json!({"keyed": [{"task": "seed", "field": "notes"}]})
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert(
        "seed".into(),
        json!({"items": ["a", "b"], "notes": {"a": "for a"}}),
    );
    let ran = run(&plan, ceiling(10_000), &mut r);
    assert_eq!(dispatched(&r), ["seed", "fan[a]"]);
    assert_eq!(ran.status("fan[b]"), Some(TaskStatus::Fail));
    assert_eq!(ran.out.dispatches, 2);
    assert_eq!(fold(&ran.log, &plan).dispatches, 2);
}
