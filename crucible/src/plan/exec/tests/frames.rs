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
fn a_block_runs_its_body_as_a_frame_and_settles_with_its_result() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            search(
                &["seed"],
                json!([command("a", &["seed"]), command("b", &["a"])])
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("seed".into(), json!({"n": 1}));
    r.outputs.insert("search/a".into(), json!({"n": 2}));
    r.outputs.insert("search/b".into(), json!({"n": 3}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["seed", "search/a", "search/b", "tip"]);
    assert_eq!(
        ran.names(),
        ["seed", "search/a", "search/b", "search", "tip"]
    );
    assert!(ran.out.valid);
    assert_eq!(ran.out.exit, PlanExit::Completed);
    let row = ran.row("search");
    assert_eq!(row.status, TaskStatus::Pass);
    assert_eq!(row.output, Some(json!({"n": 3})));
    assert_eq!(row.attempts, 1);
    assert_eq!(
        r.seen_values["search/a"][&TaskName::from("seed")],
        json!({"n": 1})
    );
    assert_eq!(
        r.seen_values["search/b"][&TaskName::from("a")],
        json!({"n": 2})
    );
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("search")],
        json!({"n": 3})
    );
    assert!(
        !r.seen_values["tip"].contains_key(&TaskName::from("a")),
        "a dependent reads the block, never a task inside it"
    );
    assert_eq!(
        ran.out
            .results
            .keys()
            .map(TaskName::as_str)
            .collect::<Vec<_>>(),
        ["search", "seed", "tip"],
        "the run's results are the root frame's"
    );
}

