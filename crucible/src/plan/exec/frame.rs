//! One execution of a list of tasks, and the human-decided routes parked in it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::plan::exec::types::Results;
use serde_json::Value;

use crate::plan::exec::types::{
    Clock, Completion, ExecCfg, Prior, Settles, TaskResult, declared_completion, fails,
    measured_failure,
};
use crate::plan::ir::block::Section;
use crate::plan::ir::limits::{PREV_INPUT, ROUND_INPUT};
use crate::plan::ir::scope::ListId;
use crate::plan::ir::{ITEM_INPUT, Isolation, ItemKey, Stage, Task, TaskName, ValidPlan, aligned};
use crate::plan::machine::{BlockMachine, BlockedReason, TaskEvent, TaskMachine};
use crate::plan::task_runner::{Staged, TaskRunner};
use crucible_contract::TransportCause;
use crucible_contract::decision::{CompiledQuestion, Question, QuestionId};
use crucible_contract::decision_request::{OpenRequest, RunEvidence};
use crucible_contract::session::TaskStatus;

/// Where a frame sits in its run's arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FrameId(pub(crate) usize);

pub(crate) const ROOT: FrameId = FrameId(0);

pub(crate) type Unit<'p> = (FrameId, &'p Task);

/// One execution of a list of tasks: the root list for the whole run, or a block's body or handler.
pub(crate) struct Frame<'p> {
    pub(crate) parent: Option<FrameId>,
    pub(crate) prefix: String,
    pub(crate) list: ListId,
    pub(crate) kind: FrameKind<'p>,
    pub(crate) results: Results,
    pub(crate) machines: BTreeMap<TaskName, TaskMachine>,
    // Human-decided routes waiting on their requests, by route: request id and when it was last
    // polled. A parked route is neither dispatchable nor settled, so its dependents wait while
    // everything independent of it keeps dispatching.
    pub(crate) parked: BTreeMap<TaskName, Parked>,
    pub(crate) failed: Option<TaskName>,
    pub(crate) concluded: Option<Completion>,
    pub(crate) item: Option<ItemKey>,
    pub(crate) round: Option<u32>,
    pub(crate) prev: Option<Value>,
    pub(crate) prev_files: Option<Staged>,
    pub(crate) open: BTreeMap<TaskName, Vec<FrameId>>,
    pub(crate) phases: BTreeMap<TaskName, BlockMachine>,
    pub(crate) isolation: Option<Isolation>,
    /// The block execution whose worktree this frame's tasks run in, by its path.
    pub(crate) worktree: Option<String>,
    pub(crate) stopped: BTreeSet<TaskName>,
}

/// What a frame runs.
pub(crate) enum FrameKind<'p> {
    Root,
    Body(Body<'p>),
    Handler(Box<Handler<'p>>),
}

/// A frame of a block's body: the block, and for a loop when its first round began.
pub(crate) struct Body<'p> {
    pub(crate) block: &'p Task,
    pub(crate) first: Option<jiff::Timestamp>,
}

/// A frame of a block's catch or ensure, and the execution it handles.
pub(crate) struct Handler<'p> {
    pub(crate) section: Section,
    pub(crate) settling: Settling<'p>,
}

/// A block execution whose body has settled and whose row waits on its handlers.
#[derive(Clone)]
pub(crate) struct Settling<'p> {
    pub(crate) block: &'p Task,
    pub(crate) row: Task,
    pub(crate) settles: Settles,
    pub(crate) result: TaskResult,
    pub(crate) body: FrameId,
    pub(crate) catch: Option<FrameId>,
}

impl<'p> Frame<'p> {
    pub(crate) fn root() -> Self {
        Frame {
            parent: None,
            prefix: String::new(),
            list: ListId::Root,
            kind: FrameKind::Root,
            results: Results::default(),
            machines: BTreeMap::new(),
            parked: BTreeMap::new(),
            failed: None,
            concluded: None,
            item: None,
            round: None,
            prev: None,
            prev_files: None,
            open: BTreeMap::new(),
            phases: BTreeMap::new(),
            isolation: None,
            worktree: None,
            stopped: BTreeSet::new(),
        }
    }

    pub(crate) fn path(&self, name: &TaskName) -> TaskName {
        TaskName(format!("{}{name}", self.prefix))
    }

