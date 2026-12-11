//! Resuming a run cut inside a block or between a loop's rounds, and rerunning around a block.

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::ScriptRunner;
use crate::plan::exec::tests::frames::{Ran, broken, plan_of, run};
use crate::plan::exec::tests::loops::{decide, looping};
use crate::plan::exec::{ExecCfg, Prior, row_task};
use crate::plan::ir::limits::{PREV_INPUT, ROUND_INPUT};
use crate::plan::ir::scope::tests::{agent, block, command, with};
use crate::plan::ir::{TaskName, ValidPlan};
use crucible_contract::session::{SessionEvent, TaskStatus};

pub(crate) fn cut_after(log: &str, last: impl Fn(&SessionEvent) -> bool) -> String {
    let mut kept = String::new();
    for raw in log.lines() {
        kept.push_str(raw);
        kept.push('\n');
        if crucible_contract::session::decode(raw).is_some_and(|event| last(&event)) {
            return kept;
        }
    }
    panic!("the cut point never came")
}

pub(crate) fn row(path: &str) -> impl Fn(&SessionEvent) -> bool + '_ {
    move |event| matches!(event, SessionEvent::TaskResult { task, .. } if task == path)
}

pub(crate) fn frame(path: &str) -> impl Fn(&SessionEvent) -> bool + '_ {
    move |event| matches!(event, SessionEvent::FrameStarted { task, .. } if task == path)
}

pub(crate) fn fold(log: &str, plan: &ValidPlan) -> Prior {
    crate::plan::resume::fold(log, plan, std::time::Duration::ZERO).unwrap()
}

pub(crate) fn resume(plan: &ValidPlan, prior: &Prior, r: &mut ScriptRunner, early: bool) -> Ran {
    run(
        plan,
        ExecCfg {
            prior: Some(prior),
            early_completion: early,
            ..ExecCfg::default()
        },
        r,
    )
}

pub(crate) fn frames_started(ran: &Ran) -> Vec<String> {
    ran.events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::FrameStarted { task, .. } => Some(task),
            _ => None,
        })
        .collect()
}

pub(crate) fn dispatched(r: &ScriptRunner) -> Vec<&str> {
    r.dispatched.iter().map(|(name, _)| name.as_str()).collect()
}

fn plain() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            command("seed", &[]),
            with(
                block(
                    "search",
                    &["seed"],
                    json!([command("a", &["seed"]), command("b", &["a"])])
                ),
                json!({"result": "b"}),
            ),
            command("tip", &["search"]),
        ]),
    )
}

fn plain_runner() -> ScriptRunner {
    let mut r = ScriptRunner::new();
    r.outputs.insert("search/a".into(), json!({"from": "a"}));
    r.outputs.insert("search/b".into(), json!({"from": "b"}));
    r
}

#[test]
fn a_run_cut_inside_a_block_enters_its_frame_again_and_dispatches_only_what_is_left() {
    let plan = plain();
    let first = run(&plan, ExecCfg::default(), &mut plain_runner());
    let prior = fold(&cut_after(&first.log, row("search/a")), &plan);
    assert_eq!(
        prior
            .frames
            .keys()
            .map(TaskName::as_str)
            .collect::<Vec<_>>(),
        ["search"]
    );
    let mut r = plain_runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(dispatched(&r), ["search/b", "tip"]);
    assert_eq!(ran.names(), ["search/b", "search", "tip"]);
    assert_eq!(
        r.seen_values["search/b"][&TaskName::from("a")],
        json!({"from": "a"})
    );
    assert!(
        frames_started(&ran).is_empty(),
        "the frame is not begun twice"
    );
    assert_eq!(
        ran.out.results[&TaskName::from("search")].output,
        Some(json!({"from": "b"}))
    );
    assert!(ran.out.valid);
}

#[test]
fn a_frame_that_began_before_anything_in_it_settled_is_entered_again() {
    let plan = plain();
    let first = run(&plan, ExecCfg::default(), &mut plain_runner());
    let prior = fold(&cut_after(&first.log, frame("search")), &plan);
    let mut r = plain_runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(dispatched(&r), ["search/a", "search/b", "tip"]);
    assert!(frames_started(&ran).is_empty());
}

