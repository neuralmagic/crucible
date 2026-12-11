//! Recorded runs of the executor against the scripted runner, compared byte for byte with the
//! records under `src/testdata/exec-golden`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::plan::admission::{Admission, Lane, Refusal};
use crate::plan::attempt::{Attempt, AttemptOutcome, BatchItem, TransportFailure};
use crate::plan::exec::tests::frames::{advisory, plan_of};
use crate::plan::exec::tests::loops::{decide, looping};
use crate::plan::exec::tests::{
    Desk, ScriptRunner, agent, answered, any_substrate, approved, branching, broken, completes,
    drafted, epilogue, execute, human_gated, human_substrate, joining, mapped_node, open,
    passing_runner, rejected, reviewing, says_scheduler, spending, task, valid,
};
use crate::plan::exec::{ExecCfg, Prior, Substrate};
use crate::plan::ir::scope::tests::{agent as agent_value, block, command, with};
use crate::plan::ir::{Isolation, Join, Task, TaskName, ValidPlan};
use crate::plan::task_runner::{Staged, TaskRunner};
use crucible_contract::TransportCause;
use crucible_contract::session::SessionEvent;

struct Traced<'r> {
    inner: &'r mut ScriptRunner,
    trace: Vec<Value>,
}

impl TaskRunner for Traced<'_> {
    fn prepare(&mut self) {
        self.trace.push(json!({"prepare": true}));
        self.inner.prepare();
    }

    fn run(
        &mut self,
        task: &Task,
        attempt: u32,
        inputs: &BTreeMap<TaskName, Value>,
        lane: Option<&Lane<'_>>,
    ) -> Attempt {
        self.trace.push(json!({"run": [[task.name.0, attempt]]}));
        self.inner.run(task, attempt, inputs, lane)
    }

    fn stage(&mut self, task: &Task, producers: &[&Staged]) -> Result<(), String> {
        let names: Vec<&str> = producers.iter().map(|p| p.name.as_str()).collect();
        let mut staged = json!({"stage": task.name.0, "producers": names});
        if producers.iter().any(|p| p.name != p.task.name) {
            let from: Vec<&str> = producers.iter().map(|p| p.task.name.as_str()).collect();
            staged["from"] = json!(from);
        }
        self.trace.push(staged);
        self.inner.stage(task, producers)
    }

    fn settled(&mut self, task: &Task, passed: bool) {
        self.trace
            .push(json!({"settled": task.name.0, "passed": passed}));
        self.inner.settled(task, passed);
    }

    fn budget_left(&mut self, usd: f64) {
        self.trace.push(json!({"budget_left": usd}));
        self.inner.budget_left(usd);
    }

    fn run_many(
        &mut self,
        batch: &[BatchItem<'_>],
        admission: &Admission,
    ) -> Vec<Result<Attempt, Refusal>> {
        let lanes: Vec<Value> = batch
            .iter()
            .map(|b| json!([b.task.name.0, b.attempt]))
            .collect();
        self.trace.push(json!({"run": lanes}));
        self.inner.run_many(batch, admission)
    }
}

fn line(mut event: SessionEvent) -> String {
    match &mut event {
        SessionEvent::TaskStarted { at, .. } | SessionEvent::TaskResult { at, .. } => *at = None,
        SessionEvent::FrameStarted { at, .. } => at.clear(),
        _ => {}
    }
    crucible_contract::session::encode(&event)
}

fn session_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|raw| match crucible_contract::session::decode(raw) {
            Some(event) => line(event),
            None => format!("undecodable: {raw}"),
        })
        .collect()
}

struct Recorded {
    record: Value,
    log: String,
}

fn record(
    plan: &ValidPlan,
    substrate: &Substrate,
    cfg: ExecCfg<'_>,
    runner: &mut ScriptRunner,
) -> Recorded {
    let journal = tempfile::NamedTempFile::new().unwrap();
    let mut results = Vec::new();
    let mut traced = Traced {
        inner: runner,
        trace: Vec::new(),
    };
    let out = execute(
        plan,
        substrate,
        ExecCfg {
            journal: Some(journal.as_file()),
            ..cfg
        },
        &mut traced,
        |t, r| {
            results.push(json!({
                "task": t.name.0,
                "status": r.status.as_str(),
                "attempts": r.attempts,
                "blocked": r.blocked.as_ref().map(crate::plan::machine::BlockedReason::wire),
            }));
            let event = crate::plan::session_events::task_result(
                plan.plan().version,
                0,
                t,
                r,
                None,
                None,
                0.0,
            );
            let mut file = journal.as_file();
            writeln!(file, "{}", crucible_contract::session::encode(&event)).unwrap();
        },
    );
    let trace = std::mem::take(&mut traced.trace);
    let log = std::fs::read_to_string(journal.path()).unwrap();
    let runs: Vec<Value> = runner
        .dispatched
        .iter()
        .zip(&runner.runs)
        .map(|((task, attempt), (_, inputs))| {
            json!({"task": task, "attempt": attempt, "inputs": inputs})
        })
        .collect();
    let results_by_name: BTreeMap<&str, Value> = out
        .results
        .iter()
        .map(|(name, r)| (name.as_str(), json!(r)))
        .collect();
    Recorded {
        record: json!({
            "valid": out.valid,
            "exit": format!("{:?}", out.exit),
            "spent_usd": out.spent_usd,
            "on_result": results,
            "session_log": session_lines(&log),
            "runner": trace,
            "inputs": runs,
            "results": results_by_name,
        }),
        log,
    }
}

