//! Pack-authored graphs. Workflow invariants and orchestrator capabilities are checked separately.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::plan::ir::block::{every_list, every_task, refuse_blocks};
use crate::plan::ir::error::PlanError;
use crate::plan::ir::scope::placed;
use crate::plan::ir::{
    EngineOp, Join, KEPT_INPUT, Plan, PlanBudget, Stage, Task, TaskKind, TaskName,
};
use crate::plan::param::ParamValue;

/// Names used only by the compatibility template.
const LEGACY_NAMES: [&str; 4] = ["propose", "apply", "measure", "decide"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowType {
    /// The candidate/apply/measure/decision protocol.
    #[default]
    Autoresearch,
    /// An arbitrary capability-admitted DAG.
    Custom,
    /// One pass over the graph, no score, no judge.
    Playbook,
}

impl WorkflowType {
    /// The wire spelling, parsed. `None` for anything else, so a caller can leave the real
    /// diagnostic to whoever owns it.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "autoresearch" => Some(WorkflowType::Autoresearch),
            "custom" => Some(WorkflowType::Custom),
            "playbook" => Some(WorkflowType::Playbook),
            _ => None,
        }
    }

    pub fn capability(self) -> &'static str {
        match self {
            WorkflowType::Autoresearch => "workflow.autoresearch",
            WorkflowType::Custom => "workflow.custom",
            WorkflowType::Playbook => "workflow.playbook",
        }
    }
}

impl EngineOp {
    pub fn capability(self) -> &'static str {
        match self {
            EngineOp::Propose => "engine.propose",
            EngineOp::Apply => "engine.apply",
            EngineOp::Measure => "engine.measure",
            EngineOp::Grade => "engine.grade",
            EngineOp::Decide => "engine.decide",
            EngineOp::MeasureDiff => "engine.measure_diff",
        }
    }
}

/// Capabilities advertised by an engine or outer orchestrator at admission time.
#[derive(Debug, Clone, Default)]
pub struct WorkflowCaps {
    names: BTreeSet<String>,
}

impl WorkflowCaps {
    pub fn new(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            names: names.into_iter().map(Into::into).collect(),
        }
    }

    /// Capabilities implemented by Crucible's repeating autoresearch loop.
    pub fn autoresearch_engine() -> Self {
        Self::new([
            "workflow.autoresearch",
            "engine.propose",
            "engine.apply",
            "engine.measure",
            "engine.grade",
            "engine.decide",
        ])
    }

    /// Capabilities the one-pass playbook lane implements. No engine operations: a playbook has
    /// no scored loop to run them in, and [`WorkflowCfg::validate`] refuses a task naming one.
    pub fn playbook_engine() -> Self {
        Self::new(["workflow.playbook"])
    }

    /// What the engine implements for the lane a workflow declares. Granting the scored loop's
    /// capabilities to every lane would admit a playbook whose type the engine never checked,
    /// and refuse one whose type it did.
    pub fn for_lane(lane: WorkflowType) -> Self {
        match lane {
            WorkflowType::Playbook => Self::playbook_engine(),
            WorkflowType::Autoresearch | WorkflowType::Custom => Self::autoresearch_engine(),
        }
    }

    pub fn with_persistent_sessions(mut self) -> Self {
        self.names.insert("agent.session.persist".to_string());
        self
    }

    fn require(&self, capability: &'static str) -> Result<(), WorkflowError> {
        if self.names.contains(capability) {
            Ok(())
        } else {
            Err(WorkflowError::MissingCapability { capability })
        }
    }
}

