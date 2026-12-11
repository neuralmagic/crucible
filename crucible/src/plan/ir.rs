use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::crucible::Direction;
use crate::duration::TaskTimeout;
use crate::knobs::{Harness, ReasoningEffort};
use crate::plan::param::ParamValue;
use anyhow::{Context, Result};
use crucible_contract::decision::{
    CompiledQuestion, Label, OptionSource, Question, QuestionError, QuestionId, QuestionKind,
    UNCERTAIN,
};
use crucible_contract::decision_request::DECISION_KEY;
use crucible_contract::emits::{DeclaredFile, FieldType, FieldTypeError};
use serde::{Deserialize, Serialize};

/// The reserved input a task that declares a history depth receives its launch series' earlier
/// runs under.
pub const HISTORY_INPUT: &str = "history";
/// The reserved input a mapped instance receives its own item under. Reserved like the
/// epilogue's kept-candidate input: a task may not declare a dependency by this name.
pub const ITEM_INPUT: &str = "item";
/// Reserved epilogue input key: `loop_graph` injects the kept candidate's
/// context into every epilogue task's inputs under this name.
pub const KEPT_INPUT: &str = "kept";
/// The reserved input every epilogue task receives the main graph's outcome under.
pub const OUTCOME_INPUT: &str = "outcome";
/// The reserved input every command and evaluate task receives the plan's bound parameter values
/// under.
pub const PARAMS_INPUT: &str = "params";
/// The reserved input a revised task receives its reviewer's last verdict under, from its second
/// round on.
pub const REVISION_INPUT: &str = "revision";
pub const LOOP_INPUT: &str = "loop";
/// Every key the engine writes into a task's inputs itself. A dependency named after one of
/// them would have its entry overwritten, so [`crate::plan::ir::Plan::validate`] refuses it.
pub const RESERVED_INPUTS: [&str; 6] = [
    HISTORY_INPUT,
    ITEM_INPUT,
    KEPT_INPUT,
    OUTCOME_INPUT,
    PARAMS_INPUT,
    REVISION_INPUT,
];

/// The reserved key a route's decision state carries its declared files under.
pub const FILES_INPUT: &str = "files";

/// The output field a task declares early completion with.
pub const COMPLETE_FIELD: &str = "complete";
/// The output field carrying an early completion's reason.
pub const REASON_FIELD: &str = "reason";
/// The output field a failing or skipped task states its own reason in.
pub const NOTE_FIELD: &str = "note";
/// Output fields a task may not declare in `emits`.
pub const RESERVED_OUTPUTS: [&str; 2] = [COMPLETE_FIELD, REASON_FIELD];

/// Task identity: cache key component, wire label, UI label. Unique within a plan.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskName(pub String);

impl fmt::Display for TaskName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for TaskName {
    fn from(s: &str) -> Self {
        TaskName(s.to_string())
    }
}

impl TaskName {
    /// A name as an author wrote it. It must be one path component, since a task's files live
    /// under `state/files/<name>` and are staged under `inputs/<name>`, and free of the brackets
    /// a mapped node's instance names are made of.
    pub fn declared(raw: &str) -> Result<TaskName, TaskNameError> {
        path_component(raw)?;
        Ok(TaskName(raw.to_owned()))
    }

    /// One item of the mapped node `node`, named `node[key]`. The key is the item, never its
    /// position: a list that comes back reordered or shorter still names the same work the same
    /// way, which is what makes a folded result on resume safe to match.
    pub fn instance(node: &TaskName, key: &ItemKey) -> TaskName {
        TaskName(format!("{}[{}]", node.0, key.0))
    }

    /// One round of a revise loop, `task[round-N]`. It shares the instance naming, so a reader
    /// groups rounds under their task the way it groups a fan-out's items.
    pub fn round(task: &TaskName, round: u32) -> TaskName {
        TaskName(format!("{}[round-{round}]", task.0))
    }

    /// One of the executor's reserved input keys ([`RESERVED_INPUTS`], [`FILES_INPUT`]), which
    /// no declared task may be named after.
    pub fn reserved(key: &'static str) -> TaskName {
        TaskName(key.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The node and bracketed key this name is an instance or round of; `None` for a declared
    /// name. A declared name may not contain a bracket, so the split is exact.
    pub fn instance_of(&self) -> Option<(&str, &str)> {
        let (node, rest) = self.0.split_once('[')?;
        Some((node, rest.strip_suffix(']')?))
    }

    pub fn is_instance_of(&self, node: &TaskName) -> bool {
        self.instance_of().is_some_and(|(n, _)| n == node.0)
    }

    /// The one path component this task's captured and staged files live under: the name, with
    /// an instance's key escaped by [`escape_key`]. Everything else names the task by its raw
    /// name.
    pub fn dir_name(&self) -> Cow<'_, str> {
        match self.instance_of() {
            Some((node, key)) => match escape_key(key) {
                Cow::Borrowed(_) => Cow::Borrowed(&self.0),
                Cow::Owned(escaped) => Cow::Owned(format!("{node}[{escaped}]")),
            },
            None => Cow::Borrowed(&self.0),
        }
    }

    /// The task whose files live under directory `dir`: the inverse of [`TaskName::dir_name`].
    /// A `%` that starts none of [`escape_key`]'s escapes is kept as written.
    pub fn from_dir_name(dir: &str) -> TaskName {
        match TaskName(dir.to_owned()).instance_of() {
            Some((node, key)) => TaskName(format!("{node}[{}]", unescape_key(key))),
            None => TaskName(dir.to_owned()),
        }
    }

    /// The node a settled row belongs to: a mapped instance `x[key]` and a revise round
    /// `x[round-N]` both belong to `x`; a declared name belongs to itself.
    pub fn node(&self) -> TaskName {
        match self.instance_of() {
            Some((node, _)) => TaskName(node.to_owned()),
            None => self.clone(),
        }
    }
}

/// One item of a mapped node's list, as the key its instance is named with. Any string but an
/// empty one or one holding the brackets an instance's name is made of; where the key forms a
/// directory it is escaped ([`TaskName::dir_name`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ItemKey(String);

impl ItemKey {
    pub fn new(raw: &str) -> Result<ItemKey, ItemKeyError> {
        if raw.is_empty() {
            return Err(ItemKeyError::Empty);
        }
        if raw.contains(['[', ']']) {
            return Err(ItemKeyError::Bracket {
                key: raw.to_owned(),
            });
        }
        Ok(ItemKey(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ItemKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why [`ItemKey::new`] refused an item.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ItemKeyError {
    #[error("an empty item names no instance")]
    Empty,
    #[error(
        "item {key:?} contains `[` or `]`, which delimit the key in an instance's name \
         `node[item]`"
    )]
    Bracket { key: String },
}

/// What [`escape_key`] writes for each character it escapes; `.` only where it leads the key.
const KEY_ESCAPES: [(char, &str); 5] = [
    ('%', "%25"),
    ('/', "%2F"),
    ('\\', "%5C"),
    ('\0', "%00"),
    ('.', "%2E"),
];

/// A fan-out key as part of one path component. `%`, `/`, `\`, NUL, and a leading `.` become
/// `%25`, `%2F`, `%5C`, `%00`, and `%2E`; every other character is kept. Every `%` in the result
/// starts an escape, so two keys never escape to the same text.
fn escape_key(key: &str) -> Cow<'_, str> {
    if !key.starts_with('.') && !key.contains(['%', '/', '\\', '\0']) {
        return Cow::Borrowed(key);
    }
    let mut escaped = String::with_capacity(key.len() + 6);
    for (at, c) in key.char_indices() {
        match KEY_ESCAPES.iter().find(|(raw, _)| *raw == c) {
            Some((_, escape)) if c != '.' || at == 0 => escaped.push_str(escape),
            _ => escaped.push(c),
        }
    }
    Cow::Owned(escaped)
}

/// Undo [`escape_key`]. Every `%` it wrote starts one of [`KEY_ESCAPES`], so reading them left to
/// right recovers the key exactly.
fn unescape_key(escaped: &str) -> Cow<'_, str> {
    if !escaped.contains('%') {
        return Cow::Borrowed(escaped);
    }
    let mut key = String::with_capacity(escaped.len());
    let mut rest = escaped;
    while let Some(at) = rest.find('%') {
        key.push_str(&rest[..at]);
        let tail = &rest[at..];
        match KEY_ESCAPES
            .iter()
            .find(|(_, escape)| tail.starts_with(escape))
        {
            Some((raw, escape)) => {
                key.push(*raw);
                rest = &tail[escape.len()..];
            }
            None => {
                key.push('%');
                rest = &tail[1..];
            }
        }
    }
    key.push_str(rest);
    Cow::Owned(key)
}

fn path_component(raw: &str) -> Result<(), TaskNameError> {
    if raw.trim().is_empty() {
        return Err(TaskNameError::Empty);
    }
    if raw.contains(['[', ']']) {
        return Err(TaskNameError::Bracket {
            name: raw.to_owned(),
        });
    }
    if matches!(raw, "." | "..") {
        return Err(TaskNameError::DotComponent {
            name: raw.to_owned(),
        });
    }
    if let Some(separator) = raw.chars().find(|c| matches!(c, '/' | '\\')) {
        return Err(TaskNameError::Separator {
            name: raw.to_owned(),
            separator,
            suggest: raw.replace(['/', '\\'], "-"),
        });
    }
    Ok(())
}

/// Why [`TaskName::declared`] refused a name.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TaskNameError {
    #[error("a task has an empty name")]
    Empty,
    #[error(
        "task name {name:?} contains `[` or `]`. Those are reserved for a mapped node's \
         instances, which are named `node[item]`."
    )]
    Bracket { name: String },
    #[error(
        "task name {name:?} is a relative path component; a task's files are kept in a \
         directory named after it"
    )]
    DotComponent { name: String },
    #[error(
        "task name {name:?} contains {separator:?}; a task's files are kept in a directory \
         named after it, so the name is one path component (try {suggest:?})"
    )]
    Separator {
        name: String,
        separator: char,
        suggest: String,
    },
}

/// A field name a task promises to include in its JSON output.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OutputField(pub String);

/// The fields a task's JSON output promises: names alone (`emits = ["a"]`), or names with the
/// type each holds (`emits = {"a": "string"}`). Empty in either form declares nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Emits {
    Fields(Vec<OutputField>),
    Typed(BTreeMap<OutputField, FieldType>),
}

/// What a task's emits say about one field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declared<'a> {
    /// The task declares no emits, so nothing is promised or checked.
    Unchecked,
    /// The task declares emits without this field.
    Omitted,
    /// The field is promised present, of any type.
    Untyped,
    /// The field is promised present and of this type.
    Typed(&'a FieldType),
}

impl Default for Emits {
    fn default() -> Self {
        Emits::Fields(Vec::new())
    }
}

impl Emits {
    pub fn is_empty(&self) -> bool {
        match self {
            Emits::Fields(fields) => fields.is_empty(),
            Emits::Typed(fields) => fields.is_empty(),
        }
    }

    /// Every declared field in declaration order (key order for the typed form), with its type.
    pub fn fields(&self) -> Vec<(&OutputField, Option<&FieldType>)> {
        match self {
            Emits::Fields(fields) => fields.iter().map(|f| (f, None)).collect(),
            Emits::Typed(fields) => fields.iter().map(|(f, ty)| (f, Some(ty))).collect(),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.fields()
            .into_iter()
            .map(|(f, _)| f.0.clone())
            .collect()
    }

    pub fn field(&self, name: &str) -> Declared<'_> {
        if self.is_empty() {
            return Declared::Unchecked;
        }
        match self.fields().into_iter().find(|(f, _)| f.0 == name) {
            None => Declared::Omitted,
            Some((_, None)) => Declared::Untyped,
            Some((_, Some(ty))) => Declared::Typed(ty),
        }
    }
}

impl Serialize for Emits {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Emits::Fields(fields) => fields.serialize(serializer),
            Emits::Typed(fields) => fields.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Emits {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};

        struct EmitsVisitor;

        impl<'de> Visitor<'de> for EmitsVisitor {
            type Value = Emits;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of field names, or a table from field name to field type")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Emits, A::Error> {
                let mut fields = Vec::new();
                while let Some(field) = seq.next_element::<OutputField>()? {
                    fields.push(field);
                }
                Ok(Emits::Fields(fields))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Emits, A::Error> {
                let mut fields = BTreeMap::new();
                while let Some((field, ty)) = map.next_entry::<OutputField, FieldType>()? {
                    if fields.contains_key(&field) {
                        return Err(A::Error::custom(format!(
                            "output field {:?} is declared twice",
                            field.0
                        )));
                    }
                    fields.insert(field, ty);
                }
                Ok(Emits::Typed(fields))
            }
        }

        deserializer.deserialize_any(EmitsVisitor)
    }
}

/// One declared output field of one task: what a mapped task fans out over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputRef {
    pub task: TaskName,
    pub field: OutputField,
}

impl std::fmt::Display for OutputRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.task, self.field.0)
    }
}

/// A controller-configured publication sink. The workflow selects a key, never an endpoint or
/// credential; adding a destination is an engine change with an explicit transport policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportDestination {
    Slack(SlackDestination),
}

/// Slack destination parameters. Empty in v1; the object shape allows additive options without
/// changing `report()` or admitting caller-supplied webhook URLs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackDestination {}

/// Authorable operations that require orchestrator capabilities to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineOp {
    /// Run the loop's candidate-producing turn.
    Propose,
    /// `World::apply`: make the candidate live (a failure = unscoreable, discard).
    Apply,
    /// `Judge::measure`: score the live candidate.
    Measure,
    /// Fold evaluation evidence into a measurement; `source` supplies its score.
    Grade,
    /// `Judge::decide`: rule keep/discard against the run's best.
    Decide,
    /// The wide tournament's scoring stage: apply an upstream candidate diff to the main
    /// workspace, `World::apply`, measure with the frozen judge, restore. Serialized by
    /// construction (never isolation-marked), because candidates share one deployment.
    MeasureDiff,
}

/// Where a task executes. Authorable (`isolation = "worktree"`); a runner that cannot
/// honor it must refuse the task loudly rather than silently ignore it: see
/// [`crate::plan::runner::ShellRunner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// A private clone of the workspace; the task's edits travel out as a captured diff
    /// in its output, never as workspace state.
    Worktree,
}

/// When the loop schedules a workflow task (`stage = "iteration" | "epilogue"`). Only the
/// loop's workflow admission gives this meaning; the plain plan executor runs whatever
/// tasks it is handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Rides the per-iteration graph (the default, and the only behavior before epilogues).
    #[default]
    Iteration,
    /// Excluded from the per-iteration graph; runs once after the loop concludes, against
    /// the final kept candidate, and only if the run kept something. Advisory by contract:
    /// it cannot un-keep the candidate.
    Epilogue,
}

impl Stage {
    /// Keeps the default off the wire: frozen packs' canonical JSON predates the field.
    fn is_iteration(&self) -> bool {
        *self == Stage::Iteration
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Stage::Iteration => "iteration",
            Stage::Epilogue => "epilogue",
        }
    }
}

/// How dependency outputs join into a task's inputs (`join = "all" | "passed" | "settled"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Join {
    /// Every dependency must pass; anything else blocks the task (the default, and the
    /// only behavior before isolated fan-out).
    #[default]
    All,
    /// Dispatch once every dependency is terminal, folding only the passing outputs: a
    /// reducer over a lossy fan-out (the wide `top_k`: skipped/failed candidates just
    /// don't rank), or a join over reviewers where one being advisory must not stop the run.
    Passed,
    /// Dispatch once every dependency is terminal whatever it settled as, unless the run has
    /// halted, forwarding each one as an entry carrying its status, note, output, and whether
    /// a file set was staged for this consumer.
    Settled,
}

impl Join {
    pub fn as_str(&self) -> &'static str {
        match self {
            Join::All => "all",
            Join::Passed => "passed",
            Join::Settled => "settled",
        }
    }
}

/// Where one target parameter's value comes from. Every value is bound when the call becomes
/// ready, never at compile time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case", deny_unknown_fields)]
pub enum Binding {
    Literal {
        value: serde_json::Value,
    },
    Param {
        name: String,
    },
    Field {
        producer: TaskName,
        field: OutputField,
    },
    File {
        producer: TaskName,
        path: String,
    },
    Item {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<OutputField>,
    },
}

impl Binding {
    pub fn producer(&self) -> Option<&TaskName> {
        match self {
            Binding::Field { producer, .. } | Binding::File { producer, .. } => Some(producer),
            Binding::Literal { .. } | Binding::Param { .. } | Binding::Item { .. } => None,
        }
    }
}

/// What a task asks a model for. Every task that draws on the run's cost ceiling asks one, and
/// no other task does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelAsk {
    /// An agent turn through a harness.
    AgentTurn,
    /// A route task's decision model.
    DecisionRoute,
    /// The scored loop's propose turn.
    ProposeTurn,
}

impl std::fmt::Display for ModelAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ModelAsk::AgentTurn => "an agent turn",
            ModelAsk::DecisionRoute => "a decision model",
            ModelAsk::ProposeTurn => "the scored loop's propose turn",
        })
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
    Command { command: String },
    /// A command whose final JSON object is graded by `pass` or a threshold.
    Evaluate {
        command: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "number::optional"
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
    TopK { k: u32, direction: Direction },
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
    /// A capability-owned engine operation.
    Engine {
        op: EngineOp,
        /// Typed input; dependencies still control scheduling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<TaskName>,
        /// Grade only: the evaluate task whose score becomes the reading's secondary
        /// `tiebreak` scalar (breaks primary-score ties in the keep rule).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tiebreak: Option<TaskName>,
    },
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
            TaskKind::Engine { op, .. } => match op {
                EngineOp::Propose => "engine_propose",
                EngineOp::Apply => "engine_apply",
                EngineOp::Measure => "engine_measure",
                EngineOp::Grade => "engine_grade",
                EngineOp::Decide => "engine_decide",
                EngineOp::MeasureDiff => "engine_measure_diff",
            },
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
            }
            | TaskKind::Engine {
                op: EngineOp::Propose,
                ..
            } => true,
            TaskKind::Command { .. }
            | TaskKind::Evaluate { .. }
            | TaskKind::Report { .. }
            | TaskKind::TopK { .. }
            | TaskKind::Call { .. }
            | TaskKind::Route {
                decider: Decider::Output { .. } | Decider::Human { .. },
                ..
            }
            | TaskKind::Engine {
                op:
                    EngineOp::Apply
                    | EngineOp::Measure
                    | EngineOp::Grade
                    | EngineOp::Decide
                    | EngineOp::MeasureDiff,
                ..
            } => false,
        }
    }

    /// What this task asks a model for, if it asks one. Agrees with [`TaskKind::spends`].
    pub fn model_ask(&self) -> Option<ModelAsk> {
        match self {
            TaskKind::Agent { .. } => Some(ModelAsk::AgentTurn),
            TaskKind::Route {
                decider: Decider::Model { .. },
                ..
            } => Some(ModelAsk::DecisionRoute),
            TaskKind::Engine {
                op: EngineOp::Propose,
                ..
            } => Some(ModelAsk::ProposeTurn),
            _ => None,
        }
    }
}

/// `f64` fields deserialized through [`serde_json::Number`].
mod number {
    use serde::{Deserialize, Deserializer, de::Error};

    fn finite<E: Error>(n: serde_json::Number) -> Result<f64, E> {
        n.as_f64()
            .ok_or_else(|| E::custom(format!("{n} is not representable as a float")))
    }

    pub fn required<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        finite(serde_json::Number::deserialize(d)?)
    }

    pub fn optional<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
        Option::<serde_json::Number>::deserialize(d)?
            .map(finite)
            .transpose()
    }
}

/// What answers a route's questions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decider {
    /// A decision model, reached through the broker.
    Model {
        #[serde(deserialize_with = "number::required")]
        min_confidence: f64,
        /// Declared JSON files of dependencies the model reads under the reserved `files` key.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    /// A dependency's output, which carries one declared label per question id.
    Output { task: TaskName },
    /// A person allowed to approve the run, answering a decision request the run opens.
    Human {
        /// A pack template rendered into the review shown above the evidence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review: Option<String>,
    },
}

/// Run a task only when one question of a route it depends on resolved to a listed label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct When {
    pub task: TaskName,
    pub question: QuestionId,
    pub is: Vec<Label>,
    /// Also satisfied by any option a dynamic choice resolves to, `uncertain` excepted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub any_option: bool,
}

/// How a `when` string spells [`When::any_option`].
pub const ANY_OPTION: &str = "*";

impl When {
    /// Whether a route that recorded `label` for this question satisfies the condition.
    pub fn admits(&self, label: &str) -> bool {
        self.is.iter().any(|l| l.as_str() == label)
            || (self.any_option && Label::new(label).is_ok_and(|l| !l.is_uncertain()))
    }

    /// Whether a route's recorded `answer` satisfies the condition: any label it chose does.
    pub fn admitted_by(&self, answer: &crucible_contract::decision::Answer) -> bool {
        if answer.labels.is_empty() {
            self.admits(answer.label.as_str())
        } else {
            answer.labels.iter().any(|l| self.admits(l.as_str()))
        }
    }
}

impl fmt::Display for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let labels: Vec<&str> = self
            .any_option
            .then_some(ANY_OPTION)
            .into_iter()
            .chain(self.is.iter().map(Label::as_str))
            .collect();
        write!(f, "{}.{} in {}", self.task, self.question, labels.join("|"))
    }
}

/// Whether two tasks map over the same producer field, so their instances pair by item key.
pub fn aligned(a: &Task, b: &Task) -> bool {
    matches!((&a.over, &b.over), (Some(x), Some(y)) if x == y)
}

/// Whether `route` is a mapped output-decided route whose source is not aligned with it, so each
/// element's answer is read out of an object keyed by element rather than a label field.
fn reads_keyed_source<'a>(route: &Task, lookup: impl Fn(&TaskName) -> Option<&'a Task>) -> bool {
    let TaskKind::Route {
        decider: Decider::Output { task: source },
        ..
    } = &route.task
    else {
        return false;
    };
    route.over.is_some() && lookup(source).is_some_and(|source| !aligned(route, source))
}

/// The capability a model-decided route task needs.
pub const NEEDS_DECISION: &str = "decision";

/// The capability a human-decided route task needs: an orchestrator that takes answers.
pub const NEEDS_HUMAN: &str = "human";

fn default_needs() -> String {
    "any".to_string()
}
fn default_required() -> bool {
    true
}

/// One unit of work in a plan. Always "task", never node/stage/step/rung.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub name: TaskName,
    #[serde(flatten)]
    pub task: TaskKind,
    #[serde(default)]
    pub depends_on: Vec<TaskName>,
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
    pub over: Option<OutputRef>,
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
    pub when: Option<When>,
    /// Dependencies that satisfy an `all` join by settling not taken. Such a dependency gives the
    /// task no input entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional: Vec<TaskName>,
    /// Sends a failing verdict back to a dependency (see [`Revise`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revise: Option<Revise>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub loop_while: Option<Loop>,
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
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Tasks that carry a `when`, or reach one through `all` joins on dependencies not declared
/// optional.
pub(crate) fn may_settle_not_taken(tasks: &[Task]) -> BTreeSet<&TaskName> {
    let mut conditional: BTreeSet<&TaskName> = tasks
        .iter()
        .filter(|t| t.when.is_some())
        .map(|t| &t.name)
        .collect();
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

/// A reviewer's bounded send-back: when the reviewer settles failing, `tasks` run again with the
/// verdict, then the reviewer does, for at most `max_rounds` rounds in all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ReviseRepr", into = "ReviseRepr")]
pub struct Revise {
    pub tasks: Vec<TaskName>,
    pub max_rounds: u32,
}

#[derive(Serialize, Deserialize)]
struct ReviseRepr {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<TaskName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tasks: Vec<TaskName>,
    max_rounds: u32,
}

impl TryFrom<ReviseRepr> for Revise {
    type Error = String;

    fn try_from(repr: ReviseRepr) -> Result<Self, Self::Error> {
        let tasks = match (repr.task, repr.tasks) {
            (Some(task), tasks) if tasks.is_empty() => vec![task],
            (Some(_), _) => return Err("revise names both `task` and `tasks`".to_string()),
            (None, tasks) if tasks.is_empty() => return Err("revise names no task".to_string()),
            (None, tasks) => tasks,
        };
        Ok(Revise {
            tasks,
            max_rounds: repr.max_rounds,
        })
    }
}

impl From<Revise> for ReviseRepr {
    fn from(revise: Revise) -> Self {
        let (task, tasks) = match <[TaskName; 1]>::try_from(revise.tasks) {
            Ok([task]) => (Some(task), Vec::new()),
            Err(tasks) => (None, tasks),
        };
        ReviseRepr {
            task,
            tasks,
            max_rounds: revise.max_rounds,
        }
    }
}

/// The most rounds one revise loop may run. Operator-owned, like [`MAX_FANOUT_CEILING`].
pub const MAX_ROUNDS_CEILING: u32 = 5;

/// A bounded loop, declared on the task that decides it: `body` runs in rounds while that task's
/// `again` field holds, for at most `rounds` rounds. `body` includes the deciding task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loop {
    pub body: Vec<TaskName>,
    pub again: Again,
    pub rounds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<TaskTimeout>,
}

/// The field a loop's deciding task emits, and the values another round runs on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Again {
    pub field: OutputField,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub is: Vec<Label>,
}

impl Again {
    pub fn holds(&self, output: Option<&serde_json::Value>) -> bool {
        match output.and_then(|output| output.get(&self.field.0)) {
            Some(serde_json::Value::Bool(go)) => self.is.is_empty() && *go,
            Some(serde_json::Value::String(label)) => self.is.iter().any(|l| l.as_str() == label),
            _ => false,
        }
    }

    pub fn wire(&self, task: &TaskName) -> String {
        let labels = match self.is.as_slice() {
            [] => crucible_contract::decision::NOUL_YES.to_owned(),
            labels => labels
                .iter()
                .map(Label::as_str)
                .collect::<Vec<_>>()
                .join("|"),
        };
        format!("{task}.{} in {labels}", self.field.0)
    }
}

pub const MAX_LOOP_ROUNDS: u32 = 256;

/// The most repair turns one agent attempt may take.
pub const MAX_REPAIR_CEILING: u32 = 3;

