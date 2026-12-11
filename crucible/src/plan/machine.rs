//! The plan executor's control flow as data: what one task can go through, what the plan as a
//! whole can go through, and why a task ends up blocked. The executor walks both tables at
//! every decision, so an edge missing here is a path the executor cannot take, and the
//! reference page is rendered from the same tables.

use crate::diagram::{self, Cluster, Cursor, Digraph, Edge, IllegalTransition, Node, NodeKind};
use crate::plan::ir::TaskName;
use crucible_contract::{BlockedReasonKind, TaskBlocked};

/// Where one task is. The six settled states are exactly the task statuses the session log
/// reports (`TaskState::status` in `plan::exec` maps them).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TaskState {
    /// Admitted but not yet dispatched: its dependencies are still settling, or the executor
    /// has not reached it.
    Pending,
    /// An attempt is in flight (a transport retry stays here).
    Running,
    /// A fan-out node whose instances are running; it settles when they fold.
    Fanout,
    /// A task in a revise loop whose rounds are running; it settles on its last round.
    Revising,
    Pass,
    Fail,
    Skipped,
    /// Its `when` was not satisfied, or it joins `all` on a task that settled this way.
    NotTaken,
    Transport,
    Blocked,
    Truncated,
}

impl TaskState {
    pub fn settled(self) -> bool {
        !matches!(
            self,
            TaskState::Pending | TaskState::Running | TaskState::Fanout | TaskState::Revising
        )
    }
}

/// What moves one task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskEvent {
    Dispatched,
    /// A fan-out node's instances were named and dispatched.
    FannedOut,
    Passed,
    Failed,
    /// The task itself declared a skip in its result.
    SkippedByTask,
    /// A transport-class attempt failed and another attempt is allowed.
    TransportRetried,
    TransportExhausted,
    /// The budget ran out with retries still allowed.
    TransportCutByBudget,
    /// The substrate cannot run it (`needs` unmet).
    Unrunnable,
    /// The route it is conditional on resolved to a label its `when` does not list.
    ConditionUnmet,
    /// An `all`-join dependency settled not taken.
    BranchNotTaken,
    DependencyDidNotPass,
    RequiredTaskFailed,
    BudgetCeiling,
    WallClockCeiling,
    DispatchCeiling,
    /// The runner refused to stage its inputs.
    StagingRefused,
    /// A required task is unrunnable, so nothing in the plan runs.
    PlanTruncated,
    /// The fan-out node's `over` input was not a list of items.
    FanoutItemsInvalid,
    FanoutPastCeiling,
    InstancesPassed,
    InstancesFailed,
    /// Every instance of the fan-out settled not taken.
    InstancesNotTaken,
    /// A reviewer and the task it revises entered their rounds.
    RoundsStarted,
    RoundsPassed,
    RoundsFailed,
    RoundsSkipped,
    RoundsTransport,
    RoundsBlocked,
    RoundsNotTaken,
}

