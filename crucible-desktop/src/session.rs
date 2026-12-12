//! The engine's session log folded into what the run pane draws. Both backends feed it the same
//! NDJSON lines, decoded with the engine's own wire types.

use std::collections::BTreeMap;

use crucible_contract::emits::{DeclaredFile, EmitWire};
use crucible_contract::event::AgentEvent;
use crucible_contract::frames::{Begun, LoopStop, LoopWire};
use crucible_contract::path::{BLOCK_KIND, Blocks, Key, count_spend};
use crucible_contract::session::{
    PlanTaskWire, SessionEvent, TaskAgent, TaskBlocked, TaskRepair, TaskStatus, TransportCause,
};
use serde_json::Value;

use crate::logline::LogLine;
use crate::session::call::{CallTask, Dispatched};

pub mod call;

const NOTES: usize = 20;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunFold {
    pub plan_version: u32,
    pub budget_usd: f64,
    pub tasks: Vec<TaskView>,
    pub blocks: Blocks,
    pub begun: BTreeMap<String, Begun>,
    pub notes: Vec<String>,
    pub shutdown: Option<Shutdown>,
    /// Every agent task's transcript, in the order the engine recorded it.
    pub transcript: Vec<LogLine>,
    /// The same events whole, for reading one turn at a time.
    pub agent_events: Vec<AgentStep>,
}

/// One event from an agent task's attempt, as the session recorded it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentStep {
    /// The task, `task[key]` for a fan-out instance, or `task[round-N]` for a revise round.
    pub task: String,
    pub attempt: u32,
    pub event: AgentEvent,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shutdown {
    pub outcome: String,
    pub reason: String,
}

/// When a task runs: in the main graph, or once after it settles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Iteration,
    Epilogue,
}

impl Stage {
    fn from_wire(stage: &str) -> Self {
        match stage {
            "epilogue" => Stage::Epilogue,
            _ => Stage::Iteration,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskView {
    pub name: String,
    pub kind: String,
    pub stage: Stage,
    pub depends_on: Vec<String>,
    pub required: bool,
    pub session: String,
    /// The output a fan-out spreads over, `task.field`.
    pub over: String,
    pub when: String,
    pub timeout: String,
    /// What a command or evaluate task runs; empty for other kinds and for logs that predate it.
    pub command: String,
    /// The fields its output promises, typed when the pack says.
    pub emits: Vec<EmitWire>,
    /// The files its output includes, with their schemas when the pack gives them.
    pub files: Vec<DeclaredFile>,
    /// `producer.field` references each instance gets narrowed to its own entry.
    pub keyed: Vec<String>,
    pub attempt: Option<Attempt>,
    pub result: Option<Outcome>,
    pub instances: Vec<Instance>,
    pub executions: Vec<std::sync::Arc<Instance>>,
    pub loop_stops: BTreeMap<String, LoopStop>,
    pub execution_path: Option<String>,
    pub inactive_handler: bool,
    pub phase: Option<&'static str>,
    /// The tasks it sends back when it settles failing.
    pub revise: Vec<String>,
    /// The most rounds `revise` may run, the first included.
    pub max_rounds: u32,
    /// The revise loop it runs in, as the reviser or one of its targets.
    pub revised: Option<Revised>,
    pub rounds: Vec<Round>,
    /// When its first attempt started, from logs that record it.
    pub started_at: Option<jiff::Timestamp>,
    pub call: Option<CallTask>,
    pub parent: String,
    pub section: String,
    pub result_task: String,
    pub loop_again: String,
    pub loop_rounds: Option<u32>,
    pub loop_duration: String,
    pub over_items: Vec<String>,
    pub repeat: Option<u32>,
}

/// A revise loop as one of its tasks sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Revised {
    /// The task whose failing result starts another round.
    pub by: String,
    pub max_rounds: u32,
}

/// One round of a revise loop, `task[round-N]` in the log.
#[derive(Clone, Debug, PartialEq)]
pub struct Round {
    pub n: u32,
    pub attempt: Option<Attempt>,
    pub result: Option<Outcome>,
    pub started_at: Option<jiff::Timestamp>,
}

/// The newest attempt the engine started.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Attempt {
    pub number: u32,
    pub estimate_usd: f64,
}

/// One fan-out instance, `task[key]` in the log.
#[derive(Clone, Debug, PartialEq)]
pub struct Instance {
    pub key: String,
    pub attempt: Option<Attempt>,
    pub result: Option<Outcome>,
    /// When its first attempt started, from logs that record it.
    pub started_at: Option<jiff::Timestamp>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub status: TaskStatus,
    pub attempts: u32,
    pub cost_usd: f64,
    pub secs: f64,
    /// When it settled, from logs that record it.
    pub at: Option<jiff::Timestamp>,
    pub output: Option<Value>,
    pub note: String,
    pub links: Vec<LinkView>,
    pub agent: Option<TaskAgent>,
    pub repairs: Vec<TaskRepair>,
    pub blocked: Option<TaskBlocked>,
    pub transport: Option<TransportCause>,
    pub reused_from: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkView {
    pub provider: &'static str,
    pub kind: &'static str,
    pub label: String,
    pub url: String,
}

/// Where a task or instance stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TaskState {
    Pending,
    Running(u32),
    Settled(TaskStatus),
}

impl TaskState {
    fn of(attempt: Option<&Attempt>, result: Option<&Outcome>) -> Self {
        match (result, attempt) {
            (Some(result), _) => TaskState::Settled(result.status),
            (None, Some(attempt)) => TaskState::Running(attempt.number),
            (None, None) => TaskState::Pending,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TaskState::Pending => "pending",
            TaskState::Running(_) => "running",
            TaskState::Settled(status) => status.as_str(),
        }
    }
}

impl TaskView {
    /// The command's first line that says something, and how many more lines follow it.
    pub fn command_brief(&self) -> Option<(&str, usize)> {
        let mut lines = self
            .command
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let first = lines.next()?;
        Some((first, lines.count()))
    }

    fn from_wire(task: PlanTaskWire) -> Self {
        TaskView {
            name: task.name,
            kind: task.kind,
            stage: Stage::from_wire(&task.stage),
            depends_on: task.depends_on,
            required: task.required,
            session: task.session,
            over: task.over,
            when: task.when,
            timeout: task.timeout,
            command: task.command.to_string(),
            emits: task.emits,
            files: task.emits_files,
            keyed: task.keyed,
            attempt: None,
            result: None,
            started_at: None,
            instances: Vec::new(),
            executions: Vec::new(),
            loop_stops: BTreeMap::new(),
            execution_path: None,
            inactive_handler: false,
            phase: None,
            revise: task.revise,
            max_rounds: task.max_rounds,
            revised: None,
            rounds: Vec::new(),
            call: task.call.map(CallTask::from_wire),
            parent: task.parent,
            section: task.section,
            result_task: task.result,
            loop_again: task.loop_again,
            loop_rounds: task.loop_rounds,
            loop_duration: task.loop_duration,
            over_items: task.over_items,
            repeat: task.repeat,
        }
    }

    pub fn is_block(&self) -> bool {
        self.kind == BLOCK_KIND
    }

    pub fn short_name(&self) -> &str {
        self.name
            .rsplit_once('/')
            .map_or(self.name.as_str(), |(_, tail)| tail)
    }

    pub fn depth(&self) -> usize {
        self.name.bytes().filter(|&b| b == b'/').count()
    }

    pub fn loop_label(&self, begun: Option<u32>) -> Option<String> {
        if self.loop_again.is_empty() {
            return None;
        }
        Some(
            LoopWire {
                block: &self.name,
                again: &self.loop_again,
                rounds: self.loop_rounds,
                duration: &self.loop_duration,
            }
            .label(begun),
        )
    }