/// Everything [`WorkflowCfg::validate`] and [`WorkflowCfg::admit`] can reject. Structural
/// graph errors come through [`PlanError`]; the rest are workflow-shape and capability rules.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum WorkflowError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("workflow requires unavailable orchestrator capability {capability:?}")]
    MissingCapability { capability: &'static str },
    #[error("engine task {task:?} must be required")]
    EngineTaskOptional { task: String },
    #[error("engine task {task:?} cannot run in an isolated worktree")]
    EngineTaskIsolated { task: String },
    #[error("engine task {task:?} must use join = \"all\"")]
    EngineTaskJoin { task: String },
    #[error(
        "task {task:?} is a route or declares when; an autoresearch workflow decides from a \
         frozen measure and accepts neither"
    )]
    RouteInAutoresearch { task: String },
    #[error(
        "workflow result {result:?} is conditional and could settle not taken; rejoin its \
         branches with join = \"passed\" or join = \"settled\" and name that task"
    )]
    ConditionalResult { result: String },
    #[error("engine {op:?} task {task:?} requires source")]
    EngineSourceRequired { op: EngineOp, task: String },
    #[error("engine {op:?} task {task:?} does not accept source")]
    EngineSourceUnexpected { op: EngineOp, task: String },
    #[error("engine task {task:?} names unknown source {source_task:?}")]
    UnknownEngineSource { task: String, source_task: String },
    #[error("engine task source {source_task:?} must be an ancestor of {task:?}")]
    EngineSourceNotAncestor { source_task: String, task: String },
    #[error(
        "engine decide tasks {first:?} and {second:?} share measurement source {source_task:?}; a \
         measurement can be graded once"
    )]
    SharedDecideSource {
        first: String,
        second: String,
        source_task: String,
    },
    #[error("engine grade source {source_task:?} must be an evaluate task")]
    GradeSourceNotEvaluate { source_task: String },
    #[error("engine grade score source {source_task:?} must be required")]
    GradeSourceOptional { source_task: String },
    #[error("engine {op:?} task {task:?} does not accept tiebreak")]
    TiebreakUnexpected { op: EngineOp, task: String },
    #[error("engine grade task {task:?} names unknown tiebreak {tiebreak:?}")]
    UnknownTiebreak { task: String, tiebreak: String },
    #[error("engine grade tiebreak {tiebreak:?} must be an evaluate task")]
    TiebreakNotEvaluate { tiebreak: String },
    #[error("engine grade tiebreak {tiebreak:?} must be an ancestor of {task:?}")]
    TiebreakNotAncestor { tiebreak: String, task: String },
    #[error("custom workflow result {result:?} names an unknown task")]
    UnknownCustomResult { result: String },
    #[error("playbook task {task:?} names engine operation {op:?}: a playbook has no scored loop")]
    PlaybookEngineTask { task: String, op: EngineOp },
    #[error(
        "task {task:?} declares revise, which only a playbook runs; a scored loop already sends \
         a failed candidate back through its next iteration"
    )]
    ReviseOutsidePlaybook { task: String },
    #[error("call task {task:?} is refused in an autoresearch workflow")]
    CallInAutoresearch { task: String },
    #[error(
        "call task {task:?} is in the revise loop of {reviewer:?}; a call dispatches a run of its \
         own and cannot be sent back"
    )]
    CallInReviseLoop { task: String, reviewer: String },
    #[error("call task {task:?} is bound to session {session:?}; a call has no session")]
    CallInSession { task: String, session: String },
    #[error("task {task:?} declares history, which only a playbook launched in a series receives")]
    HistoryOutsidePlaybook { task: String },
    #[error(
        "workflow names history record {record:?}, but only a playbook records history for its \
         launch series"
    )]
    HistoryRecordOutsidePlaybook { record: String },
    #[error("workflow history record {record:?} names an unknown task")]
    UnknownHistoryRecord { record: String },
    #[error(
        "workflow history record {record:?} maps over a list; a run records one task's result, \
         not a fan-out's"
    )]
    MappedHistoryRecord { record: String },
    #[error("engine task {task:?} cannot run in the epilogue (the loop is over)")]
    EngineTaskInEpilogue { task: String },
    #[error("report task {task:?} must run in the epilogue")]
    ReportOutsideEpilogue { task: String },
    #[error("epilogue task name {name:?} is reserved for an input the engine writes")]
    ReservedEpilogueName { name: String },
    #[error(
        "task {task:?} (stage {stage:?}) depends on {dependency:?} (stage {dependency_stage:?}); \
         dependencies cannot cross stages"
    )]
    CrossStageDependency {
        task: String,
        stage: Stage,
        dependency: String,
        dependency_stage: Stage,
    },
    #[error("workflow result {result:?} cannot be an epilogue task")]
    EpilogueResult { result: String },
    #[error("[[workflow.task]] has an empty name")]
    LegacyEmptyName,
    #[error("legacy [[workflow.task]] name {name:?} collides with its compatibility template")]
    LegacyReservedName { name: String },
    #[error("duplicate [[workflow.task]] name {name:?}")]
    LegacyDuplicateName { name: String },
    #[error("legacy [[workflow.task]] {task:?} depends on unknown task {dependency:?}")]
    LegacyUnknownDependency { task: String, dependency: String },
    #[error("fully-authored autoresearch workflow requires result")]
    AutoresearchMissingResult,
    #[error("autoresearch result {result:?} names an unknown task")]
    AutoresearchUnknownResult { result: String },
    #[error("autoresearch result {result:?} must be an engine decide task with source")]
    AutoresearchResultNotDecide { result: String },
    #[error("autoresearch decision {result:?} names unknown measurement source {measurement:?}")]
    AutoresearchUnknownMeasurement { result: String, measurement: String },
    #[error("autoresearch decision source {measurement:?} must be an engine measure or grade task")]
    AutoresearchMeasurementNotEngine { measurement: String },
    #[error("measurement {measurement:?} must be an ancestor of decision {result:?}")]
    MeasurementNotAncestor { measurement: String, result: String },
    #[error("autoresearch measurement {measurement:?} requires an engine apply ancestor")]
    AutoresearchNoApply { measurement: String },
    #[error("autoresearch apply path requires an engine propose ancestor")]
    AutoresearchNoPropose,
    #[error("[workflow] declares both file = {file:?} and inline tasks; it is one or the other")]
    FileAndTasks { file: String },
    #[error("[workflow].file is empty")]
    FileEmpty,
    #[error(
        "[workflow] declares both file = {file:?} and history_record; name the record task in \
         the source's workflow() instead"
    )]
    FileAndHistoryRecord { file: String },
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCfg {
    /// Invariants enforced by the admitting orchestrator.
    #[serde(rename = "type", default)]
    pub workflow_type: WorkflowType,
    /// Result task; absent selects the compatibility splice format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TaskName>,
    /// The task whose result each run records for the runs of its launch series that follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_record: Option<TaskName>,
    /// A workflow source to compile, relative to the manifest directory, instead of inline
    /// tasks. A parameterised graph is a function of its launch arguments, so it cannot be a
    /// committed artifact and must be compiled per run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Set when [`file`] has been compiled into `tasks`, and never read from or written to
    /// TOML. The graph is then absent from the manifest text, so whatever hashes a run has to
    /// hash the graph itself or the hash stops discriminating between two different graphs.
    #[serde(skip)]
    pub resolved_from: Option<String>,
    /// The manifest's top-level edition, never read from or written to the `[workflow]` table. A
    /// compiled source carries the manifest's across.
    #[serde(skip)]
    pub edition: crate::manifest::edition::Edition,
    /// Every declared parameter's value as compilation bound it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, ParamValue>,
    /// Variables of the engine's environment `command` and `evaluate` tasks receive besides the
    /// base. Manifest-only: a compiled source carries the manifest's across.
    #[serde(
        default,
        skip_serializing_if = "crate::host_env::DeclaredEnv::is_empty"
    )]
    pub env: crate::host_env::DeclaredEnv,
    /// The run's MCP servers `command` and `evaluate` tasks reach, by the name the controller
    /// grants each under. Manifest-only: a compiled source carries the manifest's across.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<crucible_contract::agent_servers::ServerName>,
    #[serde(rename = "task", default)]
    pub tasks: Vec<Task>,
}

impl WorkflowCfg {
    /// What the workflow's `command` and `evaluate` tasks receive of the engine's environment
    /// under [`WorkflowCfg::edition`].
    pub fn host_env(&self) -> Result<crate::host_env::HostEnv, crate::host_env::MissingEnv> {
        crate::host_env::HostEnv::resolve(self.edition, "[workflow]", &self.env)
    }

    /// True while the graph is still a path rather than tasks. The manifest is valid in this
    /// state and the graph is validated once [`WorkflowCfg::file`] has been compiled into it.
    pub fn is_unresolved(&self) -> bool {
        self.file.is_some() && self.tasks.is_empty()
    }

    /// True once a named source has been compiled into tasks.
    pub fn resolved_from_file(&self) -> bool {
        self.resolved_from.is_some()
    }

    /// True when the graph carries a task that runs outside the sandbox. An unresolved graph
    /// counts as carrying one: what a source compiles to is not known until it compiles, and
    /// under-disclosing reach is the worse error.
    pub fn runs_host_commands(&self) -> bool {
        self.is_unresolved()
            || every_task(&self.tasks)
                .into_iter()
                .any(|(_, t)| match &t.task {
                    TaskKind::Command { .. } | TaskKind::Evaluate { .. } => true,
                    TaskKind::Block(block) => !block.commands.is_empty(),
                    _ => false,
                })
    }

    /// Validate structure and type-specific invariants, without granting authority.
    pub fn validate(&self) -> Result<(), WorkflowError> {
        self.validate_located().map_err(|boxed| boxed.1)
    }