pub const TASK_TRANSITIONS: &[(TaskState, TaskEvent, TaskState)] = {
    use TaskEvent as E;
    use TaskState as S;
    &[
        (S::Pending, E::Dispatched, S::Running),
        (S::Pending, E::FannedOut, S::Fanout),
        (S::Pending, E::Unrunnable, S::Skipped),
        (S::Pending, E::ConditionUnmet, S::NotTaken),
        (S::Pending, E::BranchNotTaken, S::NotTaken),
        (S::Pending, E::DependencyDidNotPass, S::Blocked),
        (S::Pending, E::RequiredTaskFailed, S::Blocked),
        (S::Pending, E::BudgetCeiling, S::Blocked),
        (S::Pending, E::WallClockCeiling, S::Blocked),
        (S::Pending, E::DispatchCeiling, S::Blocked),
        (S::Pending, E::StagingRefused, S::Blocked),
        (S::Pending, E::PlanTruncated, S::Truncated),
        (S::Pending, E::FanoutItemsInvalid, S::Fail),
        (S::Pending, E::FanoutPastCeiling, S::Fail),
        (S::Running, E::Passed, S::Pass),
        (S::Running, E::Failed, S::Fail),
        (S::Running, E::SkippedByTask, S::Skipped),
        (S::Running, E::TransportRetried, S::Running),
        (S::Running, E::TransportExhausted, S::Transport),
        (S::Running, E::TransportCutByBudget, S::Transport),
        (S::Fanout, E::InstancesPassed, S::Pass),
        (S::Fanout, E::InstancesFailed, S::Fail),
        (S::Fanout, E::InstancesNotTaken, S::NotTaken),
        (S::Pending, E::RoundsStarted, S::Revising),
        (S::Revising, E::RoundsPassed, S::Pass),
        (S::Revising, E::RoundsFailed, S::Fail),
        (S::Revising, E::RoundsSkipped, S::Skipped),
        (S::Revising, E::RoundsTransport, S::Transport),
        (S::Revising, E::RoundsBlocked, S::Blocked),
        (S::Revising, E::RoundsNotTaken, S::NotTaken),
    ]
};

/// Why a task was never dispatched. The `Display` form is the task's result note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockedReason {
    RequiredTaskFailed(TaskName),
    BudgetCeiling,
    WallClockCeiling,
    DispatchCeiling,
    DependencyDidNotPass,
    StagingRefused(String),
}

impl BlockedReason {
    pub fn event(&self) -> TaskEvent {
        match self {
            BlockedReason::RequiredTaskFailed(_) => TaskEvent::RequiredTaskFailed,
            BlockedReason::BudgetCeiling => TaskEvent::BudgetCeiling,
            BlockedReason::WallClockCeiling => TaskEvent::WallClockCeiling,
            BlockedReason::DispatchCeiling => TaskEvent::DispatchCeiling,
            BlockedReason::DependencyDidNotPass => TaskEvent::DependencyDidNotPass,
            BlockedReason::StagingRefused(_) => TaskEvent::StagingRefused,
        }
    }
}

impl BlockedReason {
    /// The reason a `task_result` row carries. A refused staging keeps its why only in the row's
    /// note, so the note comes along. `None` for a reason this build does not know.
    pub fn from_wire(wire: TaskBlocked, note: &str) -> Option<Self> {
        Some(match wire.reason {
            BlockedReasonKind::RequiredTaskFailed => {
                BlockedReason::RequiredTaskFailed(TaskName(wire.task.unwrap_or_default()))
            }
            BlockedReasonKind::BudgetCeiling => BlockedReason::BudgetCeiling,
            BlockedReasonKind::WallClockCeiling => BlockedReason::WallClockCeiling,
            BlockedReasonKind::DispatchCeiling => BlockedReason::DispatchCeiling,
            BlockedReasonKind::DependencyDidNotPass => BlockedReason::DependencyDidNotPass,
            BlockedReasonKind::StagingRefused => BlockedReason::StagingRefused(note.to_string()),
            BlockedReasonKind::Unknown => return None,
        })
    }

    pub fn wire(&self) -> TaskBlocked {
        let (reason, task) = match self {
            BlockedReason::RequiredTaskFailed(task) => {
                (BlockedReasonKind::RequiredTaskFailed, Some(task.0.clone()))
            }
            BlockedReason::BudgetCeiling => (BlockedReasonKind::BudgetCeiling, None),
            BlockedReason::WallClockCeiling => (BlockedReasonKind::WallClockCeiling, None),
            BlockedReason::DispatchCeiling => (BlockedReasonKind::DispatchCeiling, None),
            BlockedReason::DependencyDidNotPass => (BlockedReasonKind::DependencyDidNotPass, None),
            BlockedReason::StagingRefused(_) => (BlockedReasonKind::StagingRefused, None),
        };
        TaskBlocked { reason, task }
    }
}

impl serde::Serialize for BlockedReason {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.wire().serialize(serializer)
    }
}

