//! Tasks, blocks, and plans.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use anyhow::{Context, Result};
use crucible_contract::decision::{CompiledQuestion, Label, QuestionId};
use crucible_contract::emits::{DeclaredFile, FieldType};
use serde::{Deserialize, Serialize};

use crate::crucible::Direction;
use crate::duration::TaskTimeout;
use crate::knobs::{Harness, ReasoningEffort};
use crate::plan::ir::over::Over;
use crate::plan::ir::predicate::{FieldPredicate, Predicate};
use crate::plan::ir::types::{
    Binding, Decider, Declared, Emits, Isolation, Join, ModelAsk, NEEDS_ANY, OutputField,
    OutputRef, PlanBudget, ReportDestination, Revise, Stage, TaskName,
};
use crate::plan::param::ParamValue;

/// What a block runs: its body, its handlers, and how often the body runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Block {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task: Vec<Task>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catch: Vec<Task>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ensure: Vec<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TaskName>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exports: BTreeMap<OutputField, OutputRef>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub looping: Option<Loop>,
}

/// A loop's condition and optional bounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loop {
    pub again: FieldPredicate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<TaskTimeout>,
}

/// Which of a block's lists holds a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Task,
    Catch,
    Ensure,
}

impl Section {
    pub fn as_str(self) -> &'static str {
        match self {
            Section::Task => "task",
            Section::Catch => "catch",
            Section::Ensure => "ensure",
        }
    }
}

impl Block {
    pub fn list(&self, section: Section) -> &[Task] {
        match section {
            Section::Task => &self.task,
            Section::Catch => &self.catch,
            Section::Ensure => &self.ensure,
        }
    }

    pub fn lists(&self) -> [(Section, &[Task]); 3] {
        [Section::Task, Section::Catch, Section::Ensure].map(|s| (s, self.list(s)))
    }

    pub(crate) fn lists_mut(&mut self) -> [&mut Vec<Task>; 3] {
        [&mut self.task, &mut self.catch, &mut self.ensure]
    }

    pub fn members(&self) -> impl Iterator<Item = &Task> {
        self.task.iter().chain(&self.catch).chain(&self.ensure)
    }

    pub fn result_task(&self) -> Option<&Task> {
        let result = self.result.as_ref()?;
        self.task.iter().find(|t| &t.name == result)
    }

    pub fn spends(&self) -> bool {
        self.members().any(|t| t.task.spends())
    }
}

/// What a task *is*. The executor owns advancement; agents only ever run inside `Agent` tasks.
///
/// Internally tagged so TOML and JSON authoring read naturally:
/// `kind = "agent"` / `kind = "command"` / `kind = "top_k"`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskKind {
    /// An agent turn. Harness, model family, effort, and sandbox are per-task knobs: the
    /// openshell heterogeneity axis. `None` inherits the manifest's `[agent]` defaults; `sandbox`
    /// names an `[agent.sandbox.<name>]`.
    Agent {
        prompt: String,
        #[serde(default, deserialize_with = "crate::manifest::launch::harness_knob")]
        harness: Option<Harness>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default, deserialize_with = "crate::manifest::launch::effort_knob")]
        effort: Option<ReasoningEffort>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        interactive: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_open: bool,
    },
    /// A plan-authored command. Trusted scripts require frozen manifest injects.
    Command {
        command: crucible_contract::command::CommandSpec,
    },
    /// A command whose final JSON object is graded by `pass` or a threshold.
    Evaluate {
        command: crucible_contract::command::CommandSpec,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::plan::ir::types::number::optional"
        )]
        threshold: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<Direction>,
    },
    /// Engine-owned publication of the bounded run report. The template is pack-authored at
    /// compile time; its context remains the fixed typed report contract.
    Report {
        destination: ReportDestination,
        template: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<TaskName>,
        /// A declared field of `result` whose value picks the card accent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        severity_field: Option<OutputField>,
    },
    /// Engine-builtin deterministic fold: keep the k best upstream outputs by `score`.
    TopK {
        k: u32,
        direction: Direction,
    },
    /// Engine-owned call to a decision model; the output is one typed answer per question.
    Route {
        questions: BTreeMap<QuestionId, CompiledQuestion>,
        decider: Decider,
    },
    Call {
        alias: crucible_contract::calls::CallAlias,
        target: crucible_contract::calls::CallKind,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        bindings: BTreeMap<String, Binding>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<crucible_contract::calls::CallBudget>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        interface_digest: String,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        file_params: BTreeSet<String>,
    },
    Block(Block),
}