#[test]
fn a_folded_required_failure_still_stops_its_frame() {
    let plan = plan_of(
        10.0,
        json!([with(
            block(
                "search",
                &[],
                json!([command("a", &[]), command("b", &["a"]), command("c", &[])])
            ),
            json!({"required": false}),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("search/a", 1, broken, 0.0);
    let first = run(&plan, ExecCfg::default(), &mut r);
    let prior = fold(&cut_after(&first.log, row("search/a")), &plan);
    let mut r = ScriptRunner::new();
    let ran = resume(&plan, &prior, &mut r, false);
    assert!(r.dispatched.is_empty());
    assert_eq!(ran.status("search/b"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("search/c"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("search"), Some(TaskStatus::Fail));
}

#[test]
fn a_folded_early_completion_keeps_its_frame_concluded() {
    let plan = plain();
    let mut r = plain_runner();
    r.on(
        "search/a",
        1,
        || AttemptOutcome::Pass(json!({"complete": true})),
        0.0,
    );
    let first = run(
        &plan,
        ExecCfg {
            early_completion: true,
            ..ExecCfg::default()
        },
        &mut r,
    );
    let prior = fold(&cut_after(&first.log, row("search/a")), &plan);
    let mut r = plain_runner();
    let ran = resume(&plan, &prior, &mut r, true);
    assert_eq!(dispatched(&r), ["tip"]);
    assert_eq!(ran.names(), ["search", "tip"]);
}

fn looped() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([agent("work", &[]), decide(&["work"])]),
                json!({"rounds": 3}),
            ),
            command("tip", &["search"]),
        ]),
    )
}

fn loop_runner() -> ScriptRunner {
    let mut r = ScriptRunner::new();
    for n in 1..=3 {
        r.outputs.insert(
            format!("search[round-{n}]/decide"),
            json!({"go": true, "round": n}),
        );
    }
    r
}

fn round_and_prev(
    r: &ScriptRunner,
    path: &str,
) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
    let inputs = &r.seen_values[path];
    (
        inputs.get(&TaskName::reserved(ROUND_INPUT)).cloned(),
        inputs.get(&TaskName::reserved(PREV_INPUT)).cloned(),
    )
}

#[test]
fn a_run_cut_between_rounds_begins_the_next_round_from_the_folded_rows() {
    let plan = looped();
    let first = run(&plan, ExecCfg::default(), &mut loop_runner());
    let prior = fold(&cut_after(&first.log, row("search[round-1]")), &plan);
    let mut r = loop_runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(
        dispatched(&r),
        [
            "search[round-2]/work",
            "search[round-2]/decide",
            "search[round-3]/work",
            "search[round-3]/decide",
            "tip",
        ]
    );
    assert_eq!(frames_started(&ran), ["search[round-2]", "search[round-3]"]);
    assert_eq!(
        round_and_prev(&r, "search[round-2]/work"),
        (Some(json!(2)), Some(json!({"go": true, "round": 1})))
    );
    let search = &ran.out.results[&TaskName::from("search")];
    assert_eq!(search.output, Some(json!({"go": true, "round": 3})));
    assert_eq!(
        search.cost_usd,
        first.out.results[&TaskName::from("search")].cost_usd,
        "the block row sums the folded round with the live ones"
    );
}

#[test]
fn a_run_cut_inside_a_round_finishes_that_round_with_the_same_round_and_prev() {
    let plan = looped();
    let first = run(&plan, ExecCfg::default(), &mut loop_runner());
    let prior = fold(&cut_after(&first.log, row("search[round-2]/work")), &plan);
    let mut r = loop_runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(
        dispatched(&r),
        [
            "search[round-2]/decide",
            "search[round-3]/work",
            "search[round-3]/decide",
            "tip",
        ]
    );
    assert_eq!(frames_started(&ran), ["search[round-3]"]);
    assert_eq!(
        round_and_prev(&r, "search[round-2]/decide"),
        (Some(json!(2)), Some(json!({"go": true, "round": 1})))
    );
    assert_eq!(
        ran.names()[..2],
        ["search[round-2]/decide", "search[round-2]"]
    );
}

