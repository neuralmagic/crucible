//! Shared types and pure helpers for the deterministic plan executor.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diagram::IllegalTransition;
use crate::plan::files::CapturedFiles;
use crate::plan::history::SeriesHistory;
use crate::plan::ir::block::Section;
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{
    COMPLETE_FIELD, HISTORY_INPUT, ItemKey, Join, REASON_FIELD, Stage, Task, TaskName, ValidPlan,
};
use crate::plan::machine::{BlockedReason, TaskEvent, TaskMachine, TaskState};
use crate::plan::task_runner::Staged;
use crucible_contract::TransportCause;
use crucible_contract::inference::{InferenceRole, ResolvedInference};
use crucible_contract::path::{Blocks, Key, TaskPath, count_spend};
use crucible_contract::session::{TaskRepair, TaskStatus};

/// What the substrate can measure. Missing caps truncate the plan fail-closed.
#[derive(Clone, Debug, Default)]
pub struct Substrate {
    pub caps: BTreeSet<String>,
}

impl Substrate {
    /// `caps` plus the capabilities the run's inference bindings provide.
    pub fn detecting(mut caps: BTreeSet<String>, inference: &ResolvedInference) -> Self {
        if inference.binding(InferenceRole::Decision).is_some() {
            caps.insert(crate::plan::ir::NEEDS_DECISION.to_owned());
        }
        Substrate { caps }
    }

    pub(crate) fn supports(&self, needs: &str) -> bool {
        needs == "any" || self.caps.contains(needs)
    }
}

/// What the executor is waiting on when every runnable task is parked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParkEvent<'a> {
    pub waiting_tasks: &'a [TaskName],
    pub poll_interval: Duration,
}

/// How the executor handles a parked wait boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkAction {
    /// Sleep for the duration and poll again in-process.
    Sleep(Duration),
    /// Yield cleanly at this checkpoint so an outer actor runtime can hibernate and resume later.
    Hibernate,
}

/// Hook invoked when all runnable tasks are parked waiting on an external event.
pub trait ParkHook: Sync {
    fn on_park(&self, event: ParkEvent<'_>) -> ParkAction;
}

#[derive(Clone, Copy)]
pub struct ExecCfg<'a> {
    /// Bounded auto-retry for transport failures (measured failures never retry).
    pub transport_retries: u32,
    /// How long the whole run may take. `None` means unbounded, which the scored loop
    /// tolerates because an operator is watching it; a playbook must supply one.
    pub wall_clock: Option<Duration>,
    /// The run's queued time, which `wall_clock` does not count.
    pub queued: Option<&'a crate::deadline::QueuedTime>,
    /// The launch series' earlier runs. `None` is a run in no series: a task that reads history
    /// receives an empty list.
    pub history: Option<&'a SeriesHistory>,
    /// Whether a main-graph task returning `"complete": true` stops dispatch.
    pub early_completion: bool,
    /// What an interrupted run of this plan settled, spent, and took. Its results are terminal:
    /// none of them dispatches again.
    pub prior: Option<&'a Prior>,
    /// Where human-decided routes open their requests. `None` leaves the `human` capability off.
    pub decisions: Option<&'a dyn crate::plan::decide::DecisionDesk>,
    /// How many lanes of one dispatch run at once. It bounds what lanes already in flight can
    /// spend past the cost ceiling.
    pub width: NonZeroUsize,
    /// The session log each attempt is recorded in before it runs. `None` records nothing, which
    /// a run that cannot resume wants.
    pub journal: Option<&'a std::fs::File>,
    /// Where each task's first start is noted, for its result's wall time.
    pub clock: Option<&'a crate::plan::admission::TaskClock>,
    /// The declared files this run's tasks captured. `None` is a run with no state directory:
    /// nothing is staged and nothing is dropped.
    pub files: Option<&'a CapturedFiles>,
    /// What every task reads besides its dependencies' outputs. The loop's epilogue passes the
    /// kept candidate under [`crate::plan::ir::KEPT_INPUT`].
    pub run_inputs: Option<&'a BTreeMap<TaskName, Value>>,
    pub calls: Option<&'a crate::plan::call_run::Controller>,
    pub ensure_grace: Duration,
    pub dispatch_ceiling: Option<NonZeroU64>,
    /// Whether a stop signal asked the run to settle at its next checkpoint.
    pub stop: Option<&'a dyn Fn() -> bool>,
    /// Optional hook called when every runnable task is parked, letting an actor runtime
    /// hibernate instead of sleeping in-process.
    pub park: Option<&'a dyn ParkHook>,
}

