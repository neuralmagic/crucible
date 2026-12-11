//! Mapped blocks on the executor: item frames, item inputs, narrowing, gates, folds, batching.

use serde_json::{Value, json};

use crate::plan::exec::tests::frames::{Ran, advisory, broken, emitting, plan_of, run};
use crate::plan::exec::tests::loops::{decide, looping};
use crate::plan::exec::tests::{
    Desk, ScriptRunner, answered, human_gated, human_substrate, open, passing_runner, valid,
};
use crate::plan::exec::{ExecCfg, PlanExit, row_task};
use crate::plan::ir::scope::tests::{block, command, with};
use crate::plan::ir::{ITEM_INPUT, Task, TaskName};
use crate::plan::machine::BlockedReason;
use crucible_contract::session::{SessionEvent, TaskStatus};

fn each(over: Value, deps: &[&str], body: Value) -> Value {
    with(block("each", deps, body), json!({ "over": over }))
}

fn producer() -> Value {
    json!({"task": "seed", "field": "items"})
}

fn seed() -> Value {
    emitting(command("seed", &[]), json!({"items": "list"}))
}

fn dispatched(r: &ScriptRunner) -> Vec<&str> {
    r.dispatched.iter().map(|(name, _)| name.as_str()).collect()
}

fn item(r: &ScriptRunner, task: &str) -> Value {
    r.seen_values[task][&TaskName::reserved(ITEM_INPUT)].clone()
}

fn note(ran: &Ran, task: &str) -> Option<String> {
    ran.out.results[&TaskName::from(task)].note.clone()
}

fn frames_started(ran: &Ran) -> Vec<String> {
    ran.events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, .. } => Some(task),
            _ => None,
        })
        .collect()
}

