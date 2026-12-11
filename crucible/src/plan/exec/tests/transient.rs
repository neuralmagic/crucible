//! Transient attempts on the executor: the rerun, its wait, its allowance, and what cuts it short.

use std::num::NonZeroU64;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::tests::ScriptRunner;
use crate::plan::exec::tests::block_resume::{cut_after, dispatched, fold};
use crate::plan::exec::tests::frames::{Ran, advisory, plan_of, run};
use crate::plan::exec::tests::handlers::handled;
use crate::plan::exec::tests::loops::{decide, looping};
use crate::plan::exec::transient::Pause;
use crate::plan::exec::{ExecCfg, PlanExit, TaskResult};
use crate::plan::ir::TaskName;
use crate::plan::ir::scope::tests::{agent, block, command, with};
use crate::plan::machine::BlockedReason;
use crucible_contract::TransportCause;
use crucible_contract::session::{SessionEvent, TaskStatus};

/// A clock that only moves when a wait asks it to, and keeps every wait.
pub(crate) struct Skip {
    base: Instant,
    moved: Mutex<Duration>,
    waits: Mutex<Vec<Duration>>,
}

impl Skip {
    pub(crate) fn new() -> Self {
        Skip {
            base: Instant::now(),
            moved: Mutex::new(Duration::ZERO),
            waits: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn waits(&self) -> Vec<u64> {
        self.waits
            .lock()
            .unwrap()
            .iter()
            .map(|w| w.as_secs_f64().round() as u64)
            .collect()
    }
}

impl Pause for Skip {
    fn now(&self) -> Instant {
        self.base + *self.moved.lock().unwrap()
    }

    fn until(&self, at: Instant) {
        let wait = at.saturating_duration_since(self.now());
        self.waits.lock().unwrap().push(wait);
        *self.moved.lock().unwrap() += wait;
    }
}

fn transient() -> AttemptOutcome {
    AttemptOutcome::Pass(json!({"transient": true, "reason": "node drained"}))
}

fn again() -> AttemptOutcome {
    AttemptOutcome::Pass(json!({"transient": true, "reason": "queue requeued it"}))
}

fn passes() -> AttemptOutcome {
    AttemptOutcome::Pass(json!({"ok": true}))
}

fn cfg(skip: &Skip) -> ExecCfg<'_> {
    ExecCfg {
        pause: skip,
        early_completion: true,
        ..ExecCfg::default()
    }
}

fn result<'a>(ran: &'a Ran, path: &str) -> &'a TaskResult {
    &ran.out.results[&TaskName::from(path)]
}