impl std::fmt::Display for BlockedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockedReason::RequiredTaskFailed(task) => write!(f, "required task {task} failed"),
            BlockedReason::BudgetCeiling => f.write_str("budget ceiling reached"),
            BlockedReason::WallClockCeiling => f.write_str("wall-clock ceiling reached"),
            BlockedReason::DispatchCeiling => f.write_str("dispatch ceiling reached"),
            BlockedReason::DependencyDidNotPass => f.write_str("dependency did not pass"),
            BlockedReason::StagingRefused(why) => f.write_str(why),
        }
    }
}

/// One task's cursor.
pub struct TaskMachine(Cursor<TaskState, TaskEvent>);

impl TaskMachine {
    pub fn new() -> Self {
        Self(Cursor::new("task", TASK_TRANSITIONS, TaskState::Pending))
    }

    pub fn state(&self) -> TaskState {
        self.0.state()
    }

    pub fn advance(&mut self, event: TaskEvent) -> Result<TaskState, IllegalTransition> {
        self.0.advance(event)
    }
}

impl Default for TaskMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the plan as a whole is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PlanState {
    Admitted,
    /// Ready tasks are being dispatched in topological order.
    Dispatching,
    /// The plan has halted; what remains settles as blocked, except epilogue tasks after a
    /// required task failed, which still run so the failure is reported, and tasks that cannot
    /// spend after the cost ceiling.
    Draining,
    /// A main-graph task declared early completion; epilogue tasks still run.
    Concluding,
    Completed,
    /// Ended on a task's early completion.
    Concluded,
    /// Halted, on the exit fixed by the event that halted it.
    Halted,
    /// A required task could not run on this substrate; nothing was dispatched.
    Truncated,
}

/// What moves the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlanEvent {
    Started,
    RequiredTaskUnrunnable,
    RequiredTaskFailed,
    BudgetCeiling,
    WallClockCeiling,
    DispatchCeiling,
    /// A main-graph task returned `"complete": true`.
    EarlyCompletion,
    /// Every task has a result, or dispatch stopped on early completion.
    Settled,
}

impl PlanEvent {
    /// The `shutdown` token the exit this event fixes reports.
    pub fn exit_token(self) -> Option<&'static str> {
        Some(match self {
            PlanEvent::RequiredTaskUnrunnable | PlanEvent::RequiredTaskFailed => "error",
            PlanEvent::BudgetCeiling | PlanEvent::WallClockCeiling | PlanEvent::DispatchCeiling => {
                "budget"
            }
            PlanEvent::EarlyCompletion => "complete",
            PlanEvent::Started | PlanEvent::Settled => return None,
        })
    }
}

pub const PLAN_TRANSITIONS: &[(PlanState, PlanEvent, PlanState)] = {
    use PlanEvent as E;
    use PlanState as S;
    &[
        (S::Admitted, E::RequiredTaskUnrunnable, S::Truncated),
        (S::Admitted, E::Started, S::Dispatching),
        (S::Dispatching, E::RequiredTaskFailed, S::Draining),
        (S::Dispatching, E::BudgetCeiling, S::Draining),
        (S::Dispatching, E::WallClockCeiling, S::Draining),
        (S::Dispatching, E::DispatchCeiling, S::Draining),
        (S::Dispatching, E::Settled, S::Completed),
        (S::Draining, E::Settled, S::Halted),
        (S::Dispatching, E::EarlyCompletion, S::Concluding),
        (S::Draining, E::EarlyCompletion, S::Concluding),
        (S::Concluding, E::BudgetCeiling, S::Concluding),
        (S::Concluding, E::WallClockCeiling, S::Concluding),
        (S::Concluding, E::DispatchCeiling, S::Concluding),
        (S::Concluding, E::Settled, S::Concluded),
    ]
};

/// The plan's cursor.
pub struct PlanMachine(Cursor<PlanState, PlanEvent>);

