//! The session log wire format, the single source of truth a decoupled run emits.
//!
//! The headless loop appends one [`SessionEvent`] per NDJSON line to `state/session.jsonl`;
//! session viewers read it back. Each line is a versioned envelope: `{"v":1,"kind":"...",...}`.
//! This is the wire-only half of the format: plain-data types and the codec, with no dependency
//! on the CLI's in-process `Row`/`Phase` state (that bridge lives in `crucible::session`).

use crate::event::{AgentEvent, RawStream};
use crate::identity::RunIdentity;
use serde::{Deserialize, Serialize};

/// Bump only on a breaking change to the on-disk shape.
pub const WIRE_VERSION: u8 = 1;

/// How one declared grade-evidence task ended up. A lossy grade (`join = "passed"`)
/// folds only passing dependencies, so the folded score alone cannot say which
/// declared rungs never contributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceDisposition {
    /// Ran and passed; its output was folded into the grade.
    Passed,
    /// Ran and failed its check.
    Failed,
    /// Never produced evidence: skipped, blocked, or dead on transport.
    Skipped,
}

/// One declared grade-evidence task with its disposition, recorded per graded row so a
/// candidate that "passed the ladder" is distinguishable from one that passed the rungs
/// that happened to run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceEntry {
    pub task: String,
    pub disposition: EvidenceDisposition,
    /// The terminal note for a failed/skipped task (why it did not contribute).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl std::fmt::Display for EvidenceEntry {
    /// Compact human form: `refcheck ✓`, `calc-diff ✗ (why)`, `tensor-pipe SKIPPED (why)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let marker = match self.disposition {
            EvidenceDisposition::Passed => "✓",
            EvidenceDisposition::Failed => "✗",
            EvidenceDisposition::Skipped => "SKIPPED",
        };
        write!(f, "{} {marker}", self.task)?;
        if !self.note.is_empty() {
            // Bounded like candidate notes: transport errors can run to whole stack traces.
            let note: String = self.note.chars().take(120).collect();
            write!(f, " ({note})")?;
        }
        Ok(())
    }
}

/// A plain-serde mirror of `Row`, so `Row`'s fields can churn without touching the
/// on-disk contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowWire {
    pub iter: u32,
    pub decision: String,
    pub note: String,
    pub detail: String,
    #[serde(default)]
    pub diff: String,
    #[serde(default)]
    pub diffstat: String,
    #[serde(default)]
    pub score: Option<f64>,
    /// Secondary scalar for functional gates: breaks primary-score ties in the keep rule.
    /// Absent on rows without one and on logs written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiebreak: Option<f64>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// The World snapshot token committed when this row was kept (a git world packs the commit
    /// sha). A resume restores the kept-best tree from it, so the logged best score is never
    /// paired with a tree it did not measure. Absent on non-keep rows and on older logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_snap: Option<String>,
    /// The grade step's declared evidence set with per-task dispositions. Empty on
    /// ungraded rows and on logs written before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceEntry>,
    /// The agent's whole CANDIDATE.md for this iteration (`note` is its first line-folded
    /// 120 chars, table-sized). Carried in full so the PR body can print the actual
    /// writeup instead of a mid-word truncation. Empty when the agent wrote none, and on
    /// logs written before the field existed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub candidate_md: String,
}

/// One draft PR publish-on-keep opened, on the wire so the controller's pull-ingest can fold it
/// onto the kept candidate rows' `pr_url`. A single-repo run emits one link with `name` empty; a
/// composite run emits one per touched component. Mirrors `crucible::publish::PrLink` but adds
/// `Deserialize`, for the same reason [`RowWire`] mirrors `Row`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrLinkWire {
    pub url: String,
    pub repo: String,
    /// Component name for a composite run; empty for a single-repo run.
    #[serde(default)]
    pub name: String,
    /// The per-candidate head branch the PR was opened from (`autoresearch/<run_id>/<candidate>`).
    /// `default` for logs written before this field existed.
    #[serde(default)]
    pub branch: String,
}

/// A validated plan task emitted for visualization.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanTaskWire {
    pub name: String,
    /// Task kind label: `agent`, `command`, or a reducer name like `top_k`.
    pub kind: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// The dependencies whose settling not taken satisfies the task's `all` join. Empty when it
    /// declares none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional: Vec<String>,
    /// Logical durable agent session; empty means a fresh turn.
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub needs: String,
    #[serde(default)]
    pub required: bool,
    /// What the task needs of its dependencies: `all` or `passed`.
    #[serde(default)]
    pub join: String,
    /// `iteration` or `epilogue`. A consumer computing a verdict must skip the epilogue.
    #[serde(default)]
    pub stage: String,
    /// `producer.field` when this task runs once per element of an upstream list, empty
    /// otherwise. The node is one node however many instances it produces, so a renderer draws
    /// the graph from this without waiting to see how wide it gets.
    #[serde(default)]
    pub over: String,
    /// The most instances `over` may produce; 0 when the task is not mapped. A reader knows the
    /// worst-case width before any spend.
    #[serde(default)]
    pub max_fanout: u32,
    /// `route.question in a|b` when the task runs only on those answers, empty otherwise.
    #[serde(default)]
    pub when: String,
    /// `producer.field` references whose per-element object each instance receives narrowed to
    /// its own entry. Empty when the task narrows nothing.
    #[serde(default)]
    pub keyed: Vec<String>,
    /// The tasks this task sends back when it settles failing, empty otherwise. Each round
    /// reports as `task[round-N]`, so a renderer draws the loop from this before any round runs.
    #[serde(
        default,
        deserialize_with = "revise_targets",
        serialize_with = "write_revise_targets"
    )]
    pub revise: Vec<String>,
    /// The most rounds `revise` may run, the first included; 0 when the task revises nothing.
    #[serde(default)]
    pub max_rounds: u32,
    /// The fields the task's output promises, each with its type when the declaration gave one.
    /// Empty when the task declares none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub emits: Vec<crate::emits::EmitWire>,
    /// The files the task's output includes, each with its schema when the declaration gave one.
    /// Empty when the task declares none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub emits_files: Vec<crate::emits::DeclaredFile>,
    /// How long one attempt may run (`90s`, `10m`, `2h`), empty when the task declares no limit
    /// and only the run's wall-clock ceiling bounds it.
    #[serde(default)]
    pub timeout: String,
    /// How many earlier runs of its series the task reads under `history`; 0 when it reads none.
    #[serde(default)]
    pub history_depth: u32,
    /// Digest of the compiled task with its parameters bound and of its dependencies'
    /// definitions. A rerun refuses to reuse a task whose definition moved since its parent.
    #[serde(default)]
    pub definition: String,
    /// What a `command` or `evaluate` task runs, as the pack wrote it; empty for other kinds.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<PlanCallWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub section: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub loop_again: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_rounds: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub loop_duration: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub over_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
}

/// A call task's target as the plan names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCallWire {
    pub alias: crate::calls::CallAlias,
    pub target: crate::calls::CallKind,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub params: std::collections::BTreeMap<String, String>,
}

fn write_revise_targets<S: serde::Serializer>(targets: &[String], s: S) -> Result<S::Ok, S::Error> {
    match targets {
        [] => s.serialize_str(""),
        [one] => s.serialize_str(one),
        many => many.serialize(s),
    }
}