/// Executor-enforced accounting limit; overruns fail the plan.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PlanBudget {
    pub usd: f64,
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

/// A plan that passed structural validation, carrying its topological order.
/// The executor only accepts this type: an unvalidated `Plan` cannot run.
#[derive(Debug)]
pub struct ValidPlan {
    plan: Plan,
    /// Indices into `plan.tasks`, dependency-first.
    topo: Vec<usize>,
}

impl ValidPlan {
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Replace the plan's budget with the launcher's. A pack's own figure is authoring data;
    /// a ceiling is the operator's, and this is where the second overrides the first.
    pub fn with_budget(mut self, usd: f64) -> Result<Self, PlanError> {
        self.plan.budget = PlanBudget { usd };
        self.plan.validate()
    }

    pub fn tasks_topo(&self) -> impl Iterator<Item = &Task> {
        self.topo.iter().map(|&i| &self.plan.tasks[i])
    }

    pub fn get(&self, name: &TaskName) -> Option<&Task> {
        self.plan.tasks.iter().find(|t| &t.name == name)
    }

    pub fn round_loops(&self) -> Vec<RoundLoop<'_>> {
        self.tasks_topo()
            .filter_map(|decider| {
                let (members, max_rounds, on, duration) =
                    match (&decider.revise, &decider.loop_while) {
                        (Some(revise), _) => {
                            (&revise.tasks, revise.max_rounds, Continue::Failing, None)
                        }
                        (None, Some(looped)) => (
                            &looped.body,
                            looped.rounds,
                            Continue::While(&looped.again),
                            looped.duration.map(TaskTimeout::get),
                        ),
                        (None, None) => return None,
                    };
                Some(RoundLoop {
                    decider,
                    body: self
                        .tasks_topo()
                        .filter(|t| t.name == decider.name || members.contains(&t.name))
                        .collect(),
                    max_rounds,
                    on,
                    duration,
                })
            })
            .collect()
    }

    /// Refuse a plan whose task declares a timeout the run's wall-clock ceiling does not allow.
    pub fn check_timeouts(&self, ceiling: std::time::Duration) -> Result<(), TimeoutPastCeiling> {
        match self
            .tasks_topo()
            .find_map(|t| Some((t, t.timeout?)).filter(|(_, limit)| limit.get() > ceiling))
        {
            Some((task, timeout)) => Err(TimeoutPastCeiling {
                task: task.name.clone(),
                timeout,
                ceiling,
            }),
            None => Ok(()),
        }
    }
}

/// A task whose declared timeout is longer than the run's `--max-time`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "task {:?} declares timeout {timeout}, longer than this run's --max-time {}. The run's \
     ceiling is the longest any task may declare; shorten the timeout or raise --max-time",
    task.0,
    crate::duration::Shown(*ceiling)
)]
pub struct TimeoutPastCeiling {
    pub task: TaskName,
    pub timeout: TaskTimeout,
    pub ceiling: std::time::Duration,
}

/// A body of tasks the executor runs in rounds: a revise loop or a loop.
pub struct RoundLoop<'a> {
    pub decider: &'a Task,
    pub body: Vec<&'a Task>,
    pub max_rounds: u32,
    pub on: Continue<'a>,
    pub duration: Option<std::time::Duration>,
}

/// What sends a [`RoundLoop`] into another round.
#[derive(Clone, Copy, Debug)]
pub enum Continue<'a> {
    Failing,
    While(&'a Again),
}

impl RoundLoop<'_> {
    pub fn contains(&self, name: &TaskName) -> bool {
        self.body.iter().any(|t| &t.name == name)
    }

    /// Whether a round can spend: the loop dispatches as one unit, so one task that can makes it.
    pub fn spends(&self) -> bool {
        self.body.iter().any(|t| t.task.spends())
    }
}

/// The most instances one mapped node may produce. Operator-owned, not author-owned: a bound a
/// pack could raise is not a bound.
pub const MAX_FANOUT_CEILING: u32 = 256;

/// Everything [`Plan::validate`] can reject. Structural only: capability admission and
/// autoresearch shape live in [`crate::plan::workflow::WorkflowCfg`].
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlanError {
    #[error("{}", .errors.iter().map(|(_, error)| error.to_string()).collect::<Vec<_>>().join("\n"))]
    Many { errors: Vec<(TaskName, PlanError)> },
    #[error("unsupported plan version {version}; this build supports only version 1")]
    UnsupportedVersion { version: u32 },
    #[error("plan declares no tasks")]
    NoTasks,
    #[error("plan budget.usd must be a positive number, got {usd}")]
    NonPositiveBudget { usd: f64 },
    #[error(transparent)]
    TaskName(#[from] TaskNameError),
    #[error("duplicate task name {task:?}")]
    DuplicateTask { task: String },
    #[error("task {task:?} depends on itself")]
    SelfDependency { task: String },
    #[error("task {task:?} depends on unknown task {dependency:?}")]
    UnknownDependency { task: String, dependency: String },
    #[error("report task {task:?} selects unknown result task {result:?}")]
    UnknownReportResult { task: String, result: String },
    #[error(
        "report task {task:?} selects epilogue task {result:?}; report results must come from the main graph"
    )]
    EpilogueReportResult { task: String, result: String },
    #[error("report task {task:?} names severity_field {field:?} but selects no result task")]
    SeverityWithoutResult { task: String, field: String },
    #[error(
        "report task {task:?} names severity_field {field:?}, which result task {result:?} does not declare in emits; declared: {declared:?}"
    )]
    UndeclaredSeverityField {
        task: String,
        result: String,
        field: String,
        declared: Vec<String>,
    },
    #[error("task {task:?} lists dependency {dependency:?} twice")]
    RepeatedDependency { task: String, dependency: String },
    #[error("task {task:?}: optional names {dependency:?}, which is not one of its dependencies")]
    OptionalNotADependency { task: String, dependency: String },
    #[error("task {task:?} lists optional dependency {dependency:?} twice")]
    RepeatedOptional { task: String, dependency: String },
    #[error(
        "task {task:?}: an optional dependency needs join = \"all\"; a {join:?} join already \
         dispatches past a dependency that was not taken"
    )]
    OptionalOutsideAllJoin { task: String, join: &'static str },
    #[error(
        "task {task:?}: optional dependency {dependency:?} can never settle not taken: it has \
         no when and joins no conditional task with join = \"all\""
    )]
    OptionalNeverNotTaken { task: String, dependency: String },
    #[error(
        "task {task:?}: optional names {target:?}, which it revises; a reviewer reviews what its \
         targets produced"
    )]
    OptionalReviseTarget { task: String, target: String },
    #[error("task {task:?}: join = \"passed\" needs at least one dependency")]
    JoinPassedWithoutDependencies { task: String },
    #[error("task {task:?}: join = \"settled\" needs at least one dependency")]
    JoinSettledWithoutDependencies { task: String },
    #[error(
        "task {task:?}: join = \"settled\" is not accepted on {kind} tasks, whose inputs are a \
         fixed typed context rather than one entry per dependency. Use join = \"all\" or \
         join = \"passed\""
    )]
    SettledJoinOnFixedContext { task: String, kind: &'static str },
    #[error(
        "task {task:?} is required and joins on {dependency:?} with join = \"all\", but \
         {dependency:?} is advisory and allowed to fail. Set join = \"passed\" on {task:?}, or \
         make {dependency:?} required"
    )]
    AdvisoryGatesRequired { task: String, dependency: String },
    #[error("task {task:?}: top_k k must be >= 1")]
    TopKZero { task: String },
    #[error("task {task:?}: top_k needs at least one dependency to fold")]
    TopKWithoutDependencies { task: String },
    #[error("task {task:?}: evaluate threshold and direction must be set together")]
    ThresholdWithoutDirection { task: String },
    #[error("task {task:?}: evaluate threshold must be finite")]
    NonFiniteThreshold { task: String },
    #[error(
        "task {task:?}: emits is not accepted on {kind} tasks; their outputs are engine-defined"
    )]
    EmitsOnEngineTask { task: String, kind: &'static str },
    #[error(
        "task {task:?} declares invalid output field {field:?}; use 1-64 ASCII letters, digits, or `_`"
    )]
    InvalidOutputField { task: String, field: String },
    #[error("task {task:?} declares output field {field:?} twice")]
    DuplicateOutputField { task: String, field: String },
    #[error(
        "task {task:?}: top_k ranks by `score`, but dependency {dependency:?} declares emits without it"
    )]
    TopKSourceOmitsScore { task: String, dependency: String },
    #[error("task {task:?}: grade reads `score` from {from:?}, which declares emits without it")]
    GradeSourceOmitsScore { task: String, from: String },
    #[error("task {task:?}: a thresholded evaluate grades `score`, but its emits omits it")]
    ThresholdedEvaluateOmitsScore { task: String },
    #[error("task {task:?} declares output field {field:?} with an invalid type: {error}")]
    InvalidFieldType {
        task: String,
        field: String,
        error: FieldTypeError,
    },
    #[error(
        "task {task:?} reads a numeric `score` from {source_task:?}, which declares it {declared}; \
         declare it \"number\""
    )]
    ScoreNotNumeric {
        task: String,
        source_task: String,
        declared: FieldType,
    },
    #[error(
        "task {task:?} has invalid session {session:?}; use 1-64 ASCII letters, digits, `.`, `_`, or `-`"
    )]
    InvalidSessionName { task: String, session: String },
    #[error(
        "task {task:?} sets session, but only agent and engine propose tasks can resume an agent"
    )]
    SessionOnUnsupportedTask { task: String },
    #[error(
        "task {task:?} sets session {session:?}, but durable sessions cannot use disposable isolation"
    )]
    SessionWithIsolation { task: String, session: String },
    #[error(
        "tasks {first:?} and {second:?} share session {session:?} but run in different \
         sandboxes; a session's transcript would carry one sandbox's secrets into the other"
    )]
    SessionSpansSandboxes {
        session: String,
        first: String,
        second: String,
    },
    #[error(
        "task {task:?} maps over {reference} but does not depend on {producer:?}; a fan-out \
         reads its items from a dependency's output"
    )]
    OverNotADependency {
        task: String,
        reference: String,
        producer: String,
    },
    #[error(
        "task {task:?} maps over {reference} without max_fanout; a fan-out states how wide it \
         may get before it runs, not after"
    )]
    OverWithoutFanout { task: String, reference: String },
    #[error("task {task:?} declares max_fanout without `over`; there is nothing to bound")]
    FanoutWithoutOver { task: String },
    #[error("task {task:?}: max_fanout = {got} is outside 1..={MAX_FANOUT_CEILING}")]
    FanoutOutOfRange { task: String, got: u32 },
    #[error(
        "task {task:?} maps over {reference} and resumes session {session:?}; instances run one \
         at a time and would interleave a single transcript"
    )]
    OverWithSession {
        task: String,
        reference: String,
        session: String,
    },
    #[error(
        "task {task:?} depends on {dependency:?}, which is a key the engine writes into a task's \
         inputs itself and would overwrite the dependency's entry with; rename the dependency"
    )]
    ReservedDependencyName { task: String, dependency: String },
    #[error(
        "task {task:?} declares {field:?} in emits, but {field:?} is reserved for early \
         completion and appears only on the attempt that ends the run; drop it from emits"
    )]
    ReservedOutputField { task: String, field: String },
    #[error(
        "task {task:?} (stage {stage:?}) depends on {dependency:?} (stage {dependency_stage:?}); \
         dependencies cannot cross stages, and each would wait for the other forever"
    )]
    CrossStageDependency {
        task: String,
        stage: Stage,
        dependency: String,
        dependency_stage: Stage,
    },
    #[error("route task {task:?} declares no questions")]
    RouteWithoutQuestions { task: String },
    #[error("route task {task:?}, question {question:?}: {error}")]
    InvalidQuestion {
        task: String,
        question: String,
        error: QuestionError,
    },
    #[error("route task {task:?}: min_confidence must be in (0, 1], got {got}")]
    MinConfidenceOutOfRange { task: String, got: f64 },
    #[error("{decider}-decided route task {task:?} must declare needs = \"{want}\", got {got:?}")]
    RouteNeeds {
        task: String,
        decider: &'static str,
        want: &'static str,
        got: String,
    },
    #[error(
        "route task {task:?} decides from {source_task:?}, which is not one of its dependencies"
    )]
    RouteSourceNotADependency { task: String, source_task: String },
    #[error(
        "route task {task:?} reads question {question:?} from {source_task:?}, which declares emits without it"
    )]
    RouteSourceOmitsQuestion {
        task: String,
        source_task: String,
        question: String,
    },
    #[error(
        "route task {task:?} reads question {question:?} from {source_task:?}, which declares it \
         {declared}; {question:?} answers {expected}"
    )]
    RouteSourceUnanswerable {
        task: String,
        source_task: String,
        question: String,
        declared: Box<FieldType>,
        expected: String,
    },
    #[error(
        "task {task:?} maps over {reference}, but {producer:?} declares emits without {field:?}"
    )]
    OverFieldOmitted {
        task: String,
        reference: String,
        producer: String,
        field: String,
    },
    #[error(
        "task {task:?} maps over {reference}, which {producer:?} declares {declared}; `over` \
         needs a list"
    )]
    OverNotAList {
        task: String,
        reference: String,
        producer: String,
        declared: FieldType,
    },
    #[error(
        "task {task:?} maps over {reference}, which {producer:?} declares {declared}, but {why}; a \
         mapped instance is named by its item, so `over` needs a list of strings"
    )]
    OverItemsNotStrings {
        task: String,
        reference: String,
        producer: String,
        declared: Box<FieldType>,
        why: String,
    },
    #[error("{0}")]
    WhenNeverAnswered(Box<NeverAnswered>),
    #[error(
        "task {task:?}: when names {route:?}, which maps over {route_over}, so only a task mapped \
         over {route_over} can read its answer for each element; {task:?} {task_over}"
    )]
    WhenOnUnalignedRoute {
        task: String,
        route: String,
        route_over: String,
        task_over: String,
    },
    #[error("task {task:?} declares keyed without `over`; there is no element to narrow to")]
    KeyedWithoutOver { task: String },
    #[error("task {task:?}: keyed {reference} is not read from one of its dependencies")]
    KeyedNotADependency { task: String, reference: String },
    #[error(
        "task {task:?}: keyed {reference} reads a mapped task; only an unmapped dependency's field \
         is narrowed to the element"
    )]
    KeyedFromMapped { task: String, reference: String },
    #[error(
        "task {task:?}: keyed {reference}, but {producer:?} does not declare {field:?} in emits"
    )]
    KeyedUndeclared {
        task: String,
        reference: String,
        producer: String,
        field: String,
    },
    #[error(
        "task {task:?}: keyed {reference} is declared {declared}; keyed needs an object keyed by \
         element"
    )]
    KeyedNotObject {
        task: String,
        reference: String,
        declared: Box<FieldType>,
    },
    #[error(
        "route task {task:?} reads its answers from {source_task:?}, which maps over a different \
         list; a mapped route's source is either aligned with it or not mapped"
    )]
    RouteSourceMappedUnaligned { task: String, source_task: String },
    #[error(
        "route task {task:?} depends on a task named {FILES_INPUT:?}, the key its declared files arrive under"
    )]
    RouteDependsOnFiles { task: String },
    #[error(
        "route task {task:?} reads file {path:?}, which none of its dependencies declares in \
         emits_files"
    )]
    RouteFileUndeclared { task: String, path: String },
    #[error(
        "route task {task:?} reads file {path:?}, which its dependencies declare without a schema; \
         the model reads files as JSON"
    )]
    RouteFileWithoutSchema { task: String, path: String },
    #[error(
        "route task {task:?} reads file {path:?}, declared only by a mapped task the route is not \
         aligned with; it would not know which element's file to read"
    )]
    RouteFileFromUnaligned { task: String, path: String },
    #[error(
        "route task {task:?} maps over {route_over} and reads question {question:?} from \
         {source_task:?}, which declares it {declared}; an unaligned source answers each element \
         from an object keyed by element"
    )]
    RouteSourceNotKeyed {
        task: String,
        route_over: String,
        source_task: String,
        question: String,
        declared: Box<FieldType>,
    },
    #[error(
        "human-decided route task {task:?} declares `over`; a person answers one request per \
         route, not one per element"
    )]
    HumanRouteWithOver { task: String },
    #[error(
        "human-decided route task {task:?} declares question {question:?}; the route files its \
         answer record under that key"
    )]
    ReservedQuestion { task: String, question: String },
    #[error("route task {task:?}, question {question:?}: only a person answers a {what} question")]
    HumanOnlyQuestion {
        task: String,
        question: String,
        what: &'static str,
    },
    #[error(
        "route task {task:?}, question {question:?} picks from {field}, but does not depend on \
         its producer"
    )]
    PickNotADependency {
        task: String,
        question: String,
        field: String,
    },
    #[error(
        "route task {task:?}, question {question:?} picks from {field}, which its producer's \
         emits omits"
    )]
    PickFieldOmitted {
        task: String,
        question: String,
        field: String,
    },
    #[error(
        "route task {task:?}, question {question:?} picks from {field}, which is declared \
         {declared}; a pick needs a list of strings"
    )]
    PickNotAList {
        task: String,
        question: String,
        field: String,
        declared: Box<FieldType>,
    },
    #[error(
        "route task {task:?}, question {question:?} picks from {field}, which is declared \
         {declared}, but {why}; a pick needs a list of strings"
    )]
    PickItemsNotStrings {
        task: String,
        question: String,
        field: String,
        declared: Box<FieldType>,
        why: String,
    },
    #[error(
        "task {task:?}: when names {route}.{question}, a pick question; a pick has no labels to \
         route on"
    )]
    WhenOnPick {
        task: String,
        route: String,
        question: String,
    },
    #[error("task {task:?}: when names {route:?}, which is not one of its dependencies")]
    WhenNotADependency { task: String, route: String },
    #[error("task {task:?}: when names {route:?}, which is a {kind} task, not a route")]
    WhenNotARoute {
        task: String,
        route: String,
        kind: &'static str,
    },
    #[error(
        "task {task:?}: route {route:?} has no question {question:?}; it declares: {}",
        .declared.join(", ")
    )]
    WhenUnknownQuestion {
        task: String,
        route: String,
        question: String,
        declared: Vec<String>,
    },
    #[error("task {task:?}: when on {route}.{question} lists no labels")]
    WhenWithoutLabels {
        task: String,
        route: String,
        question: String,
    },
    #[error("task {task:?}: when on {route}.{question} lists {label:?} twice")]
    WhenRepeatedLabel {
        task: String,
        route: String,
        question: String,
        label: String,
    },
    #[error(
        "task {task:?}: {route}.{question} cannot answer {label:?}; its labels are: {}",
        .declared.join(", ")
    )]
    WhenUnknownLabel {
        task: String,
        route: String,
        question: String,
        label: String,
        declared: Vec<String>,
    },
    #[error(
        "route {route:?}, question {question:?}: no task runs on {}. Add a task with a matching \
         when, or list them under the question's drop",
        .labels.join(", ")
    )]
    UnroutedLabels {
        route: String,
        question: String,
        labels: Vec<String>,
    },
    #[error(
        "route {route:?}, question {question:?} is a dynamic choice and no task runs on its \
         options. Add a task with when = {route}.{question} and otherwise = True"
    )]
    UnroutedOptions { route: String, question: String },
    #[error(
        "task {task:?}: when on {route}.{question} lists {label:?}, but that question's options \
         arrive at run time; list only \"uncertain\", or use otherwise = True"
    )]
    WhenNamesDynamicOption {
        task: String,
        route: String,
        question: String,
        label: String,
    },
    #[error(
        "task {task:?}: when on {route}.{question} stands for any option, but that question \
         declares its options; list them"
    )]
    WhenAnyOptionOnDeclared {
        task: String,
        route: String,
        question: String,
    },
    #[error(
        "route task {task:?}, question {question:?}: options = {reference} needs a decision \
         model; a route with a source reads its answers, it does not choose among options"
    )]
    DynamicOptionsOnOutputRoute {
        task: String,
        question: String,
        reference: String,
    },
    #[error(
        "route task {task:?}, question {question:?}: options = {reference} is not read from one \
         of its dependencies"
    )]
    DynamicOptionsNotADependency {
        task: String,
        question: String,
        reference: String,
    },
    #[error(
        "route task {task:?}, question {question:?}: options = {reference} reads a mapped task; \
         options come from an unmapped dependency's field"
    )]
    DynamicOptionsFromMapped {
        task: String,
        question: String,
        reference: String,
    },
    #[error(
        "route task {task:?}, question {question:?}: options = {producer}.{field}, but \
         {producer:?} does not declare {field:?} in emits"
    )]
    DynamicOptionsUndeclared {
        task: String,
        question: String,
        producer: String,
        field: String,
    },
    #[error(
        "route task {task:?}, question {question:?}: options = {reference} is declared \
         {declared}; {expected}"
    )]
    DynamicOptionsWrongType {
        task: String,
        question: String,
        reference: String,
        declared: Box<FieldType>,
        expected: &'static str,
    },
    #[error("task {task:?} declares revise but names no task")]
    ReviseNamesNoTask { task: String },
    #[error("task {task:?} revises unknown task {target:?}")]
    ReviseUnknownTarget { task: String, target: String },
    #[error("task {task:?} names {target:?} twice in revise")]
    ReviseTargetRepeated { task: String, target: String },
    #[error(
        "task {task:?} revises {target:?} but does not depend on it, directly or through other \
         tasks; a reviewer reads the work it sends back"
    )]
    ReviseTargetUnreachable { task: String, target: String },
    #[error("task {task:?}: max_rounds = {got} is outside 2..={MAX_ROUNDS_CEILING}")]
    RoundsOutOfRange { task: String, got: u32 },
    #[error("task {task:?}: loop rounds = {got} is outside 1..={MAX_LOOP_ROUNDS}")]
    LoopRoundsOutOfRange { task: String, got: u32 },
    #[error("task {task:?} decides a loop whose body does not list it")]
    LoopBodyOmitsDecider { task: String },
    #[error("task {task:?}'s loop names {member:?} twice")]
    LoopMemberRepeated { task: String, member: String },
    #[error("task {task:?}'s loop names unknown task {member:?}")]
    LoopUnknownMember { task: String, member: String },
    #[error(
        "task {task:?} loops while its field {field:?} holds, but declares it as {declared}; a \
         loop condition reads a boolean or a list of labels"
    )]
    LoopFieldNotAnswerable {
        task: String,
        field: String,
        declared: String,
    },
    #[error(
        "task {task:?} loops while {field:?} is {label:?}, which is not one of the labels the \
         field declares"
    )]
    LoopLabelUndeclared {
        task: String,
        field: String,
        label: String,
    },
    #[error(
        "task {task:?}'s loop includes {member:?}, a {kind} task; only agent, command, and \
         evaluate tasks take part in a loop"
    )]
    LoopOnUnsupportedTask {
        task: String,
        member: String,
        kind: &'static str,
    },
    #[error(
        "task {task:?}'s loop includes {member:?}, which maps over a list; a round re-runs tasks, \
         not a fan-out"
    )]
    LoopWithFanout { task: String, member: String },
    #[error(
        "tasks {left:?} and {right:?} both run {member:?} in rounds; a task is in at most one loop \
         or revise loop, and they do not nest"
    )]
    LoopBodiesOverlap {
        left: String,
        right: String,
        member: String,
    },
    #[error(
        "task {task:?}'s loop runs {}, but {skipped:?} lies between two of them; list {skipped:?} \
         in the body, or a round would leave it reading a result the loop replaces",
        .body.join(", ")
    )]
    LoopSkipsATask {
        task: String,
        skipped: String,
        body: Vec<String>,
    },
    #[error(
        "task {task:?}'s loop holds both a main-graph task and the epilogue task {member:?}; a \
         body runs in one stage"
    )]
    LoopMixesStages { task: String, member: String },
    #[error(
        "task {task:?}'s loop includes {member:?}, which depends on a task named \"{LOOP_INPUT}\"; \
         a body task receives its round under that name"
    )]
    LoopInputTaken { task: String, member: String },
    #[error("task {task:?}: repair = {got} is outside 0..={MAX_REPAIR_CEILING}")]
    RepairOutOfRange { task: String, got: u32 },
    #[error(
        "task {task:?} is a {kind} task and declares repair; only an agent task's session can be \
         resumed to fix its output, and a {kind} task would produce the same output again"
    )]
    RepairOnUnsupportedTask { task: String, kind: &'static str },
    #[error(
        "task {task:?}'s revise loop includes {member:?}, a {kind} task; only agent, command, and \
         evaluate tasks take part in a revise loop"
    )]
    ReviseOnUnsupportedTask {
        task: String,
        member: String,
        kind: &'static str,
    },
    #[error(
        "task {task:?}'s revise loop includes {member:?}, which maps over a list; a round re-runs \
         tasks, not a fan-out"
    )]
    ReviseWithFanout { task: String, member: String },
    #[error(
        "task {task:?} declares revise and when; a reviewer runs whenever what it revises does, so \
         put the when on a target"
    )]
    WhenOnReviewer { task: String },
    #[error(
        "tasks {left:?} and {right:?} both revise through {member:?}; a task is in at most one \
         revise loop"
    )]
    ReviseBodiesOverlap {
        left: String,
        right: String,
        member: String,
    },
    #[error(
        "task {task:?} revises {target:?}, which is itself a reviewer; revise loops do not nest or \
         chain"
    )]
    NestedRevise { task: String, target: String },
    #[error(
        "task {task:?}'s revise loop runs {}, but {skipped:?} lies between two of them; list \
         {skipped:?} in revise, or a round would leave it reading a result the loop replaces",
        .body.join(", ")
    )]
    ReviseSkipsATask {
        task: String,
        skipped: String,
        body: Vec<String>,
    },
    #[error(
        "task {task:?}: history = {got} is outside 1..={MAX_HISTORY_DEPTH}",
        MAX_HISTORY_DEPTH = crucible_contract::history::MAX_HISTORY_DEPTH
    )]
    HistoryDepthOutOfRange { task: String, got: u32 },
    #[error(
        "task {task:?} declares history, but it is a {kind} task; only agent, command, and \
         evaluate tasks read history"
    )]
    HistoryOnUnsupportedTask { task: String, kind: &'static str },
    #[error(
        "task {task:?} declares a timeout, but {kind} tasks are engine work the runner does not \
         time; only agent, command, and evaluate tasks take one"
    )]
    TimeoutOnUntimedTask { task: String, kind: &'static str },
    #[error("plan has a dependency cycle involving: {}", .tasks.join(", "))]
    DependencyCycle { tasks: Vec<String> },
    #[error(
        "tasks {left:?} and {right:?} share session {session:?} but are not dependency-ordered"
    )]
    UnorderedSession {
        left: String,
        right: String,
        session: String,
    },
}

