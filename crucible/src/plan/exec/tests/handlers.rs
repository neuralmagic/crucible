//! Catch and ensure on the executor: when each runs, what it reads, and what it never changes.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::deadline::Bound;
use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::block_resume::{cut_after, fold, resume, row};
use crate::plan::exec::tests::frames::{Ran, advisory, broken, emitting, plan_of, run};
use crate::plan::exec::tests::loops::{decide, looping};
use crate::plan::exec::tests::{ScriptRunner, Sleeper, any_substrate, execute};
use crate::plan::exec::{ExecCfg, PlanExit, row_task};
use crate::plan::ir::scope::tests::{agent, block, command, with};
use crate::plan::ir::{OUTCOME_INPUT, TaskName, ValidPlan};
use crate::plan::machine::BlockedReason;
use crucible_contract::session::{SessionEvent, TaskStatus};

pub(crate) fn handled(task: Value, catch: Value, ensure: Value) -> Value {
    with(task, json!({"catch": catch, "ensure": ensure}))
}

fn isolated(task: Value) -> Value {
    with(task, json!({"isolation": "worktree"}))
}

fn epilogue(task: Value) -> Value {
    with(task, json!({"stage": "epilogue"}))
}

fn dispatched(r: &ScriptRunner) -> Vec<&str> {
    r.dispatched.iter().map(|(name, _)| name.as_str()).collect()
}

fn outcome(r: &ScriptRunner, task: &str) -> Value {
    r.seen_values[task][&TaskName::reserved(OUTCOME_INPUT)].clone()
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

fn guarded() -> Value {
    handled(
        with(
            block("b", &["seed"], json!([command("a", &["seed"])])),
            json!({"result": "a"}),
        ),
        json!([command("undo", &["seed"])]),
        json!([command("tidy", &[])]),
    )
}

fn failing() -> ScriptRunner {
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, broken, 0.25);
    r.on(
        "b/undo",
        1,
        || AttemptOutcome::Pass(json!({"undone": true})),
        0.5,
    );
    r.on("b/tidy", 1, || AttemptOutcome::Pass(json!({})), 0.125);
    r
}

