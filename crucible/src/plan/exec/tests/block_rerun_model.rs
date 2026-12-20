//! Pure model-level invariant proofs for block-internal rerun across topologies, handlers,
//! worktree liveness, digest soundness, UI selectability, and chained reruns.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use serde_json::{Value, json};

use crate::plan::exec::tests::frames::{Ran, broken, dispatched, emitting, plan_of};
use crate::plan::exec::tests::{ScriptRunner, any_substrate, execute};
use crate::plan::exec::{ExecCfg, Prior};
use crate::plan::ir::scope::tests::{block, command, with};
use crate::plan::ir::{TaskName, ValidPlan};
use crate::plan::rerun::{Parent, RerunError, plan as plan_rerun};
use crucible_contract::session::SessionEvent;

fn run_logged(plan: &ValidPlan, prior: Option<&Prior>, r: &mut ScriptRunner) -> Ran {
    let journal = tempfile::NamedTempFile::new().unwrap();
    {
        let mut file = journal.as_file();
        let admitted = crate::plan::session_events::plan_admitted(plan, None);
        writeln!(file, "{}", crucible_contract::session::encode(&admitted)).unwrap();
        if let Some(prior) = prior {
            for (task, result) in prior.rows(plan) {
                if let Some(from) = prior.reused.get(&task.name) {
                    let reused = crate::plan::session_events::reused_result(
                        plan.plan().version,
                        &task,
                        result,
                        from,
                    );
                    writeln!(file, "{}", crucible_contract::session::encode(&reused)).unwrap();
                }
            }
        }
    }
    let mut rows = Vec::new();
    let out = execute(
        plan,
        &any_substrate(),
        ExecCfg {
            prior,
            journal: Some(journal.as_file()),
            ..ExecCfg::default()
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
    {
        let mut file = journal.as_file();
        let shutdown = SessionEvent::Shutdown {
            outcome: if out.valid { "finished" } else { "failed" }.into(),
            reason: "settled".into(),
            dispatches: Some(out.dispatches),
        };
        writeln!(file, "{}", crucible_contract::session::encode(&shutdown)).unwrap();
    }
    let log = std::fs::read_to_string(journal.path()).unwrap();
    Ran { out, rows, log }
}

fn names(list: &[&str]) -> Vec<TaskName> {
    list.iter()
        .map(|name| TaskName((*name).to_owned()))
        .collect()
}

fn assert_rerun_invariants(
    label: &str,
    plan: &ValidPlan,
    parent: &Parent,
    from: &[&str],
    make_runner: &dyn Fn() -> ScriptRunner,
    expected_skipped_frames: &[&str],
    check_spend: bool,
) -> (crate::plan::rerun::Rerun, Ran, ScriptRunner) {
    let rerun = plan_rerun(plan, parent, &names(from))
        .unwrap_or_else(|e| panic!("{label} from={from:?}: rerun::plan failed: {e}"));

    for name in &rerun.reused {
        let probe = plan_rerun(plan, parent, std::slice::from_ref(name));
        assert!(
            probe.is_ok(),
            "{label} from={from:?}: reused row {name} is not a valid --from target: {probe:?}"
        );
    }

    let mut rerun_runner = make_runner();
    let run2 = run_logged(plan, Some(&rerun.prior), &mut rerun_runner);

    let mut fresh_runner = make_runner();
    let fresh = run_logged(plan, None, &mut fresh_runner);

    assert_eq!(
        run2.out.valid, fresh.out.valid,
        "{label} from={from:?}: validity mismatch"
    );
    assert_eq!(
        run2.out.exit, fresh.out.exit,
        "{label} from={from:?}: exit mismatch"
    );
    for task in plan.tasks_topo() {
        let got = run2.out.results.get(&task.name);
        let want = fresh.out.results.get(&task.name);
        assert_eq!(
            got.map(|r| (r.status, &r.output)),
            want.map(|r| (r.status, &r.output)),
            "{label} from={from:?}: task {} diverged from fresh run",
            task.name
        );
    }

    let dispatched_set: BTreeSet<String> = dispatched(&rerun_runner)
        .into_iter()
        .map(str::to_owned)
        .collect();
    for reused_row in rerun.prior.results.keys() {
        assert!(
            !dispatched_set.contains(&reused_row.0),
            "{label} from={from:?}: reused row {reused_row} was dispatched again ({dispatched_set:?})"
        );
    }

    let started: BTreeSet<String> = run2
        .events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, .. } => Some(task),
            _ => None,
        })
        .collect();
    for skipped in expected_skipped_frames {
        assert!(
            !started.contains(*skipped),
            "{label} from={from:?}: passed instance {skipped} re-opened a frame ({started:?})"
        );
    }

    if check_spend {
        let total = run2.out.spent_usd + rerun.prior.reused_usd();
        assert!(
            (total - fresh.out.spent_usd).abs() < 1e-9,
            "{label} from={from:?}: spent ({}) + reused ({}) = {} != fresh ({})",
            run2.out.spent_usd,
            rerun.prior.reused_usd(),
            total,
            fresh.out.spent_usd
        );
    }

    (rerun, run2, rerun_runner)
}

