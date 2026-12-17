//! Plain blocks on the executor: frames, paths, results, scoped failure and completion, staging.

use std::io::Write;

use serde_json::{Value, json};

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::{
    Desk, ScriptRunner, answered, any_substrate, completing_cfg, execute, human_gated,
    human_substrate, passing_runner, task, valid,
};
use crate::plan::exec::{ExecCfg, PlanExit, PlanOutcome, Substrate, TaskResult};
use crate::plan::ir::block::Block;
use crate::plan::ir::scope::tests::{agent, block, command, decide, with};
use crate::plan::ir::{OUTCOME_INPUT, Plan, Task, TaskKind, TaskName, ValidPlan};
use crate::plan::machine::BlockedReason;
use crucible_contract::session::{SessionEvent, TaskStatus};

pub(crate) fn plan_of(usd: f64, tasks: Value) -> ValidPlan {
    Plan::from_json_str(&json!({"version": 1, "budget": {"usd": usd}, "task": tasks}).to_string())
        .unwrap()
        .validate()
        .unwrap()
}

pub(crate) fn advisory(task: Value) -> Value {
    with(task, json!({"required": false}))
}

pub(crate) fn emitting(task: Value, emits: Value) -> Value {
    with(task, json!({ "emits": emits }))
}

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

pub(crate) struct Ran {
    pub(crate) out: PlanOutcome,
    pub(crate) rows: Vec<(String, TaskStatus)>,
    pub(crate) log: String,
}

impl Ran {
    pub(crate) fn status(&self, path: &str) -> Option<TaskStatus> {
        self.rows
            .iter()
            .rev()
            .find(|(name, _)| name == path)
            .map(|(_, status)| *status)
    }

    pub(crate) fn names(&self) -> Vec<&str> {
        self.rows.iter().map(|(name, _)| name.as_str()).collect()
    }

    pub(crate) fn events(&self) -> Vec<SessionEvent> {
        self.log
            .lines()
            .filter_map(crucible_contract::session::decode)
            .collect()
    }

    pub(super) fn frames_started(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::FrameStarted { task, .. } => Some(task),
                _ => None,
            })
            .collect()
    }

    pub(super) fn blocked(&self, path: &str) -> Option<BlockedReason> {
        self.out
            .results
            .get(&TaskName::from(path))
            .and_then(|r| r.blocked.clone())
            .or_else(|| {
                self.events().into_iter().find_map(|event| match event {
                    SessionEvent::TaskResult { task, blocked, .. } if task == path => {
                        blocked.and_then(|b| BlockedReason::from_wire(b, ""))
                    }
                    _ => None,
                })
            })
    }

    pub(super) fn row(&self, path: &str) -> &TaskResult {
        &self.out.results[&TaskName::from(path)]
    }
}

pub(crate) fn run(plan: &ValidPlan, cfg: ExecCfg<'_>, r: &mut ScriptRunner) -> Ran {
    run_on(plan, &any_substrate(), cfg, r)
}

pub(crate) fn run_on(
    plan: &ValidPlan,
    substrate: &Substrate,
    cfg: ExecCfg<'_>,
    r: &mut ScriptRunner,
) -> Ran {
    let journal = tempfile::NamedTempFile::new().unwrap();
    let mut file = journal.as_file();
    let admitted = crate::plan::session_events::plan_admitted(plan, None);
    writeln!(file, "{}", crucible_contract::session::encode(&admitted)).unwrap();
    let mut rows = Vec::new();
    let out = execute(
        plan,
        substrate,
        ExecCfg {
            journal: Some(journal.as_file()),
            ..cfg
        },
        r,
        |t, result| {
            rows.push((t.name.0.clone(), result.status));
            let event = crate::plan::session_events::task_result(
                plan.plan().version,
                0,
                t,
                result,
                None,
                None,
                0.0,
            );
            let mut file = journal.as_file();
            writeln!(file, "{}", crucible_contract::session::encode(&event)).unwrap();
        },
    );
    let log = std::fs::read_to_string(journal.path()).unwrap();
    Ran { out, rows, log }
}