/// A `when` naming a label its route can never give, because the route's source bounds that
/// question's field to other answers.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error(
    "task {task:?}: {route}.{question} can never be answered {label:?}; {route:?} reads it from \
     {source_task:?}, which declares it {declared}, so it answers only {}",
    .possible.join(", ")
)]
pub struct NeverAnswered {
    pub task: String,
    pub route: String,
    pub question: String,
    pub label: String,
    pub source_task: String,
    pub declared: FieldType,
    pub possible: Vec<String>,
}

/// Whether every value of `declared` is an answer an output-decided route accepts for
/// `question`: one of its labels or `uncertain`, where a boolean answers `yes` or `no` for
/// anything but a score.
fn answers(question: &Question, declared: &FieldType) -> bool {
    declared
        .answers_to(&question.kind)
        .is_some_and(|labels| labels.iter().all(|l| question.resolves_to(l)))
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
    let Declared::Typed(declared) = source.emits.field(question.as_str()) else {
        return None;
    };
    let possible = declared.answers_to(&asked.kind)?;
    possible
        .iter()
        .all(|label| asked.resolves_to(label))
        .then_some((&source.name, declared, possible))
}

fn answerable_types(question: &Question) -> String {
    let labels: Vec<String> = question
        .labels()
        .iter()
        .map(ToString::to_string)
        .chain([UNCERTAIN.to_owned()])
        .collect();
    let labels = format!("labels from {}", labels.join("|"));
    match question.kind {
        QuestionKind::Noul => format!("\"boolean\" or {labels}"),
        QuestionKind::Choice { .. } | QuestionKind::Score { .. } | QuestionKind::Pick { .. } => {
            labels
        }
    }
}

/// An output-decided route's questions as asked. Validation admits a dynamic choice only on a
/// model-decided route, and refuses one here.
pub fn declared_questions(
    task: &TaskName,
    questions: &BTreeMap<QuestionId, CompiledQuestion>,
) -> Result<BTreeMap<QuestionId, Question>, PlanError> {
    questions
        .iter()
        .map(|(id, question)| match question {
            CompiledQuestion::Declared(question) => Ok((id.clone(), question.clone())),
            CompiledQuestion::Dynamic(dynamic) => Err(PlanError::DynamicOptionsOnOutputRoute {
                task: task.0.clone(),
                question: id.to_string(),
                reference: dynamic.options_from.to_string(),
            }),
        })
        .collect()
}

impl PlanError {
    fn all_located(
        mut errors: Vec<(TaskName, PlanError)>,
    ) -> Result<(), Box<(Vec<TaskName>, PlanError)>> {
        match errors.len() {
            0 => Ok(()),
            1 => {
                let (task, error) = errors.remove(0);
                Err(Box::new((vec![task], error)))
            }
            _ => {
                let tasks = errors.iter().map(|(task, _)| task.clone()).collect();
                Err(Box::new((tasks, PlanError::Many { errors })))
            }
        }
    }
}