fn plain_block_plan() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            command("seed", &[]),
            with(
                block(
                    "search",
                    &["seed"],
                    json!([
                        command("a", &["seed"]),
                        command("b", &["a"]),
                        command("c", &["b"]),
                    ]),
                ),
                json!({"result": "c"}),
            ),
            command("tip", &["search"]),
        ]),
    )
}

fn mapped_handlers_plan() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "search",
                    &["discover"],
                    json!([
                        command("scan", &[]),
                        command("grade", &["scan"]),
                        command("wrap", &["grade"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "wrap",
                    "catch": [command("diagnose", &[])],
                    "ensure": [command("report", &[])],
                }),
            ),
            command("finish", &["search"]),
        ]),
    )
}

fn mapped_when_plan() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "search",
                    &["discover"],
                    json!([
                        emitting(command("scan", &[]), json!({"broken": "boolean"})),
                        with(
                            command("fix", &["scan"]),
                            json!({"when": {"task": "scan", "field": "broken", "is": [true]}}),
                        ),
                        with(
                            command("verify", &["scan", "fix"]),
                            json!({"optional": ["fix"]}),
                        ),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "verify",
                }),
            ),
            command("finish", &["search"]),
        ]),
    )
}

fn mapped_with_fanout_tasks_plan() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets", "parts"])),
            with(
                command("prep", &["discover"]),
                json!({"over": {"task": "discover", "field": "parts"}}),
            ),
            with(
                block(
                    "search",
                    &["discover", "prep"],
                    json!([
                        with(
                            command("fan", &["discover"]),
                            json!({"over": {"task": "discover", "field": "parts"}}),
                        ),
                        command("grade", &["fan"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "grade",
                }),
            ),
            command("finish", &["search"]),
        ]),
    )
}

fn nested_blocks_plan() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "outer",
                    &["discover"],
                    json!([
                        emitting(command("prep", &[]), json!(["subs"])),
                        with(
                            block(
                                "inner",
                                &["prep"],
                                json!([command("scan", &[]), command("grade", &["scan"]),]),
                            ),
                            json!({
                                "over": {"task": "prep", "field": "subs"},
                                "result": "grade",
                            }),
                        ),
                        command("wrap", &["inner"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "wrap",
                }),
            ),
            command("finish", &["outer"]),
        ]),
    )
}

fn deterministic_runner(outputs: BTreeMap<&'static str, Value>) -> ScriptRunner {
    let mut r = ScriptRunner::new();
    for (k, v) in outputs {
        r.outputs.insert(k.to_owned(), v);
    }
    r
}