fn revise_targets<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Targets {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Targets::deserialize(d)? {
        Targets::One(target) if target.is_empty() => Vec::new(),
        Targets::One(target) => vec![target],
        Targets::Many(targets) => targets,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAction {
    Started,
    Resumed,
}

impl std::fmt::Display for SessionAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SessionAction::Started => "started",
            SessionAction::Resumed => "resumed",
        })
    }
}

/// Why a resumed run believed its predecessor stopped. Emitted once per resume as a
/// [`SessionEvent::Recovery`] event so operators see the classification on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryClass {
    CleanExit,
    DiedInBaseline,
    DiedInWideRound,
    DiedMidTurn,
    DiedDeciding,
    DiedInPlanTask,
    DiedAwaitingApproval,
    DiedBetweenIterations,
}

impl std::fmt::Display for RecoveryClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RecoveryClass::CleanExit => "clean_exit",
            RecoveryClass::DiedInBaseline => "died_in_baseline",
            RecoveryClass::DiedInWideRound => "died_in_wide_round",
            RecoveryClass::DiedMidTurn => "died_mid_turn",
            RecoveryClass::DiedDeciding => "died_deciding",
            RecoveryClass::DiedInPlanTask => "died_in_plan_task",
            RecoveryClass::DiedAwaitingApproval => "died_awaiting_approval",
            RecoveryClass::DiedBetweenIterations => "died_between_iterations",
        })
    }
}

/// Where the loop is. The same token the control plane's `status` reply carries as `phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopPhase {
    Starting,
    Preflight,
    Baseline,
    Wide,
    Iteration,
    Paused,
    Parked,
    Distressed,
    Escalated,
    Epilogue,
    Finished,
}

impl LoopPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            LoopPhase::Starting => "starting",
            LoopPhase::Preflight => "preflight",
            LoopPhase::Baseline => "baseline",
            LoopPhase::Wide => "wide",
            LoopPhase::Iteration => "iteration",
            LoopPhase::Paused => "paused",
            LoopPhase::Parked => "parked",
            LoopPhase::Distressed => "distressed",
            LoopPhase::Escalated => "escalated",
            LoopPhase::Epilogue => "epilogue",
            LoopPhase::Finished => "finished",
        }
    }

    pub const ALL: [LoopPhase; 11] = [
        LoopPhase::Starting,
        LoopPhase::Preflight,
        LoopPhase::Baseline,
        LoopPhase::Wide,
        LoopPhase::Iteration,
        LoopPhase::Paused,
        LoopPhase::Parked,
        LoopPhase::Distressed,
        LoopPhase::Escalated,
        LoopPhase::Epilogue,
        LoopPhase::Finished,
    ];
}

impl std::fmt::Display for LoopPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What an agent task's attempts actually ran on, once the task's own knobs, the CLI flags and
/// the manifest defaults have been resolved against each other. Absent for a task that runs no
/// agent. Every field defaults, so a reader older than the writer keeps what it recognizes rather
/// than dropping the attempt the object rode in on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAgent {
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
}