impl Plan {
    pub fn has_interactive_tasks(&self) -> bool {
        self.tasks.iter().any(|t| {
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

    pub fn interactive_task_names(&self) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|t| {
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
            .map(|t| t.name.0.clone())
            .collect()
    }

    pub fn keep_open_task_names(&self) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|t| {
                matches!(
                    t.task,
                    TaskKind::Agent {
                        keep_open: true,
                        ..
                    }
                )
            })
            .map(|t| t.name.0.clone())
            .collect()
    }

    /// A dynamic choice's `options_from`: a field of an unmapped dependency, typed as a list, or
    /// for a mapped route as an object keyed by element.
    fn validate_options_from(
        &self,
        route: &Task,
        question: &QuestionId,
        source: &OptionSource,
        index: &BTreeMap<&TaskName, usize>,
    ) -> Result<(), PlanError> {
        let task = || route.name.0.clone();
        let question = || question.to_string();
        let reference = || source.to_string();
        let Some(producer) = route
            .depends_on
            .iter()
            .find(|d| d.0 == source.task)
            .and_then(|d| index.get(d))
            .map(|&i| &self.tasks[i])
        else {
            return Err(PlanError::DynamicOptionsNotADependency {
                task: task(),
                question: question(),
                reference: reference(),
            });
        };
        if producer.over.is_some() {
            return Err(PlanError::DynamicOptionsFromMapped {
                task: task(),
                question: question(),
                reference: reference(),
            });
        }
        let (fits, expected): (fn(&FieldType) -> bool, &'static str) = if route.over.is_some() {
            (
                FieldType::is_object,
                "a mapped route reads each element's options from an object keyed by element",
            )
        } else {
            (
                FieldType::is_list,
                "an unmapped route reads its options from a list",
            )
        };
        match producer.emits.field(&source.field) {
            Declared::Unchecked | Declared::Untyped => Ok(()),
            Declared::Omitted => Err(PlanError::DynamicOptionsUndeclared {
                task: task(),
                question: question(),
                producer: producer.name.0.clone(),
                field: source.field.clone(),
            }),
            Declared::Typed(declared) if fits(declared) => Ok(()),
            Declared::Typed(declared) => Err(PlanError::DynamicOptionsWrongType {
                task: task(),
                question: question(),
                reference: reference(),
                declared: Box::new(declared.clone()),
                expected,
            }),
        }
    }

    /// Parse JSON without validating it.
    pub fn from_json_str(s: &str) -> Result<Plan> {
        serde_json::from_str(s).context("PLAN.json does not parse as a plan")
    }

    /// Parse the pack-authored TOML form (`version`, `[budget]`, `[[task]]`).
    pub fn from_toml_str(s: &str) -> Result<Plan> {
        toml::from_str(s).context("plan TOML does not parse")
    }

    /// Validate structure and compute dependency order.
    pub fn validate(self) -> Result<ValidPlan, PlanError> {
        self.validate_located().map_err(|boxed| boxed.1)
    }

    pub(crate) fn validate_located(self) -> Result<ValidPlan, Box<(Vec<TaskName>, PlanError)>> {
        if self.version != 1 {
            return Err(Box::new((
                Vec::new(),
                PlanError::UnsupportedVersion {
                    version: self.version,
                },
            )));
        }
        if self.tasks.is_empty() {
            return Err(Box::new((Vec::new(), PlanError::NoTasks)));
        }
        if !self.budget.usd.is_finite() || self.budget.usd <= 0.0 {
            return Err(Box::new((
                Vec::new(),
                PlanError::NonPositiveBudget {
                    usd: self.budget.usd,
                },
            )));
        }
        let mut index: BTreeMap<&TaskName, usize> = BTreeMap::new();
        let mut session_sandbox: BTreeMap<&str, (&TaskName, Option<&str>)> = BTreeMap::new();
        for t in &self.tasks {
            let Some(session) = &t.session else {
                continue;
            };
            let sandbox = match &t.task {
                TaskKind::Agent { sandbox, .. } => sandbox.as_deref(),
                TaskKind::Engine {
                    op: EngineOp::Propose,
                    ..
                } => None,
                _ => continue,
            };
            let (first, theirs) = *session_sandbox
                .entry(session.as_str())
                .or_insert((&t.name, sandbox));
            if theirs != sandbox {
                return Err(Box::new((
                    vec![first.clone(), t.name.clone()],
                    PlanError::SessionSpansSandboxes {
                        session: session.clone(),
                        first: first.0.clone(),
                        second: t.name.0.clone(),
                    },
                )));
            }
        }
        for (i, t) in self.tasks.iter().enumerate() {
            TaskName::declared(&t.name.0)
                .map_err(|e| Box::new((Vec::new(), PlanError::from(e))))?;
            if index.insert(&t.name, i).is_some() {
                return Err(Box::new((
                    vec![t.name.clone()],
                    PlanError::DuplicateTask {
                        task: t.name.0.clone(),
                    },
                )));
            }
        }
        let mut errors: Vec<(TaskName, PlanError)> = Vec::new();
        for t in &self.tasks {
            let checked = (|| -> Result<(), PlanError> {
                let task = || t.name.0.clone();
                let mut seen = BTreeSet::new();
                for d in &t.depends_on {
                    if d == &t.name {
                        return Err(PlanError::SelfDependency { task: task() });
                    }
                    if !index.contains_key(d) {
                        return Err(PlanError::UnknownDependency {
                            task: task(),
                            dependency: d.0.clone(),
                        });
                    }
                    if !seen.insert(d) {
                        return Err(PlanError::RepeatedDependency {
                            task: task(),
                            dependency: d.0.clone(),
                        });
                    }
                    if crate::plan::ir::RESERVED_INPUTS.contains(&d.0.as_str()) {
                        return Err(PlanError::ReservedDependencyName {
                            task: task(),
                            dependency: d.0.clone(),
                        });
                    }
                    let dependency_stage = index.get(d).map_or(t.stage, |&i| self.tasks[i].stage);
                    if dependency_stage != t.stage {
                        return Err(PlanError::CrossStageDependency {
                            task: task(),
                            stage: t.stage,
                            dependency: d.0.clone(),
                            dependency_stage,
                        });
                    }
                }
                let mut optional = BTreeSet::new();
                for d in &t.optional {
                    if !t.depends_on.contains(d) {
                        return Err(PlanError::OptionalNotADependency {
                            task: task(),
                            dependency: d.0.clone(),
                        });
                    }
                    if !optional.insert(d) {
                        return Err(PlanError::RepeatedOptional {
                            task: task(),
                            dependency: d.0.clone(),
                        });
                    }
                    if let Some(revise) = &t.revise
                        && revise.tasks.contains(d)
                    {
                        return Err(PlanError::OptionalReviseTarget {
                            task: task(),
                            target: d.0.clone(),
                        });
                    }
                }
                if !t.optional.is_empty() && t.join != Join::All {
                    return Err(PlanError::OptionalOutsideAllJoin {
                        task: task(),
                        join: t.join.as_str(),
                    });
                }
                if let Some(depth) = t.history {
                    if !(1..=crucible_contract::history::MAX_HISTORY_DEPTH).contains(&depth) {
                        return Err(PlanError::HistoryDepthOutOfRange {
                            task: task(),
                            got: depth,
                        });
                    }
                    if !matches!(
                        t.task,
                        TaskKind::Agent { .. }
                            | TaskKind::Command { .. }
                            | TaskKind::Evaluate { .. }
                    ) {
                        return Err(PlanError::HistoryOnUnsupportedTask {
                            task: task(),
                            kind: t.task.label(),
                        });
                    }
                }
                if let Some(field) = t
                    .emits
                    .names()
                    .into_iter()
                    .find(|field| RESERVED_OUTPUTS.contains(&field.as_str()))
                {
                    return Err(PlanError::ReservedOutputField {
                        task: task(),
                        field,
                    });
                }
                if t.join == Join::Passed && t.depends_on.is_empty() {
                    return Err(PlanError::JoinPassedWithoutDependencies { task: task() });
                }
                if t.join == Join::Settled {
                    if t.depends_on.is_empty() {
                        return Err(PlanError::JoinSettledWithoutDependencies { task: task() });
                    }
                    if matches!(
                        t.task,
                        TaskKind::TopK { .. } | TaskKind::Report { .. } | TaskKind::Engine { .. }
                    ) {
                        return Err(PlanError::SettledJoinOnFixedContext {
                            task: task(),
                            kind: t.task.label(),
                        });
                    }
                }
                if t.required && t.join == Join::All {
                    for d in &t.depends_on {
                        if index.get(d).is_some_and(|&i| !self.tasks[i].required) {
                            return Err(PlanError::AdvisoryGatesRequired {
                                task: task(),
                                dependency: d.0.clone(),
                            });
                        }
                    }
                }
                if t.timeout.is_some()
                    && !matches!(
                        t.task,
                        TaskKind::Agent { .. }
                            | TaskKind::Command { .. }
                            | TaskKind::Evaluate { .. }
                            | TaskKind::Route {
                                decider: Decider::Human { .. },
                                ..
                            }
                    )
                {
                    return Err(PlanError::TimeoutOnUntimedTask {
                        task: task(),
                        kind: t.task.label(),
                    });
                }
                if let TaskKind::TopK { k, .. } = &t.task {
                    if *k == 0 {
                        return Err(PlanError::TopKZero { task: task() });
                    }
                    if t.depends_on.is_empty() {
                        return Err(PlanError::TopKWithoutDependencies { task: task() });
                    }
                }
                if let TaskKind::Evaluate {
                    threshold,
                    direction,
                    ..
                } = &t.task
                {
                    if threshold.is_some() != direction.is_some() {
                        return Err(PlanError::ThresholdWithoutDirection { task: task() });
                    }
                    if threshold.is_some_and(|value| !value.is_finite()) {
                        return Err(PlanError::NonFiniteThreshold { task: task() });
                    }
                }
                if let TaskKind::Report {
                    result,
                    severity_field,
                    ..
                } = &t.task
                {
                    match (result, severity_field) {
                        (None, Some(field)) => {
                            return Err(PlanError::SeverityWithoutResult {
                                task: task(),
                                field: field.0.clone(),
                            });
                        }
                        (None, None) => {}
                        (Some(result), severity_field) => {
                            let Some(&result_index) = index.get(result) else {
                                return Err(PlanError::UnknownReportResult {
                                    task: task(),
                                    result: result.0.clone(),
                                });
                            };
                            let selected = &self.tasks[result_index];
                            if selected.stage == Stage::Epilogue {
                                return Err(PlanError::EpilogueReportResult {
                                    task: task(),
                                    result: result.0.clone(),
                                });
                            }
                            if let Some(field) = severity_field
                                && !selected.emits.names().contains(&field.0)
                            {
                                return Err(PlanError::UndeclaredSeverityField {
                                    task: task(),
                                    result: result.0.clone(),
                                    field: field.0.clone(),
                                    declared: selected.emits.names(),
                                });
                            }
                        }
                    }
                }
                if let TaskKind::Route { questions, decider } = &t.task {
                    if questions.is_empty() {
                        return Err(PlanError::RouteWithoutQuestions { task: task() });
                    }
                    for (id, question) in questions {
                        question
                            .validate()
                            .map_err(|error| PlanError::InvalidQuestion {
                                task: task(),
                                question: id.to_string(),
                                error,
                            })?;
                        let human = matches!(decider, Decider::Human { .. });
                        if human && id.as_str() == DECISION_KEY {
                            return Err(PlanError::ReservedQuestion {
                                task: task(),
                                question: id.to_string(),
                            });
                        }
                        if let Some(what) = match question.declared().map(|q| &q.kind) {
                            Some(QuestionKind::Pick { .. }) => Some("pick"),
                            Some(QuestionKind::Choice { multiple: true, .. }) => {
                                Some("multiple choice")
                            }
                            _ => None,
                        }
                        .filter(|_| !human)
                        {
                            return Err(PlanError::HumanOnlyQuestion {
                                task: task(),
                                question: id.to_string(),
                                what,
                            });
                        }
                        if let Some(source) = question.pick_source() {
                            let reference = format!("{}.{}", source.task, source.field);
                            let producer = TaskName(source.task.clone());
                            if !t.depends_on.contains(&producer) {
                                return Err(PlanError::PickNotADependency {
                                    task: task(),
                                    question: id.to_string(),
                                    field: reference,
                                });
                            }
                            match self.tasks[index[&producer]].emits.field(&source.field) {
                                Declared::Unchecked | Declared::Untyped => {}
                                Declared::Typed(declared) if declared.is_list() => {
                                    if let Some(why) = declared.item_refusal() {
                                        return Err(PlanError::PickItemsNotStrings {
                                            task: task(),
                                            question: id.to_string(),
                                            field: reference,
                                            declared: Box::new(declared.clone()),
                                            why,
                                        });
                                    }
                                }
                                Declared::Omitted => {
                                    return Err(PlanError::PickFieldOmitted {
                                        task: task(),
                                        question: id.to_string(),
                                        field: reference,
                                    });
                                }
                                Declared::Typed(declared) => {
                                    return Err(PlanError::PickNotAList {
                                        task: task(),
                                        question: id.to_string(),
                                        field: reference,
                                        declared: Box::new(declared.clone()),
                                    });
                                }
                            }
                        }
                        if let Some(source) = question.options_from() {
                            self.validate_options_from(t, id, source, &index)?;
                        }
                    }
                    match decider {
                        Decider::Model { min_confidence, .. } => {
                            if !(*min_confidence > 0.0 && *min_confidence <= 1.0) {
                                return Err(PlanError::MinConfidenceOutOfRange {
                                    task: task(),
                                    got: *min_confidence,
                                });
                            }
                            if t.needs != NEEDS_DECISION {
                                return Err(PlanError::RouteNeeds {
                                    task: task(),
                                    decider: "model",
                                    want: NEEDS_DECISION,
                                    got: t.needs.clone(),
                                });
                            }
                        }
                        Decider::Human { .. } => {
                            if t.needs != NEEDS_HUMAN {
                                return Err(PlanError::RouteNeeds {
                                    task: task(),
                                    decider: "human",
                                    want: NEEDS_HUMAN,
                                    got: t.needs.clone(),
                                });
                            }
                            if t.over.is_some() {
                                return Err(PlanError::HumanRouteWithOver { task: task() });
                            }
                        }
                        Decider::Output { task: source } => {
                            if !t.depends_on.contains(source) {
                                return Err(PlanError::RouteSourceNotADependency {
                                    task: task(),
                                    source_task: source.0.clone(),
                                });
                            }
                            let source_task = &self.tasks[index[source]];
                            let emits = &source_task.emits;
                            let keyed_source = t.over.is_some() && !aligned(t, source_task);
                            if keyed_source && source_task.over.is_some() {
                                return Err(PlanError::RouteSourceMappedUnaligned {
                                    task: task(),
                                    source_task: source.0.clone(),
                                });
                            }
                            for (id, question) in &declared_questions(&t.name, questions)? {
                                if keyed_source {
                                    if let Declared::Typed(declared) = emits.field(id.as_str())
                                        && !declared.is_object()
                                    {
                                        return Err(PlanError::RouteSourceNotKeyed {
                                            task: task(),
                                            route_over: t
                                                .over
                                                .as_ref()
                                                .map(ToString::to_string)
                                                .unwrap_or_default(),
                                            source_task: source.0.clone(),
                                            question: id.to_string(),
                                            declared: Box::new(declared.clone()),
                                        });
                                    }
                                    if emits.field(id.as_str()) != Declared::Omitted {
                                        continue;
                                    }
                                }
                                match emits.field(id.as_str()) {
                                    Declared::Unchecked | Declared::Untyped => {}
                                    Declared::Omitted => {
                                        return Err(PlanError::RouteSourceOmitsQuestion {
                                            task: task(),
                                            source_task: source.0.clone(),
                                            question: id.to_string(),
                                        });
                                    }
                                    Declared::Typed(declared) if answers(question, declared) => {}
                                    Declared::Typed(declared) => {
                                        return Err(PlanError::RouteSourceUnanswerable {
                                            task: task(),
                                            source_task: source.0.clone(),
                                            question: id.to_string(),
                                            declared: Box::new(declared.clone()),
                                            expected: answerable_types(question),
                                        });
                                    }
                                }
                            }
                        }
                    }
                    if t.depends_on.iter().any(|d| d.0 == FILES_INPUT) {
                        return Err(PlanError::RouteDependsOnFiles { task: task() });
                    }
                    if let Decider::Model { files, .. } = decider {
                        for path in files {
                            let declaring: Vec<(&Task, &DeclaredFile)> = t
                                .depends_on
                                .iter()
                                .map(|d| &self.tasks[index[d]])
                                .filter_map(|d| {
                                    Some((d, d.emits_files.iter().find(|f| &f.path == path)?))
                                })
                                .collect();
                            if declaring.is_empty() {
                                return Err(PlanError::RouteFileUndeclared {
                                    task: task(),
                                    path: path.clone(),
                                });
                            }
                            if declaring.iter().all(|(_, f)| f.schema.is_none()) {
                                return Err(PlanError::RouteFileWithoutSchema {
                                    task: task(),
                                    path: path.clone(),
                                });
                            }
                            if declaring
                                .iter()
                                .all(|(d, _)| d.over.is_some() && !aligned(t, d))
                            {
                                return Err(PlanError::RouteFileFromUnaligned {
                                    task: task(),
                                    path: path.clone(),
                                });
                            }
                        }
                    }
                }
                if let Some(when) = &t.when {
                    let route = || when.task.0.clone();
                    let question = || when.question.to_string();
                    if !t.depends_on.contains(&when.task) {
                        return Err(PlanError::WhenNotADependency {
                            task: task(),
                            route: route(),
                        });
                    }
                    let target = &self.tasks[index[&when.task]];
                    let TaskKind::Route { questions, .. } = &target.task else {
                        return Err(PlanError::WhenNotARoute {
                            task: task(),
                            route: route(),
                            kind: target.task.label(),
                        });
                    };
                    if let Some(route_over) = &target.over
                        && !aligned(t, target)
                    {
                        return Err(PlanError::WhenOnUnalignedRoute {
                            task: task(),
                            route: route(),
                            route_over: route_over.to_string(),
                            task_over: match &t.over {
                                Some(over) => format!("maps over {over}"),
                                None => "is not mapped".to_string(),
                            },
                        });
                    }
                    let Some(asked) = questions.get(&when.question) else {
                        return Err(PlanError::WhenUnknownQuestion {
                            task: task(),
                            route: route(),
                            question: question(),
                            declared: questions.keys().map(ToString::to_string).collect(),
                        });
                    };
                    if asked.pick_source().is_some() {
                        return Err(PlanError::WhenOnPick {
                            task: task(),
                            route: route(),
                            question: question(),
                        });
                    }
                    if when.is.is_empty() && !when.any_option {
                        return Err(PlanError::WhenWithoutLabels {
                            task: task(),
                            route: route(),
                            question: question(),
                        });
                    }
                    let dynamic = asked.options_from().is_some();
                    if when.any_option && !dynamic {
                        return Err(PlanError::WhenAnyOptionOnDeclared {
                            task: task(),
                            route: route(),
                            question: question(),
                        });
                    }
                    if dynamic && let Some(label) = when.is.iter().find(|l| !l.is_uncertain()) {
                        return Err(PlanError::WhenNamesDynamicOption {
                            task: task(),
                            route: route(),
                            question: question(),
                            label: label.to_string(),
                        });
                    }
                    let lookup = |name: &TaskName| index.get(name).map(|&i| &self.tasks[i]);
                    let typed = typed_answers(target, &when.question, lookup)
                        .filter(|_| !reads_keyed_source(target, lookup));
                    let mut listed = BTreeSet::new();
                    for label in &when.is {
                        if let Some((source, declared, possible)) = &typed
                            && asked.resolves_to(label)
                            && !possible.contains(label)
                        {
                            return Err(PlanError::WhenNeverAnswered(Box::new(NeverAnswered {
                                task: task(),
                                route: route(),
                                question: question(),
                                label: label.to_string(),
                                source_task: source.0.clone(),
                                declared: (*declared).clone(),
                                possible: possible.iter().map(ToString::to_string).collect(),
                            })));
                        }
                        if !asked.resolves_to(label) {
                            return Err(PlanError::WhenUnknownLabel {
                                task: task(),
                                route: route(),
                                question: question(),
                                label: label.to_string(),
                                declared: asked
                                    .labels()
                                    .iter()
                                    .map(ToString::to_string)
                                    .chain([UNCERTAIN.to_owned()])
                                    .collect(),
                            });
                        }
                        if !listed.insert(label) {
                            return Err(PlanError::WhenRepeatedLabel {
                                task: task(),
                                route: route(),
                                question: question(),
                                label: label.to_string(),
                            });
                        }
                    }
                }
                if !t.emits.is_empty() {
                    if matches!(
                        t.task,
                        TaskKind::TopK { .. } | TaskKind::Route { .. } | TaskKind::Engine { .. }
                    ) {
                        return Err(PlanError::EmitsOnEngineTask {
                            task: task(),
                            kind: t.task.label(),
                        });
                    }
                    let mut fields = BTreeSet::new();
                    for (field, ty) in t.emits.fields() {
                        if field.0.is_empty()
                            || field.0.len() > 64
                            || !field
                                .0
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_')
                        {
                            return Err(PlanError::InvalidOutputField {
                                task: task(),
                                field: field.0.clone(),
                            });
                        }
                        if !fields.insert(&field.0) {
                            return Err(PlanError::DuplicateOutputField {
                                task: task(),
                                field: field.0.clone(),
                            });
                        }
                        if let Some(ty) = ty {
                            ty.validate().map_err(|error| PlanError::InvalidFieldType {
                                task: task(),
                                field: field.0.clone(),
                                error,
                            })?;
                        }
                    }
                }
                // A declared emits that omits `score`, or types it as something other than a number,
                // where a score is read is a wiring bug worth failing before any spend.
                let score = |name: &TaskName| {
                    index
                        .get(name)
                        .map_or(Declared::Unchecked, |&i| self.tasks[i].emits.field("score"))
                };
                let not_numeric =
                    |source: &TaskName, declared: &FieldType| PlanError::ScoreNotNumeric {
                        task: task(),
                        source_task: source.0.clone(),
                        declared: declared.clone(),
                    };
                if matches!(t.task, TaskKind::TopK { .. }) {
                    for d in &t.depends_on {
                        let fixed_without_score = index.get(d).is_some_and(|&i| {
                            matches!(
                                self.tasks[i].task,
                                TaskKind::Engine {
                                    op: EngineOp::Propose | EngineOp::Apply,
                                    ..
                                }
                            )
                        });
                        let declared = if fixed_without_score {
                            Declared::Omitted
                        } else {
                            score(d)
                        };
                        match declared {
                            Declared::Omitted => {
                                return Err(PlanError::TopKSourceOmitsScore {
                                    task: task(),
                                    dependency: d.0.clone(),
                                });
                            }
                            Declared::Typed(declared) if !declared.is_numeric() => {
                                return Err(not_numeric(d, declared));
                            }
                            _ => {}
                        }
                    }
                }
                if let TaskKind::Engine {
                    op: EngineOp::Grade,
                    source,
                    tiebreak,
                } = &t.task
                {
                    for source in source.iter().chain(tiebreak) {
                        match score(source) {
                            Declared::Omitted => {
                                return Err(PlanError::GradeSourceOmitsScore {
                                    task: task(),
                                    from: source.0.clone(),
                                });
                            }
                            Declared::Typed(declared) if !declared.is_numeric() => {
                                return Err(not_numeric(source, declared));
                            }
                            _ => {}
                        }
                    }
                }
                if let TaskKind::Evaluate {
                    threshold: Some(_), ..
                } = &t.task
                {
                    match t.emits.field("score") {
                        Declared::Omitted => {
                            return Err(PlanError::ThresholdedEvaluateOmitsScore { task: task() });
                        }
                        Declared::Typed(declared) if !declared.is_numeric() => {
                            return Err(not_numeric(&t.name, declared));
                        }
                        _ => {}
                    }
                }
                if let Some(session) = &t.session {
                    if session.is_empty()
                        || session.len() > 64
                        || !session
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    {
                        return Err(PlanError::InvalidSessionName {
                            task: task(),
                            session: session.clone(),
                        });
                    }
                    if !matches!(
                        t.task,
                        TaskKind::Agent { .. }
                            | TaskKind::Engine {
                                op: EngineOp::Propose,
                                ..
                            }
                    ) {
                        return Err(PlanError::SessionOnUnsupportedTask { task: task() });
                    }
                    if t.isolation.is_some() {
                        return Err(PlanError::SessionWithIsolation {
                            task: task(),
                            session: session.clone(),
                        });
                    }
                }
                match (&t.over, t.max_fanout) {
                    (None, None) => {}
                    (None, Some(_)) => return Err(PlanError::FanoutWithoutOver { task: task() }),
                    (Some(reference), None) => {
                        return Err(PlanError::OverWithoutFanout {
                            task: task(),
                            reference: reference.to_string(),
                        });
                    }
                    (Some(reference), Some(width)) => {
                        if !t.depends_on.contains(&reference.task) {
                            return Err(PlanError::OverNotADependency {
                                task: task(),
                                reference: reference.to_string(),
                                producer: reference.task.0.clone(),
                            });
                        }
                        let producer = &self.tasks[index[&reference.task]];
                        match producer.emits.field(&reference.field.0) {
                            Declared::Unchecked | Declared::Untyped => {}
                            Declared::Typed(declared) if declared.is_list() => {
                                if let Some(why) = declared.item_refusal() {
                                    return Err(PlanError::OverItemsNotStrings {
                                        task: task(),
                                        reference: reference.to_string(),
                                        producer: reference.task.0.clone(),
                                        declared: Box::new(declared.clone()),
                                        why,
                                    });
                                }
                            }
                            Declared::Omitted => {
                                return Err(PlanError::OverFieldOmitted {
                                    task: task(),
                                    reference: reference.to_string(),
                                    producer: reference.task.0.clone(),
                                    field: reference.field.0.clone(),
                                });
                            }
                            Declared::Typed(declared) => {
                                return Err(PlanError::OverNotAList {
                                    task: task(),
                                    reference: reference.to_string(),
                                    producer: reference.task.0.clone(),
                                    declared: declared.clone(),
                                });
                            }
                        }
                        if width == 0 || width > MAX_FANOUT_CEILING {
                            return Err(PlanError::FanoutOutOfRange {
                                task: task(),
                                got: width,
                            });
                        }
                        if let Some(session) = &t.session {
                            return Err(PlanError::OverWithSession {
                                task: task(),
                                reference: reference.to_string(),
                                session: session.clone(),
                            });
                        }
                    }
                }
                if !t.keyed.is_empty() && t.over.is_none() {
                    return Err(PlanError::KeyedWithoutOver { task: task() });
                }
                for reference in &t.keyed {
                    let keyed = || reference.to_string();
                    if !t.depends_on.contains(&reference.task) {
                        return Err(PlanError::KeyedNotADependency {
                            task: task(),
                            reference: keyed(),
                        });
                    }
                    let producer = &self.tasks[index[&reference.task]];
                    if producer.over.is_some() {
                        return Err(PlanError::KeyedFromMapped {
                            task: task(),
                            reference: keyed(),
                        });
                    }
                    match producer.emits.field(&reference.field.0) {
                        Declared::Untyped => {}
                        Declared::Typed(declared) if declared.is_object() => {}
                        Declared::Typed(declared) => {
                            return Err(PlanError::KeyedNotObject {
                                task: task(),
                                reference: keyed(),
                                declared: Box::new(declared.clone()),
                            });
                        }
                        Declared::Unchecked | Declared::Omitted => {
                            return Err(PlanError::KeyedUndeclared {
                                task: task(),
                                reference: keyed(),
                                producer: reference.task.0.clone(),
                                field: reference.field.0.clone(),
                            });
                        }
                    }
                }
                if t.repair > MAX_REPAIR_CEILING {
                    return Err(PlanError::RepairOutOfRange {
                        task: task(),
                        got: t.repair,
                    });
                }
                if t.repair > 0 && !matches!(t.task, TaskKind::Agent { .. }) {
                    return Err(PlanError::RepairOnUnsupportedTask {
                        task: task(),
                        kind: t.task.label(),
                    });
                }
                if let Some(revise) = &t.revise {
                    if t.when.is_some() {
                        return Err(PlanError::WhenOnReviewer { task: task() });
                    }
                    if !(2..=MAX_ROUNDS_CEILING).contains(&revise.max_rounds) {
                        return Err(PlanError::RoundsOutOfRange {
                            task: task(),
                            got: revise.max_rounds,
                        });
                    }
                    if revise.tasks.is_empty() {
                        return Err(PlanError::ReviseNamesNoTask { task: task() });
                    }
                    for (i, target) in revise.tasks.iter().enumerate() {
                        if revise.tasks[..i].contains(target) {
                            return Err(PlanError::ReviseTargetRepeated {
                                task: task(),
                                target: target.0.clone(),
                            });
                        }
                        if !index.contains_key(target) {
                            return Err(PlanError::ReviseUnknownTarget {
                                task: task(),
                                target: target.0.clone(),
                            });
                        }
                    }
                }
                if let Some(looped) = &t.loop_while {
                    if !(1..=MAX_LOOP_ROUNDS).contains(&looped.rounds) {
                        return Err(PlanError::LoopRoundsOutOfRange {
                            task: task(),
                            got: looped.rounds,
                        });
                    }
                    if !looped.body.contains(&t.name) {
                        return Err(PlanError::LoopBodyOmitsDecider { task: task() });
                    }
                    for (i, member) in looped.body.iter().enumerate() {
                        if looped.body[..i].contains(member) {
                            return Err(PlanError::LoopMemberRepeated {
                                task: task(),
                                member: member.0.clone(),
                            });
                        }
                        if !index.contains_key(member) {
                            return Err(PlanError::LoopUnknownMember {
                                task: task(),
                                member: member.0.clone(),
                            });
                        }
                    }
                    let field = &looped.again.field.0;
                    let not_answerable = |declared: String| PlanError::LoopFieldNotAnswerable {
                        task: task(),
                        field: field.clone(),
                        declared,
                    };
                    match (t.emits.field(field), looped.again.is.as_slice()) {
                        (Declared::Typed(FieldType::Boolean), []) => {}
                        (Declared::Typed(FieldType::OneOf(declared)), [_, ..]) => {
                            if let Some(label) =
                                looped.again.is.iter().find(|l| !declared.contains(l))
                            {
                                return Err(PlanError::LoopLabelUndeclared {
                                    task: task(),
                                    field: field.clone(),
                                    label: label.to_string(),
                                });
                            }
                        }
                        (Declared::Typed(ty), _) => return Err(not_answerable(ty.to_string())),
                        (Declared::Untyped, _) => return Err(not_answerable("untyped".to_owned())),
                        (Declared::Unchecked | Declared::Omitted, _) => {
                            return Err(not_answerable("undeclared".to_owned()));
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = checked {
                errors.push((t.name.clone(), error));
            }
        }
        let conditional = may_settle_not_taken(&self.tasks);
        for t in &self.tasks {
            if let Some(d) = t.optional.iter().find(|d| !conditional.contains(d)) {
                errors.push((
                    t.name.clone(),
                    PlanError::OptionalNeverNotTaken {
                        task: t.name.0.clone(),
                        dependency: d.0.clone(),
                    },
                ));
            }
        }
        PlanError::all_located(std::mem::take(&mut errors))?;
        let mut handled: BTreeMap<(&TaskName, &QuestionId), (BTreeSet<&Label>, bool)> =
            BTreeMap::new();
        for t in &self.tasks {
            if let Some(when) = &t.when {
                let (labels, any_option) = handled.entry((&when.task, &when.question)).or_default();
                labels.extend(&when.is);
                *any_option |= when.any_option;
            }
        }
        for ((route, question), (listed, any_option)) in &handled {
            let route_task = &self.tasks[index[route]];
            let TaskKind::Route { questions, .. } = &route_task.task else {
                continue;
            };
            let Some(asked) = questions.get(question) else {
                continue;
            };
            if asked.options_from().is_some() && !any_option {
                errors.push((
                    (*route).clone(),
                    PlanError::UnroutedOptions {
                        route: route.0.clone(),
                        question: question.to_string(),
                    },
                ));
                continue;
            }
            let lookup = |name: &TaskName| index.get(name).map(|&i| &self.tasks[i]);
            let possible = typed_answers(route_task, question, lookup)
                .filter(|_| !reads_keyed_source(route_task, lookup))
                .map(|(_, _, possible)| possible);
            let unrouted: Vec<String> = asked
                .labels()
                .into_iter()
                .chain([Label::uncertain()])
                .filter(|l| {
                    possible
                        .as_ref()
                        .is_none_or(|possible| possible.contains(l))
                })
                .filter(|l| !listed.contains(l) && !asked.drop().contains(l))
                .map(|l| l.to_string())
                .collect();
            if !unrouted.is_empty() {
                errors.push((
                    (*route).clone(),
                    PlanError::UnroutedLabels {
                        route: route.0.clone(),
                        question: question.to_string(),
                        labels: unrouted,
                    },
                ));
            }
        }
        PlanError::all_located(std::mem::take(&mut errors))?;
        // Kahn's algorithm; leftovers mean a cycle. The ready set is a min-heap on the
        // declaration index so the order is deterministic and declaration-stable: ties
        // dispatch in the order the author wrote them, which the UI, the cache, and the
        // budget cutoff all depend on.
        let n = self.tasks.len();
        let mut indegree = vec![0usize; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, t) in self.tasks.iter().enumerate() {
            indegree[i] = t.depends_on.len();
            for d in &t.depends_on {
                dependents[index[d]].push(i);
            }
        }
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let mut ready: BinaryHeap<Reverse<usize>> =
            (0..n).filter(|&i| indegree[i] == 0).map(Reverse).collect();
        let mut topo = Vec::with_capacity(n);
        while let Some(Reverse(i)) = ready.pop() {
            topo.push(i);
            for &j in &dependents[i] {
                indegree[j] -= 1;
                if indegree[j] == 0 {
                    ready.push(Reverse(j));
                }
            }
        }
        if topo.len() != n {
            let tasks: Vec<String> = (0..n)
                .filter(|&i| indegree[i] > 0)
                .map(|i| self.tasks[i].name.0.clone())
                .collect();
            let names = tasks.iter().cloned().map(TaskName).collect();
            return Err(Box::new((names, PlanError::DependencyCycle { tasks })));
        }
        // One native conversation is serial, so shared sessions require an ordering path.
        let reaches = |from: usize, to: usize| {
            let mut stack = vec![from];
            let mut seen = BTreeSet::new();
            while let Some(i) = stack.pop() {
                if !seen.insert(i) {
                    continue;
                }
                for dependent in &dependents[i] {
                    if *dependent == to {
                        return true;
                    }
                    stack.push(*dependent);
                }
            }
            false
        };
        let mut sessions: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (i, task) in self.tasks.iter().enumerate() {
            if let Some(session) = task.session.as_deref() {
                sessions.entry(session).or_default().push(i);
            }
        }
        for (session, tasks) in sessions {
            for (offset, left) in tasks.iter().enumerate() {
                for right in &tasks[offset + 1..] {
                    if !reaches(*left, *right) && !reaches(*right, *left) {
                        errors.push((
                            self.tasks[*right].name.clone(),
                            PlanError::UnorderedSession {
                                left: self.tasks[*left].name.0.clone(),
                                right: self.tasks[*right].name.0.clone(),
                                session: session.to_owned(),
                            },
                        ));
                    }
                }
            }
        }
        let mut loop_of: BTreeMap<&TaskName, &TaskName> = BTreeMap::new();
        for t in &self.tasks {
            let Some(revise) = &t.revise else { continue };
            let checked = (|| -> Result<(), PlanError> {
                let reviewer = index[&t.name];
                let body: Vec<usize> = revise
                    .tasks
                    .iter()
                    .map(|target| index[target])
                    .chain([reviewer])
                    .collect();
                for &target in &body[..body.len() - 1] {
                    if !reaches(target, reviewer) {
                        return Err(PlanError::ReviseTargetUnreachable {
                            task: t.name.0.clone(),
                            target: self.tasks[target].name.0.clone(),
                        });
                    }
                }
                for &m in &body {
                    let member = &self.tasks[m];
                    let offending = || (t.name.0.clone(), member.name.0.clone());
                    if !matches!(
                        member.task,
                        TaskKind::Agent { .. }
                            | TaskKind::Command { .. }
                            | TaskKind::Evaluate { .. }
                    ) {
                        let (task, member_name) = offending();
                        return Err(PlanError::ReviseOnUnsupportedTask {
                            task,
                            member: member_name,
                            kind: member.task.label(),
                        });
                    }
                    if member.over.is_some() {
                        let (task, member) = offending();
                        return Err(PlanError::ReviseWithFanout { task, member });
                    }
                    if m != reviewer && member.revise.is_some() {
                        let (task, target) = offending();
                        return Err(PlanError::NestedRevise { task, target });
                    }
                    if let Some(other) = loop_of.insert(&member.name, &t.name) {
                        return Err(PlanError::ReviseBodiesOverlap {
                            left: other.0.clone(),
                            right: t.name.0.clone(),
                            member: member.name.0.clone(),
                        });
                    }
                }
                if let Some(skipped) = (0..n).find(|&x| {
                    !body.contains(&x)
                        && body.iter().any(|&from| reaches(from, x))
                        && body.iter().any(|&to| reaches(x, to))
                }) {
                    return Err(PlanError::ReviseSkipsATask {
                        task: t.name.0.clone(),
                        skipped: self.tasks[skipped].name.0.clone(),
                        body: body.iter().map(|&m| self.tasks[m].name.0.clone()).collect(),
                    });
                }
                Ok(())
            })();
            if let Err(error) = checked {
                errors.push((t.name.clone(), error));
            }
        }
        for t in &self.tasks {
            let Some(looped) = &t.loop_while else {
                continue;
            };
            let checked = (|| -> Result<(), PlanError> {
                let body: Vec<usize> = looped.body.iter().map(|member| index[member]).collect();
                for &m in &body {
                    let member = &self.tasks[m];
                    let offending = || (t.name.0.clone(), member.name.0.clone());
                    if !matches!(
                        member.task,
                        TaskKind::Agent { .. }
                            | TaskKind::Command { .. }
                            | TaskKind::Evaluate { .. }
                    ) {
                        let (task, member_name) = offending();
                        return Err(PlanError::LoopOnUnsupportedTask {
                            task,
                            member: member_name,
                            kind: member.task.label(),
                        });
                    }
                    if member.over.is_some() {
                        let (task, member) = offending();
                        return Err(PlanError::LoopWithFanout { task, member });
                    }
                    if member.stage != t.stage {
                        let (task, member) = offending();
                        return Err(PlanError::LoopMixesStages { task, member });
                    }
                    if member.depends_on.iter().any(|d| d.0 == LOOP_INPUT) {
                        let (task, member) = offending();
                        return Err(PlanError::LoopInputTaken { task, member });
                    }
                    if let Some(other) = loop_of.insert(&member.name, &t.name) {
                        return Err(PlanError::LoopBodiesOverlap {
                            left: other.0.clone(),
                            right: t.name.0.clone(),
                            member: member.name.0.clone(),
                        });
                    }
                }
                if let Some(skipped) = (0..n).find(|&x| {
                    !body.contains(&x)
                        && body.iter().any(|&from| reaches(from, x))
                        && body.iter().any(|&to| reaches(x, to))
                }) {
                    return Err(PlanError::LoopSkipsATask {
                        task: t.name.0.clone(),
                        skipped: self.tasks[skipped].name.0.clone(),
                        body: body.iter().map(|&m| self.tasks[m].name.0.clone()).collect(),
                    });
                }
                Ok(())
            })();
            if let Err(error) = checked {
                errors.push((t.name.clone(), error));
            }
        }
        PlanError::all_located(errors)?;
        Ok(ValidPlan { plan: self, topo })
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::*;
    use serde_json::json;

    fn agent(name: &str, deps: &[&str]) -> Task {
        Task {
            name: name.into(),
            task: TaskKind::Agent {
                prompt: "p".into(),
                harness: None,
                model: None,
                effort: None,
                sandbox: None,
                interactive: false,
                keep_open: false,
            },
            depends_on: deps.iter().map(|d| (*d).into()).collect(),
            session: None,
            needs: "any".into(),
            required: true,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            loop_while: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        }
    }

    fn plan(tasks: Vec<Task>) -> Plan {
        Plan {
            version: 1,
            reason: None,
            budget: PlanBudget { usd: 5.0 },
            params: BTreeMap::new(),
            tasks,
        }
    }

    fn label(s: &str) -> Label {
        Label::new(s).unwrap()
    }

    fn qid(s: &str) -> QuestionId {
        QuestionId::new(s).unwrap()
    }

    fn area_question(drop: &[&str]) -> Question {
        use crucible_contract::decision::{ChoiceOption, QuestionKind};
        Question {
            instructions: "Which component?".into(),
            kind: QuestionKind::Choice {
                options: ["scheduler", "frontend"]
                    .iter()
                    .map(|o| ChoiceOption {
                        label: label(o),
                        description: None,
                    })
                    .collect(),
                multiple: false,
            },
            drop: drop.iter().map(|l| label(l)).collect(),
        }
    }

    fn model_route(name: &str, deps: &[&str], drop: &[&str]) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("area"), area_question(drop).into())]),
                decider: Decider::Model {
                    min_confidence: 0.8,
                    files: Vec::new(),
                },
            },
            needs: NEEDS_DECISION.into(),
            ..agent(name, deps)
        }
    }

    fn output_route(name: &str, source: &str, drop: &[&str]) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("area"), area_question(drop).into())]),
                decider: Decider::Output {
                    task: source.into(),
                },
            },
            ..agent(name, &[source])
        }
    }

    fn on(mut task: Task, route: &str, question: &str, is: &[&str]) -> Task {
        task.when = Some(When {
            task: route.into(),
            question: qid(question),
            is: is.iter().map(|l| label(l)).collect(),
            any_option: false,
        });
        task
    }

    fn routed() -> Vec<Task> {
        vec![
            agent("scan", &[]),
            model_route("gate", &["scan"], &[]),
            on(agent("fix", &["gate"]), "gate", "area", &["scheduler"]),
            on(
                agent("punt", &["gate"]),
                "gate",
                "area",
                &["frontend", "uncertain"],
            ),
        ]
    }

    #[test]
    fn a_thresholded_evaluate_parses_from_json() {
        let json = r#"{"version":1,"budget":{"usd":5.0},"task":[{"name":"e","kind":"evaluate","command":"x","threshold":0.5,"direction":"higher"}]}"#;
        let plan = Plan::from_json_str(json).unwrap();
        let TaskKind::Evaluate { threshold, .. } = &plan.tasks[0].task else {
            panic!("e is not an evaluate");
        };
        assert_eq!(*threshold, Some(0.5));
    }

    #[test]
    fn a_fully_routed_question_validates() {
        plan(routed()).validate().unwrap();
    }

    fn optional_on(mut task: Task, optional: &[&str]) -> Task {
        task.optional = optional.iter().map(|d| (*d).into()).collect();
        task
    }

    #[test]
    fn an_optional_dependency_on_a_conditional_task_validates_and_round_trips() {
        let mut tasks = routed();
        tasks.push(optional_on(agent("report", &["scan", "fix"]), &["fix"]));
        tasks.push(agent("verify", &["fix"]));
        tasks.push(optional_on(agent("summary", &["verify"]), &["verify"]));
        let original = plan(tasks);
        let text = toml::to_string(&original).unwrap();
        assert!(text.contains(r#"optional = ["fix"]"#), "{text}");
        let json = serde_json::to_value(&original).unwrap();
        assert!(json["task"][0].get("optional").is_none(), "{json}");
        for back in [
            Plan::from_toml_str(&text).unwrap(),
            Plan::from_json_str(&json.to_string()).unwrap(),
        ] {
            assert_eq!(back.tasks[4].optional, vec![TaskName::from("fix")]);
            assert_eq!(back.tasks[6].optional, vec![TaskName::from("verify")]);
            back.validate().unwrap();
        }
    }

    #[test]
    fn an_optional_dependency_is_refused_where_it_cannot_apply() {
        let with = |task: Task| {
            let mut tasks = routed();
            tasks.push(task);
            plan(tasks).validate().unwrap_err()
        };
        assert_eq!(
            with(optional_on(agent("report", &["scan"]), &["fix"])),
            PlanError::OptionalNotADependency {
                task: "report".into(),
                dependency: "fix".into(),
            }
        );
        assert_eq!(
            with(optional_on(agent("report", &["fix"]), &["fix", "fix"])),
            PlanError::RepeatedOptional {
                task: "report".into(),
                dependency: "fix".into(),
            }
        );
        for join in [Join::Passed, Join::Settled] {
            let mut report = optional_on(agent("report", &["fix"]), &["fix"]);
            report.join = join;
            assert_eq!(
                with(report),
                PlanError::OptionalOutsideAllJoin {
                    task: "report".into(),
                    join: join.as_str(),
                }
            );
        }
        assert_eq!(
            with(optional_on(agent("report", &["scan", "fix"]), &["scan"])),
            PlanError::OptionalNeverNotTaken {
                task: "report".into(),
                dependency: "scan".into(),
            }
        );

        let mut tasks = routed();
        tasks.push(optional_on(agent("report", &["fix"]), &["fix"]));
        tasks.push(optional_on(agent("tail", &["report"]), &["report"]));
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::OptionalNeverNotTaken {
                task: "tail".into(),
                dependency: "report".into(),
            },
            "a task that dispatches past every untaken dependency is not conditional"
        );

        let mut tasks = routed();
        tasks.push(optional_on(reviewer("check", &["fix"], "fix", 3), &["fix"]));
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::OptionalReviseTarget {
                task: "check".into(),
                target: "fix".into(),
            }
        );
    }

    #[test]
    fn a_route_and_its_when_round_trip_through_toml_and_json() {
        let original = plan(routed());
        let text = toml::to_string(&original).unwrap();
        let from_toml = Plan::from_toml_str(&text).unwrap();
        let from_json = Plan::from_json_str(&serde_json::to_string(&original).unwrap()).unwrap();
        for back in [from_toml, from_json] {
            assert_eq!(back.tasks[2].when, original.tasks[2].when);
            let TaskKind::Route { questions, decider } = &back.tasks[1].task else {
                panic!("gate is not a route");
            };
            assert_eq!(questions[&qid("area")], area_question(&[]).into());
            assert_eq!(
                *decider,
                Decider::Model {
                    min_confidence: 0.8,
                    files: Vec::new(),
                }
            );
            back.validate().unwrap();
        }
    }

    #[test]
    fn an_integer_min_confidence_parses_from_toml() {
        let text = toml::to_string(&plan(routed()))
            .unwrap()
            .replace("min_confidence = 0.8", "min_confidence = 1");
        Plan::from_toml_str(&text).unwrap().validate().unwrap();
    }

    /// A frozen plan carries its bound values, so whatever loads it back gives every command
    /// the same ones, each in the type it was bound with.
    #[test]
    fn bound_params_round_trip_through_toml_and_json_in_their_types() {
        let mut original = plan(vec![agent("a", &[])]);
        original.params = BTreeMap::from([
            (
                "url".to_string(),
                ParamValue::String("https://x.test".into()),
            ),
            ("steps".to_string(), ParamValue::Int(3)),
            ("ratio".to_string(), ParamValue::Number(2.0)),
            ("dry_run".to_string(), ParamValue::Bool(false)),
            (
                "labels".to_string(),
                ParamValue::StringList(vec!["ci".into()]),
            ),
        ]);
        let text = toml::to_string(&original).unwrap();
        let from_toml = Plan::from_toml_str(&text).unwrap();
        let from_json = Plan::from_json_str(&serde_json::to_string(&original).unwrap()).unwrap();
        for back in [from_toml, from_json] {
            assert_eq!(back.params, original.params);
        }

        let bare = toml::to_string(&plan(vec![agent("a", &[])])).unwrap();
        assert!(!bare.contains("params"), "{bare}");
    }

    #[test]
    fn a_task_without_when_serializes_without_the_key() {
        let text = toml::to_string(&plan(vec![agent("a", &[])])).unwrap();
        assert!(!text.contains("when"), "{text}");
    }

    #[test]
    fn a_route_needs_questions() {
        let mut gate = model_route("gate", &[], &[]);
        gate.task = TaskKind::Route {
            questions: BTreeMap::new(),
            decider: Decider::Model {
                min_confidence: 0.8,
                files: Vec::new(),
            },
        };
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::RouteWithoutQuestions {
                task: "gate".into()
            }
        );
    }

    #[test]
    fn a_route_rejects_an_invalid_question() {
        let mut gate = model_route("gate", &[], &["ghost"]);
        assert_eq!(
            plan(vec![gate.clone()]).validate().unwrap_err(),
            PlanError::InvalidQuestion {
                task: "gate".into(),
                question: "area".into(),
                error: QuestionError::UnknownDrop {
                    label: label("ghost")
                },
            }
        );
        if let TaskKind::Route { questions, .. } = &mut gate.task {
            let Some(CompiledQuestion::Declared(q)) = questions.get_mut(&qid("area")) else {
                panic!("area is declared");
            };
            q.drop.clear();
            q.instructions = String::new();
        }
        assert!(matches!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::InvalidQuestion {
                error: QuestionError::EmptyInstructions,
                ..
            }
        ));
    }

    #[test]
    fn min_confidence_must_lie_in_zero_exclusive_to_one_inclusive() {
        for (value, ok) in [
            (0.0, false),
            (-0.5, false),
            (1.01, false),
            (f64::NAN, false),
            (0.01, true),
            (1.0, true),
        ] {
            let mut gate = model_route("gate", &[], &[]);
            if let TaskKind::Route { decider, .. } = &mut gate.task {
                *decider = Decider::Model {
                    min_confidence: value,
                    files: Vec::new(),
                };
            }
            let got = plan(vec![gate]).validate();
            assert_eq!(got.is_ok(), ok, "min_confidence = {value}");
            if !ok {
                assert!(matches!(
                    got.unwrap_err(),
                    PlanError::MinConfidenceOutOfRange { .. }
                ));
            }
        }
    }

    #[test]
    fn a_model_route_must_need_decision_and_an_output_route_need_not() {
        let mut gate = model_route("gate", &[], &[]);
        gate.needs = "any".into();
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::RouteNeeds {
                task: "gate".into(),
                decider: "model",
                want: NEEDS_DECISION,
                got: "any".into()
            }
        );
        plan(vec![
            agent("classify", &[]),
            output_route("gate", "classify", &[]),
        ])
        .validate()
        .unwrap();
    }

    #[test]
    fn a_human_route_must_need_human() {
        let mut gate = model_route("gate", &[], &[]);
        if let TaskKind::Route { decider, .. } = &mut gate.task {
            *decider = Decider::Human { review: None };
        }
        gate.needs = NEEDS_DECISION.into();
        assert_eq!(
            plan(vec![gate.clone()]).validate().unwrap_err(),
            PlanError::RouteNeeds {
                task: "gate".into(),
                decider: "human",
                want: NEEDS_HUMAN,
                got: NEEDS_DECISION.into()
            }
        );
        gate.needs = NEEDS_HUMAN.into();
        plan(vec![gate]).validate().unwrap();
    }

    #[test]
    fn a_human_route_round_trips_through_toml_with_its_review() {
        let decider = Decider::Human {
            review: Some("reviews/gate.md.j2".into()),
        };
        let text = toml::to_string(&decider).unwrap();
        assert_eq!(toml::from_str::<Decider>(&text).unwrap(), decider);
        let bare = toml::to_string(&Decider::Human { review: None }).unwrap();
        assert!(!bare.contains("review"), "{bare}");
    }

    #[test]
    fn a_human_route_does_not_spend() {
        let gate = human_route("gate", &[], &[("pick", pick_question("a", "items", false))]);
        assert!(!gate.task.spends());
    }

    /// One task of every kind that differs on whether it asks a model.
    fn every_kind() -> Vec<Task> {
        let propose = Task {
            task: TaskKind::Engine {
                op: EngineOp::Propose,
                source: None,
                tiebreak: None,
            },
            ..agent("propose", &[])
        };
        vec![
            agent("scan", &[]),
            model_route("gate", &["scan"], &[]),
            propose,
            human_route(
                "human",
                &[],
                &[("pick", pick_question("a", "items", false))],
            ),
            output_route("read", "scan", &[]),
        ]
    }

    #[test]
    fn model_ask_names_what_each_spending_task_asks() {
        let tasks = every_kind();
        let asks: Vec<(&str, ModelAsk)> = tasks
            .iter()
            .filter_map(|t| Some((t.name.0.as_str(), t.task.model_ask()?)))
            .collect();
        assert_eq!(
            asks,
            [
                ("scan", ModelAsk::AgentTurn),
                ("gate", ModelAsk::DecisionRoute),
                ("propose", ModelAsk::ProposeTurn),
            ]
        );
    }

    #[test]
    fn model_ask_agrees_with_spends_over_every_kind() {
        for task in every_kind() {
            assert_eq!(
                task.task.spends(),
                task.task.model_ask().is_some(),
                "{}",
                task.name.0
            );
        }
    }

    fn human_route(name: &str, deps: &[&str], questions: &[(&str, Question)]) -> Task {
        Task {
            task: TaskKind::Route {
                questions: questions
                    .iter()
                    .map(|(id, q)| (qid(id), q.clone().into()))
                    .collect(),
                decider: Decider::Human { review: None },
            },
            needs: NEEDS_HUMAN.into(),
            ..agent(name, deps)
        }
    }

    fn pick_question(task: &str, field: &str, multiple: bool) -> Question {
        Question {
            instructions: "which?".into(),
            kind: QuestionKind::Pick {
                source: crucible_contract::decision::OptionSource {
                    task: task.into(),
                    field: field.into(),
                },
                multiple,
            },
            drop: Vec::new(),
        }
    }

    fn multiple_area() -> Question {
        let mut q = area_question(&[]);
        if let QuestionKind::Choice { multiple, .. } = &mut q.kind {
            *multiple = true;
        }
        q
    }

    #[test]
    fn only_a_human_route_takes_a_pick_or_a_multiple_choice() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("nodes", FieldType::List)]);
        for (question, what) in [
            (pick_question("scan", "nodes", false), "pick"),
            (multiple_area(), "multiple choice"),
        ] {
            let mut gate = model_route("gate", &["scan"], &[]);
            if let TaskKind::Route { questions, .. } = &mut gate.task {
                questions.insert(qid("area"), question.clone().into());
            }
            assert_eq!(
                plan(vec![scan.clone(), gate]).validate().unwrap_err(),
                PlanError::HumanOnlyQuestion {
                    task: "gate".into(),
                    question: "area".into(),
                    what,
                }
            );
            let mut gate = output_route("gate", "scan", &[]);
            if let TaskKind::Route { questions, .. } = &mut gate.task {
                questions.insert(qid("area"), question.clone().into());
            }
            assert!(matches!(
                plan(vec![scan.clone(), gate]).validate().unwrap_err(),
                PlanError::HumanOnlyQuestion { .. }
            ));
            let gate = human_route("gate", &["scan"], &[("area", question)]);
            let routed = on(
                agent("go", &["gate"]),
                "gate",
                "area",
                &["frontend", "scheduler", "uncertain"],
            );
            let tasks = if what == "pick" {
                vec![scan.clone(), gate]
            } else {
                vec![scan.clone(), gate, routed]
            };
            plan(tasks).validate().unwrap();
        }
    }

    #[test]
    fn a_human_route_may_not_map_over_a_list() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("items", FieldType::List)]);
        let mut gate = human_route("gate", &["scan"], &[("area", area_question(&[]))]);
        gate.over = Some(OutputRef {
            task: "scan".into(),
            field: OutputField("items".into()),
        });
        gate.max_fanout = Some(4);
        assert_eq!(
            plan(vec![scan, gate]).validate().unwrap_err(),
            PlanError::HumanRouteWithOver {
                task: "gate".into()
            }
        );
    }

    #[test]
    fn a_human_route_may_not_ask_a_question_named_decision() {
        let gate = human_route("gate", &[], &[("decision", area_question(&[]))]);
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::ReservedQuestion {
                task: "gate".into(),
                question: "decision".into(),
            }
        );
    }

    #[test]
    fn a_pick_reads_a_list_of_strings_from_a_dependency() {
        let gate = |deps: &[&str]| {
            human_route(
                "gate",
                deps,
                &[("nodes", pick_question("scan", "nodes", true))],
            )
        };
        let scan = |emits: Emits| Task {
            emits,
            ..agent("scan", &[])
        };
        assert!(matches!(
            plan(vec![scan(Emits::default()), gate(&[])])
                .validate()
                .unwrap_err(),
            PlanError::PickNotADependency { .. }
        ));
        assert!(matches!(
            plan(vec![scan(fields(&["other"])), gate(&["scan"])])
                .validate()
                .unwrap_err(),
            PlanError::PickFieldOmitted { .. }
        ));
        assert!(matches!(
            plan(vec![
                scan(typed(&[("nodes", FieldType::String)])),
                gate(&["scan"])
            ])
            .validate()
            .unwrap_err(),
            PlanError::PickNotAList { .. }
        ));
        let numbers = crucible_contract::emits::JsonSchema::new(
            serde_json::json!({"type": "array", "items": {"type": "integer"}}),
        )
        .unwrap();
        assert!(matches!(
            plan(vec![
                scan(typed(&[("nodes", FieldType::Schema(numbers))])),
                gate(&["scan"])
            ])
            .validate()
            .unwrap_err(),
            PlanError::PickItemsNotStrings { .. }
        ));
        for emits in [
            Emits::default(),
            fields(&["nodes"]),
            typed(&[("nodes", FieldType::List)]),
        ] {
            plan(vec![scan(emits), gate(&["scan"])]).validate().unwrap();
        }
    }

    #[test]
    fn no_when_routes_on_a_pick() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("nodes", FieldType::List)]);
        let gate = human_route(
            "gate",
            &["scan"],
            &[("nodes", pick_question("scan", "nodes", false))],
        );
        let go = on(agent("go", &["gate"]), "gate", "nodes", &["uncertain"]);
        assert_eq!(
            plan(vec![scan, gate, go]).validate().unwrap_err(),
            PlanError::WhenOnPick {
                task: "go".into(),
                route: "gate".into(),
                question: "nodes".into(),
            }
        );
    }

    #[test]
    fn a_pick_question_round_trips_through_toml() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("nodes", FieldType::List)]);
        let gate = human_route(
            "gate",
            &["scan"],
            &[
                ("nodes", pick_question("scan", "nodes", true)),
                ("area", multiple_area()),
            ],
        );
        let original = plan(vec![
            scan,
            gate,
            on(
                agent("go", &["gate"]),
                "gate",
                "area",
                &["frontend", "scheduler", "uncertain"],
            ),
        ]);
        let text = toml::to_string(&original).unwrap();
        assert!(text.contains("multiple = true"), "{text}");
        let back = Plan::from_toml_str(&text).unwrap();
        let (
            TaskKind::Route { questions: got, .. },
            TaskKind::Route {
                questions: want, ..
            },
        ) = (&back.tasks[1].task, &original.tasks[1].task)
        else {
            panic!("gate is not a route");
        };
        assert_eq!(got, want);
        back.validate().unwrap();
    }

    #[test]
    fn a_route_may_map_over_a_list_but_not_declare_emits() {
        let mut gate = model_route("gate", &["scan"], &[]);
        gate.over = Some(OutputRef {
            task: "scan".into(),
            field: OutputField("issues".into()),
        });
        gate.max_fanout = Some(4);
        plan(vec![agent("scan", &[]), gate]).validate().unwrap();
        let mut gate = model_route("gate", &[], &[]);
        gate.emits = fields(&["area"]);
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::EmitsOnEngineTask {
                task: "gate".into(),
                kind: "route"
            }
        );
    }

    #[test]
    fn an_output_route_reads_a_dependency_that_declares_the_question() {
        let mut gate = output_route("gate", "classify", &[]);
        gate.depends_on.clear();
        assert_eq!(
            plan(vec![agent("classify", &[]), gate])
                .validate()
                .unwrap_err(),
            PlanError::RouteSourceNotADependency {
                task: "gate".into(),
                source_task: "classify".into()
            }
        );
        let mut classify = agent("classify", &[]);
        classify.emits = fields(&["severity"]);
        assert_eq!(
            plan(vec![
                classify.clone(),
                output_route("gate", "classify", &[])
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteSourceOmitsQuestion {
                task: "gate".into(),
                source_task: "classify".into(),
                question: "area".into()
            }
        );
        classify.emits = fields(&["severity", "area"]);
        plan(vec![classify, output_route("gate", "classify", &[])])
            .validate()
            .unwrap();
    }

    #[test]
    fn when_must_name_a_route_among_the_dependencies() {
        let mut tasks = routed();
        tasks[2].depends_on = vec!["scan".into()];
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenNotADependency {
                task: "fix".into(),
                route: "gate".into()
            }
        );
        let mut tasks = routed();
        tasks[2] = on(
            agent("fix", &["scan", "gate"]),
            "scan",
            "area",
            &["scheduler"],
        );
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenNotARoute {
                task: "fix".into(),
                route: "scan".into(),
                kind: "agent"
            }
        );
    }

    #[test]
    fn when_must_name_a_declared_question_and_labels() {
        let mut tasks = routed();
        tasks[2] = on(agent("fix", &["gate"]), "gate", "aria", &["scheduler"]);
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenUnknownQuestion {
                task: "fix".into(),
                route: "gate".into(),
                question: "aria".into(),
                declared: vec!["area".into()]
            }
        );
        let mut tasks = routed();
        tasks[2] = on(agent("fix", &["gate"]), "gate", "area", &["schedular"]);
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenUnknownLabel {
                task: "fix".into(),
                route: "gate".into(),
                question: "area".into(),
                label: "schedular".into(),
                declared: vec!["scheduler".into(), "frontend".into(), "uncertain".into()]
            }
        );
        let mut tasks = routed();
        tasks[2] = on(agent("fix", &["gate"]), "gate", "area", &[]);
        assert!(matches!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenWithoutLabels { .. }
        ));
        let mut tasks = routed();
        tasks[2] = on(
            agent("fix", &["gate"]),
            "gate",
            "area",
            &["scheduler", "scheduler"],
        );
        assert!(matches!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenRepeatedLabel { .. }
        ));
    }

    #[test]
    fn every_label_of_a_routed_question_is_handled_or_dropped() {
        let mut tasks = routed();
        tasks.pop();
        assert_eq!(
            plan(tasks.clone()).validate().unwrap_err(),
            PlanError::UnroutedLabels {
                route: "gate".into(),
                question: "area".into(),
                labels: vec!["frontend".into(), "uncertain".into()]
            }
        );
        tasks[1] = model_route("gate", &["scan"], &["frontend", "uncertain"]);
        plan(tasks).validate().unwrap();
    }

    #[test]
    fn a_question_no_when_refers_to_need_not_be_routed() {
        plan(vec![
            agent("scan", &[]),
            model_route("gate", &["scan"], &[]),
        ])
        .validate()
        .unwrap();
    }

    #[test]
    fn a_when_displays_as_route_question_in_labels() {
        let task = on(
            agent("punt", &["gate"]),
            "gate",
            "area",
            &["frontend", "uncertain"],
        );
        assert_eq!(
            task.when.unwrap().to_string(),
            "gate.area in frontend|uncertain"
        );
    }

    #[test]
    fn valid_chain_topo_orders_dependencies_first() {
        let p = plan(vec![
            agent("b", &["a"]),
            agent("a", &[]),
            agent("c", &["b"]),
        ]);
        let v = p.validate().unwrap();
        let order: Vec<&str> = v.tasks_topo().map(|t| t.name.0.as_str()).collect();
        let pos = |n: &str| order.iter().position(|x| *x == n).unwrap();
        assert!(pos("a") < pos("b"));
        assert!(pos("b") < pos("c"));
    }

    #[test]
    fn topo_is_declaration_stable_for_independent_tasks() {
        let p = plan(vec![agent("z", &[]), agent("m", &[]), agent("a", &[])]);
        let v = p.validate().unwrap();
        let order: Vec<&str> = v.tasks_topo().map(|t| t.name.0.as_str()).collect();
        assert_eq!(
            order,
            vec!["z", "m", "a"],
            "ties break in declaration order"
        );
    }

    #[test]
    fn duplicate_names_rejected() {
        let err = plan(vec![agent("a", &[]), agent("a", &[])])
            .validate()
            .unwrap_err();
        assert!(matches!(err, PlanError::DuplicateTask { task } if task == "a"));
    }

    #[test]
    fn unknown_dependency_rejected() {
        let err = plan(vec![agent("a", &["ghost"])]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::UnknownDependency {
                task: "a".to_owned(),
                dependency: "ghost".to_owned(),
            }
        );
    }

    #[test]
    fn self_dependency_rejected() {
        let err = plan(vec![agent("a", &["a"])]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::SelfDependency {
                task: "a".to_owned()
            }
        );
    }

    #[test]
    fn cycle_rejected_and_named() {
        let err = plan(vec![agent("a", &["b"]), agent("b", &["a"])])
            .validate()
            .unwrap_err();
        let PlanError::DependencyCycle { tasks } = err else {
            panic!("expected a cycle, got {err}");
        };
        assert_eq!(tasks, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn unsupported_plan_versions_are_rejected() {
        for version in [0, 2, u32::MAX] {
            let mut p = plan(vec![agent("a", &[])]);
            p.version = version;
            assert_eq!(
                p.validate().unwrap_err(),
                PlanError::UnsupportedVersion { version }
            );
        }
    }

    #[test]
    fn a_session_stays_in_one_sandbox() {
        let in_session = |name: &str, deps: &[&str], sandbox: Option<&str>| {
            let mut task = agent(name, deps);
            if let TaskKind::Agent { sandbox: slot, .. } = &mut task.task {
                *slot = sandbox.map(str::to_string);
            }
            task.session = Some("s".into());
            task
        };
        plan(vec![
            in_session("a", &[], Some("go")),
            in_session("b", &["a"], Some("go")),
        ])
        .validate()
        .expect("one sandbox");
        for second in [Some("jira"), None] {
            let err = plan(vec![
                in_session("a", &[], Some("go")),
                in_session("b", &["a"], second),
            ])
            .validate()
            .expect_err("a transcript would cross sandboxes");
            assert_eq!(
                err,
                PlanError::SessionSpansSandboxes {
                    session: "s".into(),
                    first: "a".into(),
                    second: "b".into(),
                }
            );
        }
    }

    #[test]
    fn a_propose_session_runs_in_the_default_sandbox() {
        let propose = || {
            let mut task = agent("propose", &[]);
            task.task = TaskKind::Engine {
                op: EngineOp::Propose,
                source: None,
                tiebreak: None,
            };
            task.session = Some("s".into());
            task
        };
        let review = |sandbox: Option<&str>| {
            let mut task = agent("review", &["propose"]);
            if let TaskKind::Agent { sandbox: slot, .. } = &mut task.task {
                *slot = sandbox.map(str::to_string);
            }
            task.session = Some("s".into());
            task
        };
        plan(vec![propose(), review(None)])
            .validate()
            .expect("both in the default sandbox");
        assert_eq!(
            plan(vec![propose(), review(Some("bare"))])
                .validate()
                .unwrap_err(),
            PlanError::SessionSpansSandboxes {
                session: "s".into(),
                first: "propose".into(),
                second: "review".into(),
            }
        );
    }

    #[test]
    fn shared_sessions_must_be_serial_and_nonisolated() {
        let mut first = agent("first", &[]);
        first.session = Some("solver".into());
        let mut next = agent("next", &["first"]);
        next.session = Some("solver".into());
        assert!(plan(vec![first.clone(), next]).validate().is_ok());

        let mut racing = agent("racing", &[]);
        racing.session = Some("solver".into());
        let err = plan(vec![first.clone(), racing]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::UnorderedSession {
                left: "first".to_owned(),
                right: "racing".to_owned(),
                session: "solver".to_owned(),
            }
        );

        first.isolation = Some(Isolation::Worktree);
        let err = plan(vec![first]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::SessionWithIsolation {
                task: "first".to_owned(),
                session: "solver".to_owned(),
            }
        );
    }

    #[test]
    fn zero_or_negative_budget_rejected() {
        for usd in [0.0, -1.0, f64::NAN] {
            let mut p = plan(vec![agent("a", &[])]);
            p.budget = PlanBudget { usd };
            assert!(p.validate().is_err(), "budget {usd} should be rejected");
        }
    }

    #[test]
    fn top_k_without_dependencies_rejected() {
        let t = Task {
            name: "pick".into(),
            task: TaskKind::TopK {
                k: 1,
                direction: Direction::Lower,
            },
            depends_on: vec![],
            session: None,
            needs: "any".into(),
            required: true,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            loop_while: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        };
        let err = plan(vec![t]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::TopKWithoutDependencies {
                task: "pick".to_owned()
            }
        );
    }

    #[test]
    fn engine_tasks_are_authorable_data_but_legacy_kind_aliases_are_rejected() {
        let authored = "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\n";
        let plan = Plan::from_toml_str(authored).unwrap();
        assert!(matches!(
            plan.tasks[0].task,
            TaskKind::Engine {
                op: EngineOp::Measure,
                source: None,
                tiebreak: None
            }
        ));

        for kind in ["engine_apply", "engine_measure", "engine_decide"] {
            let src = format!(
                "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"x\"\nkind = \"{kind}\"\n"
            );
            assert!(
                Plan::from_toml_str(&src).is_err(),
                "legacy kind alias {kind:?} must not parse"
            );
        }
    }

    #[test]
    fn toml_front_end_parses_all_kinds() {
        let src = r#"
            version = 1
            [budget]
            usd = 2.5

            [[task]]
            name = "propose-a"
            kind = "agent"
            prompt = "try the cache approach"
            model = "opus"
            effort = "high"

            [[task]]
            name = "propose-b"
            kind = "agent"
            prompt = "try the algorithm swap"
            harness = "codex"

            [[task]]
            name = "measure-a"
            kind = "command"
            command = "bench.sh"
            depends_on = ["propose-a"]
            needs = "gpu"

            [[task]]
            name = "measure-b"
            kind = "command"
            command = "bench.sh"
            depends_on = ["propose-b"]
            needs = "gpu"

            [[task]]
            name = "pick"
            kind = "top_k"
            k = 1
            direction = "lower"
            depends_on = ["measure-a", "measure-b"]
        "#;
        let v = Plan::from_toml_str(src).unwrap().validate().unwrap();
        assert_eq!(v.plan().tasks.len(), 5);
        let pick = v.get(&"pick".into()).unwrap();
        assert!(matches!(
            pick.task,
            TaskKind::TopK {
                k: 1,
                direction: Direction::Lower
            }
        ));
        let b = v.get(&"propose-b".into()).unwrap();
        match &b.task {
            TaskKind::Agent { harness, .. } => assert_eq!(*harness, Some(Harness::Codex)),
            other => panic!("expected agent task, got {other:?}"),
        }
    }

    #[test]
    fn json_front_end_round_trips() {
        let p = plan(vec![agent("a", &[]), agent("b", &["a"])]);
        let json = serde_json::to_string(&p).unwrap();
        let back = Plan::from_json_str(&json).unwrap().validate().unwrap();
        assert_eq!(back.plan().tasks.len(), 2);
    }

    fn emitting(name: &str, deps: &[&str], emits: &[&str]) -> Task {
        let mut t = agent(name, deps);
        t.emits = fields(emits);
        t
    }

    fn fields(names: &[&str]) -> Emits {
        Emits::Fields(
            names
                .iter()
                .map(|f| OutputField((*f).to_string()))
                .collect(),
        )
    }

    fn typed(pairs: &[(&str, FieldType)]) -> Emits {
        Emits::Typed(
            pairs
                .iter()
                .map(|(f, ty)| (OutputField((*f).to_string()), ty.clone()))
                .collect(),
        )
    }

    fn one_of(labels: &[&str]) -> FieldType {
        FieldType::OneOf(labels.iter().map(|l| Label::new(*l).unwrap()).collect())
    }

    fn top_k(name: &str, deps: &[&str]) -> Task {
        Task {
            name: name.into(),
            task: TaskKind::TopK {
                k: 1,
                direction: Direction::Higher,
            },
            depends_on: deps.iter().map(|d| (*d).into()).collect(),
            session: None,
            needs: "any".into(),
            required: true,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            loop_while: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        }
    }

    #[test]
    fn emits_fields_must_be_short_identifiers_without_duplicates() {
        for bad in ["", "has-dash", "sp ace", &"x".repeat(65)] {
            let err = plan(vec![emitting("a", &[], &[bad])])
                .validate()
                .unwrap_err();
            assert!(
                matches!(err, PlanError::InvalidOutputField { ref field, .. } if field == bad),
                "{bad:?}: {err}"
            );
        }
        let err = plan(vec![emitting("a", &[], &["score", "score"])])
            .validate()
            .unwrap_err();
        assert_eq!(
            err,
            PlanError::DuplicateOutputField {
                task: "a".to_owned(),
                field: "score".to_owned(),
            }
        );
        assert!(
            plan(vec![emitting("a", &[], &["score", "pass", "note_1"])])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn emits_is_rejected_on_top_k_and_engine_tasks() {
        let mut pick = top_k("pick", &["a"]);
        pick.emits = fields(&["kept"]);
        let err = plan(vec![agent("a", &[]), pick]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::EmitsOnEngineTask {
                task: "pick".to_owned(),
                kind: "top_k",
            }
        );

        let mut measure = agent("measure", &[]);
        measure.task = TaskKind::Engine {
            op: EngineOp::Measure,
            source: None,
            tiebreak: None,
        };
        measure.emits = fields(&["score"]);
        let err = plan(vec![measure]).validate().unwrap_err();
        assert!(matches!(err, PlanError::EmitsOnEngineTask { .. }), "{err}");
    }

    #[test]
    fn top_k_dependency_declaring_emits_must_include_score() {
        let err = plan(vec![
            emitting("m", &[], &["latency_ms"]),
            top_k("pick", &["m"]),
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::TopKSourceOmitsScore {
                task: "pick".to_owned(),
                dependency: "m".to_owned(),
            }
        );

        assert!(
            plan(vec![emitting("m", &[], &["score"]), top_k("pick", &["m"])])
                .validate()
                .is_ok()
        );
        // Empty emits = undeclared = unchecked.
        assert!(
            plan(vec![agent("m", &[]), top_k("pick", &["m"])])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn top_k_dependency_on_an_engine_task_without_a_score_is_rejected() {
        let engine = |name: &str, op: EngineOp| {
            let mut t = agent(name, &[]);
            t.task = TaskKind::Engine {
                op,
                source: None,
                tiebreak: None,
            };
            t
        };
        for op in [EngineOp::Propose, EngineOp::Apply] {
            let err = plan(vec![engine("e", op), top_k("pick", &["e"])])
                .validate()
                .unwrap_err();
            assert_eq!(
                err,
                PlanError::TopKSourceOmitsScore {
                    task: "pick".to_owned(),
                    dependency: "e".to_owned(),
                },
                "{op:?}"
            );
        }
        // Measure reports a score, so it stays a valid top_k input.
        assert!(
            plan(vec![engine("e", EngineOp::Measure), top_k("pick", &["e"])])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn grade_source_declaring_emits_must_include_score() {
        let mut source = emitting("score", &[], &["latency_ms"]);
        source.task = TaskKind::Evaluate {
            command: "./x.sh".into(),
            threshold: None,
            direction: None,
        };
        let mut grade = agent("grade", &["score"]);
        grade.task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("score".into()),
            tiebreak: None,
        };
        let err = plan(vec![source, grade]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::GradeSourceOmitsScore {
                task: "grade".to_owned(),
                from: "score".to_owned(),
            }
        );
    }

    #[test]
    fn thresholded_evaluate_declaring_emits_must_include_score() {
        let mut t = emitting("latency", &[], &["latency_ms"]);
        t.task = TaskKind::Evaluate {
            command: "./x.sh".into(),
            threshold: Some(10.0),
            direction: Some(Direction::Lower),
        };
        let err = plan(vec![t.clone()]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::ThresholdedEvaluateOmitsScore {
                task: "latency".to_owned()
            }
        );

        t.emits = fields(&["latency_ms", "score"]);
        assert!(plan(vec![t]).validate().is_ok());
    }

    #[test]
    fn typed_emits_parse_from_toml_and_json_and_keep_their_form() {
        let toml = r#"
version = 1
[budget]
usd = 1.0
[[task]]
name = "classify"
kind = "command"
command = "./c.sh"
emits = { score = "number", tier = ["high", "low"], notes = "list" }
[[task]]
name = "legacy"
kind = "command"
command = "./l.sh"
emits = ["lines"]
"#;
        let plan = Plan::from_toml_str(toml).unwrap().validate().unwrap();
        let tasks = &plan.plan().tasks;
        assert_eq!(
            tasks[0].emits,
            typed(&[
                ("score", FieldType::Number),
                ("tier", one_of(&["high", "low"])),
                ("notes", FieldType::List),
            ])
        );
        assert_eq!(tasks[1].emits, fields(&["lines"]));

        let json = serde_json::to_value(&tasks[0]).unwrap();
        assert_eq!(
            json["emits"],
            serde_json::json!({"notes": "list", "score": "number", "tier": ["high", "low"]})
        );
        let back: Task = serde_json::from_value(json).unwrap();
        assert_eq!(back.emits, tasks[0].emits);
        let legacy = serde_json::to_value(&tasks[1]).unwrap();
        assert_eq!(legacy["emits"], serde_json::json!(["lines"]));

        let text = toml::to_string(plan.plan()).unwrap();
        let again = Plan::from_toml_str(&text).unwrap();
        assert_eq!(again.tasks[0].emits, tasks[0].emits);
        assert_eq!(again.tasks[1].emits, tasks[1].emits);
    }

    #[test]
    fn a_malformed_typed_emits_does_not_parse_or_validate() {
        let parse = |emits: &str| {
            let toml = format!(
                "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"x\"\nemits = {emits}\n"
            );
            format!("{:#}", Plan::from_toml_str(&toml).unwrap_err())
        };
        for (emits, needle) in [
            (r#"{ score = "float" }"#, "a field type"),
            (r#"{ score = 3 }"#, "a field type"),
            (r#"{ tier = ["hi-gh"] }"#, "not an identifier"),
            (r#"{ tier = [] }"#, "names no labels"),
            (r#"{ tier = ["a", "a"] }"#, "listed twice"),
            (r#""score""#, "a list of field names, or a table"),
        ] {
            let err = parse(emits);
            assert!(err.contains(needle), "{emits}: {err}");
        }
        let duplicate = serde_json::from_str::<Emits>(r#"{"a": "string", "a": "list"}"#)
            .unwrap_err()
            .to_string();
        assert!(duplicate.contains("declared twice"), "{duplicate}");

        let mut t = agent("a", &[]);
        t.emits = typed(&[("tier", FieldType::OneOf(Vec::new()))]);
        assert_eq!(
            plan(vec![t]).validate().unwrap_err(),
            PlanError::InvalidFieldType {
                task: "a".into(),
                field: "tier".into(),
                error: FieldTypeError::NoLabels,
            }
        );
        let mut t = agent("a", &[]);
        t.emits = typed(&[("bad-name", FieldType::String)]);
        assert!(matches!(
            plan(vec![t]).validate().unwrap_err(),
            PlanError::InvalidOutputField { .. }
        ));
    }

    #[test]
    fn a_score_source_that_types_its_score_must_type_it_numeric() {
        for ty in [FieldType::Number, FieldType::Integer] {
            let mut m = agent("m", &[]);
            m.emits = typed(&[("score", ty)]);
            plan(vec![m, top_k("pick", &["m"])]).validate().unwrap();
        }
        for ty in [
            FieldType::String,
            FieldType::Boolean,
            FieldType::List,
            FieldType::Object,
            one_of(&["high"]),
        ] {
            let mut m = agent("m", &[]);
            m.emits = typed(&[("score", ty.clone())]);
            assert_eq!(
                plan(vec![m, top_k("pick", &["m"])]).validate().unwrap_err(),
                PlanError::ScoreNotNumeric {
                    task: "pick".into(),
                    source_task: "m".into(),
                    declared: ty,
                }
            );
        }
        let mut m = agent("m", &[]);
        m.emits = typed(&[("latency_ms", FieldType::Number)]);
        assert_eq!(
            plan(vec![m, top_k("pick", &["m"])]).validate().unwrap_err(),
            PlanError::TopKSourceOmitsScore {
                task: "pick".into(),
                dependency: "m".into(),
            }
        );

        let evaluate = |emits: Emits| {
            let mut e = agent("e", &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: None,
                direction: None,
            };
            e.emits = emits;
            e
        };
        let mut grade = agent("grade", &["e"]);
        grade.task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("e".into()),
            tiebreak: None,
        };
        assert_eq!(
            plan(vec![
                evaluate(typed(&[("score", FieldType::Boolean)])),
                grade.clone()
            ])
            .validate()
            .unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "grade".into(),
                source_task: "e".into(),
                declared: FieldType::Boolean,
            }
        );
        assert_eq!(
            plan(vec![
                evaluate(typed(&[("pass", FieldType::Boolean)])),
                grade.clone()
            ])
            .validate()
            .unwrap_err(),
            PlanError::GradeSourceOmitsScore {
                task: "grade".into(),
                from: "e".into(),
            }
        );
        plan(vec![
            evaluate(typed(&[("score", FieldType::Integer)])),
            grade,
        ])
        .validate()
        .unwrap();

        let mut thresholded = evaluate(typed(&[("score", FieldType::String)]));
        thresholded.task = TaskKind::Evaluate {
            command: "./x.sh".into(),
            threshold: Some(1.0),
            direction: Some(Direction::Lower),
        };
        assert_eq!(
            plan(vec![thresholded.clone()]).validate().unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "e".into(),
                source_task: "e".into(),
                declared: FieldType::String,
            }
        );
        thresholded.emits = typed(&[("pass", FieldType::Boolean)]);
        assert_eq!(
            plan(vec![thresholded.clone()]).validate().unwrap_err(),
            PlanError::ThresholdedEvaluateOmitsScore { task: "e".into() }
        );
        thresholded.emits = typed(&[("score", FieldType::Number)]);
        plan(vec![thresholded]).validate().unwrap();
    }

    #[test]
    fn a_grade_tiebreak_that_declares_emits_must_declare_a_numeric_score() {
        let evaluate = |name: &str, emits: Emits| {
            let mut e = agent(name, &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: None,
                direction: None,
            };
            e.emits = emits;
            e
        };
        let mut grade = agent("grade", &["e", "tb"]);
        grade.task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("e".into()),
            tiebreak: Some("tb".into()),
        };
        let with = |tiebreak: Emits| {
            plan(vec![
                evaluate("e", typed(&[("score", FieldType::Number)])),
                evaluate("tb", tiebreak),
                grade.clone(),
            ])
            .validate()
        };
        with(Emits::default()).unwrap();
        with(fields(&["score"])).unwrap();
        with(typed(&[("score", FieldType::Integer)])).unwrap();
        with(typed(&[("score", FieldType::Number)])).unwrap();
        assert_eq!(
            with(typed(&[("score", FieldType::String)])).unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "grade".into(),
                source_task: "tb".into(),
                declared: FieldType::String,
            }
        );
        for omitted in [fields(&["pass"]), typed(&[("pass", FieldType::Boolean)])] {
            assert_eq!(
                with(omitted).unwrap_err(),
                PlanError::GradeSourceOmitsScore {
                    task: "grade".into(),
                    from: "tb".into(),
                }
            );
        }
    }

    fn noul_route(name: &str, source: &str) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(
                    qid("urgent"),
                    Question {
                        instructions: "Urgent?".into(),
                        kind: QuestionKind::Noul,
                        drop: Vec::new(),
                    }
                    .into(),
                )]),
                decider: Decider::Output {
                    task: source.into(),
                },
            },
            ..agent(name, &[source])
        }
    }

    #[test]
    fn an_output_route_question_must_be_answerable_by_the_declared_type() {
        let check = |question: &str, ty: FieldType| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[(question, ty)]);
            let gate = if question == "area" {
                output_route("gate", "classify", &[])
            } else {
                noul_route("gate", "classify")
            };
            plan(vec![classify, gate]).validate()
        };
        for ok in [
            one_of(&["scheduler", "frontend"]),
            one_of(&["frontend"]),
            one_of(&["scheduler", "uncertain"]),
        ] {
            check("area", ok).unwrap();
        }
        for (bad, expected) in [
            (
                FieldType::String,
                "labels from scheduler|frontend|uncertain",
            ),
            (
                FieldType::Boolean,
                "labels from scheduler|frontend|uncertain",
            ),
            (
                one_of(&["scheduler", "backend"]),
                "labels from scheduler|frontend|uncertain",
            ),
        ] {
            assert_eq!(
                check("area", bad.clone()).unwrap_err(),
                PlanError::RouteSourceUnanswerable {
                    task: "gate".into(),
                    source_task: "classify".into(),
                    question: "area".into(),
                    declared: Box::new(bad),
                    expected: expected.into(),
                }
            );
        }
        for ok in [
            FieldType::Boolean,
            one_of(&["yes", "no"]),
            one_of(&["no", "uncertain"]),
        ] {
            check("urgent", ok).unwrap();
        }
        for bad in [
            FieldType::String,
            FieldType::Integer,
            one_of(&["yes", "maybe"]),
        ] {
            let err = check("urgent", bad.clone()).unwrap_err();
            assert_eq!(
                err,
                PlanError::RouteSourceUnanswerable {
                    task: "gate".into(),
                    source_task: "classify".into(),
                    question: "urgent".into(),
                    declared: Box::new(bad),
                    expected: "\"boolean\" or labels from yes|no|uncertain".into(),
                }
            );
        }
        let mut classify = agent("classify", &[]);
        classify.emits = typed(&[("severity", one_of(&["high"]))]);
        assert_eq!(
            plan(vec![classify, output_route("gate", "classify", &[])])
                .validate()
                .unwrap_err(),
            PlanError::RouteSourceOmitsQuestion {
                task: "gate".into(),
                source_task: "classify".into(),
                question: "area".into(),
            }
        );
        let message = check("area", FieldType::String).unwrap_err().to_string();
        assert!(
            message.contains("which declares it string; \"area\" answers labels from"),
            "{message}"
        );
    }

    #[test]
    fn over_must_name_a_declared_list() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let audit = || {
            let mut t = agent("audit", &["discover"]);
            t.over = Some(targets.clone());
            t.max_fanout = Some(4);
            t
        };
        let with = |emits: Emits| {
            let mut discover = agent("discover", &[]);
            discover.emits = emits;
            plan(vec![discover, audit()]).validate()
        };
        with(Emits::default()).unwrap();
        with(fields(&["targets"])).unwrap();
        with(typed(&[("targets", FieldType::List)])).unwrap();
        for bad in [FieldType::Object, FieldType::String, one_of(&["a"])] {
            assert_eq!(
                with(typed(&[("targets", bad.clone())])).unwrap_err(),
                PlanError::OverNotAList {
                    task: "audit".into(),
                    reference: "discover.targets".into(),
                    producer: "discover".into(),
                    declared: bad,
                }
            );
        }
        for omitted in [fields(&["other"]), typed(&[("other", FieldType::List)])] {
            assert_eq!(
                with(omitted).unwrap_err(),
                PlanError::OverFieldOmitted {
                    task: "audit".into(),
                    reference: "discover.targets".into(),
                    producer: "discover".into(),
                    field: "targets".into(),
                }
            );
        }
    }

    fn schema(document: serde_json::Value) -> FieldType {
        FieldType::Schema(crucible_contract::emits::JsonSchema::new(document).unwrap())
    }

    #[test]
    fn a_schema_field_satisfies_a_consumer_through_its_top_level_type() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let over = |ty: FieldType| {
            let mut discover = agent("discover", &[]);
            discover.emits = typed(&[("targets", ty)]);
            let mut audit = agent("audit", &["discover"]);
            audit.over = Some(targets.clone());
            audit.max_fanout = Some(4);
            plan(vec![discover, audit]).validate()
        };
        over(schema(
            serde_json::json!({"type": "array", "items": {"type": "string"}}),
        ))
        .unwrap();
        for bad in [
            schema(serde_json::json!({"type": "object"})),
            schema(serde_json::json!({"items": {"type": "string"}})),
            schema(serde_json::json!({"type": ["array", "null"]})),
        ] {
            assert_eq!(
                over(bad.clone()).unwrap_err(),
                PlanError::OverNotAList {
                    task: "audit".into(),
                    reference: "discover.targets".into(),
                    producer: "discover".into(),
                    declared: bad,
                }
            );
        }

        let scored = |ty: FieldType| {
            let mut e = agent("e", &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: Some(0.5),
                direction: Some(Direction::Higher),
            };
            e.emits = typed(&[("score", ty)]);
            plan(vec![e]).validate()
        };
        scored(schema(serde_json::json!({"type": "number", "minimum": 0}))).unwrap();
        scored(schema(serde_json::json!({"type": "integer"}))).unwrap();
        let unscored = schema(serde_json::json!({"minimum": 0}));
        assert_eq!(
            scored(unscored.clone()).unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "e".into(),
                source_task: "e".into(),
                declared: unscored,
            }
        );

        let routed = |ty: FieldType| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[("urgent", ty)]);
            plan(vec![classify, noul_route("gate", "classify")]).validate()
        };
        routed(schema(serde_json::json!({"type": "boolean"}))).unwrap();
        routed(schema(
            serde_json::json!({"enum": ["yes", "no", "uncertain"]}),
        ))
        .unwrap();
        routed(schema(serde_json::json!({"enum": [true, false]}))).unwrap();
        let unanswerable = schema(serde_json::json!({"enum": ["yes", "maybe"]}));
        assert_eq!(
            routed(unanswerable.clone()).unwrap_err(),
            PlanError::RouteSourceUnanswerable {
                task: "gate".into(),
                source_task: "classify".into(),
                question: "urgent".into(),
                declared: Box::new(unanswerable),
                expected: "\"boolean\" or labels from yes|no|uncertain".into(),
            }
        );
    }

    #[test]
    fn over_a_schema_field_needs_items_that_are_provably_strings() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let over = |document: serde_json::Value| {
            let mut discover = agent("discover", &[]);
            discover.emits = typed(&[("targets", schema(document))]);
            let mut audit = agent("audit", &["discover"]);
            audit.over = Some(targets.clone());
            audit.max_fanout = Some(4);
            plan(vec![discover, audit]).validate()
        };
        for ok in [
            serde_json::json!({"type": "array", "items": {"type": "string"}}),
            serde_json::json!({"type": "array", "items": {"enum": ["a", "b"]}}),
            serde_json::json!({"type": "array", "items": {"const": "only"}}),
            serde_json::json!({
                "type": "array",
                "$defs": {"lane": {"type": "string", "minLength": 1}},
                "items": {"$ref": "#/$defs/lane"}
            }),
            serde_json::json!({"type": "array", "items": {"anyOf": [{"const": "a"}, {"type": "string"}]}}),
            serde_json::json!({"type": "array", "prefixItems": [{"const": "x"}], "items": false}),
        ] {
            over(ok.clone()).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, why) in [
            (
                serde_json::json!({"type": "array"}),
                "it declares no `items`, so an item may be anything",
            ),
            (
                serde_json::json!({"type": "array", "items": {"type": "integer"}}),
                "its `items` is {\"type\":\"integer\"}, which does not make every item a string",
            ),
            (
                serde_json::json!({"type": "array", "items": {"enum": ["a", 1]}}),
                "its `items` is {\"enum\":[\"a\",1]}, which does not make every item a string",
            ),
            (
                serde_json::json!({"type": "array", "items": {"anyOf": [{"type": "string"}, {"type": "null"}]}}),
                "which does not make every item a string",
            ),
            (
                serde_json::json!({"type": "array", "prefixItems": [{"type": "integer"}], "items": {"type": "string"}}),
                "its `prefixItems[0]` is {\"type\":\"integer\"}",
            ),
            (
                serde_json::json!({"type": "array", "prefixItems": [{"type": "string"}]}),
                "an item past its `prefixItems` may be anything",
            ),
        ] {
            match over(bad.clone()).unwrap_err() {
                PlanError::OverItemsNotStrings {
                    task,
                    reference,
                    why: got,
                    ..
                } => {
                    assert_eq!(
                        (task.as_str(), reference.as_str()),
                        ("audit", "discover.targets")
                    );
                    assert!(got.contains(why), "{bad}: {got}");
                }
                other => panic!("{bad}: {other}"),
            }
        }
    }

    #[test]
    fn a_toml_plan_gets_the_same_exact_checks() {
        let toml = |items: &str| {
            format!(
                "version = 1\n[budget]\nusd = 1.0\n\
                 [[task]]\nname = \"discover\"\nkind = \"command\"\ncommand = \"true\"\n\
                 emits = {{ lanes = {{ schema = '{{\"type\":\"array\",\"items\":{items}}}' }} }}\n\
                 [[task]]\nname = \"audit\"\nkind = \"command\"\ncommand = \"true\"\n\
                 depends_on = [\"discover\"]\nover = {{ task = \"discover\", field = \"lanes\" }}\nmax_fanout = 4\n"
            )
        };
        Plan::from_toml_str(&toml(r#"{"type":"string"}"#))
            .unwrap()
            .validate()
            .unwrap();
        let err = Plan::from_toml_str(&toml(r#"{"type":"number"}"#))
            .unwrap()
            .validate()
            .unwrap_err();
        assert!(
            matches!(err, PlanError::OverItemsNotStrings { .. }),
            "{err}"
        );
    }

    #[test]
    fn a_numeric_schema_whose_enum_holds_a_non_number_is_no_score() {
        let scored = |document: serde_json::Value| {
            let mut e = agent("e", &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: Some(0.5),
                direction: Some(Direction::Higher),
            };
            e.emits = typed(&[("score", schema(document))]);
            plan(vec![e]).validate()
        };
        scored(serde_json::json!({"type": "number", "enum": [0, 0.5, 1]})).unwrap();
        assert!(matches!(
            scored(serde_json::json!({"type": "number", "enum": [0, "high"]})).unwrap_err(),
            PlanError::ScoreNotNumeric { .. }
        ));
    }

    #[test]
    fn a_when_label_a_typed_source_can_never_give_is_refused() {
        let with = |ty: FieldType, is: &[&str], rest: &[&str]| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[("area", ty)]);
            plan(vec![
                classify,
                output_route("gate", "classify", &[]),
                on(agent("fix", &["gate"]), "gate", "area", is),
                on(agent("rest", &["gate"]), "gate", "area", rest),
            ])
            .validate()
        };
        let enum_of = |labels: &[&str]| schema(serde_json::json!({"enum": labels}));
        for ty in [
            one_of(&["scheduler", "frontend"]),
            enum_of(&["scheduler", "frontend"]),
        ] {
            with(ty.clone(), &["scheduler"], &["frontend"]).unwrap_or_else(|e| {
                panic!("{ty}: labels the source cannot give need no task: {e}")
            });
            assert_eq!(
                with(ty.clone(), &["scheduler"], &["frontend", "uncertain"]).unwrap_err(),
                PlanError::WhenNeverAnswered(Box::new(NeverAnswered {
                    task: "rest".into(),
                    route: "gate".into(),
                    question: "area".into(),
                    label: "uncertain".into(),
                    source_task: "classify".into(),
                    declared: ty.clone(),
                    possible: vec!["frontend".into(), "scheduler".into()],
                })),
                "{ty}"
            );
            assert!(
                matches!(
                    with(ty.clone(), &["scheduler"], &[]).unwrap_err(),
                    PlanError::WhenWithoutLabels { .. }
                ),
                "{ty}"
            );
        }
        let untyped = with(FieldType::String, &["scheduler"], &["frontend"]);
        assert!(
            matches!(untyped, Err(PlanError::RouteSourceUnanswerable { .. })),
            "{untyped:?}"
        );
        let message = with(
            enum_of(&["scheduler", "frontend"]),
            &["scheduler"],
            &["frontend", "uncertain"],
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains("gate.area can never be answered \"uncertain\""),
            "{message}"
        );
    }

    #[test]
    fn a_task_with_schema_types_round_trips_through_json_and_toml() {
        let mut t = agent("probe", &[]);
        t.emits = typed(&[(
            "lanes",
            schema(serde_json::json!({"type": "array", "items": {"default": null}})),
        )]);
        t.emits_files = vec![
            "REPORT.md".into(),
            DeclaredFile {
                path: "RESULT.json".into(),
                schema: Some(
                    crucible_contract::emits::JsonSchema::new(
                        serde_json::json!({"type": "object", "properties": {"x": {"const": null}}}),
                    )
                    .unwrap(),
                ),
            },
        ];
        let json = serde_json::to_string(&t).unwrap();
        let back: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(back.emits, t.emits);
        assert_eq!(back.emits_files, t.emits_files);
        let toml = toml::to_string(&t).unwrap();
        let back: Task = toml::from_str(&toml).unwrap();
        assert_eq!(back.emits, t.emits);
        assert_eq!(back.emits_files, t.emits_files);

        let untyped = agent("plain", &[]);
        let mut listed = untyped.clone();
        listed.emits_files = vec!["A.md".into(), "B.md".into()];
        assert!(
            serde_json::to_string(&listed)
                .unwrap()
                .contains(r#""emits_files":["A.md","B.md"]"#)
        );
    }

    #[test]
    fn declared_names_the_field_in_either_form() {
        assert_eq!(Emits::default().field("a"), Declared::Unchecked);
        assert_eq!(typed(&[]).field("a"), Declared::Unchecked);
        assert_eq!(fields(&["a"]).field("a"), Declared::Untyped);
        assert_eq!(fields(&["a"]).field("b"), Declared::Omitted);
        assert_eq!(
            typed(&[("a", FieldType::List)]).field("a"),
            Declared::Typed(&FieldType::List)
        );
        assert_eq!(
            typed(&[("a", FieldType::List)]).field("b"),
            Declared::Omitted
        );
        assert_eq!(
            typed(&[("b", FieldType::List), ("a", FieldType::String)]).names(),
            ["a", "b"]
        );
        assert_eq!(fields(&["b", "a"]).names(), ["b", "a"]);
    }

    fn advisory(name: &str, deps: &[&str]) -> Task {
        let mut t = agent(name, deps);
        t.required = false;
        t
    }

    fn folding(name: &str, deps: &[&str]) -> Task {
        let mut t = agent(name, deps);
        t.join = Join::Passed;
        t
    }

    #[test]
    fn a_required_task_cannot_join_all_on_an_advisory_dependency() {
        let err = plan(vec![advisory("copy", &[]), agent("gate", &["copy"])])
            .validate()
            .unwrap_err();
        assert_eq!(
            err,
            PlanError::AdvisoryGatesRequired {
                task: "gate".to_owned(),
                dependency: "copy".to_owned(),
            }
        );
        let rendered = err.to_string();
        assert!(rendered.contains("\"gate\""), "{rendered}");
        assert!(rendered.contains("\"copy\""), "{rendered}");
    }

    #[test]
    fn advisory_gating_through_all_join_hops_is_reported_at_the_closest_edge() {
        // root -> mid -> near -> copy, every hop join = "all" and everything but the
        // advisory tail required: the violation is the near/copy edge.
        let err = plan(vec![
            advisory("copy", &[]),
            agent("near", &["copy"]),
            agent("mid", &["near"]),
            agent("root", &["mid"]),
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::AdvisoryGatesRequired {
                task: "near".to_owned(),
                dependency: "copy".to_owned(),
            }
        );
    }

    #[test]
    fn a_passed_join_exempts_the_gate_and_everything_above_it() {
        let p = plan(vec![
            agent("propose", &[]),
            agent("correctness", &["propose"]),
            advisory("copy", &["propose"]),
            folding("gate", &["correctness", "copy"]),
            agent("apply", &["gate"]),
            agent("measure", &["apply"]),
        ]);
        assert!(p.validate().is_ok());
    }

    /// A settled join names the dependencies it reports on, so a task that names none has
    /// nothing to wait for and nothing to read.
    #[test]
    fn a_settled_join_needs_at_least_one_dependency() {
        let mut tip = agent("report", &[]);
        tip.join = Join::Settled;
        assert_eq!(
            plan(vec![tip]).validate().unwrap_err(),
            PlanError::JoinSettledWithoutDependencies {
                task: "report".to_owned()
            }
        );
    }

    /// The reducer, the engine-owned report, and every engine operation read their inputs
    /// against a fixed typed context, so a per-dependency envelope has nowhere to land. `top_k`
    /// and `report` never accept `join` from the DSL at all, so this arm is the JSON route's.
    #[test]
    fn a_settled_join_is_refused_on_a_task_with_a_fixed_input_context() {
        let settled = |kind: TaskKind| {
            let mut t = agent("tip", &["source"]);
            t.task = kind;
            t.join = Join::Settled;
            let json = serde_json::to_string(&plan(vec![agent("source", &[]), t])).unwrap();
            Plan::from_json_str(&json)
                .unwrap()
                .validate()
                .expect_err("the plan validated")
        };
        for (kind, label) in [
            (
                TaskKind::TopK {
                    k: 1,
                    direction: Direction::Higher,
                },
                "top_k",
            ),
            (
                TaskKind::Report {
                    destination: ReportDestination::Slack(SlackDestination {}),
                    template: "t".into(),
                    result: None,
                    severity_field: None,
                },
                "report",
            ),
            (
                TaskKind::Engine {
                    op: EngineOp::Grade,
                    source: None,
                    tiebreak: None,
                },
                "engine_grade",
            ),
        ] {
            assert_eq!(
                settled(kind),
                PlanError::SettledJoinOnFixedContext {
                    task: "tip".to_owned(),
                    kind: label,
                }
            );
        }
    }

    /// A required task joining settled declares that it runs on whatever settled, so the
    /// advisory-gates-required rule does not reach it.
    #[test]
    fn a_required_settled_task_may_join_an_advisory_dependency() {
        let mut tip = agent("report", &["copy"]);
        tip.join = Join::Settled;
        assert!(plan(vec![advisory("copy", &[]), tip]).validate().is_ok());
    }

    #[test]
    fn advisory_work_may_gate_advisory_consumers() {
        let p = plan(vec![
            agent("propose", &[]),
            advisory("copy", &["propose"]),
            advisory("summarize", &["copy"]),
            agent("apply", &["propose"]),
        ]);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn empty_emits_is_omitted_from_the_wire_and_round_trips() {
        let bare = serde_json::to_value(agent("a", &[])).unwrap();
        assert!(bare.get("emits").is_none(), "{bare}");

        let declared = emitting("a", &[], &["score"]);
        let json = serde_json::to_string(&plan(vec![declared])).unwrap();
        let back = Plan::from_json_str(&json).unwrap().validate().unwrap();
        assert_eq!(back.plan().tasks[0].emits, fields(&["score"]));
    }
    /// A plan that arrives as JSON never passes through the starlark front end, so the
    /// structural facts about a mapped node are checked here or nowhere.
    /// A task's files live under `state/files/<name>` and are staged under `inputs/<name>`, so a
    /// name that climbs, roots, or nests a path would put them outside that directory or on top
    /// of another task's. The JSON route is what a plan file or the controller hands the engine,
    /// so the rule holds there as well as at compile.
    #[test]
    fn a_task_name_that_is_not_one_path_component_does_not_validate() {
        let refuse = |name: &str| -> PlanError {
            let json = serde_json::to_string(&plan(vec![agent(name, &[])])).unwrap();
            Plan::from_json_str(&json)
                .unwrap()
                .validate()
                .expect_err(name)
        };
        for name in ["", "  "] {
            assert_eq!(refuse(name), PlanError::TaskName(TaskNameError::Empty));
        }
        for name in [".", ".."] {
            assert_eq!(
                refuse(name),
                PlanError::TaskName(TaskNameError::DotComponent { name: name.into() })
            );
        }
        for (name, separator, suggest) in [
            ("/x", '/', "-x"),
            ("a/b", '/', "a-b"),
            ("../escape", '/', "..-escape"),
            ("a\\b", '\\', "a-b"),
        ] {
            let error = refuse(name);
            assert_eq!(
                error,
                PlanError::TaskName(TaskNameError::Separator {
                    name: name.into(),
                    separator,
                    suggest: suggest.into(),
                })
            );
            assert!(
                error.to_string().contains(&format!("{suggest:?}")),
                "{error}"
            );
        }
        for name in ["review", "review-1.final", "...", ".hidden", "a b"] {
            plan(vec![agent(name, &[])])
                .validate()
                .unwrap_or_else(|error| panic!("{name:?}: {error}"));
        }
    }

    /// A fan-out key is runtime data: a list a producer returned may hold a repo slug, a
    /// relative path, or a dotfile, and each names an instance. Only an empty item and one with
    /// the brackets an instance's name is made of are refused.
    #[test]
    fn an_item_key_is_any_string_but_an_empty_one_or_one_with_a_bracket() {
        for key in [
            "llm-d/llm-d-router",
            "..",
            ".",
            "../../escape",
            "/abs",
            "a\\b",
            "50%",
            "nul\0byte",
            "  ",
        ] {
            assert_eq!(ItemKey::new(key).unwrap().as_str(), key);
        }
        assert_eq!(ItemKey::new(""), Err(ItemKeyError::Empty));
        for key in ["a[b", "a]b", "[x]"] {
            let error = ItemKey::new(key).unwrap_err();
            assert_eq!(error, ItemKeyError::Bracket { key: key.into() });
            assert!(error.to_string().contains(&format!("{key:?}")), "{error}");
        }
    }

    fn instance_dir(key: &str) -> String {
        TaskName::instance(&"audit".into(), &ItemKey::new(key).unwrap())
            .dir_name()
            .into_owned()
    }

    /// The escape table: `%`, `/`, `\`, NUL, and a leading `.` are percent-encoded, nothing else
    /// is, and the instance's name keeps the raw key.
    #[test]
    fn an_instance_directory_escapes_its_key_into_one_path_component() {
        for (key, dir) in [
            ("alpha", "audit[alpha]"),
            ("llm-d/llm-d-router", "audit[llm-d%2Fllm-d-router]"),
            ("..", "audit[%2E.]"),
            (".", "audit[%2E]"),
            ("../../escape", "audit[%2E.%2F..%2Fescape]"),
            (".hidden", "audit[%2Ehidden]"),
            ("a.b", "audit[a.b]"),
            ("/abs", "audit[%2Fabs]"),
            ("a\\b", "audit[a%5Cb]"),
            ("50%", "audit[50%25]"),
            ("a%2Fb", "audit[a%252Fb]"),
            ("nul\0byte", "audit[nul%00byte]"),
            ("é/ü", "audit[é%2Fü]"),
        ] {
            assert_eq!(instance_dir(key), dir, "{key:?}");
            let name = TaskName::instance(&"audit".into(), &ItemKey::new(key).unwrap());
            assert_eq!(name.as_str(), format!("audit[{key}]"), "the name stays raw");
            assert_eq!(name.instance_of(), Some(("audit", key)));
        }
        for declared in ["audit", "review-1.final", "history"] {
            assert_eq!(TaskName::from(declared).dir_name(), declared);
        }
        assert_eq!(TaskName::round(&"fix".into(), 2).dir_name(), "fix[round-2]");
    }

    /// Decoding the escape recovers every key, so no two keys share a directory and none climbs
    /// out of the one it is joined onto.
    #[test]
    fn distinct_keys_escape_to_distinct_directories_and_back() {
        let keys = [
            "a/b", "a%2Fb", "a%252Fb", "%2Fa", "/a", ".a", "%2Ea", "a\\b", "a%5Cb", "a\0", "a%00",
            "..", "%2E.", ".", "%", "%%", "%zz", "plain",
        ];
        let mut dirs = std::collections::BTreeSet::new();
        for key in keys {
            let dir = instance_dir(key);
            let escaped = dir
                .strip_prefix("audit[")
                .and_then(|d| d.strip_suffix(']'))
                .unwrap();
            assert_eq!(
                TaskName::from_dir_name(&dir),
                TaskName::instance(&"audit".into(), &ItemKey::new(key).unwrap()),
                "{dir}"
            );
            assert!(!escaped.contains(['/', '\\', '\0']), "{dir}");
            assert!(!escaped.starts_with('.'), "{dir}");
            assert!(dirs.insert(dir.clone()), "{key:?} shares {dir}");
            let root = std::path::Path::new("files");
            assert_eq!(
                root.join(&dir).parent(),
                Some(root),
                "{dir} is one component"
            );
        }
        for name in ["audit", "fix[round-2]", "audit[plain]"] {
            assert_eq!(TaskName::from_dir_name(name), TaskName::from(name));
        }
        assert_eq!(
            TaskName::from_dir_name("audit[50%zz]"),
            TaskName::from("audit[50%zz]"),
            "a % that starts no escape is kept as written"
        );
    }

    #[test]
    fn validate_checks_a_mapped_node_on_the_json_route() {
        let mapped = |over: Option<OutputRef>, max_fanout: Option<u32>, deps: &[&str]| {
            let mut t = agent("audit", deps);
            t.over = over;
            t.max_fanout = max_fanout;
            t
        };
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let refuse = |tasks: Vec<Task>| -> PlanError {
            let json = serde_json::to_string(&plan(tasks)).unwrap();
            Plan::from_json_str(&json)
                .unwrap()
                .validate()
                .expect_err("the plan validated")
        };

        assert_eq!(
            refuse(vec![agent("audit[x]", &[])]),
            PlanError::TaskName(TaskNameError::Bracket {
                name: "audit[x]".into()
            })
        );
        assert_eq!(
            refuse(vec![
                emitting("discover", &[], &["targets"]),
                mapped(Some(targets.clone()), Some(4), &[]),
            ]),
            PlanError::OverNotADependency {
                task: "audit".into(),
                reference: "discover.targets".into(),
                producer: "discover".into(),
            }
        );
        assert_eq!(
            refuse(vec![
                emitting("discover", &[], &["targets"]),
                mapped(Some(targets.clone()), None, &["discover"]),
            ]),
            PlanError::OverWithoutFanout {
                task: "audit".into(),
                reference: "discover.targets".into(),
            }
        );
        assert_eq!(
            refuse(vec![agent("a", &[]), mapped(None, Some(4), &["a"])]),
            PlanError::FanoutWithoutOver {
                task: "audit".into()
            }
        );
        for got in [0, MAX_FANOUT_CEILING + 1] {
            assert_eq!(
                refuse(vec![
                    emitting("discover", &[], &["targets"]),
                    mapped(Some(targets.clone()), Some(got), &["discover"]),
                ]),
                PlanError::FanoutOutOfRange {
                    task: "audit".into(),
                    got
                }
            );
        }
        let mut with_session = mapped(Some(targets.clone()), Some(4), &["discover"]);
        with_session.session = Some("scribe".into());
        assert_eq!(
            refuse(vec![emitting("discover", &[], &["targets"]), with_session]),
            PlanError::OverWithSession {
                task: "audit".into(),
                reference: "discover.targets".into(),
                session: "scribe".into(),
            }
        );

        let json = serde_json::to_string(&plan(vec![
            emitting("discover", &[], &["targets"]),
            mapped(Some(targets), Some(MAX_FANOUT_CEILING), &["discover"]),
        ]))
        .unwrap();
        let ok = Plan::from_json_str(&json).unwrap().validate().unwrap();
        assert_eq!(ok.plan().tasks.len(), 2);
    }

    /// The engine writes its own keys into a task's inputs after the dependency envelope is
    /// built, so a dependency named after one of them loses the entry the plan promised it.
    #[test]
    fn a_dependency_named_after_a_reserved_input_is_refused() {
        for reserved in crate::plan::ir::RESERVED_INPUTS {
            assert_eq!(
                plan(vec![agent(reserved, &[]), agent("consumer", &[reserved])])
                    .validate()
                    .unwrap_err(),
                PlanError::ReservedDependencyName {
                    task: "consumer".to_owned(),
                    dependency: reserved.to_owned(),
                }
            );
        }
        let ok = plan(vec![agent("items", &[]), agent("consumer", &["items"])])
            .validate()
            .expect("a name that only looks like a reserved one");
        assert_eq!(ok.plan().tasks.len(), 2);
    }

    /// The two stages are scheduled against each other: an epilogue task waits for every
    /// main-graph task to settle, and a main-graph task waits for its dependencies. An edge
    /// either way is a deadlock the executor cannot see, so it dispatches nothing and reports a
    /// completed run with no rows at all.
    #[test]
    fn a_dependency_that_crosses_a_stage_is_refused() {
        let mut wrap = agent("wrap", &[]);
        wrap.stage = Stage::Epilogue;
        assert_eq!(
            plan(vec![wrap.clone(), agent("build", &["wrap"])])
                .validate()
                .unwrap_err(),
            PlanError::CrossStageDependency {
                task: "build".to_owned(),
                stage: Stage::Iteration,
                dependency: "wrap".to_owned(),
                dependency_stage: Stage::Epilogue,
            }
        );

        let mut wrap_on_build = agent("wrap", &["build"]);
        wrap_on_build.stage = Stage::Epilogue;
        assert_eq!(
            plan(vec![agent("build", &[]), wrap_on_build])
                .validate()
                .unwrap_err(),
            PlanError::CrossStageDependency {
                task: "wrap".to_owned(),
                stage: Stage::Epilogue,
                dependency: "build".to_owned(),
                dependency_stage: Stage::Iteration,
            }
        );

        let mut publish = agent("publish", &["wrap"]);
        publish.stage = Stage::Epilogue;
        let ok = plan(vec![wrap, publish])
            .validate()
            .expect("one stage, one graph");
        assert_eq!(ok.plan().tasks.len(), 2);
    }

    fn reviewer(name: &str, deps: &[&str], target: &str, max_rounds: u32) -> Task {
        chain_reviewer(name, deps, &[target], max_rounds)
    }

    fn chain_reviewer(name: &str, deps: &[&str], targets: &[&str], max_rounds: u32) -> Task {
        let mut t = agent(name, deps);
        t.revise = Some(Revise {
            tasks: targets.iter().map(|target| (*target).into()).collect(),
            max_rounds,
        });
        t
    }

    fn refused(tasks: Vec<Task>) -> PlanError {
        plan(tasks).validate().unwrap_err()
    }

    /// A plan that arrives as JSON never passes through the starlark front end, so every
    /// structural fact about a revise loop is checked here or nowhere.
    #[test]
    fn a_revise_loop_round_trips_and_validates_on_the_json_route() {
        let p = plan(vec![
            agent("author", &[]),
            reviewer("repro", &["author"], "author", 3),
        ]);
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json["task"][1]["revise"],
            serde_json::json!({"task": "author", "max_rounds": 3})
        );
        assert!(json["task"][0].get("revise").is_none(), "{json}");
        let back = Plan::from_json_str(&json.to_string())
            .unwrap()
            .validate()
            .unwrap();
        assert_eq!(
            back.get(&"repro".into()).and_then(|t| t.revise.clone()),
            Some(Revise {
                tasks: vec!["author".into()],
                max_rounds: 3
            })
        );
    }

    #[test]
    fn a_chain_revise_serializes_as_tasks_and_one_target_as_task() {
        let p = plan(vec![
            agent("author", &[]),
            agent("build", &["author"]),
            chain_reviewer("confirm", &["build"], &["author", "build"], 2),
        ]);
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json["task"][2]["revise"],
            serde_json::json!({"tasks": ["author", "build"], "max_rounds": 2})
        );
        let toml = toml::to_string(&p).unwrap();
        let back = Plan::from_toml_str(&toml).unwrap().validate().unwrap();
        assert_eq!(
            back.get(&"confirm".into()).and_then(|t| t.revise.clone()),
            Some(Revise {
                tasks: vec!["author".into(), "build".into()],
                max_rounds: 2
            })
        );
        for (body, why) in [
            (
                r#"{"task": "a", "tasks": ["b"], "max_rounds": 2}"#,
                "both `task` and `tasks`",
            ),
            (r#"{"max_rounds": 2}"#, "names no task"),
            (r#"{"tasks": [], "max_rounds": 2}"#, "names no task"),
        ] {
            let err = serde_json::from_str::<Revise>(body).unwrap_err();
            assert!(err.to_string().contains(why), "{body}: {err}");
        }
    }

    #[test]
    fn a_reviewer_cannot_be_conditional_and_what_it_revises_can() {
        let gate = output_route("gate", "classify", &["frontend", "uncertain"]);
        let base = || vec![agent("classify", &[]), gate.clone()];
        let mut tasks = base();
        tasks.push(on(
            agent("author", &["gate"]),
            "gate",
            "area",
            &["scheduler"],
        ));
        tasks.push(reviewer("repro", &["author"], "author", 3));
        plan(tasks).validate().unwrap();

        let mut tasks = base();
        tasks.push(agent("author", &[]));
        tasks.push(on(
            reviewer("repro", &["author", "gate"], "author", 3),
            "gate",
            "area",
            &["scheduler"],
        ));
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenOnReviewer {
                task: "repro".into(),
            }
        );
    }

    #[test]
    fn a_reviewer_must_reach_what_it_revises() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                reviewer("repro", &[], "author", 3)
            ]),
            PlanError::ReviseTargetUnreachable {
                task: "repro".into(),
                target: "author".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                agent("side", &[]),
                chain_reviewer("repro", &["author"], &["author", "side"], 3)
            ]),
            PlanError::ReviseTargetUnreachable {
                task: "repro".into(),
                target: "side".into()
            }
        );
        assert_eq!(
            refused(vec![chain_reviewer("repro", &[], &["repro"], 3)]),
            PlanError::ReviseTargetUnreachable {
                task: "repro".into(),
                target: "repro".into()
            }
        );
    }

    #[test]
    fn a_revise_built_in_code_still_names_a_task() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                chain_reviewer("repro", &["author"], &[], 3)
            ]),
            PlanError::ReviseNamesNoTask {
                task: "repro".into()
            }
        );
    }

    #[test]
    fn a_revise_names_known_tasks_once() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                chain_reviewer("repro", &["author"], &["author", "ghost"], 3)
            ]),
            PlanError::ReviseUnknownTarget {
                task: "repro".into(),
                target: "ghost".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                chain_reviewer("repro", &["author"], &["author", "author"], 3)
            ]),
            PlanError::ReviseTargetRepeated {
                task: "repro".into(),
                target: "author".into()
            }
        );
    }

    #[test]
    fn max_rounds_is_bounded_on_both_sides() {
        for got in [0, 1, MAX_ROUNDS_CEILING + 1] {
            assert_eq!(
                refused(vec![
                    agent("author", &[]),
                    reviewer("repro", &["author"], "author", got)
                ]),
                PlanError::RoundsOutOfRange {
                    task: "repro".into(),
                    got
                }
            );
        }
        for ok in [2, MAX_ROUNDS_CEILING] {
            assert!(
                plan(vec![
                    agent("author", &[]),
                    reviewer("repro", &["author"], "author", ok)
                ])
                .validate()
                .is_ok()
            );
        }
    }

    #[test]
    fn only_agent_command_and_evaluate_tasks_take_part_in_a_revise_loop() {
        let mut reducer = top_k("pick", &["author"]);
        reducer.revise = Some(Revise {
            tasks: vec!["author".into()],
            max_rounds: 2,
        });
        assert_eq!(
            refused(vec![emitting("author", &[], &["score"]), reducer]),
            PlanError::ReviseOnUnsupportedTask {
                task: "pick".into(),
                member: "pick".into(),
                kind: "top_k"
            }
        );
        assert_eq!(
            refused(vec![
                emitting("author", &[], &["score"]),
                top_k("fold", &["author"]),
                chain_reviewer("repro", &["fold"], &["author", "fold"], 2),
            ]),
            PlanError::ReviseOnUnsupportedTask {
                task: "repro".into(),
                member: "fold".into(),
                kind: "top_k"
            }
        );
    }

    #[test]
    fn repair_is_bounded_and_belongs_to_agent_tasks() {
        for ok in [0, 1, MAX_REPAIR_CEILING] {
            let mut t = agent("plan", &[]);
            t.repair = ok;
            plan(vec![t]).validate().unwrap();
        }
        let mut t = agent("plan", &[]);
        t.repair = MAX_REPAIR_CEILING + 1;
        assert_eq!(
            refused(vec![t]),
            PlanError::RepairOutOfRange {
                task: "plan".into(),
                got: MAX_REPAIR_CEILING + 1,
            }
        );
        let mut t = agent("probe", &[]);
        t.task = TaskKind::Command {
            command: "./probe.sh".into(),
        };
        t.repair = 1;
        assert_eq!(
            refused(vec![t]),
            PlanError::RepairOnUnsupportedTask {
                task: "probe".into(),
                kind: "command",
            }
        );
        let mut t = agent("plan", &[]);
        t.repair = 2;
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains(r#""repair":2"#), "{json}");
        assert!(
            !serde_json::to_string(&agent("plain", &[]))
                .unwrap()
                .contains("repair")
        );
    }

    #[test]
    fn a_revise_loop_does_not_run_over_a_fanout() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let mut mapped = agent("audit", &["discover"]);
        mapped.over = Some(targets);
        mapped.max_fanout = Some(4);
        assert_eq!(
            refused(vec![
                emitting("discover", &[], &["targets"]),
                mapped,
                reviewer("repro", &["audit"], "audit", 2),
            ]),
            PlanError::ReviseWithFanout {
                task: "repro".into(),
                member: "audit".into()
            }
        );
    }

    #[test]
    fn a_task_is_in_one_loop_and_loops_do_not_chain() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                reviewer("left", &["author"], "author", 2),
                reviewer("right", &["author"], "author", 2),
            ]),
            PlanError::ReviseBodiesOverlap {
                left: "left".into(),
                right: "right".into(),
                member: "author".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                reviewer("repro", &["author"], "author", 2),
                reviewer("confirm", &["repro"], "repro", 2),
            ]),
            PlanError::NestedRevise {
                task: "confirm".into(),
                target: "repro".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                agent("build", &["author"]),
                chain_reviewer("check", &["build"], &["author", "build"], 2),
                reviewer("lint", &["build"], "build", 2),
            ]),
            PlanError::ReviseBodiesOverlap {
                left: "check".into(),
                right: "lint".into(),
                member: "build".into()
            }
        );
    }

    #[test]
    fn a_revise_loop_lists_every_task_between_its_members() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                agent("build", &["author"]),
                reviewer("repro", &["author", "build"], "author", 2),
            ]),
            PlanError::ReviseSkipsATask {
                task: "repro".into(),
                skipped: "build".into(),
                body: vec!["author".into(), "repro".into()]
            }
        );
        assert_eq!(
            refused(vec![
                agent("pick", &[]),
                agent("build", &["pick"]),
                agent("rig", &["build"]),
                chain_reviewer("confirm", &["rig"], &["pick", "rig"], 3),
            ]),
            PlanError::ReviseSkipsATask {
                task: "confirm".into(),
                skipped: "build".into(),
                body: vec!["pick".into(), "rig".into(), "confirm".into()]
            }
        );
        let ok = plan(vec![
            agent("resolve", &[]),
            agent("pick", &["resolve"]),
            agent("build", &["pick"]),
            agent("rig", &["build", "resolve"]),
            chain_reviewer("confirm", &["rig", "resolve"], &["pick", "build", "rig"], 3),
            agent("deliver", &["confirm", "build"]),
        ])
        .validate()
        .expect("a chain with inputs and dependents outside it");
        let loops = ok.round_loops();
        assert_eq!(loops.len(), 1);
        let names: Vec<&str> = loops[0].body.iter().map(|t| t.name.0.as_str()).collect();
        assert_eq!(names, ["pick", "build", "rig", "confirm"]);
        assert_eq!(loops[0].decider.name.0, "confirm");
        assert_eq!(loops[0].max_rounds, 3);
    }

    fn decider(name: &str, deps: &[&str], body: &[&str], rounds: u32) -> Task {
        let mut t = agent(name, deps);
        t.emits = typed(&[("go", FieldType::Boolean)]);
        t.loop_while = Some(Loop {
            body: body.iter().map(|member| (*member).into()).collect(),
            again: Again {
                field: OutputField("go".into()),
                is: Vec::new(),
            },
            rounds,
            duration: None,
        });
        t
    }

    #[test]
    fn every_loop_with_an_error_is_reported_with_its_decider() {
        assert_eq!(
            refused(vec![
                agent("draft", &[]),
                decider("score", &["draft"], &["draft", "score"], 0),
                agent("plan", &[]),
                decider("check", &["plan"], &["plan"], 3),
            ]),
            PlanError::Many {
                errors: vec![
                    (
                        "score".into(),
                        PlanError::LoopRoundsOutOfRange {
                            task: "score".into(),
                            got: 0
                        }
                    ),
                    (
                        "check".into(),
                        PlanError::LoopBodyOmitsDecider {
                            task: "check".into()
                        }
                    ),
                ]
            }
        );
        let mut seed = agent("seed", &[]);
        seed.emits = typed(&[("items", FieldType::List)]);
        let mut fan = agent("fan", &["seed"]);
        fan.over = Some(OutputRef {
            task: "seed".into(),
            field: OutputField("items".into()),
        });
        fan.max_fanout = Some(4);
        assert_eq!(
            refused(vec![
                seed,
                fan,
                decider("score", &["fan"], &["fan", "score"], 3),
                agent("pick", &[]),
                agent("build", &["pick"]),
                decider("check", &["build"], &["pick", "check"], 3),
            ]),
            PlanError::Many {
                errors: vec![
                    (
                        "score".into(),
                        PlanError::LoopWithFanout {
                            task: "score".into(),
                            member: "fan".into()
                        }
                    ),
                    (
                        "check".into(),
                        PlanError::LoopSkipsATask {
                            task: "check".into(),
                            skipped: "build".into(),
                            body: vec!["pick".into(), "check".into()]
                        }
                    ),
                ]
            }
        );
    }

    #[test]
    fn a_timeout_round_trips_and_is_refused_where_nothing_would_enforce_it() {
        let parsed = Plan::from_toml_str(
            r#"
            version = 1
            [budget]
            usd = 1.0
            [[task]]
            name = "build"
            kind = "command"
            command = "make"
            timeout = "90m"
            "#,
        )
        .unwrap();
        assert_eq!(
            parsed.tasks[0].timeout.map(|t| t.get()),
            Some(std::time::Duration::from_secs(5400))
        );
        let json = serde_json::to_string(&parsed).unwrap();
        assert!(json.contains("\"timeout\":\"90m\""), "{json}");
        let back = Plan::from_json_str(&json).unwrap();
        assert_eq!(back.tasks[0].timeout, parsed.tasks[0].timeout);
        back.validate().unwrap();

        let zero = Plan::from_toml_str(
            "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"true\"\ntimeout = \"0s\"\n",
        )
        .unwrap_err();
        assert!(format!("{zero:#}").contains("positive"), "{zero:#}");

        let mut fold = top_k("fold", &["a"]);
        fold.timeout = Some("1m".parse().unwrap());
        assert_eq!(
            refused(vec![agent("a", &[]), fold]),
            PlanError::TimeoutOnUntimedTask {
                task: "fold".into(),
                kind: "top_k",
            }
        );
    }

    #[test]
    fn a_timeout_past_the_wall_clock_ceiling_is_refused_naming_the_task() {
        let timed = |name: &str, deps: &[&str], timeout: &str| {
            let mut t = agent(name, deps);
            t.timeout = Some(timeout.parse().unwrap());
            t
        };
        let graph = plan(vec![
            agent("scan", &[]),
            timed("prepare", &["scan"], "110m"),
            timed("report", &["prepare"], "3h"),
        ])
        .validate()
        .unwrap();
        let hour = std::time::Duration::from_secs(3600);

        let refused = graph.check_timeouts(hour).unwrap_err();
        assert_eq!(
            refused,
            TimeoutPastCeiling {
                task: "prepare".into(),
                timeout: "110m".parse().unwrap(),
                ceiling: hour,
            },
            "the first task in dependency order past the ceiling is the one named"
        );
        assert_eq!(
            refused.to_string(),
            "task \"prepare\" declares timeout 110m, longer than this run's --max-time 1h. The \
             run's ceiling is the longest any task may declare; shorten the timeout or raise \
             --max-time"
        );
        assert_eq!(
            graph.check_timeouts(2 * hour).unwrap_err().task,
            TaskName::from("report")
        );
        assert_eq!(
            graph.check_timeouts(3 * hour),
            Ok(()),
            "a timeout equal to the ceiling fits"
        );
        assert_eq!(
            plan(vec![agent("a", &[])])
                .validate()
                .unwrap()
                .check_timeouts(std::time::Duration::from_secs(1)),
            Ok(()),
            "a task without a timeout is bounded by the ceiling alone"
        );
    }

    #[test]
    fn revision_is_a_reserved_input_name() {
        assert_eq!(
            refused(vec![agent("revision", &[]), agent("author", &["revision"])]),
            PlanError::ReservedDependencyName {
                task: "author".into(),
                dependency: "revision".into()
            }
        );
    }

    #[test]
    fn early_completion_fields_cannot_be_promised_in_emits() {
        for field in RESERVED_OUTPUTS {
            assert_eq!(
                plan(vec![emitting("done", &[], &["verdict", field])])
                    .validate()
                    .unwrap_err(),
                PlanError::ReservedOutputField {
                    task: "done".into(),
                    field: field.into()
                }
            );
        }
    }

    fn mapped(mut task: Task, producer: &str, field: &str) -> Task {
        task.over = Some(OutputRef {
            task: producer.into(),
            field: OutputField(field.into()),
        });
        task.max_fanout = Some(8);
        task
    }

    fn keyed(mut task: Task, refs: &[(&str, &str)]) -> Task {
        task.keyed = refs
            .iter()
            .map(|(task, field)| OutputRef {
                task: (*task).into(),
                field: OutputField((*field).into()),
            })
            .collect();
        task
    }

    fn producer() -> Task {
        Task {
            emits: fields(&["members", "others", "facts"]),
            ..agent("prepare", &[])
        }
    }

    /// prepare -> gate[k] -> fix[k] (scheduler) | punt[k] (frontend, uncertain)
    fn mapped_routing() -> Vec<Task> {
        vec![
            producer(),
            mapped(model_route("gate", &["prepare"], &[]), "prepare", "members"),
            on(
                mapped(agent("fix", &["prepare", "gate"]), "prepare", "members"),
                "gate",
                "area",
                &["scheduler"],
            ),
            on(
                mapped(agent("punt", &["prepare", "gate"]), "prepare", "members"),
                "gate",
                "area",
                &["frontend", "uncertain"],
            ),
        ]
    }

    #[test]
    fn a_task_mapped_over_the_same_list_may_gate_on_a_mapped_route() {
        plan(mapped_routing()).validate().unwrap();
    }

    #[test]
    fn a_when_on_a_mapped_route_needs_a_task_mapped_over_the_same_list() {
        let mut tasks = mapped_routing();
        tasks[2] = on(
            agent("fix", &["prepare", "gate"]),
            "gate",
            "area",
            &["scheduler"],
        );
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenOnUnalignedRoute {
                task: "fix".into(),
                route: "gate".into(),
                route_over: "prepare.members".into(),
                task_over: "is not mapped".into(),
            }
        );
        let mut tasks = mapped_routing();
        tasks[2] = on(
            mapped(agent("fix", &["prepare", "gate"]), "prepare", "others"),
            "gate",
            "area",
            &["scheduler"],
        );
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenOnUnalignedRoute {
                task: "fix".into(),
                route: "gate".into(),
                route_over: "prepare.members".into(),
                task_over: "maps over prepare.others".into(),
            }
        );
    }

    #[test]
    fn a_mapped_route_still_has_to_route_every_label() {
        let mut tasks = mapped_routing();
        tasks.pop();
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::UnroutedLabels {
                route: "gate".into(),
                question: "area".into(),
                labels: vec!["frontend".into(), "uncertain".into()],
            }
        );
    }

    #[test]
    fn keyed_narrows_an_object_field_of_an_unmapped_dependency() {
        let tasks = vec![
            producer(),
            keyed(
                mapped(agent("analyze", &["prepare"]), "prepare", "members"),
                &[("prepare", "facts")],
            ),
        ];
        plan(tasks).validate().unwrap();
        let tasks = vec![
            Task {
                emits: typed(&[("members", FieldType::List), ("facts", FieldType::Object)]),
                ..agent("prepare", &[])
            },
            keyed(
                mapped(
                    model_route(
                        "gate",
                        &["prepare"],
                        &["scheduler", "frontend", "uncertain"],
                    ),
                    "prepare",
                    "members",
                ),
                &[("prepare", "facts")],
            ),
        ];
        plan(tasks).validate().unwrap();
    }

    #[test]
    fn keyed_is_refused_where_it_cannot_narrow() {
        let analyze = || mapped(agent("analyze", &["prepare"]), "prepare", "members");
        let cases: Vec<(Vec<Task>, PlanError)> = vec![
            (
                vec![
                    producer(),
                    keyed(agent("analyze", &["prepare"]), &[("prepare", "facts")]),
                ],
                PlanError::KeyedWithoutOver {
                    task: "analyze".into(),
                },
            ),
            (
                vec![
                    producer(),
                    agent("other", &[]),
                    keyed(analyze(), &[("other", "facts")]),
                ],
                PlanError::KeyedNotADependency {
                    task: "analyze".into(),
                    reference: "other.facts".into(),
                },
            ),
            (
                vec![
                    producer(),
                    Task {
                        emits: fields(&["facts"]),
                        ..mapped(agent("probe", &["prepare"]), "prepare", "members")
                    },
                    keyed(
                        mapped(
                            agent("analyze", &["prepare", "probe"]),
                            "prepare",
                            "members",
                        ),
                        &[("probe", "facts")],
                    ),
                ],
                PlanError::KeyedFromMapped {
                    task: "analyze".into(),
                    reference: "probe.facts".into(),
                },
            ),
            (
                vec![producer(), keyed(analyze(), &[("prepare", "nope")])],
                PlanError::KeyedUndeclared {
                    task: "analyze".into(),
                    reference: "prepare.nope".into(),
                    producer: "prepare".into(),
                    field: "nope".into(),
                },
            ),
            (
                vec![
                    agent("prepare", &[]),
                    keyed(analyze(), &[("prepare", "facts")]),
                ],
                PlanError::KeyedUndeclared {
                    task: "analyze".into(),
                    reference: "prepare.facts".into(),
                    producer: "prepare".into(),
                    field: "facts".into(),
                },
            ),
            (
                vec![
                    Task {
                        emits: typed(&[("members", FieldType::List), ("facts", FieldType::List)]),
                        ..agent("prepare", &[])
                    },
                    keyed(analyze(), &[("prepare", "facts")]),
                ],
                PlanError::KeyedNotObject {
                    task: "analyze".into(),
                    reference: "prepare.facts".into(),
                    declared: Box::new(FieldType::List),
                },
            ),
        ];
        for (tasks, expected) in cases {
            assert_eq!(plan(tasks).validate().unwrap_err(), expected);
        }
    }

    #[test]
    fn a_route_may_not_depend_on_a_task_named_files() {
        let tasks = vec![
            agent("files", &[]),
            model_route("gate", &["files"], &["scheduler", "frontend", "uncertain"]),
        ];
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::RouteDependsOnFiles {
                task: "gate".into()
            }
        );
    }

    fn reading(mut route: Task, files: &[&str]) -> Task {
        if let TaskKind::Route { decider, .. } = &mut route.task {
            *decider = Decider::Model {
                min_confidence: 0.8,
                files: files.iter().map(|f| (*f).to_string()).collect(),
            };
        }
        route
    }

    fn with_file(mut task: Task, path: &str, schema: bool) -> Task {
        task.emits_files.push(DeclaredFile {
            path: path.into(),
            schema: schema.then(|| {
                crucible_contract::emits::JsonSchema::parse(r#"{"type": "object"}"#).unwrap()
            }),
        });
        task
    }

    #[test]
    fn a_route_reads_only_files_its_dependencies_declare_with_a_schema() {
        let all = &["scheduler", "frontend", "uncertain"];
        plan(vec![
            with_file(agent("analyze", &[]), "RESULT.json", true),
            reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
        ])
        .validate()
        .unwrap();
        assert_eq!(
            plan(vec![
                agent("analyze", &[]),
                reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteFileUndeclared {
                task: "judge".into(),
                path: "RESULT.json".into(),
            }
        );
        assert_eq!(
            plan(vec![
                with_file(agent("analyze", &[]), "RESULT.json", false),
                reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteFileWithoutSchema {
                task: "judge".into(),
                path: "RESULT.json".into(),
            }
        );
    }

    #[test]
    fn a_route_reads_a_mapped_dependencys_file_only_when_aligned_with_it() {
        let all = &["scheduler", "frontend", "uncertain"];
        let analyze = || {
            with_file(
                mapped(agent("analyze", &["prepare"]), "prepare", "members"),
                "RESULT.json",
                true,
            )
        };
        plan(vec![
            producer(),
            analyze(),
            reading(
                mapped(
                    model_route("judge", &["prepare", "analyze"], all),
                    "prepare",
                    "members",
                ),
                &["RESULT.json"],
            ),
        ])
        .validate()
        .unwrap();
        assert_eq!(
            plan(vec![
                producer(),
                analyze(),
                reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteFileFromUnaligned {
                task: "judge".into(),
                path: "RESULT.json".into(),
            }
        );
    }

    #[test]
    fn a_mapped_output_route_reads_an_unaligned_source_as_objects_keyed_by_element() {
        let gate = || {
            let mut gate = mapped(output_route("gate", "facts", &[]), "prepare", "members");
            gate.depends_on.push("prepare".into());
            gate
        };
        let routed = |source: Task| {
            vec![
                producer(),
                source,
                gate(),
                on(
                    mapped(agent("act", &["prepare", "gate"]), "prepare", "members"),
                    "gate",
                    "area",
                    &["scheduler", "frontend", "uncertain"],
                ),
            ]
        };
        plan(routed(Task {
            emits: typed(&[("area", FieldType::Object)]),
            ..agent("facts", &[])
        }))
        .validate()
        .unwrap();
        assert_eq!(
            plan(routed(Task {
                emits: typed(&[("area", one_of(&["scheduler", "frontend"]))]),
                ..agent("facts", &[])
            }))
            .validate()
            .unwrap_err(),
            PlanError::RouteSourceNotKeyed {
                task: "gate".into(),
                route_over: "prepare.members".into(),
                source_task: "facts".into(),
                question: "area".into(),
                declared: Box::new(one_of(&["scheduler", "frontend"])),
            }
        );
    }

    fn score_route(levels: &[&str]) -> Task {
        use crucible_contract::decision::ChoiceOption;
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(
                    qid("risk"),
                    Question {
                        instructions: "How risky?".into(),
                        kind: QuestionKind::Score {
                            levels: levels
                                .iter()
                                .map(|l| ChoiceOption {
                                    label: Label::new(*l).unwrap(),
                                    description: None,
                                })
                                .collect(),
                        },
                        drop: Vec::new(),
                    }
                    .into(),
                )]),
                decider: Decider::Output {
                    task: "classify".into(),
                },
            },
            ..agent("gate", &["classify"])
        }
    }

    #[test]
    fn an_output_score_is_answerable_only_by_level_labels() {
        let check = |levels: &[&str], ty: FieldType| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[("risk", ty)]);
            plan(vec![classify, score_route(levels)]).validate()
        };
        for ok in [
            one_of(&["low", "high"]),
            one_of(&["high", "uncertain"]),
            schema(serde_json::json!({"enum": ["low", "medium"]})),
        ] {
            check(&["low", "medium", "high"], ok).unwrap();
        }
        for (levels, bad) in [
            (&["low", "high"][..], FieldType::Boolean),
            (&["no", "yes"][..], FieldType::Boolean),
            (
                &["no", "yes"][..],
                schema(serde_json::json!({"type": "boolean"})),
            ),
            (
                &["no", "yes"][..],
                schema(serde_json::json!({"enum": ["no", true]})),
            ),
            (&["low", "high"][..], FieldType::String),
            (&["low", "high"][..], one_of(&["low", "extreme"])),
        ] {
            let expected = format!("labels from {}|uncertain", levels.join("|"));
            assert_eq!(
                check(levels, bad.clone()).unwrap_err(),
                PlanError::RouteSourceUnanswerable {
                    task: "gate".into(),
                    source_task: "classify".into(),
                    question: "risk".into(),
                    declared: Box::new(bad),
                    expected,
                }
            );
        }
    }

    #[test]
    fn a_mapped_output_route_refuses_a_source_mapped_over_another_list() {
        let mut gate = mapped(
            output_route("gate", "facts", &["scheduler", "frontend", "uncertain"]),
            "prepare",
            "members",
        );
        gate.depends_on.push("prepare".into());
        let facts = Task {
            emits: typed(&[("area", FieldType::Object)]),
            ..mapped(agent("facts", &["prepare"]), "prepare", "others")
        };
        assert_eq!(
            plan(vec![producer(), facts, gate]).validate().unwrap_err(),
            PlanError::RouteSourceMappedUnaligned {
                task: "gate".into(),
                source_task: "facts".into(),
            }
        );
    }

    fn package_question(field: &str, drop: &[&str]) -> CompiledQuestion {
        use crucible_contract::decision::{DynamicChoice, OptionSource};
        CompiledQuestion::Dynamic(DynamicChoice {
            instructions: "Which shipped package does the flaw affect?".into(),
            options_from: OptionSource {
                task: "prepare".into(),
                field: field.into(),
            },
            drop: drop.iter().map(|l| label(l)).collect(),
        })
    }

    fn dynamic_route(question: CompiledQuestion) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("package"), question)]),
                decider: Decider::Model {
                    min_confidence: 0.8,
                    files: Vec::new(),
                },
            },
            needs: NEEDS_DECISION.into(),
            ..agent("match", &["prepare"])
        }
    }

    fn any_option(mut task: Task, is: &[&str]) -> Task {
        task = on(task, "match", "package", is);
        if let Some(when) = &mut task.when {
            when.any_option = true;
        }
        task
    }

    /// prepare -> match[k] -> analyze[k] (any option) | review[k] (uncertain)
    fn dynamic_routing(prepare: Task) -> Vec<Task> {
        vec![
            prepare,
            mapped(
                dynamic_route(package_question("packages", &[])),
                "prepare",
                "members",
            ),
            any_option(
                mapped(
                    agent("analyze", &["prepare", "match"]),
                    "prepare",
                    "members",
                ),
                &[],
            ),
            on(
                mapped(agent("review", &["prepare", "match"]), "prepare", "members"),
                "match",
                "package",
                &["uncertain"],
            ),
        ]
    }

    fn packages_producer(packages: FieldType) -> Task {
        Task {
            emits: typed(&[("members", FieldType::List), ("packages", packages)]),
            ..agent("prepare", &[])
        }
    }

    #[test]
    fn a_dynamic_choice_routed_by_any_option_and_uncertain_validates_and_round_trips() {
        let original = plan(dynamic_routing(packages_producer(FieldType::Object)));
        original.clone().validate().unwrap();
        let text = toml::to_string(&original).unwrap();
        assert!(text.contains("type = \"dynamic_choice\""), "{text}");
        assert!(text.contains("any_option = true"), "{text}");
        let back = Plan::from_toml_str(&text).unwrap();
        assert_eq!(back.tasks[2].when, original.tasks[2].when);
        assert_eq!(back.tasks[3].when, original.tasks[3].when);
        let TaskKind::Route { questions, .. } = &back.tasks[1].task else {
            panic!("match is not a route");
        };
        assert_eq!(
            questions[&qid("package")],
            package_question("packages", &[])
        );
        back.validate().unwrap();
        let unchanged = toml::to_string(&plan(routed())).unwrap();
        assert!(!unchanged.contains("any_option"), "{unchanged}");
    }

    #[test]
    fn an_unmapped_dynamic_choice_reads_a_list_and_a_mapped_one_an_object() {
        let unmapped = |packages: FieldType| {
            plan(vec![
                packages_producer(packages),
                dynamic_route(package_question("packages", &[])),
            ])
            .validate()
        };
        unmapped(FieldType::List).unwrap();
        assert_eq!(
            unmapped(FieldType::Object).unwrap_err(),
            PlanError::DynamicOptionsWrongType {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
                declared: Box::new(FieldType::Object),
                expected: "an unmapped route reads its options from a list",
            }
        );
        assert_eq!(
            plan(dynamic_routing(packages_producer(FieldType::List)))
                .validate()
                .unwrap_err(),
            PlanError::DynamicOptionsWrongType {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
                declared: Box::new(FieldType::List),
                expected: "a mapped route reads each element's options from an object keyed by \
                           element",
            }
        );
        let untyped = Task {
            emits: Emits::default(),
            ..agent("prepare", &[])
        };
        plan(dynamic_routing(untyped)).validate().unwrap();
    }

    #[test]
    fn a_dynamic_choice_reference_is_checked_the_way_keyed_is() {
        let reject = |tasks: Vec<Task>| plan(tasks).validate().unwrap_err();
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing[1] = mapped(
            dynamic_route(package_question("nope", &[])),
            "prepare",
            "members",
        );
        assert_eq!(
            reject(routing),
            PlanError::DynamicOptionsUndeclared {
                task: "match".into(),
                question: "package".into(),
                producer: "prepare".into(),
                field: "nope".into(),
            }
        );

        assert_eq!(
            reject(vec![
                packages_producer(FieldType::List),
                agent("other", &[]),
                Task {
                    depends_on: vec!["other".into()],
                    ..dynamic_route(package_question("packages", &[]))
                },
            ]),
            PlanError::DynamicOptionsNotADependency {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
            }
        );

        let mapped_prepare = Task {
            depends_on: vec!["seed".into()],
            ..mapped(packages_producer(FieldType::Object), "seed", "members")
        };
        assert_eq!(
            reject(vec![
                emitting("seed", &[], &["members"]),
                mapped_prepare,
                dynamic_route(package_question("packages", &[])),
            ]),
            PlanError::DynamicOptionsFromMapped {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
            }
        );
    }

    #[test]
    fn a_dynamic_choice_needs_a_decision_model() {
        let route = Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("package"), package_question("packages", &[]))]),
                decider: Decider::Output {
                    task: "prepare".into(),
                },
            },
            ..agent("match", &["prepare"])
        };
        assert_eq!(
            plan(vec![packages_producer(FieldType::List), route])
                .validate()
                .unwrap_err(),
            PlanError::DynamicOptionsOnOutputRoute {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
            }
        );
    }

    #[test]
    fn a_when_on_a_dynamic_choice_lists_only_uncertain_and_any_option() {
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing[3] = on(
            mapped(agent("review", &["prepare", "match"]), "prepare", "members"),
            "match",
            "package",
            &["uncertain", "p1"],
        );
        assert_eq!(
            plan(routing).validate().unwrap_err(),
            PlanError::WhenNamesDynamicOption {
                task: "review".into(),
                route: "match".into(),
                question: "package".into(),
                label: "p1".into(),
            }
        );

        let mut tasks = routed();
        tasks[2] = any_option(agent("fix", &["gate"]), &["scheduler"]);
        if let Some(when) = &mut tasks[2].when {
            when.task = "gate".into();
            when.question = qid("area");
        }
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenAnyOptionOnDeclared {
                task: "fix".into(),
                route: "gate".into(),
                question: "area".into(),
            }
        );
    }

    #[test]
    fn a_dynamic_choice_drops_only_uncertain() {
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing[1] = mapped(
            dynamic_route(package_question("packages", &["none"])),
            "prepare",
            "members",
        );
        assert!(matches!(
            plan(routing).validate().unwrap_err(),
            PlanError::InvalidQuestion { .. }
        ));
    }

    #[test]
    fn a_routed_dynamic_choice_needs_a_when_for_its_options() {
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing.remove(2);
        assert_eq!(
            plan(routing.clone()).validate().unwrap_err(),
            PlanError::UnroutedOptions {
                route: "match".into(),
                question: "package".into(),
            }
        );
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing.remove(3);
        assert_eq!(
            plan(routing.clone()).validate().unwrap_err(),
            PlanError::UnroutedLabels {
                route: "match".into(),
                question: "package".into(),
                labels: vec!["uncertain".into()],
            }
        );
        routing[1] = mapped(
            dynamic_route(package_question("packages", &["uncertain"])),
            "prepare",
            "members",
        );
        plan(routing).validate().unwrap();
    }

    #[test]
    fn an_any_option_when_admits_every_label_but_uncertain() {
        let when = any_option(agent("analyze", &["match"]), &[]).when.unwrap();
        assert!(when.admits("p1"));
        assert!(when.admits("none"));
        assert!(!when.admits("uncertain"));
        assert!(!when.admits("not a label"));
        assert_eq!(when.to_string(), "match.package in *");
        let both = any_option(agent("analyze", &["match"]), &["uncertain"])
            .when
            .unwrap();
        assert!(both.admits("uncertain"));
        assert_eq!(both.to_string(), "match.package in *|uncertain");
        let listed = on(agent("fix", &["gate"]), "gate", "area", &["scheduler"])
            .when
            .unwrap();
        assert!(listed.admits("scheduler"));
        assert!(!listed.admits("frontend"));
    }

    #[test]
    fn a_call_task_kind_round_trips() {
        let kind: TaskKind = serde_json::from_value(serde_json::json!({
            "kind": "call",
            "alias": "release",
            "target": "github_workflow",
            "bindings": {
                "version": {"from": "field", "producer": "plan", "field": "version"},
                "notes": {"from": "file", "producer": "plan", "path": "notes.md"},
            },
            "budget": {"wall_clock_secs": 600},
        }))
        .unwrap();
        let TaskKind::Call {
            alias,
            target,
            bindings,
            budget,
            ..
        } = &kind
        else {
            panic!("decoded {kind:?}");
        };
        assert_eq!(alias.as_str(), "release");
        assert_eq!(*target, crucible_contract::calls::CallKind::GithubWorkflow);
        assert_eq!(bindings.len(), 2);
        assert_eq!(budget.and_then(|b| b.wall_clock_secs), Some(600));
        assert_eq!(kind.label(), "call");
        assert!(!kind.spends());
        assert!(!kind.may_complete_early());
        let again: TaskKind = serde_json::from_value(serde_json::to_value(&kind).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&kind).unwrap()
        );
        assert!(
            serde_json::from_value::<TaskKind>(
                serde_json::json!({"kind": "call", "alias": "Bad", "target": "playbook"})
            )
            .is_err()
        );
    }

    #[test]
    fn bindings_round_trip_by_source() {
        for (binding, wire) in [
            (
                Binding::Literal {
                    value: json!({"a": [1]}),
                },
                json!({"from": "literal", "value": {"a": [1]}}),
            ),
            (
                Binding::Param {
                    name: "repo".into(),
                },
                json!({"from": "param", "name": "repo"}),
            ),
            (
                Binding::Field {
                    producer: TaskName("plan".into()),
                    field: OutputField("version".into()),
                },
                json!({"from": "field", "producer": "plan", "field": "version"}),
            ),
            (
                Binding::File {
                    producer: TaskName("plan".into()),
                    path: "notes.md".into(),
                },
                json!({"from": "file", "producer": "plan", "path": "notes.md"}),
            ),
            (Binding::Item { field: None }, json!({"from": "item"})),
        ] {
            assert_eq!(serde_json::to_value(&binding).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<Binding>(wire).unwrap(),
                binding.clone()
            );
        }
        assert_eq!(
            Binding::File {
                producer: TaskName("p".into()),
                path: "x".into()
            }
            .producer(),
            Some(&TaskName("p".into()))
        );
        assert!(serde_json::from_value::<Binding>(json!({"from": "env"})).is_err());
    }

    #[test]
    fn every_task_with_an_error_is_reported_with_its_name() {
        let mut lonely = agent("lonely", &[]);
        lonely.join = Join::Passed;
        let error = plan(vec![
            agent("a", &["a"]),
            agent("fine", &[]),
            agent("b", &["nope"]),
            lonely,
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            error,
            PlanError::Many {
                errors: vec![
                    ("a".into(), PlanError::SelfDependency { task: "a".into() }),
                    (
                        "b".into(),
                        PlanError::UnknownDependency {
                            task: "b".into(),
                            dependency: "nope".into()
                        }
                    ),
                    (
                        "lonely".into(),
                        PlanError::JoinPassedWithoutDependencies {
                            task: "lonely".into()
                        }
                    ),
                ]
            }
        );
        let rendered = error.to_string();
        assert_eq!(rendered.lines().count(), 3, "{rendered}");
        assert!(
            rendered.contains("depends on unknown task \"nope\""),
            "{rendered}"
        );
    }

    #[test]
    fn one_error_is_returned_as_itself_and_only_the_first_per_task() {
        let mut both = agent("both", &["both"]);
        both.join = Join::Passed;
        assert_eq!(
            plan(vec![both, agent("fine", &[])]).validate().unwrap_err(),
            PlanError::SelfDependency {
                task: "both".into()
            }
        );
    }

    #[test]
    fn a_cycle_is_looked_for_only_once_every_task_stands_alone() {
        let error = plan(vec![
            agent("a", &["b"]),
            agent("b", &["a"]),
            agent("c", &["nope"]),
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            error,
            PlanError::UnknownDependency {
                task: "c".into(),
                dependency: "nope".into()
            }
        );
        let error = plan(vec![agent("a", &["b"]), agent("b", &["a"])])
            .validate()
            .unwrap_err();
        assert!(
            matches!(error, PlanError::DependencyCycle { .. }),
            "{error}"
        );
    }
}