    pub(crate) fn named<'t>(&self, t: &'t Task) -> Cow<'t, Task> {
        if self.prefix.is_empty() {
            return Cow::Borrowed(t);
        }
        Cow::Owned(Task {
            name: self.path(&t.name),
            isolation: t.isolation.or(self.isolation),
            block_worktree: self.worktree.clone(),
            ..t.clone()
        })
    }

    pub(crate) fn isolated(&self, t: &Task) -> bool {
        t.isolation.or(self.isolation).is_some()
    }

    pub(crate) fn template(&self, name: &TaskName) -> String {
        match &self.list {
            ListId::Root => name.0.clone(),
            ListId::Block { path, .. } => format!("{path}/{name}"),
        }
    }

    pub(crate) fn body(&self) -> Option<&Body<'p>> {
        match &self.kind {
            FrameKind::Body(body) => Some(body),
            FrameKind::Root | FrameKind::Handler(_) => None,
        }
    }

    pub(crate) fn handler(&self) -> Option<&Handler<'p>> {
        match &self.kind {
            FrameKind::Handler(handler) => Some(handler),
            FrameKind::Root | FrameKind::Body(_) => None,
        }
    }

    pub(crate) fn block(&self) -> Option<&'p Task> {
        match &self.kind {
            FrameKind::Body(body) => Some(body.block),
            FrameKind::Handler(handler) => Some(handler.settling.block),
            FrameKind::Root => None,
        }
    }

    pub(crate) fn section(&self) -> Option<Section> {
        match &self.list {
            ListId::Root => None,
            ListId::Block { section, .. } => Some(*section),
        }
    }

    pub(crate) fn ensures(&self) -> bool {
        self.section() == Some(Section::Ensure)
    }

    pub(crate) fn add_inputs(&self, inputs: &mut BTreeMap<TaskName, Value>) {
        if let Some(item) = &self.item {
            inputs.insert(
                TaskName::reserved(ITEM_INPUT),
                Value::String(item.to_string()),
            );
        }
        if let Some(round) = self.round {
            inputs.insert(TaskName::reserved(ROUND_INPUT), Value::from(round));
        }
        if let Some(prev) = &self.prev {
            inputs.insert(TaskName::reserved(PREV_INPUT), prev.clone());
        }
    }

    pub(crate) fn task<'a>(&self, plan: &'a ValidPlan, name: &TaskName) -> Option<&'a Task> {
        plan.list(&self.list)?.iter().find(|t| &t.name == name)
    }
}

/// The lists a frame reads names from, innermost first.
pub(crate) struct Visible<'p> {
    plan: &'p ValidPlan,
    levels: Vec<Level<'p>>,
}

/// One list a frame reads names from.
pub(crate) struct Level<'p> {
    pub(crate) list: ListId,
    pub(crate) block: Option<&'p Task>,
    pub(crate) prefix: String,
    pub(crate) item: Option<ItemKey>,
}