    pub(crate) fn validate_located(&self) -> Result<(), Box<(Vec<TaskName>, WorkflowError)>> {
        let single = |error: WorkflowError| {
            let tasks = match &error {
                WorkflowError::RouteInAutoresearch { task }
                | WorkflowError::CallInAutoresearch { task }
                | WorkflowError::CallInSession { task, .. }
                | WorkflowError::CallInReviseLoop { task, .. }
                | WorkflowError::ReviseOutsidePlaybook { task }
                | WorkflowError::ReportOutsideEpilogue { task }
                | WorkflowError::EngineTaskOptional { task }
                | WorkflowError::EngineTaskIsolated { task }
                | WorkflowError::EngineTaskJoin { task }
                | WorkflowError::EngineSourceRequired { task, .. }
                | WorkflowError::EngineSourceUnexpected { task, .. } => {
                    vec![TaskName(task.clone())]
                }
                _ => Vec::new(),
            };
            Box::new((tasks, error))
        };
        if let Some(file) = &self.file {
            if file.is_empty() {
                return Err(single(WorkflowError::FileEmpty));
            }
            if !self.tasks.is_empty() {
                return Err(single(WorkflowError::FileAndTasks { file: file.clone() }));
            }
            if self.history_record.is_some() {
                return Err(single(WorkflowError::FileAndHistoryRecord {
                    file: file.clone(),
                }));
            }
            // Nothing to check until it is compiled; the compiled graph validates then.
            return Ok(());
        }

        if self.workflow_type != WorkflowType::Playbook
            && let Err(error) = refuse_blocks(&self.tasks)
        {
            return Err(single(WorkflowError::Plan(error)));
        }

        if self.workflow_type == WorkflowType::Autoresearch
            && let Some(task) = self
                .tasks
                .iter()
                .find(|t| t.when.is_some() || matches!(t.task, TaskKind::Route { .. }))
        {
            return Err(single(WorkflowError::RouteInAutoresearch {
                task: task.name.0.clone(),
            }));
        }

        let is_call = |task: &Task| matches!(task.task, TaskKind::Call { .. });
        if self.workflow_type == WorkflowType::Autoresearch
            && let Some(task) = self.tasks.iter().find(|task| is_call(task))
        {
            return Err(single(WorkflowError::CallInAutoresearch {
                task: task.name.0.clone(),
            }));
        }
        if let Some((path, session)) = every_task(&self.tasks)
            .into_iter()
            .filter(|(_, task)| is_call(task))
            .find_map(|(path, task)| Some((path, task.session.as_ref()?)))
        {
            return Err(single(WorkflowError::CallInSession {
                task: path,
                session: session.clone(),
            }));
        }
        for (prefix, list) in every_list(&self.tasks) {
            for reviewer in list {
                let Some(revise) = &reviewer.revise else {
                    continue;
                };
                if let Some(task) = list.iter().find(|task| {
                    is_call(task)
                        && (task.name == reviewer.name || revise.tasks.contains(&task.name))
                }) {
                    return Err(single(WorkflowError::CallInReviseLoop {
                        task: format!("{prefix}{}", task.name),
                        reviewer: format!("{prefix}{}", reviewer.name),
                    }));
                }
            }
        }

        if self.workflow_type != WorkflowType::Playbook
            && let Some(task) = self.tasks.iter().find(|task| task.revise.is_some())
        {
            return Err(single(WorkflowError::ReviseOutsidePlaybook {
                task: task.name.0.clone(),
            }));
        }
        self.validate_history().map_err(single)?;
        if self.is_legacy_splice() {
            self.validate_stages().map_err(single)?;
            return self.validate_legacy_splice().map_err(single);
        }

        let plan = Plan {
            version: 1,
            reason: None,
            budget: PlanBudget { usd: f64::MAX },
            params: self.params.clone(),
            tasks: self.tasks.clone(),
        };
        plan.validate_located()
            .map_err(|boxed| Box::new((boxed.0, WorkflowError::Plan(boxed.1))))?;
        self.validate_stages().map_err(single)?;
        self.validate_post_plan().map_err(single)
    }

    fn validate_post_plan(&self) -> Result<(), WorkflowError> {
        let tasks: BTreeMap<&TaskName, &Task> =
            self.tasks.iter().map(|task| (&task.name, task)).collect();
        // A measurement source may feed only one decision.
        let mut decided_sources: BTreeMap<&TaskName, &TaskName> = BTreeMap::new();
        for task in &self.tasks {
            if matches!(task.task, TaskKind::Report { .. }) && task.stage != Stage::Epilogue {
                return Err(WorkflowError::ReportOutsideEpilogue {
                    task: task.name.0.clone(),
                });
            }
            if let TaskKind::Engine {
                op,
                source,
                tiebreak,
            } = &task.task
            {
                let name = || task.name.0.clone();
                if !task.required {
                    return Err(WorkflowError::EngineTaskOptional { task: name() });
                }
                if task.isolation.is_some() {
                    return Err(WorkflowError::EngineTaskIsolated { task: name() });
                }
                if task.join != Join::All && *op != EngineOp::Grade {
                    return Err(WorkflowError::EngineTaskJoin { task: name() });
                }
                match (op, source) {
                    (EngineOp::Decide | EngineOp::Grade, None) => {
                        return Err(WorkflowError::EngineSourceRequired {
                            op: *op,
                            task: name(),
                        });
                    }
                    (EngineOp::Decide | EngineOp::Grade, Some(_)) | (_, None) => {}
                    (_, Some(_)) => {
                        return Err(WorkflowError::EngineSourceUnexpected {
                            op: *op,
                            task: name(),
                        });
                    }
                }
                if let Some(source) = source {
                    let Some(source_task) = tasks.get(source) else {
                        return Err(WorkflowError::UnknownEngineSource {
                            task: name(),
                            source_task: source.0.clone(),
                        });
                    };
                    if !is_ancestor(&tasks, source, &task.name) {
                        return Err(WorkflowError::EngineSourceNotAncestor {
                            source_task: source.0.clone(),
                            task: name(),
                        });
                    }
                    if *op == EngineOp::Decide
                        && let Some(first) = decided_sources.insert(source, &task.name)
                    {
                        return Err(WorkflowError::SharedDecideSource {
                            first: first.0.clone(),
                            second: name(),
                            source_task: source.0.clone(),
                        });
                    }
                    if *op == EngineOp::Grade
                        && !matches!(source_task.task, TaskKind::Evaluate { .. })
                    {
                        return Err(WorkflowError::GradeSourceNotEvaluate {
                            source_task: source.0.clone(),
                        });
                    }
                    if *op == EngineOp::Grade && !source_task.required {
                        return Err(WorkflowError::GradeSourceOptional {
                            source_task: source.0.clone(),
                        });
                    }
                }
                if let Some(tiebreak) = tiebreak {
                    if *op != EngineOp::Grade {
                        return Err(WorkflowError::TiebreakUnexpected {
                            op: *op,
                            task: name(),
                        });
                    }
                    let Some(tiebreak_task) = tasks.get(tiebreak) else {
                        return Err(WorkflowError::UnknownTiebreak {
                            task: name(),
                            tiebreak: tiebreak.0.clone(),
                        });
                    };
                    if !matches!(tiebreak_task.task, TaskKind::Evaluate { .. }) {
                        return Err(WorkflowError::TiebreakNotEvaluate {
                            tiebreak: tiebreak.0.clone(),
                        });
                    }
                    // Unlike the score source, the tiebreak may be advisory: a rung that
                    // failed or never ran just leaves the reading without a secondary.
                    if !is_ancestor(&tasks, tiebreak, &task.name) {
                        return Err(WorkflowError::TiebreakNotAncestor {
                            tiebreak: tiebreak.0.clone(),
                            task: name(),
                        });
                    }
                }
            }
        }
        if let Some(nested) = placed(&self.tasks).into_iter().find(|p| {
            p.parent.is_some()
                && matches!(p.task.task, TaskKind::Report { .. })
                && p.task.stage != Stage::Epilogue
        }) {
            return Err(WorkflowError::ReportOutsideEpilogue { task: nested.path });
        }

        if self.workflow_type == WorkflowType::Playbook {
            for (path, task) in every_task(&self.tasks) {
                if let TaskKind::Engine { op, .. } = task.task {
                    return Err(WorkflowError::PlaybookEngineTask { task: path, op });
                }
            }
        }

        if self.workflow_type == WorkflowType::Autoresearch {
            self.validate_autoresearch()?;
        } else if let Some(result) = &self.result {
            if !self.tasks.iter().any(|task| &task.name == result) {
                return Err(WorkflowError::UnknownCustomResult {
                    result: result.0.clone(),
                });
            }
            if crate::plan::ir::may_settle_not_taken(&self.tasks, BTreeSet::new()).contains(result)
            {
                return Err(WorkflowError::ConditionalResult {
                    result: result.0.clone(),
                });
            }
        }
        Ok(())
    }