impl TaskKind {
    /// Stable wire label for the kind (`SessionEvent::TaskResult.task_kind`, UI classes).
    pub fn label(&self) -> &'static str {
        match self {
            TaskKind::Agent { .. } => "agent",
            TaskKind::Command { .. } => "command",
            TaskKind::Evaluate { .. } => "evaluate",
            TaskKind::Report { .. } => "report",
            TaskKind::TopK { .. } => "top_k",
            TaskKind::Route { .. } => "route",
            TaskKind::Call { .. } => "call",
            TaskKind::Block(_) => crucible_contract::path::BLOCK_KIND,
        }
    }

    /// Whether an attempt of this kind asks a model, and so draws on the run's cost ceiling.
    /// Whether a passing result of this kind may end a playbook run early: a command or evaluate
    /// task may, a model's output may not.
    pub fn may_complete_early(&self) -> bool {
        matches!(self, TaskKind::Command { .. } | TaskKind::Evaluate { .. })
    }

    pub fn spends(&self) -> bool {
        match self {
            TaskKind::Agent { .. }
            | TaskKind::Route {
                decider: Decider::Model { .. },
                ..
            } => true,
            TaskKind::Block(block) => block.spends(),
            TaskKind::Command { .. }
            | TaskKind::Evaluate { .. }
            | TaskKind::Report { .. }
            | TaskKind::TopK { .. }
            | TaskKind::Call { .. }
            | TaskKind::Route {
                decider: Decider::Output { .. } | Decider::Human { .. },
                ..
            } => false,
        }
    }

    /// What this task asks a model for, if it asks one. Agrees with [`TaskKind::spends`].
    /// A block asks nothing itself and spends through the tasks it holds.
    pub fn model_ask(&self) -> Option<ModelAsk> {
        match self {
            TaskKind::Agent { .. } => Some(ModelAsk::AgentTurn),
            TaskKind::Route {
                decider: Decider::Model { .. },
                ..
            } => Some(ModelAsk::DecisionRoute),
            _ => None,
        }
    }
}

fn default_needs() -> String {
    NEEDS_ANY.to_string()
}

fn default_required() -> bool {
    true
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One unit of work in a plan. Always "task", never node/stage/step/rung.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub name: TaskName,
    #[serde(flatten)]
    pub task: TaskKind,
    #[serde(default)]
    pub depends_on: Vec<TaskName>,
    #[serde(
        default,
        skip_serializing_if = "crate::plan::ir::inputs::InputDelivery::is_legacy"
    )]
    pub inputs: crate::plan::ir::inputs::InputDelivery,
    #[serde(skip)]
    pub bounded_outputs: bool,
    /// The worktree of the block execution this task runs in, keyed by that execution's path;
    /// set by the executor, never authored.
    #[serde(skip)]
    pub block_worktree: Option<String>,
    /// Durable logical session; shared names must be dependency-ordered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Substrate capability this task needs; `"any"` runs everywhere.
    #[serde(default = "default_needs")]
    pub needs: String,
    /// Required tasks gate plan validity; advisory failures block dependents only.
    #[serde(default = "default_required")]
    pub required: bool,
    /// Isolated execution (see [`Isolation`]); absent = run in the shared workspace.
    #[serde(default)]
    pub isolation: Option<Isolation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<crucible_contract::execution::Execution>,
    /// Dependency-join semantics (see [`Join`]).
    #[serde(default)]
    pub join: Join,
    /// Loop scheduling (see [`Stage`]): epilogue tasks leave the per-iteration graph and
    /// run once post-loop against the kept best.
    #[serde(default, skip_serializing_if = "Stage::is_iteration")]
    pub stage: Stage,
    /// Fields the task's JSON output promises to include, optionally typed. Presence and type
    /// are checked at runtime; consumer contracts (`top_k`, grade sources, output-decided
    /// routes, `over`) at validation. Empty = undeclared.
    #[serde(default, skip_serializing_if = "Emits::is_empty")]
    pub emits: Emits,
    /// Workspace-relative paths this task's output includes as files, each with the schema its
    /// JSON content must satisfy when one is declared. A declared file is part of the task's
    /// output, not part of the workspace state that isolation discards, so a dependent receives
    /// it either way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub emits_files: Vec<DeclaredFile>,
    /// An upstream list this task runs once per element of. The task is one node in the graph
    /// however many elements arrive, so the graph stays renderable before any spend; only the
    /// number of instances is decided at run time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<Over>,
    /// The most instances `over` may produce. Required alongside it and never defaulted: an
    /// author who has not said how wide their fan-out gets has not thought about it, and a
    /// discovery task that returns more than expected should fail loudly rather than fan out to
    /// whatever a global default happened to be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fanout: Option<u32>,
    /// Object fields of unmapped dependencies each instance receives narrowed to its own entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keyed: Vec<OutputRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Predicate>,
    /// Dependencies that satisfy an `all` join by settling not taken. Such a dependency gives the
    /// task no input entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional: Vec<TaskName>,
    /// Sends a failing verdict back to a dependency (see [`Revise`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revise: Option<Revise>,
    /// How long one attempt may run before its runner kills it and it settles failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TaskTimeout>,
    /// How many earlier runs of the launch series this task reads under [`HISTORY_INPUT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<u32>,
    /// How many times an agent task's session is resumed to fix a passing attempt whose output
    /// breaks its declared emits or files, within the attempt's deadline. Zero for none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub repair: u32,
    /// The plan parameters this command, evaluate, or call task reads at run time. The task's
    /// dispatched `params` input holds only these, and its definition digest covers only
    /// these. A runtime reader that declares no reads (`params = []`) holds none and covers
    /// none; a reader that declares nothing at all holds every parameter and covers every
    /// parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<BTreeSet<String>>,
}