pub const DEFAULT_DISPATCH_CEILING: NonZeroU64 = NonZeroU64::MIN.saturating_add(9_999);

impl Default for ExecCfg<'_> {
    fn default() -> Self {
        ExecCfg {
            transport_retries: 2,
            wall_clock: None,
            queued: None,
            history: None,
            early_completion: false,
            prior: None,
            decisions: None,
            width: crate::plan::admission::DEFAULT_WIDTH,
            journal: None,
            clock: None,
            files: None,
            run_inputs: None,
            calls: None,
            ensure_grace: crate::duration::EnsureGrace::DEFAULT.get(),
            dispatch_ceiling: None,
            stop: None,
            park: None,
        }
    }
}

impl ExecCfg<'_> {
    pub(crate) fn stop_requested(&self) -> bool {
        self.stop.is_some_and(|stop| stop())
    }
}

/// What an interrupted run left in its session log.
#[derive(Debug, Clone, Default)]
pub struct Prior {
    /// Every settled row: tasks of the plan, items of a mapped node, rounds of a revise loop.
    pub results: BTreeMap<TaskName, TaskResult>,
    /// The same names, in the order they settled.
    pub order: Vec<TaskName>,
    pub elapsed: Duration,
    /// The run already logged its admitted graph.
    pub admitted: bool,
    /// The run already recorded its entry for the launch series.
    pub recorded_history: bool,
    /// The log ends in a shutdown: the run finished and there is nothing left to append.
    pub shut_down: bool,
    /// The rows a rerun reused, each with the run that settled it. Their spend was charged to
    /// that run, not this one.
    pub reused: BTreeMap<TaskName, String>,
    /// What the attempts that started and never settled are charged, since their process died
    /// before it could say what they spent.
    pub reserved_usd: f64,
    pub calls: BTreeMap<crate::plan::call_run::CallKey, crucible_contract::calls::CallId>,
    pub frames: BTreeMap<TaskName, String>,
    pub blocks: Blocks,
    pub dispatches: u64,
}

impl Prior {
    /// The settled rows in the order they settled, each with the task it names.
    pub fn rows(&self, plan: &ValidPlan) -> Vec<(Task, &TaskResult)> {
        self.order
            .iter()
            .filter_map(|name| Some((row_task(plan, name)?, self.results.get(name)?)))
            .collect()
    }

    /// What the settled rows cost, plus what attempts that never settled are charged. A mapped
    /// node's, a revise loop's, or a block's row already totals the rows beneath it, so a row
    /// counts only while none of the rows covering it has been logged.
    pub fn spent_usd(&self) -> f64 {
        count_spend(
            self.results
                .iter()
                .filter(|(name, _)| !self.reused.contains_key(*name))
                .map(|(name, r)| (name.as_str(), r.cost_usd)),
            &self.blocks,
        ) + self.reserved_usd
    }

    /// What the rows a rerun reused had cost the runs that settled them.
    pub fn reused_usd(&self) -> f64 {
        Prior {
            reused: BTreeMap::new(),
            results: self
                .results
                .iter()
                .filter(|(name, _)| self.reused.contains_key(*name))
                .map(|(name, r)| (name.clone(), r.clone()))
                .collect(),
            blocks: self.blocks.clone(),
            ..Prior::default()
        }
        .spent_usd()
    }

    pub(crate) fn rows_in(&self, prefix: &str) -> impl Iterator<Item = (TaskName, &TaskResult)> {
        self.order.iter().filter_map(move |name| {
            let local = local_name(prefix, name)?;
            Some((local, self.results.get(name)?))
        })
    }
}