fn logged(ran: &Ran, path: &str) -> (TaskStatus, u32, Option<TransportCause>) {
    ran.events()
        .into_iter()
        .find_map(|event| match event {
            SessionEvent::TaskResult {
                task,
                status,
                attempts,
                transport,
                ..
            } if task == path => Some((status, attempts, transport)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no row for {path}"))
}

fn rows_of(ran: &Ran, path: &str) -> usize {
    ran.names().iter().filter(|n| **n == path).count()
}

pub(crate) fn started(ran: &Ran, path: &str) -> Vec<(u32, bool)> {
    ran.events()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::TaskStarted {
                task,
                attempt,
                preempted,
                ..
            } if task == path => Some((attempt, preempted)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_transient_attempt_reruns_after_a_wait_on_one_row_that_counts_every_attempt() {
    let plan = plan_of(
        10.0,
        json!([command("probe", &[]), command("tip", &["probe"])]),
    );
    let mut r = ScriptRunner::new();
    r.on("probe", 1, transient, 0.0);
    r.on("probe", 2, passes, 0.0);
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    assert!(ran.out.valid);
    assert_eq!(dispatched(&r), ["probe", "probe", "tip"]);
    assert_eq!(skip.waits(), [30]);
    assert_eq!(rows_of(&ran, "probe"), 1);
    let probe = result(&ran, "probe");
    assert_eq!(probe.status, TaskStatus::Pass);
    assert_eq!(probe.attempts, 2);
    assert_eq!(probe.output, Some(json!({"ok": true})));
    assert_eq!(started(&ran, "probe"), [(1, false), (2, true)]);
    assert_eq!(
        ran.out.dispatches, 3,
        "the rerun after a transient attempt counts"
    );
}

#[test]
fn transient_wins_over_exit_status_grade_status_and_complete() {
    let plan = plan_of(
        10.0,
        json!([
            command("exit", &[]),
            command("skips", &[]),
            command("completes", &[]),
            command("vetoes", &[]),
            command("quoted", &[]),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.on(
        "exit",
        1,
        || AttemptOutcome::Fail {
            note: "exit 75: drained".into(),
            output: Some(json!({"transient": true})),
        },
        0.0,
    );
    r.on(
        "skips",
        1,
        || AttemptOutcome::Skipped(json!({"transient": true}), "n/a".into()),
        0.0,
    );
    r.on(
        "completes",
        1,
        || AttemptOutcome::Pass(json!({"transient": true, "complete": true, "reason": "busy"})),
        0.0,
    );
    r.on(
        "vetoes",
        1,
        || AttemptOutcome::Pass(json!({"transient": true, "status": "fail"})),
        0.0,
    );
    r.on(
        "quoted",
        1,
        || AttemptOutcome::Pass(json!({"transient": "true", "ok": 1})),
        0.0,
    );
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    assert_eq!(ran.out.exit, PlanExit::Completed, "no early completion");
    for path in ["exit", "skips", "completes", "vetoes"] {
        let r = result(&ran, path);
        assert_eq!((r.status, r.attempts), (TaskStatus::Pass, 2), "{path}");
    }
    assert_eq!(
        result(&ran, "quoted").attempts,
        1,
        "only boolean true counts"
    );
    assert_eq!(skip.waits(), [30, 30, 30, 30]);
}

#[test]
fn a_task_of_another_kind_reporting_transient_is_refused_on_its_row_and_settles_as_if_it_had_not() {
    let plan = plan_of(10.0, json!([agent("write", &[]), agent("judge", &[])]));
    let mut r = ScriptRunner::new();
    r.on(
        "write",
        1,
        || AttemptOutcome::Pass(json!({"transient": true, "draft": "x"})),
        0.1,
    );
    r.on(
        "judge",
        1,
        || AttemptOutcome::Fail {
            note: "rejected".into(),
            output: Some(json!({"transient": true})),
        },
        0.1,
    );
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    let write = result(&ran, "write");
    assert_eq!((write.status, write.attempts), (TaskStatus::Pass, 1));
    assert_eq!(
        write.note.as_deref(),
        Some(
            "agent task write reported \"transient\": true, which only a command or evaluate \
             task may do; the attempt settles as if it had not"
        )
    );
    let judge = result(&ran, "judge");
    assert_eq!((judge.status, judge.attempts), (TaskStatus::Fail, 1));
    assert!(
        judge
            .note
            .as_deref()
            .is_some_and(|n| n.starts_with("rejected; agent task judge reported")),
        "{:?}",
        judge.note
    );
    assert!(skip.waits().is_empty());
}

#[test]
fn the_allowance_is_the_tasks_retry_or_the_run_wide_count_and_ends_on_preempted() {
    let plan = plan_of(
        10.0,
        json!([
            advisory(command("wide", &[])),
            advisory(with(command("once", &[]), json!({"retry": 1}))),
            advisory(with(command("never", &[]), json!({"retry": 0}))),
        ]),
    );
    let mut r = ScriptRunner::new();
    for n in 1..=3 {
        r.on("wide", n, transient, 0.0);
    }
    r.on("wide", 3, again, 0.0);
    r.on("once", 1, transient, 0.0);
    r.on("once", 2, again, 0.0);
    r.on("never", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    let wide = result(&ran, "wide");
    assert_eq!((wide.status, wide.attempts), (TaskStatus::Transport, 3));
    assert_eq!(wide.transport, Some(TransportCause::Preempted));
    assert_eq!(
        wide.note.as_deref(),
        Some("transport retries exhausted (3 attempts): queue requeued it")
    );
    let once = result(&ran, "once");
    assert_eq!((once.status, once.attempts), (TaskStatus::Transport, 2));
    assert_eq!(
        once.note.as_deref(),
        Some("transport retries exhausted (2 attempts): queue requeued it")
    );
    let never = result(&ran, "never");
    assert_eq!((never.status, never.attempts), (TaskStatus::Transport, 1));
    assert_eq!(never.transport, Some(TransportCause::Preempted));
    assert_eq!(skip.waits(), [30, 60, 30]);
    assert_eq!(logged(&ran, "wide").2, Some(TransportCause::Preempted));
}

#[test]
fn a_rerun_after_another_transport_failure_follows_without_a_wait() {
    let plan = plan_of(10.0, json!([command("probe", &[])]));
    let mut r = ScriptRunner::new();
    r.on(
        "probe",
        1,
        || {
            AttemptOutcome::Transport(crate::plan::attempt::TransportFailure::new(
                TransportCause::Command,
                "reset",
            ))
        },
        0.0,
    );
    r.on("probe", 2, transient, 0.0);
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    assert_eq!(result(&ran, "probe").attempts, 3);
    assert_eq!(
        skip.waits(),
        [30],
        "only the rerun after the transient attempt waits"
    );
    assert_eq!(started(&ran, "probe"), [(1, false), (2, false), (3, true)]);
    assert_eq!(ran.out.dispatches, 2);
}

#[test]
fn the_wall_clock_ceiling_ends_a_wait_and_settles_the_execution_naming_it() {
    let plan = plan_of(
        10.0,
        json!([command("probe", &[]), command("tip", &["probe"])]),
    );
    let mut r = ScriptRunner::new();
    r.on("probe", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(
        &plan,
        ExecCfg {
            wall_clock: Some(Duration::from_secs(10)),
            ..cfg(&skip)
        },
        &mut r,
    );
    assert_eq!(dispatched(&r), ["probe"]);
    let waits = skip.waits();
    assert_eq!(waits.len(), 1);
    assert!((9..=10).contains(&waits[0]), "{waits:?}");
    let probe = result(&ran, "probe");
    assert_eq!((probe.status, probe.attempts), (TaskStatus::Transport, 1));
    assert_eq!(probe.transport, Some(TransportCause::Preempted));
    assert_eq!(
        probe.note.as_deref(),
        Some("wall-clock ceiling reached after transport attempt: node drained")
    );
    assert_eq!(ran.out.exit, PlanExit::TimeExceeded);
}

#[test]
fn an_ensure_tasks_wait_ends_with_its_grace() {
    let plan = plan_of(
        10.0,
        json!([handled(
            block("b", &[], json!([command("long", &[])])),
            json!([]),
            json!([command("tidy", &[])]),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on(
        "b/long",
        1,
        || {
            std::thread::sleep(Duration::from_millis(150));
            AttemptOutcome::Pass(json!({}))
        },
        0.0,
    );
    r.on("b/tidy", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(
        &plan,
        ExecCfg {
            wall_clock: Some(Duration::from_millis(100)),
            ensure_grace: Duration::from_secs(20),
            ..cfg(&skip)
        },
        &mut r,
    );
    assert_eq!(dispatched(&r), ["b/long", "b/tidy"]);
    let waits = skip.waits();
    assert_eq!(waits.len(), 1);
    assert!((19..=20).contains(&waits[0]), "{waits:?}");
    assert_eq!(
        logged(&ran, "b/tidy"),
        (TaskStatus::Transport, 1, Some(TransportCause::Preempted))
    );
}

#[test]
fn a_rerun_counts_against_the_dispatch_ceiling_and_one_it_refuses_settles_without_a_wait() {
    let plan = plan_of(
        10.0,
        json!([command("probe", &[]), command("tip", &["probe"])]),
    );
    let ceiling = |n| ExecCfg {
        dispatch_ceiling: NonZeroU64::new(n),
        ..ExecCfg::default()
    };

    let mut r = ScriptRunner::new();
    r.on("probe", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(
        &plan,
        ExecCfg {
            pause: &skip,
            ..ceiling(2)
        },
        &mut r,
    );
    assert_eq!(result(&ran, "probe").status, TaskStatus::Pass);
    assert_eq!(
        ran.out.results[&TaskName::from("tip")].blocked,
        Some(BlockedReason::DispatchCeiling)
    );
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);

    let mut r = ScriptRunner::new();
    r.on("probe", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(
        &plan,
        ExecCfg {
            pause: &skip,
            ..ceiling(1)
        },
        &mut r,
    );
    assert!(skip.waits().is_empty());
    assert_eq!(dispatched(&r), ["probe"]);
    let probe = result(&ran, "probe");
    assert_eq!((probe.status, probe.attempts), (TaskStatus::Transport, 1));
    assert_eq!(probe.transport, Some(TransportCause::Preempted));
    assert_eq!(
        probe.note.as_deref(),
        Some("dispatch ceiling reached after transport attempt: node drained")
    );
    assert_eq!(ran.out.exit, PlanExit::DispatchesExceeded);
}

#[test]
fn a_transient_attempt_inside_a_loop_round_reruns_within_that_round() {
    let plan = plan_of(
        10.0,
        json!([looping(
            "search",
            &[],
            json!([command("work", &[]), decide(&["work"])]),
            json!({"rounds": 2}),
        )]),
    );
    let mut r = ScriptRunner::new();
    for n in 1..=2 {
        r.outputs
            .insert(format!("search[round-{n}]/decide"), json!({"go": true}));
    }
    r.on("search[round-2]/work", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    assert!(ran.out.valid);
    assert_eq!(skip.waits(), [30]);
    assert_eq!(rows_of(&ran, "search[round-2]/work"), 1);
    assert_eq!(
        logged(&ran, "search[round-2]/work"),
        (TaskStatus::Pass, 2, None)
    );
    assert_eq!(
        logged(&ran, "search[round-1]/work"),
        (TaskStatus::Pass, 1, None)
    );
    assert_eq!(
        started(&ran, "search[round-2]/work"),
        [(1, false), (2, true)]
    );
}

#[test]
fn each_item_of_a_mapped_block_has_its_own_allowance() {
    let plan = plan_of(
        10.0,
        json!([with(
            block(
                "each",
                &[],
                json!([with(command("a", &[]), json!({"retry": 1}))])
            ),
            json!({"over": ["x", "y"]}),
        )]),
    );
    let mut r = ScriptRunner::new();
    r.on("each[x]/a", 1, transient, 0.0);
    r.on("each[y]/a", 1, transient, 0.0);
    r.on("each[y]/a", 2, again, 0.0);
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    assert_eq!(logged(&ran, "each[x]/a"), (TaskStatus::Pass, 2, None));
    assert_eq!(
        logged(&ran, "each[y]/a"),
        (TaskStatus::Transport, 2, Some(TransportCause::Preempted))
    );
    assert_eq!(rows_of(&ran, "each[y]/a"), 1);
    assert_eq!(skip.waits(), [30, 30]);
    assert_eq!(ran.status("each"), Some(TaskStatus::Fail));
}

#[test]
fn a_resumed_run_counts_a_logged_rerun_and_dispatches_the_execution_afresh() {
    let plan = plan_of(
        10.0,
        json!([command("probe", &[]), command("tip", &["probe"])]),
    );
    let mut r = ScriptRunner::new();
    r.on("probe", 1, transient, 0.0);
    let skip = Skip::new();
    let whole = run(&plan, cfg(&skip), &mut r);
    let cut = cut_after(&whole.log, |event| {
        matches!(
            event,
            SessionEvent::TaskStarted {
                preempted: true,
                ..
            }
        )
    });
    let prior = fold(&cut, &plan);
    assert_eq!(prior.dispatches, 2);
    assert!(!prior.results.contains_key(&TaskName::from("probe")));

    let mut r = ScriptRunner::new();
    r.on("probe", 1, transient, 0.0);
    let skip = Skip::new();
    let resumed = run(
        &plan,
        ExecCfg {
            prior: Some(&prior),
            ..cfg(&skip)
        },
        &mut r,
    );
    assert_eq!(dispatched(&r), ["probe", "probe", "tip"]);
    assert_eq!(skip.waits(), [30], "the waits begin again");
    assert_eq!(result(&resumed, "probe").attempts, 2);
    assert_eq!(resumed.out.dispatches, 5);
}

#[test]
fn a_waiting_lane_of_a_wave_reruns_alone_and_each_instance_of_a_mapped_task_has_its_own_allowance()
{
    let iso = |name: &str| with(command(name, &[]), json!({"isolation": "worktree"}));
    let plan = plan_of(
        10.0,
        json!([
            iso("a"),
            iso("b"),
            iso("c"),
            with(
                command("fan", &["seed"]),
                json!({"over": {"task": "seed", "field": "items"}, "retry": 1}),
            ),
            with(command("seed", &[]), json!({"emits": {"items": "list"}})),
        ]),
    );
    let mut r = ScriptRunner::new();
    r.outputs
        .insert("seed".into(), json!({"items": ["x", "y"]}));
    r.on("b", 1, transient, 0.0);
    r.on("fan[x]", 1, transient, 0.0);
    r.on("fan[x]", 2, again, 0.0);
    r.on("fan[y]", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(&plan, cfg(&skip), &mut r);
    assert_eq!(r.batches[0], ["a", "b", "c"]);
    assert_eq!(r.batches[1], ["b"]);
    assert_eq!(logged(&ran, "b"), (TaskStatus::Pass, 2, None));
    assert_eq!(
        logged(&ran, "fan[x]"),
        (TaskStatus::Transport, 2, Some(TransportCause::Preempted))
    );
    assert_eq!(logged(&ran, "fan[y]"), (TaskStatus::Pass, 2, None));
    assert_eq!(skip.waits(), [30, 30, 30]);
}

#[test]
fn reruns_reserve_the_slots_left_under_the_dispatch_ceiling_and_one_past_them_settles_at_once() {
    let iso = |name: &str| with(command(name, &[]), json!({"isolation": "worktree"}));
    let plan = plan_of(10.0, json!([iso("p"), iso("q")]));
    let mut r = ScriptRunner::new();
    r.on("p", 1, transient, 0.0);
    r.on("q", 1, transient, 0.0);
    let skip = Skip::new();
    let ran = run(
        &plan,
        ExecCfg {
            pause: &skip,
            dispatch_ceiling: NonZeroU64::new(3),
            ..ExecCfg::default()
        },
        &mut r,
    );
    assert_eq!(r.batches, [vec!["p", "q"], vec!["p"]]);
    assert_eq!(skip.waits(), [30]);
    assert_eq!(result(&ran, "p").status, TaskStatus::Pass);
    let q = result(&ran, "q");
    assert_eq!((q.status, q.attempts), (TaskStatus::Transport, 1));
    assert_eq!(
        q.note.as_deref(),
        Some("dispatch ceiling reached after transport attempt: node drained")
    );
    assert_eq!(ran.out.dispatches, 3);
}