/// One repair turn of an agent attempt: the session was resumed with `notes`, the masked
/// validation notes its previous turn earned, and asked to fix its output in place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRepair {
    /// `<task> repair <round>/<of>`, the sub-attempt as a reader names it.
    pub label: String,
    pub round: u32,
    pub of: u32,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl TaskRepair {
    /// Every repair in a stored or logged array that this build can read, in order. An entry it
    /// cannot read drops out rather than costing the reader the attempt it rode in on.
    pub fn decode_all(raw: &serde_json::Value) -> Vec<TaskRepair> {
        raw.as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value(item.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Why the executor never dispatched a task. `task` names the required task whose failure
/// short-circuited the plan and is absent for every other reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskBlocked {
    pub reason: BlockedReasonKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReasonKind {
    RequiredTaskFailed,
    BudgetCeiling,
    WallClockCeiling,
    DispatchCeiling,
    DependencyDidNotPass,
    StagingRefused,
    #[serde(other)]
    Unknown,
}

/// Why an attempt died before the task could be judged. The executor retries these, bounded; the
/// last attempt's cause lands on the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportCause {
    /// The openshell gateway could not be booted, authenticated, or reached.
    Gateway,
    /// The sandbox could not be created, made ready, or given its policy.
    Sandbox,
    /// The agent process or its exec stream broke before it reported.
    Agent,
    /// The model provider refused or dropped the turn: auth, rate limit, overload, connection.
    Provider,
    /// Preparing the task's workspace failed: inputs, worktree, toolbox, injects, session state.
    Workspace,
    /// A command task could not be spawned.
    Command,
    /// The orchestrator holding a human-decided route's request could not be reached.
    Orchestrator,
    Preempted,
    /// A transport failure this engine does not classify further.
    #[serde(other)]
    Other,
}

/// One event in the session log. Mirrors the `crucible::reporter::Reporter` calls so the
/// viewer can rebuild identical state by folding the sequence (the same fold `App` does
/// over `UiMsg`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEvent {
    Start {
        goal: String,
        /// Gate as its stable wire token (`bench`/`test`), via `Gate::as_str`.
        gate: String,
        model: String,
        namespace: String,
        iters_total: u32,
        max_cost: f64,
        max_secs: u64,
    },
    /// The loop entered `phase`; emitted once per change. `iter` is the iteration the loop is
    /// on, 0 before the first.
    Phase {
        phase: LoopPhase,
        #[serde(default)]
        iter: u32,
    },
    Note {
        msg: String,
    },
    Row {
        row: RowWire,
        solved: bool,
    },
    AgentStart {
        iter: u32,
    },
    /// A logical agent session is about to start or resume. The provider cursor and private
    /// reasoning are intentionally absent from the public event stream.
    AgentSession {
        session: String,
        action: SessionAction,
        /// Number of successfully completed turns before this one.
        turn: u32,
    },
    /// One agent event, nested so its own `kind` tag doesn't collide with ours.
    Agent {
        event: AgentEvent,
    },
    AgentDone,
    Budget {
        spent: f64,
        elapsed_secs: u64,
    },
    Summary {
        rows: Vec<RowWire>,
        gate: String,
        /// `None` when the run never had a finite best (a task run, or a skipped baseline that
        /// kept nothing). A plain `f64` here made those lines undecodable: the non-finite
        /// sentinel serializes to JSON `null`, which fails `f64` deserialization and silently
        /// drops the whole event.
        #[serde(default)]
        best_score: Option<f64>,
    },
    /// The agent declared the harness inadequate and the run halted for human review. Mirrors
    /// `crucible::escalation::Escalation`; carried on the wire so the record shows *why* a run
    /// stopped short.
    Escalation {
        category: String,
        reason: String,
        #[serde(default)]
        evidence: String,
    },
    /// A (re-)scope boundary: a fresh baseline and fingerprint start a new comparable segment
    /// within the run. Scores before and after the boundary are NOT comparable.
    Segment {
        fingerprint: String,
        /// `None` when the baseline was skipped (task runs always; codegen domains until a
        /// preflight seeds one). See [`SessionEvent::Summary::best_score`] for why this is
        /// not a plain `f64`.
        #[serde(default)]
        baseline_score: Option<f64>,
        regime: String,
    },
    /// The run's comparability key, computed once at setup and emitted at run start; emitted again
    /// on `--resume` so a mismatch against the original run is visible on the wire.
    Identity {
        identity: RunIdentity,
    },
    /// The draft PR(s) publish-on-keep opened for this run, emitted once after publish
    /// (best-effort, a failed append must not fail the run). The controller's pull-ingest reads
    /// it to populate `candidates.pr_url` on kept rows.
    PrLinks {
        links: Vec<PrLinkWire>,
    },
    Finished,
    /// A work graph admitted for execution.
    PlanAdmitted {
        plan_version: u32,
        #[serde(default)]
        reason: String,
        budget_usd: f64,
        tasks: Vec<PlanTaskWire>,
        /// The task whose result the run records for its series; empty when the playbook names
        /// none.
        #[serde(default)]
        history_record: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        nested: Vec<PlanTaskWire>,
    },
    /// What a task proposed for a receiving orchestrator to admit. Emitted once per task that
    /// emitted any, as it settles, so what a run proposed is auditable independently of what was
    /// admitted. The emitting run never dispatches these.
    AsksEmitted {
        task: String,
        asks: Vec<crate::ask::Ask>,
    },
    /// A playbook attempt is about to start. Written before the attempt runs, so a log whose
    /// process died before the task's `task_result` still shows what was in flight; a resume
    /// charges `estimate_usd` for every such attempt.
    TaskStarted {
        task: String,
        attempt: u32,
        estimate_usd: f64,
        /// When the attempt started, RFC 3339 UTC. Absent from logs written before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        preempted: bool,
    },
    FrameStarted {
        task: String,
        at: String,
    },
    /// One event from a playbook agent task's attempt, so a reader can follow each task's turn
    /// on its own. `task` names a fan-out instance by its raw key. Text and thinking arrive as
    /// whole blocks rather than deltas, each capped by the engine with the cut marked.
    TaskAgent {
        task: String,
        attempt: u32,
        event: AgentEvent,
    },
    /// Lines a playbook command or evaluate attempt printed, in arrival order, batched while
    /// they come from one stream. `task` names a fan-out instance by its raw key. Each line is
    /// capped by the engine with the cut marked.
    TaskOutput {
        task: String,
        attempt: u32,
        stream: RawStream,
        lines: Vec<String>,
    },
    /// The attempt printed `lines` more lines past the engine's per-attempt output cap, none of
    /// them recorded. Emitted once, after the attempt's last `TaskOutput`.
    TaskOutputDropped {
        task: String,
        attempt: u32,
        lines: u64,
    },
    /// One work-graph task attempt reached a terminal status. Covers both the plan executor
    /// (`plan_version` + `kind` + `output`) and measure-DAG walks (`iter` + `digest` + `job` +
    /// `metric`); fields outside the emitting context default to empty. `status` is one of
    /// `pass`/`fail`/`transport`/`skipped`/`blocked`/`truncated`. `trace_id`/`span_id`
    /// cross-link the ledger row to the task's OTLP span in either direction.
    TaskResult {
        task: String,
        status: TaskStatus,
        #[serde(default)]
        plan_version: u32,
        /// Task kind label (`agent`/`command`/`top_k`); named to dodge the envelope's `kind` tag.
        #[serde(default)]
        task_kind: String,
        #[serde(default)]
        iter: u32,
        #[serde(default)]
        digest: String,
        #[serde(default)]
        job: String,
        #[serde(default)]
        attempts: u32,
        #[serde(default)]
        cost_usd: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metric: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<serde_json::Value>,
        /// The external results the task reported: the urls of every field it declared `link` or
        /// `links`, parsed by the engine that validated them. A reader renders these rather than
        /// re-reading urls out of `output`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        links: Vec<crate::link::ExternalLink>,
        /// What the attempts ran on, resolved. Present exactly when the task runs an agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Box<TaskAgent>>,
        /// The repair turns the attempts took, in order. Their cost is part of `cost_usd`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        repairs: Vec<TaskRepair>,
        #[serde(default)]
        note: String,
        /// Present exactly when `status` is `blocked`; `note` is its rendered form.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked: Option<TaskBlocked>,
        /// Present exactly when `status` is `transport`: what the last attempt died on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<TransportCause>,
        /// Wall time from the task's first attempt starting to this result, retries included.
        #[serde(default)]
        secs: f64,
        /// When the task settled, RFC 3339 UTC. Absent from logs written before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<String>,
        #[serde(default)]
        trace_id: String,
        #[serde(default)]
        span_id: String,
        /// The run that settled this result, when a rerun reused it rather than dispatching.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reused_from: Option<String>,
    },
    CallDispatched {
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        attempt: u32,
        alias: crate::calls::CallAlias,
        call: crate::calls::CallId,
        handle: crate::calls::TargetHandle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<crate::calls::NodeLink>,
    },
    /// What this run records for its launch series, emitted once before `Shutdown` by a playbook
    /// run. The orchestrator copies it into the record later runs of the series receive.
    HistoryEntry {
        entry: crate::history::HistoryEntry,
    },
    /// The loop is exiting, emitted exactly once as the LAST line of the session log. `outcome` is
    /// one of `finished`/`solved`/`budget`/`stopped`/`escalated`/`stalled`/`error`. The viewer keys
    /// its terminal state off this line: a dead stream with no `Shutdown` line means the pod died
    /// mid-run rather than exiting cleanly.
    Shutdown {
        outcome: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatches: Option<u64>,
    },
    /// The loop began waiting on a mediated-provisioning approval. A dangling ApprovalWait
    /// means the run died or stopped with the approval outstanding; resume re-parks a
    /// block-mode one.
    ApprovalWait {
        handle: String,
        #[serde(default)]
        trace_id: String,
        mode: String,
    },
    /// The wait above reached a terminal outcome: `granted`/`denied`/`timeout`. Deliberately
    /// NOT emitted on a stop-while-parked (a stop doesn't resolve the ask), so a resumed run
    /// re-parks on the still-open approval.
    ApprovalResolved {
        outcome: String,
        #[serde(default)]
        reason: String,
    },
    /// A human-decided route opened its decision request, or a resumed run reopened it. Closed by
    /// that task's result except on stop and process death.
    DecisionWait {
        task: String,
        request: String,
        evidence_digest: String,
        expires_at: String,
    },
    /// A mediated write refused by the run's declared output bounds. The refusal fails the
    /// requesting tool call; it never terminates the run.
    OutputRefused {
        /// The output kind as its `OutputKind` wire token; named to dodge the envelope's `kind` tag.
        output_kind: String,
        /// The violated bound, e.g. `[outputs.tracker-comment].count = 2`.
        bound: String,
        /// The broker tool the refused call came in on.
        #[serde(default)]
        tool: String,
        /// The refusal text handed back to the agent.
        #[serde(default)]
        detail: String,
    },
    /// How this resume classified the previous shutdown. Purely a record: the loop's
    /// behavior is driven by the in-process recovery plan, not by re-reading this.
    Recovery {
        class: RecoveryClass,
        /// The iteration the interruption touched; 0 when not iteration-scoped.
        #[serde(default)]
        iter: u32,
        /// Human-readable evidence summary (dangling-turn stats, plan gap, approval handle).
        #[serde(default)]
        detail: String,
    },
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("task status must be pass|fail|transport|skipped|not_taken|blocked|truncated, got {got:?}")]
pub struct UnknownTaskStatus {
    pub got: String,
}

/// A task's terminal status. A `task_result` line carries one, and a consumer reading a session
/// log decodes it back through this type rather than matching the token itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pass,
    Fail,
    Transport,
    Skipped,
    NotTaken,
    Blocked,
    Truncated,
}