#[test]
fn a_resumed_loop_measures_its_duration_from_the_first_rounds_logged_start() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([decide(&[])]),
            json!({"duration": "1h"}),
        )]),
    );
    let mut r = loop_runner();
    r.outputs
        .insert("search[round-2]/decide".into(), json!({"go": false}));
    let first = run(&plan, ExecCfg::default(), &mut r);
    let cut = cut_after(&first.log, row("search[round-1]"));
    let fresh = fold(&cut, &plan);
    let mut r = loop_runner();
    resume(&plan, &fresh, &mut r, false);
    assert_eq!(dispatched(&r)[0], "search[round-2]/decide");
    let at = &fresh.frames[&TaskName::from("search[round-1]")];
    let long_ago = cut.replace(at.as_str(), "2020-01-01T00:00:00Z");
    let stale = fold(&long_ago, &plan);
    let mut r = loop_runner();
    let ran = resume(&plan, &stale, &mut r, false);
    assert!(
        r.dispatched.is_empty(),
        "an hour passed while the run was down"
    );
    assert_eq!(ran.names(), ["search"]);
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
}

#[test]
fn a_folded_run_counts_each_rows_spend_once_through_its_covering_rows() {
    let plan = looped();
    let mut r = loop_runner();
    for n in 1..=3 {
        r.on(
            &format!("search[round-{n}]/work"),
            1,
            || AttemptOutcome::Pass(json!({})),
            0.25,
        );
    }
    let first = run(&plan, ExecCfg::default(), &mut r);
    assert_eq!(first.out.spent_usd, 0.75);
    assert_eq!(fold(&first.log, &plan).spent_usd(), 0.75);
    let mid = fold(&cut_after(&first.log, row("search[round-2]/work")), &plan);
    assert_eq!(mid.spent_usd(), 0.5);
    let resumed = resume(&plan, &mid, &mut r, false);
    assert_eq!(resumed.out.spent_usd, 0.75);
}

#[test]
fn a_row_names_its_task_at_any_depth() {
    let plan = plan_of(
        10.0,
        json!([
            command("seed", &[]),
            looping(
                "search",
                &[],
                json!([
                    with(
                        block(
                            "inner",
                            &[],
                            json!([
                                command("fix", &[]),
                                with(
                                    command("check", &["fix"]),
                                    json!({"revise": {"tasks": ["fix"], "max_rounds": 2}}),
                                )
                            ])
                        ),
                        json!({}),
                    ),
                    decide(&["inner"]),
                ]),
                json!({"rounds": 3}),
            ),
        ]),
    );
    for (name, kind) in [
        ("seed", Some("command")),
        ("search", Some("block")),
        ("search[round-2]", Some("block")),
        ("search[round-2]/decide", Some("command")),
        ("search[round-2]/inner", Some("block")),
        ("search[round-2]/inner/fix[round-2]", Some("command")),
        ("search[round-2]/inner/check", Some("command")),
        ("search[round-4]", None),
        ("search[round-4]/decide", None),
        ("search/decide", None),
        ("search[round-1]/inner/fix[round-3]", None),
        ("search[round-1]/missing", None),
        ("seed/x", None),
        ("search[round-1]/inner[round-1]/fix", None),
    ] {
        let task = row_task(&plan, &TaskName::from(name));
        assert_eq!(task.as_ref().map(|t| t.task.label()), kind, "{name}");
        if let Some(task) = task {
            assert_eq!(task.name.as_str(), name);
        }
    }
}

fn with_shutdown(log: &str) -> String {
    let shutdown = SessionEvent::Shutdown {
        outcome: "finished".into(),
        reason: "completed".into(),
        dispatches: None,
    };
    format!("{log}{}\n", crucible_contract::session::encode(&shutdown))
}

#[test]
fn a_rerun_reuses_a_root_block_whole_or_reruns_it_whole() {
    let plan = plain();
    let first = run(&plan, ExecCfg::default(), &mut plain_runner());
    let parent =
        crate::plan::rerun::Parent::from_log("parent", &with_shutdown(&first.log)).unwrap();

    let from_tip = crate::plan::rerun::plan(&plan, &parent, &["tip".into()]).unwrap();
    assert!(from_tip.reused.contains(&TaskName::from("search")));
    assert_eq!(
        from_tip
            .prior
            .order
            .iter()
            .map(TaskName::as_str)
            .collect::<Vec<_>>(),
        ["seed", "search/a", "search/b", "search"]
    );
    let mut r = plain_runner();
    let ran = resume(&plan, &from_tip.prior, &mut r, false);
    assert_eq!(dispatched(&r), ["tip"]);
    assert_eq!(ran.names(), ["tip"]);

    let from_search = crate::plan::rerun::plan(&plan, &parent, &["search".into()]).unwrap();
    assert!(from_search.rerun.contains(&TaskName::from("search")));
    assert_eq!(
        from_search
            .prior
            .order
            .iter()
            .map(TaskName::as_str)
            .collect::<Vec<_>>(),
        ["seed"],
        "no row from inside a block that reruns"
    );
    let mut r = plain_runner();
    resume(&plan, &from_search.prior, &mut r, false);
    assert_eq!(dispatched(&r), ["search/a", "search/b", "tip"]);
}

