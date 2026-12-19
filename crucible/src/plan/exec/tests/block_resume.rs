//! Resuming a run cut inside a block or between a loop's rounds, and rerunning around a block.

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::frames::{Ran, broken, dispatched, looping, plan_of, run};
use crate::plan::exec::tests::{ScriptRunner, completing_cfg};
use crate::plan::exec::{ExecCfg, Prior};
use crate::plan::ir::limits::{PREV_INPUT, ROUND_INPUT};
use crate::plan::ir::scope::tests::{agent, block, command, decide, with};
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

fn with_shutdown(log: &str) -> String {
    let shutdown = SessionEvent::Shutdown {
        outcome: "finished".into(),
        reason: "completed".into(),
        dispatches: None,
    };
    format!("{log}{}\n", crucible_contract::session::encode(&shutdown))
}

#[test]
fn a_run_cut_inside_a_plain_block_reenters_the_frame_and_runs_what_is_left() {
    let plan = plain();
    let first = run(&plan, ExecCfg::default(), &mut plain_runner());
    for (cut, left) in [
        (
            cut_after(&first.log, frame("search")),
            &["search/a", "search/b", "tip"][..],
        ),
        (
            cut_after(&first.log, row("search/a")),
            &["search/b", "tip"][..],
        ),
    ] {
        let prior = fold(&cut, &plan);
        let mut r = plain_runner();
        let ran = resume(&plan, &prior, &mut r, false);
        assert_eq!(dispatched(&r), left);
        assert!(ran.frames_started().is_empty());
        assert_eq!(ran.row("search").output, Some(json!({"from": "b"})));
        assert!(ran.out.valid);
        if left.len() == 2 {
            assert_eq!(
                r.seen_values["search/b"][&TaskName::from("a")],
                json!({"from": "a"})
            );
        }
    }
}

#[test]
fn a_folded_required_failure_or_early_completion_keeps_its_frame_stopped() {
    let fail_plan = plan_of(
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
    let first = run(&fail_plan, ExecCfg::default(), &mut r);
    let prior = fold(&cut_after(&first.log, row("search/a")), &fail_plan);
    let mut r = ScriptRunner::new();
    let ran = resume(&fail_plan, &prior, &mut r, false);
    assert!(r.dispatched.is_empty());
    assert_eq!(ran.status("search/b"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("search/c"), Some(TaskStatus::Blocked));
    assert_eq!(ran.status("search"), Some(TaskStatus::Fail));

    let plan = plain();
    let mut r = plain_runner();
    r.on(
        "search/a",
        1,
        || AttemptOutcome::Pass(json!({"complete": true})),
        0.0,
    );
    let first = run(&plan, completing_cfg(), &mut r);
    let prior = fold(&cut_after(&first.log, row("search/a")), &plan);
    let mut r = plain_runner();
    let ran = resume(&plan, &prior, &mut r, true);
    assert_eq!(dispatched(&r), ["tip"]);
    assert_eq!(ran.names(), ["search", "tip"]);
}

#[test]
fn a_run_cut_between_or_inside_loop_rounds_preserves_round_prev_and_spend() {
    let plan = plan_of(
        10.0,
        json!([
            looping(
                "search",
                &[],
                json!([agent("work", &[]), decide(&["work"])]),
                json!({"rounds": 3})
            ),
            command("tip", &["search"]),
        ]),
    );
    let runner = || {
        let mut r = ScriptRunner::new();
        for n in 1..=3 {
            r.outputs.insert(
                format!("search[round-{n}]/decide"),
                json!({"go": true, "round": n}),
            );
            r.on(
                &format!("search[round-{n}]/work"),
                1,
                || AttemptOutcome::Pass(json!({})),
                0.25,
            );
        }
        r
    };
    let first = run(&plan, ExecCfg::default(), &mut runner());
    assert_eq!(first.out.spent_usd, 0.75);
    assert_eq!(fold(&first.log, &plan).spent_usd(), 0.75);

    for (cut, left, frames, probe, expected_prior_spend) in [
        (
            "search[round-1]",
            &[
                "search[round-2]/work",
                "search[round-2]/decide",
                "search[round-3]/work",
                "search[round-3]/decide",
                "tip",
            ][..],
            &["search[round-2]", "search[round-3]"][..],
            "search[round-2]/work",
            0.25,
        ),
        (
            "search[round-2]/work",
            &[
                "search[round-2]/decide",
                "search[round-3]/work",
                "search[round-3]/decide",
                "tip",
            ][..],
            &["search[round-3]"][..],
            "search[round-2]/decide",
            0.5,
        ),
    ] {
        let prior = fold(&cut_after(&first.log, row(cut)), &plan);
        assert_eq!(prior.spent_usd(), expected_prior_spend, "{cut}");
        let mut r = runner();
        let ran = resume(&plan, &prior, &mut r, false);
        assert_eq!(dispatched(&r), left, "{cut}");
        assert_eq!(ran.frames_started(), frames, "{cut}");
        assert_eq!(ran.out.spent_usd, 0.75, "{cut}");
        assert_eq!(
            ran.row("search").output,
            Some(json!({"go": true, "round": 3})),
            "{cut}"
        );
        assert_eq!(
            r.seen_values[probe][&TaskName::reserved(ROUND_INPUT)],
            json!(2)
        );
        assert_eq!(
            r.seen_values[probe][&TaskName::reserved(PREV_INPUT)],
            json!({"go": true, "round": 1})
        );
    }
}

#[test]
fn a_resumed_loop_measures_its_duration_from_the_first_rounds_logged_start() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([decide(&[])]),
            json!({"duration": "1h"})
        )]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("search[round-1]/decide".into(), json!({"go": true}));
    r.outputs
        .insert("search[round-2]/decide".into(), json!({"go": false}));
    let first = run(&plan, ExecCfg::default(), &mut r);
    let cut = cut_after(&first.log, row("search[round-1]"));
    let fresh = fold(&cut, &plan);
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("search[round-2]/decide".into(), json!({"go": false}));
    resume(&plan, &fresh, &mut r, false);
    assert_eq!(dispatched(&r), ["search[round-2]/decide"]);

    let at = &fresh.frames[&TaskName::from("search[round-1]")];
    let stale = fold(&cut.replace(at.as_str(), "2020-01-01T00:00:00Z"), &plan);
    let mut r = ScriptRunner::new();
    let ran = resume(&plan, &stale, &mut r, false);
    assert!(r.dispatched.is_empty());
    assert_eq!(ran.names(), ["search"]);
    assert_eq!(ran.status("search"), Some(TaskStatus::Pass));
}

