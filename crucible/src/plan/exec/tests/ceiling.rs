//! The dispatch ceiling on the executor: what counts, what it stops, and what it exempts.

use std::num::NonZeroU64;

use serde_json::{Value, json};

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::block_resume::{cut_after, dispatched, fold, frame, row};
use crate::plan::exec::tests::frames::{Ran, advisory, broken, emitting, plan_of, run, run_on};
use crate::plan::exec::tests::handlers::handled;
use crate::plan::exec::tests::loops::{decide, looping};
use crate::plan::exec::tests::transient::started;
use crate::plan::exec::tests::{
    Desk, ScriptRunner, answered, human_gated, human_substrate, open, passing_runner,
};
use crate::plan::exec::{ExecCfg, PlanExit, Prior};
use crate::plan::ir::TaskName;
use crate::plan::ir::scope::tests::{agent, block, command, with};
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

fn blocked(ran: &Ran, path: &str) -> Option<BlockedReason> {
    ran.out
        .results
        .get(&TaskName::from(path))
        .and_then(|r| r.blocked.clone())
        .or_else(|| {
            ran.events().into_iter().find_map(|event| match event {
                SessionEvent::TaskResult { task, blocked, .. } if task == path => {
                    blocked.and_then(|b| BlockedReason::from_wire(b, ""))
                }
                _ => None,
            })
        })
}

fn note(ran: &Ran, path: &str) -> String {
    ran.out.results[&TaskName::from(path)]
        .note
        .clone()
        .unwrap_or_default()
}

fn seed() -> Value {
    emitting(command("seed", &[]), json!({"items": "list"}))
}

fn seeded(r: &mut ScriptRunner, items: &[&str]) {
    r.outputs.insert("seed".into(), json!({ "items": items }));
}

fn mapped_command(name: &str) -> Value {
    with(
        command(name, &["seed"]),
        json!({"over": {"task": "seed", "field": "items"}}),
    )
}

fn each(over: Value, body: Value) -> Value {
    with(block("each", &[], body), json!({ "over": over }))
}

#[test]
fn a_loop_with_no_bound_that_cannot_spend_stops_on_the_dispatch_ceiling() {
    let plan = plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([command("work", &[]), decide(&["work"])]),
                json!({}),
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
    assert!(!ran.out.valid);
    assert_eq!(
        ran.out.dispatches, 10,
        "three rounds of three, and a fourth frame"
    );
    assert_eq!(
        dispatched(&r),
        [
            "search[round-1]/work",
            "search[round-1]/decide",
            "search[round-2]/work",
            "search[round-2]/decide",
            "search[round-3]/work",
            "search[round-3]/decide",
        ]
    );
    for path in ["search[round-4]/work", "tip"] {
        assert_eq!(
            blocked(&ran, path),
            Some(BlockedReason::DispatchCeiling),
            "{path}"
        );
    }
    assert_eq!(note(&ran, "tip"), "dispatch ceiling reached");
}

