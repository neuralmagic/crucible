//! Core IR names, constants, and scalar types.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use crucible_contract::decision::{Label, Question, QuestionId, QuestionKind, UNCERTAIN};
use crucible_contract::emits::FieldType;
use crucible_contract::path::TaskPath;
use serde::{Deserialize, Serialize};

use crate::duration::TaskTimeout;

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
    /// an instance's key escaped by [`crucible_contract::path::escape_key`] and each separator
    /// of a path written as `%2F`. Everything else names the task by its raw name.
    pub fn dir_name(&self) -> Cow<'_, str> {
        match TaskPath::parse(&self.0, |_| true) {
            Ok(path) => {
                let dir = path.dir_name();
                if dir == self.0 {
                    Cow::Borrowed(&self.0)
                } else {
                    Cow::Owned(dir)
                }
            }
            Err(_) => Cow::Borrowed(&self.0),
        }
    }

    /// The task whose files live under directory `dir`: the inverse of [`TaskName::dir_name`].
    /// A `%` that starts none of the key escapes is kept as written.
    pub fn from_dir_name(dir: &str) -> TaskName {
        match TaskPath::from_dir_name(dir, |_| true) {
            Ok(path) => TaskName(path.to_string()),
            Err(_) => TaskName(dir.to_owned()),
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
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ItemKeyError {
    #[error("an empty item names no instance")]
    Empty,
    #[error(
        "item {key:?} contains `[` or `]`, which delimit the key in an instance's name \
         `node[item]`"
    )]
    Bracket { key: String },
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
#[serde(deny_unknown_fields)]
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
    pub(crate) fn is_iteration(&self) -> bool {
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

/// `f64` fields deserialized through [`serde_json::Number`].
pub(crate) mod number {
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

/// The capability a model-decided route task needs.
pub const NEEDS_DECISION: &str = "decision";

/// The capability a human-decided route task needs: an orchestrator that takes answers.
pub const NEEDS_HUMAN: &str = "human";

pub const NEEDS_ANY: &str = "any";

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

/// The most repair turns one agent attempt may take.
pub const MAX_REPAIR_CEILING: u32 = 3;

/// Executor-enforced accounting limit; overruns fail the plan.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PlanBudget {
    pub usd: f64,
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

/// The most instances one mapped node may produce. Operator-owned, not author-owned: a bound a
/// pack could raise is not a bound.
pub const MAX_FANOUT_CEILING: u32 = 256;

/// Whether every value of `declared` is an answer an output-decided route accepts for
/// `question`: one of its labels or `uncertain`, where a boolean answers `yes` or `no` for
/// anything but a score.
pub(crate) fn answers(question: &Question, declared: &FieldType) -> bool {
    declared
        .answers_to(&question.kind)
        .is_some_and(|labels| labels.iter().all(|l| question.resolves_to(l)))
}

pub(crate) fn answerable_types(question: &Question) -> String {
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
