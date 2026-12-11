//! Loops on the executor: rounds, again, prev and round, and what ends a loop.

use serde_json::{Value, json};

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::ScriptRunner;
use crate::plan::exec::tests::frames::{advisory, broken, emitting, plan_of, run};
use crate::plan::exec::{ExecCfg, PlanExit};
use crate::plan::ir::TaskName;
use crate::plan::ir::limits::{PREV_INPUT, ROUND_INPUT};
use crate::plan::ir::scope::tests::{agent, block, command, with};
use crucible_contract::session::{SessionEvent, TaskStatus};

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

pub(crate) fn decide(deps: &[&str]) -> Value {
    emitting(command("decide", deps), json!({"go": "boolean"}))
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
fn a_loop_runs_rounds_while_again_holds_up_to_its_bound() {
    let plan = plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([command("work", &[]), decide(&["work"])]),
                json!({"rounds": 3}),
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    for n in 1..=3 {
        go(&mut r, &format!("search[round-{n}]/decide"), true);
    }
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
            "search[round-3]/work",
            "search[round-3]/decide",
            "search[round-3]",
            "search",
            "tip",
        ]
    );
    let search = &ran.out.results[&TaskName::from("search")];
    assert_eq!(
        search.status,
        TaskStatus::Pass,
        "running out of rounds is no failure"
    );
    assert_eq!(
        search.output,
        Some(json!({"go": true, "at": "search[round-3]/decide"}))
    );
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
    assert!(
        !r.seen_values["tip"].contains_key(&TaskName::reserved(ROUND_INPUT)),
        "a task outside the loop gets no round"
    );
    let started: Vec<String> = ran
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, .. } => Some(task),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        ["search[round-1]", "search[round-2]", "search[round-3]"]
    );
    assert!(ran.out.valid);
}

#[test]
fn a_loop_ends_when_again_stops_holding() {
    let plan = plan_of(
        10.0,
        json!([looping("search", &[], json!([decide(&[])]), json!({}),)]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", false);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "search[round-1]/decide",
            "search[round-1]",
            "search[round-2]/decide",
            "search[round-2]",
            "search",
        ]
    );
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
}

#[test]
fn a_failed_round_ends_the_loop_and_fails_the_block() {
    let plan = plan_of(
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
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search[round-1]"), Some(TaskStatus::Pass));
    assert_eq!(
        ran.status("search[round-2]/decide"),
        Some(TaskStatus::Blocked)
    );
    assert_eq!(ran.status("search[round-2]"), Some(TaskStatus::Fail));
    assert_eq!(
        ran.out.results[&TaskName::from("search[round-2]")]
            .note
            .as_deref(),
        Some("required tasks failed: search[round-2]/work")
    );
    let search = &ran.out.results[&TaskName::from("search")];
    assert_eq!(search.status, TaskStatus::Fail);
    assert_eq!(
        search.note.as_deref(),
        Some("required tasks failed: search[round-2]/work")
    );
    assert!(
        !ran.names()
            .iter()
            .any(|name| name.starts_with("search[round-3]")),
        "no round after a failed one"
    );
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
    let cfg = ExecCfg {
        early_completion: true,
        ..ExecCfg::default()
    };
    let ran = run(&plan, cfg, &mut r);
    assert_eq!(
        ran.names(),
        [
            "search[round-1]/decide",
            "search[round-1]/work",
            "search[round-1]",
            "search",
            "tip",
        ]
    );
    assert_eq!(
        ran.out.exit,
        PlanExit::Completed,
        "the run's outcome is unchanged"
    );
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
            json!({"rounds": 2}),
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
    assert_eq!(
        ran.names(),
        [
            "outer[round-1]/inner[round-1]/probe",
            "outer[round-1]/inner[round-1]",
            "outer[round-1]/inner[round-2]/probe",
            "outer[round-1]/inner[round-2]",
            "outer[round-1]/inner",
            "outer[round-1]/decide",
            "outer[round-1]",
            "outer[round-2]/inner[round-1]/probe",
            "outer[round-2]/inner[round-1]",
            "outer[round-2]/inner[round-2]/probe",
            "outer[round-2]/inner[round-2]",
            "outer[round-2]/inner",
            "outer[round-2]/decide",
            "outer[round-2]",
            "outer",
        ]
    );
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
        ],
        "the inner count restarts"
    );
    assert_eq!(
        probes[2].1, None,
        "the inner loop's first round has no prev, whatever the outer round"
    );
    assert_eq!(
        probes[1].1,
        Some(json!({"more": true, "outer": 1, "inner": 1}))
    );
    let decides = rounds_of(&r, "decide");
    assert_eq!(decides[1].0, Some(json!(2)));
    assert_eq!(
        decides[1].1,
        Some(json!({"go": true, "at": "outer[round-1]/decide"}))
    );
}