impl Task {
    /// Whether the runner hands this task a worktree of its own rather than the shared
    /// workspace: a private clone for this task, or its block execution's.
    pub fn in_prepared_worktree(&self) -> bool {
        self.isolation == Some(crate::plan::ir::types::Isolation::Worktree)
            || self.block_worktree.is_some()
    }

    pub fn block(&self) -> Option<&Block> {
        match &self.task {
            TaskKind::Block(block) => Some(block),
            _ => None,
        }
    }

    pub fn effective_emits(&self) -> Option<Emits> {
        match &self.task {
            TaskKind::Route { questions, .. } => Some(Emits::Typed(
                questions
                    .iter()
                    .map(|(id, question)| {
                        let ty = if question.pick_source().is_some() {
                            FieldType::List
                        } else {
                            FieldType::Object
                        };
                        (OutputField(id.to_string()), ty)
                    })
                    .collect(),
            )),
            TaskKind::Block(block) if !block.exports.is_empty() => Some(Emits::Typed(
                block
                    .exports
                    .keys()
                    .filter_map(|field| match self.output_field(&field.0)? {
                        Declared::Typed(ty) => Some((field.clone(), ty.clone())),
                        _ => None,
                    })
                    .collect(),
            )),
            TaskKind::Block(block) => {
                let result = block.result_task()?;
                if result.over.is_some() {
                    None
                } else {
                    result.effective_emits()
                }
            }
            _ => Some(self.emits.clone()),
        }
    }

    pub fn output_field(&self, field: &str) -> Option<Declared<'_>> {
        match &self.task {
            TaskKind::Route { questions, .. } => Some(
                questions
                    .iter()
                    .find(|(id, _)| id.as_str() == field)
                    .map_or(Declared::Omitted, |(_, question)| {
                        Declared::Typed(if question.pick_source().is_some() {
                            &FieldType::List
                        } else {
                            &FieldType::Object
                        })
                    }),
            ),
            TaskKind::Block(block) if !block.exports.is_empty() => {
                let Some(reference) = block.exports.get(&OutputField(field.to_owned())) else {
                    return Some(Declared::Omitted);
                };
                block
                    .task
                    .iter()
                    .find(|t| t.name == reference.task)?
                    .output_field(&reference.field.0)
            }
            TaskKind::Block(block) => {
                let result = block.result_task()?;
                if result.over.is_some() {
                    Some(Declared::Omitted)
                } else {
                    result.output_field(field)
                }
            }
            _ => Some(self.emits.field(field)),
        }
    }

    pub fn effective_files(&self) -> &[DeclaredFile] {
        match &self.task {
            TaskKind::Block(block) => block
                .result_task()
                .map_or(&[][..], |result| result.effective_files()),
            _ => &self.emits_files,
        }
    }
}