#[test]
fn catch_runs_after_a_body_that_failed_of_itself_then_ensure_and_the_block_still_fails() {
    let plan = plan_of(10.0, json!([command("seed", &[]), guarded()]));
    let mut r = failing();
    r.outputs.insert("seed".into(), json!({"n": 1}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed", "b/a", "b/undo", "b/tidy"]);
    assert_eq!(ran.names(), ["seed", "b/a", "b/undo", "b/tidy", "b"]);
    let row = &ran.out.results[&TaskName::from("b")];
    assert_eq!(
        row.status,
        TaskStatus::Fail,
        "a passing catch recovers nothing"
    );
    assert_eq!(row.note.as_deref(), Some("required tasks failed: b/a"));
    assert_eq!(
        row.output,
        Some(json!({"why": "measured"})),
        "the body's result, as the handlers found it"
    );
    assert_eq!(row.cost_usd, 0.875, "the row carries its handlers' spend");
    assert!(!ran.out.valid);
    assert_eq!(ran.out.exit, PlanExit::ShortCircuit { task: "b".into() });
    assert_eq!(
        r.seen_values["b/undo"][&TaskName::from("seed")],
        json!({"n": 1}),
        "a handler reads what the block depends on"
    );
    let failed = json!({
        "status": "fail",
        "note": "measured",
        "output": {"why": "measured"},
        "files": false,
    });
    assert_eq!(
        outcome(&r, "b/undo"),
        json!({"status": "fail", "exit": null, "tasks": {"a": failed}})
    );
    assert_eq!(
        outcome(&r, "b/tidy"),
        json!({
            "status": "fail",
            "exit": null,
            "tasks": {
                "a": failed,
                "undo": {"status": "pass", "note": null, "output": {"undone": true}, "files": false},
            },
        })
    );
}

#[test]
fn catch_never_runs_after_a_passing_body_and_ensure_reads_the_pass() {
    let plan = plan_of(10.0, json!([command("seed", &[]), guarded()]));
    let mut r = ScriptRunner::new();
    r.outputs.insert("b/a".into(), json!({"kept": 1}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed", "b/a", "b/tidy"]);
    assert_eq!(ran.names(), ["seed", "b/a", "b/tidy", "b"]);
    assert_eq!(ran.status("b"), Some(TaskStatus::Pass));
    assert_eq!(
        ran.out.results[&TaskName::from("b")].output,
        Some(json!({"kept": 1}))
    );
    assert_eq!(outcome(&r, "b/tidy")["status"], json!("pass"));
    assert_eq!(
        outcome(&r, "b/tidy")["tasks"],
        json!({"a": {"status": "pass", "note": null, "output": {"kept": 1}, "files": false}})
    );
    assert!(ran.out.valid);
}

#[test]
fn a_handler_never_changes_its_blocks_status_or_output_or_the_verdict() {
    let plan = plan_of(
        10.0,
        json!([handled(
            with(
                block("b", &[], json!([command("a", &[])])),
                json!({"result": "a"})
            ),
            json!([]),
            json!([command("first", &[]), command("second", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("b/a".into(), json!({"kept": 1}));
    r.on("b/first", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("b/first"), Some(TaskStatus::Fail));
    assert_eq!(
        ran.status("b/second"),
        Some(TaskStatus::Pass),
        "an ensure task's failure stops no other ensure task"
    );
    let row = &ran.out.results[&TaskName::from("b")];
    assert_eq!(row.status, TaskStatus::Pass);
    assert_eq!(row.output, Some(json!({"kept": 1})));
    assert!(ran.out.valid);
    assert_eq!(ran.out.exit, PlanExit::Completed);
}

#[test]
fn a_required_catch_failure_stops_the_rest_of_catch_but_not_ensure() {
    let plan = plan_of(
        10.0,
        json!([advisory(handled(
            block("b", &[], json!([command("a", &[])])),
            json!([
                command("undo", &[]),
                command("again", &["undo"]),
                command("other", &[])
            ]),
            json!([command("tidy", &[])]),
        ))]),
    );
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, broken, 0.0);
    r.on("b/undo", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["b/a", "b/undo", "b/tidy"]);
    assert_eq!(ran.status("b/again"), Some(TaskStatus::Blocked));
    assert_eq!(
        blocked(&ran, "b/other"),
        Some(BlockedReason::RequiredTaskFailed("b/undo".into()))
    );
    assert_eq!(ran.status("b/tidy"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("b"), Some(TaskStatus::Fail));
}

#[test]
fn an_outer_stop_blocks_the_body_and_skips_catch_while_ensure_still_runs() {
    let inner = handled(
        block(
            "inner",
            &[],
            json!([isolated(command("p", &[])), command("q", &["p"])]),
        ),
        json!([command("undo", &[])]),
        json!([command("tidy", &[])]),
    );
    let plan = plan_of(
        10.0,
        json!([block(
            "outer",
            &[],
            json!([inner, isolated(command("z", &[]))])
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("outer/z", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(r.batches, [["outer/inner/p", "outer/z"]]);
    assert_eq!(
        dispatched(&r),
        ["outer/inner/p", "outer/z", "outer/inner/tidy"]
    );
    assert_eq!(
        blocked(&ran, "outer/inner/q"),
        Some(BlockedReason::RequiredTaskFailed("outer/z".into()))
    );
    assert!(!ran.names().contains(&"outer/inner/undo"));
    assert_eq!(ran.status("outer/inner/tidy"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("outer/inner"), Some(TaskStatus::Fail));
    assert_eq!(outcome(&r, "outer/inner/tidy")["status"], json!("fail"));
    assert_eq!(
        outcome(&r, "outer/inner/tidy")["tasks"]["q"]["status"],
        json!("blocked")
    );
}

#[test]
fn neither_handler_runs_for_a_block_blocked_or_not_taken_before_its_body_began() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(command("probe", &[]), json!({"go": "boolean"})),
            advisory(with(
                handled(
                    block("skipped", &["probe"], json!([command("a", &[])])),
                    json!([command("undo", &[])]),
                    json!([command("tidy", &[])]),
                ),
                json!({"when": {"task": "probe", "field": "go"}}),
            )),
            command("gate", &[]),
            handled(
                block("held", &["gate"], json!([command("a", &[])])),
                json!([command("undo", &[])]),
                json!([command("tidy", &[])]),
            ),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("probe".into(), json!({"go": false}));
    r.on("gate", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["probe", "gate"]);
    assert_eq!(ran.status("skipped"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("held"), Some(TaskStatus::Blocked));
    assert_eq!(ran.names(), ["probe", "skipped", "gate", "held"]);
}

#[test]
fn a_cost_ceiling_skips_catch_and_runs_only_the_ensure_tasks_that_cannot_spend() {
    let plan = plan_of(
        0.15,
        json!([handled(
            block("b", &[], json!([agent("a", &[]), agent("more", &["a"])])),
            json!([command("undo", &[])]),
            json!([command("tidy", &[]), agent("pay", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, || AttemptOutcome::Pass(json!({})), 0.2);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["b/a", "b/tidy"]);
    assert_eq!(blocked(&ran, "b/more"), Some(BlockedReason::BudgetCeiling));
    assert!(
        !ran.names().contains(&"b/undo"),
        "a body stopped run-wide gets no catch"
    );
    assert_eq!(ran.status("b/tidy"), Some(TaskStatus::Pass));
    assert_eq!(blocked(&ran, "b/pay"), Some(BlockedReason::BudgetCeiling));
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
    assert_eq!(
        outcome(&r, "b/tidy"),
        json!({
            "status": "fail",
            "exit": "budget",
            "tasks": {
                "a": {"status": "pass", "note": null, "output": {}, "files": false},
                "more": {"status": "blocked", "note": "budget ceiling reached", "output": null, "files": false},
            },
        })
    );
}

#[test]
fn a_run_wide_stop_after_a_body_failed_of_itself_blocks_every_catch_task() {
    let plan = plan_of(
        0.15,
        json!([handled(
            block("b", &[], json!([agent("a", &[])])),
            json!([command("undo", &[])]),
            json!([command("tidy", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, broken, 0.2);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["b/a", "b/tidy"]);
    assert_eq!(
        blocked(&ran, "b/undo"),
        Some(BlockedReason::BudgetCeiling),
        "a catch task that cannot spend is blocked all the same"
    );
    assert_eq!(ran.status("b/tidy"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
}

#[test]
fn after_the_wall_clock_ceiling_only_ensure_tasks_that_cannot_spend_run_under_the_grace() {
    let plan = plan_of(
        10.0,
        json!([
            handled(
                block("b", &[], json!([command("long", &[])])),
                json!([command("undo", &[])]),
                json!([
                    command("tidy", &[]),
                    agent("pay", &[]),
                    block("nested", &[], json!([command("x", &[])])),
                ]),
            ),
            epilogue(command("report", &[])),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on(
        "b/long",
        1,
        || {
            std::thread::sleep(Duration::from_millis(300));
            AttemptOutcome::fail("gave up")
        },
        0.0,
    );
    let cfg = ExecCfg {
        wall_clock: Some(Duration::from_millis(200)),
        ..ExecCfg::default()
    };
    let ran = run(&plan, cfg, &mut r);
    assert_eq!(dispatched(&r), ["b/long", "b/tidy"]);
    for path in ["b/undo", "b/pay", "b/nested", "report"] {
        assert_eq!(
            blocked(&ran, path),
            Some(BlockedReason::WallClockCeiling),
            "{path}"
        );
    }
    assert_eq!(ran.status("b/tidy"), Some(TaskStatus::Pass));
    assert_eq!(
        r.deadlines
            .iter()
            .find(|(task, _)| task == "b/tidy")
            .and_then(|(_, d)| d.map(|d| d.bound)),
        Some(Bound::Grace {
            ceiling: Duration::from_millis(200),
            grace: crate::duration::EnsureGrace::DEFAULT.get(),
        })
    );
    assert_eq!(
        ran.out.exit,
        PlanExit::TimeExceeded,
        "the grace changes no exit"
    );
    assert_eq!(outcome(&r, "b/tidy")["exit"], json!("budget"));
}

#[test]
fn an_ensure_attempt_in_flight_at_the_ceiling_runs_on_and_is_cut_when_the_grace_runs_out() {
    let plan = plan_of(
        10.0,
        json!([handled(
            block("b", &[], json!([command("a", &[])])),
            json!([]),
            json!([command("slow", &[])]),
        )]),
    );
    let mut r = Sleeper::new(&[("b/slow", Duration::from_secs(30))]);
    let cfg = ExecCfg {
        wall_clock: Some(Duration::from_millis(100)),
        ensure_grace: Duration::from_millis(200),
        ..ExecCfg::default()
    };
    let started = Instant::now();
    let mut slow = None;
    let out = execute(&plan, &any_substrate(), cfg, &mut r, |t, result| {
        if t.name.as_str() == "b/slow" {
            slow = Some(result.clone());
        }
    });
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(300), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(r.dispatched, ["b/a", "b/slow"]);
    let slow = slow.expect("the ensure task settled");
    assert_eq!(slow.status, TaskStatus::Fail);
    assert_eq!(
        slow.note.as_deref(),
        Some("timed out: the 0.2s ensure grace after the run's 0.1s wall-clock ceiling ran out")
    );
    assert_eq!(out.results[&TaskName::from("b")].status, TaskStatus::Pass);
    assert_eq!(out.exit, PlanExit::TimeExceeded);
    assert!(!out.valid, "the verdict is the wall-clock ceiling's");
}

#[test]
fn an_ensure_task_the_grace_ran_out_before_is_blocked_on_the_wall_clock() {
    let plan = plan_of(
        10.0,
        json!([handled(
            block("b", &[], json!([command("long", &[])])),
            json!([]),
            json!([command("slow", &[]), command("after", &["slow"])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on(
        "b/long",
        1,
        || {
            std::thread::sleep(Duration::from_millis(200));
            AttemptOutcome::Pass(json!({}))
        },
        0.0,
    );
    r.on(
        "b/slow",
        1,
        || {
            std::thread::sleep(Duration::from_millis(300));
            AttemptOutcome::Pass(json!({}))
        },
        0.0,
    );
    let cfg = ExecCfg {
        wall_clock: Some(Duration::from_millis(150)),
        ensure_grace: Duration::from_millis(150),
        ..ExecCfg::default()
    };
    let ran = run(&plan, cfg, &mut r);
    assert_eq!(dispatched(&r), ["b/long", "b/slow"]);
    assert_eq!(ran.status("b/slow"), Some(TaskStatus::Pass));
    assert_eq!(
        blocked(&ran, "b/after"),
        Some(BlockedReason::WallClockCeiling)
    );

    let mut r = ScriptRunner::new();
    r.on(
        "b/long",
        1,
        || {
            std::thread::sleep(Duration::from_millis(200));
            AttemptOutcome::Pass(json!({}))
        },
        0.0,
    );
    let cfg = ExecCfg {
        wall_clock: Some(Duration::from_millis(150)),
        ensure_grace: Duration::ZERO,
        ..ExecCfg::default()
    };
    let ran = run(&plan, cfg, &mut r);
    assert_eq!(dispatched(&r), ["b/long"], "a zero grace runs nothing");
    assert_eq!(
        blocked(&ran, "b/slow"),
        Some(BlockedReason::WallClockCeiling)
    );
}

#[test]
fn an_enclosing_early_completion_concludes_the_body_and_ensure_still_runs() {
    let inner = handled(
        block(
            "inner",
            &[],
            json!([isolated(command("p", &[])), command("q", &["p"])]),
        ),
        json!([command("undo", &[])]),
        json!([command("tidy", &[])]),
    );
    let plan = plan_of(
        10.0,
        json!([
            block("outer", &[], json!([inner, isolated(command("done", &[]))])),
            command("tip", &["outer"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert(
        "outer/done".into(),
        json!({"complete": true, "reason": "enough"}),
    );
    let ran = run(
        &plan,
        ExecCfg {
            early_completion: true,
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(
        dispatched(&r),
        ["outer/inner/p", "outer/done", "outer/inner/tidy", "tip"]
    );
    assert!(
        !ran.names().contains(&"outer/inner/q"),
        "no row for what never ran"
    );
    assert!(!ran.names().contains(&"outer/inner/undo"));
    assert_eq!(ran.status("outer/inner"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("outer"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::Completed);
}

#[test]
fn an_inner_ensure_runs_before_the_ensure_of_the_block_around_it() {
    let inner = handled(
        block(
            "inner",
            &[],
            json!([agent("a", &[]), agent("more", &["a"])]),
        ),
        json!([]),
        json!([command("itidy", &[])]),
    );
    let plan = plan_of(
        0.15,
        json!([handled(
            block("outer", &[], json!([inner, agent("after", &["inner"])])),
            json!([]),
            json!([command("otidy", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("outer/inner/a", 1, || AttemptOutcome::Pass(json!({})), 0.2);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "outer/inner/a",
            "outer/inner/more",
            "outer/inner/itidy",
            "outer/inner",
            "outer/after",
            "outer/otidy",
            "outer",
        ]
    );
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
}

#[test]
fn a_mapped_block_runs_its_handlers_once_per_item_after_that_items_frame() {
    let plan = plan_of(
        10.0,
        json!([handled(
            with(
                block("m", &[], json!([command("a", &[])])),
                json!({"over": ["x", "y"]})
            ),
            json!([command("undo", &[])]),
            json!([command("tidy", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("m[y]/a", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "m[x]/a",
            "m[x]/tidy",
            "m[x]",
            "m[y]/a",
            "m[y]/undo",
            "m[y]/tidy",
            "m[y]",
            "m",
        ]
    );
    assert_eq!(ran.status("m[x]"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("m[y]"), Some(TaskStatus::Fail));
    assert_eq!(
        r.seen_values["m[y]/undo"][&TaskName::reserved(crate::plan::ir::ITEM_INPUT)],
        json!("y")
    );
    assert_eq!(outcome(&r, "m[y]/tidy")["status"], json!("fail"));
    assert_eq!(outcome(&r, "m[x]/tidy")["status"], json!("pass"));
}

#[test]
fn a_loops_handlers_run_once_after_its_last_round() {
    let plan = plan_of(
        10.0,
        json!([handled(
            looping(
                "search",
                &[],
                json!([command("work", &[]), decide(&["work"])]),
                json!({"rounds": 3}),
            ),
            json!([]),
            json!([command("teardown", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("search[round-1]/decide".into(), json!({"go": true}));
    r.outputs
        .insert("search[round-2]/decide".into(), json!({"go": false}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "search[round-1]/work",
            "search[round-1]/decide",
            "search[round-1]",
            "search[round-2]/work",
            "search[round-2]/decide",
            "search[round-2]",
            "search/teardown",
            "search",
        ]
    );
    assert_eq!(
        outcome(&r, "search/teardown")["tasks"]["decide"]["output"],
        json!({"go": false}),
        "the entries are the last round's"
    );
    assert!(
        !r.seen_values["search/teardown"]
            .contains_key(&TaskName::reserved(crate::plan::ir::limits::ROUND_INPUT)),
        "a handler runs outside the rounds"
    );
}

#[test]
fn blocks_and_loops_inside_catch_run_as_frames_under_its_path() {
    let plan = plan_of(
        10.0,
        json!([advisory(handled(
            block("b", &[], json!([command("a", &[])])),
            json!([
                block("rollback", &[], json!([command("r1", &[])])),
                looping(
                    "retry",
                    &["rollback"],
                    json!([command("work", &[]), decide(&["work"])]),
                    json!({"rounds": 2}),
                ),
            ]),
            json!([]),
        ))]),
    );
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, broken, 0.0);
    r.outputs
        .insert("b/retry[round-1]/decide".into(), json!({"go": false}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "b/a",
            "b/rollback/r1",
            "b/rollback",
            "b/retry[round-1]/work",
            "b/retry[round-1]/decide",
            "b/retry[round-1]",
            "b/retry",
            "b",
        ]
    );
    assert_eq!(ran.status("b"), Some(TaskStatus::Fail));
    let started: Vec<String> = ran
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, .. } => Some(task),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["b", "b/rollback", "b/retry[round-1]"]);
    for inner in ["b/rollback/r1", "b/retry[round-1]/work"] {
        assert!(
            !r.seen_values[inner].contains_key(&TaskName::reserved(OUTCOME_INPUT)),
            "{inner} is inside a block in catch, so it gets no outcome"
        );
    }
}

#[test]
fn a_handlers_rows_are_journaled_under_the_blocks_path_and_only_the_body_starts_a_frame() {
    let plan = plan_of(10.0, json!([command("seed", &[]), guarded()]));
    let ran = run(&plan, ExecCfg::default(), &mut failing());
    let order: Vec<String> = ran
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, .. } => Some(format!("frame {task}")),
            SessionEvent::TaskStarted { task, .. } => Some(format!("start {task}")),
            SessionEvent::TaskResult { task, .. } => Some(format!("row {task}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            "start seed",
            "row seed",
            "frame b",
            "start b/a",
            "row b/a",
            "start b/undo",
            "row b/undo",
            "start b/tidy",
            "row b/tidy",
            "row b",
        ]
    );
}

#[test]
fn the_epilogue_waits_for_every_ensure_and_reads_root_scope_rows_only() {
    let plan = plan_of(
        10.0,
        json!([
            handled(
                block(
                    "b",
                    &[],
                    json!([isolated(command("p", &[])), command("q", &["p"])]),
                ),
                json!([]),
                json!([command("tidy", &[])]),
            ),
            isolated(command("done", &[])),
            epilogue(command("report", &[])),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("done".into(), json!({"complete": true, "reason": "enough"}));
    let ran = run(
        &plan,
        ExecCfg {
            early_completion: true,
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(dispatched(&r), ["b/p", "done", "b/tidy", "report"]);
    assert_eq!(ran.status("b"), Some(TaskStatus::Pass));
    let tasks = outcome(&r, "report")["tasks"].clone();
    let names: Vec<&String> = tasks.as_object().unwrap().keys().collect();
    assert_eq!(names, ["b", "done"], "a block's entry is its row");
    assert_eq!(
        ran.out.exit,
        PlanExit::CompletedEarly {
            task: "done".into(),
            reason: Some("enough".into())
        }
    );
}

#[test]
fn a_handler_stages_every_reported_tasks_set_whether_it_passed_or_failed() {
    let plan = plan_of(
        10.0,
        json!([handled(
            block(
                "b",
                &[],
                json!([
                    with(command("c", &[]), json!({"emits_files": ["c.json"]})),
                    with(command("a", &["c"]), json!({"emits_files": ["a.json"]})),
                ]),
            ),
            json!([command("undo", &[])]),
            json!([command("tidy", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("b/a", 1, broken, 0.0);
    r.capture_file("b/a", "a.json", b"{}");
    r.capture_file("b/c", "c.json", b"{}");
    r.on("b/undo", 1, || AttemptOutcome::Pass(json!({})), 0.0);
    let captured = r.files();
    let ran = run(
        &plan,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(ran.status("b"), Some(TaskStatus::Fail));
    assert_eq!(r.staged["b/undo"], ["c", "a"]);
    assert_eq!(r.sources["b/undo"], ["b/c", "b/a"]);
    assert_eq!(r.staged["b/tidy"], ["c", "a"]);
    assert_eq!(outcome(&r, "b/undo")["tasks"]["a"]["files"], json!(true));
    assert_eq!(outcome(&r, "b/undo")["tasks"]["a"]["status"], json!("fail"));
}

#[test]
fn row_task_names_handler_rows_under_every_kind_of_block() {
    let plan = plan_of(
        10.0,
        json!([
            handled(
                block("b", &[], json!([command("a", &[])])),
                json!([command("undo", &[])]),
                json!([block("nested", &[], json!([command("x", &[])]))]),
            ),
            handled(
                with(
                    block("m", &[], json!([command("a", &[])])),
                    json!({"over": ["k"]})
                ),
                json!([]),
                json!([command("tidy", &[])]),
            ),
            handled(
                looping(
                    "search",
                    &[],
                    json!([command("work", &[]), decide(&["work"])]),
                    json!({"rounds": 2}),
                ),
                json!([]),
                json!([command("teardown", &[])]),
            ),
        ]),
    );
    let named = |n: &str| row_task(&plan, &TaskName(n.into())).map(|t| t.name.0);
    for name in [
        "b/a",
        "b/undo",
        "b/nested",
        "b/nested/x",
        "m[k]/a",
        "m[k]/tidy",
        "search[round-1]/work",
        "search/teardown",
    ] {
        assert_eq!(named(name).as_deref(), Some(name), "{name}");
    }
    for name in [
        "search/work",
        "search[round-1]/teardown",
        "search[round-3]/work",
        "b/ghost",
        "b/undo/x",
        "m/tidy",
    ] {
        assert_eq!(named(name), None, "{name}");
    }
}

fn stopped_inside() -> ValidPlan {
    plan_of(
        0.15,
        json!([handled(
            block(
                "o",
                &[],
                json!([block(
                    "i",
                    &[],
                    json!([agent("a", &[]), agent("more", &["a"])])
                )])
            ),
            json!([command("undo", &[])]),
            json!([command("tidy", &[])]),
        )]),
    )
}

fn costly() -> ScriptRunner {
    let mut r = ScriptRunner::new();
    r.on("o/i/a", 1, || AttemptOutcome::Pass(json!({})), 0.2);
    r
}

#[test]
fn a_nested_block_that_failed_only_on_a_run_wide_stop_opens_no_catch_around_it() {
    let plan = stopped_inside();
    let mut r = costly();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["o/i/a", "o/tidy"]);
    assert_eq!(ran.status("o/i"), Some(TaskStatus::Fail));
    assert!(!ran.names().contains(&"o/undo"), "{:?}", ran.names());
    assert_eq!(ran.status("o/tidy"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);

    let prior = fold(&cut_after(&ran.log, row("o/i")), &plan);
    let mut r = costly();
    let resumed = resume(&plan, &prior, &mut r, false);
    assert_eq!(dispatched(&r), ["o/tidy"]);
    assert!(
        !resumed.names().contains(&"o/undo"),
        "{:?}",
        resumed.names()
    );
}