pub(crate) fn broken() -> AttemptOutcome {
    AttemptOutcome::Fail {
        note: "measured".into(),
        output: Some(json!({"why": "measured"})),
    }
}

fn completes() -> AttemptOutcome {
    AttemptOutcome::Pass(json!({"complete": true, "reason": "done"}))
}

fn search(deps: &[&str], body: Value) -> Value {
    with(block("search", deps, body), json!({"result": "b"}))
}

pub(super) fn dispatched(r: &ScriptRunner) -> Vec<&str> {
    r.dispatched.iter().map(|(name, _)| name.as_str()).collect()
}

pub(super) fn outcome(r: &ScriptRunner, task: &str) -> Value {
    r.seen_values[task][&TaskName::reserved(OUTCOME_INPUT)].clone()
}

pub(super) fn failing_go() -> AttemptOutcome {
    AttemptOutcome::Fail {
        note: "measured".into(),
        output: Some(json!({"go": true})),
    }
}

#[test]
fn blocks_nest_and_scope_outputs_and_spend_with_or_without_a_result() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            with(
                block(
                    "outer",
                    &["seed"],
                    json!([
                        agent("a", &[]),
                        with(
                            block(
                                "mid",
                                &["seed"],
                                json!([with(
                                    block("inner", &["seed"], json!([agent("x", &["seed"])])),
                                    json!({"result": "x"}),
                                )])
                            ),
                            json!({"result": "inner"}),
                        )
                    ])
                ),
                json!({"result": "mid"}),
            ),
            block("quiet", &[], json!([command("a", &[])])),
            command("tip", &["outer", "quiet"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("seed".into(), json!({"from": "root"}));
    r.on("outer/a", 1, || AttemptOutcome::Pass(json!({})), 0.25);
    r.on(
        "outer/mid/inner/x",
        1,
        || AttemptOutcome::Pass(json!({"deep": true})),
        0.5,
    );
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert!(ran.out.valid);
    assert_eq!(
        ran.frames_started(),
        ["outer", "outer/mid", "outer/mid/inner", "quiet"]
    );
    assert_eq!(
        r.seen_values["outer/mid/inner/x"][&TaskName::from("seed")],
        json!({"from": "root"})
    );
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("outer")],
        json!({"deep": true})
    );
    assert!(!r.seen_values["tip"].contains_key(&TaskName::from("x")));
    assert_eq!(ran.row("quiet").output, None);
    assert!(!r.seen_values["tip"].contains_key(&TaskName::from("quiet")));
    assert_eq!(ran.row("outer").cost_usd, 0.75);
    assert_eq!(ran.out.spent_usd, 0.75);
    let prior = crate::plan::resume::fold(&ran.log, &plan, std::time::Duration::ZERO).unwrap();
    assert_eq!(prior.spent_usd(), 0.75);
}