#[test]
fn a_rerun_cannot_select_a_task_inside_a_block() {
    let plan = plain();
    let first = run(&plan, ExecCfg::default(), &mut plain_runner());
    let parent =
        crate::plan::rerun::Parent::from_log("parent", &with_shutdown(&first.log)).unwrap();
    assert!(matches!(
        crate::plan::rerun::plan(&plan, &parent, &["search/b".into()]),
        Err(crate::plan::rerun::RerunError::UnknownTask(task)) if task == "search/b"
    ));
}

#[test]
fn a_nested_task_carries_a_definition_digest_that_its_root_block_covers() {
    let digests = |body: serde_json::Value| {
        let plan = plan_of(
            10.0,
            json!([command("seed", &[]), block("search", &["seed"], body)]),
        );
        let SessionEvent::PlanAdmitted { tasks, nested, .. } =
            crate::plan::session_events::plan_admitted(&plan, None)
        else {
            panic!("not an admitted plan");
        };
        let of = |wire: &[crucible_contract::session::PlanTaskWire], name: &str| {
            wire.iter()
                .find(|t| t.name == name)
                .map(|t| t.definition.clone())
                .unwrap()
        };
        (
            of(&tasks, "seed"),
            of(&tasks, "search"),
            of(&nested, "search/a"),
            of(&nested, "search/b"),
        )
    };
    let before = digests(json!([command("a", &["seed"]), command("b", &["a"])]));
    let after = digests(json!([
        with(command("a", &["seed"]), json!({"command": "make"})),
        command("b", &["a"]),
    ]));
    assert!(!before.2.is_empty() && !before.3.is_empty());
    assert_eq!(
        before.0, after.0,
        "a root task outside the block keeps its digest"
    );
    assert_ne!(before.1, after.1, "the block's digest covers its body");
    assert_ne!(before.2, after.2);
    assert_ne!(
        before.3, after.3,
        "a nested dependent's digest follows its dependency"
    );
}

#[test]
fn a_rerun_that_reuses_a_block_needs_the_captured_sets_of_the_tasks_inside_it() {
    let plan = plan_of(
        10.0,
        json!([
            with(
                block(
                    "search",
                    &[],
                    json!([
                        with(command("a", &[]), json!({"emits_files": ["a.json"]})),
                        with(
                            command("m", &["a"]),
                            json!({"over": ["x"], "emits_files": ["m.json"]}),
                        ),
                        with(
                            command("b", &["a"]),
                            json!({"revise": {"task": "a", "max_rounds": 2}}),
                        ),
                    ]),
                ),
                json!({"result": "a"}),
            ),
            command("tip", &["search"]),
        ]),
    );
    let first = run(&plan, ExecCfg::default(), &mut ScriptRunner::new());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("session.jsonl"), with_shutdown(&first.log)).unwrap();
    let start =
        crate::plan::resume::RunStart::begin("parent", "abc".into(), "tree".into(), &plan, None);
    crate::plan::rerun::write_git_memory(dir.path(), &start, &[], &[]).unwrap();
    let parent = crate::plan::rerun::ParentDir::read(dir.path()).unwrap();
    let rerun = crate::plan::rerun::plan(&plan, &parent.parent, &["tip".into()]).unwrap();
    assert!(rerun.reused.contains(&TaskName::from("search")));
    let missing = |rerun: &crate::plan::rerun::Rerun| match rerun.evidence(&plan, &parent) {
        Err(crate::plan::rerun::RerunError::MissingEvidence(what)) => Some(what),
        Err(other) => panic!("{other}"),
        Ok(_) => None,
    };
    let captured = crate::plan::files::CapturedFiles::new(dir.path());
    assert_eq!(
        missing(&rerun).as_deref(),
        Some("captured files of search/a")
    );
    std::fs::create_dir_all(captured.dir(&"search/a".into())).unwrap();
    assert_eq!(
        missing(&rerun).as_deref(),
        Some("captured files of search/m[x]"),
        "an instance inside a block owes its set; a revise round row and a mapped node do not"
    );
    std::fs::create_dir_all(captured.dir(&"search/m[x]".into())).unwrap();
    assert_eq!(missing(&rerun), None);
    let state = tempfile::tempdir().unwrap();
    rerun.restore_captured(&parent, state.path()).unwrap();
    let restored = crate::plan::files::CapturedFiles::new(state.path());
    assert!(restored.has(&"search/a".into()));
    assert!(restored.has(&"search/m[x]".into()));
}