impl TaskStatus {
    /// The stable wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Pass => "pass",
            TaskStatus::Fail => "fail",
            TaskStatus::Transport => "transport",
            TaskStatus::Skipped => "skipped",
            TaskStatus::NotTaken => "not_taken",
            TaskStatus::Blocked => "blocked",
            TaskStatus::Truncated => "truncated",
        }
    }

    /// Whether this status is the task having done what it was asked. Everything else is a
    /// failure of some kind, and none of them may read as a pass.
    pub fn passed(self) -> bool {
        self == TaskStatus::Pass
    }
}

impl std::str::FromStr for TaskStatus {
    type Err = UnknownTaskStatus;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pass" => Ok(TaskStatus::Pass),
            "fail" => Ok(TaskStatus::Fail),
            "transport" => Ok(TaskStatus::Transport),
            "skipped" => Ok(TaskStatus::Skipped),
            "not_taken" => Ok(TaskStatus::NotTaken),
            "blocked" => Ok(TaskStatus::Blocked),
            "truncated" => Ok(TaskStatus::Truncated),
            other => Err(UnknownTaskStatus {
                got: other.to_owned(),
            }),
        }
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Borrowing envelope so encoding doesn't clone the event.
#[derive(Serialize)]
struct EnvelopeRef<'a> {
    v: u8,
    #[serde(flatten)]
    event: &'a SessionEvent,
}

/// Owned envelope for decoding; `v` defaults so a missing version still loads.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default = "default_version")]
    #[allow(dead_code)] // read for forward-compat; we accept any v for now
    v: u8,
    #[serde(flatten)]
    event: SessionEvent,
}

fn default_version() -> u8 {
    WIRE_VERSION
}

/// Encode one event as a single NDJSON line (no trailing newline). Infallible for our
/// own types; on the impossible serde error we emit a valid `note` line rather than
/// corrupt the log.
pub fn encode(ev: &SessionEvent) -> String {
    serde_json::to_string(&EnvelopeRef {
        v: WIRE_VERSION,
        event: ev,
    })
    .unwrap_or_else(|e| {
        format!(r#"{{"v":{WIRE_VERSION},"kind":"note","msg":"encode error: {e}"}}"#)
    })
}

/// Encode one agent event as its `agent` envelope without owning the event; byte-identical to
/// [`encode`] on `SessionEvent::Agent`.
pub fn encode_agent(event: &AgentEvent) -> String {
    #[derive(Serialize)]
    struct Ref<'a> {
        v: u8,
        kind: &'static str,
        event: &'a AgentEvent,
    }
    serde_json::to_string(&Ref {
        v: WIRE_VERSION,
        kind: "agent",
        event,
    })
    .unwrap_or_else(|e| {
        format!(r#"{{"v":{WIRE_VERSION},"kind":"note","msg":"encode error: {e}"}}"#)
    })
}

/// Decode one NDJSON line. Returns `None` for blank or torn/partial lines so a tailing
/// reader can skip them.
pub fn decode(line: &str) -> Option<SessionEvent> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    crate::json::from_str::<Envelope>(t).ok().map(|e| e.event)
}

#[cfg(test)]
mod tests {
    use crate::session::encode_agent;

    #[test]
    fn encode_agent_is_the_owned_agent_envelope_byte_for_byte() {
        let ev = AgentEvent::Tool {
            name: "Bash".into(),
            summary: "$ ls".into(),
            subagent: false,
            input: Some(serde_json::json!({ "command": "ls" })),
            result: None,
            failed: false,
        };
        assert_eq!(
            encode_agent(&ev),
            encode(&SessionEvent::Agent { event: ev.clone() })
        );
    }

    use crate::event::{ModelUsage, RawStream, Tokens};
    use crate::identity::{ComponentIdentity, RigIdentity};
    use crate::session::*;