#[test]
fn a_mapped_block_runs_one_frame_per_item_in_list_order_and_folds_them() {
    let plan = plan_of(
        10.0,
        json!([
            with(
                each(
                    json!(["a", "b"]),
                    &[],
                    json!([command("x", &[]), command("y", &["x"])]),
                ),
                json!({"result": "y"}),
            ),
            command("tip", &["each"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("each[a]/y".into(), json!({"n": 1}));
    r.outputs.insert("each[b]/y".into(), json!({"n": 2}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["each[a]/x", "each[a]/y", "each[b]/x", "each[b]/y", "tip"]
    );
    assert_eq!(
        ran.names(),
        [
            "each[a]/x",
            "each[a]/y",
            "each[a]",
            "each[b]/x",
            "each[b]/y",
            "each[b]",
            "each",
            "tip"
        ]
    );
    assert_eq!(frames_started(&ran), ["each[a]", "each[b]"]);
    assert_eq!(item(&r, "each[a]/x"), json!("a"));
    assert_eq!(item(&r, "each[b]/y"), json!("b"));
    assert!(!r.seen_values["tip"].contains_key(&TaskName::reserved(ITEM_INPUT)));
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("each")],
        json!({
            "instances": 2,
            "passed": 2,
            "failed": 0,
            "not_taken": 0,
            "outputs": {"a": {"n": 1}, "b": {"n": 2}},
        })
    );
    let node = &ran.out.results[&TaskName::from("each")];
    assert_eq!(node.status, TaskStatus::Pass);
    assert_eq!(node.fanout.as_ref().map(|f| f.instances), Some(2));
    assert!(ran.out.valid);
    assert_eq!(ran.out.exit, PlanExit::Completed);
}

#[test]
fn a_mapped_block_maps_over_a_producer_list_with_or_without_a_width() {
    let body = json!([command("x", &[])]);
    let unbounded = plan_of(
        10.0,
        json!([seed(), each(producer(), &["seed"], body.clone())]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["p", "q"]}));
    let ran = run(&unbounded, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed", "each[p]/x", "each[q]/x"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));

    let narrow = plan_of(
        10.0,
        json!([
            seed(),
            advisory(with(
                each(producer(), &["seed"], body),
                json!({"max_fanout": 1}),
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["p", "q"]}));
    let ran = run(&narrow, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed"]);
    assert_eq!(ran.names(), ["seed", "each"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert!(
        note(&ran, "each").is_some_and(|n| n.contains("max_fanout is 1")),
        "{:?}",
        note(&ran, "each")
    );
    assert!(frames_started(&ran).is_empty());
}

#[test]
fn an_item_key_with_a_bracket_fails_the_mapped_block_naming_the_item() {
    let plan = plan_of(
        10.0,
        json!([
            seed(),
            advisory(each(producer(), &["seed"], json!([command("x", &[])]))),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["ok", "a[b]"]}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    let why = note(&ran, "each").unwrap();
    assert!(why.contains("\"a[b]\""), "{why}");
    assert!(why.contains("seed.items[1]"), "{why}");
    assert!(frames_started(&ran).is_empty());
}

#[test]
fn a_repeat_runs_items_one_through_n_and_an_empty_list_passes_with_none() {
    let plan = plan_of(
        10.0,
        json!([each(json!({"repeat": 3}), &[], json!([command("x", &[])]))]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["each[1]/x", "each[2]/x", "each[3]/x"]);
    assert_eq!(item(&r, "each[3]/x"), json!("3"));
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));

    let empty = plan_of(
        10.0,
        json!([
            each(json!([]), &[], json!([command("x", &[])])),
            command("tip", &["each"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&empty, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["tip"]);
    assert_eq!(ran.names(), ["each", "tip"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("each")]["instances"],
        json!(0)
    );
    assert!(frames_started(&ran).is_empty());
}

#[test]
fn every_task_reads_the_key_of_its_nearest_enclosing_mapped_block() {
    let plan = plan_of(
        10.0,
        json!([each(
            json!(["a"]),
            &[],
            json!([
                command("plain", &[]),
                with(command("inner", &[]), json!({"over": ["x", "y"]})),
                with(
                    block("deep", &[], json!([command("z", &[])])),
                    json!({"over": ["k"]}),
                ),
                block("mid", &[], json!([command("w", &[])])),
            ]),
        )]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(item(&r, "each[a]/plain"), json!("a"));
    assert_eq!(item(&r, "each[a]/inner[x]"), json!("x"));
    assert_eq!(item(&r, "each[a]/inner[y]"), json!("y"));
    assert_eq!(item(&r, "each[a]/deep[k]/z"), json!("k"));
    assert_eq!(item(&r, "each[a]/mid/w"), json!("a"));
    assert_eq!(ran.status("each[a]/deep"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
}

#[test]
fn a_keyed_field_narrows_to_the_items_entry_and_an_absent_entry_fails_that_item() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(
                command("seed", &[]),
                json!({"items": "list", "notes": "object"})
            ),
            advisory(with(
                each(producer(), &["seed"], json!([command("read", &["seed"])])),
                json!({"keyed": [{"task": "seed", "field": "notes"}]}),
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert(
        "seed".into(),
        json!({"items": ["a", "b"], "notes": {"a": "for a"}}),
    );
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed", "each[a]/read"]);
    assert_eq!(
        r.seen_values["each[a]/read"][&TaskName::from("seed")],
        json!({"items": ["a", "b"], "notes": "for a"})
    );
    assert_eq!(ran.status("each[b]"), Some(TaskStatus::Fail));
    assert_eq!(
        note(&ran, "each[b]").as_deref(),
        Some("keyed seed.notes has no entry for \"b\"")
    );
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert_eq!(
        note(&ran, "each").as_deref(),
        Some("1 of 2 instances failed: b")
    );
    assert!(ran.out.valid);
}

fn aligned_plan(block_extra: Value, body: Value) -> crate::plan::ir::ValidPlan {
    let body: Vec<Value> = match body {
        Value::Array(tasks) => tasks.into_iter().map(advisory).collect(),
        other => vec![advisory(other)],
    };
    plan_of(
        10.0,
        json!([
            seed(),
            advisory(with(
                emitting(command("scan", &["seed"]), json!({"go": "boolean"})),
                json!({"over": producer(), "emits_files": ["s.json"]}),
            )),
            advisory(with(
                each(producer(), &["seed", "scan"], json!(body)),
                block_extra
            )),
        ]),
    )
}

#[test]
fn a_task_in_an_item_frame_reads_the_aligned_dependencys_instance_for_its_item() {
    let plan = aligned_plan(
        json!({}),
        json!([
            command("use", &["scan"]),
            with(command("settle", &["scan"]), json!({"join": "finished"})),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["a", "b"]}));
    r.outputs
        .insert("scan[a]".into(), json!({"go": true, "v": "a"}));
    r.outputs
        .insert("scan[b]".into(), json!({"go": true, "v": "b"}));
    let captured = r.files();
    let ran = run(
        &plan,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert!(ran.out.valid);
    assert_eq!(
        r.seen_values["each[a]/use"][&TaskName::from("scan")],
        json!({"go": true, "v": "a"})
    );
    assert_eq!(
        r.seen_values["each[b]/use"][&TaskName::from("scan")],
        json!({"go": true, "v": "b"})
    );
    assert_eq!(r.staged["each[b]/use"], ["scan[b]"]);
    assert_eq!(r.sources["each[b]/use"], ["scan[b]"]);
    assert_eq!(
        r.seen_values["each[a]/settle"][&TaskName::from("scan")],
        json!({
            "status": "pass",
            "note": null,
            "output": {"go": true, "v": "a"},
            "files": true,
        })
    );
}

#[test]
fn an_item_whose_aligned_dependency_failed_settles_blocked_and_the_rest_run() {
    let plan = aligned_plan(json!({}), json!([command("use", &["scan"])]));
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["a", "b"]}));
    r.outputs.insert("scan[a]".into(), json!({"go": true}));
    r.on("scan[b]", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["seed", "scan[a]", "scan[b]", "each[a]/use"]
    );
    assert_eq!(ran.status("each[b]"), Some(TaskStatus::Blocked));
    assert_eq!(
        ran.out.results[&TaskName::from("each[b]")].blocked,
        Some(BlockedReason::DependencyDidNotPass)
    );
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert!(!frames_started(&ran).contains(&"each[b]".to_owned()));
}

#[test]
fn a_field_predicate_on_a_mapped_producer_gates_each_item_and_each_task_on_its_own_instance() {
    let gated = aligned_plan(
        json!({"when": {"task": "scan", "field": "go"}}),
        json!([command("use", &["scan"])]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["a", "b"]}));
    r.outputs.insert("scan[a]".into(), json!({"go": true}));
    r.outputs.insert("scan[b]".into(), json!({"go": false}));
    let ran = run(&gated, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["seed", "scan[a]", "scan[b]", "each[a]/use"]
    );
    assert_eq!(ran.status("each[b]"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));

    let inner = aligned_plan(
        json!({}),
        json!([with(
            command("use", &["scan"]),
            json!({"when": {"task": "scan", "field": "go"}}),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["a", "b"]}));
    r.outputs.insert("scan[a]".into(), json!({"go": false}));
    r.outputs.insert("scan[b]".into(), json!({"go": true}));
    let ran = run(&inner, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["seed", "scan[a]", "scan[b]", "each[b]/use"]
    );
    assert_eq!(ran.status("each[a]/use"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("each[a]"), Some(TaskStatus::Pass));
}

#[test]
fn isolated_tasks_of_different_item_frames_batch_and_a_serial_task_runs_alone() {
    let iso =
        |name: &str, deps: &[&str]| with(command(name, deps), json!({"isolation": "worktree"}));
    let plan = plan_of(
        10.0,
        json!([
            each(
                json!(["a", "b"]),
                &[],
                json!([iso("i", &[]), command("s", &["i"])]),
            ),
            iso("side", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert!(ran.out.valid);
    assert_eq!(r.batches, [["each[a]/i", "each[b]/i", "side"]]);
    assert_eq!(
        dispatched(&r),
        ["each[a]/i", "each[b]/i", "side", "each[a]/s", "each[b]/s"]
    );
}

#[test]
fn a_parked_human_route_does_not_stall_the_item_frames() {
    let mut tasks = human_gated(None).plan().tasks.clone();
    let mapped: Task = serde_json::from_value(each(
        json!(["a", "b"]),
        &["plan"],
        json!([command("x", &[])]),
    ))
    .unwrap();
    tasks.push(mapped);
    let plan = valid(tasks, 10.0);
    let desk = Desk::scripted(vec![open(), open(), answered("approve")]);
    let mut r = passing_runner();
    let ran = crate::plan::exec::tests::frames::run_on(
        &plan,
        &human_substrate(),
        ExecCfg {
            decisions: Some(&desk),
            ..ExecCfg::default()
        },
        &mut r,
    );
    let order = dispatched(&r);
    let at = |name: &str| order.iter().position(|n| *n == name).unwrap();
    assert!(at("each[b]/x") < at("launch"), "{order:?}");
    assert!(desk.polls.get() > 0);
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("launch"), Some(TaskStatus::Pass));
}

#[test]
fn a_failed_item_fails_the_node_and_an_advisory_block_lets_the_run_go_on() {
    let body = json!([command("x", &[])]);
    let advisory_plan = plan_of(
        10.0,
        json!([
            advisory(each(json!(["a", "b"]), &[], body.clone())),
            command("tip", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("each[a]/x", 1, broken, 0.0);
    let ran = run(&advisory_plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["each[a]/x", "each[b]/x", "tip"]);
    assert_eq!(
        note(&ran, "each[a]").as_deref(),
        Some("required tasks failed: each[a]/x")
    );
    assert_eq!(ran.status("each[b]"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert!(ran.out.valid);
    assert_eq!(ran.out.exit, PlanExit::Completed);

    let required = plan_of(
        10.0,
        json!([each(json!(["a", "b"]), &[], body), command("tip", &[])]),
    );
    let mut r = ScriptRunner::new();
    r.on("each[a]/x", 1, broken, 0.0);
    let ran = run(&required, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["each[a]/x", "each[b]/x"]);
    assert_eq!(ran.status("tip"), Some(TaskStatus::Blocked));
    assert_eq!(
        ran.out.exit,
        PlanExit::ShortCircuit {
            task: "each".into()
        }
    );
    assert!(!ran.out.valid);
}

#[test]
fn an_early_completion_concludes_only_its_own_item() {
    let plan = plan_of(
        10.0,
        json!([
            each(
                json!(["a", "b"]),
                &[],
                json!([command("x", &[]), command("y", &["x"])]),
            ),
            command("tip", &["each"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert(
        "each[a]/x".into(),
        json!({"complete": true, "reason": "done"}),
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
        ["each[a]/x", "each[b]/x", "each[b]/y", "tip"]
    );
    assert_eq!(ran.status("each[a]"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::Completed);
}

#[test]
fn a_loop_runs_inside_each_item_frame() {
    let plan = plan_of(
        10.0,
        json!([each(
            json!(["a", "b"]),
            &[],
            json!([looping(
                "search",
                &[],
                json!([decide(&[])]),
                json!({"rounds": 2})
            )]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("each[a]/search[round-1]/decide".into(), json!({"go": true}));
    r.outputs.insert(
        "each[a]/search[round-2]/decide".into(),
        json!({"go": false}),
    );
    r.outputs.insert(
        "each[b]/search[round-1]/decide".into(),
        json!({"go": false}),
    );
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        [
            "each[a]/search[round-1]/decide",
            "each[a]/search[round-2]/decide",
            "each[b]/search[round-1]/decide",
        ]
    );
    assert_eq!(item(&r, "each[a]/search[round-2]/decide"), json!("a"));
    assert_eq!(ran.status("each[a]/search"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
    let named = |n: &str| row_task(&plan, &TaskName::from(n)).map(|t| t.name.0);
    for name in [
        "each[a]",
        "each[a]/search",
        "each[a]/search[round-2]",
        "each[a]/search[round-2]/decide",
        "each[round-1]/search[round-1]/decide",
    ] {
        assert_eq!(named(name).as_deref(), Some(name), "{name}");
    }
    for name in [
        "each/search",
        "each[a]/search[round-3]/decide",
        "each[a]/search[a]/decide",
    ] {
        assert_eq!(named(name), None, "{name}");
    }
}

#[test]
fn a_mapped_block_runs_inside_each_round_of_a_loop() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([
                each(json!(["a", "b"]), &[], json!([command("x", &[])])),
                decide(&["each"]),
            ]),
            json!({"rounds": 2}),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("search[round-1]/decide".into(), json!({"go": true}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        [
            "search[round-1]/each[a]/x",
            "search[round-1]/each[b]/x",
            "search[round-1]/decide",
            "search[round-2]/each[a]/x",
            "search[round-2]/each[b]/x",
            "search[round-2]/decide",
        ]
    );
    assert_eq!(item(&r, "search[round-2]/each[b]/x"), json!("b"));
    assert_eq!(ran.status("search[round-2]/each"), Some(TaskStatus::Pass));
    let named = |n: &str| row_task(&plan, &TaskName::from(n)).map(|t| t.name.0);
    assert_eq!(
        named("search[round-2]/each[b]/x").as_deref(),
        Some("search[round-2]/each[b]/x")
    );
    assert_eq!(named("search[round-2]/each/x"), None);
}
