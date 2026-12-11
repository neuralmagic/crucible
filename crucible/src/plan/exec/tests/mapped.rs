//! Mapped blocks on the executor: item frames, item inputs, narrowing, gates, folds, batching.

use serde_json::{Value, json};

use crate::plan::exec::tests::frames::{
    advisory, broken, dispatched, emitting, plan_of, run, run_on,
};
use crate::plan::exec::tests::loops::looping;
use crate::plan::exec::tests::{
    Desk, ScriptRunner, answered, completing_cfg, human_gated, human_substrate, open,
    passing_runner, valid,
};
use crate::plan::exec::{ExecCfg, PlanExit, row_task};
use crate::plan::ir::scope::tests::{block, command, decide, seed, with};
use crate::plan::ir::{ITEM_INPUT, Task, TaskName};
use crate::plan::machine::BlockedReason;
use crucible_contract::session::TaskStatus;

fn each(over: Value, deps: &[&str], body: Value) -> Value {
    with(block("each", deps, body), json!({ "over": over }))
}

fn producer() -> Value {
    json!({"task": "seed", "field": "items"})
}

fn item(r: &ScriptRunner, task: &str) -> Value {
    r.seen_values[task][&TaskName::reserved(ITEM_INPUT)].clone()
}

#[test]
fn producer_lists_respect_max_fanout_and_reject_bracketed_item_keys() {
    let body = json!([command("x", &[])]);
    let unbounded = plan_of(
        10.0,
        json!([seed(), advisory(each(producer(), &["seed"], body.clone()))]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["p", "q"]}));
    let ran = run(&unbounded, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed", "each[p]/x", "each[q]/x"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));

    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["ok", "a[b]"]}));
    let ran = run(&unbounded, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed"]);
    let why = ran.row("each").note.as_deref().unwrap();
    assert!(
        why.contains("\"a[b]\"") && why.contains("seed.items[1]"),
        "{why}"
    );
    assert!(ran.frames_started().is_empty());

    let narrow = plan_of(
        10.0,
        json!([
            seed(),
            advisory(with(
                each(producer(), &["seed"], body),
                json!({"max_fanout": 1})
            ))
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["p", "q"]}));
    let ran = run(&narrow, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed"]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
    assert!(
        ran.row("each")
            .note
            .as_deref()
            .is_some_and(|n| n.contains("max_fanout is 1"))
    );
}

#[test]
fn a_repeat_runs_items_one_through_n_and_an_empty_list_passes_with_none() {
    let plan = plan_of(
        10.0,
        json!([each(json!({"repeat": 3}), &[], json!([command("x", &[])]))]),
    );
    let mut r = ScriptRunner::new();
    run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["each[1]/x", "each[2]/x", "each[3]/x"]);
    assert_eq!(item(&r, "each[3]/x"), json!("3"));

    let empty = plan_of(
        10.0,
        json!([
            each(json!([]), &[], json!([command("x", &[])])),
            command("tip", &["each"])
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&empty, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["tip"]);
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("each")]["instances"],
        json!(0)
    );
    assert!(ran.frames_started().is_empty());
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
                    json!({"over": ["k"]})
                ),
                block("mid", &[], json!([command("w", &[])])),
            ]),
        )]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(item(&r, "each[a]/plain"), json!("a"));
    assert_eq!(item(&r, "each[a]/inner[x]"), json!("x"));
    assert_eq!(item(&r, "each[a]/deep[k]/z"), json!("k"));
    assert_eq!(item(&r, "each[a]/mid/w"), json!("a"));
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
    assert_eq!(
        ran.row("each[b]").note.as_deref(),
        Some("keyed seed.notes has no entry for \"b\"")
    );
    assert_eq!(
        ran.row("each").note.as_deref(),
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
fn aligned_dependencies_narrow_inputs_staging_failure_and_predicates_per_item() {
    let plan = aligned_plan(
        json!({}),
        json!([
            command("use", &["scan"]),
            with(command("settle", &["scan"]), json!({"join": "settled"})),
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
    assert_eq!(r.staged["each[b]/use"], ["scan[b]"]);
    assert_eq!(r.sources["each[b]/use"], ["scan[b]"]);
    assert_eq!(
        r.seen_values["each[a]/settle"][&TaskName::from("scan")]["files"],
        json!(true)
    );

    let failed_dep = aligned_plan(json!({}), json!([command("use", &["scan"])]));
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["a", "b"]}));
    r.outputs.insert("scan[a]".into(), json!({"go": true}));
    r.on("scan[b]", 1, broken, 0.0);
    let ran = run(&failed_dep, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["seed", "scan[a]", "scan[b]", "each[a]/use"]
    );
    assert_eq!(
        ran.blocked("each[b]"),
        Some(BlockedReason::DependencyDidNotPass)
    );
    assert!(!ran.frames_started().contains(&"each[b]".to_owned()));

    for (block_extra, body, expected, skipped) in [
        (
            json!({"when": {"task": "scan", "field": "go"}}),
            json!([command("use", &["scan"])]),
            "each[a]/use",
            "each[b]",
        ),
        (
            json!({}),
            json!([with(
                command("use", &["scan"]),
                json!({"when": {"task": "scan", "field": "go"}})
            )]),
            "each[a]/use",
            "each[b]/use",
        ),
    ] {
        let gated = aligned_plan(block_extra, body);
        let mut r = ScriptRunner::new();
        r.outputs
            .insert("seed".into(), json!({"items": ["a", "b"]}));
        r.outputs.insert("scan[a]".into(), json!({"go": true}));
        r.outputs.insert("scan[b]".into(), json!({"go": false}));
        let ran = run(&gated, ExecCfg::default(), &mut r);
        assert_eq!(dispatched(&r), ["seed", "scan[a]", "scan[b]", expected]);
        assert_eq!(ran.status(skipped), Some(TaskStatus::NotTaken));
    }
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
                json!([iso("i", &[]), command("s", &["i"])])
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
    let ran = run_on(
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
fn a_failed_item_fails_the_node_and_short_circuits_only_when_required() {
    let body = json!([command("x", &[])]);
    for (req, expected_exit) in [
        (false, PlanExit::Completed),
        (
            true,
            PlanExit::ShortCircuit {
                task: "each".into(),
            },
        ),
    ] {
        let node = each(json!(["a", "b"]), &[], body.clone());
        let plan = plan_of(
            10.0,
            json!([if req { node } else { advisory(node) }, command("tip", &[])]),
        );
        let mut r = ScriptRunner::new();
        r.on("each[a]/x", 1, broken, 0.0);
        let ran = run(&plan, ExecCfg::default(), &mut r);
        assert_eq!(ran.status("each[b]"), Some(TaskStatus::Pass));
        assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
        assert_eq!(ran.out.exit, expected_exit);
        assert_eq!(ran.out.valid, !req);
    }
}

#[test]
fn an_early_completion_concludes_only_its_own_item() {
    let plan = plan_of(
        10.0,
        json!([
            each(
                json!(["a", "b"]),
                &[],
                json!([command("x", &[]), command("y", &["x"])])
            ),
            command("tip", &["each"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert(
        "each[a]/x".into(),
        json!({"complete": true, "reason": "done"}),
    );
    let ran = run(&plan, completing_cfg(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["each[a]/x", "each[b]/x", "each[b]/y", "tip"]
    );
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::Completed);
}

#[test]
fn mapped_blocks_and_loops_nest_in_either_order_and_resolve_row_tasks() {
    let loop_in_mapped = plan_of(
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
    let ran = run(&loop_in_mapped, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        [
            "each[a]/search[round-1]/decide",
            "each[a]/search[round-2]/decide",
            "each[b]/search[round-1]/decide"
        ]
    );
    assert_eq!(item(&r, "each[a]/search[round-2]/decide"), json!("a"));
    assert_eq!(ran.status("each"), Some(TaskStatus::Pass));
    for (name, ok) in [
        ("each[a]/search[round-2]/decide", true),
        ("each[round-1]/search[round-1]/decide", true),
        ("each/search", false),
        ("each[a]/search[round-3]/decide", false),
    ] {
        assert_eq!(
            row_task(&loop_in_mapped, &TaskName::from(name)).is_some(),
            ok,
            "{name}"
        );
    }

    let mapped_in_loop = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([
                each(json!(["a", "b"]), &[], json!([command("x", &[])])),
                decide(&["each"])
            ]),
            json!({"rounds": 2}),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("search[round-1]/decide".into(), json!({"go": true}));
    let ran = run(&mapped_in_loop, ExecCfg::default(), &mut r);
    assert_eq!(item(&r, "search[round-2]/each[b]/x"), json!("b"));
    assert_eq!(ran.status("search[round-2]/each"), Some(TaskStatus::Pass));
    assert!(
        row_task(
            &mapped_in_loop,
            &TaskName::from("search[round-2]/each[b]/x")
        )
        .is_some()
    );
    assert!(row_task(&mapped_in_loop, &TaskName::from("search[round-2]/each/x")).is_none());
}