fn local_name(prefix: &str, name: &TaskName) -> Option<TaskName> {
    let rest = name.as_str().strip_prefix(prefix)?;
    let path = TaskPath::parse(rest, |_| true).ok()?;
    path.parent().is_none().then(|| TaskName(rest.to_owned()))
}

pub fn blocks_of(plan: &ValidPlan) -> Blocks {
    plan.walk()
        .iter()
        .filter(|placed| placed.task.block().is_some())
        .filter_map(|placed| TaskPath::parse(&placed.path, |_| true).ok())
        .collect()
}

/// How long the run has been active: this process's own time plus whatever the process it took
/// over from had already used, less the time the run spent queued.
#[derive(Clone, Debug)]
pub(crate) struct Clock {
    pub(crate) started: Instant,
    pub(crate) before: Duration,
    pub(crate) queued: Option<crate::deadline::QueuedTime>,
}

impl Clock {
    pub(crate) fn elapsed(&self) -> Duration {
        let queued = self
            .queued
            .as_ref()
            .map_or(Duration::ZERO, crate::deadline::QueuedTime::total);
        (self.before + self.started.elapsed()).saturating_sub(queued)
    }

    pub(crate) fn past(&self, limit: Option<Duration>) -> bool {
        limit.is_some_and(|limit| self.elapsed() >= limit)
    }
}