impl<'p> Visible<'p> {
    pub(crate) fn plan(&self) -> &'p ValidPlan {
        self.plan
    }

    pub(crate) fn new(plan: &'p ValidPlan, levels: Vec<Level<'p>>) -> Self {
        Visible { plan, levels }
    }

    fn found(&self, name: &TaskName) -> Option<(&'p Task, &Level<'p>)> {
        for level in &self.levels {
            if let Some(t) = self
                .plan
                .list(&level.list)
                .and_then(|list| list.iter().find(|t| &t.name == name))
            {
                return Some((t, level));
            }
            if !level.block?.depends_on.contains(name) {
                return None;
            }
        }
        None
    }

    pub(crate) fn get(&self, name: &TaskName) -> Option<&'p Task> {
        self.found(name).map(|(t, _)| t)
    }

    pub(crate) fn narrowed(&self, name: &TaskName) -> Option<&ItemKey> {
        let mut through: Vec<&Level<'p>> = Vec::new();
        for level in &self.levels {
            if let Some(t) = self
                .plan
                .list(&level.list)
                .and_then(|list| list.iter().find(|t| &t.name == name))
            {
                return through
                    .iter()
                    .find(|passed| passed.block.is_some_and(|block| aligned(block, t)))
                    .and_then(|passed| passed.item.as_ref());
            }
            if !level.block?.depends_on.contains(name) {
                return None;
            }
            through.push(level);
        }
        None
    }

    pub(crate) fn read_as(&self, d: &TaskName) -> TaskName {
        match self.narrowed(d) {
            Some(key) => TaskName::instance(d, key),
            None => d.clone(),
        }
    }

    pub(crate) fn path(&self, name: &TaskName) -> TaskName {
        match self.found(name) {
            Some((_, level)) => TaskName(format!("{}{name}", level.prefix)),
            None => name.clone(),
        }
    }

    pub(crate) fn peers(&self) -> Vec<&'p Task> {
        self.levels
            .first()
            .map(|level| self.plan.topo_of(&level.list).collect())
            .unwrap_or_default()
    }

    pub(crate) fn ancestors(&self, t: &Task) -> Vec<(&'p Task, &str)> {
        let mut wanted: BTreeSet<&TaskName> = t.depends_on.iter().collect();
        let mut found: Vec<Vec<(&'p Task, &str)>> = Vec::new();
        for level in &self.levels {
            let mut here = Vec::new();
            let tasks: Vec<&'p Task> = self.plan.topo_of(&level.list).collect();
            for candidate in tasks.into_iter().rev() {
                if wanted.contains(&candidate.name) {
                    wanted.extend(candidate.depends_on.iter());
                    here.push((candidate, level.prefix.as_str()));
                }
            }
            here.reverse();
            found.push(here);
            let Some(block) = level.block else { break };
            wanted = block.depends_on.iter().collect();
        }
        found.into_iter().rev().flatten().collect()
    }
}

/// A human-decided route waiting on its request.
pub(crate) struct Parked {
    id: String,
    polled: Instant,
    /// The questions as the request asked them, each dynamic choice over its resolved options.
    questions: BTreeMap<QuestionId, Question>,
    choices: BTreeMap<QuestionId, Vec<String>>,
    resolved: crate::plan::options::Resolved,
}

pub(crate) enum Opened {
    Parked(Parked),
    Settled(TaskResult),
}

pub(crate) fn fails_frame(frame: FrameId, status: TaskStatus) -> bool {
    if frame == ROOT {
        return !matches!(status, TaskStatus::Pass | TaskStatus::NotTaken);
    }
    fails(status)
}

fn stopped_by(r: &TaskResult) -> bool {
    matches!(
        r.blocked,
        Some(
            BlockedReason::RequiredTaskFailed(_)
                | BlockedReason::BudgetCeiling
                | BlockedReason::WallClockCeiling
                | BlockedReason::DispatchCeiling
        )
    )
}

pub(crate) fn failed_of_itself<'t>(
    tasks: impl Iterator<Item = &'t Task>,
    results: &Results,
    stopped: &dyn Fn(&Task, &TaskName) -> bool,
) -> bool {
    tasks
        .filter(|t| t.required && t.stage == Stage::Iteration)
        .any(|t| {
            let Some(r) = results.get(&t.name) else {
                return false;
            };
            if !fails(r.status) || stopped_by(r) {
                return false;
            }
            if t.over.is_none() {
                return !stopped(t, &t.name);
            }
            let mut failing = results
                .iter()
                .filter(|(name, r)| name.is_instance_of(&t.name) && fails(r.status))
                .peekable();
            failing.peek().is_none() || failing.any(|(name, r)| !stopped_by(r) && !stopped(t, name))
        })
}

pub(crate) fn body_failed(
    block: &crate::plan::ir::block::Block,
    results: &Results,
    stopped: &dyn Fn(&Task, &TaskName) -> bool,
) -> bool {
    failed_of_itself(block.task.iter(), results, stopped)
        || block.exports.values().any(|reference| {
            let Some(source) = block.task.iter().find(|task| task.name == reference.task) else {
                return true;
            };
            let Some(result) = results.get(&reference.task) else {
                return false;
            };
            let available = result.status == TaskStatus::Pass
                && result
                    .output
                    .as_ref()
                    .and_then(|value| value.get(&reference.field.0))
                    .is_some();
            !available && !export_stopped(source, &block.task, results, stopped)
        })
}