    pub fn state(&self) -> TaskState {
        if self.inactive_handler {
            return TaskState::Settled(TaskStatus::NotTaken);
        }
        if !self.parent.is_empty() && self.executions.len() > 1 && self.execution_path.is_none() {
            if let Some(running) = self
                .executions
                .iter()
                .map(|e| e.state())
                .find(|s| s.is_running())
            {
                return running;
            }
            if let Some(failed) = self.executions.iter().map(|e| e.state()).find(|s| {
                matches!(
                    s,
                    TaskState::Settled(
                        TaskStatus::Fail
                            | TaskStatus::Transport
                            | TaskStatus::Blocked
                            | TaskStatus::Truncated
                    )
                )
            }) {
                return failed;
            }
            return self
                .executions
                .last()
                .map_or(TaskState::Pending, |e| e.state());
        }
        if self.result.is_none()
            && let Some(round) = self.rounds.last()
        {
            return round.state();
        }
        if self.result.is_none() && self.instances.iter().any(|i| i.state().is_running()) {
            let newest = self
                .instances
                .iter()
                .filter(|i| i.state().is_running())
                .filter_map(|i| i.attempt.map(|a| a.number))
                .max()
                .unwrap_or(1);
            return TaskState::Running(newest);
        }
        TaskState::of(self.attempt.as_ref(), self.result.as_ref())
    }

    pub fn is_fanout(&self) -> bool {
        !self.over.is_empty()
            || !self.over_items.is_empty()
            || self.repeat.is_some()
            || !self.instances.is_empty()
    }

    /// How many instances settled with each kind of outcome.
    pub fn instance_counts(&self) -> InstanceCounts {
        let mut counts = InstanceCounts::default();
        for instance in &self.instances {
            match instance.state() {
                TaskState::Pending => counts.pending += 1,
                TaskState::Running(_) => counts.running += 1,
                TaskState::Settled(TaskStatus::Pass) => counts.passed += 1,
                TaskState::Settled(TaskStatus::Skipped | TaskStatus::NotTaken) => {
                    counts.skipped += 1
                }
                TaskState::Settled(_) => counts.failed += 1,
            }
        }
        counts
    }

    /// Its own result, then each instance's and each round's.
    fn results(&self) -> impl Iterator<Item = &Outcome> {
        self.executions
            .iter()
            .filter_map(|execution| execution.result.as_ref())
            .chain(self.result.iter().filter(|_| self.executions.is_empty()))
            .chain(
                self.instances
                    .iter()
                    .filter(|_| self.executions.is_empty())
                    .filter_map(|i| i.result.as_ref()),
            )
            .chain(
                self.rounds
                    .iter()
                    .filter(|_| self.executions.is_empty())
                    .filter_map(|r| r.result.as_ref()),
            )
    }

    /// The most attempts any instance or round, or the task itself, took.
    pub fn retries(&self) -> u32 {
        self.results()
            .map(|r| r.attempts)
            .max()
            .unwrap_or(0)
            .saturating_sub(1)
    }

    /// The agent the task ran on, from its own result or any instance's or round's.
    pub fn agent(&self) -> Option<&TaskAgent> {
        self.results().find_map(|r| r.agent.as_ref())
    }

    /// Every link the task and its instances and rounds reported.
    pub fn links(&self) -> Vec<&LinkView> {
        self.results().flat_map(|r| r.links.iter()).collect()
    }

    /// Every repair the task and its instances and rounds made.
    pub fn repairs(&self) -> Vec<&TaskRepair> {
        self.results().flat_map(|r| r.repairs.iter()).collect()
    }

    pub fn round(&self, n: u32) -> Option<&Round> {
        self.rounds.iter().find(|round| round.n == n)
    }

    /// Where the instance or round `key` stands.
    pub fn part_state(&self, key: &str) -> Option<TaskState> {
        match round_key(key).filter(|_| self.revised.is_some()) {
            Some(n) => self.round(n).map(Round::state),
            None => self
                .instances
                .iter()
                .find(|i| i.key == key)
                .map(|e| e.state()),
        }
    }

    /// The round an event naming only the task belongs to: the one in flight, else the next.
    /// `None` outside a loop or once the loop settled.
    fn round_in_flight(&self) -> Option<u32> {
        if self.revised.is_none() || self.result.is_some() {
            return None;
        }
        Some(match self.rounds.last() {
            Some(round) if round.result.is_none() => round.n,
            Some(round) => round.n + 1,
            None => 1,
        })
    }
}

/// The reviser's failing result that sent `task` into round `n`.
pub fn sent_back<'a>(tasks: &'a [TaskView], task: &TaskView, n: u32) -> Option<&'a Outcome> {
    let by = &task.revised.as_ref()?.by;
    tasks
        .iter()
        .find(|t| t.name == *by)?
        .round(n.checked_sub(1)?)?
        .result
        .as_ref()
        .filter(|result| result.status == TaskStatus::Fail)
}

impl Round {
    pub fn state(&self) -> TaskState {
        TaskState::of(self.attempt.as_ref(), self.result.as_ref())
    }

    /// `task[round-N]`, as the log names it.
    pub fn name(&self, task: &str) -> String {
        format!("{task}[round-{}]", self.n)
    }
}

impl TaskState {
    pub fn is_running(self) -> bool {
        matches!(self, TaskState::Running(_))
    }
}

impl Instance {
    pub fn state(&self) -> TaskState {
        TaskState::of(self.attempt.as_ref(), self.result.as_ref())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstanceCounts {
    pub pending: usize,
    pub running: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl InstanceCounts {
    pub fn total(self) -> usize {
        self.pending + self.running + self.passed + self.failed + self.skipped
    }
}

/// `edit[layernorm]` is instance `layernorm` of `edit`, and `review[round-2]` its second round.
pub fn split_name(task: &str) -> (&str, Option<&str>) {
    match task.split_once('[') {
        Some((base, rest)) => (base, Some(rest.strip_suffix(']').unwrap_or(rest))),
        None => (task, None),
    }
}

/// `round-2` is round 2.
pub fn round_key(key: &str) -> Option<u32> {
    key.strip_prefix("round-")?.parse().ok().filter(|n| *n >= 1)
}

/// Each loop task's reviser and round cap, from the revisers' `revise` lists.
pub fn within(name: &str, scope: &str) -> bool {
    name == scope
        || name
            .strip_prefix(scope)
            .is_some_and(|tail| tail.starts_with('/') || tail.starts_with('['))
}

pub fn scoped_tasks<'a>(
    tasks: &'a [TaskView],
    scope: Option<&str>,
) -> std::borrow::Cow<'a, [TaskView]> {
    if scope.is_none() {
        return std::borrow::Cow::Borrowed(tasks);
    }
    let blocks = Blocks::of(
        tasks
            .iter()
            .filter(|t| t.is_block())
            .map(|t| t.name.as_str()),
    );
    let template = scope
        .and_then(|s| blocks.parse(s).ok())
        .map(|p| p.template().to_string());
    let mut shown: Vec<TaskView> = tasks
        .iter()
        .filter(|t| template.as_ref().is_none_or(|s| within(&t.name, s)))
        .cloned()
        .collect();
    let visible: std::collections::BTreeSet<_> = shown.iter().map(|t| t.name.clone()).collect();
    for task in &mut shown {
        task.depends_on.retain(|name| visible.contains(name));
        if let Some(scope) = scope {
            task.executions.retain(|e| within(&e.key, scope));
            task.loop_stops.retain(|name, _| within(name, scope));
        }
        project_executions(task, &blocks, scope);
    }
    refresh_phases(&mut shown);
    std::borrow::Cow::Owned(shown)
}

fn execution_root(path: &crucible_contract::path::TaskPath) -> String {
    match path.parent() {
        Some(parent) => format!("{parent}/{}", path.last().name),
        None => path.last().name.clone(),
    }
}

fn project_executions(task: &mut TaskView, blocks: &Blocks, scope: Option<&str>) {
    task.result = None;
    task.attempt = None;
    task.started_at = None;
    task.execution_path = None;
    task.instances.clear();
    task.rounds.clear();
    if scope
        .and_then(|scope| blocks.parse(scope).ok())
        .is_some_and(|path| path.last().key.is_some())
        && let Some(execution) = task
            .executions
            .iter()
            .find(|execution| Some(execution.key.as_str()) == scope)
    {
        task.result = execution.result.clone();
        task.attempt = execution.attempt;
        task.started_at = execution.started_at;
        task.execution_path = Some(execution.key.clone());
        return;
    }
    let roots: std::collections::BTreeSet<_> = task
        .executions
        .iter()
        .filter_map(|execution| blocks.parse(&execution.key).ok())
        .map(|path| execution_root(&path))
        .collect();
    if roots.len() != 1 {
        return;
    }
    let Some(root) = roots.into_iter().next() else {
        return;
    };
    task.execution_path = Some(root.clone());
    for execution in &task.executions {
        let Ok(path) = blocks.parse(&execution.key) else {
            continue;
        };
        match &path.last().key {
            None => {
                task.result = execution.result.clone();
                task.attempt = execution.attempt;
                task.started_at = execution.started_at;
            }
            Some(Key::Round(n)) if task.revised.is_some() || !task.loop_again.is_empty() => {
                task.rounds.push(Round {
                    n: *n,
                    attempt: execution.attempt,
                    result: execution.result.clone(),
                    started_at: execution.started_at,
                });
            }
            Some(key) => {
                let key = match key {
                    Key::Round(n) => format!("round-{n}"),
                    Key::Item(key) => key.clone(),
                };
                task.instances.push(Instance {
                    key,
                    attempt: execution.attempt,
                    result: execution.result.clone(),
                    started_at: execution.started_at,
                });
            }
        }
    }
    task.rounds.sort_by_key(|round| round.n);
}

fn refresh_phases(tasks: &mut [TaskView]) {
    let states: BTreeMap<_, _> = tasks
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                (
                    t.result.as_ref().is_some_and(|result| {
                        matches!(
                            result.status,
                            TaskStatus::Pass | TaskStatus::NotTaken | TaskStatus::Skipped
                        )
                    }),
                    t.section.clone(),
                    t.parent.clone(),
                    t.state(),
                ),
            )
        })
        .collect();
    for task in tasks {
        task.inactive_handler = task.section == "catch"
            && task.executions.is_empty()
            && states
                .get(&task.parent)
                .is_some_and(|(settled, _, _, _)| *settled);
        task.phase = if task.inactive_handler {
            Some("not needed")
        } else if task.is_block() && task.result.is_none() {
            let child = |section: &str| {
                states.values().any(|(_, s, parent, state)| {
                    parent == &task.name && s == section && state.is_running()
                })
            };
            if child("ensure") {
                Some("cleanup running")
            } else if child("catch") {
                Some("diagnosing")
            } else if states.values().any(|(_, s, parent, state)| {
                parent == &task.name
                    && s == "task"
                    && matches!(
                        state,
                        TaskState::Settled(TaskStatus::Fail | TaskStatus::Transport)
                    )
            }) {
                Some("body failed")
            } else {
                None
            }
        } else {
            None
        };
    }
}