#[test]
fn exhaustive_block_rerun_matches_fresh_execution_and_keeps_selectability_invariant() {
    let plain = plain_block_plan();
    let plain_maker = || {
        deterministic_runner(BTreeMap::from([
            ("seed", json!({"v": 1})),
            ("search/a", json!({"step": "a"})),
            ("search/b", json!({"step": "b"})),
            ("search/c", json!({"step": "c"})),
            ("tip", json!({"done": true})),
        ]))
    };
    for fail_at in ["search/a", "search/b", "search/c", "tip"] {
        let mut r1 = plain_maker();
        r1.on(fail_at, 1, broken, 0.1);
        let run1 = run_logged(&plain, None, &mut r1);
        let parent = Parent::from_log("run-1", &run1.log).unwrap();
        assert_rerun_invariants(
            &format!("plain fail={fail_at}"),
            &plain,
            &parent,
            &[],
            &plain_maker,
            &[],
            true,
        );
    }
    let clean_plain = run_logged(&plain, None, &mut plain_maker());
    let plain_parent = Parent::from_log("run-1", &clean_plain.log).unwrap();
    for sel in [&["search/b"][..], &["search/c"][..], &["search"][..]] {
        assert_rerun_invariants(
            "plain explicit",
            &plain,
            &plain_parent,
            sel,
            &plain_maker,
            &[],
            true,
        );
    }

    let handlers = mapped_handlers_plan();
    let handlers_maker = || {
        deterministic_runner(BTreeMap::from([
            ("discover", json!({"targets": ["a", "b"]})),
            ("search[a]/scan", json!({"s": "a1"})),
            ("search[a]/grade", json!({"s": "a2"})),
            ("search[a]/wrap", json!({"s": "a3"})),
            ("search[a]/report", json!({"r": "a"})),
            ("search[b]/scan", json!({"s": "b1"})),
            ("search[b]/grade", json!({"s": "b2"})),
            ("search[b]/wrap", json!({"s": "b3"})),
            ("search[b]/report", json!({"r": "b"})),
            ("finish", json!({"ok": true})),
        ]))
    };
    for fail_at in ["search[b]/scan", "search[b]/grade", "search[b]/wrap"] {
        let mut r1 = handlers_maker();
        r1.on(fail_at, 1, broken, 0.1);
        let run1 = run_logged(&handlers, None, &mut r1);
        let parent = Parent::from_log("run-1", &run1.log).unwrap();
        assert_rerun_invariants(
            &format!("handlers fail={fail_at}"),
            &handlers,
            &parent,
            &[],
            &handlers_maker,
            &["search[a]"],
            true,
        );
    }
    let clean_handlers = run_logged(&handlers, None, &mut handlers_maker());
    let handlers_parent = Parent::from_log("run-1", &clean_handlers.log).unwrap();
    assert_rerun_invariants(
        "handlers from=search[b]/grade",
        &handlers,
        &handlers_parent,
        &["search[b]/grade"],
        &handlers_maker,
        &["search[a]"],
        true,
    );
    assert_rerun_invariants(
        "handlers from=search[b]",
        &handlers,
        &handlers_parent,
        &["search[b]"],
        &handlers_maker,
        &["search[a]"],
        true,
    );
    assert_rerun_invariants(
        "handlers from=search/grade",
        &handlers,
        &handlers_parent,
        &["search/grade"],
        &handlers_maker,
        &[],
        true,
    );
    assert_rerun_invariants(
        "handlers from=search[a]/report",
        &handlers,
        &handlers_parent,
        &["search[a]/report"],
        &handlers_maker,
        &["search[b]"],
        true,
    );

    let when_plan = mapped_when_plan();
    let when_maker = || {
        deterministic_runner(BTreeMap::from([
            ("discover", json!({"targets": ["a", "b"]})),
            ("search[a]/scan", json!({"broken": false})),
            ("search[a]/verify", json!({"ok": "a"})),
            ("search[b]/scan", json!({"broken": false})),
            ("search[b]/verify", json!({"ok": "b"})),
            ("finish", json!({"done": true})),
        ]))
    };
    let mut r1 = when_maker();
    r1.on("search[b]/verify", 1, broken, 0.1);
    let run1 = run_logged(&when_plan, None, &mut r1);
    let when_parent = Parent::from_log("run-1", &run1.log).unwrap();
    let (_, _, when_run2_runner) = assert_rerun_invariants(
        "when NotTaken reuse",
        &when_plan,
        &when_parent,
        &[],
        &when_maker,
        &["search[a]"],
        true,
    );
    assert_eq!(
        dispatched(&when_run2_runner),
        ["search[b]/verify", "finish"]
    );

    let fanout_plan = mapped_with_fanout_tasks_plan();
    let fanout_maker = || {
        deterministic_runner(BTreeMap::from([
            (
                "discover",
                json!({"targets": ["a", "b"], "parts": ["p", "q"]}),
            ),
            ("prep[p]", json!({"p": 1})),
            ("prep[q]", json!({"q": 2})),
            ("search[a]/fan[p]", json!({"v": 1})),
            ("search[a]/fan[q]", json!({"v": 2})),
            ("search[a]/grade", json!({"g": "a"})),
            ("search[b]/fan[p]", json!({"v": 3})),
            ("search[b]/fan[q]", json!({"v": 4})),
            ("search[b]/grade", json!({"g": "b"})),
            ("finish", json!({"done": true})),
        ]))
    };
    let mut r1 = fanout_maker();
    r1.on("search[b]/grade", 1, broken, 0.1);
    let run1 = run_logged(&fanout_plan, None, &mut r1);
    let fanout_parent = Parent::from_log("run-1", &run1.log).unwrap();
    let (fanout_rerun, _, fanout_run2_runner) = assert_rerun_invariants(
        "fanout selectability",
        &fanout_plan,
        &fanout_parent,
        &[],
        &fanout_maker,
        &["search[a]"],
        true,
    );
    assert!(!fanout_rerun.reused.contains(&TaskName::from("prep[p]")));
    assert!(
        !fanout_rerun
            .reused
            .contains(&TaskName::from("search[b]/fan[p]"))
    );
    assert!(fanout_rerun.reused.contains(&TaskName::from("prep")));
    assert!(
        fanout_rerun
            .reused
            .contains(&TaskName::from("search[b]/fan"))
    );
    assert_eq!(
        dispatched(&fanout_run2_runner),
        ["search[b]/grade", "finish"]
    );

    let nested = nested_blocks_plan();
    let nested_maker = || {
        deterministic_runner(BTreeMap::from([
            ("discover", json!({"targets": ["a", "b"]})),
            ("outer[a]/prep", json!({"subs": ["x", "y"]})),
            ("outer[a]/inner[x]/scan", json!({"v": 1})),
            ("outer[a]/inner[x]/grade", json!({"v": 2})),
            ("outer[a]/inner[y]/scan", json!({"v": 3})),
            ("outer[a]/inner[y]/grade", json!({"v": 4})),
            ("outer[a]/wrap", json!({"w": "a"})),
            ("outer[b]/prep", json!({"subs": ["x", "y"]})),
            ("outer[b]/inner[x]/scan", json!({"v": 5})),
            ("outer[b]/inner[x]/grade", json!({"v": 6})),
            ("outer[b]/inner[y]/scan", json!({"v": 7})),
            ("outer[b]/inner[y]/grade", json!({"v": 8})),
            ("outer[b]/wrap", json!({"w": "b"})),
            ("finish", json!({"done": true})),
        ]))
    };
    let mut r1 = nested_maker();
    r1.on("outer[b]/inner[y]/grade", 1, broken, 0.1);
    let run1 = run_logged(&nested, None, &mut r1);
    let nested_parent = Parent::from_log("run-1", &run1.log).unwrap();
    let (_, _, nested_run2_runner) = assert_rerun_invariants(
        "nested failure auto-resume",
        &nested,
        &nested_parent,
        &[],
        &nested_maker,
        &["outer[a]", "outer[b]/inner[x]"],
        true,
    );
    assert_eq!(
        dispatched(&nested_run2_runner),
        ["outer[b]/inner[y]/grade", "outer[b]/wrap", "finish"]
    );
    let (_, _, wildcard_runner) = assert_rerun_invariants(
        "nested wildcard outer/inner/grade",
        &nested,
        &nested_parent,
        &["outer/inner/grade"],
        &nested_maker,
        &[],
        true,
    );
    assert_eq!(
        dispatched(&wildcard_runner),
        [
            "outer[a]/inner[x]/grade",
            "outer[a]/inner[y]/grade",
            "outer[a]/wrap",
            "outer[b]/inner[x]/grade",
            "outer[b]/inner[y]/grade",
            "outer[b]/wrap",
            "finish",
        ]
    );
}

