//! Pack-authored graphs. Workflow invariants and orchestrator capabilities are checked separately.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::plan::ir::block::every_task;
use crate::plan::ir::error::PlanError;
use crate::plan::ir::scope::{lists_of, placed};
use crate::plan::ir::{KEPT_INPUT, Plan, PlanBudget, Stage, Task, TaskKind, TaskName};
use crate::plan::param::ParamValue;

const PLAYBOOK: &str = "playbook";

#[derive(Debug, thiserror::Error)]
#[error(
    "workflow type {0:?} is gone; every workflow is a playbook, so drop `type` or set it to \"playbook\""
)]
pub struct NotAPlaybook(pub String);

pub fn playbook_only<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    let declared = String::deserialize(d)?;
    if declared == PLAYBOOK {
        Ok(())
    } else {
        Err(serde::de::Error::custom(NotAPlaybook(declared)))
    }
}

fn write_playbook<S: serde::Serializer>(_: &(), s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(PLAYBOOK)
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

    /// Capabilities the one-pass playbook lane implements. No engine operations: a playbook has
    /// no scored loop to run them in, and [`WorkflowCfg::validate`] refuses a task naming one.
    pub fn playbook_engine() -> Self {
        Self::new(["workflow.playbook"])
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
    #[error(
        "workflow result {result:?} is conditional and could settle not taken; rejoin its \
         branches with join = \"passed\" or join = \"settled\" and name that task"
    )]
    ConditionalResult { result: String },
    #[error("workflow result {result:?} names an unknown task")]
    UnknownResult { result: String },
    #[error(
        "call task {task:?} is in the revise loop of {reviewer:?}; a call dispatches a run of its \
         own and cannot be sent back"
    )]
    CallInReviseLoop { task: String, reviewer: String },
    #[error("call task {task:?} is bound to session {session:?}; a call has no session")]
    CallInSession { task: String, session: String },
    #[error("workflow history record {record:?} names an unknown task")]
    UnknownHistoryRecord { record: String },
    #[error(
        "workflow history record {record:?} maps over a list; a run records one task's result, \
         not a fan-out's"
    )]
    MappedHistoryRecord { record: String },
    #[error("report task {task:?} must run in the epilogue")]
    ReportOutsideEpilogue { task: String },
    #[error("epilogue task name {name:?} is reserved for an input the engine writes")]
    ReservedEpilogueName { name: String },
    #[error("workflow result {result:?} cannot be an epilogue task")]
    EpilogueResult { result: String },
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
    #[serde(
        rename = "type",
        default,
        deserialize_with = "playbook_only",
        serialize_with = "write_playbook"
    )]
    pub declared_type: (),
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
            || every_task(&self.tasks).into_iter().any(|(_, t)| {
                matches!(t.task, TaskKind::Command { .. } | TaskKind::Evaluate { .. })
            })
    }

    /// Validate structure and type-specific invariants, without granting authority.
    pub fn validate(&self) -> Result<(), WorkflowError> {
        self.validate_located().map_err(|boxed| boxed.1)
    }

    pub(crate) fn validate_located(&self) -> Result<(), Box<(Vec<TaskName>, WorkflowError)>> {
        let single = |error: WorkflowError| {
            let tasks = match &error {
                WorkflowError::CallInSession { task, .. }
                | WorkflowError::CallInReviseLoop { task, .. }
                | WorkflowError::ReportOutsideEpilogue { task } => {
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

        let is_call = |task: &Task| matches!(task.task, TaskKind::Call { .. });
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
        for level in lists_of(&self.tasks) {
            for reviewer in level.list {
                let Some(revise) = &reviewer.revise else {
                    continue;
                };
                if let Some(task) = level.list.iter().find(|task| {
                    is_call(task)
                        && (task.name == reviewer.name || revise.tasks.contains(&task.name))
                }) {
                    return Err(single(WorkflowError::CallInReviseLoop {
                        task: level.path(&task.name),
                        reviewer: level.path(&reviewer.name),
                    }));
                }
            }
        }

        self.validate_history().map_err(single)?;

        let plan = Plan {
            version: crate::plan::ir::input_graph::version(&self.tasks),
            reason: None,
            budget: PlanBudget { usd: f64::MAX },
            params: self.params.clone(),
            tasks: self.tasks.clone(),
        };
        plan.validate_located()
            .map_err(|boxed| Box::new((boxed.0, WorkflowError::Plan(boxed.1))))?;
        self.validate_epilogue().map_err(single)?;
        self.validate_post_plan().map_err(single)
    }

    fn validate_post_plan(&self) -> Result<(), WorkflowError> {
        for task in &self.tasks {
            if matches!(task.task, TaskKind::Report { .. }) && task.stage != Stage::Epilogue {
                return Err(WorkflowError::ReportOutsideEpilogue {
                    task: task.name.0.clone(),
                });
            }
        }
        if let Some(nested) = placed(&self.tasks).into_iter().find(|p| {
            p.parent.is_some()
                && matches!(p.task.task, TaskKind::Report { .. })
                && p.task.stage != Stage::Epilogue
        }) {
            return Err(WorkflowError::ReportOutsideEpilogue { task: nested.path });
        }

        if let Some(result) = &self.result {
            if !self.tasks.iter().any(|task| &task.name == result) {
                return Err(WorkflowError::UnknownResult {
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

    pub fn playbook_plan(&self) -> anyhow::Result<crate::plan::ir::ValidPlan> {
        use anyhow::Context;
        let caps = WorkflowCaps::playbook_engine().with_persistent_sessions();
        self.admit(&caps).context("admitting one-pass playbook")?;
        crate::plan::ir::Plan {
            version: crate::plan::ir::input_graph::version(&self.tasks),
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
        caps.require("workflow.playbook")?;
        for (_, task) in every_task(&self.tasks) {
            if task.session.is_some() {
                caps.require("agent.session.persist")?;
            }
        }
        Ok(())
    }

    fn validate_epilogue(&self) -> Result<(), WorkflowError> {
        let stages: BTreeMap<&TaskName, Stage> = self
            .tasks
            .iter()
            .map(|task| (&task.name, task.stage))
            .collect();
        for task in &self.tasks {
            if task.stage == Stage::Epilogue
                && (task.name.0 == KEPT_INPUT || task.name.0 == crate::plan::ir::OUTCOME_INPUT)
            {
                return Err(WorkflowError::ReservedEpilogueName {
                    name: task.name.0.clone(),
                });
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
    fn a_routed_playbook_is_admitted() {
        parse(&format!("type = \"playbook\"\nresult = \"wrap\"\n{ROUTED}"))
            .admit(&WorkflowCaps::playbook_engine())
            .unwrap();
        parse(&format!("result = \"wrap\"\n{ROUTED}"))
            .admit(&WorkflowCaps::playbook_engine())
            .unwrap();
    }

    #[test]
    fn a_retired_workflow_type_is_refused_and_playbook_round_trips() {
        for retired in ["autoresearch", "custom"] {
            let error = toml::from_str::<WorkflowCfg>(&format!("type = \"{retired}\"\n{ROUTED}"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("workflow type \"{retired}\" is gone")),
                "{error}"
            );
        }
        let toml = toml::to_string(&parse(&format!("result = \"wrap\"\n{ROUTED}"))).unwrap();
        assert!(toml.starts_with("type = \"playbook\"\n"), "{toml}");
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
    fn a_required_gate_joining_all_on_an_advisory_reviewer_is_rejected() {
        let workflow = parse(
            "type = \"playbook\"\nresult = \"gate\"\n\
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
            "type = \"playbook\"\nresult = \"gate\"\n\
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
        assert_eq!(task("gate").join, crate::plan::ir::Join::Passed);
    }

    #[test]
    fn admission_requires_the_playbook_capability() {
        let workflow = parse(
            "result = \"publish\"\n[[task]]\nname = \"publish\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        assert_eq!(
            workflow
                .admit(&WorkflowCaps::new(Vec::<String>::new()))
                .unwrap_err(),
            WorkflowError::MissingCapability {
                capability: "workflow.playbook"
            }
        );
        workflow.admit(&WorkflowCaps::playbook_engine()).unwrap();
    }

    #[test]
    fn persistent_session_is_separately_capability_gated() {
        let workflow = parse(
            "type = \"playbook\"\nresult = \"solve\"\n\
             [[task]]\nname = \"solve\"\nkind = \"agent\"\nprompt = \"go\"\nsession = \"solver\"\n",
        );
        assert_eq!(
            workflow
                .admit(&WorkflowCaps::new(["workflow.playbook"]))
                .unwrap_err(),
            WorkflowError::MissingCapability {
                capability: "agent.session.persist"
            }
        );
        workflow
            .admit(&WorkflowCaps::new([
                "workflow.playbook",
                "agent.session.persist",
            ]))
            .unwrap();
    }

    #[test]
    fn epilogue_tasks_split_cleanly_from_the_iteration_graph() {
        let workflow = parse(
            "result = \"choose\"\n\
             [[task]]\nname = \"invent\"\nkind = \"agent\"\nprompt = \"go\"\n\
             [[task]]\nname = \"choose\"\nkind = \"evaluate\"\ncommand = \"true\"\ndepends_on = [\"invent\"]\n\
             [[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\nrequired = false\n",
        );
        workflow.validate().unwrap();
        assert!(workflow.has_epilogue());
        let epilogue: Vec<String> = workflow
            .epilogue_tasks()
            .into_iter()
            .map(|t| t.name.0)
            .collect();
        assert_eq!(epilogue, ["racecheck"]);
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
            WorkflowError::Plan(PlanError::CrossStageDependency {
                task: "racecheck".to_owned(),
                stage: Stage::Epilogue,
                dependency: "review".to_owned(),
                dependency_stage: Stage::Iteration,
            })
        );

        // Iteration depending on an epilogue task would deadlock every iteration.
        let workflow = parse(
            "[[task]]\nname = \"racecheck\"\nkind = \"command\"\ncommand = \"true\"\nstage = \"epilogue\"\n\
             [[task]]\nname = \"review\"\nkind = \"command\"\ncommand = \"true\"\ndepends_on = [\"racecheck\"]\n",
        );
        assert_eq!(
            workflow.validate().unwrap_err(),
            WorkflowError::Plan(PlanError::CrossStageDependency {
                task: "review".to_owned(),
                stage: Stage::Iteration,
                dependency: "racecheck".to_owned(),
                dependency_stage: Stage::Epilogue,
            })
        );
    }

    #[test]
    fn epilogue_cannot_be_the_result_or_claim_the_kept_name() {
        let workflow = parse(
            "type = \"playbook\"\nresult = \"racecheck\"\n\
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
            "type = \"playbook\"\nresult = \"check\"\n\
             [[task]]\nname = \"check\"\nkind = \"evaluate\"\ncommand = \"true\"\nemits = [\"score\", \"pass\"]\n",
        );
        workflow.validate().unwrap();
        workflow
            .admit(&WorkflowCaps::new(["workflow.playbook"]))
            .unwrap();
        let toml = toml::to_string(&workflow).unwrap();
        assert!(toml.contains("emits = [\"score\", \"pass\"]"), "{toml}");
        let back: WorkflowCfg = toml::from_str(&toml).unwrap();
        assert_eq!(back.tasks[0].emits.names(), ["score", "pass"]);

        // Undeclared emits stays off the wire, keeping existing manifests byte-identical.
        let bare = parse(
            "type = \"playbook\"\nresult = \"c\"\n\
             [[task]]\nname = \"c\"\nkind = \"command\"\ncommand = \"true\"\n",
        );
        assert!(!toml::to_string(&bare).unwrap().contains("emits"));
    }

    #[test]
    fn typed_emits_round_trip_the_generated_toml() {
        let workflow = parse(
            "type = \"playbook\"\nresult = \"check\"\n\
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
    fn a_playbook_runs_blocks() {
        parse(&format!("type = \"playbook\"\n{BLOCKED}"))
            .admit(&WorkflowCaps::playbook_engine())
            .unwrap();
    }

    #[test]
    fn a_report_outside_the_epilogue_is_refused_in_task_order() {
        let flat = parse(
            "type = \"playbook\"\nresult = \"check\"\n\
             [[task]]\nname = \"check\"\nkind = \"evaluate\"\ncommand = \"true\"\n\
             [[task]]\nname = \"first\"\nkind = \"report\"\ntemplate = \"done\"\ndestination = { slack = {} }\n\
             [[task]]\nname = \"second\"\nkind = \"report\"\ntemplate = \"done\"\ndestination = { slack = {} }\n",
        );
        assert_eq!(
            flat.validate().unwrap_err(),
            WorkflowError::ReportOutsideEpilogue {
                task: "first".into()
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