fn golden_path(case: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/testdata/exec-golden")
        .join(format!("{case}.json"))
}

fn first_difference(expected: &str, actual: &str) -> String {
    let mut expected_lines = expected.lines();
    let mut actual_lines = actual.lines();
    let mut at = 1;
    loop {
        match (expected_lines.next(), actual_lines.next()) {
            (None, None) => return "no line differs".to_owned(),
            (e, a) if e == a => at += 1,
            (e, a) => {
                return format!(
                    "line {at}\n  golden: {}\n  actual: {}",
                    e.unwrap_or("<end>"),
                    a.unwrap_or("<end>")
                );
            }
        }
    }
}

fn assert_golden(case: &str, record: &Value) {
    let actual = serde_json::to_string_pretty(record).unwrap() + "\n";
    let path = golden_path(case);
    let golden = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{case}: reading {}: {e}\n{actual}", path.display()));
    assert!(
        golden == actual,
        "{case}: the run differs from {} at {}\n{actual}",
        path.display(),
        first_difference(&golden, &actual)
    );
}

fn check(
    case: &str,
    plan: &ValidPlan,
    substrate: &Substrate,
    cfg: ExecCfg<'_>,
    r: &mut ScriptRunner,
) {
    let recorded = record(plan, substrate, cfg, r);
    assert_golden(case, &recorded.record);
}

fn isolated(mut t: Task) -> Task {
    t.isolation = Some(Isolation::Worktree);
    t
}

fn blip() -> AttemptOutcome {
    AttemptOutcome::Transport(TransportFailure::new(TransportCause::Other, "blip"))
}

fn rows_from(log: &str, through: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let settled = lines
        .iter()
        .position(|raw| {
            matches!(
                crucible_contract::session::decode(raw),
                Some(SessionEvent::TaskResult { task, .. }) if task == through
            )
        })
        .unwrap_or_else(|| panic!("{through} never settled"));
    let started_after = lines.get(settled + 1).is_some_and(|raw| {
        matches!(
            crucible_contract::session::decode(raw),
            Some(SessionEvent::TaskStarted { .. })
        )
    });
    let cut = if started_after {
        settled + 2
    } else {
        settled + 1
    };
    let mut kept = crucible_contract::session::encode(&crate::plan::session_events::plan_admitted(
        &resumable_plan(),
        None,
    ));
    kept.push('\n');
    for raw in &lines[..cut] {
        kept.push_str(raw);
        kept.push('\n');
    }
    kept
}

fn resumable_plan() -> ValidPlan {
    valid(
        vec![
            task("discover", &[], "any", true),
            spending(mapped_node("audit", "discover", "targets", true)),
            agent("author", &["audit"], "any", true),
            spending(reviewing("repro", &["author"], "author", 3)),
            agent("pick", &["author", "repro"], "any", true),
            epilogue("report", &[], false),
        ],
        10.0,
    )
}

fn resumable_runner() -> ScriptRunner {
    let mut r = ScriptRunner::new();
    r.outputs.insert(
        "discover".into(),
        json!({"targets": ["alpha", "beta", "gamma"]}),
    );
    r.rounds("author", &[drafted, drafted]);
    r.rounds("repro", &[rejected, approved]);
    r
}

fn resume_from(case: &str, through: &str, remaining: fn(&mut ScriptRunner)) {
    let plan = resumable_plan();
    let mut live = resumable_runner();
    let files = live.files();
    let first = record(
        &plan,
        &any_substrate(),
        ExecCfg {
            files: Some(&files),
            ..ExecCfg::default()
        },
        &mut live,
    );
    let kept = rows_from(&first.log, through);
    let prior: Prior = crate::plan::resume::fold(&kept, &plan, std::time::Duration::ZERO).unwrap();
    let mut resumed = resumable_runner();
    remaining(&mut resumed);
    let files = resumed.files();
    let mut recorded = record(
        &plan,
        &any_substrate(),
        ExecCfg {
            files: Some(&files),
            prior: Some(&prior),
            ..ExecCfg::default()
        },
        &mut resumed,
    );
    if let Value::Object(fields) = &mut recorded.record {
        fields.insert(
            "prior".into(),
            json!({
                "order": prior.order,
                "spent_usd": prior.spent_usd(),
                "reserved_usd": prior.reserved_usd,
                "admitted": prior.admitted,
            }),
        );
    }
    assert_golden(case, &recorded.record);
}