#[test]
fn worktree_liveness_invariant_holds_across_sibling_and_sequential_blocks() {
    let plan = plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            command("side", &["discover"]),
            with(
                block(
                    "first",
                    &["discover"],
                    json!([command("scan", &[]), command("grade", &["scan"])]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "isolation": "block",
                    "result": "grade",
                }),
            ),
            with(
                block(
                    "second",
                    &["discover", "first"],
                    json!([command("scan", &[]), command("grade", &["scan"])]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "isolation": "block",
                    "result": "grade",
                }),
            ),
            command("finish", &["side", "second"]),
        ]),
    );
    let maker = || {
        deterministic_runner(BTreeMap::from([
            ("discover", json!({"targets": ["a", "b"]})),
            ("side", json!({"s": true})),
            ("first[a]/scan", json!({"v": 1})),
            ("first[a]/grade", json!({"v": 2})),
            ("first[b]/scan", json!({"v": 3})),
            ("first[b]/grade", json!({"v": 4})),
            ("second[a]/scan", json!({"v": 5})),
            ("second[a]/grade", json!({"v": 6})),
            ("second[b]/scan", json!({"v": 7})),
            ("second[b]/grade", json!({"v": 8})),
            ("finish", json!({"done": true})),
        ]))
    };

    let mut r1 = maker();
    r1.on("second[b]/grade", 1, broken, 0.1);
    let run1 = run_logged(&plan, None, &mut r1);
    let parent = Parent::from_log("run-1", &run1.log).unwrap();

    let (rerun, _, run2_runner) = assert_rerun_invariants(
        "sibling side + worktree second[b]",
        &plan,
        &parent,
        &["side"],
        &maker,
        &["first[a]", "first[b]", "second[a]"],
        true,
    );
    assert_eq!(
        rerun.worktrees,
        BTreeSet::from([TaskName::from("second[b]")])
    );
    assert_eq!(
        dispatched(&run2_runner),
        ["side", "second[b]/grade", "finish"]
    );
    assert!(
        run2_runner.kept.len() >= 2,
        "expected keep_worktrees snapshots after side and after second[b], got {:?}",
        run2_runner.kept
    );
    assert!(
        run2_runner.kept[0].contains("second[b]"),
        "second[b] was pruned when side ran before second[b] opened: {:?}",
        run2_runner.kept
    );
    assert!(
        !run2_runner.kept.last().unwrap().contains("second[b]"),
        "second[b] was not pruned after settling: {:?}",
        run2_runner.kept
    );

    let full_instance = plan_rerun(&plan, &parent, &names(&["second[b]/scan"])).unwrap();
    assert!(
        full_instance.worktrees.is_empty(),
        "re-running an entire worktree instance from its first task must not require parent memory: {:?}",
        full_instance.worktrees
    );

    let mut r_blocked = maker();
    r_blocked.on("first[a]/scan", 1, broken, 0.1);
    let run_blocked = run_logged(&plan, None, &mut r_blocked);
    let blocked_parent = Parent::from_log("run-blocked", &run_blocked.log).unwrap();
    let blocked_rerun = plan_rerun(&plan, &blocked_parent, &[]).unwrap();
    assert!(
        blocked_rerun.worktrees.is_empty(),
        "an instance that failed at its first task or never opened must not demand parent worktree memory: {:?}",
        blocked_rerun.worktrees
    );
}