fn loops(tasks: &mut [TaskView]) {
    let revisers: Vec<(String, Vec<String>, u32)> = tasks
        .iter()
        .filter(|task| !task.revise.is_empty())
        .map(|task| (task.name.clone(), task.revise.clone(), task.max_rounds))
        .collect();
    for task in tasks.iter_mut() {
        task.revised = revisers
            .iter()
            .find(|(by, targets, _)| *by == task.name || targets.contains(&task.name))
            .map(|(by, _, max_rounds)| Revised {
                by: by.clone(),
                max_rounds: *max_rounds,
            });
    }
}

impl RunFold {
    /// Fold one NDJSON line. A line this build cannot decode is skipped, so a newer engine's events
    /// never stop the rest of the log from reading.
    pub fn apply_line(&mut self, line: &str) -> bool {
        match crucible_contract::session::decode(line) {
            Some(event) => self.apply(event),
            None => false,
        }
    }

    pub fn apply(&mut self, event: SessionEvent) -> bool {
        let changed = match event {
            SessionEvent::PlanAdmitted {
                plan_version,
                budget_usd,
                tasks,
                nested,
                ..
            } => {
                self.blocks = Blocks::from_admitted(&tasks, &nested);
                let mut previous = std::mem::take(&mut self.tasks);
                self.tasks = tasks
                    .into_iter()
                    .chain(nested)
                    .map(|wire| {
                        let mut task = TaskView::from_wire(wire);
                        if let Some(at) = previous.iter().position(|old| old.name == task.name) {
                            let old = previous.swap_remove(at);
                            task.attempt = old.attempt;
                            task.result = old.result;
                            task.instances = old.instances;
                            task.rounds = old.rounds;
                            task.executions = old.executions;
                            task.loop_stops = old.loop_stops;
                            if let (Some(call), Some(old)) = (&mut task.call, old.call) {
                                call.dispatched = old.dispatched;
                            }
                        }
                        task
                    })
                    .collect();
                loops(&mut self.tasks);
                self.plan_version = plan_version;
                self.budget_usd = budget_usd;
                true
            }
            SessionEvent::FrameStarted { task, at } => {
                self.note_begun(&task);
                let at = at.parse().ok();
                let attempt = Attempt {
                    number: 1,
                    estimate_usd: 0.0,
                };
                self.record_start(&task, attempt, at);
                if let Some(slot) = self.slot(&task) {
                    let (newest, first) = match slot {
                        Slot::Task(task) => (&mut task.attempt, &mut task.started_at),
                        Slot::Instance(instance) => {
                            (&mut instance.attempt, &mut instance.started_at)
                        }
                        Slot::Round(round) => (&mut round.attempt, &mut round.started_at),
                    };
                    if newest.is_none() {
                        *newest = Some(attempt);
                    }
                    if first.is_none() {
                        *first = at;
                    }
                }
                true
            }
            SessionEvent::TaskStarted {
                task,
                attempt,
                estimate_usd,
                at,
                ..
            } => {
                self.note_begun(&task);
                let attempt = Attempt {
                    number: attempt,
                    estimate_usd,
                };
                let at = at.and_then(|at| at.parse().ok());
                let task = self.placed(task);
                self.record_start(&task, attempt, at);
                let (newest, first) = match self.slot(&task) {
                    Some(Slot::Task(task)) => {
                        if !task.parent.is_empty() {
                            task.result = None;
                        }
                        (&mut task.attempt, &mut task.started_at)
                    }
                    Some(Slot::Instance(instance)) => {
                        (&mut instance.attempt, &mut instance.started_at)
                    }
                    Some(Slot::Round(round)) => (&mut round.attempt, &mut round.started_at),
                    None => return false,
                };
                *newest = Some(attempt);
                if first.is_none() {
                    *first = at;
                }
                true
            }
            SessionEvent::TaskResult {
                task,
                status,
                attempts,
                cost_usd,
                output,
                links,
                agent,
                repairs,
                note,
                blocked,
                transport,
                secs,
                at,
                reused_from,
                ..
            } => {
                self.note_begun(&task);
                let outcome = Outcome {
                    status,
                    attempts,
                    cost_usd: cost_usd.max(0.0),
                    secs,
                    at: at.and_then(|at| at.parse().ok()),
                    output,
                    note,
                    links: links
                        .into_iter()
                        .map(|link| LinkView {
                            provider: link.provider.as_str(),
                            kind: link.kind.as_str(),
                            label: link.label,
                            url: link.url.as_str().to_string(),
                        })
                        .collect(),
                    agent: agent.map(|agent| *agent),
                    repairs,
                    blocked,
                    transport,
                    reused_from,
                };
                if let Some(execution) = self.execution(&task) {
                    execution.result = Some(outcome.clone());
                }
                match self.slot(&task) {
                    Some(Slot::Task(task)) => task.result = Some(outcome),
                    Some(Slot::Instance(instance)) => instance.result = Some(outcome),
                    Some(Slot::Round(round)) => round.result = Some(outcome),
                    None => return false,
                }
                true
            }
            SessionEvent::LoopStopped { task, reason, .. } => {
                let template = self
                    .blocks
                    .parse(&task)
                    .ok()
                    .map(|p| p.template().to_string());
                if let Some(view) = self
                    .tasks
                    .iter_mut()
                    .find(|t| Some(&t.name) == template.as_ref())
                {
                    view.loop_stops.insert(task, reason);
                }
                true
            }
            SessionEvent::Note { msg } => {
                self.notes.push(msg);
                if self.notes.len() > NOTES {
                    self.notes.remove(0);
                }
                true
            }
            SessionEvent::TaskAgent {
                task,
                attempt,
                event,
            } => {
                self.note_begun(&task);
                let task = self.placed(task);
                let line = LogLine::from_agent(&task, &event);
                let kept = line.is_some();
                if let Some(line) = line {
                    self.transcript.push(line);
                    self.agent_events.push(AgentStep {
                        task,
                        attempt,
                        event,
                    });
                }
                kept
            }
            SessionEvent::TaskOutput {
                task,
                stream,
                lines,
                ..
            } => {
                let stderr = stream == crucible_contract::event::RawStream::Stderr;
                let task = self.placed(task);
                self.transcript
                    .extend(LogLine::from_output(&task, stderr, &lines));
                true
            }
            SessionEvent::TaskOutputDropped { task, lines, .. } => {
                let task = self.placed(task);
                self.transcript.push(LogLine::dropped_output(&task, lines));
                true
            }
            SessionEvent::Shutdown {
                outcome, reason, ..
            } => {
                self.shutdown = Some(Shutdown { outcome, reason });
                true
            }
            SessionEvent::CallDispatched {
                task,
                instance,
                attempt,
                alias,
                call,
                handle,
                link,
            } => {
                let Some(task) = self.tasks.iter_mut().find(|t| t.name == task) else {
                    return false;
                };
                let held = task.call.get_or_insert_with(|| CallTask {
                    alias,
                    kind: handle.kind(),
                    params: Default::default(),
                    dispatched: Vec::new(),
                });
                held.record(Dispatched {
                    instance,
                    attempt,
                    call,
                    handle,
                    link,
                });
                true
            }
            _ => false,
        };
        if changed {
            for task in &mut self.tasks {
                if !task.parent.is_empty() && !task.executions.is_empty() {
                    project_executions(task, &self.blocks, None);
                }
            }
            refresh_phases(&mut self.tasks);
        }
        changed
    }

