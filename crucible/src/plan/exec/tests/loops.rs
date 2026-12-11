//! Loops on the executor: rounds, again, prev and round, and what ends a loop.

use serde_json::{Value, json};

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::frames::{advisory, broken, emitting, failing_go, plan_of, run};
use crate::plan::exec::tests::{ScriptRunner, completing_cfg};
use crate::plan::exec::{ExecCfg, PlanExit};
use crate::plan::ir::TaskName;
use crate::plan::ir::limits::{PREV_INPUT, ROUND_INPUT};
use crate::plan::ir::scope::tests::{agent, block, command, decide, with};
use crucible_contract::session::TaskStatus;

pub(crate) fn looping(name: &str, deps: &[&str], body: Value, bounds: Value) -> Value {
    let mut spec = json!({"again": {"task": "decide", "field": "go"}});
    if let (Some(spec), Value::Object(bounds)) = (spec.as_object_mut(), bounds) {
        spec.extend(bounds);
    }
    with(
        block(name, deps, body),
        json!({"loop": spec, "result": "decide"}),
    )
}

fn go(r: &mut ScriptRunner, path: &str, go: bool) {
    r.outputs.insert(path.into(), json!({"go": go, "at": path}));
}

fn rounds_of(r: &ScriptRunner, task: &str) -> Vec<(Option<Value>, Option<Value>)> {
    r.runs
        .iter()
        .filter(|(name, _)| name.ends_with(&format!("/{task}")))
        .map(|(_, inputs)| {
            (
                inputs.get(&TaskName::reserved(ROUND_INPUT)).cloned(),
                inputs.get(&TaskName::reserved(PREV_INPUT)).cloned(),
            )
        })
        .collect()
}