impl PlanMachine {
    pub fn new() -> Self {
        Self(Cursor::new("plan", PLAN_TRANSITIONS, PlanState::Admitted))
    }

    pub fn state(&self) -> PlanState {
        self.0.state()
    }

    pub fn advance(&mut self, event: PlanEvent) -> Result<PlanState, IllegalTransition> {
        self.0.advance(event)
    }
}

impl Default for PlanMachine {
    fn default() -> Self {
        Self::new()
    }
}

fn task_kind(s: TaskState) -> NodeKind {
    match s {
        TaskState::Fanout | TaskState::Revising => NodeKind::Nested,
        s if s.settled() => NodeKind::Outcome,
        _ => NodeKind::Plain,
    }
}

/// Where one execution of a block is in its body and handlers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BlockState {
    Body,
    Catch,
    Ensure,
    Settled,
}

/// What moves one execution of a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlockEvent {
    CatchBegun,
    EnsureBegun,
    Closed,
}

pub const BLOCK_TRANSITIONS: &[(BlockState, BlockEvent, BlockState)] = {
    use BlockEvent as E;
    use BlockState as S;
    &[
        (S::Body, E::CatchBegun, S::Catch),
        (S::Body, E::EnsureBegun, S::Ensure),
        (S::Body, E::Closed, S::Settled),
        (S::Catch, E::EnsureBegun, S::Ensure),
        (S::Catch, E::Closed, S::Settled),
        (S::Ensure, E::Closed, S::Settled),
    ]
};

/// One block execution's cursor.
pub struct BlockMachine(Cursor<BlockState, BlockEvent>);

impl BlockMachine {
    pub fn new() -> Self {
        Self(Cursor::new("block", BLOCK_TRANSITIONS, BlockState::Body))
    }

    pub fn state(&self) -> BlockState {
        self.0.state()
    }

    pub fn advance(&mut self, event: BlockEvent) -> Result<BlockState, IllegalTransition> {
        self.0.advance(event)
    }
}

impl Default for BlockMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// The task table laid out for drawing.
pub fn task_digraph() -> Digraph {
    let cluster = |label, states: &[TaskState]| Cluster {
        label,
        nodes: states
            .iter()
            .map(|s| Node {
                name: format!("{s:?}"),
                kind: task_kind(*s),
            })
            .collect(),
    };
    Digraph {
        name: "task",
        start: "Pending".into(),
        clusters: vec![
            cluster(
                "open",
                &[
                    TaskState::Pending,
                    TaskState::Running,
                    TaskState::Fanout,
                    TaskState::Revising,
                ],
            ),
            cluster(
                "settled: the task's status",
                &[
                    TaskState::Pass,
                    TaskState::Fail,
                    TaskState::Skipped,
                    TaskState::NotTaken,
                    TaskState::Transport,
                    TaskState::Blocked,
                    TaskState::Truncated,
                ],
            ),
        ],
        edges: TASK_TRANSITIONS
            .iter()
            .map(|(from, ev, to)| Edge {
                from: format!("{from:?}"),
                to: format!("{to:?}"),
                label: diagram::words(&format!("{ev:?}")),
                exit: to.settled() && *to != TaskState::Pass,
            })
            .collect(),
    }
}