#[test]
fn a_ceiling_reached_between_rounds_ends_the_loop_and_halts_the_run() {
    let plan = plan_of(
        0.5,
        json!([
            looping(
                "search",
                &[],
                json!([agent("work", &[]), decide(&["work"])]),
                json!({}),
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
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search[round-1]"), Some(TaskStatus::Pass));
    assert!(
        !ran.names()
            .iter()
            .any(|name| name.starts_with("search[round-2]")),
        "the next round does not begin"
    );
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
    assert_eq!(
        ran.status("tip"),
        Some(TaskStatus::Pass),
        "tip cannot spend"
    );
}

#[test]
fn a_duration_bounds_when_the_last_round_may_begin_not_the_round_in_flight() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([decide(&[])]),
            json!({"duration": "1s", "rounds": 5}),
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
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        ["search[round-1]/decide", "search[round-1]", "search"],
        "the round in flight finished and no other began"
    );
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
    assert!(ran.out.valid);

    let roomy = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([decide(&[])]),
            json!({"duration": "1h", "rounds": 2}),
        )]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", true);
    let ran = run(&roomy, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search[round-2]"), Some(TaskStatus::Pass));
}

#[test]
fn a_round_stages_the_round_befores_files_under_prev() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([
                command("work", &[]),
                with(decide(&["work"]), json!({"emits_files": ["notes.md"]})),
            ]),
            json!({"rounds": 2}),
        )]),
    );
    let mut r = ScriptRunner::new();
    go(&mut r, "search[round-1]/decide", true);
    go(&mut r, "search[round-2]/decide", true);
    let captured = r.files();
    run(
        &plan,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert!(r.staged["search[round-1]/work"].is_empty());
    assert_eq!(r.staged["search[round-2]/work"], [PREV_INPUT]);
    assert_eq!(
        r.sources["search[round-2]/work"],
        ["search[round-1]/decide"]
    );
}

#[test]
fn an_exhausted_cost_ceiling_leaves_a_loop_that_cannot_spend_running() {
    let plan = plan_of(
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
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.out.exit,
        PlanExit::Completed,
        "nothing the ceiling stops was left"
    );
    assert_eq!(ran.status("search[round-2]"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
}

#[test]
fn a_revise_loop_in_a_round_is_staged_the_round_befores_files_under_prev() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([
                command("draft", &[]),
                with(
                    command("check", &["draft"]),
                    json!({"revise": {"task": "draft", "max_rounds": 2}}),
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
    let ran = run(
        &plan,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(ran.status("search[round-2]/draft"), Some(TaskStatus::Pass));
    assert!(r.staged["search[round-1]/draft"].is_empty());
    for task in ["draft", "check"] {
        let run = format!("search[round-2]/{task}");
        assert_eq!(r.staged[&run], [PREV_INPUT], "{run}");
        assert_eq!(r.sources[&run], ["search[round-1]/decide"], "{run}");
        assert_eq!(
            r.seen_values[&run][&TaskName::reserved(PREV_INPUT)],
            json!({"go": true, "at": "search[round-1]/decide"}),
            "{run}"
        );
    }
}

#[test]
fn a_loop_whose_result_is_a_block_stages_that_blocks_result_under_prev() {
    let plan = plan_of(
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
                            json!([with(command("b", &[]), json!({"emits_files": ["b.json"]}))]),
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
        &plan,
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

#[test]
fn again_never_holds_on_a_task_that_did_not_pass() {
    let plan = plan_of(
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
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "search[round-1]/work",
            "search[round-1]/decide",
            "search[round-1]",
            "search",
        ]
    );
    assert_eq!(ran.status("search[round-1]/decide"), Some(TaskStatus::Fail));
}

fn failing_go() -> AttemptOutcome {
    AttemptOutcome::Fail {
        note: "measured".into(),
        output: Some(json!({"go": true})),
    }
}