#[test]
fn every_execution_frame_and_engine_settled_task_counts_once_and_nothing_else_does() {
    let plan = plan_of(
        10.0,
        json!([
            seed(),
            with(
                block("b", &["seed"], json!([command("a", &[])])),
                json!({"result": "a"}),
            ),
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
            with(
                command("punt", &["gate"]),
                json!({"when": {"task": "gate", "question": "ok", "is": ["no"]}}),
            ),
            with(
                command("ship", &["gate"]),
                json!({"when": {"task": "gate", "question": "ok", "is": ["yes"]}}),
            ),
            command("flaky", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    seeded(&mut r, &["x", "y"]);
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
    assert_eq!(ran.out.results[&TaskName::from("flaky")].attempts, 2);
    assert_eq!(
        ran.out.dispatches, 10,
        "seed, b's frame, b/a, pick, verdict, gate, ship, two fan items, and flaky once"
    );
    assert_eq!(started(&ran, "flaky"), [(1, false), (2, false)]);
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
    assert_eq!(blocked(&ran, "c"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(blocked(&ran, "d"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(ran.out.dispatches, 2);
}

#[test]
fn a_mapped_task_whose_items_would_pass_the_ceiling_fails_up_front_and_the_run_goes_on() {
    let plan = plan_of(
        10.0,
        json!([
            seed(),
            advisory(mapped_command("fan")),
            command("after", &[])
        ]),
    );
    let mut r = ScriptRunner::new();
    seeded(&mut r, &["x", "y", "z"]);
    let ran = run(&plan, ceiling(3), &mut r);
    assert_eq!(dispatched(&r), ["seed", "after"]);
    assert_eq!(ran.status("fan"), Some(TaskStatus::Fail));
    assert_eq!(
        note(&ran, "fan"),
        "fan has 3 items to run, which would take the run past its dispatch ceiling of 3 (1 \
         dispatched so far)"
    );
    assert!(!ran.names().iter().any(|n| n.starts_with("fan[")));
    assert_eq!(ran.status("after"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::Completed);
    assert_eq!(ran.out.dispatches, 2);
}

#[test]
fn a_mapped_block_whose_items_would_pass_the_ceiling_fails_up_front_and_the_run_goes_on() {
    let plan = plan_of(
        10.0,
        json!([
            advisory(each(json!(["x", "y", "z"]), json!([command("a", &[])]))),
            command("after", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ceiling(2), &mut r);
    assert_eq!(dispatched(&r), ["after"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert_eq!(
        note(&ran, "each"),
        "each has 3 items to run, which would take the run past its dispatch ceiling of 2 (0 \
         dispatched so far)"
    );
    assert_eq!(ran.out.exit, PlanExit::Completed);

    let mut r = ScriptRunner::new();
    let ran = run(&plan, ceiling(4), &mut r);
    assert_eq!(
        dispatched(&r),
        ["each[x]/a"],
        "the check counts the item frames, and the tasks inside them count as they start"
    );
    assert_eq!(
        blocked(&ran, "each[y]/a"),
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
    assert_eq!(
        blocked(&ran, "b/undo"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(
        blocked(&ran, "b/nested"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(ran.status("b"), Some(TaskStatus::Fail));
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(ran.out.dispatches, 5, "an exempt task still counts");
}

#[test]
fn a_resumed_run_counts_what_the_log_began_and_stops_where_the_uncut_run_would() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            {"name": "pick", "kind": "top_k", "k": 1, "direction": "higher", "depends_on": ["seed"]},
            with(
                block("b", &["pick"], json!([command("a", &[]), command("c", &["a"])])),
                json!({"result": "c"}),
            ),
            command("tip", &["b"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let whole = run(&plan, ceiling(10_000), &mut r);
    assert_eq!(whole.out.dispatches, 6);
    let cut = cut_after(&whole.log, row("b/a"));
    let prior: Prior = fold(&cut, &plan);
    assert_eq!(prior.dispatches, 4, "seed, pick, b's frame, b/a");
    let after_frame = fold(&cut_after(&whole.log, frame("b")), &plan);
    assert_eq!(after_frame.dispatches, 3);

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
    assert_eq!(
        blocked(&resumed, "tip"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(resumed.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(resumed.out.dispatches, 5);
}

#[test]
fn a_resumed_run_restores_a_stop_on_the_dispatch_ceiling() {
    let plan = plan_of(10.0, json!([command("a", &[]), command("b", &["a"])]));
    let mut r = ScriptRunner::new();
    let stopped = run(&plan, ceiling(1), &mut r);
    assert_eq!(blocked(&stopped, "b"), Some(BlockedReason::DispatchCeiling));
    let prior = fold(&stopped.log, &plan);
    assert_eq!(prior.dispatches, 1);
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
fn a_human_route_counts_when_it_opens_and_a_resumed_run_counts_its_settled_row() {
    let plan = human_gated(None);
    let desk = Desk::scripted(vec![answered("approve")]);
    let mut r = passing_runner();
    let ran = run_on(
        &plan,
        &human_substrate(),
        ExecCfg {
            decisions: Some(&desk),
            ..ceiling(10_000)
        },
        &mut r,
    );
    assert_eq!(ran.status("gate"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("skip"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.out.dispatches, 4, "plan, gate, side, launch");
    assert_eq!(fold(&ran.log, &plan).dispatches, 4);
    assert_eq!(fold(&cut_after(&ran.log, row("gate")), &plan).dispatches, 2);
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
                json!({"keyed": [{"task": "seed", "field": "notes"}]}),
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

#[test]
fn a_human_route_already_open_settles_on_its_answer_after_the_dispatch_ceiling() {
    let plan = human_gated(None);
    let desk = Desk::scripted(vec![open(), answered("approve")]);
    let mut r = passing_runner();
    let ran = run_on(
        &plan,
        &human_substrate(),
        ExecCfg {
            decisions: Some(&desk),
            ..ceiling(2)
        },
        &mut r,
    );
    assert_eq!(blocked(&ran, "side"), Some(BlockedReason::DispatchCeiling));
    assert_eq!(ran.status("gate"), Some(TaskStatus::Pass));
    assert_eq!(
        blocked(&ran, "launch"),
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
    assert_eq!(ran.out.dispatches, 2);
}