/// The plan table laid out for drawing.
pub fn plan_digraph() -> Digraph {
    let node = |s: PlanState, kind| Node {
        name: format!("{s:?}"),
        kind,
    };
    Digraph {
        name: "plan",
        start: "Admitted".into(),
        clusters: vec![
            Cluster {
                label: "execution",
                nodes: vec![
                    node(PlanState::Admitted, NodeKind::Plain),
                    node(PlanState::Dispatching, NodeKind::Nested),
                    node(PlanState::Draining, NodeKind::Plain),
                    node(PlanState::Concluding, NodeKind::Plain),
                ],
            },
            Cluster {
                label: "exit: the shutdown token",
                nodes: vec![
                    node(PlanState::Completed, NodeKind::Outcome),
                    node(PlanState::Halted, NodeKind::Outcome),
                    node(PlanState::Truncated, NodeKind::Outcome),
                    node(PlanState::Concluded, NodeKind::Outcome),
                ],
            },
        ],
        edges: PLAN_TRANSITIONS
            .iter()
            .map(|(from, ev, to)| {
                let event = diagram::words(&format!("{ev:?}"));
                let exit = ev.exit_token().filter(|_| from != to);
                let label = match exit {
                    Some(token) => diagram::exit_label(&event, token),
                    None if *to == PlanState::Completed => diagram::exit_label(&event, "finished"),
                    None => event,
                };
                Edge {
                    from: format!("{from:?}"),
                    to: format!("{to:?}"),
                    label,
                    exit: exit.is_some(),
                }
            })
            .collect(),
    }
}