mod tests {
    use crate::plan::exec::tests::golden::*;

    #[test]
    fn flat_isolated_batches() {
        let plan = valid(
            vec![
                agent("setup", &[], "any", true),
                isolated(task("lint-a", &["setup"], "any", true)),
                isolated(task("lint-b", &["setup"], "any", true)),
                task("barrier", &["setup"], "any", true),
                isolated(task("lint-c", &["setup"], "any", false)),
                isolated(task("pkg", &["lint-c"], "any", false)),
                agent("merge", &["lint-a", "lint-b", "barrier"], "any", true),
                isolated(agent("tail-x", &["merge"], "any", true)),
                isolated(task("tail-y", &["merge"], "any", true)),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.on("lint-b", 1, blip, 0.0);
        r.on("lint-c", 1, broken, 0.0);
        let files = r.files();
        check(
            "flat-isolated-batches",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn mapped_nodes() {
        let mut check_node = isolated(mapped_node("check", "discover", "targets", false));
        check_node.depends_on.push("audit".into());
        let plan = valid(
            vec![
                task("discover", &[], "any", true),
                spending(mapped_node("audit", "discover", "targets", false)),
                check_node,
                isolated(task("first", &["discover"], "any", true)),
                isolated(mapped_node("scan", "discover", "targets", true)),
                joining(
                    task("summary", &["check", "scan"], "any", true),
                    Join::Passed,
                ),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.outputs.insert(
            "discover".into(),
            json!({"targets": ["alpha", "beta", "gamma"]}),
        );
        r.on("audit[beta]", 1, broken, 0.25);
        let files = r.files();
        check(
            "mapped-nodes",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn revise_loop_passing_on_its_first_round() {
        let plan = valid(
            vec![
                task("author", &[], "any", true),
                reviewing("repro", &["author"], "author", 3),
                task("pick", &["repro"], "any", true),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        let files = r.files();
        check(
            "revise-first-round",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn revise_loop_over_several_rounds() {
        let plan = valid(
            vec![
                agent("author", &[], "any", true),
                spending(reviewing("repro", &["author"], "author", 4)),
                agent("pick", &["author", "repro"], "any", true),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.rounds("author", &[drafted, drafted, drafted]);
        r.rounds("repro", &[rejected, rejected, approved]);
        let files = r.files();
        check(
            "revise-rounds",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn revise_loop_that_exhausts_its_rounds() {
        let plan = valid(
            vec![
                task("author", &[], "any", true),
                reviewing("repro", &["author"], "author", 2),
                task("pick", &["repro"], "any", true),
                task("side", &[], "any", false),
                epilogue("report", &[], false),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.rounds("author", &[drafted, drafted]);
        r.rounds("repro", &[rejected, rejected]);
        let files = r.files();
        check(
            "revise-exhausted",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn epilogue_after_a_short_circuit() {
        let plan = valid(
            vec![
                epilogue("report", &[], false),
                task("a", &[], "any", true),
                task("b", &["a"], "any", true),
                task("c", &["b"], "any", true),
                task("d", &[], "any", false),
                epilogue("notify", &["report"], false),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.on("b", 1, broken, 0.0);
        let files = r.files();
        check(
            "epilogue",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn parked_human_route() {
        let desk = Desk::scripted(vec![open(), open(), answered("approve")]);
        let mut r = passing_runner();
        let files = r.files();
        check(
            "human-parked",
            &human_gated(None),
            &human_substrate(),
            ExecCfg {
                files: Some(&files),
                decisions: Some(&desk),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn model_route() {
        let mut r = ScriptRunner::new();
        r.on("classify", 1, says_scheduler, 0.1);
        let files = r.files();
        check(
            "model-route",
            &branching(),
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn early_completion() {
        let plan = valid(
            vec![
                task("a", &[], "any", true),
                task("b", &["a"], "any", true),
                task("c", &["b"], "any", true),
                task("d", &[], "any", true),
                epilogue("report", &[], false),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.rounds("b", &[completes]);
        let files = r.files();
        check(
            "early-completion",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                early_completion: true,
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn budget_halt() {
        let plan = valid(
            vec![
                agent("a", &[], "any", true),
                isolated(agent("b", &["a"], "any", false)),
                isolated(agent("c", &["a"], "any", false)),
                task("d", &["a"], "any", false),
                agent("e", &["d"], "any", false),
                task("f", &["d"], "any", false),
                epilogue("report", &[], false),
            ],
            1.0,
        );
        let mut r = ScriptRunner::new();
        r.on("a", 1, || AttemptOutcome::Pass(json!({})), 0.4);
        r.on("b", 1, || AttemptOutcome::Pass(json!({})), 0.4);
        r.on("c", 1, || AttemptOutcome::Pass(json!({})), 0.4);
        let files = r.files();
        check(
            "budget-halt",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn short_circuit() {
        let plan = valid(
            vec![
                task("a", &[], "any", true),
                isolated(task("p", &["a"], "any", true)),
                isolated(task("q", &["a"], "any", true)),
                task("r", &["q"], "any", true),
                task("s", &[], "any", false),
                epilogue("report", &[], false),
            ],
            10.0,
        );
        let mut r = ScriptRunner::new();
        r.on("p", 1, broken, 0.0);
        let files = r.files();
        check(
            "short-circuit",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn plain_block() {
        let plan = plan_of(
            10.0,
            json!([
                with(command("seed", &[]), json!({"emits_files": ["seed.json"]})),
                with(
                    block(
                        "search",
                        &["seed"],
                        json!([
                            with(command("a", &["seed"]), json!({"emits_files": ["a.json"]})),
                            advisory(command("side", &[])),
                            with(command("b", &["a"]), json!({"emits_files": ["b.json"]})),
                        ]),
                    ),
                    json!({"result": "b"}),
                ),
                command("tip", &["search"]),
            ]),
        );
        let mut r = ScriptRunner::new();
        r.outputs.insert("seed".into(), json!({"n": 1}));
        r.outputs.insert("search/a".into(), json!({"n": 2}));
        r.outputs.insert("search/b".into(), json!({"n": 3}));
        r.on("search/side", 1, broken, 0.0);
        let files = r.files();
        check(
            "block-plain",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn loop_block() {
        let plan = plan_of(
            10.0,
            json!([
                looping(
                    "search",
                    &[],
                    json!([
                        agent_value("work", &[]),
                        with(decide(&["work"]), json!({"emits_files": ["notes.md"]})),
                    ]),
                    json!({"rounds": 4}),
                ),
                command("tip", &["search"]),
            ]),
        );
        let mut r = ScriptRunner::new();
        r.outputs
            .insert("search[round-1]/decide".into(), json!({"go": true}));
        r.outputs
            .insert("search[round-2]/decide".into(), json!({"go": false}));
        r.on(
            "search[round-1]/work",
            1,
            || AttemptOutcome::Pass(json!({"tried": 1})),
            0.25,
        );
        r.on(
            "search[round-2]/work",
            1,
            || AttemptOutcome::Pass(json!({"tried": 2})),
            0.5,
        );
        let files = r.files();
        check(
            "block-loop",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn mapped_block() {
        let plan = plan_of(
            10.0,
            json!([
                with(
                    command("seed", &[]),
                    json!({"emits": {"items": "list"}, "emits_files": ["seed.json"]}),
                ),
                advisory(with(
                    block(
                        "each",
                        &["seed"],
                        json!([
                            with(command("a", &["seed"]), json!({"emits_files": ["a.json"]})),
                            with(command("b", &["a"]), json!({"isolation": "worktree"})),
                        ]),
                    ),
                    json!({"over": {"task": "seed", "field": "items"}, "result": "a"}),
                )),
                advisory(with(command("tip", &["each"]), json!({"join": "passed"}))),
            ]),
        );
        let mut r = ScriptRunner::new();
        r.outputs
            .insert("seed".into(), json!({"items": ["x", "y"]}));
        r.outputs.insert("each[x]/a".into(), json!({"n": 1}));
        r.outputs.insert("each[y]/a".into(), json!({"n": 2}));
        r.on("each[y]/b", 1, broken, 0.0);
        let files = r.files();
        check(
            "block-mapped",
            &plan,
            &any_substrate(),
            ExecCfg {
                files: Some(&files),
                ..ExecCfg::default()
            },
            &mut r,
        );
    }

    #[test]
    fn resume_partway_through_a_fanout() {
        resume_from("resume-mid-fanout", "audit[beta]", |_| {});
    }

    #[test]
    fn resume_partway_through_a_revise_loop() {
        resume_from("resume-mid-revise", "repro[round-1]", |r| {
            r.rounds("author", &[drafted]);
            r.rounds("repro", &[approved]);
        });
    }
}