#[test]
fn a_block_without_a_result_gives_its_dependents_nothing_to_read() {
    let plan = plan_of(
        10.0,
        json!([
            block("search", &[], json!([command("a", &[])])),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    let row = ran.row("search");
    assert_eq!(row.status, TaskStatus::Pass);
    assert_eq!(row.output, None);
    assert_eq!(ran.status("tip"), Some(TaskStatus::Pass));
    assert!(!r.seen_values["tip"].contains_key(&TaskName::from("search")));
}

#[test]
fn a_block_row_carries_the_spend_of_every_row_beneath_it() {
    let plan = plan_of(
        10.0,
        json!([block(
            "outer",
            &[],
            json!([
                agent("a", &[]),
                block("inner", &[], json!([agent("b", &[]), agent("c", &["b"])])),
            ])
        ),]),
    );
    let mut r = ScriptRunner::new();
    r.on("outer/a", 1, || AttemptOutcome::Pass(json!({})), 0.25);
    r.on("outer/inner/b", 1, || AttemptOutcome::Pass(json!({})), 0.5);
    r.on(
        "outer/inner/c",
        1,
        || AttemptOutcome::Pass(json!({})),
        0.125,
    );
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "outer/a",
            "outer/inner/b",
            "outer/inner/c",
            "outer/inner",
            "outer"
        ]
    );
    assert_eq!(ran.row("outer").cost_usd, 0.875);
    assert_eq!(ran.out.spent_usd, 0.875);
    let prior = crate::plan::resume::fold(&ran.log, &plan, std::time::Duration::ZERO).unwrap();
    assert_eq!(
        prior.spent_usd(),
        0.875,
        "a covering row counts its rows once"
    );
}

#[test]
fn a_required_failure_stops_its_own_frame_and_fails_the_block() {
    let plan = plan_of(
        10.0,
        json!([
            search(
                &[],
                json!([command("a", &[]), command("b", &["a"]), command("c", &[]),])
            ),
            command("tip", &["search"]),
            command("side", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/a", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["search/a"]);
    assert_eq!(ran.status("search/b"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("search/c"), Some(TaskStatus::Blocked));
    let search = ran.row("search");
    assert_eq!(search.status, TaskStatus::Fail);
    assert_eq!(
        search.note.as_deref(),
        Some("required tasks failed: search/a")
    );
    assert_eq!(
        ran.out.exit,
        PlanExit::ShortCircuit {
            task: "search".into()
        },
        "the required block stops the root frame"
    );
    assert_eq!(
        ran.blocked("tip"),
        Some(BlockedReason::RequiredTaskFailed("search".into()))
    );
    let inner = ran.events().into_iter().find_map(|event| match event {
        SessionEvent::TaskResult { task, note, .. } if task == "search/b" => Some(note),
        _ => None,
    });
    assert_eq!(inner.as_deref(), Some("required task search/a failed"));
}

#[test]
fn an_advisory_block_fails_without_invalidating_the_run() {
    let plan = plan_of(
        10.0,
        json!([
            advisory(search(&[], json!([command("a", &[]), command("b", &[])]))),
            advisory(command("tip", &["search"])),
            command("side", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/a", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search"), Some(TaskStatus::Fail));
    assert_eq!(ran.status("tip"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("side"), Some(TaskStatus::Pass));
    assert_eq!(ran.out.exit, PlanExit::Completed);
    assert!(
        ran.out.valid,
        "a required task inside an advisory block holds nothing"
    );
}

#[test]
fn an_advisory_failure_inside_a_body_leaves_the_frame_passing() {
    let plan = plan_of(
        10.0,
        json!([search(
            &[],
            json!([advisory(command("a", &[])), command("b", &[])])
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/a", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search/a"), Some(TaskStatus::Fail));
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
    assert!(ran.out.valid);
}

#[test]
fn a_block_not_taken_or_blocked_writes_no_row_for_anything_in_it() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(command("probe", &[]), json!({"go": "boolean"})),
            with(
                block("skipped", &["probe"], json!([command("a", &[])])),
                json!({"when": {"task": "probe", "field": "go"}}),
            ),
            advisory(command("flaky", &[])),
            advisory(block("held", &["flaky"], json!([command("b", &[])]))),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("probe".into(), json!({"go": false}));
    r.on("flaky", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.names(), ["probe", "skipped", "flaky", "held"]);
    assert_eq!(ran.status("skipped"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("held"), Some(TaskStatus::Blocked));
    assert_eq!(dispatched(&r), ["probe", "flaky"]);
    assert!(
        ran.frames_started().is_empty(),
        "neither block began a frame"
    );
}

#[test]
fn an_unrunnable_task_inside_an_advisory_block_is_skipped_with_its_dependents() {
    let plan = plan_of(
        10.0,
        json!([advisory(block(
            "search",
            &[],
            json!([
                with(command("gpu", &[]), json!({"needs": "fp8-tc"})),
                command("after", &["gpu"]),
                command("free", &[]),
            ])
        ))]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(ran.status("search/gpu"), Some(TaskStatus::Skipped));
    assert_eq!(ran.status("search/after"), Some(TaskStatus::Skipped));
    assert_eq!(ran.status("search/free"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
    assert_eq!(dispatched(&r), ["search/free"]);
}

#[test]
fn blocks_nest_several_levels_deep_and_read_through_each_level() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            with(
                block(
                    "outer",
                    &["seed"],
                    json!([with(
                        block(
                            "mid",
                            &["seed"],
                            json!([with(
                                block("inner", &["seed"], json!([command("x", &["seed"])])),
                                json!({"result": "x"}),
                            ),])
                        ),
                        json!({"result": "inner"}),
                    ),])
                ),
                json!({"result": "mid"}),
            ),
            command("tip", &["outer"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs.insert("seed".into(), json!({"from": "root"}));
    r.outputs
        .insert("outer/mid/inner/x".into(), json!({"deep": true}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.names(),
        [
            "seed",
            "outer/mid/inner/x",
            "outer/mid/inner",
            "outer/mid",
            "outer",
            "tip"
        ]
    );
    assert_eq!(
        r.seen_values["outer/mid/inner/x"][&TaskName::from("seed")],
        json!({"from": "root"})
    );
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("outer")],
        json!({"deep": true})
    );
    assert_eq!(
        ran.frames_started(),
        ["outer", "outer/mid", "outer/mid/inner"]
    );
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
    assert_eq!(ran.names(), ["search/a", "search", "tip"], "no row for b");
    let search = ran.row("search");
    assert_eq!(search.status, TaskStatus::Pass);
    assert_eq!(search.output, None, "concluded before its result settled");
    assert_eq!(ran.out.exit, PlanExit::Completed);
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
                json!([command("a", &[]), command("b", &["a"]),])
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("spend", 1, || AttemptOutcome::Pass(json!({})), 2.0);
    r.on("search/a", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.out.exit,
        PlanExit::BudgetExceeded,
        "the first stop holds"
    );
    assert_eq!(ran.status("search/a"), Some(TaskStatus::Fail));
    let b = ran.events().into_iter().find_map(|event| match event {
        SessionEvent::TaskResult { task, note, .. } if task == "search/b" => Some(note),
        _ => None,
    });
    assert_eq!(b.as_deref(), Some("required task search/a failed"));
    assert_eq!(ran.status("search"), Some(TaskStatus::Fail));
}

#[test]
fn a_task_inside_a_block_stages_its_producers_under_the_names_it_reads_them_by() {
    let files = json!(["out.json"]);
    let plan = plan_of(
        10.0,
        json!([
            with(command("seed", &[]), json!({"emits_files": files})),
            search(
                &["seed"],
                json!([
                    with(command("a", &["seed"]), json!({"emits_files": files})),
                    with(command("b", &["a"]), json!({"emits_files": files})),
                ])
            ),
            command("tip", &["search"]),
        ]),
    );
    let mut r = ScriptRunner::new();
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
    assert_eq!(r.staged["search/b"], ["seed", "a"]);
    assert_eq!(r.sources["search/b"], ["seed", "search/a"]);
    assert_eq!(r.staged["tip"], ["seed", "search"]);
    assert_eq!(r.sources["tip"], ["seed", "search/b"]);
}

#[test]
fn a_block_whose_result_is_a_block_stages_the_innermost_result_from_its_last_frame() {
    let files = json!(["out.json"]);
    let inner = |name: &str, body: Value| with(block(name, &[], body), json!({"result": "b"}));
    let plan = plan_of(
        10.0,
        json!([
            with(
                block(
                    "plain",
                    &[],
                    json!([inner(
                        "inner",
                        json!([with(command("b", &[]), json!({"emits_files": files}))]),
                    )]),
                ),
                json!({"result": "inner"}),
            ),
            with(
                block(
                    "outer",
                    &[],
                    json!([with(
                        crate::plan::exec::tests::loops::looping(
                            "inner",
                            &[],
                            json!([with(decide(&[]), json!({"emits_files": files}))]),
                            json!({"rounds": 2}),
                        ),
                        json!({"result": "decide"}),
                    )]),
                ),
                json!({"result": "inner"}),
            ),
            command("tip", &["plain", "outer"]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("outer/inner[round-1]/decide".into(), json!({"go": true}));
    r.outputs
        .insert("outer/inner[round-2]/decide".into(), json!({"go": true}));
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
    assert_eq!(r.staged["tip"], ["plain", "outer"]);
    assert_eq!(
        r.sources["tip"],
        ["plain/inner/b", "outer/inner[round-2]/decide"]
    );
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
fn a_frame_start_is_journaled_before_anything_in_the_frame_starts() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            block("search", &["seed"], json!([command("a", &[])]))
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    let order: Vec<String> = ran
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, at } => {
                assert!(at.parse::<jiff::Timestamp>().is_ok(), "{at}");
                Some(format!("frame {task}"))
            }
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
            "frame search",
            "start search/a",
            "row search/a",
            "row search",
        ]
    );
}

#[test]
fn a_human_route_inside_a_block_opens_its_request_under_its_path() {
    let body = human_gated(None).plan().tasks.clone();
    let plan = valid(
        vec![Task {
            task: TaskKind::Block(Block {
                task: body,
                ..Block::default()
            }),
            ..task("review", &[], "any", true)
        }],
        10.0,
    );
    let desk = Desk::scripted(vec![answered("approve")]);
    let mut r = passing_runner();
    let cfg = ExecCfg {
        decisions: Some(&desk),
        ..ExecCfg::default()
    };
    let ran = run_on(&plan, &human_substrate(), cfg, &mut r);
    let opened = desk.opened.borrow();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].task, "review/gate");
    assert_eq!(ran.status("review/gate"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("review/launch"), Some(TaskStatus::Pass));
    assert_eq!(ran.status("review/skip"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("review"), Some(TaskStatus::Pass));
}

#[test]
fn a_failing_result_gives_the_block_its_retained_output() {
    let plan = plan_of(
        10.0,
        json!([advisory(search(
            &[],
            json!([command("a", &[]), command("b", &["a"])])
        ))]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/b", 1, broken, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    let search = ran.row("search");
    assert_eq!(search.status, TaskStatus::Fail);
    assert_eq!(search.output, Some(json!({"why": "measured"})));
    assert_eq!(
        search.note.as_deref(),
        Some("required tasks failed: search/b")
    );
}

#[test]
fn an_unrunnable_task_required_through_every_enclosing_block_truncates_the_plan() {
    let gpu = with(command("gpu", &[]), json!({"needs": "fp8-tc"}));
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            block("outer", &[], json!([block("inner", &[], json!([gpu]))])),
        ]),
    );
    let mut r = ScriptRunner::new();
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        ran.out.exit,
        PlanExit::Truncated {
            task: "outer/inner/gpu".into()
        }
    );
    assert!(r.dispatched.is_empty());
    assert!(!ran.out.valid);
    assert!(
        ran.out
            .results
            .values()
            .all(|t| t.status == TaskStatus::Truncated)
    );
}

fn gated_blocks() -> ValidPlan {
    let when = |field: &str, is: &[&str]| match is {
        [] => json!({"task": "probe", "field": field}),
        _ => json!({"task": "probe", "field": field, "is": is}),
    };
    plan_of(
        10.0,
        json!([
            emitting(
                command("probe", &[]),
                json!({"go": "boolean", "area": "string"})
            ),
            with(
                block("on", &["probe"], json!([command("a", &[])])),
                json!({"when": when("go", &[])}),
            ),
            with(
                block("named", &["probe"], json!([command("b", &[])])),
                json!({"when": when("area", &["sched"])}),
            ),
            with(
                block("other", &["probe"], json!([command("c", &[])])),
                json!({"when": when("area", &["gpu", "net"])}),
            ),
            block(
                "inside",
                &["probe"],
                json!([
                    with(command("d", &["probe"]), json!({"when": when("go", &[])})),
                    command("e", &[]),
                ]),
            ),
            with(
                block(
                    "empty",
                    &["probe"],
                    json!([with(
                        emitting(command("r", &["probe"]), json!({"go": "boolean"})),
                        json!({"when": when("area", &["gpu"])}),
                    )]),
                ),
                json!({"result": "r"}),
            ),
            with(
                command("tip", &["empty"]),
                json!({"when": {"task": "empty", "field": "go"}}),
            ),
        ]),
    )
}

#[test]
fn a_field_predicate_gates_a_block_and_a_task_inside_one() {
    let plan = gated_blocks();
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("probe".into(), json!({"go": true, "area": "sched"}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(
        dispatched(&r),
        ["probe", "on/a", "named/b", "inside/d", "inside/e"]
    );
    assert_eq!(ran.status("other"), Some(TaskStatus::NotTaken));
    assert!(!ran.names().contains(&"other/c"));
    assert_eq!(ran.status("empty/r"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("empty"), Some(TaskStatus::Pass));
    assert_eq!(
        ran.status("tip"),
        Some(TaskStatus::NotTaken),
        "a block whose result was not taken has no field to read"
    );
    assert!(ran.out.valid);

    let mut r = ScriptRunner::new();
    r.outputs
        .insert("probe".into(), json!({"go": false, "area": "net"}));
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["probe", "other/c", "inside/e"]);
    assert_eq!(ran.status("on"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("named"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("inside/d"), Some(TaskStatus::NotTaken));
    assert_eq!(ran.status("inside"), Some(TaskStatus::Pass));
    assert_eq!(ran.frames_started(), ["other", "inside", "empty"]);
}

#[test]
fn a_field_predicate_on_a_failed_producer_never_holds() {
    let plan = plan_of(
        10.0,
        json!([
            advisory(emitting(command("probe", &[]), json!({"go": "boolean"}))),
            advisory(with(
                block("on", &["probe"], json!([command("a", &[])])),
                json!({"when": {"task": "probe", "field": "go"}, "join": "settled"}),
            )),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on("probe", 1, failing_go, 0.0);
    let ran = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(dispatched(&r), ["probe"]);
    assert_eq!(ran.status("on"), Some(TaskStatus::NotTaken));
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