    /// History belongs to a playbook launched in a series, and a run records one task's result.
    fn validate_history(&self) -> Result<(), WorkflowError> {
        if self.workflow_type != WorkflowType::Playbook {
            if let Some(task) = self.tasks.iter().find(|task| task.history.is_some()) {
                return Err(WorkflowError::HistoryOutsidePlaybook {
                    task: task.name.0.clone(),
                });
            }
            if let Some(record) = &self.history_record {
                return Err(WorkflowError::HistoryRecordOutsidePlaybook {
                    record: record.0.clone(),
                });
            }
        }
        if let Some(record) = &self.history_record {
            let Some(task) = self.tasks.iter().find(|task| &task.name == record) else {
                return Err(WorkflowError::UnknownHistoryRecord {
                    record: record.0.clone(),
                });
            };
            if task.over.is_some() {
                return Err(WorkflowError::MappedHistoryRecord {
                    record: record.0.clone(),
                });
            }
        }
        Ok(())
    }

    pub fn has_interactive_tasks(&self) -> bool {
        every_task(&self.tasks).into_iter().any(|(_, t)| {
            matches!(
                t.task,
                TaskKind::Agent {
                    interactive: true,
                    ..
                } | TaskKind::Agent {
                    keep_open: true,
                    ..
                }
            )
        })
    }

    /// The graph one playbook run executes: these tasks and params, admitted under the playbook
    /// lane, with no budget of its own because the launcher's ceiling replaces it.
    pub fn playbook_plan(&self) -> anyhow::Result<crate::plan::ir::ValidPlan> {
        use anyhow::Context;
        let caps = WorkflowCaps::for_lane(self.workflow_type).with_persistent_sessions();
        self.admit(&caps).context("admitting one-pass playbook")?;
        crate::plan::ir::Plan {
            version: 1,
            reason: None,
            budget: crate::plan::ir::PlanBudget { usd: f64::MAX },
            params: self.params.clone(),
            tasks: self.tasks.clone(),
        }
        .validate()
        .context("building one-pass playbook")
    }

    /// Require orchestrator authority for the workflow and its engine operations.
    pub fn admit(&self, caps: &WorkflowCaps) -> Result<(), WorkflowError> {
        self.validate()?;
        caps.require(self.workflow_type.capability())?;
        for (_, task) in every_task(&self.tasks) {
            if let TaskKind::Engine { op, .. } = task.task {
                caps.require(op.capability())?;
            }
            if task.session.is_some() {
                caps.require("agent.session.persist")?;
            }
        }
        Ok(())
    }

    pub fn is_legacy_splice(&self) -> bool {
        self.workflow_type == WorkflowType::Autoresearch
            && self.result.is_none()
            && self
                .tasks
                .iter()
                .all(|task| !matches!(task.task, TaskKind::Engine { .. }))
    }

    /// Stage rules, shared by both authoring forms. The two stages compile into separate
    /// plans (per-iteration vs. once post-loop), so a dependency cannot cross them, the
    /// loop's engine ops have no post-run meaning, and the decision task must iterate.
    fn validate_stages(&self) -> Result<(), WorkflowError> {
        let stages: BTreeMap<&TaskName, Stage> = self
            .tasks
            .iter()
            .map(|task| (&task.name, task.stage))
            .collect();
        for task in &self.tasks {
            if task.stage == Stage::Epilogue {
                if matches!(task.task, TaskKind::Engine { .. }) {
                    return Err(WorkflowError::EngineTaskInEpilogue {
                        task: task.name.0.clone(),
                    });
                }
                if task.name.0 == KEPT_INPUT || task.name.0 == crate::plan::ir::OUTCOME_INPUT {
                    return Err(WorkflowError::ReservedEpilogueName {
                        name: task.name.0.clone(),
                    });
                }
            }
            for dependency in &task.depends_on {
                // Unknown names default to Iteration here; the legacy splice's implicit
                // "propose" is an iteration task, and the authored path rejects truly
                // unknown dependencies in its plan validation.
                let dependency_stage = stages.get(dependency).copied().unwrap_or_default();
                if dependency_stage != task.stage {
                    return Err(WorkflowError::CrossStageDependency {
                        task: task.name.0.clone(),
                        stage: task.stage,
                        dependency: dependency.0.clone(),
                        dependency_stage,
                    });
                }
            }
        }
        if let Some(result) = &self.result
            && stages.get(result).copied().unwrap_or_default() == Stage::Epilogue
        {
            return Err(WorkflowError::EpilogueResult {
                result: result.0.clone(),
            });
        }
        Ok(())
    }