#[test]
fn a_required_failure_stops_its_frame_and_advisory_blocks_contain_it() {
    let required = plan_of(
        10.0,
        json!([
            search(
                &[],
                json!([command("a", &[]), command("b", &["a"]), command("c", &[])])
            ),
            command("tip", &["search"]),
            command("side", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/a", 1, broken, 0.0);
    let ran = run(&required, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["search/a"]);
    assert_eq!(ran.status("search/b"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("search/c"), Some(TaskStatus::Blocked));
    assert_eq!(
        ran.row("search").note.as_deref(),
        Some("required tasks failed: search/a")
    );
    assert_eq!(
        ran.out.exit,
        PlanExit::ShortCircuit {
            task: "search".into()
        }
    );
    assert_eq!(
        ran.blocked("tip"),
        Some(BlockedReason::RequiredTaskFailed("search".into()))
    );

    let adv = plan_of(
        10.0,
        json!([
            advisory(search(
                &[],
                json!([command("a", &[]), command("b", &["a"])])
            )),
            advisory(command("tip", &["search"])),
            command("side", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/b", 1, broken, 0.0);
    let ran = run(&adv, ExecCfg::default(), &mut r);
    assert_eq!(ran.row("search").status, TaskStatus::Fail);
    assert_eq!(ran.row("search").output, Some(json!({"why": "measured"})));
    assert_eq!(ran.status("tip"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("side"), Some(TaskStatus::Pass));
    assert!(ran.out.valid);
}

#[test]
fn an_unrunnable_nested_task_skips_in_an_advisory_block_and_truncates_when_required() {
    let gpu = with(command("gpu", &[]), json!({"needs": "fp8-tc"}));
    let adv = plan_of(
        10.0,
        json!([advisory(block(
            "search",
            &[],
            json!([
                gpu.clone(),
                command("after", &["gpu"]),
                command("free", &[])
            ])
        ))]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&adv, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search/gpu"), Some(TaskStatus::Skipped));
    assert_eq!(ran.status("search/after"), Some(TaskStatus::Skipped));
    assert_eq!(ran.status("search/free"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));

    let req = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            block("outer", &[], json!([block("inner", &[], json!([gpu]))])),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&req, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.out.exit,
        PlanExit::Truncated {
            task: "outer/inner/gpu".into()
        }
    );
    assert!(r.dispatched.is_empty());
    assert!(!ran.out.valid);
}

#[test]
fn an_early_completion_inside_a_block_concludes_only_its_frame() {
    let plan = plan_of(
        10.0,
        json!([
            search(&[], json!([command("a", &[]), command("b", &["a"])])),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/a", 1, completes, 0.0);
    let ran = run(&plan, completing_cfg(), &mut r);
    assert_eq!(dispatched(&r), ["search/a", "tip"]);
    assert_eq!(ran.names(), ["search/a", "search", "tip"]);
    assert_eq!(ran.row("search").output, None);
    assert!(ran.out.valid);
}

#[test]
fn a_nested_frame_records_its_own_failure_after_the_run_has_stopped() {
    let plan = plan_of(
        1.0,
        json!([
            agent("spend", &[]),
            advisory(block(
                "search",
                &["spend"],
                json!([command("a", &[]), command("b", &["a"])])
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("spend", 1, || AttemptOutcome::Pass(json!({})), 2.0);
    r.on("search/a", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.out.exit, PlanExit::BudgetExceeded);
    assert_eq!(ran.status("search/a"), Some(TaskStatus::Fail));
    let note = ran.events().into_iter().find_map(|event| match event {
        SessionEvent::TaskResult { task, note, .. } if task == "search/b" => Some(note),
        _ => None,
    });
    assert_eq!(note.as_deref(), Some("required task search/a failed"));
    assert_eq!(ran.status("search"), Some(TaskStatus::Fail));
}

#[test]
fn a_block_whose_result_is_a_loop_stages_the_innermost_result_from_its_last_frame() {
    let plan = plan_of(
        10.0,
        json!([
            with(
                block(
                    "outer",
                    &[],
                    json!([with(
                        looping(
                            "inner",
                            &[],
                            json!([with(decide(&[]), json!({"emits_files": ["out.json"]}))]),
                            json!({"rounds": 2}),
                        ),
                        json!({"result": "decide"}),
                    )]),
                ),
                json!({"result": "inner"}),
            ),
            command("tip", &["outer"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    for n in 1..=2 {
        r.outputs.insert(
            format!("outer/inner[round-{n}]/decide"),
            json!({"go": true}),
        );
    }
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
    assert_eq!(r.staged["tip"], ["outer"]);
    assert_eq!(r.sources["tip"], ["outer/inner[round-2]/decide"]);
}

#[test]
fn a_nested_capture_directory_is_one_component_and_is_dropped_on_a_skip() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(command("probe", &[]), json!({"go": "boolean"})),
            block(
                "search",
                &["probe"],
                json!([with(
                    command("a", &["probe"]),
                    json!({"emits_files": ["out.json"], "when": {"task": "probe", "field": "go"}}),
                )])
            ),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("probe".into(), json!({"go": false}));
    r.capture_file("search/a", "out.json", b"stale");
    let captured = r.files();
    assert!(captured.root().join("search%2Fa").is_dir());
    let ran = run(
        &plan,
        ExecCfg {
            files: Some(&captured),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(ran.status("search/a"), Some(TaskStatus::NotTaken));
    assert!(!captured.root().join("search%2Fa").exists());
}

#[test]
fn a_settled_reviewer_is_not_taken_with_the_work_it_revises() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(command("probe", &[]), json!({"go": "boolean"})),
            with(
                command("draft", &["probe"]),
                json!({"when": {"task": "probe", "field": "go"}}),
            ),
            with(
                command("check", &["draft"]),
                json!({"join": "settled", "revise": {"task": "draft", "max_rounds": 2}}),
            ),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("probe".into(), json!({"go": false}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("draft"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("check"), Some(TaskStatus::NotTaken));
    assert!(ran.out.valid);
}

#[test]
fn a_human_route_inside_a_block_opens_its_request_under_its_path() {
    let plan = valid(
        vec![Task {
            task: TaskKind::Block(Block {
                task: human_gated(None).plan().tasks.clone(),
                ..Block::default()
            }),
            ..task("review", &[], "any", true)
        }],
        10.0,
    );
    let desk = Desk::scripted(vec![answered("approve")]);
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
    assert_eq!(desk.opened.borrow()[0].task, "review/gate");
    assert_eq!(ran.status("review/launch"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("review/skip"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("review"), Some(TaskStatus::Pass));
}

#[test]
fn field_predicates_gate_blocks_and_ignore_failed_or_not_taken_producers() {
    let when = |task: &str, field: &str, is: &[&str]| match is {
        [] => json!({"task": task, "field": field}),
        _ => json!({"task": task, "field": field, "is": is}),
    };
    let plan = plan_of(
        10.0,
        json!([
            emitting(
                command("probe", &[]),
                json!({"go": "boolean", "area": "string"})
            ),
            advisory(emitting(command("bad", &[]), json!({"go": "boolean"}))),
            with(
                block("on", &["probe"], json!([command("a", &[])])),
                json!({"when": when("probe", "go", &[])}),
            ),
            with(
                block("named", &["probe"], json!([command("b", &[])])),
                json!({"when": when("probe", "area", &["gpu", "net"])}),
            ),
            with(
                block(
                    "empty",
                    &["probe"],
                    json!([with(
                        emitting(command("r", &["probe"]), json!({"go": "boolean"})),
                        json!({"when": when("probe", "area", &["gpu"])}),
                    )]),
                ),
                json!({"result": "r"}),
            ),
            with(
                command("tip", &["empty"]),
                json!({"when": when("empty", "go", &[])}),
            ),
            advisory(with(
                block("from_bad", &["bad"], json!([command("c", &[])])),
                json!({"when": when("bad", "go", &[]), "join": "settled"}),
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("probe".into(), json!({"go": true, "area": "sched"}));
    r.on("bad", 1, failing_go, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["probe", "bad", "on/a"]);
    assert_eq!(ran.status("named"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("empty"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("tip"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("from_bad"), Some(TaskStatus::NotTaken));

    let mut r = ScriptRunner::new();
    r.outputs
        .insert("probe".into(), json!({"go": false, "area": "net"}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["probe", "bad", "named/b"]);
    assert_eq!(ran.status("on"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.row("on").note.as_deref(), Some("probe.go is false"));
}

#[test]
fn every_task_under_an_isolated_block_runs_isolated_and_batches_with_its_peers() {
    let plan = plan_of(
        10.0,
        json!([
            with(
                block(
                    "iso",
                    &[],
                    json!([
                        command("a", &[]),
                        command("b", &[]),
                        block("inner", &["a", "b"], json!([command("c", &[])])),
                        with(command("m", &["inner"]), json!({"over": ["x", "y"]})),
                    ])
                ),
                json!({"isolation": "worktree"}),
            ),
            command("tip", &["iso"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert!(ran.out.valid);
    assert_eq!(
        r.batches,
        [vec!["iso/a", "iso/b"], vec!["iso/m[x]", "iso/m[y]"]]
    );
    assert_eq!(
        r.isolated,
        ["iso/a", "iso/b", "iso/inner/c", "iso/m[x]", "iso/m[y]"]
    );
    assert_eq!(dispatched(&r).last(), Some(&"tip"));
}

#[test]
fn each_mapped_execution_of_a_worktree_block_runs_in_its_own_worktree() {
    let plan = plan_of(
        10.0,
        json!([
            with(
                block(
                    "rel",
                    &[],
                    json!([
                        command("align", &[]),
                        command("note", &[]),
                        command("pick", &["align"]),
                        with(command("rev", &["pick"]), json!({"over": ["x", "y"]})),
                    ])
                ),
                json!({
                    "isolation": "block",
                    "over": ["a", "b"],
                    "ensure": [command("tidy", &[])],
                }),
            ),
            command("tip", &["rel"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert!(ran.out.valid);
    assert_eq!(
        r.batches,
        [
            ["rel[a]/align", "rel[b]/align"],
            ["rel[a]/note", "rel[b]/note"],
            ["rel[a]/pick", "rel[b]/pick"],
        ]
    );
    assert_eq!(
        dispatched(&r)[6..],
        [
            "rel[a]/rev[x]",
            "rel[a]/rev[y]",
            "rel[a]/tidy",
            "rel[b]/rev[x]",
            "rel[b]/rev[y]",
            "rel[b]/tidy",
            "tip"
        ]
    );
    for (task, key) in &r.worktrees {
        assert!(task.starts_with(&format!("{key}/")), "{task} ran in {key}");
    }
    assert_eq!(r.worktrees.len(), 12);
    assert!(r.isolated.is_empty());
    assert_eq!(
        r.kept,
        [
            ["rel[a]", "rel[b]"].map(String::from).into(),
            ["rel[b]"].map(String::from).into(),
            std::collections::BTreeSet::new()
        ]
    );
}

#[test]
fn resuming_keeps_unreentered_worktree_blocks_alive() {
    let plan = plan_of(
        10.0,
        json!([
            with(
                block(
                    "first",
                    &[],
                    json!([
                        command("a", &[]),
                        with(command("m", &["a"]), json!({"over": ["x", "y"]})),
                    ])
                ),
                json!({"isolation": "block"}),
            ),
            with(
                block(
                    "second",
                    &[],
                    json!([command("a", &[]), command("b", &["a"])])
                ),
                json!({"isolation": "block"}),
            ),
        ]),
    );
    let mut prior = crate::plan::exec::types::Prior::default();
    prior
        .frames
        .insert(TaskName::from("first"), "2026-01-01T00:00:00Z".into());
    prior
        .frames
        .insert(TaskName::from("second"), "2026-01-01T00:00:00Z".into());
    let pass = crate::plan::exec::types::TaskResult {
        status: TaskStatus::Pass,
        attempts: 1,
        cost_usd: 0.0,
        output: Some(json!({})),
        note: None,
        fanout: None,
        blocked: None,
        transport: None,
        repairs: Vec::new(),
    };
    prior
        .results
        .insert(TaskName::from("first/a"), pass.clone());
    prior.results.insert(TaskName::from("second/a"), pass);
    prior.order.push(TaskName::from("first/a"));
    prior.order.push(TaskName::from("second/a"));
    let mut r = ScriptRunner::new();
    let ran = run(
        &plan,
        ExecCfg {
            prior: Some(&prior),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert!(ran.out.valid);
    assert_eq!(dispatched(&r), ["first/m[x]", "first/m[y]", "second/b"]);
    assert_eq!(
        r.kept,
        [
            ["first", "second"].map(String::from).into(),
            ["second"].map(String::from).into(),
            std::collections::BTreeSet::new(),
        ]
    );
}