#[test]
fn chained_reruns_preserve_equivalence_and_reopen_previously_skipped_instances() {
    let plan = mapped_handlers_plan();
    let maker = || {
        deterministic_runner(BTreeMap::from([
            ("discover", json!({"targets": ["a", "b"]})),
            ("search[a]/scan", json!({"s": "a1"})),
            ("search[a]/grade", json!({"s": "a2"})),
            ("search[a]/wrap", json!({"s": "a3"})),
            ("search[a]/report", json!({"r": "a"})),
            ("search[b]/scan", json!({"s": "b1"})),
            ("search[b]/grade", json!({"s": "b2"})),
            ("search[b]/wrap", json!({"s": "b3"})),
            ("search[b]/report", json!({"r": "b"})),
            ("finish", json!({"ok": true})),
        ]))
    };

    let mut r1 = maker();
    r1.on("search[b]/grade", 1, broken, 0.1);
    let run1 = run_logged(&plan, None, &mut r1);
    let p1 = Parent::from_log("run-1", &run1.log).unwrap();

    let (_, run2, run2_runner) = assert_rerun_invariants(
        "chain run1->run2",
        &plan,
        &p1,
        &[],
        &maker,
        &["search[a]"],
        true,
    );
    assert_eq!(
        dispatched(&run2_runner),
        [
            "search[b]/grade",
            "search[b]/wrap",
            "search[b]/report",
            "finish"
        ]
    );

    let p2 = Parent::from_log("run-2", &run2.log).unwrap();
    let (rerun3, _, run3_runner) = assert_rerun_invariants(
        "chain run2->run3 reopening skipped search[a]",
        &plan,
        &p2,
        &["search[a]/grade"],
        &maker,
        &["search[b]"],
        true,
    );
    assert_eq!(
        dispatched(&run3_runner),
        [
            "search[a]/grade",
            "search[a]/wrap",
            "search[a]/report",
            "finish"
        ]
    );
    assert_eq!(
        rerun3
            .prior
            .reused
            .get(&TaskName::from("search[a]/scan"))
            .map(String::as_str),
        Some("run-1"),
        "a row settled in run-1 and carried through run-2 still credits run-1"
    );
    assert_eq!(
        rerun3
            .prior
            .reused
            .get(&TaskName::from("search[b]"))
            .map(String::as_str),
        Some("run-2"),
        "an instance settled in run-2 credits run-2"
    );
}