    fn validate_legacy_splice(&self) -> Result<(), WorkflowError> {
        let mut seen = BTreeSet::new();
        for task in &self.tasks {
            let name = task.name.0.as_str();
            if name.trim().is_empty() {
                return Err(WorkflowError::LegacyEmptyName);
            }
            if LEGACY_NAMES.contains(&name) {
                return Err(WorkflowError::LegacyReservedName {
                    name: name.to_owned(),
                });
            }
            if !seen.insert(name) {
                return Err(WorkflowError::LegacyDuplicateName {
                    name: name.to_owned(),
                });
            }
        }
        for task in &self.tasks {
            for dependency in &task.depends_on {
                let name = dependency.0.as_str();
                if name != "propose" && !seen.contains(name) {
                    return Err(WorkflowError::LegacyUnknownDependency {
                        task: task.name.0.clone(),
                        dependency: name.to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate_autoresearch(&self) -> Result<(), WorkflowError> {
        let result = self
            .result
            .as_ref()
            .ok_or(WorkflowError::AutoresearchMissingResult)?;
        let tasks: BTreeMap<&TaskName, &Task> =
            self.tasks.iter().map(|task| (&task.name, task)).collect();
        let decision =
            tasks
                .get(result)
                .ok_or_else(|| WorkflowError::AutoresearchUnknownResult {
                    result: result.0.clone(),
                })?;
        let TaskKind::Engine {
            op: EngineOp::Decide,
            source: Some(measurement),
            ..
        } = &decision.task
        else {
            return Err(WorkflowError::AutoresearchResultNotDecide {
                result: result.0.clone(),
            });
        };
        let measured = tasks.get(measurement).ok_or_else(|| {
            WorkflowError::AutoresearchUnknownMeasurement {
                result: result.0.clone(),
                measurement: measurement.0.clone(),
            }
        })?;
        if !matches!(
            measured.task,
            TaskKind::Engine {
                op: EngineOp::Measure | EngineOp::Grade,
                ..
            }
        ) {
            return Err(WorkflowError::AutoresearchMeasurementNotEngine {
                measurement: measurement.0.clone(),
            });
        }
        if !is_ancestor(&tasks, measurement, result) {
            return Err(WorkflowError::MeasurementNotAncestor {
                measurement: measurement.0.clone(),
                result: result.0.clone(),
            });
        }

        let applies: Vec<&TaskName> = self
            .tasks
            .iter()
            .filter(|task| {
                matches!(
                    task.task,
                    TaskKind::Engine {
                        op: EngineOp::Apply,
                        ..
                    }
                ) && is_ancestor(&tasks, &task.name, measurement)
            })
            .map(|task| &task.name)
            .collect();
        if applies.is_empty() {
            return Err(WorkflowError::AutoresearchNoApply {
                measurement: measurement.0.clone(),
            });
        }
        let has_proposal = self.tasks.iter().any(|task| {
            matches!(
                task.task,
                TaskKind::Engine {
                    op: EngineOp::Propose,
                    ..
                }
            ) && applies
                .iter()
                .any(|apply| is_ancestor(&tasks, &task.name, apply))
        });
        if !has_proposal {
            return Err(WorkflowError::AutoresearchNoPropose);
        }
        Ok(())
    }

    /// Terminal tasks used by the compatibility splice adapter. Epilogue tasks never
    /// splice, so they are neither sinks nor dependents here.
    pub fn sinks(&self) -> Vec<TaskName> {
        let depended: BTreeSet<&TaskName> = self
            .tasks
            .iter()
            .flat_map(|task| &task.depends_on)
            .collect();
        self.tasks
            .iter()
            .filter(|task| task.stage == Stage::Iteration && !depended.contains(&task.name))
            .map(|task| task.name.clone())
            .collect()
    }

    /// The per-iteration subset: everything not marked `stage = "epilogue"`.
    pub fn iteration_tasks(&self) -> Vec<Task> {
        self.tasks
            .iter()
            .filter(|task| task.stage == Stage::Iteration)
            .cloned()
            .collect()
    }

    /// Run-scoped tasks that fire once post-loop against the final kept candidate.
    pub fn epilogue_tasks(&self) -> Vec<Task> {
        self.tasks
            .iter()
            .filter(|task| task.stage == Stage::Epilogue)
            .cloned()
            .collect()
    }

    pub fn has_epilogue(&self) -> bool {
        self.tasks.iter().any(|task| task.stage == Stage::Epilogue)
    }
}

/// Iterative to remain linear across diamond-shaped DAGs.
fn is_ancestor(tasks: &BTreeMap<&TaskName, &Task>, ancestor: &TaskName, node: &TaskName) -> bool {
    let mut stack = vec![node];
    let mut seen = BTreeSet::new();
    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            continue;
        }
        let Some(task) = tasks.get(current) else {
            continue;
        };
        for dependency in &task.depends_on {
            if dependency == ancestor {
                return true;
            }
            stack.push(dependency);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::plan::workflow::*;

    fn parse(source: &str) -> WorkflowCfg {
        toml::from_str(source).expect("parse workflow")
    }

    const ROUTED: &str = "[[task]]\nname = \"classify\"\nkind = \"command\"\ncommand = \"./classify.sh\"\nemits = [\"area\"]\n\
         [[task]]\nname = \"gate\"\nkind = \"route\"\ndepends_on = [\"classify\"]\ndecider = { kind = \"output\", task = \"classify\" }\n\
         [task.questions.area]\ninstructions = \"Which component?\"\ntype = \"choice\"\ndrop = [\"uncertain\"]\noptions = [{ label = \"scheduler\" }, { label = \"frontend\" }]\n\
         [[task]]\nname = \"fix\"\nkind = \"command\"\ncommand = \"./fix.sh\"\ndepends_on = [\"gate\"]\nwhen = { task = \"gate\", question = \"area\", is = [\"scheduler\"] }\n\
         [[task]]\nname = \"punt\"\nkind = \"command\"\ncommand = \"./punt.sh\"\ndepends_on = [\"gate\"]\nwhen = { task = \"gate\", question = \"area\", is = [\"frontend\"] }\n\
         [[task]]\nname = \"wrap\"\nkind = \"command\"\ncommand = \"./wrap.sh\"\ndepends_on = [\"fix\", \"punt\"]\njoin = \"passed\"\n";

    #[test]
    fn a_routed_playbook_is_admitted_and_a_routed_custom_workflow_validates() {
        parse(&format!("type = \"playbook\"\nresult = \"wrap\"\n{ROUTED}"))
            .admit(&WorkflowCaps::playbook_engine())
            .unwrap();
        parse(&format!("type = \"custom\"\nresult = \"wrap\"\n{ROUTED}"))
            .validate()
            .unwrap();
    }

    #[test]
    fn autoresearch_rejects_a_route_and_a_when() {
        let workflow = parse(&format!("type = \"autoresearch\"\n{ROUTED}"));
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::RouteInAutoresearch {
                task: "gate".into()
            }
        );
    }

    #[test]
    fn a_result_that_could_settle_not_taken_is_rejected() {
        for result in ["fix", "after"] {
            let workflow = parse(&format!(
                "type = \"playbook\"\nresult = \"{result}\"\n{ROUTED}\
                 [[task]]\nname = \"after\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"fix\"]\n"
            ));
            assert_eq!(
                workflow.validate().unwrap_err(),
                WorkflowError::ConditionalResult {
                    result: result.into()
                }
            );
        }
    }

    #[test]
    fn a_result_reaching_a_conditional_task_only_through_optional_is_accepted() {
        let workflow = parse(&format!(
            "type = \"playbook\"\nresult = \"after\"\n{ROUTED}\
             [[task]]\nname = \"after\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"fix\"]\noptional = [\"fix\"]\n"
        ));
        workflow.validate().unwrap();
    }

    #[test]
    fn legacy_splice_remains_valid() {
        let workflow = parse(
            "[[task]]\nname = \"review\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"propose\"]\n",
        );
        workflow.validate().unwrap();
        assert!(workflow.is_legacy_splice());
    }

    #[test]
    fn a_required_gate_joining_all_on_an_advisory_reviewer_is_rejected() {
        let workflow = parse(
            "type = \"custom\"\nresult = \"gate\"\n\
             [[task]]\nname = \"implement\"\nkind = \"command\"\ncommand = \"true\"\n\
             [[task]]\nname = \"review-copy\"\nkind = \"agent\"\nprompt = \"copy\"\ndepends_on = [\"implement\"]\nrequired = false\n\
             [[task]]\nname = \"gate\"\nkind = \"command\"\ncommand = \"./join_gate.sh\"\ndepends_on = [\"review-copy\"]\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::Plan(PlanError::AdvisoryGatesRequired {
                task: "gate".to_owned(),
                dependency: "review-copy".to_owned(),
            })
        );

        let folded = parse(
            "type = \"custom\"\nresult = \"gate\"\n\
             [[task]]\nname = \"implement\"\nkind = \"command\"\ncommand = \"true\"\n\
             [[task]]\nname = \"review-copy\"\nkind = \"agent\"\nprompt = \"copy\"\ndepends_on = [\"implement\"]\nrequired = false\n\
             [[task]]\nname = \"gate\"\nkind = \"command\"\ncommand = \"./join_gate.sh\"\ndepends_on = [\"review-copy\"]\njoin = \"passed\"\n",
        );
        folded.validate().unwrap();
    }

    /// The shipped panel is the shape the rule must not fire on: an advisory copy editor
    /// reaching a required gate through `join = "passed"`.
    #[test]
    fn the_shipped_adversarial_review_panel_still_validates() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crate dir has a parent")
            .join("examples/adversarial-review/crucible.toml");
        let workflow = crate::manifest::Manifest::load(&manifest)
            .unwrap()
            .workflow
            .expect("the panel manifest declares a workflow");
        workflow.validate().unwrap();
        let task = |name: &str| {
            workflow
                .tasks
                .iter()
                .find(|t| t.name.0 == name)
                .unwrap_or_else(|| panic!("{name} is missing from the panel"))
        };
        assert!(!task("review-copy").required);
        assert!(task("gate").required);
        assert_eq!(task("gate").join, Join::Passed);
    }

    #[test]
    fn custom_graph_needs_no_autoresearch_shape() {
        let workflow = parse(
            "type = \"custom\"\nresult = \"publish\"\n[[task]]\nname = \"publish\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        workflow.validate().unwrap();
        workflow
            .admit(&WorkflowCaps::new(["workflow.custom"]))
            .unwrap();
    }

    #[test]
    fn admission_checks_type_and_operation_caps() {
        let workflow = full_autoresearch();
        assert_eq!(
            workflow
                .admit(&WorkflowCaps::new(["workflow.autoresearch"]))
                .unwrap_err(),
            WorkflowError::MissingCapability {
                capability: "engine.propose"
            }
        );
        workflow
            .admit(&WorkflowCaps::autoresearch_engine())
            .unwrap();
    }

    #[test]
    fn persistent_session_is_separately_capability_gated() {
        let workflow = parse(
            "type = \"custom\"\nresult = \"solve\"\n\
             [[task]]\nname = \"solve\"\nkind = \"agent\"\nprompt = \"go\"\nsession = \"solver\"\n",
        );
        assert_eq!(
            workflow
                .admit(&WorkflowCaps::new(["workflow.custom"]))
                .unwrap_err(),
            WorkflowError::MissingCapability {
                capability: "agent.session.persist"
            }
        );
        workflow
            .admit(&WorkflowCaps::new([
                "workflow.custom",
                "agent.session.persist",
            ]))
            .unwrap();
    }

    #[test]
    fn autoresearch_shape_is_semantic_not_name_based() {
        full_autoresearch().validate().unwrap();
    }

    /// A second decision on one measurement finds nothing to grade, mid-run.
    #[test]
    fn two_decisions_may_not_share_one_measurement() {
        let workflow = parse(
            "type = \"autoresearch\"\nresult = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n\
             [[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\ndepends_on = [\"deploy\"]\n\
             [[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"score\"\ndepends_on = [\"score\"]\n\
             [[task]]\nname = \"second-guess\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"score\"\ndepends_on = [\"choose\"]\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::SharedDecideSource {
                first: "choose".to_owned(),
                second: "second-guess".to_owned(),
                source_task: "score".to_owned(),
            }
        );
    }

    /// N diamonds means 2^N paths. `off-path` forces an ancestry question whose answer is
    /// false, since `.any()` short-circuits on a true one and never fans out.
    #[test]
    fn ancestry_does_not_blow_up_on_a_diamond_chain() {
        const DIAMONDS: usize = 26;
        let mut source = String::from("type = \"autoresearch\"\nresult = \"choose\"\n");
        source.push_str("[[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n");
        let mut previous = "invent".to_string();
        for i in 0..DIAMONDS {
            for side in ["l", "r"] {
                source.push_str(&format!(
                    "[[task]]\nname = \"{side}{i}\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"{previous}\"]\n"
                ));
            }
            previous = format!("join{i}");
            source.push_str(&format!(
                "[[task]]\nname = \"{previous}\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"l{i}\", \"r{i}\"]\n"
            ));
        }
        source.push_str(&format!(
            "[[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"{previous}\"]\n"
        ));
        source.push_str("[[task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\ndepends_on = [\"deploy\"]\n");
        source.push_str("[[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"score\"\ndepends_on = [\"score\"]\n");
        source.push_str(
            "[[task]]\nname = \"off-path\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n",
        );
        let workflow = parse(&source);

        let started = std::time::Instant::now();
        workflow.validate().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "ancestry walk took {elapsed:?}; it is re-exploring paths instead of visited nodes"
        );
    }

    #[test]
    fn autoresearch_accepts_a_typed_measurement_subgraph() {
        let workflow = parse(
            "type = \"autoresearch\"\nresult = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n\
             [[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"correctness\"\nkind = \"evaluate\"\ncommand = \"./correctness.sh\"\ndepends_on = [\"deploy\"]\nisolation = \"worktree\"\n\
             [[task]]\nname = \"latency\"\nkind = \"evaluate\"\ncommand = \"./latency.sh\"\ndepends_on = [\"correctness\"]\nisolation = \"worktree\"\nthreshold = 10.0\ndirection = \"lower\"\n\
             [[task]]\nname = \"grade\"\nkind = \"engine\"\nop = \"grade\"\nsource = \"latency\"\ndepends_on = [\"correctness\", \"latency\"]\njoin = \"passed\"\n\
             [[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"grade\"\ndepends_on = [\"grade\"]\n",
        );
        workflow.validate().unwrap();
        workflow
            .admit(&WorkflowCaps::autoresearch_engine())
            .unwrap();
    }

    #[test]
    fn grade_accepts_an_advisory_tiebreak_evaluate_source() {
        let workflow = parse(
            "type = \"autoresearch\"\nresult = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n\
             [[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"correctness\"\nkind = \"evaluate\"\ncommand = \"./correctness.sh\"\ndepends_on = [\"deploy\"]\nisolation = \"worktree\"\n\
             [[task]]\nname = \"latency\"\nkind = \"evaluate\"\ncommand = \"./latency.sh\"\ndepends_on = [\"correctness\"]\nisolation = \"worktree\"\nrequired = false\n\
             [[task]]\nname = \"grade\"\nkind = \"engine\"\nop = \"grade\"\nsource = \"correctness\"\ntiebreak = \"latency\"\ndepends_on = [\"correctness\", \"latency\"]\njoin = \"passed\"\n\
             [[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"grade\"\ndepends_on = [\"grade\"]\n",
        );
        workflow.validate().unwrap();
    }

    #[test]
    fn tiebreak_is_rejected_outside_grade() {
        let mut workflow = full_autoresearch();
        // tiebreak on a decide task is rejected.
        workflow.tasks[3].task = TaskKind::Engine {
            op: EngineOp::Decide,
            source: Some("score".into()),
            tiebreak: Some("score".into()),
        };
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::TiebreakUnexpected {
                op: EngineOp::Decide,
                task: "choose".to_owned(),
            }
        );

        // A tiebreak naming a non-evaluate task is rejected.
        let mut workflow = full_autoresearch();
        workflow.tasks[2].task = TaskKind::Engine {
            op: EngineOp::Measure,
            source: None,
            tiebreak: Some("deploy".into()),
        };
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::TiebreakUnexpected {
                op: EngineOp::Measure,
                task: "score".to_owned(),
            }
        );
    }

    #[test]
    fn grade_tiebreak_must_name_a_known_evaluate_task() {
        let base = "type = \"autoresearch\"\nresult = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n\
             [[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"correctness\"\nkind = \"evaluate\"\ncommand = \"./correctness.sh\"\ndepends_on = [\"deploy\"]\nisolation = \"worktree\"\n\
             [[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"grade\"\ndepends_on = [\"grade\"]\n";
        let unknown = format!(
            "{base}[[task]]\nname = \"grade\"\nkind = \"engine\"\nop = \"grade\"\nsource = \"correctness\"\ntiebreak = \"ghost\"\ndepends_on = [\"correctness\"]\njoin = \"passed\"\n"
        );
        assert_eq!(
            parse(&unknown).validate().unwrap_err(),
            WorkflowError::UnknownTiebreak {
                task: "grade".to_owned(),
                tiebreak: "ghost".to_owned(),
            }
        );

        let not_evaluate = format!(
            "{base}[[task]]\nname = \"grade\"\nkind = \"engine\"\nop = \"grade\"\nsource = \"correctness\"\ntiebreak = \"deploy\"\ndepends_on = [\"correctness\"]\njoin = \"passed\"\n"
        );
        assert_eq!(
            parse(&not_evaluate).validate().unwrap_err(),
            WorkflowError::TiebreakNotEvaluate {
                tiebreak: "deploy".to_owned()
            }
        );
    }

    #[test]
    fn grade_requires_an_evaluation_score_source() {
        let mut workflow = full_autoresearch();
        workflow.tasks[2].task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("deploy".into()),
            tiebreak: None,
        };
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::GradeSourceNotEvaluate {
                source_task: "deploy".to_owned()
            }
        );
    }

    #[test]
    fn epilogue_tasks_split_cleanly_from_the_iteration_graph() {
        let workflow = parse(
            "type = \"autoresearch\"\nresult = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n\
             [[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\ndepends_on = [\"deploy\"]\n\
             [[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"score\"\ndepends_on = [\"score\"]\n\
             [[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\nrequired = false\n",
        );
        workflow.validate().unwrap();
        assert!(workflow.has_epilogue());
        let iteration: Vec<String> = workflow
            .iteration_tasks()
            .into_iter()
            .map(|t| t.name.0)
            .collect();
        assert_eq!(iteration, ["invent", "deploy", "score", "choose"]);
        let epilogue: Vec<String> = workflow
            .epilogue_tasks()
            .into_iter()
            .map(|t| t.name.0)
            .collect();
        assert_eq!(epilogue, ["racecheck"]);
    }

    /// Legacy splice: an epilogue task is neither spliced nor a sink `apply` waits on.
    #[test]
    fn legacy_splice_sinks_exclude_epilogue_tasks() {
        let workflow = parse(
            "[[task]]\nname = \"review\"\nkind = \"command\"\ncommand = \"true\"\n\
             [[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\n",
        );
        workflow.validate().unwrap();
        assert!(workflow.is_legacy_splice());
        assert_eq!(workflow.sinks(), vec![TaskName::from("review")]);
    }

    #[test]
    fn dependencies_cannot_cross_stages() {
        // Epilogue depending on an iteration task: the iteration output is long gone.
        let workflow = parse(
            "[[task]]\nname = \"review\"\nkind = \"command\"\ncommand = \"true\"\n\
             [[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\ndepends_on = [\"review\"]\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::CrossStageDependency {
                task: "racecheck".to_owned(),
                stage: Stage::Epilogue,
                dependency: "review".to_owned(),
                dependency_stage: Stage::Iteration,
            }
        );

        // Iteration depending on an epilogue task would deadlock every iteration.
        let workflow = parse(
            "[[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\n\
             [[task]]\nname = \"review\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"racecheck\"]\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::CrossStageDependency {
                task: "review".to_owned(),
                stage: Stage::Iteration,
                dependency: "racecheck".to_owned(),
                dependency_stage: Stage::Epilogue,
            }
        );

        // The legacy splice's implicit propose dependency is an iteration task too.
        let workflow = parse(
            "[[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\ndepends_on = [\"propose\"]\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::CrossStageDependency {
                task: "racecheck".to_owned(),
                stage: Stage::Epilogue,
                dependency: "propose".to_owned(),
                dependency_stage: Stage::Iteration,
            }
        );
    }

    #[test]
    fn engine_tasks_cannot_be_epilogue() {
        // A leaf: an engine task spliced into the epilogue with a dependency either way is a
        // cross-stage edge, which the plan refuses before the stage rules are reached.
        let workflow = parse(
            "type = \"custom\"\nresult = \"check\"\n\
             [[task]]\nname = \"check\"\nkind = \"evaluate\"\ncommand = \"true\"\n\
             [[task]]\nname = \"grade\"\nkind = \"engine\"\nop = \"grade\"\nsource = \"check\"\nstage = \"epilogue\"\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::EngineTaskInEpilogue {
                task: "grade".to_owned()
            }
        );
    }

    #[test]
    fn epilogue_cannot_be_the_result_or_claim_the_kept_name() {
        let workflow = parse(
            "type = \"custom\"\nresult = \"racecheck\"\n\
             [[task]]\nname = \"solve\"\nkind = \"command\"\ncommand = \"true\"\n\
             [[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::EpilogueResult {
                result: "racecheck".to_owned()
            }
        );

        for reserved in [KEPT_INPUT, crate::plan::ir::OUTCOME_INPUT] {
            let workflow = parse(&format!(
                "[[task]]\nname = \"{reserved}\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\n"
            ));
            assert_eq!(
                workflow.validate().unwrap_err(),
                WorkflowError::ReservedEpilogueName {
                    name: reserved.to_owned()
                }
            );
        }
    }

    #[test]
    fn emits_round_trips_toml_and_does_not_affect_admission() {
        let workflow = parse(
            "type = \"custom\"\nresult = \"check\"\n\
             [[task]]\nname = \"check\"\nkind = \"evaluate\"\ncommand = \"true\"\nemits = [\"score\", \"pass\"]\n",
        );
        workflow.validate().unwrap();
        workflow
            .admit(&WorkflowCaps::new(["workflow.custom"]))
            .unwrap();
        let toml = toml::to_string(&workflow).unwrap();
        assert!(toml.contains("emits = [\"score\", \"pass\"]"), "{toml}");
        let back: WorkflowCfg = toml::from_str(&toml).unwrap();
        assert_eq!(back.tasks[0].emits.names(), ["score", "pass"]);

        // Undeclared emits stays off the wire, keeping existing manifests byte-identical.
        let bare = parse(
            "type = \"custom\"\nresult = \"c\"\n\
             [[task]]\nname = \"c\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        assert!(!toml::to_string(&bare).unwrap().contains("emits"));
    }

    #[test]
    fn typed_emits_round_trip_the_generated_toml() {
        let workflow = parse(
            "type = \"custom\"\nresult = \"check\"\n\
             [[task]]\nname = \"check\"\nkind = \"evaluate\"\ncommand = \"true\"\n\
             emits = { score = \"number\", pass = \"boolean\", tier = [\"high\", \"low\"] }\n",
        );
        workflow.validate().unwrap();
        let toml = toml::to_string(&workflow).unwrap();
        let back: WorkflowCfg = toml::from_str(&toml).unwrap();
        back.validate().unwrap();
        assert_eq!(back.tasks[0].emits, workflow.tasks[0].emits);
        assert_eq!(toml::to_string(&back).unwrap(), toml);
        assert!(
            matches!(
                back.tasks[0].emits.field("tier"),
                crate::plan::ir::Declared::Typed(crucible_contract::emits::FieldType::OneOf(labels))
                    if labels.len() == 2
            ),
            "{toml}"
        );
    }

    fn full_autoresearch() -> WorkflowCfg {
        parse(
            "type = \"autoresearch\"\nresult = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"engine\"\nop = \"propose\"\n\
             [[task]]\nname = \"deploy\"\nkind = \"engine\"\nop = \"apply\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\ndepends_on = [\"deploy\"]\n\
             [[task]]\nname = \"choose\"\nkind = \"engine\"\nop = \"decide\"\nsource = \"score\"\ndepends_on = [\"score\"]\n",
        )
    }

    const HISTORY: &str = "[[task]]\nname = \"look\"\nkind = \"agent\"\nprompt = \"p\"\nhistory = 3\n\
         [[task]]\nname = \"fix\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"look\"]\nhistory = 1\n\
         [[task]]\nname = \"wrap\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\n";

    #[test]
    fn a_playbook_records_one_task_and_its_tasks_read_history() {
        for record in ["fix", "wrap"] {
            let workflow = parse(&format!(
                "type = \"playbook\"\nhistory_record = \"{record}\"\n{HISTORY}"
            ));
            workflow.admit(&WorkflowCaps::playbook_engine()).unwrap();
            assert_eq!(workflow.history_record, Some(record.into()));
            let back: WorkflowCfg = toml::from_str(&toml::to_string(&workflow).unwrap()).unwrap();
            assert_eq!(back.history_record, Some(record.into()));
            assert_eq!(back.tasks[0].history, Some(3));
        }
        let bare = parse(
            "type = \"playbook\"\n[[task]]\nname = \"c\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        let toml = toml::to_string(&bare).unwrap();
        assert!(!toml.contains("history"), "{toml}");
    }

    #[test]
    fn history_outside_a_playbook_is_refused() {
        let custom = parse(&format!("type = \"custom\"\nresult = \"fix\"\n{HISTORY}"));
        assert_eq!(
            custom.validate().unwrap_err(),
            WorkflowError::HistoryOutsidePlaybook {
                task: "look".into()
            }
        );
        let custom = parse(
            "type = \"custom\"\nresult = \"c\"\nhistory_record = \"c\"\n\
             [[task]]\nname = \"c\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        assert_eq!(
            custom.validate().unwrap_err(),
            WorkflowError::HistoryRecordOutsidePlaybook { record: "c".into() }
        );
        let autoresearch = parse(&format!("type = \"autoresearch\"\n{HISTORY}"));
        assert_eq!(
            autoresearch.validate().unwrap_err(),
            WorkflowError::HistoryOutsidePlaybook {
                task: "look".into()
            }
        );
    }

    #[test]
    fn the_record_task_must_exist_and_not_fan_out() {
        let unknown = parse(&format!(
            "type = \"playbook\"\nhistory_record = \"nope\"\n{HISTORY}"
        ));
        assert_eq!(
            unknown.validate().unwrap_err(),
            WorkflowError::UnknownHistoryRecord {
                record: "nope".into()
            }
        );
        let mapped = parse(
            "type = \"playbook\"\nhistory_record = \"each\"\n\
             [[task]]\nname = \"list\"\nkind = \"command\"\ncommand = \"true\"\nemits = [\"items\"]\n\
             [[task]]\nname = \"each\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"list\"]\n\
             over = { task = \"list\", field = \"items\" }\nmax_fanout = 2\n",
        );
        assert_eq!(
            mapped.validate().unwrap_err(),
            WorkflowError::MappedHistoryRecord {
                record: "each".into()
            }
        );
        let from_file =
            parse("type = \"playbook\"\nfile = \"workflow.star\"\nhistory_record = \"a\"\n");
        assert_eq!(
            from_file.validate().unwrap_err(),
            WorkflowError::FileAndHistoryRecord {
                file: "workflow.star".into()
            }
        );
    }

    #[test]
    fn a_history_depth_is_bounded_and_only_agent_command_and_evaluate_read_one() {
        for depth in [0, 31] {
            let workflow = parse(&format!(
                "type = \"playbook\"\n[[task]]\nname = \"c\"\nkind = \"command\"\ncommand = \"true\"\nhistory = {depth}\n"
            ));
            assert_eq!(
                workflow.validate().unwrap_err(),
                WorkflowError::Plan(PlanError::HistoryDepthOutOfRange {
                    task: "c".into(),
                    got: depth
                })
            );
        }
        let route = parse(&format!("type = \"playbook\"\n{ROUTED}").replace(
            "decider = { kind = \"output\", task = \"classify\" }\n",
            "decider = { kind = \"output\", task = \"classify\" }\nhistory = 2\n",
        ));
        assert_eq!(
            route.validate().unwrap_err(),
            WorkflowError::Plan(PlanError::HistoryOnUnsupportedTask {
                task: "gate".into(),
                kind: "route"
            })
        );
        let reserved = parse(
            "type = \"playbook\"\n\
             [[task]]\nname = \"history\"\nkind = \"command\"\ncommand = \"true\"\n\
             [[task]]\nname = \"after\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"history\"]\n",
        );
        assert_eq!(
            reserved.validate().unwrap_err(),
            WorkflowError::Plan(PlanError::ReservedDependencyName {
                task: "after".into(),
                dependency: "history".into()
            })
        );
    }

    const BLOCKED: &str = "[[task]]\nname = \"search\"\nkind = \"block\"\n\
         [[task.task]]\nname = \"talk\"\nkind = \"agent\"\nprompt = \"go\"\nkeep_open = true\n";

    #[test]
    fn only_a_playbook_runs_blocks() {
        for kind in ["custom", "autoresearch"] {
            assert!(
                matches!(
                    parse(&format!("type = \"{kind}\"\n{BLOCKED}")).validate(),
                    Err(WorkflowError::Plan(PlanError::BlockOutsidePlaybook { ref task })) if task == "search"
                ),
                "{kind}"
            );
        }
        parse(&format!("type = \"playbook\"\n{BLOCKED}"))
            .admit(&WorkflowCaps::playbook_engine())
            .unwrap();
    }

    #[test]
    fn lane_rules_reach_tasks_inside_blocks() {
        let playbook = parse(&format!("type = \"playbook\"\n{BLOCKED}"));
        assert!(playbook.has_interactive_tasks());
        assert!(!playbook.runs_host_commands());
        let nested_command = parse(
            "type = \"playbook\"\n[[task]]\nname = \"search\"\nkind = \"block\"\n\
             [[task.task]]\nname = \"x\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        assert!(nested_command.runs_host_commands());
        let expanding = parse(
            "type = \"playbook\"\n[[task]]\nname = \"plan\"\nkind = \"command\"\ncommand = \"true\"\nemits = { body = \"object\" }\n\
             [[task]]\nname = \"run\"\nkind = \"block\"\ndepends_on = [\"plan\"]\nexpand = { task = \"plan\", field = \"body\" }\n\
             result = \"verdict\"\nemits = [\"ok\"]\ncommands = [\"make\"]\n",
        );
        expanding.validate().unwrap();
        assert!(
            every_task(&expanding.tasks)
                .iter()
                .any(|(_, t)| matches!(&t.task, TaskKind::Block(b) if !b.commands.is_empty()))
        );
        assert!(expanding.runs_host_commands());
        let engine = parse(
            "type = \"playbook\"\n[[task]]\nname = \"search\"\nkind = \"block\"\n\
             [[task.task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\n",
        );
        assert!(matches!(
            engine.validate(),
            Err(WorkflowError::PlaybookEngineTask { ref task, op: EngineOp::Measure }) if task == "search/score"
        ));
    }

    #[test]
    fn a_report_outside_the_epilogue_is_refused_in_task_order() {
        let flat = parse(
            "type = \"custom\"\nresult = \"check\"\n\
             [[task]]\nname = \"check\"\nkind = \"evaluate\"\ncommand = \"true\"\n\
             [[task]]\nname = \"grade\"\nkind = \"engine\"\nop = \"grade\"\nsource = \"check\"\ndepends_on = [\"check\"]\nrequired = false\n\
             [[task]]\nname = \"card\"\nkind = \"report\"\ntemplate = \"done\"\ndestination = { slack = {} }\n",
        );
        assert_eq!(
            flat.validate().unwrap_err(),
            WorkflowError::EngineTaskOptional {
                task: "grade".into()
            },
            "the earlier task's error wins"
        );
        let nested = parse(
            "type = \"playbook\"\n[[task]]\nname = \"search\"\nkind = \"block\"\n\
             [[task.task]]\nname = \"card\"\nkind = \"report\"\ntemplate = \"done\"\ndestination = { slack = {} }\n",
        );
        assert_eq!(
            nested.validate().unwrap_err(),
            WorkflowError::ReportOutsideEpilogue {
                task: "search/card".into()
            }
        );
    }
}