fn export_stopped(
    task: &Task,
    tasks: &[Task],
    results: &Results,
    stopped: &dyn Fn(&Task, &TaskName) -> bool,
) -> bool {
    let Some(result) = results.get(&task.name) else {
        return true;
    };
    if stopped_by(result) || stopped(task, &task.name) {
        return true;
    }
    if result.blocked != Some(BlockedReason::DependencyDidNotPass) {
        return false;
    }
    let mut dependencies = task
        .depends_on
        .iter()
        .filter(|name| {
            results.get(name).is_none_or(|r| {
                if task.join == crate::plan::ir::Join::All {
                    !crate::plan::exec::types::satisfies_all(task, name, r.status)
                } else {
                    r.status != TaskStatus::Pass
                }
            })
        })
        .peekable();
    dependencies.peek().is_some()
        && dependencies.all(|name| {
            tasks
                .iter()
                .find(|dependency| dependency.name == *name)
                .map_or_else(
                    || results.get(name).is_some_and(stopped_by),
                    |dependency| export_stopped(dependency, tasks, results, stopped),
                )
        })
}

fn stopped_only(prior: &Prior, prefix: &str, t: &Task, row: &TaskName) -> bool {
    let Some(block) = t.block() else {
        return false;
    };
    let path = TaskName(format!("{prefix}{row}"));
    let frame = match block.looping {
        Some(_) => match (1..)
            .take_while(|n| prior.results.contains_key(&TaskName::round(&path, *n)))
            .last()
        {
            Some(last) => TaskName::round(&path, last),
            None => return false,
        },
        None => path,
    };
    let body = format!("{frame}/");
    let results: Results = prior
        .rows_in(&body)
        .map(|(name, r)| (name, r.clone()))
        .collect();
    !body_failed(block, &results, &|inner, row| {
        stopped_only(prior, &body, inner, row)
    })
}

pub(crate) fn settled_before(
    frame: &mut Frame<'_>,
    id: FrameId,
    plan: &ValidPlan,
    prior: &Prior,
    early: bool,
) {
    let tasks = plan.list(&frame.list).unwrap_or_default();
    for (local, r) in prior.rows_in(&frame.prefix) {
        let Some(task) = tasks.iter().find(|t| t.name == local.node()) else {
            continue;
        };
        let own = task.name == local;
        if task.stage == Stage::Iteration {
            if own
                && frame.failed.is_none()
                && !frame.ensures()
                && task.required
                && fails_frame(id, r.status)
            {
                frame.failed = Some(frame.path(&local));
            }
            if (own || task.over.is_some())
                && fails_frame(id, r.status)
                && stopped_only(prior, &frame.prefix, task, &local)
            {
                frame.stopped.insert(local.clone());
            }
            if early
                && frame.concluded.is_none()
                && (own || task.over.is_some())
                && let Some(reason) = declared_completion(task, r)
            {
                frame.concluded = Some(Completion {
                    task: frame.path(&local),
                    reason,
                });
            }
        }
        frame.results.insert(local, r.clone());
    }
}

/// The state machine event a settled human-decided route reports.
pub(crate) fn settled_event(r: &TaskResult) -> TaskEvent {
    match r.status {
        TaskStatus::Pass => TaskEvent::Passed,
        TaskStatus::Transport => TaskEvent::TransportExhausted,
        TaskStatus::Blocked => r
            .blocked
            .as_ref()
            .map_or(TaskEvent::Failed, BlockedReason::event),
        _ => TaskEvent::Failed,
    }
}

/// Fold a runner's post-settle refusal into a task result. A passing task whose checkpoint could
/// not be recorded becomes a failure carrying the reason, and its state machine event follows.
pub(crate) fn settle_result(
    runner: &mut dyn TaskRunner,
    task: &Task,
    result: &mut TaskResult,
    event: &mut TaskEvent,
) {
    let passed = result.status == TaskStatus::Pass;
    if let Err(reason) = runner.settled(task, passed) {
        if passed {
            result.status = TaskStatus::Fail;
            *event = TaskEvent::Failed;
        }
        result.note = Some(match result.note.take() {
            Some(note) if !note.is_empty() => format!("{note}; {reason}"),
            _ => reason,
        });
    }
}