#[test]
fn block_header_and_inner_edits_refuse_partial_reuse_until_selected() {
    let base = mapped_handlers_plan();
    let maker = || {
        deterministic_runner(BTreeMap::from([
            ("discover", json!({"targets": ["a", "b"]})),
            ("search[a]/scan", json!({"s": "a1"})),
            ("search[a]/grade", json!({"s": "a2"})),
            ("search[a]/wrap", json!({"s": "a3"})),
            ("search[a]/report", json!({"r": "a"})),
            ("search[b]/scan", json!({"s": "b1"})),
            ("search[b]/grade", json!({"s": "b2"})),
            ("search[b]/wrap", json!({"s": "b3"})),
            ("search[b]/report", json!({"r": "b"})),
            ("finish", json!({"ok": true})),
        ]))
    };
    let mut r1 = maker();
    r1.on("search[b]/grade", 1, broken, 0.1);
    let run1 = run_logged(&base, None, &mut r1);
    let parent = Parent::from_log("run-1", &run1.log).unwrap();

    let header_mutated_isolation = plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "search",
                    &["discover"],
                    json!([
                        command("scan", &[]),
                        command("grade", &["scan"]),
                        command("wrap", &["grade"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "isolation": "block",
                    "result": "wrap",
                    "catch": [command("diagnose", &[])],
                    "ensure": [command("report", &[])],
                }),
            ),
            command("finish", &["search"]),
        ]),
    );
    assert!(matches!(
        plan_rerun(&header_mutated_isolation, &parent, &[]),
        Err(RerunError::DefinitionsChanged(changed)) if !changed.is_empty()
    ));
    assert!(plan_rerun(&header_mutated_isolation, &parent, &names(&["search"])).is_ok());

    let header_mutated_result = plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "search",
                    &["discover"],
                    json!([
                        command("scan", &[]),
                        command("grade", &["scan"]),
                        command("wrap", &["grade"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "grade",
                    "catch": [command("diagnose", &[])],
                    "ensure": [command("report", &[])],
                }),
            ),
            command("finish", &["search"]),
        ]),
    );
    assert!(matches!(
        plan_rerun(&header_mutated_result, &parent, &[]),
        Err(RerunError::DefinitionsChanged(changed)) if !changed.is_empty()
    ));

    let edited_catch_only = plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "search",
                    &["discover"],
                    json!([
                        command("scan", &[]),
                        command("grade", &["scan"]),
                        command("wrap", &["grade"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "wrap",
                    "catch": [with(command("diagnose", &[]), json!({"command": "echo diag"}))],
                    "ensure": [command("report", &[])],
                }),
            ),
            command("finish", &["search"]),
        ]),
    );
    assert!(
        plan_rerun(&edited_catch_only, &parent, &[]).is_ok(),
        "editing an un-run catch handler must not refuse reusing a passed instance"
    );

    let edited_reused_inner = plan_of(
        10.0,
        json!([
            emitting(command("discover", &[]), json!(["targets"])),
            with(
                block(
                    "search",
                    &["discover"],
                    json!([
                        with(command("scan", &[]), json!({"command": "echo changed"})),
                        command("grade", &["scan"]),
                        command("wrap", &["grade"]),
                    ]),
                ),
                json!({
                    "over": {"task": "discover", "field": "targets"},
                    "result": "wrap",
                    "catch": [command("diagnose", &[])],
                    "ensure": [command("report", &[])],
                }),
            ),
            command("finish", &["search"]),
        ]),
    );
    assert!(matches!(
        plan_rerun(&edited_reused_inner, &parent, &[]),
        Err(RerunError::DefinitionsChanged(changed))
            if changed.contains(&TaskName::from("search/scan"))
    ));
}