fn mapped() -> ValidPlan {
    plan_of(
        10.0,
        json!([
            with(
                block(
                    "each",
                    &[],
                    json!([command("x", &[]), command("y", &["x"])])
                ),
                json!({"over": ["a", "b", "c"], "result": "y"}),
            ),
            command("tip", &["each"]),
        ]),
    )
}

fn mapped_runner() -> ScriptRunner {
    let mut r = ScriptRunner::new();
    for key in ["a", "b", "c"] {
        r.outputs
            .insert(format!("each[{key}]/y"), json!({ "from": key }));
    }
    r
}

#[test]
fn a_run_cut_mid_fanout_enters_each_begun_item_again_and_dispatches_only_what_is_left() {
    let plan = mapped();
    let first = run(&plan, ExecCfg::default(), &mut mapped_runner());
    let prior = fold(&cut_after(&first.log, row("each[b]/x")), &plan);
    assert_eq!(
        prior
            .frames
            .keys()
            .map(TaskName::as_str)
            .collect::<Vec<_>>(),
        ["each[a]", "each[b]", "each[c]"]
    );
    let mut r = mapped_runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(
        dispatched(&r),
        ["each[b]/y", "each[c]/x", "each[c]/y", "tip"]
    );
    assert_eq!(
        ran.names(),
        [
            "each[b]/y",
            "each[b]",
            "each[c]/x",
            "each[c]/y",
            "each[c]",
            "each",
            "tip"
        ]
    );
    assert!(frames_started(&ran).is_empty());
    assert_eq!(
        r.seen_values["each[b]/y"][&TaskName::reserved(crate::plan::ir::ITEM_INPUT)],
        json!("b")
    );
    assert_eq!(
        r.seen_values["tip"][&TaskName::from("each")]["outputs"],
        json!({"a": {"from": "a"}, "b": {"from": "b"}, "c": {"from": "c"}})
    );
    assert_eq!(
        ran.out.results[&TaskName::from("each")],
        first.out.results[&TaskName::from("each")]
    );
}

#[test]
fn a_run_cut_after_the_first_item_began_starts_the_rest_anew() {
    let plan = mapped();
    let first = run(&plan, ExecCfg::default(), &mut mapped_runner());
    let prior = fold(&cut_after(&first.log, frame("each[a]")), &plan);
    let mut r = mapped_runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(frames_started(&ran), ["each[b]", "each[c]"]);
    assert_eq!(
        dispatched(&r),
        [
            "each[a]/x",
            "each[a]/y",
            "each[b]/x",
            "each[b]/y",
            "each[c]/x",
            "each[c]/y",
            "tip"
        ]
    );
    assert!(ran.out.valid);
}

#[test]
fn a_resumed_frame_stays_concluded_by_an_item_that_completed_early() {
    let plan = plan_of(
        10.0,
        json!([crate::plan::exec::tests::handlers::handled(
            block(
                "b",
                &[],
                json!([
                    with(command("x", &[]), json!({"over": ["a", "b"]})),
                    command("y", &["x"]),
                ])
            ),
            json!([]),
            json!([command("tidy", &[])]),
        )]),
    );
    let runner = || {
        let mut r = ScriptRunner::new();
        r.outputs
            .insert("b/x[a]".into(), json!({"complete": true, "reason": "done"}));
        r
    };
    let mut r = runner();
    let early = ExecCfg {
        early_completion: true,
        ..ExecCfg::default()
    };
    let first = run(&plan, early, &mut r);
    assert_eq!(dispatched(&r), ["b/x[a]", "b/x[b]", "b/tidy"]);
    let prior = fold(&cut_after(&first.log, row("b/x")), &plan);
    let mut r = runner();
    let ran = resume(&plan, &prior, &mut r, true);
    assert_eq!(dispatched(&r), ["b/tidy"]);
    assert_eq!(ran.status("b/y"), None);
    assert_eq!(ran.status("b"), Some(TaskStatus::Pass));
}