impl ExecCfg<'_> {
    /// Write what the run hands `t` besides its dependencies' outputs: the run inputs, and the
    /// reserved history input when the task declares a depth.
    pub(crate) fn add_run_inputs(&self, t: &Task, inputs: &mut BTreeMap<TaskName, Value>) {
        if let Some(run_inputs) = self.run_inputs {
            inputs.extend(run_inputs.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        let Some(depth) = t.history else { return };
        let history = match self.history {
            Some(history) => history.input(depth),
            None => crate::plan::history::empty_input(),
        };
        inputs.insert(TaskName::reserved(HISTORY_INPUT), history);
    }

    pub(crate) fn drop_captured(&self, t: &Task) {
        if let Some(files) = self.files {
            files.drop(t);
        }
    }
}

impl TaskState {
    /// The status a settled state reports; `None` while the task is still open.
    pub fn status(self) -> Option<TaskStatus> {
        Some(match self {
            TaskState::Pass => TaskStatus::Pass,
            TaskState::Fail => TaskStatus::Fail,
            TaskState::Skipped => TaskStatus::Skipped,
            TaskState::NotTaken => TaskStatus::NotTaken,
            TaskState::Transport => TaskStatus::Transport,
            TaskState::Blocked => TaskStatus::Blocked,
            TaskState::Truncated => TaskStatus::Truncated,
            TaskState::Pending | TaskState::Running | TaskState::Fanout | TaskState::Revising => {
                return None;
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FanoutSummary {
    pub instances: usize,
    pub passed: usize,
    pub failed: usize,
    #[serde(default)]
    pub not_taken: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Results(BTreeMap<TaskName, std::sync::Arc<TaskResult>>);

impl Results {
    pub(crate) fn get(&self, name: &TaskName) -> Option<&TaskResult> {
        self.0.get(name).map(std::sync::Arc::as_ref)
    }

    pub(crate) fn get_mut(&mut self, name: &TaskName) -> Option<&mut TaskResult> {
        self.0.get_mut(name).map(std::sync::Arc::make_mut)
    }

    pub(crate) fn contains_key(&self, name: &TaskName) -> bool {
        self.0.contains_key(name)
    }

    pub(crate) fn insert(&mut self, name: TaskName, result: TaskResult) {
        self.0.insert(name, std::sync::Arc::new(result));
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&TaskName, &TaskResult)> {
        self.0.iter().map(|(name, result)| (name, result.as_ref()))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &TaskName> {
        self.0.keys()
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&TaskName, &TaskResult) -> bool) {
        self.0.retain(|name, result| keep(name, result));
    }

    pub(crate) fn selected(&self, mut keep: impl FnMut(&TaskName) -> bool) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(name, _)| keep(name))
                .map(|(name, result)| (name.clone(), result.clone()))
                .collect(),
        )
    }

    pub(crate) fn into_owned(self) -> BTreeMap<TaskName, TaskResult> {
        self.0
            .into_iter()
            .map(|(name, result)| (name, std::sync::Arc::unwrap_or_clone(result)))
            .collect()
    }
}

impl FromIterator<(TaskName, TaskResult)> for Results {
    fn from_iter<T: IntoIterator<Item = (TaskName, TaskResult)>>(iter: T) -> Self {
        Self(
            iter.into_iter()
                .map(|(name, result)| (name, std::sync::Arc::new(result)))
                .collect(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TaskResult {
    pub status: TaskStatus,
    pub attempts: u32,
    pub cost_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Present only on a mapped node. A node's single status cannot say "two of three survived",
    /// which is exactly what a `join = "passed"` dependent needs to know, so the counts travel
    /// with the result rather than being inferred from its output's shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fanout: Option<FanoutSummary>,
    /// Present exactly when `status` is [`TaskStatus::Blocked`]; `note` is its `Display`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedReason>,
    /// Present exactly when `status` is [`TaskStatus::Transport`]: what the last attempt died on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<TransportCause>,
    /// The repair turns the settling attempt took. Their cost is part of `cost_usd`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repairs: Vec<TaskRepair>,
}

impl TaskResult {
    /// Whether anything downstream can be built on this result. A plain task contributes when
    /// it passed; a mapped node contributes when any instance passed, which is what makes
    /// `join = "passed"` mean the same thing over a fan-out as over a set of siblings.
    pub(crate) fn contributed(&self) -> bool {
        self.status == TaskStatus::Pass || self.fanout.as_ref().is_some_and(|f| f.passed > 0)
    }

    pub(crate) fn passed(output: Value) -> Self {
        TaskResult {
            attempts: 1,
            output: Some(output),
            note: None,
            ..Self::undispatched(TaskStatus::Pass, "")
        }
    }

    pub(crate) fn blocked(reason: &BlockedReason) -> Self {
        TaskResult {
            blocked: Some(reason.clone()),
            ..Self::undispatched(TaskStatus::Blocked, reason.to_string())
        }
    }

    pub(crate) fn undispatched(status: TaskStatus, note: impl Into<String>) -> Self {
        TaskResult {
            status,
            attempts: 0,
            cost_usd: 0.0,
            output: None,
            note: Some(note.into()),
            fanout: None,
            blocked: None,
            transport: None,
            repairs: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanExit {
    Completed,
    /// A required task can never run on this substrate; nothing was dispatched.
    Truncated {
        task: TaskName,
    },
    /// A required task failed; undispatched tasks were blocked.
    ShortCircuit {
        task: TaskName,
    },
    /// The budget ceiling was hit; undispatched tasks were blocked.
    BudgetExceeded,
    /// The wall-clock ceiling was reached; undispatched tasks were blocked.
    TimeExceeded,
    DispatchesExceeded,
    CompletedEarly {
        task: TaskName,
        reason: Option<String>,
    },
    /// A stop signal ended dispatch at a checkpoint; the tasks that settled stay settled.
    Stopped,
}

impl PlanExit {
    /// The shutdown-outcome token this exit reports, in the vocabulary the shutdown event
    /// carries. A run whose graph completed without passing every required task is still an
    /// error, which the caller decides from the verdict rather than from the exit.
    pub fn shutdown_token(&self) -> &'static str {
        match self {
            PlanExit::Completed => "finished",
            PlanExit::BudgetExceeded | PlanExit::TimeExceeded | PlanExit::DispatchesExceeded => {
                "budget"
            }
            PlanExit::Truncated { .. } | PlanExit::ShortCircuit { .. } => "error",
            PlanExit::CompletedEarly { .. } => "complete",
            PlanExit::Stopped => "stopped",
        }
    }
}

pub struct PlanOutcome {
    pub valid: bool,
    pub exit: PlanExit,
    pub spent_usd: f64,
    pub results: BTreeMap<TaskName, TaskResult>,
    pub dispatches: u64,
}

/// How the ensure grace and the dispatch ceiling hold one lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) graced: bool,
    pub(crate) capped: bool,
}

/// What a recorded result settles: a node of the graph, whose failure can short-circuit the
/// plan, or one item of a node (a mapped instance, a revise round), whose failure folds into the
/// node's result and gates nothing by itself. Both are reported: a reader wants the row per item.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settles {
    Node,
    Item,
}

/// What a dispatched task is handed besides itself: the producers staged for it and its inputs.
#[derive(Default)]
pub(crate) struct Prepared {
    pub(crate) producers: Vec<Staged>,
    pub(crate) inputs: BTreeMap<TaskName, Value>,
}

/// Whether the walk goes on past the task it reached.
#[derive(PartialEq, Eq)]
pub(crate) enum Walk {
    On,
    Stop,
}

/// Whether every required main-graph task passed or was not taken. With a completed exit this is
/// the run's verdict; advisory results, epilogue tasks, and captured failure sets do not enter it.
pub fn required_tasks_held(
    plan: &ValidPlan,
    status: impl Fn(&TaskName) -> Option<TaskStatus>,
) -> bool {
    plan.tasks_topo()
        .filter(|t| t.required && t.stage == Stage::Iteration)
        .all(|t| {
            matches!(
                status(&t.name),
                Some(TaskStatus::Pass | TaskStatus::NotTaken)
            )
        })
}

pub(crate) struct Completion {
    pub(crate) task: TaskName,
    pub(crate) reason: Option<String>,
}

/// The reason `task` gave for ending the run early, when its passing result declares
/// completion and its kind may end a run ([`TaskKind::may_complete_early`]).
pub fn declared_completion(task: &Task, r: &TaskResult) -> Option<Option<String>> {
    if r.status != TaskStatus::Pass || !task.task.may_complete_early() {
        return None;
    }
    let output = r.output.as_ref()?.as_object()?;
    (output.get(COMPLETE_FIELD) == Some(&Value::Bool(true))).then(|| {
        output
            .get(REASON_FIELD)
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

/// The first of `settled` whose result declares completion. Each row is named with the task
/// whose kind decides whether it may.
pub(crate) fn completion_among(
    results: &Results,
    settled: &[(&Task, &TaskName)],
) -> Option<Completion> {
    settled.iter().find_map(|(task, name)| {
        let reason = declared_completion(task, results.get(name)?)?;
        Some(Completion {
            task: (*name).clone(),
            reason,
        })
    })
}

/// The note a passing result carries when its task declared completion and its kind may not end
/// a run. The run continues as if it had not.
fn refused_completion(task: &Task, r: &TaskResult) -> Option<String> {
    let declared = r.status == TaskStatus::Pass
        && !task.task.may_complete_early()
        && r.output.as_ref().and_then(|o| o.get(COMPLETE_FIELD)) == Some(&Value::Bool(true));
    declared.then(|| {
        format!(
            "{} task {} declared \"{COMPLETE_FIELD}\": true, which only a command or evaluate task \
             may do; the run continues",
            task.task.label(),
            task.name
        )
    })
}

/// Record on `r` that `task` declared a completion its kind may not, when the run honours early
/// completion at all.
pub(crate) fn note_refused_completion(cfg: ExecCfg<'_>, task: &Task, r: &mut TaskResult) {
    if cfg.early_completion
        && let Some(note) = refused_completion(task, r)
    {
        r.note = Some(note);
    }
}

/// Settle one task's machine on its result: the retries its attempts imply, then the event
/// that ends it, which must land on the status the result carries.
pub(crate) fn settle(
    machine: &mut TaskMachine,
    r: &TaskResult,
    event: TaskEvent,
) -> Result<(), IllegalTransition> {
    for _ in 1..r.attempts {
        machine.advance(TaskEvent::TransportRetried)?;
    }
    let state = machine.advance(event)?;
    if state.status() != Some(r.status) {
        return Err(IllegalTransition {
            machine: "task",
            from: format!("{state:?}"),
            event: format!("{event:?} settling as {:?}", r.status),
        });
    }
    Ok(())
}

/// One item of a mapped node, as the task it runs as.
pub(crate) fn instance_task(node: &Task, key: &ItemKey) -> Task {
    execution(node, TaskName::instance(&node.name, key))
}

pub(crate) fn execution(node: &Task, name: TaskName) -> Task {
    Task {
        name,
        over: None,
        max_fanout: None,
        when: None,
        revise: None,
        ..node.clone()
    }
}

pub(crate) fn round_row(prefix: &str, t: &Task, round: u32) -> Task {
    Task {
        name: TaskName(format!("{prefix}{}", TaskName::round(&t.name, round))),
        revise: None,
        ..t.clone()
    }
}

pub(crate) fn fails(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Fail | TaskStatus::Transport | TaskStatus::Truncated | TaskStatus::Blocked
    )
}

/// The task a settled row names: a task of the plan, one item of a mapped node, or one round of
/// a revise loop or a loop, at any depth. `None` for a name the plan cannot have produced.
pub fn row_task(plan: &ValidPlan, name: &TaskName) -> Option<Task> {
    if let Some(task) = plan.get(name) {
        return Some(task.clone());
    }
    let looping = |template: &str| {
        plan.by_template(template)
            .and_then(Task::block)
            .map(|block| block.looping.as_ref())
    };
    let mapped = |template: &str| plan.by_template(template).is_some_and(|t| t.over.is_some());
    let path = TaskPath::parse(name.as_str(), |template| looping(template).is_some()).ok()?;
    const EVERY: &[Section] = &[Section::Task, Section::Catch, Section::Ensure];
    const HANDLERS: &[Section] = &[Section::Catch, Section::Ensure];
    let section_of = |block: &str, sections: &[Section], name: &str| {
        plan.by_template(block)?
            .block()?
            .lists()
            .into_iter()
            .find(|(section, list)| {
                sections.contains(section) && list.iter().any(|t| t.name.0 == name)
            })
            .map(|(section, _)| section)
    };
    let (list, prefix) = match path.parent() {
        None => (ListId::Root, String::new()),
        Some(parent) => {
            let mut above = String::new();
            let mut sections: Option<&[Section]> = None;
            for component in parent.components() {
                if let Some(sections) = sections {
                    section_of(above.trim_end_matches('/'), sections, &component.name)?;
                }
                above.push_str(&component.name);
                let loops = looping(&above)?;
                sections = Some(match (&component.key, loops, mapped(&above)) {
                    (None, None, false) | (Some(_), None, true) => EVERY,
                    (Some(Key::Round(n)), Some(l), false)
                        if l.rounds.is_none_or(|max| *n <= max.get()) =>
                    {
                        &[Section::Task]
                    }
                    (None, Some(_), false) => HANDLERS,
                    _ => return None,
                });
                above.push('/');
            }
            let template = parent.template().to_string();
            let section = section_of(&template, sections?, &path.last().name)?;
            let list = ListId::Block {
                path: template,
                section,
            };
            (list, format!("{parent}/"))
        }
    };
    let own = path.last();
    let node = plan.list(&list)?.iter().find(|t| t.name.0 == own.name)?;
    let Some(key) = &own.key else {
        return Some(Task {
            name: name.clone(),
            ..node.clone()
        });
    };
    if let (Key::Round(n), Some(Some(l))) = (key, looping(&path.template().to_string())) {
        return l.rounds.is_none_or(|max| *n <= max.get()).then(|| Task {
            name: name.clone(),
            ..node.clone()
        });
    }
    let round = match key {
        Key::Round(n) => Some(*n),
        Key::Item(_) => None,
    };
    let in_loop = plan
        .revise_loops_in(&list)
        .iter()
        .find(|l| l.body.iter().any(|t| t.name == node.name))
        .map(|l| l.max_rounds);
    match (round, in_loop, &node.over) {
        (Some(round), Some(max_rounds), _) if round <= max_rounds => {
            Some(round_row(&prefix, node, round))
        }
        (_, None, Some(_)) => Some(Task {
            name: name.clone(),
            ..instance_task(node, &ItemKey::new(&key.to_string()).ok()?)
        }),
        _ => None,
    }
}

/// Whether `t`'s join lets it dispatch on its dependencies' settled results.
/// `per_element` dependencies are judged per instance by [`instance_gate`], not here.
pub(crate) fn dependencies_allow(
    t: &Task,
    results: &Results,
    per_element: &BTreeSet<TaskName>,
) -> bool {
    match t.join {
        Join::All => t
            .depends_on
            .iter()
            .filter(|d| !per_element.contains(*d))
            .all(|d| {
                results
                    .get(d)
                    .is_some_and(|r| satisfies_all(t, d, r.status))
            }),
        Join::Passed if !per_element.is_empty() => true,
        // Only passing outputs feed a lossy join. A mapped node contributes when any of its
        // instances passed, so a fan-out reads the same as a set of siblings.
        Join::Passed => t
            .depends_on
            .iter()
            .any(|d| results.get(d).is_some_and(TaskResult::contributed)),
        // Every dependency already holds a result by the caller's guard, so terminality is
        // established and no status blocks the dispatch.
        Join::Settled => true,
    }
}

/// Whether dependency `d`, settled as `status`, lets `t` dispatch under `join = "all"`.
pub(crate) fn satisfies_all(t: &Task, d: &TaskName, status: TaskStatus) -> bool {
    match status {
        TaskStatus::Pass => true,
        TaskStatus::NotTaken => t.optional.contains(d),
        _ => false,
    }
}

/// Whether a violation note may repeat the label a field held.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Echo {
    Label,
    Masked,
}

/// Every way a passing output breaks its declared emits, in field order.
pub fn emits_violations(emits: &crate::plan::ir::Emits, value: &Value, echo: Echo) -> Vec<String> {
    emits
        .fields()
        .into_iter()
        .filter_map(|(field, ty)| {
            let Some(found) = value.get(&field.0) else {
                return Some(format!("output missing declared field {:?}", field.0));
            };
            let ty = ty.filter(|ty| !ty.admits(found))?;
            if let Some(why) = ty.link_refusal(found) {
                return Some(format!("output field {:?} declared {ty}: {why}", field.0));
            }
            if let crucible_contract::emits::FieldType::Schema(schema) = ty
                && let Some(why) = schema.refusal(found)
            {
                return Some(format!(
                    "output field {:?} does not match its schema: {why}",
                    field.0
                ));
            }
            Some(match (ty, found, echo) {
                (
                    crucible_contract::emits::FieldType::OneOf(_),
                    Value::String(label),
                    Echo::Label,
                ) => {
                    format!("output field {:?} is {label:?}, declared {ty}", field.0)
                }
                (crucible_contract::emits::FieldType::OneOf(_), Value::String(_), Echo::Masked) => {
                    format!(
                        "output field {:?} is a string outside its labels, declared {ty}",
                        field.0
                    )
                }
                _ => format!(
                    "output field {:?} is {}, declared {ty}",
                    field.0,
                    crucible_contract::emits::value_type(found)
                ),
            })
        })
        .collect()
}

/// Why `t` settles not taken without dispatch, if it does. Every dependency holds a result.
pub(crate) fn not_taken(
    t: &Task,
    results: &Results,
    per_element: &BTreeSet<TaskName>,
) -> Option<(TaskEvent, String)> {
    let status = |d: &TaskName| results.get(d).map(|r| r.status);
    if let Some(
        when @ (crate::plan::ir::predicate::Predicate::All(_)
        | crate::plan::ir::predicate::Predicate::Any(_)),
    ) = &t.when
    {
        let sources: Vec<_> = when
            .leaves()
            .into_iter()
            .filter_map(|leaf| leaf.task())
            .collect();
        if sources.iter().all(|source| !per_element.contains(*source))
            && (t.join != Join::All
                || sources.iter().all(|source| {
                    matches!(
                        status(source),
                        Some(TaskStatus::Pass | TaskStatus::NotTaken)
                    )
                }))
            && let Some(note) = when.unmet(&mut |source| {
                results
                    .get(source)
                    .filter(|r| r.status == TaskStatus::Pass)
                    .and_then(|r| r.output.as_ref())
            })
        {
            return Some((TaskEvent::ConditionUnmet, note));
        }
    }
    if let Some(when) = t.when.as_ref().filter(|when| {
        when.task()
            .is_some_and(|source| !per_element.contains(source))
    }) && let Some(source) = when.task()
    {
        match status(source) {
            Some(TaskStatus::NotTaken) => {
                return Some((
                    TaskEvent::BranchNotTaken,
                    format!("{} {source} was not taken", when.source_noun()),
                ));
            }
            Some(TaskStatus::Pass) => {
                let output = results.get(source).and_then(|r| r.output.as_ref());
                if let Some(note) = when.unmet(&mut |_| output) {
                    return Some((TaskEvent::ConditionUnmet, note));
                }
            }
            _ if t.join != Join::All => {
                return Some((
                    TaskEvent::ConditionUnmet,
                    format!("{} {source} did not decide", when.source_noun()),
                ));
            }
            _ => {}
        }
    }
    if t.join == Join::All
        && let Some(d) = t
            .depends_on
            .iter()
            .filter(|d| !per_element.contains(*d) && !t.optional.contains(d))
            .find(|d| status(d) == Some(TaskStatus::NotTaken))
    {
        return Some((
            TaskEvent::BranchNotTaken,
            format!("dependency {d} was not taken"),
        ));
    }
    None
}

/// A measured failure decided without running anything.
pub(crate) fn measured_failure(note: String) -> TaskResult {
    TaskResult {
        attempts: 1,
        ..TaskResult::undispatched(TaskStatus::Fail, note)
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::exec::types::{Results, TaskResult};
    use crate::plan::ir::TaskName;
    use crucible_contract::session::TaskStatus;

    #[test]
    fn inherited_results_share_payloads_and_isolate_mutations() {
        let name = TaskName("source".into());
        let mut result = TaskResult::undispatched(TaskStatus::Pass, "");
        result.output = Some(serde_json::json!({"payload": "x".repeat(262_144)}));
        let original: Results = [(name.clone(), result)].into_iter().collect();
        let mut inherited = original.selected(|_| true);
        assert!(std::ptr::eq(
            original.get(&name).unwrap(),
            inherited.get(&name).unwrap()
        ));
        inherited.get_mut(&name).unwrap().output = Some(serde_json::json!({"changed": true}));
        assert!(
            original
                .get(&name)
                .unwrap()
                .output
                .as_ref()
                .unwrap()
                .get("payload")
                .is_some()
        );
        assert!(
            inherited
                .get(&name)
                .unwrap()
                .output
                .as_ref()
                .unwrap()
                .get("changed")
                .is_some()
        );
    }

    #[test]
    #[ignore = "run explicitly to measure inherited payload copying"]
    fn inherited_payload_sharing_is_measured_against_deep_copies() {
        let name = TaskName("source".into());
        let mut result = TaskResult::undispatched(TaskStatus::Pass, "");
        result.output = Some(serde_json::json!({"payload": "x".repeat(1_048_576)}));
        let original: Results = [(name, result)].into_iter().collect();
        let start = std::time::Instant::now();
        for _ in 0..1024 {
            std::hint::black_box(
                original
                    .iter()
                    .map(|(name, result)| (name.clone(), result.clone()))
                    .collect::<Vec<_>>(),
            );
        }
        let copied = start.elapsed();
        let start = std::time::Instant::now();
        for _ in 0..1024 {
            std::hint::black_box(original.selected(|_| true));
        }
        eprintln!(
            "1024 inheritances of a 1 MiB output: deep copies {copied:?}, shared {:?}",
            start.elapsed()
        );
    }
}