/// The generated reference page.
pub fn markdown() -> String {
    let mut out = String::from(
        "# Plan execution states\n\n\
         Generated from `crucible/src/plan/machine.rs` by `crucible plan states`; \
         `scripts/state-docs.sh --check` keeps it current. The executor walks both tables at \
         every decision, so an edge missing here is a path it cannot take. The graph itself, \
         what the tasks are and how they depend on each other, is described in \
         [Work graphs](./work-graphs.md); this page is how the executor walks one.\n\n\
         ## One task\n\n\
         A task is pending until its dependencies settle, runs (retrying transport-class \
         failures up to the configured count), and settles on one of the six statuses the \
         session log reports. Everything that reaches a settled state without an attempt is a \
         blocked task, and the edge names why.\n\n\
         ![One task's states](img/plan-task-states.svg)\n\n\
         ## The plan\n\n\
         The plan dispatches ready tasks in topological order until every task has settled or \
         a required task fails or a ceiling is reached. After a halt the remaining tasks settle \
         as blocked; epilogue tasks still run after a required task fails so the failure is \
         reported, and tasks that cannot spend still run after the cost ceiling so the run \
         reports the work it paid for.\n\n\
         ![The plan's states](img/plan-states.svg)\n\n\
         The sources are `docs/img/plan-task-states.dot` and `docs/img/plan-states.dot` \
         (`crucible plan states --format dot`).\n\n\
         ## Why a task is blocked\n\n\
         The note on a blocked task's result is one of these.\n\n\
         | Note | Meaning |\n|---|---|\n",
    );
    for (reason, meaning) in [
        (
            BlockedReason::RequiredTaskFailed(TaskName("<task>".into())),
            "A required task failed and the plan short-circuited before this one ran.",
        ),
        (
            BlockedReason::BudgetCeiling,
            "The plan's spend reached its budget and this task, or this lane of a fan-out, can spend.",
        ),
        (
            BlockedReason::WallClockCeiling,
            "The plan's wall-clock limit passed.",
        ),
        (
            BlockedReason::DispatchCeiling,
            "The run started as many executions and frames as its dispatch ceiling allows.",
        ),
        (
            BlockedReason::DependencyDidNotPass,
            "A dependency settled without passing and the task's join needs it to.",
        ),
        (
            BlockedReason::StagingRefused("<the runner's reason>".into()),
            "The runner could not stage the task's declared inputs.",
        ),
    ] {
        out.push_str(&format!("| `{reason}` | {meaning} |\n"));
    }
    out.push_str("\n## How a plan ends\n\n| State | Token | Meaning |\n|---|---|---|\n");
    for (state, token, meaning) in [
        (
            "Completed",
            "finished",
            "Every task settled; the plan is valid when every required task passed.",
        ),
        (
            "Halted",
            "error or budget",
            "A required task failed (`error`), or a budget, wall-clock, or dispatch ceiling was reached (`budget`); the rest drained as blocked.",
        ),
        (
            "Truncated",
            "error",
            "A required task cannot run on this substrate; nothing was dispatched.",
        ),
    ] {
        out.push_str(&format!("| {state} | `{token}` | {meaning} |\n"));
    }
    out.push_str(
        "\n## One block\n\n\
         Each execution of a block (a plain block, one item of a mapped block, or a loop after \
         its last round) runs its body, then its catch list when the body failed of itself, then \
         its ensure list. The block's row is written when the execution settles; neither \
         handler changes it.\n\n\
         | From | Event | To |\n|---|---|---|\n",
    );
    for (from, event, to) in BLOCK_TRANSITIONS {
        out.push_str(&format!(
            "| {from:?} | {} | {to:?} |\n",
            diagram::words(&format!("{event:?}"))
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::diagram::table_problems;
    use crate::plan::machine::*;

    #[test]
    fn the_block_table_is_well_formed() {
        assert_eq!(
            table_problems(BLOCK_TRANSITIONS, BlockState::Body, |s| s
                == BlockState::Settled),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_block_runs_its_body_then_catch_then_ensure_and_never_goes_back() {
        use BlockEvent as E;
        use BlockState as S;
        for (path, end) in [
            (&[E::Closed][..], S::Settled),
            (&[E::CatchBegun, E::Closed], S::Settled),
            (&[E::EnsureBegun, E::Closed], S::Settled),
            (&[E::CatchBegun, E::EnsureBegun, E::Closed], S::Settled),
        ] {
            let mut m = BlockMachine::new();
            assert_eq!(m.state(), S::Body);
            for event in path {
                m.advance(*event).unwrap();
            }
            assert_eq!(m.state(), end, "{path:?}");
            for event in [E::CatchBegun, E::EnsureBegun, E::Closed] {
                assert!(m.advance(event).is_err(), "{path:?} then {event:?}");
            }
        }
        let mut m = BlockMachine::new();
        m.advance(E::EnsureBegun).unwrap();
        assert!(
            m.advance(E::CatchBegun).is_err(),
            "catch never follows ensure"
        );
        let mut m = BlockMachine::new();
        m.advance(E::CatchBegun).unwrap();
        assert_eq!(
            m.advance(E::CatchBegun).map_err(|e| e.machine),
            Err("block")
        );
    }

    #[test]
    fn every_block_state_is_reached_and_every_event_is_used() {
        for state in [
            BlockState::Body,
            BlockState::Catch,
            BlockState::Ensure,
            BlockState::Settled,
        ] {
            assert!(
                BLOCK_TRANSITIONS
                    .iter()
                    .any(|(from, _, to)| *from == state || *to == state),
                "{state:?}"
            );
        }
        for event in [
            BlockEvent::CatchBegun,
            BlockEvent::EnsureBegun,
            BlockEvent::Closed,
        ] {
            assert!(
                BLOCK_TRANSITIONS.iter().any(|(_, ev, _)| *ev == event),
                "{event:?}"
            );
        }
    }

    #[test]
    fn the_page_lists_every_block_edge() {
        let page = markdown();
        for (from, event, to) in BLOCK_TRANSITIONS {
            let line = format!(
                "| {from:?} | {} | {to:?} |",
                diagram::words(&format!("{event:?}"))
            );
            assert!(page.contains(&line), "{line}");
        }
    }

    #[test]
    fn both_tables_are_well_formed() {
        assert_eq!(
            table_problems(TASK_TRANSITIONS, TaskState::Pending, TaskState::settled),
            Vec::<String>::new()
        );
        assert_eq!(
            table_problems(PLAN_TRANSITIONS, PlanState::Admitted, |s| matches!(
                s,
                PlanState::Completed
                    | PlanState::Halted
                    | PlanState::Truncated
                    | PlanState::Concluded
            )),
            Vec::<String>::new()
        );
    }

    #[test]
    fn every_blocked_reason_names_an_edge_into_blocked_and_keeps_its_note() {
        for reason in [
            BlockedReason::RequiredTaskFailed(TaskName("gate".into())),
            BlockedReason::BudgetCeiling,
            BlockedReason::WallClockCeiling,
            BlockedReason::DispatchCeiling,
            BlockedReason::DependencyDidNotPass,
            BlockedReason::StagingRefused("no room".into()),
        ] {
            let ev = reason.event();
            assert!(TASK_TRANSITIONS.contains(&(TaskState::Pending, ev, TaskState::Blocked)));
            assert_eq!(
                BlockedReason::from_wire(reason.wire(), &reason.to_string()),
                Some(reason.clone()),
                "{reason:?} reads back from its wire form"
            );
        }
        assert_eq!(
            BlockedReason::DispatchCeiling.to_string(),
            "dispatch ceiling reached"
        );
        assert_eq!(
            BlockedReason::from_wire(
                TaskBlocked {
                    reason: BlockedReasonKind::Unknown,
                    task: None,
                },
                "vetoed"
            ),
            None
        );
        assert_eq!(
            BlockedReason::RequiredTaskFailed(TaskName("gate".into())).to_string(),
            "required task gate failed"
        );
        assert_eq!(
            BlockedReason::StagingRefused("no room".into()).to_string(),
            "no room"
        );
        assert_eq!(
            BlockedReason::RequiredTaskFailed(TaskName("gate".into())).wire(),
            TaskBlocked {
                reason: BlockedReasonKind::RequiredTaskFailed,
                task: Some("gate".into()),
            }
        );
        assert_eq!(
            BlockedReason::StagingRefused("no room".into()).wire(),
            TaskBlocked {
                reason: BlockedReasonKind::StagingRefused,
                task: None,
            }
        );
    }

    #[test]
    fn a_transport_retry_stays_running_and_a_settled_task_moves_no_more() {
        let mut m = TaskMachine::new();
        m.advance(TaskEvent::Dispatched).unwrap();
        m.advance(TaskEvent::TransportRetried).unwrap();
        m.advance(TaskEvent::TransportExhausted).unwrap();
        assert_eq!(m.state(), TaskState::Transport);
        assert!(m.advance(TaskEvent::Passed).is_err());
        let mut p = PlanMachine::new();
        p.advance(PlanEvent::Started).unwrap();
        p.advance(PlanEvent::BudgetCeiling).unwrap();
        assert!(p.advance(PlanEvent::WallClockCeiling).is_err());
        assert_eq!(p.advance(PlanEvent::Settled), Ok(PlanState::Halted));
    }

    #[test]
    fn the_dispatch_ceiling_drains_the_plan_and_reports_budget() {
        let mut p = PlanMachine::new();
        p.advance(PlanEvent::Started).unwrap();
        assert_eq!(
            p.advance(PlanEvent::DispatchCeiling),
            Ok(PlanState::Draining)
        );
        assert_eq!(PlanEvent::DispatchCeiling.exit_token(), Some("budget"));
        let mut p = PlanMachine::new();
        p.advance(PlanEvent::Started).unwrap();
        p.advance(PlanEvent::EarlyCompletion).unwrap();
        assert_eq!(
            p.advance(PlanEvent::DispatchCeiling),
            Ok(PlanState::Concluding)
        );
        let mut t = TaskMachine::new();
        assert_eq!(t.advance(TaskEvent::FanoutPastCeiling), Ok(TaskState::Fail));
        assert!(markdown().contains("| `dispatch ceiling reached` |"));
    }

    #[test]
    fn the_diagrams_carry_every_edge() {
        let task = task_digraph().dot();
        for (from, _, to) in TASK_TRANSITIONS {
            assert!(task.contains(&format!("    {from:?} -> {to:?} [label=")));
        }
        let plan = plan_digraph().dot();
        assert!(
            plan.contains(
                "Dispatching -> Draining [label=\"required task failed\\n→ error\", color="
            )
        );
        assert!(plan.contains("Dispatching -> Completed [label=\"settled\\n→ finished\"]"));
        assert!(markdown().contains("| `required task <task> failed` |"));
    }
}