/// Open a human-decided route's request. A request already answered (a resumed run whose answer
/// landed while it was down) settles at once; an open one parks the route.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_decision(
    visible: &Visible<'_>,
    t: &Task,
    questions: &BTreeMap<QuestionId, CompiledQuestion>,
    review: Option<&str>,
    results: &Results,
    inputs: &BTreeMap<TaskName, Value>,
    run: RunEvidence,
    clock: &Clock,
    cfg: ExecCfg<'_>,
) -> Opened {
    let Some(desk) = cfg.decisions else {
        return Opened::Settled(measured_failure(
            "no orchestrator takes answers for this run".to_owned(),
        ));
    };
    let (questions, resolved) = match crate::plan::options::asked_questions(t, questions, inputs) {
        Ok(asked) => asked,
        Err(note) => return Opened::Settled(measured_failure(note)),
    };
    let dependencies = t
        .depends_on
        .iter()
        .filter_map(|dep| {
            let r = results.get(dep)?;
            Some((
                dep.clone(),
                crate::plan::decide::Dependency {
                    status: r.status.as_str(),
                    passed: r.status == TaskStatus::Pass,
                    output: r.output.as_ref(),
                },
            ))
        })
        .collect();
    let captured = |task: &Task, declared: &str| {
        cfg.files
            .and_then(|files| files.read(&visible.path(&task.name), declared))
    };
    let producer = |name: &TaskName| visible.get(name);
    let peers = visible.peers();
    let evidence = match crate::plan::decide::build_evidence(crate::plan::decide::EvidenceInputs {
        producer: &producer,
        peers: &peers,
        route: t,
        questions: &questions,
        dependencies: &dependencies,
        captured: &captured,
        run,
        review,
        max_bytes: crate::plan::decide::evidence_limit(),
    }) {
        Ok(evidence) => evidence,
        Err(note) => return Opened::Settled(measured_failure(note)),
    };
    let evidence_digest = match evidence.digest() {
        Ok(digest) => digest,
        Err(e) => return Opened::Settled(measured_failure(e.to_string())),
    };
    let remaining = cfg
        .wall_clock
        .map(|ceiling| ceiling.saturating_sub(clock.elapsed()));
    let timeout = match (t.timeout.map(|t| t.get()), remaining) {
        (Some(declared), Some(left)) => declared.min(left),
        (Some(declared), None) => declared,
        (None, Some(left)) => left,
        (None, None) => DECISION_TIMEOUT_UNBOUNDED,
    };
    let choices = evidence.choices.clone();
    let request = OpenRequest {
        task: visible.path(&t.name).0,
        questions: questions.clone(),
        evidence,
        evidence_digest,
        timeout_secs: timeout.as_secs().max(1),
    };
    let mut last = String::new();
    for attempt in 0..=cfg.transport_retries {
        if attempt > 0 {
            std::thread::sleep(desk.interval());
        }
        match desk.open(&request) {
            Ok(state) => {
                return match crate::plan::decide::settle(&questions, &choices, &resolved, &state) {
                    Some(settled) => Opened::Settled(decided(settled)),
                    None => Opened::Parked(Parked {
                        id: state.id,
                        polled: Instant::now(),
                        questions,
                        choices,
                        resolved,
                    }),
                };
            }
            Err(e) => last = e,
        }
    }
    Opened::Settled(TaskResult {
        attempts: cfg.transport_retries + 1,
        transport: Some(TransportCause::Orchestrator),
        ..TaskResult::undispatched(
            TaskStatus::Transport,
            format!("opening the decision request: {last}"),
        )
    })
}

/// Poll a parked route at most once per interval. An unreachable orchestrator neither answers
/// nor expires the request: the route stays parked and the next poll tries again.
pub(crate) fn poll_decision(
    t: &Task,
    parked: &mut BTreeMap<TaskName, Parked>,
    cfg: ExecCfg<'_>,
    interval: Duration,
) -> Option<TaskResult> {
    let p = parked.get_mut(&t.name)?;
    if p.polled.elapsed() < interval {
        return None;
    }
    p.polled = Instant::now();
    let state = cfg.decisions?.poll(&p.id).ok()?;
    crate::plan::decide::settle(&p.questions, &p.choices, &p.resolved, &state).map(decided)
}

/// A human-decided route's result for how its request settled.
fn decided(settled: crate::plan::decide::Settled) -> TaskResult {
    match settled {
        crate::plan::decide::Settled::Pass(output) => TaskResult::passed(output),
        crate::plan::decide::Settled::Fail(note) => measured_failure(note),
    }
}

