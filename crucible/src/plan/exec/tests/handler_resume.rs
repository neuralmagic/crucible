//! Resuming a run cut inside a block's catch or ensure.

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::ExecCfg;
use crate::plan::exec::tests::block_resume::{cut_after, fold, resume, row};
use crate::plan::exec::tests::frames::{broken, dispatched, outcome, plan_of, run};
use crate::plan::exec::tests::handlers::handled;
use crate::plan::exec::tests::loops::looping;
use crate::plan::exec::tests::{ScriptRunner, completing_cfg};
use crate::plan::ir::scope::tests::{block, command, decide, with};
use crucible_contract::session::TaskStatus;

#[test]
fn a_run_cut_around_or_inside_handlers_resumes_the_remaining_handler_tasks() {
    let plan = plan_of(
        10.0,
        json!([
            handled(
                block("b", &[], json!([command("a", &[])])),
                json!([command("undo", &[]), command("undo2", &["undo"])]),
                json!([command("tidy", &[]), command("tidy2", &["tidy"])]),
            ),
            command("tip", &[]),
        ]),
    );
    let failing = || {
        let mut r = ScriptRunner::new();
        r.on("b/a", 1, broken, 0.25);
        r.on("b/undo", 1, || AttemptOutcome::Pass(json!({"u": 1})), 0.5);
        r.on("b/tidy", 1, || AttemptOutcome::Pass(json!({})), 0.125);
        r
    };
    let first = run(&plan, ExecCfg::default(), &mut failing());
    let whole = first.row("b").clone();
    for (cut, left) in [
        ("b/a", &["b/undo", "b/undo2", "b/tidy", "b/tidy2"][..]),
        ("b/undo", &["b/undo2", "b/tidy", "b/tidy2"][..]),
        ("b/tidy", &["b/tidy2"][..]),
    ] {
        let prior = fold(&cut_after(&first.log, row(cut)), &plan);
        let mut r = failing();
        let ran = resume(&plan, &prior, &mut r, false);
        assert_eq!(dispatched(&r), left, "{cut}");
        assert!(ran.frames_started().is_empty(), "{cut}");
        assert_eq!(ran.row("b").status, TaskStatus::Fail, "{cut}");
        assert_eq!(ran.row("b").cost_usd, whole.cost_usd, "{cut}");
        if cut == "b/undo" {
            assert_eq!(
                outcome(&r, "b/tidy")["tasks"]["undo"]["output"],
                json!({"u": 1})
            );
        }
        if cut == "b/tidy" {
            let tidy = outcome(&r, "b/tidy2");
            let keys: Vec<&String> = tidy["tasks"].as_object().unwrap().keys().collect();
            assert_eq!(keys, ["a", "undo", "undo2"]);
        }
    }
}

#[test]
fn a_mapped_block_cut_inside_one_items_ensure_finishes_that_item_and_runs_the_rest() {
    let plan = plan_of(
        10.0,
        json!([handled(
            with(
                block("m", &[], json!([command("a", &[])])),
                json!({"over": ["x", "y"]})
            ),
            json!([]),
            json!([command("tidy", &[]), command("tidy2", &["tidy"])]),
        )]),
    );
    let first = run(&plan, ExecCfg::default(), &mut ScriptRunner::new());
    let prior = fold(&cut_after(&first.log, row("m[x]/tidy")), &plan);
    let mut r = ScriptRunner::new();
    let ran = resume(&plan, &prior, &mut r, false);
    assert_eq!(
        dispatched(&r),
        ["m[x]/tidy2", "m[y]/a", "m[y]/tidy", "m[y]/tidy2"]
    );
    assert!(ran.frames_started().is_empty());
    assert_eq!(ran.status("m"), Some(TaskStatus::Pass));
}

#[test]
fn a_loop_cut_after_its_last_round_or_inside_its_ensure_starts_no_round_again() {
    let plan = plan_of(
        10.0,
        json!([handled(
            looping(
                "search",
                &[],
                json!([command("work", &[]), decide(&["work"])]),
                json!({"rounds": 3})
            ),
            json!([]),
            json!([command("teardown", &[]), command("after", &["teardown"])]),
        )]),
    );
    let runner = || {
        let mut r = ScriptRunner::new();
        r.outputs
            .insert("search[round-1]/decide".into(), json!({"go": true}));
        r.outputs
            .insert("search[round-2]/decide".into(), json!({"go": false}));
        r
    };
    let first = run(&plan, ExecCfg::default(), &mut runner());
    let whole = first.row("search").clone();
    for (cut, left) in [
        ("search[round-2]", &["search/teardown", "search/after"][..]),
        ("search/teardown", &["search/after"][..]),
    ] {
        let prior = fold(&cut_after(&first.log, row(cut)), &plan);
        let mut r = runner();
        let ran = resume(&plan, &prior, &mut r, false);
        assert_eq!(dispatched(&r), left, "{cut}");
        assert!(ran.frames_started().is_empty(), "{cut}");
        assert_eq!(ran.row("search").output, whole.output, "{cut}");
        assert_eq!(ran.row("search").cost_usd, whole.cost_usd, "{cut}");
        assert_eq!(
            outcome(&r, left[0])["tasks"]["decide"]["output"],
            json!({"go": false})
        );
    }
}

#[test]
fn a_block_in_flight_when_the_root_concluded_runs_its_ensure_on_resume() {
    let plan = plan_of(
        10.0,
        json!([
            handled(
                block(
                    "b",
                    &[],
                    json!([
                        with(command("p", &[]), json!({"isolation": "worktree"})),
                        command("q", &["p"]),
                    ]),
                ),
                json!([]),
                json!([command("tidy", &[])]),
            ),
            with(command("done", &[]), json!({"isolation": "worktree"})),
        ]),
    );
    let runner = || {
        let mut r = ScriptRunner::new();
        r.outputs
            .insert("done".into(), json!({"complete": true, "reason": "enough"}));
        r
    };
    let first = run(&plan, completing_cfg(), &mut runner());
    let prior = fold(&cut_after(&first.log, row("done")), &plan);
    let mut r = runner();
    let ran = resume(&plan, &prior, &mut r, true);
    assert_eq!(dispatched(&r), ["b/tidy"]);
    assert_eq!(ran.names(), ["b/tidy", "b"]);
    assert_eq!(ran.out.exit, first.out.exit);
}