    fn execution(&mut self, name: &str) -> Option<&mut Instance> {
        let template = self.blocks.parse(name).ok()?.template().to_string();
        let task = self.tasks.iter_mut().find(|t| t.name == template)?;
        if !task.executions.iter().any(|e| e.key == name) {
            task.executions.push(std::sync::Arc::new(Instance {
                key: name.to_owned(),
                attempt: None,
                result: None,
                started_at: None,
            }));
        }
        task.executions
            .iter_mut()
            .find(|e| e.key == name)
            .map(std::sync::Arc::make_mut)
    }

    fn record_start(&mut self, name: &str, attempt: Attempt, at: Option<jiff::Timestamp>) {
        if let Some(execution) = self.execution(name) {
            execution.attempt = Some(attempt);
            execution.result = None;
            execution.started_at = execution.started_at.or(at);
        }
    }

    fn note_begun(&mut self, task: &str) {
        for (template, entry) in crucible_contract::frames::begun([task], &self.blocks) {
            let held = self.begun.entry(template).or_default();
            held.rounds = held.rounds.max(entry.rounds);
            held.items.extend(entry.items);
        }
    }

    /// The engine names a loop task's attempts, transcript and output by the task alone and only
    /// its results by round; rounds run one after another, so each lands in the round in flight.
    fn placed(&self, name: String) -> String {
        let path = self.blocks.parse(&name).ok();
        let template = path.as_ref().map(|path| path.template().to_string());
        let round = self
            .tasks
            .iter()
            .find(|task| Some(&task.name) == template.as_ref())
            .and_then(|task| {
                if task.parent.is_empty() {
                    return task.round_in_flight();
                }
                if task.revised.is_none()
                    || path.as_ref()?.last().key.is_some()
                    || task
                        .executions
                        .iter()
                        .any(|execution| execution.key == name && execution.result.is_some())
                {
                    return None;
                }
                let latest = task
                    .executions
                    .iter()
                    .filter_map(|execution| {
                        let path = self.blocks.parse(&execution.key).ok()?;
                        if execution_root(&path) != name {
                            return None;
                        }
                        match path.last().key {
                            Some(Key::Round(n)) => Some((n, execution.result.is_some())),
                            _ => None,
                        }
                    })
                    .max_by_key(|(n, _)| *n);
                Some(match latest {
                    Some((n, false)) => n,
                    Some((n, true)) => n.saturating_add(1),
                    None => 1,
                })
            });
        match round {
            Some(n) => format!("{name}[round-{n}]"),
            None => name,
        }
    }

    fn slot(&mut self, name: &str) -> Option<Slot<'_>> {
        if let Ok(path) = self.blocks.parse(name) {
            let template = path.template().to_string();
            let task = self.tasks.iter_mut().find(|task| task.name == template)?;
            return match &path.last().key {
                Some(Key::Round(n)) if task.revised.is_some() || !task.loop_again.is_empty() => {
                    round_slot(task, *n)
                }
                Some(Key::Round(n)) => instance_slot(task, &format!("round-{n}")),
                Some(Key::Item(key)) => instance_slot(task, key),
                None => {
                    if path.parent().is_some() {
                        let mut loop_round = None;
                        let mut has_item = false;
                        for component in path.components() {
                            match component.key {
                                Some(Key::Round(n)) => loop_round = Some(n),
                                Some(Key::Item(_)) => has_item = true,
                                None => {}
                            }
                        }
                        if let Some(n) = loop_round.filter(|_| !has_item) {
                            return round_slot(task, n);
                        }
                    }
                    Some(Slot::Task(task))
                }
            };
        }
        let (base, key) = split_name(name);
        let task = self.tasks.iter_mut().find(|task| task.name == base)?;
        let Some(key) = key else {
            return Some(Slot::Task(task));
        };
        if let Some(n) = round_key(key).filter(|_| task.revised.is_some()) {
            return round_slot(task, n);
        }
        instance_slot(task, key)
    }

    pub fn spent(&self) -> f64 {
        count_spend(
            self.tasks.iter().filter_map(|task| {
                task.result
                    .as_ref()
                    .map(|r| (task.name.as_str(), r.cost_usd))
            }),
            &self.blocks,
        )
        .max(0.0)
    }

    pub fn passed(&self) -> usize {
        self.settled()
            .filter(|status| *status == TaskStatus::Pass)
            .count()
    }

    pub fn failed(&self) -> usize {
        self.settled()
            .filter(|status| {
                !matches!(
                    status,
                    TaskStatus::Pass | TaskStatus::Skipped | TaskStatus::NotTaken
                )
            })
            .count()
    }

    fn settled(&self) -> impl Iterator<Item = TaskStatus> + '_ {
        self.tasks
            .iter()
            .filter(|task| task.parent.is_empty())
            .filter_map(|task| task.result.as_ref().map(|result| result.status))
    }

    pub fn required_settled(&self) -> bool {
        self.tasks
            .iter()
            .filter(|task| task.parent.is_empty() && task.required)
            .all(|task| task.result.is_some())
    }

    pub fn required_passed(&self) -> bool {
        self.tasks
            .iter()
            .filter(|task| task.parent.is_empty() && task.required)
            .all(|task| {
                task.result
                    .as_ref()
                    .is_some_and(|result| result.status == TaskStatus::Pass)
            })
    }
}

fn round_slot(task: &mut TaskView, n: u32) -> Option<Slot<'_>> {
    let at = match task.rounds.binary_search_by_key(&n, |round| round.n) {
        Ok(at) => at,
        Err(at) => {
            task.rounds.insert(
                at,
                Round {
                    n,
                    attempt: None,
                    result: None,
                    started_at: None,
                },
            );
            at
        }
    };
    task.rounds.get_mut(at).map(Slot::Round)
}

fn instance_slot<'a>(task: &'a mut TaskView, key: &str) -> Option<Slot<'a>> {
    let at = match task.instances.iter().position(|i| i.key == key) {
        Some(at) => at,
        None => {
            task.instances.push(Instance {
                key: key.to_string(),
                attempt: None,
                result: None,
                started_at: None,
            });
            task.instances.len() - 1
        }
    };
    task.instances.get_mut(at).map(Slot::Instance)
}