    /// A task run (and a skipped-baseline codegen run) has no finite best/baseline; those
    /// lines carry `null` and must still decode instead of being silently dropped.
    #[test]
    fn null_summary_and_segment_scores_decode() {
        let summary =
            decode(r#"{"v":1,"kind":"summary","rows":[],"gate":"task","best_score":null}"#)
                .expect("summary with null best_score decodes");
        match summary {
            SessionEvent::Summary { best_score, .. } => assert_eq!(best_score, None),
            other => panic!("wrong event: {other:?}"),
        }
        let segment =
            decode(r#"{"v":1,"kind":"segment","fingerprint":"f","baseline_score":null,"regime":"default"}"#)
                .expect("segment with null baseline_score decodes");
        match segment {
            SessionEvent::Segment { baseline_score, .. } => assert_eq!(baseline_score, None),
            other => panic!("wrong event: {other:?}"),
        }
    }

    /// Encode → decode → encode and prove the two encodings match. This sidesteps
    /// needing `PartialEq` on `AgentEvent`/`f64` while still proving a lossless trip.
    fn assert_round_trips(ev: SessionEvent) {
        let line = encode(&ev);
        assert!(line.contains(r#""v":1"#), "missing version in {line}");
        let decoded = decode(&line).unwrap_or_else(|| panic!("decode failed: {line}"));
        let reencoded = encode(&decoded);
        assert_eq!(line, reencoded, "round-trip changed the encoding");
    }

    #[test]
    fn every_variant_round_trips() {
        let row = RowWire {
            iter: 1,
            decision: "keep".into(),
            note: "p99=210 ms".into(),
            detail: "cache_hit=0.83".into(),
            diff: "diff --git a/p.go b/p.go\n@@ -1 +1 @@\n-old\n+new\n".into(),
            diffstat: "1 file changed, 1 insertion(+), 1 deletion(-)".into(),
            score: Some(210.0),
            tiebreak: Some(0.5),
            total: None,
            phase: None,
            kept_snap: Some("abc123".into()),
            evidence: vec![
                EvidenceEntry {
                    task: "refcheck".into(),
                    disposition: EvidenceDisposition::Passed,
                    note: String::new(),
                },
                EvidenceEntry {
                    task: "tensor-pipe".into(),
                    disposition: EvidenceDisposition::Skipped,
                    note: "worktree setup failed".into(),
                },
            ],
            candidate_md: "# Candidate: full writeup\n\nbody".into(),
        };
        for ev in [
            SessionEvent::Start {
                goal: "Lower p99 latency.".into(),
                gate: "bench".into(),
                model: "claude-opus-4-6".into(),
                namespace: "llm-d-pc-mock".into(),
                iters_total: 3,
                max_cost: 5.0,
                max_secs: 1800,
            },
            SessionEvent::Phase {
                phase: LoopPhase::Preflight,
                iter: 0,
            },
            SessionEvent::Phase {
                phase: LoopPhase::Baseline,
                iter: 0,
            },
            SessionEvent::Phase {
                phase: LoopPhase::Iteration,
                iter: 2,
            },
            SessionEvent::Phase {
                phase: LoopPhase::Distressed,
                iter: 2,
            },
            SessionEvent::Note {
                msg: "injected operator steer".into(),
            },
            SessionEvent::Row {
                row: row.clone(),
                solved: false,
            },
            SessionEvent::AgentStart { iter: 1 },
            SessionEvent::AgentSession {
                session: "solver".into(),
                action: SessionAction::Resumed,
                turn: 2,
            },
            SessionEvent::AgentDone,
            SessionEvent::Budget {
                spent: 1.23,
                elapsed_secs: 372,
            },
            SessionEvent::Summary {
                rows: vec![row.clone()],
                gate: "test".into(),
                best_score: Some(210.0),
            },
            SessionEvent::Escalation {
                category: "harness-limitation".into(),
                reason: "tokenload reads 0 for all endpoints across 3 configs".into(),
                evidence: "inspect-rig: all pods tokenLoad=0".into(),
            },
            SessionEvent::Segment {
                fingerprint: "a1b2c3d4e5f60718".into(),
                baseline_score: Some(277.0),
                regime: "concurrency=48".into(),
            },
            SessionEvent::Identity {
                identity: RunIdentity {
                    components: vec![ComponentIdentity {
                        name: "router".into(),
                        repo: "https://github.com/example/router".into(),
                        base_sha: "deadbeef".into(),
                    }],
                    manifest_hash: "1111111111111111".into(),
                    inject_hash: "2222222222222222".into(),
                    seed_hash: String::new(),
                    measure_cmd: "./measure.sh".into(),
                    direction: "lower".into(),
                    rig: RigIdentity::default(),
                    digest: "v2:3333333333333333".into(),
                },
            },
            SessionEvent::PrLinks {
                links: vec![
                    PrLinkWire {
                        url: "https://github.com/wseaton/vllm/pull/1".into(),
                        repo: "wseaton/vllm".into(),
                        name: "vllm".into(),
                        branch: "autoresearch/run-1/0".into(),
                    },
                    PrLinkWire {
                        url: "https://github.com/wseaton/llm-d-router/pull/2".into(),
                        repo: "wseaton/llm-d-router".into(),
                        name: String::new(),
                        branch: "autoresearch/run-1/0".into(),
                    },
                ],
            },
            SessionEvent::Finished,
            SessionEvent::Shutdown {
                outcome: "finished".into(),
                reason: "all iterations completed".into(),
                dispatches: None,
            },
            SessionEvent::Shutdown {
                outcome: "budget".into(),
                reason: "dispatch ceiling reached".into(),
                dispatches: Some(10_000),
            },
            SessionEvent::ApprovalWait {
                handle: "https://github.com/wseaton/llm-d-router/pull/7".into(),
                trace_id: "model=Qwen/Qwen3-0.6B;c=48".into(),
                mode: "block".into(),
            },
            SessionEvent::ApprovalResolved {
                outcome: "granted".into(),
                reason: "concurrency=48".into(),
            },
            SessionEvent::DecisionWait {
                task: "gate".into(),
                request: "0199c0de-7a11-71ec-9a1b-3f0f5b6a1c22".into(),
                evidence_digest: "sha256:ab12".into(),
                expires_at: "2026-10-06T18:00:00Z".into(),
            },
            SessionEvent::CallDispatched {
                task: "ship".into(),
                instance: Some("pr-7".into()),
                attempt: 1,
                alias: crate::calls::CallAlias::parse("release").expect("alias"),
                call: crate::calls::CallId("c-1".into()),
                handle: crate::calls::TargetHandle::Playbook {
                    run: "run-2".into(),
                },
                link: Some(crate::calls::NodeLink::Run {
                    run: "run-2".into(),
                    task: None,
                }),
            },
            SessionEvent::Recovery {
                class: RecoveryClass::DiedMidTurn,
                iter: 4,
                detail: "turn in flight at iter 4, 132 agent events".into(),
            },
        ] {
            assert_round_trips(ev);
        }
    }

    #[test]
    fn recovery_class_tokens_are_snake_case_and_display_matches_serde() {
        for (class, token) in [
            (RecoveryClass::CleanExit, "clean_exit"),
            (RecoveryClass::DiedInBaseline, "died_in_baseline"),
            (RecoveryClass::DiedInWideRound, "died_in_wide_round"),
            (RecoveryClass::DiedMidTurn, "died_mid_turn"),
            (RecoveryClass::DiedDeciding, "died_deciding"),
            (RecoveryClass::DiedInPlanTask, "died_in_plan_task"),
            (
                RecoveryClass::DiedAwaitingApproval,
                "died_awaiting_approval",
            ),
            (
                RecoveryClass::DiedBetweenIterations,
                "died_between_iterations",
            ),
        ] {
            let line = encode(&SessionEvent::Recovery {
                class,
                iter: 0,
                detail: String::new(),
            });
            assert!(line.contains(&format!(r#""class":"{token}""#)), "{line}");
            assert_eq!(class.to_string(), token);
        }
    }

    #[test]
    fn approval_wait_minimal_line_decodes_with_defaults() {
        let ev = decode(r#"{"v":1,"kind":"approval_wait","handle":"h","mode":"continue"}"#)
            .expect("minimal approval_wait decodes");
        match ev {
            SessionEvent::ApprovalWait {
                handle,
                trace_id,
                mode,
            } => {
                assert_eq!(handle, "h");
                assert_eq!(trace_id, "");
                assert_eq!(mode, "continue");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn agent_events_round_trip_including_raw() {
        for event in [
            AgentEvent::Text {
                delta: "moving the read out of the critical section".into(),
            },
            AgentEvent::Tokens(Tokens {
                input: 1200,
                output: 340,
                cache_read: 88_000,
                cache_write: 0,
                total: 89_540,
                rate: Some(318.4),
                cost_usd: Some(0.84),
            }),
            AgentEvent::OtelSummary {
                cost_usd: 0.84,
                total: 89_540,
                models: vec![ModelUsage {
                    model: "claude-opus-4-6".into(),
                    input: 1200,
                    output: 340,
                    cache_read: 88_000,
                    cache_write: 0,
                    cost_usd: 0.84,
                }],
                api_requests: 12,
                api_ms: 80_110.0,
                active_seconds: 372.0,
            },
            // Raw stderr/scraped lines must survive the trip to the viewer.
            AgentEvent::Raw {
                text: "a stderr line".into(),
                stream: RawStream::Stderr,
            },
        ] {
            assert_round_trips(SessionEvent::Agent { event });
        }
    }

    #[test]
    fn a_task_agent_event_round_trips_with_its_task_and_attempt() {
        let ev = SessionEvent::TaskAgent {
            task: "edit[layernorm]".into(),
            attempt: 2,
            event: AgentEvent::Text {
                delta: "The build failed; retrying.\nSecond line kept.".into(),
            },
        };
        assert_round_trips(ev);
        let line = encode(&SessionEvent::TaskAgent {
            task: "edit".into(),
            attempt: 1,
            event: AgentEvent::Retry {
                attempt: 1,
                max: 3,
                error: "529".into(),
            },
        });
        assert!(line.contains(r#""kind":"task_agent""#), "{line}");
        assert!(line.contains(r#""event":{"kind":"retry""#), "{line}");
    }

    #[test]
    fn a_task_event_without_a_time_still_decodes() {
        let started =
            decode(r#"{"v":1,"kind":"task_started","task":"a","attempt":1,"estimate_usd":0.5}"#);
        assert!(
            matches!(started, Some(SessionEvent::TaskStarted { at: None, .. })),
            "{started:?}"
        );
        let result = decode(r#"{"v":1,"kind":"task_result","task":"a","status":"pass"}"#);
        assert!(
            matches!(result, Some(SessionEvent::TaskResult { at: None, .. })),
            "{result:?}"
        );
        let line = encode(&SessionEvent::TaskStarted {
            task: "a".into(),
            attempt: 1,
            estimate_usd: 0.5,
            at: None,
            preempted: false,
        });
        assert!(
            !line.contains("\"at\""),
            "an absent time is left out: {line}"
        );
        assert!(!line.contains("preempted"), "{line}");
    }

    #[test]
    fn plan_admitted_round_trips() {
        assert_round_trips(SessionEvent::PlanAdmitted {
            plan_version: 2,
            reason: "verifier refuted candidate".into(),
            budget_usd: 5.0,
            tasks: vec![PlanTaskWire {
                name: "propose-a".into(),
                kind: "agent".into(),
                depends_on: vec![],
                session: "solver".into(),
                needs: "any".into(),
                required: true,
                join: "all".into(),
                stage: "iteration".into(),
                command: "make bench".into(),
                over: "discover.targets".into(),
                max_fanout: 8,
                when: String::new(),
                keyed: Vec::new(),
                revise: vec!["draft".into(), "check".into()],
                max_rounds: 3,
                emits: vec![
                    crate::emits::EmitWire {
                        field: "targets".into(),
                        ty: Some(crate::emits::FieldType::List),
                    },
                    crate::emits::EmitWire {
                        field: "note".into(),
                        ty: None,
                    },
                    crate::emits::EmitWire {
                        field: "lanes".into(),
                        ty: Some(crate::emits::FieldType::Schema(
                            crate::emits::JsonSchema::new(serde_json::json!({
                                "type": "array",
                                "items": {"type": "string", "default": null}
                            }))
                            .expect("a valid schema"),
                        )),
                    },
                ],
                emits_files: vec![
                    "REPORT.md".into(),
                    crate::emits::DeclaredFile {
                        path: "RESULT.json".into(),
                        schema: Some(
                            crate::emits::JsonSchema::new(serde_json::json!({"type": "object"}))
                                .expect("a valid schema"),
                        ),
                    },
                ],
                timeout: "10m".into(),
                history_depth: 5,
                definition: String::new(),
                optional: Vec::new(),
                call: Some(PlanCallWire {
                    alias: crate::calls::CallAlias::parse("release").expect("alias"),
                    target: crate::calls::CallKind::GithubWorkflow,
                    params: [("version".to_string(), "build".to_string())].into(),
                }),
                ..PlanTaskWire::default()
            }],
            history_record: "propose-a".into(),
            nested: Vec::new(),
        });
    }

    #[test]
    fn history_entry_round_trips_with_and_without_a_result() {
        use crate::history::HistoryEntry;
        use crate::session::TaskStatus;
        assert_round_trips(SessionEvent::HistoryEntry {
            entry: HistoryEntry {
                task: "triage".into(),
                status: Some(TaskStatus::Pass),
                output: Some(serde_json::json!({"fixed": 1.5, "notes": ["a"]})),
            },
        });
        let line = encode(&SessionEvent::HistoryEntry {
            entry: HistoryEntry {
                task: String::new(),
                status: None,
                output: None,
            },
        });
        assert_eq!(
            line,
            r#"{"v":1,"kind":"history_entry","entry":{"task":"","status":null,"output":null}}"#
        );
        assert!(decode(&line).is_some());
    }

    /// A log written before the history keys existed still decodes, with the defaults an
    /// orchestrator reads as "no record task" and "reads no history".
    #[test]
    fn plan_admitted_without_history_keys_decodes() {
        let ev = decode(
            r#"{"v":1,"kind":"plan_admitted","plan_version":1,"budget_usd":1.0,"tasks":[{"name":"a","kind":"command"}]}"#,
        )
        .expect("decodes");
        let SessionEvent::PlanAdmitted {
            tasks,
            history_record,
            ..
        } = ev
        else {
            panic!("wrong event: {ev:?}");
        };
        assert_eq!(history_record, "");
        assert_eq!(tasks[0].history_depth, 0);
    }

    #[test]
    fn no_or_one_revise_target_is_written_as_the_string_earlier_readers_expect() {
        let task = |revise: Vec<String>| PlanTaskWire {
            name: "repro".into(),
            kind: "command".into(),
            depends_on: vec![],
            session: String::new(),
            needs: "any".into(),
            required: true,
            join: "all".into(),
            stage: "iteration".into(),
            over: String::new(),
            max_fanout: 0,
            when: String::new(),
            keyed: Vec::new(),
            revise,
            max_rounds: 0,
            emits: Vec::new(),
            emits_files: Vec::new(),
            timeout: String::new(),
            history_depth: 0,
            definition: String::new(),
            command: String::new(),
            optional: Vec::new(),
            call: None,
            ..PlanTaskWire::default()
        };
        let written = |revise: Vec<String>| {
            serde_json::to_value(task(revise)).expect("encodes")["revise"].clone()
        };
        assert_eq!(written(vec![]), serde_json::json!(""));
        assert_eq!(written(vec!["author".into()]), serde_json::json!("author"));
        assert_eq!(
            written(vec!["pick".into(), "build".into()]),
            serde_json::json!(["pick", "build"])
        );
    }

    #[test]
    fn a_revise_target_written_as_one_string_reads_as_a_list() {
        let line = r#"{"name":"repro","kind":"command","revise":"author","max_rounds":3}"#;
        let task: PlanTaskWire = serde_json::from_str(line).expect("decodes");
        assert_eq!(task.revise, vec!["author".to_string()]);
        let none: PlanTaskWire =
            serde_json::from_str(r#"{"name":"a","kind":"command","revise":""}"#).expect("decodes");
        assert!(none.revise.is_empty());
    }

    /// Asks reach the log as their emitting task settles, so an auditor can compare what a run
    /// proposed against what an orchestrator actually admitted.
    #[test]
    fn asks_emitted_round_trips() {
        assert_round_trips(SessionEvent::AsksEmitted {
            task: "classify".into(),
            asks: vec![
                crate::ask::Ask::new(
                    crate::ask::AskKey::new("arxiv.org/abs/2401.12345").expect("valid key"),
                    "implement-paper",
                    serde_json::json!({"paper_url": "https://arxiv.org/abs/2401.12345"}),
                )
                .expect("valid ask"),
            ],
        });
    }

    /// A hand-written line carrying a key the constructor would refuse must not decode. Without
    /// this the wire would be a way around the key rules rather than the place they are enforced.
    #[test]
    fn an_ask_with_an_unusable_key_does_not_decode() {
        let line = r#"{"v":1,"kind":"asks_emitted","task":"classify","asks":[{"key":"with space","workflow":"w","params":null}]}"#;
        assert!(decode(line).is_none(), "a bad key decoded");
    }

    #[test]
    fn task_started_round_trips() {
        assert_round_trips(SessionEvent::TaskStarted {
            task: "audit[a]".into(),
            attempt: 2,
            estimate_usd: 0.125,
            at: Some("2026-11-08T13:30:00.25Z".into()),
            preempted: false,
        });
        assert_round_trips(SessionEvent::TaskStarted {
            task: "audit[a]".into(),
            attempt: 3,
            estimate_usd: 0.0,
            at: None,
            preempted: true,
        });
    }

    #[test]
    fn frame_started_round_trips_and_reads_its_wire_form() {
        let ev = SessionEvent::FrameStarted {
            task: "search[round-2]".into(),
            at: "2026-12-01T10:00:00Z".into(),
        };
        assert_eq!(
            encode(&ev),
            r#"{"v":1,"kind":"frame_started","task":"search[round-2]","at":"2026-12-01T10:00:00Z"}"#
        );
        assert_round_trips(ev);
        assert!(
            decode(r#"{"v":1,"kind":"frame_started","task":"search"}"#).is_none(),
            "a frame without its start time decoded"
        );
    }

    #[test]
    fn task_result_round_trips_with_output_and_defaults() {
        assert_round_trips(SessionEvent::TaskResult {
            task: "measure-a".into(),
            status: TaskStatus::Pass,
            plan_version: 1,
            task_kind: "command".into(),
            iter: 0,
            digest: String::new(),
            job: String::new(),
            attempts: 1,
            cost_usd: 0.3,
            metric: None,
            output: Some(serde_json::json!({"score": 234.0})),
            links: Vec::new(),
            note: String::new(),
            blocked: None,
            transport: None,
            secs: 0.0,
            trace_id: String::new(),
            span_id: String::new(),
            reused_from: None,
            at: None,
            agent: None,
            repairs: vec![TaskRepair {
                label: "measure-a repair 1/2".into(),
                round: 1,
                of: 2,
                cost_usd: 0.1,
                notes: vec!["output missing declared field \"score\"".into()],
            }],
        });
        // A minimal line (old writers, other contexts) still decodes: every field but
        // task/status defaults.
        let ev = decode(r#"{"v":1,"kind":"task_result","task":"t","status":"fail"}"#)
            .expect("minimal task_result decodes");
        match ev {
            SessionEvent::TaskResult {
                task,
                status,
                attempts,
                output,
                blocked,
                transport,
                ..
            } => {
                assert_eq!(task, "t");
                assert_eq!(status, TaskStatus::Fail);
                assert_eq!(attempts, 0);
                assert!(output.is_none());
                assert!(blocked.is_none());
                assert!(transport.is_none());
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn a_blocked_task_result_carries_its_reason_as_data_beside_the_note() {
        let ev = SessionEvent::TaskResult {
            task: "deliver".into(),
            status: TaskStatus::Blocked,
            plan_version: 1,
            task_kind: "agent".into(),
            iter: 0,
            digest: String::new(),
            job: String::new(),
            attempts: 0,
            cost_usd: 0.0,
            metric: None,
            output: None,
            links: Vec::new(),
            note: "required task brief failed".into(),
            blocked: Some(TaskBlocked {
                reason: BlockedReasonKind::RequiredTaskFailed,
                task: Some("brief".into()),
            }),
            transport: None,
            secs: 0.0,
            trace_id: String::new(),
            span_id: String::new(),
            reused_from: None,
            at: None,
            agent: None,
            repairs: Vec::new(),
        };
        assert_eq!(
            encode(&ev),
            r#"{"v":1,"kind":"task_result","task":"deliver","status":"blocked","plan_version":1,"task_kind":"agent","iter":0,"digest":"","job":"","attempts":0,"cost_usd":0.0,"note":"required task brief failed","blocked":{"reason":"required_task_failed","task":"brief"},"secs":0.0,"trace_id":"","span_id":""}"#
        );
        assert_round_trips(ev);
        let ceiling = TaskBlocked {
            reason: BlockedReasonKind::BudgetCeiling,
            task: None,
        };
        assert_eq!(
            serde_json::to_string(&ceiling).unwrap(),
            r#"{"reason":"budget_ceiling"}"#
        );
        for (kind, token) in [
            (
                BlockedReasonKind::RequiredTaskFailed,
                "required_task_failed",
            ),
            (BlockedReasonKind::BudgetCeiling, "budget_ceiling"),
            (BlockedReasonKind::WallClockCeiling, "wall_clock_ceiling"),
            (
                BlockedReasonKind::DependencyDidNotPass,
                "dependency_did_not_pass",
            ),
            (BlockedReasonKind::StagingRefused, "staging_refused"),
        ] {
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{token}\"")
            );
        }
    }

    #[test]
    fn a_transport_task_result_carries_what_the_last_attempt_died_on() {
        let ev = SessionEvent::TaskResult {
            task: "triage[linux-default]".into(),
            status: TaskStatus::Transport,
            plan_version: 1,
            task_kind: "agent".into(),
            iter: 0,
            digest: String::new(),
            job: String::new(),
            attempts: 3,
            cost_usd: 0.0,
            metric: None,
            output: None,
            links: Vec::new(),
            note: "transport retries exhausted (3 attempts): gateway did not become healthy".into(),
            blocked: None,
            transport: Some(TransportCause::Gateway),
            secs: 0.0,
            trace_id: String::new(),
            span_id: String::new(),
            reused_from: None,
            at: None,
            agent: None,
            repairs: Vec::new(),
        };
        assert_eq!(
            encode(&ev),
            r#"{"v":1,"kind":"task_result","task":"triage[linux-default]","status":"transport","plan_version":1,"task_kind":"agent","iter":0,"digest":"","job":"","attempts":3,"cost_usd":0.0,"note":"transport retries exhausted (3 attempts): gateway did not become healthy","transport":"gateway","secs":0.0,"trace_id":"","span_id":""}"#
        );
        assert_round_trips(ev);
        for (cause, token) in [
            (TransportCause::Gateway, "gateway"),
            (TransportCause::Sandbox, "sandbox"),
            (TransportCause::Agent, "agent"),
            (TransportCause::Provider, "provider"),
            (TransportCause::Workspace, "workspace"),
            (TransportCause::Command, "command"),
            (TransportCause::Other, "other"),
        ] {
            assert_eq!(
                serde_json::to_string(&cause).unwrap(),
                format!("\"{token}\"")
            );
        }
    }

    #[test]
    fn a_preempted_cause_writes_its_own_token() {
        assert_eq!(
            serde_json::to_string(&TransportCause::Preempted).unwrap(),
            "\"preempted\""
        );
        assert_eq!(
            serde_json::from_str::<TransportCause>("\"preempted\"").unwrap(),
            TransportCause::Preempted
        );
    }

    #[test]
    fn a_transport_cause_this_reader_does_not_know_reads_as_other() {
        assert_eq!(
            serde_json::from_str::<TransportCause>("\"evicted\"").unwrap(),
            TransportCause::Other
        );
        let line = r#"{"v":1,"kind":"task_result","task":"scan","status":"transport","plan_version":1,"task_kind":"command","iter":0,"digest":"","job":"","attempts":1,"cost_usd":0.0,"note":"","transport":"evicted","secs":0.0,"trace_id":"","span_id":""}"#;
        let Some(SessionEvent::TaskResult { transport, .. }) = decode(line) else {
            panic!("not a task result: {line}");
        };
        assert_eq!(transport, Some(TransportCause::Other));
    }

    #[test]
    fn a_blocked_reason_this_reader_does_not_know_reads_as_unknown() {
        assert_eq!(
            serde_json::from_str::<BlockedReasonKind>("\"dispatch_ceiling\"").unwrap(),
            BlockedReasonKind::DispatchCeiling
        );
        assert_eq!(
            serde_json::from_str::<BlockedReasonKind>("\"operator_veto\"").unwrap(),
            BlockedReasonKind::Unknown
        );
        let line = r#"{"v":1,"kind":"task_result","task":"scan","status":"blocked","plan_version":1,"task_kind":"command","iter":0,"digest":"","job":"","attempts":0,"cost_usd":0.0,"note":"vetoed","blocked":{"reason":"operator_veto"},"secs":0.0,"trace_id":"","span_id":""}"#;
        let Some(SessionEvent::TaskResult { blocked, .. }) = decode(line) else {
            panic!("not a task result: {line}");
        };
        assert_eq!(blocked.map(|b| b.reason), Some(BlockedReasonKind::Unknown));
    }

    #[test]
    fn a_shutdown_without_dispatches_writes_none_and_reads_back() {
        let line = encode(&SessionEvent::Shutdown {
            outcome: "finished".into(),
            reason: "done".into(),
            dispatches: None,
        });
        assert!(!line.contains("dispatches"), "{line}");
        let Some(SessionEvent::Shutdown { dispatches, .. }) =
            decode(r#"{"v":1,"kind":"shutdown","outcome":"budget","reason":"r","dispatches":7}"#)
        else {
            panic!("not a shutdown");
        };
        assert_eq!(dispatches, Some(7));
    }

    #[test]
    fn a_plan_without_blocks_writes_no_nested_key_and_no_block_fields() {
        let task = PlanTaskWire {
            name: "scan".into(),
            kind: "command".into(),
            ..PlanTaskWire::default()
        };
        let line = encode(&SessionEvent::PlanAdmitted {
            plan_version: 1,
            reason: String::new(),
            budget_usd: 1.0,
            tasks: vec![task],
            history_record: String::new(),
            nested: Vec::new(),
        });
        assert_eq!(
            line,
            r#"{"v":1,"kind":"plan_admitted","plan_version":1,"reason":"","budget_usd":1.0,"tasks":[{"name":"scan","kind":"command","depends_on":[],"session":"","needs":"","required":false,"join":"","stage":"","over":"","max_fanout":0,"when":"","keyed":[],"revise":"","max_rounds":0,"timeout":"","history_depth":0,"definition":""}],"history_record":""}"#
        );
    }

    #[test]
    fn a_nested_task_round_trips_with_its_place_and_its_block_keys() {
        let block = PlanTaskWire {
            name: "search".into(),
            kind: "block".into(),
            result: "search/decide".into(),
            loop_again: "search/decide.go".into(),
            loop_rounds: Some(4),
            loop_duration: "2h".into(),
            retry: Some(0),
            ..PlanTaskWire::default()
        };
        let inner = PlanTaskWire {
            name: "search/decide".into(),
            kind: "command".into(),
            depends_on: vec!["seed".into()],
            parent: "search".into(),
            section: "task".into(),
            over_items: vec!["a".into(), "b".into()],
            repeat: Some(3),
            ..PlanTaskWire::default()
        };
        let event = SessionEvent::PlanAdmitted {
            plan_version: 1,
            reason: String::new(),
            budget_usd: 1.0,
            tasks: vec![block],
            history_record: String::new(),
            nested: vec![inner],
        };
        let line = encode(&event);
        for key in [
            r#""retry":0"#,
            r#""result":"search/decide""#,
            r#""loop_again":"search/decide.go""#,
            r#""loop_rounds":4"#,
            r#""loop_duration":"2h""#,
            r#""nested":[{"name":"search/decide""#,
            r#""parent":"search""#,
            r#""section":"task""#,
            r#""over_items":["a","b"]"#,
            r#""repeat":3"#,
        ] {
            assert!(line.contains(key), "{key} in {line}");
        }
        assert_round_trips(event);
    }

    #[test]
    fn an_agent_task_result_names_what_its_attempts_ran_on() {
        let ev = SessionEvent::TaskResult {
            task: "analyze[RHAI-1217]".into(),
            status: TaskStatus::Pass,
            plan_version: 1,
            task_kind: "agent".into(),
            iter: 2,
            digest: String::new(),
            job: String::new(),
            attempts: 1,
            cost_usd: 0.25,
            metric: None,
            output: None,
            links: Vec::new(),
            note: String::new(),
            blocked: None,
            transport: None,
            secs: 0.0,
            trace_id: String::new(),
            span_id: String::new(),
            reused_from: None,
            at: None,
            agent: Some(Box::new(TaskAgent {
                harness: "claude".into(),
                model: "glm-5.3".into(),
                effort: "low".into(),
            })),
            repairs: Vec::new(),
        };
        assert!(
            encode(&ev)
                .contains(r#""agent":{"harness":"claude","model":"glm-5.3","effort":"low"}"#)
        );
        assert_round_trips(ev);
        // A log written before 1.13.0 names no agent.
        let old = decode(
            r#"{"v":1,"kind":"task_result","task":"analyze","status":"pass","task_kind":"agent"}"#,
        )
        .unwrap();
        let SessionEvent::TaskResult { agent, .. } = old else {
            panic!("decoded the wrong event");
        };
        assert_eq!(agent, None);
    }

    #[test]
    fn loop_phase_tokens_are_snake_case_and_display_matches_serde() {
        for phase in LoopPhase::ALL {
            let line = encode(&SessionEvent::Phase { phase, iter: 3 });
            assert!(
                line.contains(&format!(r#""phase":"{}""#, phase.as_str())),
                "{line}"
            );
            assert_eq!(phase.to_string(), phase.as_str());
            assert_round_trips(SessionEvent::Phase { phase, iter: 3 });
        }
        let old = decode(r#"{"v":1,"kind":"phase","phase":"iteration","iter":2}"#)
            .expect("a pre-1.3 phase line decodes");
        assert!(matches!(
            old,
            SessionEvent::Phase {
                phase: LoopPhase::Iteration,
                iter: 2
            }
        ));
    }

    #[test]
    fn evidence_entry_renders_compactly_and_old_rows_decode_without_it() {
        let passed = EvidenceEntry {
            task: "refcheck".into(),
            disposition: EvidenceDisposition::Passed,
            note: String::new(),
        };
        assert_eq!(passed.to_string(), "refcheck ✓");
        let skipped = EvidenceEntry {
            task: "tensor-pipe".into(),
            disposition: EvidenceDisposition::Skipped,
            note: "worktree setup failed".into(),
        };
        assert_eq!(
            skipped.to_string(),
            "tensor-pipe SKIPPED (worktree setup failed)"
        );

        // A pre-evidence row line still decodes, with the field defaulting to empty.
        let ev = decode(
            r#"{"v":1,"kind":"row","row":{"iter":1,"decision":"keep","note":"n","detail":"d"},"solved":false}"#,
        )
        .expect("old row decodes");
        match ev {
            SessionEvent::Row { row, .. } => {
                assert!(row.evidence.is_empty());
                assert!(row.candidate_md.is_empty());
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn task_output_events_round_trip_with_their_wire_names() {
        let output = SessionEvent::TaskOutput {
            task: "build[3]".into(),
            attempt: 2,
            stream: RawStream::Stderr,
            lines: vec!["warning: unused".into(), "error: boom".into()],
        };
        assert_eq!(
            encode(&output),
            r#"{"v":1,"kind":"task_output","task":"build[3]","attempt":2,"stream":"stderr","lines":["warning: unused","error: boom"]}"#
        );
        assert_round_trips(output);
        let dropped = SessionEvent::TaskOutputDropped {
            task: "build[3]".into(),
            attempt: 2,
            lines: 41,
        };
        assert_eq!(
            encode(&dropped),
            r#"{"v":1,"kind":"task_output_dropped","task":"build[3]","attempt":2,"lines":41}"#
        );
        assert_round_trips(dropped);
    }

    #[test]
    fn a_reader_skips_a_kind_it_does_not_know_and_keeps_reading() {
        let log = [
            r#"{"v":1,"kind":"task_output_v9","task":"t","attempt":1,"chunks":[]}"#,
            r#"{"v":1,"kind":"note","msg":"after"}"#,
        ];
        let decoded: Vec<SessionEvent> = log.iter().filter_map(|line| decode(line)).collect();
        assert!(
            matches!(decoded.as_slice(), [SessionEvent::Note { msg }] if msg == "after"),
            "{decoded:?}"
        );
    }

    #[test]
    fn blank_and_torn_lines_decode_to_none() {
        assert!(decode("").is_none());
        assert!(decode("   ").is_none());
        assert!(decode(r#"{"v":1,"kind":"age"#).is_none());
    }
}