/// Whether two tasks map over the same producer field, so their instances pair by item key.
pub fn aligned(a: &Task, b: &Task) -> bool {
    matches!((&a.over, &b.over), (Some(Over::Ref(x)), Some(Over::Ref(y))) if x == y)
}

/// Whether `route` is a mapped output-decided route whose source is not aligned with it, so each
/// element's answer is read out of an object keyed by element rather than a label field.
pub(crate) fn reads_keyed_source<'a>(
    route: &Task,
    lookup: impl Fn(&TaskName) -> Option<&'a Task>,
) -> bool {
    let TaskKind::Route {
        decider: Decider::Output { task: source },
        ..
    } = &route.task
    else {
        return false;
    };
    route.over.is_some() && lookup(source).is_some_and(|source| !aligned(route, source))
}

/// Tasks that carry a `when`, or reach one through `all` joins on dependencies not declared
/// optional.
pub(crate) fn may_settle_not_taken<'a>(
    tasks: &'a [Task],
    mut conditional: BTreeSet<&'a TaskName>,
) -> BTreeSet<&'a TaskName> {
    conditional.extend(tasks.iter().filter(|t| t.when.is_some()).map(|t| &t.name));
    loop {
        let grown: Vec<&TaskName> = tasks
            .iter()
            .filter(|t| {
                t.join == Join::All
                    && !conditional.contains(&t.name)
                    && t.depends_on
                        .iter()
                        .any(|d| !t.optional.contains(d) && conditional.contains(d))
            })
            .map(|t| &t.name)
            .collect();
        if grown.is_empty() {
            return conditional;
        }
        conditional.extend(grown);
    }
}

/// The answers a route can give `question` when it reads them from a dependency whose emits type
/// that field with finitely many values the question accepts, with the source task and the type.
/// `None` for a route a model decides, or one whose source leaves the field untyped, where any
/// label of the question may arrive, and for a source the route cannot read at all, which
/// validation refuses on its own.
pub(crate) fn typed_answers<'a>(
    route: &Task,
    question: &QuestionId,
    find: impl Fn(&TaskName) -> Option<&'a Task>,
) -> Option<(&'a TaskName, &'a FieldType, BTreeSet<Label>)> {
    let TaskKind::Route {
        questions,
        decider: Decider::Output { task: source },
    } = &route.task
    else {
        return None;
    };
    let asked = questions.get(question)?.declared()?;
    let source = find(source)?;
    let Declared::Typed(declared) = source.output_field(question.as_str())? else {
        return None;
    };
    let possible = declared.answers_to(&asked.kind)?;
    possible
        .iter()
        .all(|label| asked.resolves_to(label))
        .then_some((&source.name, declared, possible))
}

/// A versioned work graph. `reason` is reserved for replanning.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub version: u32,
    #[serde(default)]
    pub reason: Option<String>,
    pub budget: PlanBudget,
    /// Every declared parameter's value as compilation bound it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, ParamValue>,
    #[serde(rename = "task", default)]
    pub tasks: Vec<Task>,
}

impl Plan {
    /// Parse JSON without validating it.
    pub fn from_json_str(s: &str) -> Result<Plan> {
        serde_json::from_str(s).context("PLAN.json does not parse as a plan")
    }

    /// Parse the pack-authored TOML form (`version`, `[budget]`, `[[task]]`).
    pub fn from_toml_str(s: &str) -> Result<Plan> {
        toml::from_str(s).context("plan TOML does not parse")
    }
}

#[derive(Clone)]
pub struct ReviseLoop<'a> {
    pub reviewer: &'a Task,
    pub body: Vec<&'a Task>,
    pub max_rounds: u32,
}

impl ReviseLoop<'_> {
    pub fn contains(&self, name: &TaskName) -> bool {
        self.body.iter().any(|t| &t.name == name)
    }

    /// Whether a round can spend: the loop dispatches as one unit, so one task that can makes it.
    pub fn spends(&self) -> bool {
        self.body.iter().any(|t| t.task.spends())
    }
}