/// A human-decided route's timeout in a run with no wall-clock ceiling and none declared.
const DECISION_TIMEOUT_UNBOUNDED: Duration = Duration::from_secs(7 * 24 * 3600);

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use crate::plan::exec::frame::Frame;
    use crate::plan::ir::block::Section;
    use crate::plan::ir::limits::{PREV_INPUT, ROUND_INPUT};
    use crate::plan::ir::scope::ListId;
    use crate::plan::ir::scope::tests::{block, command, plan};
    use crate::plan::ir::{ITEM_INPUT, ItemKey, TaskName};

    #[test]
    fn the_root_frame_adds_no_inputs() {
        let mut inputs = BTreeMap::from([(TaskName::from("a"), json!(1))]);
        Frame::root().add_inputs(&mut inputs);
        assert_eq!(inputs, BTreeMap::from([(TaskName::from("a"), json!(1))]));
    }

    #[test]
    fn a_frame_hands_its_item_round_and_prev_to_each_task_in_it() {
        let frame = Frame {
            item: Some(ItemKey::new("cfg-a").unwrap()),
            round: Some(3),
            prev: Some(json!({"go": true})),
            ..Frame::root()
        };
        let mut inputs = BTreeMap::from([(TaskName::reserved(ITEM_INPUT), json!("stale"))]);
        frame.add_inputs(&mut inputs);
        assert_eq!(
            inputs,
            BTreeMap::from([
                (TaskName::reserved(ITEM_INPUT), json!("cfg-a")),
                (TaskName::reserved(ROUND_INPUT), json!(3)),
                (TaskName::reserved(PREV_INPUT), json!({"go": true})),
            ])
        );
    }

    #[test]
    fn a_frame_finds_only_the_tasks_of_its_own_list() {
        let valid = plan(json!([
            command("seed", &[]),
            block("search", &["seed"], json!([command("a", &[])])),
        ]))
        .validate()
        .unwrap();
        let root = Frame::root();
        let body = Frame {
            list: ListId::Block {
                path: "search".into(),
                section: Section::Task,
            },
            ..Frame::root()
        };
        let named = |frame: &Frame<'_>, name: &str| {
            frame
                .task(&valid, &TaskName::from(name))
                .map(|t| t.name.0.clone())
        };
        assert_eq!(named(&root, "search").as_deref(), Some("search"));
        assert_eq!(named(&root, "a"), None);
        assert_eq!(named(&body, "a").as_deref(), Some("a"));
        assert_eq!(named(&body, "seed"), None);
    }

    #[test]
    fn absent_exports_and_ceiling_blocked_advisory_chains_are_not_body_failures() {
        use crate::plan::exec::frame::body_failed;
        use crate::plan::exec::types::{Results, TaskResult};
        use crate::plan::machine::BlockedReason;
        use crucible_contract::session::TaskStatus;

        let mut source = command("source", &[]);
        source["required"] = json!(false);
        let mut measure = command("measure", &["source", "optional"]);
        measure["required"] = json!(false);
        measure["optional"] = json!(["optional"]);
        let block = serde_json::from_value(json!({
            "task": [source, measure],
            "exports": {"score": {"task":"measure", "field":"score"}}
        }))
        .unwrap();
        let mut results = Results::default();
        assert!(!body_failed(&block, &results, &|_, _| false));
        results.insert(
            TaskName::from("optional"),
            TaskResult::undispatched(TaskStatus::NotTaken, "optional branch"),
        );
        let mut source = TaskResult::undispatched(TaskStatus::Fail, "budget exhausted");
        source.blocked = Some(BlockedReason::BudgetCeiling);
        results.insert(TaskName::from("source"), source);
        let mut measure = TaskResult::undispatched(TaskStatus::Fail, "dependency blocked");
        measure.blocked = Some(BlockedReason::DependencyDidNotPass);
        results.insert(TaskName::from("measure"), measure);
        assert!(!body_failed(&block, &results, &|_, _| false));
        results.insert(
            TaskName::from("source"),
            TaskResult::undispatched(TaskStatus::Fail, "command failed"),
        );
        assert!(body_failed(&block, &results, &|_, _| false));
    }
}