#[test]
fn a_loop_runs_rounds_with_round_and_prev_up_to_its_bound_or_until_again_stops() {
    let bounded = plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([command("work", &[]), decide(&["work"])]),
                json!({"rounds": 3})
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    for n in 1..=3 {
        go(&mut r, &format!("search[round-{n}]/decide"), true);
    }
    let ran = run(&bounded, ExecCfg::default(), &mut r);
    assert_eq!(ran.row("search").status, TaskStatus::Pass);
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("search")],
        json!({"go": true, "at": "search[round-3]/decide"})
    );
    assert_eq!(
        rounds_of(&r, "work"),
        [
            (Some(json!(1)), None),
            (
                Some(json!(2)),
                Some(json!({"go": true, "at": "search[round-1]/decide"}))
            ),
            (
                Some(json!(3)),
                Some(json!({"go": true, "at": "search[round-2]/decide"}))
            ),
        ]
    );
    assert!(!r.seen_values["tip"].contains_key(&TaskName::reserved(ROUND_INPUT)));
    assert_eq!(
        ran.frames_started(),
        ["search[round-1]", "search[round-2]", "search[round-3]"]
    );

    let unbounded = plan_of(
        10.0,
        json!([looping("search", &[], json!([decide(&[])]), json!({}))]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", false);
    let ran = run(&unbounded, ExecCfg::default(), &mut r);
    assert_eq!(ran.frames_started(), ["search[round-1]", "search[round-2]"]);
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
}

#[test]
fn a_failed_round_or_failing_again_task_ends_the_loop() {
    let req = plan_of(
        10.0,
        json!([advisory(looping(
            "search",
            &[],
            json!([command("work", &[]), decide(&["work"])]),
            json!({"rounds": 5}),
        ))]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    r.on("search[round-2]/work", 1, broken, 0.0);
    let ran = run(&req, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.status("search[round-2]/decide"),
        Some(TaskStatus::Blocked)
    );
    assert_eq!(ran.row("search").status, TaskStatus::Fail);
    assert_eq!(
        ran.row("search").note.as_deref(),
        Some("required tasks failed: search[round-2]/work")
    );
    assert!(
        !ran.names()
            .iter()
            .any(|name| name.starts_with("search[round-3]"))
    );

    let adv = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([command("work", &[]), advisory(decide(&["work"]))]),
            json!({"rounds": 3}),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("search[round-1]/decide", 1, failing_go, 0.0);
    let ran = run(&adv, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "search[round-1]/work",
            "search[round-1]/decide",
            "search[round-1]",
            "search"
        ]
    );
    assert_eq!(ran.status("search[round-1]/decide"), Some(TaskStatus::Fail));
}

#[test]
fn an_early_completion_ends_the_loop_with_its_round() {
    let plan = plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([
                    decide(&[]),
                    command("work", &["decide"]),
                    command("after", &["work"])
                ]),
                json!({"rounds": 4}),
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    r.on(
        "search[round-1]/work",
        1,
        || AttemptOutcome::Pass(json!({"complete": true})),
        0.0,
    );
    let ran = run(&plan, completing_cfg(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "search[round-1]/decide",
            "search[round-1]/work",
            "search[round-1]",
            "search",
            "tip"
        ]
    );
    assert_eq!(ran.out.exit, PlanExit::Completed);
}

#[test]
fn a_loop_nested_in_a_loop_restarts_its_round_count_each_outer_round() {
    let inner = with(
        block(
            "inner",
            &[],
            json!([emitting(command("probe", &[]), json!({"more": "boolean"}))]),
        ),
        json!({"loop": {"again": {"task": "probe", "field": "more"}, "rounds": 2}, "result": "probe"}),
    );
    let plan = plan_of(
        10.0,
        json!([looping(
            "outer",
            &[],
            json!([inner, decide(&["inner"])]),
            json!({"rounds": 2})
        )]),
    );
    let mut r = ScriptRunner::new();
    for outer in 1..=2 {
        for inner in 1..=2 {
            r.outputs.insert(
                format!("outer[round-{outer}]/inner[round-{inner}]/probe"),
                json!({"more": true, "outer": outer, "inner": inner}),
            );
        }
        go(&mut r, &format!("outer[round-{outer}]/decide"), true);
    }
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert!(ran.out.valid);
    let probes = rounds_of(&r, "probe");
    assert_eq!(
        probes
            .iter()
            .map(|(round, _)| round.clone())
            .collect::<Vec<_>>(),
        [
            Some(json!(1)),
            Some(json!(2)),
            Some(json!(1)),
            Some(json!(2))
        ]
    );
    assert_eq!(probes[2].1, None);
    assert_eq!(
        probes[1].1,
        Some(json!({"more": true, "outer": 1, "inner": 1}))
    );
    let decides = rounds_of(&r, "decide");
    assert_eq!(
        decides[1],
        (
            Some(json!(2)),
            Some(json!({"go": true, "at": "outer[round-1]/decide"}))
        )
    );
}

#[test]
fn a_cost_ceiling_stops_a_spending_loop_between_rounds_and_spares_a_non_spending_one() {
    let spending = plan_of(
        0.5,
        json!([
            looping(
                "search",
                &[],
                json!([agent("work", &[]), decide(&["work"])]),
                json!({})
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on(
        "search[round-1]/work",
        1,
        || AttemptOutcome::Pass(json!({})),
        0.5,
    );
    go(&mut r, "search[round-1]/decide", true);
    let ran = run(&spending, ExecCfg::default(), &mut r);
    assert!(
        !ran.names()
            .iter()
            .any(|name| name.starts_with("search[round-2]"))
    );
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
    assert_eq!(ran.status("tip"), Some(TaskStatus::Pass));

    let free = plan_of(
        0.5,
        json!([
            agent("spend", &[]),
            looping(
                "search",
                &["spend"],
                json!([decide(&[])]),
                json!({"rounds": 2})
            ),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("spend", 1, || AttemptOutcome::Pass(json!({})), 0.5);
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", true);
    let ran = run(&free, ExecCfg::default(), &mut r);
    assert_eq!(ran.out.exit, PlanExit::Completed);
    assert_eq!(ran.status("search[round-2]"), Some(TaskStatus::Pass));
}

#[test]
fn a_duration_bounds_when_the_last_round_may_begin_not_the_round_in_flight() {
    let tight = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([decide(&[])]),
            json!({"duration": "1s", "rounds": 5})
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on(
        "search[round-1]/decide",
        1,
        || {
            std::thread::sleep(std::time::Duration::from_millis(1100));
            AttemptOutcome::Pass(json!({"go": true}))
        },
        0.0,
    );
    let ran = run(&tight, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        ["search[round-1]/decide", "search[round-1]", "search"]
    );
    assert!(ran.out.valid);

    let roomy = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([decide(&[])]),
            json!({"duration": "1h", "rounds": 2})
        )]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", true);
    assert_eq!(
        run(&roomy, ExecCfg::default(), &mut r).status("search[round-2]"),
        Some(TaskStatus::Pass)
    );
}

#[test]
fn prev_stages_files_into_a_nested_revise_loop_and_from_a_nested_block_result() {
    let revise = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([
                command("draft", &[]),
                with(
                    command("check", &["draft"]),
                    json!({"revise": {"task": "draft", "max_rounds": 2}})
                ),
                with(decide(&["check"]), json!({"emits_files": ["notes.md"]})),
            ]),
            json!({"rounds": 2}),
        )]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", true);
    let captured = r.files();
    run(
        &revise,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert!(r.staged["search[round-1]/draft"].is_empty());
    for task in ["draft", "check"] {
        let key = format!("search[round-2]/{task}");
        assert_eq!(r.staged[&key], [PREV_INPUT], "{key}");
        assert_eq!(r.sources[&key], ["search[round-1]/decide"], "{key}");
    }

    let nested = plan_of(
        10.0,
        json!([with(
            looping(
                "search",
                &[],
                json!([
                    with(
                        block(
                            "inner",
                            &[],
                            json!([with(command("b", &[]), json!({"emits_files": ["b.json"]}))])
                        ),
                        json!({"result": "b"}),
                    ),
                    decide(&["inner"]),
                ]),
                json!({"rounds": 2}),
            ),
            json!({"result": "inner"}),
        )]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    let captured = r.files();
    run(
        &nested,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(r.staged["search[round-2]/inner/b"], [PREV_INPUT]);
    assert_eq!(
        r.sources["search[round-2]/inner/b"],
        ["search[round-1]/inner/b"]
    );
}