enum Slot<'a> {
    Task(&'a mut TaskView),
    Instance(&'a mut Instance),
    Round(&'a mut Round),
}

#[cfg(test)]
mod tests {
    use crate::session::{Revised, RunFold, TaskState, sent_back};
    use crucible_contract::emits::{DeclaredFile, EmitWire};
    use crucible_contract::session::{BlockedReasonKind, TaskStatus};

    const FANOUT: &str = r##"{"v":1,"kind":"plan_admitted","plan_version":1,"budget_usd":10.0,"tasks":[{"name":"seed","kind":"command","depends_on":[],"required":true,"emits":[{"field":"kernels"}],"emits_files":["traces/seed.log"],"timeout":"90m","command":"\nset -eu\n\n  python seed.py --out traces/seed.log\n"},{"name":"edit","kind":"agent","depends_on":["seed"],"required":true,"over":"seed.kernels"},{"name":"audit","kind":"agent","depends_on":["edit"],"required":false}]}
{"v":1,"kind":"task_started","task":"seed","attempt":1,"estimate_usd":0.0}
{"v":1,"kind":"task_result","task":"seed","status":"pass","task_kind":"command","attempts":1,"cost_usd":0.0,"output":{"kernels":["a","b"]},"note":"","secs":3.5}
{"v":1,"kind":"task_started","task":"edit[a]","attempt":1,"estimate_usd":1.25}
{"v":1,"kind":"task_started","task":"edit[b]","attempt":1,"estimate_usd":1.25}
{"v":1,"kind":"task_started","task":"edit[a]","attempt":2,"estimate_usd":1.25}
{"v":1,"kind":"task_result","task":"edit[a]","status":"pass","attempts":2,"cost_usd":0.75,"agent":{"harness":"claude","model":"glm-5-3","effort":"low"},"links":[{"url":"https://github.com/o/r/pull/7","provider":"github","kind":"pull_request","label":"#7"}],"repairs":[{"label":"edit[a] repair 1/2","round":1,"of":2,"cost_usd":0.1,"notes":["missing field"]}]}
not json at all
{"v":1,"kind":"some_future_event","x":1}
{"v":1,"kind":"note","msg":"budget 40% spent"}
"##;

    fn fold(text: &str) -> RunFold {
        let mut fold = RunFold::default();
        for line in text.lines() {
            fold.apply_line(line);
        }
        fold
    }

    #[test]
    fn a_fanout_in_flight_tracks_each_instance_and_its_retries() {
        let fold = fold(FANOUT);
        assert_eq!(fold.plan_version, 1);
        assert_eq!(fold.tasks.len(), 3);

        let seed = &fold.tasks[0];
        assert_eq!(seed.state(), TaskState::Settled(TaskStatus::Pass));
        assert_eq!(
            seed.emits,
            [EmitWire {
                field: "kernels".into(),
                ty: None
            }]
        );
        assert_eq!(seed.files, [DeclaredFile::from("traces/seed.log")]);
        assert_eq!(seed.timeout, "90m");
        assert!((seed.result.as_ref().unwrap().secs - 3.5).abs() < 1e-9);

        let edit = &fold.tasks[1];
        assert!(edit.is_fanout());
        assert_eq!(edit.instances.len(), 2);
        assert_eq!(edit.state(), TaskState::Running(1));
        let counts = edit.instance_counts();
        assert_eq!((counts.passed, counts.running, counts.total()), (1, 1, 2));
        assert_eq!(edit.retries(), 1);
        assert_eq!(edit.agent().map(|a| a.model.as_str()), Some("glm-5-3"));
        let links = edit.links();
        assert_eq!(links.len(), 1);
        assert_eq!(
            (links[0].provider, links[0].kind, links[0].label.as_str()),
            ("github", "pull_request", "#7")
        );
        assert_eq!(edit.instances[0].result.as_ref().unwrap().repairs.len(), 1);

        assert_eq!(fold.tasks[2].state(), TaskState::Pending);
        assert_eq!(fold.notes, ["budget 40% spent"]);
        assert!(fold.shutdown.is_none());
    }

    #[test]
    fn a_settled_run_counts_its_plan_tasks_not_their_instances() {
        let text = format!(
            "{FANOUT}{}\n{}\n{}\n{}\n",
            r#"{"v":1,"kind":"task_result","task":"edit[b]","status":"fail","attempts":1,"cost_usd":0.5,"note":"build broke"}"#,
            r#"{"v":1,"kind":"task_result","task":"edit","status":"fail","attempts":1,"cost_usd":1.25,"output":{"instances":2,"passed":1,"failed":1}}"#,
            r#"{"v":1,"kind":"task_result","task":"audit","status":"blocked","attempts":0,"blocked":{"reason":"dependency_did_not_pass"},"note":"edit did not pass"}"#,
            r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"required task edit failed"}"#,
        );
        let fold = fold(&text);
        assert_eq!(fold.passed(), 1);
        assert_eq!(fold.failed(), 2);
        assert!((fold.spent() - 1.25).abs() < 1e-9);
        assert!(fold.required_settled());
        assert!(!fold.required_passed());
        let audit = &fold.tasks[2];
        assert_eq!(
            audit
                .result
                .as_ref()
                .unwrap()
                .blocked
                .as_ref()
                .map(|b| b.reason),
            Some(BlockedReasonKind::DependencyDidNotPass)
        );
        assert_eq!(
            fold.shutdown.as_ref().map(|s| s.reason.as_str()),
            Some("required task edit failed")
        );
        assert_eq!(fold.tasks[1].instance_counts().failed, 1);
    }

    #[test]
    fn a_revised_plan_keeps_what_its_surviving_tasks_already_did() {
        let text = format!(
            "{FANOUT}{}\n",
            r#"{"v":1,"kind":"plan_admitted","plan_version":2,"budget_usd":12.0,"tasks":[{"name":"seed","kind":"command","required":true},{"name":"report","kind":"command","required":true}]}"#,
        );
        let fold = fold(&text);
        assert_eq!(fold.plan_version, 2);
        assert_eq!(
            fold.tasks
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["seed", "report"]
        );
        assert!(fold.tasks[0].result.is_some());
        assert_eq!(fold.tasks[1].state(), TaskState::Pending);
    }

    #[test]
    fn a_command_task_keeps_what_it_runs_and_briefs_it_by_its_first_line() {
        let fold = fold(FANOUT);
        let seed = &fold.tasks[0];
        assert_eq!(
            seed.command,
            "\nset -eu\n\n  python seed.py --out traces/seed.log\n"
        );
        assert_eq!(seed.command_brief(), Some(("set -eu", 1)));
        assert_eq!(fold.tasks[1].command, "");
        assert_eq!(fold.tasks[1].command_brief(), None);
    }

    #[test]
    fn executable_commands_keep_argument_boundaries_in_the_desktop_display() {
        let text = serde_json::json!({"v":1, "kind":"plan_admitted", "plan_version":1, "budget_usd":1.0, "tasks":[{"name":"test", "kind":"command", "command":{"executable":"python3", "args":["a b", "$HOME", ""]}}]}).to_string();
        let fold = fold(&text);
        assert_eq!(fold.tasks[0].command, r#""python3" "a b" "$HOME" """#);
        assert_eq!(
            fold.tasks[0].command_brief(),
            Some((fold.tasks[0].command.as_str(), 0))
        );
    }

    #[test]
    fn command_output_folds_into_the_tasks_log_by_stream_with_the_cut_said() {
        let text = format!(
            "{FANOUT}{}\n{}\n{}\n",
            r#"{"v":1,"kind":"task_output","task":"edit[a]","attempt":1,"stream":"stdout","lines":["fetching RHAI-21041","2 tickets"]}"#,
            r#"{"v":1,"kind":"task_output","task":"edit[a]","attempt":1,"stream":"stderr","lines":["warning: slow"]}"#,
            r#"{"v":1,"kind":"task_output_dropped","task":"edit[a]","attempt":1,"lines":41}"#,
        );
        let fold = fold(&text);
        use crate::logline::{Body, Group};
        let bodies: Vec<&Body> = fold.transcript.iter().map(|l| &l.body).collect();
        assert_eq!(
            bodies[..3],
            [
                &Body::Output {
                    stderr: false,
                    text: "fetching RHAI-21041".into()
                },
                &Body::Output {
                    stderr: false,
                    text: "2 tickets".into()
                },
                &Body::Output {
                    stderr: true,
                    text: "warning: slow".into()
                },
            ]
        );
        assert!(fold.transcript.iter().all(|l| l.is_for("edit")));
        assert_eq!(fold.transcript[0].group(), Group::Task);
        let dropped = &fold.transcript[3];
        assert!(dropped.is_problem());
        assert_eq!(
            dropped.summary().as_deref(),
            Some("41 more output lines past the cap were not recorded")
        );
        assert!(fold.agent_events.is_empty(), "output is not an agent turn");
    }

    #[test]
    fn task_agent_events_fold_into_a_whole_text_transcript_per_instance() {
        let text = format!(
            "{FANOUT}{}\n{}\n{}\n{}\n{}\n",
            r#"{"v":1,"kind":"task_agent","task":"edit[a]","attempt":2,"event":{"kind":"thinking","delta":"Which kernel?"}}"#,
            r#"{"v":1,"kind":"task_agent","task":"edit[a]","attempt":2,"event":{"kind":"text","delta":"First line.\nSecond line, yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"}}"#,
            r#"{"v":1,"kind":"task_agent","task":"edit[b]","attempt":1,"event":{"kind":"tool","name":"Bash","summary":"$ make","failed":true}}"#,
            r#"{"v":1,"kind":"task_agent","task":"edit[b]","attempt":1,"event":{"kind":"raw","text":"noise","stream":"stderr"}}"#,
            r#"{"v":1,"kind":"task_agent","task":"edit[b]","attempt":1,"event":{"kind":"result","subtype":"success","turns":3,"cost_usd":0.2}}"#,
        );
        let fold = fold(&text);
        assert_eq!(fold.transcript.len(), 4, "raw output has no line");
        assert_eq!(fold.agent_events.len(), 4);
        assert_eq!(
            (
                fold.agent_events[2].task.as_str(),
                fold.agent_events[2].attempt
            ),
            ("edit[b]", 1)
        );
        let said = &fold.transcript[1];
        assert_eq!(said.task.as_deref(), Some("edit[a]"));
        assert!(said.is_for("edit"));
        let crate::logline::Body::Say(body) = &said.body else {
            panic!("expected assistant text, got {:?}", said.body);
        };
        assert!(body.ends_with("yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"), "kept whole");
        assert!(body.contains('\n'), "kept its lines");

        let activity = crate::logline::activity(&fold.transcript, "edit");
        assert_eq!((activity.tools, activity.failed_tools), (1, 1));
        assert_eq!(
            activity.last.as_deref(),
            Some("result success turns=3 cost=$0.2000")
        );
    }

    const REVISE: &str = include_str!("../fixtures/revise-session.jsonl");

    /// The first `n` lines of the revise run, as a live follower would have them.
    fn revise_until(n: usize) -> RunFold {
        fold(&REVISE.lines().take(n).collect::<Vec<_>>().join("\n"))
    }

    #[test]
    fn a_revise_loop_folds_its_rounds_apart_from_fanout_instances() {
        let fold = fold(REVISE);
        let [author, review, report] = &fold.tasks[..] else {
            panic!("three tasks, got {:?}", fold.tasks);
        };
        for task in [author, review] {
            assert!(task.instances.is_empty(), "{} has no instances", task.name);
            assert!(!task.is_fanout(), "{} is not a fan-out", task.name);
            assert_eq!(
                task.revised,
                Some(Revised {
                    by: "review".into(),
                    max_rounds: 3
                })
            );
            assert_eq!(
                task.rounds.iter().map(|r| r.n).collect::<Vec<_>>(),
                [1, 2],
                "{}",
                task.name
            );
            assert!(task.rounds.iter().all(|r| r.started_at.is_some()));
            assert_eq!(task.state(), TaskState::Settled(TaskStatus::Pass));
        }
        assert_eq!(review.revise, ["author"]);
        assert!(author.revise.is_empty());
        assert_eq!(report.revised, None);
        assert!(report.rounds.is_empty());

        let states: Vec<TaskState> = review.rounds.iter().map(|r| r.state()).collect();
        assert_eq!(
            states,
            [
                TaskState::Settled(TaskStatus::Fail),
                TaskState::Settled(TaskStatus::Pass)
            ]
        );
        assert_eq!(
            author
                .round(2)
                .and_then(|r| r.result.as_ref()?.output.clone()),
            Some(serde_json::json!({"draft": 2}))
        );
        assert_eq!(
            author.part_state("round-1"),
            Some(TaskState::Settled(TaskStatus::Pass))
        );
        assert_eq!(author.part_state("round-3"), None);
        assert!(fold.required_passed());
    }

    #[test]
    fn a_round_names_the_reviser_failure_that_sent_it_back() {
        let fold = fold(REVISE);
        let (author, review) = (&fold.tasks[0], &fold.tasks[1]);
        let why = sent_back(&fold.tasks, author, 2).expect("round 2 was sent back");
        assert_eq!(why.status, TaskStatus::Fail);
        assert_eq!(why.note, "exit 1: rejected: no verdict in hand");
        assert_eq!(
            why.output,
            Some(serde_json::json!({"accepted": false, "why": "the probe hit an unrelated 400"}))
        );
        assert_eq!(sent_back(&fold.tasks, review, 2), Some(why));
        assert_eq!(
            sent_back(&fold.tasks, author, 1),
            None,
            "the first round is not a revision"
        );
        assert_eq!(
            sent_back(&fold.tasks, author, 3),
            None,
            "round 2 passed its review"
        );
        assert_eq!(sent_back(&fold.tasks, &fold.tasks[2], 2), None);
    }

    #[test]
    fn a_loop_in_flight_places_each_start_in_its_round() {
        let fold = revise_until(6);
        let (author, review) = (&fold.tasks[0], &fold.tasks[1]);
        assert_eq!(author.rounds.len(), 2);
        assert_eq!(
            author.round(2).map(|r| r.state()),
            Some(TaskState::Running(1))
        );
        assert_eq!(author.state(), TaskState::Running(1));
        assert!(author.attempt.is_none(), "the start belongs to the round");
        assert_eq!(review.rounds.len(), 1);
        assert_eq!(review.state(), TaskState::Settled(TaskStatus::Fail));
        assert!(review.result.is_none(), "the loop has not settled");

        let next = revise_until(8);
        assert_eq!(next.tasks[1].rounds.len(), 2);
        assert_eq!(next.tasks[1].state(), TaskState::Running(1));
    }

    #[test]
    fn a_rounds_transcript_and_output_land_in_that_round() {
        let mut lines: Vec<&str> = REVISE.lines().collect();
        let said = r#"{"v":1,"kind":"task_agent","task":"author","attempt":1,"event":{"kind":"text","delta":"Adding the verdict."}}"#;
        let printed = r#"{"v":1,"kind":"task_output","task":"author","attempt":1,"stream":"stdout","lines":["revising against the review"]}"#;
        let first = r#"{"v":1,"kind":"task_agent","task":"author","attempt":1,"event":{"kind":"text","delta":"First draft."}}"#;
        lines.insert(6, printed);
        lines.insert(6, said);
        lines.insert(2, first);
        let fold = fold(&lines.join("\n"));
        let named: Vec<Option<&str>> = fold.transcript.iter().map(|l| l.task.as_deref()).collect();
        assert_eq!(
            named,
            [
                Some("author[round-1]"),
                Some("author[round-2]"),
                Some("author[round-2]")
            ]
        );
        assert_eq!(
            fold.agent_events
                .iter()
                .map(|e| e.task.as_str())
                .collect::<Vec<_>>(),
            ["author[round-1]", "author[round-2]"]
        );
        assert!(fold.transcript.iter().all(|l| l.is_for("author")));
        assert!(fold.transcript[1].is_for("author[round-2]"));
        assert!(!fold.transcript[0].is_for("author[round-2]"));
    }

    #[test]
    fn a_fanout_key_that_reads_like_a_round_stays_an_instance() {
        let text = format!(
            "{FANOUT}{}\n",
            r#"{"v":1,"kind":"task_result","task":"edit[round-1]","status":"pass","attempts":1}"#,
        );
        let fold = fold(&text);
        let edit = &fold.tasks[1];
        assert!(edit.rounds.is_empty());
        assert!(edit.instances.iter().any(|i| i.key == "round-1"));
    }

    #[test]
    fn a_revised_plan_keeps_the_rounds_its_loop_ran() {
        let plan = REVISE.lines().next().expect("a plan");
        let mut fold = revise_until(9);
        assert!(fold.apply_line(&plan.replace("\"plan_version\":1", "\"plan_version\":2")));
        assert_eq!(fold.plan_version, 2);
        assert_eq!(fold.tasks[0].rounds.len(), 2);
        assert_eq!(fold.tasks[1].rounds.len(), 2);
    }

    #[test]
    fn an_event_for_a_task_the_plan_never_named_changes_nothing() {
        let mut fold = fold(FANOUT);
        let before = fold.clone();
        assert!(!fold.apply_line(
            r#"{"v":1,"kind":"task_result","task":"ghost","status":"pass","attempts":1}"#
        ));
        assert_eq!(fold, before);
    }

    const CALLS: &str = r##"{"v":1,"kind":"plan_admitted","plan_version":1,"budget_usd":1.0,"tasks":[{"name":"build","kind":"command","required":true,"emits":[{"field":"version"}]},{"name":"ship","kind":"call","depends_on":["build"],"required":true,"call":{"alias":"release","target":"github_workflow","params":{"version":"build"}}},{"name":"triage","kind":"call","depends_on":["build"],"required":true,"over":"build.items","call":{"alias":"triage","target":"playbook"}}]}
{"v":1,"kind":"call_dispatched","task":"ship","attempt":1,"alias":"release","call":"c-1","handle":{"kind":"github_workflow","repo":"acme/app","run_id":42},"link":{"kind":"external","url":"https://github.com/acme/app/actions/runs/42"}}
{"v":1,"kind":"call_dispatched","task":"triage","instance":"a","attempt":1,"alias":"triage","call":"c-2","handle":{"kind":"playbook","run":"run-a1"},"link":{"kind":"run","run":"run-a1"}}
{"v":1,"kind":"call_dispatched","task":"triage","instance":"a","attempt":2,"alias":"triage","call":"c-3","handle":{"kind":"playbook","run":"run-a2"}}
{"v":1,"kind":"call_dispatched","task":"triage","instance":"a","attempt":1,"alias":"triage","call":"c-2","handle":{"kind":"playbook","run":"run-a1"}}
"##;

    #[test]
    fn a_call_task_carries_its_alias_kind_bindings_and_target_link() {
        use crucible_contract::calls::{CallId, CallKind, NodeLink, TargetHandle};

        let fold = fold(CALLS);
        let ship = &fold.tasks[1];
        assert_eq!(ship.kind, "call");
        let call = ship.call.as_ref().expect("a call");
        assert_eq!(
            (call.alias.as_str(), call.kind),
            ("release", CallKind::GithubWorkflow)
        );
        assert_eq!(call.bound_by("build").collect::<Vec<_>>(), ["version"]);
        assert_eq!(call.bound_by("ship").count(), 0);
        assert!(matches!(
            call.link(),
            Some(NodeLink::External { url }) if url.as_str() == "https://github.com/acme/app/actions/runs/42"
        ));
        assert_eq!(
            call.dispatch(None).map(|d| (&d.call, &d.handle)),
            Some((
                &CallId("c-1".into()),
                &TargetHandle::GithubWorkflow {
                    repo: crucible_contract::calls::GithubRepo::parse("acme/app").unwrap(),
                    run_id: 42
                }
            ))
        );
    }

    #[test]
    fn a_mapped_call_keeps_each_instances_newest_dispatch() {
        let fold = fold(CALLS);
        let call = fold.tasks[2].call.as_ref().expect("a call");
        assert_eq!(call.dispatched.len(), 1);
        let a = call.dispatch(Some("a")).expect("instance a");
        assert_eq!((a.attempt, a.call.0.as_str()), (2, "c-3"));
        assert!(call.dispatch(None).is_none());
        assert!(call.link().is_none());
    }

    #[test]
    fn a_dispatch_for_an_unnamed_task_changes_nothing_and_a_replan_keeps_dispatches() {
        let mut fold = fold(CALLS);
        let before = fold.clone();
        assert!(!fold.apply_line(
            r#"{"v":1,"kind":"call_dispatched","task":"ghost","attempt":1,"alias":"x","call":"c","handle":{"kind":"playbook","run":"r"}}"#
        ));
        assert_eq!(fold, before);
        let plan = CALLS.lines().next().expect("a plan");
        assert!(fold.apply_line(&plan.replace("\"plan_version\":1", "\"plan_version\":2")));
        assert_eq!(fold.tasks[1].call, before.tasks[1].call);
    }

    #[test]
    fn a_dispatch_before_any_plan_wire_call_still_names_its_target() {
        let mut fold = fold(
            r#"{"v":1,"kind":"plan_admitted","plan_version":1,"budget_usd":1.0,"tasks":[{"name":"ship","kind":"call","required":true}]}"#,
        );
        assert!(fold.tasks[0].call.is_none());
        assert!(fold.apply_line(
            r#"{"v":1,"kind":"call_dispatched","task":"ship","attempt":1,"alias":"release","call":"c-1","handle":{"kind":"playbook","run":"run-9"}}"#
        ));
        let call = fold.tasks[0].call.as_ref().expect("a call");
        assert_eq!(
            (call.alias.as_str(), call.kind),
            ("release", crucible_contract::calls::CallKind::Playbook)
        );
        assert!(call.params.is_empty());
    }

    #[test]
    fn a_nested_block_session_folds_blocks_begun_and_nested_statuses() {
        let fixture = include_str!("../../crucible/tests/fixtures/blocks-session.jsonl");
        let fold = fold(fixture);

        assert_eq!(fold.tasks.len(), 12);
        assert!(fold.blocks.contains("search"));
        assert!(fold.blocks.contains("trials"));
        assert!(fold.blocks.contains("ship"));
        assert!(!fold.blocks.contains("setup"));

        assert_eq!(fold.begun.get("search").map(|b| b.rounds), Some(3));
        assert_eq!(
            fold.begun.get("trials").map(|b| b
                .items
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()),
            Some(vec!["large", "medium", "small"])
        );

        let by_name = |name: &str| fold.tasks.iter().find(|t| t.name == name).unwrap();
        let search = by_name("search");
        assert!(search.is_block());
        assert_eq!(search.short_name(), "search");
        assert_eq!(search.depth(), 0);
        assert_eq!(search.loop_label(Some(3)).as_deref(), Some("step.go 3/5"));
        assert_eq!(search.rounds.len(), 3);
        assert_eq!(search.state(), TaskState::Settled(TaskStatus::Pass));

        let step = by_name("search/step");
        assert!(!step.is_block());
        assert_eq!(step.parent, "search");
        assert_eq!(step.section, "task");
        assert_eq!(step.short_name(), "step");
        assert_eq!(step.depth(), 1);
        assert_eq!(step.executions.len(), 3);
        assert_eq!(step.state(), TaskState::Settled(TaskStatus::Pass));

        let trials = by_name("trials");
        assert!(trials.is_block());
        assert_eq!(trials.instances.len(), 3);
        assert_eq!(trials.state(), TaskState::Settled(TaskStatus::Pass));

        let score = by_name("trials/score");
        assert_eq!(score.state(), TaskState::Settled(TaskStatus::Pass));

        let diagnose = by_name("ship/diagnose");
        assert_eq!(diagnose.section, "catch");
        assert_eq!(diagnose.state(), TaskState::Settled(TaskStatus::NotTaken));
        assert_eq!(diagnose.phase, Some("not needed"));

        let cleanup = by_name("ship/cleanup");
        assert_eq!(cleanup.section, "ensure");
        assert_eq!(cleanup.state(), TaskState::Settled(TaskStatus::Pass));

        assert_eq!(fold.passed(), 5);
        assert_eq!(fold.failed(), 0);
        assert!(fold.required_settled());
        assert!(fold.required_passed());
    }

    #[test]
    fn block_spend_does_not_double_count_nested_children() {
        let text = concat!(
            r#"{"v":1,"kind":"plan_admitted","plan_version":1,"budget_usd":5.0,"tasks":[{"name":"ship","kind":"block","required":true}],"nested":[{"name":"ship/a","kind":"agent","required":true,"parent":"ship","section":"task"}]}"#,
            "\n",
            r#"{"v":1,"kind":"task_result","task":"ship/a","status":"pass","attempts":1,"cost_usd":0.4}"#,
            "\n",
            r#"{"v":1,"kind":"task_result","task":"ship","status":"pass","attempts":1,"cost_usd":0.4}"#,
            "\n",
        );
        let fold = fold(text);
        assert!((fold.spent() - 0.4).abs() < 1e-9);
    }
    #[test]
    fn mapped_children_keep_each_execution_and_scope_their_outputs() {
        let fold = fold(include_str!(
            "../../crucible/tests/fixtures/blocks-session.jsonl"
        ));
        let score = fold
            .tasks
            .iter()
            .find(|t| t.name == "trials/score")
            .unwrap();
        assert_eq!(score.executions.len(), 3);
        let outputs: Vec<_> = score
            .executions
            .iter()
            .map(|e| {
                (
                    e.key.as_str(),
                    e.result.as_ref().unwrap().output.as_ref().unwrap()["score"].clone(),
                )
            })
            .collect();
        assert_eq!(
            outputs,
            [
                ("trials[small]/score", serde_json::json!(5)),
                ("trials[medium]/score", serde_json::json!(6)),
                ("trials[large]/score", serde_json::json!(5))
            ]
        );
        let tasks = crate::session::scoped_tasks(&fold.tasks, Some("trials[medium]"));
        let score = tasks.iter().find(|t| t.name == "trials/score").unwrap();
        assert_eq!(score.executions.len(), 1);
        assert_eq!(
            score.execution_path.as_deref(),
            Some("trials[medium]/score")
        );
        assert_eq!(
            score.result.as_ref().unwrap().output.as_ref().unwrap()["score"],
            6
        );
        let all = crate::session::scoped_tasks(&fold.tasks, None);
        assert!(
            all.iter()
                .find(|t| t.name == "trials/score")
                .unwrap()
                .result
                .is_none()
        );
    }

    #[test]
    fn nested_round_numbers_do_not_collide_across_outer_rounds() {
        let mut fold = RunFold::default();
        fold.apply_line(r#"{"kind":"plan_admitted","plan_version":1,"budget_usd":1,"tasks":[{"name":"outer","kind":"block"}],"nested":[{"name":"outer/inner","kind":"block","parent":"outer","section":"task"},{"name":"outer/inner/leaf","kind":"command","parent":"outer/inner","section":"task"}]}"#);
        for outer in 1..=2 {
            let line = serde_json::json!({"kind":"task_result","task":format!("outer[round-{outer}]/inner[round-1]/leaf"),"status":"pass","attempts":1,"cost_usd":0,"output":{"outer":outer}});
            fold.apply_line(&line.to_string());
        }
        let leaf = fold
            .tasks
            .iter()
            .find(|t| t.name == "outer/inner/leaf")
            .unwrap();
        assert_eq!(leaf.executions.len(), 2);
        assert_ne!(leaf.executions[0].result, leaf.executions[1].result);
    }
    #[test]
    fn nested_blocks_and_fanouts_keep_their_aggregate_and_parts() {
        let mut fold = RunFold::default();
        fold.apply_line(r#"{"kind":"plan_admitted","plan_version":1,"budget_usd":1,"tasks":[{"name":"outer","kind":"block"}],"nested":[{"name":"outer/search","kind":"block","parent":"outer","section":"task","loop_again":"outer/search/step.go"},{"name":"outer/score","kind":"command","parent":"outer","section":"task","over":"outer/items.values"}]}"#);
        for name in [
            "outer/search[round-1]",
            "outer/search[round-2]",
            "outer/search",
            "outer/score[a]",
            "outer/score[b]",
            "outer/score",
        ] {
            fold.apply_line(&serde_json::json!({"kind":"task_result","task":name,"status":"pass","attempts":2,"cost_usd":0,"output":{"score":7}}).to_string());
        }
        let search = fold
            .tasks
            .iter()
            .find(|task| task.name == "outer/search")
            .unwrap();
        assert_eq!(search.state(), TaskState::Settled(TaskStatus::Pass));
        assert_eq!(search.rounds.len(), 2);
        assert_eq!(
            search.result.as_ref().unwrap().output.as_ref().unwrap()["score"],
            7
        );
        let score = fold
            .tasks
            .iter()
            .find(|task| task.name == "outer/score")
            .unwrap();
        assert_eq!(score.state(), TaskState::Settled(TaskStatus::Pass));
        assert_eq!(score.instances.len(), 2);
        assert_eq!(score.retries(), 1);
    }

    #[test]
    fn scoped_views_clear_unstarted_paths_and_keep_nested_block_results() {
        let mut fold = RunFold::default();
        fold.apply_line(r#"{"kind":"plan_admitted","plan_version":1,"budget_usd":1,"tasks":[{"name":"outer","kind":"block"}],"nested":[{"name":"outer/search","kind":"block","parent":"outer","section":"task","loop_again":"outer/search/step.go"},{"name":"outer/score","kind":"command","parent":"outer","section":"task"},{"name":"outer/search/diagnose","kind":"command","parent":"outer/search","section":"catch"}]}"#);
        for name in [
            "outer[a]/score",
            "outer[a]/search[round-1]",
            "outer[a]/search[round-2]",
            "outer[a]/search",
        ] {
            fold.apply_line(&serde_json::json!({"kind":"task_result","task":name,"status":"pass","attempts":1,"cost_usd":0,"output":{"score":7}}).to_string());
        }
        let waiting = crate::session::scoped_tasks(&fold.tasks, Some("outer[b]"));
        let score = waiting
            .iter()
            .find(|task| task.name == "outer/score")
            .unwrap();
        assert_eq!(score.execution_path, None);
        assert_eq!(score.state(), TaskState::Pending);
        let scoped = crate::session::scoped_tasks(&fold.tasks, Some("outer[a]/search"));
        let search = scoped
            .iter()
            .find(|task| task.name == "outer/search")
            .unwrap();
        assert_eq!(search.execution_path.as_deref(), Some("outer[a]/search"));
        assert_eq!(search.state(), TaskState::Settled(TaskStatus::Pass));
        assert_eq!(search.rounds.len(), 2);
        assert!(
            scoped
                .iter()
                .find(|task| task.name == "outer/search/diagnose")
                .unwrap()
                .inactive_handler
        );
    }

    #[test]
    fn nested_revise_rounds_keep_their_runtime_parent() {
        let mut fold = RunFold::default();
        fold.apply_line(r#"{"kind":"plan_admitted","plan_version":1,"budget_usd":1,"tasks":[{"name":"outer","kind":"block"}],"nested":[{"name":"outer/draft","kind":"command","parent":"outer","section":"task"},{"name":"outer/review","kind":"command","parent":"outer","section":"task","revise":"outer/draft","max_rounds":3}]}"#);
        for parent in ["outer[a]", "outer[b]"] {
            for n in 1..=2 {
                let name = format!("{parent}/draft");
                fold.apply_line(&serde_json::json!({"kind":"task_started","task":name,"attempt":1,"estimate_usd":0}).to_string());
                let draft = fold
                    .tasks
                    .iter()
                    .find(|task| task.name == "outer/draft")
                    .unwrap();
                assert!(
                    draft
                        .executions
                        .iter()
                        .any(|execution| execution.key == format!("{name}[round-{n}]"))
                );
                fold.apply_line(&serde_json::json!({"kind":"task_result","task":format!("{name}[round-{n}]"),"status":"pass","attempts":1,"cost_usd":0}).to_string());
            }
        }
    }

    #[test]
    fn keyed_scopes_keep_the_selected_execution_state_output_and_log_path() {
        let fold = fold(include_str!(
            "../../crucible/tests/fixtures/blocks-session.jsonl"
        ));
        for (scope, template) in [("trials[medium]", "trials"), ("search[round-2]", "search")] {
            let scoped = crate::session::scoped_tasks(&fold.tasks, Some(scope));
            let task = scoped.iter().find(|task| task.name == template).unwrap();
            let execution = task.executions.iter().find(|e| e.key == scope).unwrap();
            assert_eq!(task.execution_path.as_deref(), Some(scope));
            assert_eq!(task.result, execution.result);
            assert!(task.result.is_some());
            assert_eq!(task.state(), execution.state());
        }
    }
}