#[test]
fn a_rerun_reuses_a_block_whole_names_it_whole_or_resumes_inside_it() {
    let plan = plain();
    let first = run(&plan, ExecCfg::default(), &mut plain_runner());
    let parent =
        crate::plan::rerun::Parent::from_log("parent", &with_shutdown(&first.log)).unwrap();

    let from_tip = crate::plan::rerun::plan(&plan, &parent, &["tip".into()]).unwrap();
    assert!(from_tip.reused.contains(&TaskName::from("search")));
    let mut r = plain_runner();
    resume(&plan, &from_tip.prior, &mut r, false);
    assert_eq!(dispatched(&r), ["tip"]);

    let from_search = crate::plan::rerun::plan(&plan, &parent, &["search".into()]).unwrap();
    assert!(from_search.rerun.contains(&TaskName::from("search")));
    let mut r = plain_runner();
    resume(&plan, &from_search.prior, &mut r, false);
    assert_eq!(dispatched(&r), ["search/a", "search/b", "tip"]);

    let from_inside = crate::plan::rerun::plan(&plan, &parent, &["search/b".into()]).unwrap();
    assert!(
        from_inside
            .prior
            .results
            .contains_key(&TaskName::from("search/a"))
    );
    let mut r = plain_runner();
    resume(&plan, &from_inside.prior, &mut r, false);
    assert_eq!(dispatched(&r), ["search/b", "tip"]);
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
                .unwrap()
                .definition
                .clone()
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
    assert_eq!(before.0, after.0);
    assert_ne!(before.1, after.1);
    assert_ne!(before.2, after.2);
    assert_ne!(before.3, after.3);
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
                            json!({"over": ["x"], "emits_files": ["m.json"]})
                        ),
                        with(
                            command("b", &["a"]),
                            json!({"revise": {"task": "a", "max_rounds": 2}})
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
    crate::plan::rerun::write_git_memory(dir.path(), &start, &[], &[], &Default::default())
        .unwrap();
    let parent = crate::plan::rerun::ParentDir::read(dir.path()).unwrap();
    let rerun = crate::plan::rerun::plan(&plan, &parent.parent, &["tip".into()]).unwrap();
    let missing = || match rerun.evidence(&plan, &parent) {
        Err(crate::plan::rerun::RerunError::MissingEvidence(what)) => Some(what),
        Err(other) => panic!("{other}"),
        Ok(_) => None,
    };
    let captured = crate::plan::files::CapturedFiles::new(dir.path());
    assert_eq!(missing().as_deref(), Some("captured files of search/a"));
    std::fs::create_dir_all(captured.dir(&"search/a".into())).unwrap();
    assert_eq!(missing().as_deref(), Some("captured files of search/m[x]"));
    std::fs::create_dir_all(captured.dir(&"search/m[x]".into())).unwrap();
    assert_eq!(missing(), None);
    let state = tempfile::tempdir().unwrap();
    rerun.restore_captured(&parent, state.path()).unwrap();
    let restored = crate::plan::files::CapturedFiles::new(state.path());
    assert!(restored.has(&"search/a".into()) && restored.has(&"search/m[x]".into()));
}

#[test]
fn a_run_cut_during_a_mapped_block_resumes_begun_items_and_starts_unbegun_ones() {
    let plan = plan_of(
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
    );
    let runner = || {
        let mut r = ScriptRunner::new();
        for key in ["a", "b", "c"] {
            r.outputs
                .insert(format!("each[{key}]/y"), json!({"from": key}));
        }
        r
    };
    let first = run(&plan, ExecCfg::default(), &mut runner());

    let prior = fold(&cut_after(&first.log, row("each[b]/x")), &plan);
    let mut r = runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(
        dispatched(&r),
        ["each[b]/y", "each[c]/x", "each[c]/y", "tip"]
    );
    assert!(ran.frames_started().is_empty());
    assert_eq!(
        r.seen_values["each[b]/y"][&TaskName::reserved(crate::plan::ir::ITEM_INPUT)],
        json!("b")
    );
    assert_eq!(ran.row("each"), first.row("each"));

    let prior = fold(&cut_after(&first.log, frame("each[a]")), &plan);
    let mut r = runner();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(ran.frames_started(), ["each[b]", "each[c]"]);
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
}
