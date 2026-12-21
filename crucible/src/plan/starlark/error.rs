//! What the workflow compiler refuses, with the source span it refused at.

use crate::errors::FileError;
use crate::plan::deps::DepName;
use crate::plan::diag;
use crate::plan::ir::{MAX_FANOUT_CEILING, MAX_REPAIR_CEILING, MAX_ROUNDS_CEILING};
use crate::plan::starlark::gate::Condition;
use crate::plan::workflow::WorkflowError;
use starlark_syntax::codemap::FileSpan;

pub(crate) const MAX_SOURCE_BYTES: usize = 256 * 1024;
pub(crate) const MAX_PROMPT_BYTES: usize = 256 * 1024;
pub(crate) const MAX_SCHEMA_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TOTAL_EMBED_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_TASKS: usize = 128;
/// Tasks a source may build before `workflow(...)` picks the ones that ship. Loops and
/// comprehensions can construct far more than they include; these live on the Rust heap, which
/// [`MAX_EVAL_HEAP_BYTES`] does not bound.
pub(crate) const MAX_CONSTRUCTED_TASKS: usize = MAX_TASKS * 8;
/// A tick is one function call or one loop backedge. A hand-written workflow spends tens.
pub(crate) const MAX_EVAL_TICKS: u64 = 100_000;
pub(crate) const MAX_EVAL_HEAP_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_CALLSTACK: usize = 64;
pub(crate) const MAX_LOAD_MODULES: usize = 32;
pub(crate) const MAX_TOTAL_SOURCE_BYTES: usize = 4 * MAX_SOURCE_BYTES;
/// `def`, `if`, `for`, and comprehensions at any level; `load()` resolved by
/// [`loader`] against the pack. Re-export is off, so a symbol a library loads does not
/// leak through it, and types stay disabled.
/// How deep a source may nest before it is refused, counted before parsing.
///
/// `AstModule::parse` recurses on the shape of an expression and has no bound of its own, so a
/// few hundred levels overflow the native stack and abort the process. That happens before any
/// evaluation budget exists, and an abort bypasses the channel that turns a bad pack into a
/// recoverable round. Measured, a debug build dies between 200 and 400 levels on every nesting
/// shape the grammar has; this leaves better than a factor of two.
pub(crate) const MAX_NESTING_DEPTH: usize = 128;

/// Everything the Starlark frontend can reject. [`CompileError::At`] carries the
/// `file:line:col` prefix, so a located error is told from a bare one instead of sniffing a
/// formatted string.
///
/// Causes are real `source()` links, so the message a user reads comes from
/// [`crate::errors::report`] (or anyhow's `{:#}`), not from `Display` alone.
/// Where a compile error was found, in lines and columns rather than in prose. Both ends are
/// 1-based, matching what an editor shows and what the rendered message prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceSpan {
    pub begin_line: u32,
    pub begin_column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

/// A file and the span within it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceAnchor {
    pub file: String,
    pub span: SourceSpan,
}

impl From<&FileSpan> for SourceAnchor {
    fn from(at: &FileSpan) -> Self {
        let resolved = at.resolve();
        SourceAnchor {
            file: resolved.file,
            span: SourceSpan {
                begin_line: resolved.span.begin.line as u32 + 1,
                begin_column: resolved.span.begin.column as u32 + 1,
                end_line: resolved.span.end.line as u32 + 1,
                end_column: resolved.span.end.column as u32 + 1,
            },
        }
    }
}

/// Something a compile noticed that does not stop the pack from compiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub at: SourceAnchor,
    pub kind: WarningKind,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WarningKind {
    #[error("`{argument}` is deprecated; write `{replacement}`")]
    DeprecatedArgument {
        argument: &'static str,
        replacement: &'static str,
    },
    #[error("`{argument} = {value:?}` is deprecated; write `{argument} = {replacement:?}`")]
    DeprecatedValue {
        argument: &'static str,
        value: &'static str,
        replacement: &'static str,
    },
    #[error(
        "`stage = \"epilogue\"` is deprecated in a playbook; put the task in `ensure` on a block that holds the graph"
    )]
    EpilogueStage,
    #[error("`{by}` already makes `{dependency}` a dependency")]
    ImpliedDependency {
        dependency: String,
        by: &'static str,
    },
}

impl WarningKind {
    pub fn code(&self) -> &'static str {
        match self {
            WarningKind::DeprecatedArgument { .. } => "deprecated-argument",
            WarningKind::DeprecatedValue { .. } | WarningKind::EpilogueStage => "deprecated-value",
            WarningKind::ImpliedDependency { .. } => "implied-dependency",
        }
    }

    pub fn is_deprecation(&self) -> bool {
        match self {
            WarningKind::DeprecatedArgument { .. }
            | WarningKind::DeprecatedValue { .. }
            | WarningKind::EpilogueStage => true,
            WarningKind::ImpliedDependency { .. } => false,
        }
    }

    pub(crate) fn argument(&self) -> &'static str {
        match self {
            WarningKind::DeprecatedArgument { argument, .. }
            | WarningKind::DeprecatedValue { argument, .. } => argument,
            WarningKind::EpilogueStage => "stage",
            WarningKind::ImpliedDependency { .. } => "depends_on",
        }
    }
}

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}",
            self.at.file, self.at.span.begin_line, self.at.span.begin_column, self.kind
        )
    }
}

fn listed(errors: &[CompileError]) -> String {
    errors
        .iter()
        .map(|error| match error {
            CompileError::At { at, inner } => format!("{at}: {}", inner.message()),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error("named inputs require edition = 3 in the defining source root")]
    NamedInputsEdition,
    #[error("input {name:?} must reference a declared producer output, such as scan.findings")]
    NamedInputReference { name: String },
    #[error(transparent)]
    NamedInput(#[from] crate::plan::ir::inputs::InputError),
    /// An error located at its authoring site. The innermost site wins.
    #[error("{at}")]
    At {
        at: FileSpan,
        #[source]
        inner: Box<CompileError>,
    },
    #[error("{}", listed(.errors))]
    Many { errors: Vec<CompileError> },
    #[error(transparent)]
    File(#[from] FileError),
    #[error("prompt files must be UTF-8")]
    PromptNotUtf8(#[from] std::string::FromUtf8Error),
    #[error("parsing workflow Starlark: {message}")]
    Parse {
        message: String,
        /// Where the parser gave up, when it said. Kept as data so a marker can be placed without
        /// re-parsing the rendered message.
        at: Option<SourceAnchor>,
    },
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    #[error("serializing the compiled workflow")]
    Json(#[from] serde_json::Error),

    #[error("{call}({raw:?}) is {bytes} bytes; maximum is {max}")]
    EmbedTooLarge {
        call: &'static str,
        raw: String,
        bytes: u64,
        max: usize,
    },
    #[error("workflow embeds more than {MAX_TOTAL_EMBED_BYTES} bytes of prompt and schema files")]
    EmbedBudgetSpent,
    #[error("schema_file({raw:?}): {error}")]
    InvalidSchema {
        raw: String,
        error: crucible_contract::emits::SchemaError,
    },

    #[error(
        "an argument nests {depth} levels deep; maximum is {MAX_NESTING_DEPTH}. A loop can build \
         a value deeper than a source may be written."
    )]
    ValueTooDeep { depth: usize },
    #[error(
        "{path}:{line}: nests {depth} levels deep; maximum is {MAX_NESTING_DEPTH}. A source this \
         nested overflows the parser before any budget applies."
    )]
    SourceTooDeep {
        depth: usize,
        line: usize,
        path: String,
    },
    #[error("workflow source is {bytes} bytes; maximum is {MAX_SOURCE_BYTES}")]
    SourceTooLarge { bytes: usize },
    #[error("{}:{line}:{column}: {message}", path.display())]
    EditionManifest {
        path: std::path::PathBuf,
        line: u32,
        column: u32,
        message: String,
    },
    #[error("no source edition is resolved for {root:?}")]
    EditionRootMissing { root: crate::plan::deps::Root },
    #[error("{syntax} is unavailable in edition 3; use {replacement}")]
    EditionSyntax { syntax: String, replacement: String },
    #[error("cannot verify edition-3 migration of {function}; {replacement} before migrating")]
    EditionMigrationDynamic {
        function: String,
        replacement: &'static str,
    },
    #[error("{function} argument {argument:?} is unavailable in edition 3; use {replacement}")]
    EditionArgument {
        function: String,
        argument: String,
        replacement: String,
    },
    #[error(
        "the workflow evaluator panicked: {detail}. This is a defect in the evaluator, not in \
         the workflow, but the workflow is what reached it."
    )]
    EvalPanic { detail: String },
    #[error(
        "task {task:?} declares no output field {field:?}{}{}",
        suggestion.as_ref().map(|s| format!("; did you mean {s:?}?")).unwrap_or_default(),
        if declared.is_empty() {
            " (it declares no emits at all)".to_string()
        } else {
            format!(" (it emits: {declared})")
        }
    )]
    UndeclaredOutputField {
        task: String,
        field: String,
        suggestion: Option<String>,
        declared: String,
    },
    #[error("{call}({raw:?}) {why}")]
    PathRejected {
        call: &'static str,
        raw: String,
        why: String,
    },
    #[error("params must come before every statement but load()")]
    ParamsNotFirst,
    #[error("call targets must be readable without evaluating the source: {detail}")]
    CallTargetNotLiteral { detail: String },
    #[error("{detail}")]
    CallTargetInvalid { detail: String },
    #[error("{detail}")]
    CallsUnpinned { detail: String },
    #[error(
        "{ctor}({argument} = {name:?}) names no [[secret]] the pack's crucible.toml declares{}",
        suggestion.as_ref().map(|s| format!("; did you mean {s:?}?")).unwrap_or_default()
    )]
    CallCredentialUndeclared {
        ctor: &'static str,
        argument: &'static str,
        name: String,
        suggestion: Option<String>,
    },
    #[error(
        "{ctor}({argument} = {name:?}) names a [[secret]] of kind {kind}; {argument} takes a {wanted}"
    )]
    CallCredentialWrongKind {
        ctor: &'static str,
        argument: &'static str,
        name: String,
        kind: String,
        wanted: &'static str,
    },
    #[error("reading the [[secret]] declarations of crucible.toml: {detail}")]
    SecretsUnreadable { detail: String },
    #[error("params must be readable without evaluating the source: {detail}")]
    ParamsNotLiteral { detail: String },
    #[error("parameter {param:?} declares no type")]
    ParamNeedsType { param: String },
    #[error(
        "parameter {param:?} contains a dot; a launch addresses an agent task's setting as \
         <task>.<setting>, so a declared name cannot"
    )]
    ParamNameHasDot { param: String },
    #[error("parameter {param:?} field {field} must be {expected}")]
    ParamFieldWrongShape {
        param: String,
        field: &'static str,
        expected: &'static str,
    },
    #[error(
        "parameter {param:?} has unknown type {got:?}{}",
        suggestion.as_ref().map(|s| format!("; did you mean {s:?}?")).unwrap_or_default()
    )]
    UnknownParamType {
        param: String,
        got: String,
        suggestion: Option<String>,
    },
    #[error("parameter {param:?} uses unknown constructor {constructor:?}{}", suggestion.as_ref().map(|s| format!("; did you mean {s:?}?")).unwrap_or_default())]
    UnknownParamConstructor {
        param: String,
        constructor: String,
        suggestion: Option<String>,
    },
    #[error(
        "workflow.Playbook without tasks requires a result task; provide result = task or an explicit tasks list"
    )]
    InferredTasksNeedResult,
    #[error(
        "workflow.Playbook cannot infer tasks with task.Others(); provide an explicit tasks list"
    )]
    InferredTasksWithOthers,
    #[error(
        "workflow.Playbook cannot infer ownership of repeated task name {name:?}; provide an explicit tasks list"
    )]
    InferredTasksAmbiguousName { name: String },
    #[error(transparent)]
    CompoundShape(#[from] crate::plan::ir::predicate::PredicateError),
    #[error(
        "compound conditions require question selections or declared output predicates; otherwise() inside a compound is ambiguous, so name the accepted labels explicitly"
    )]
    CompoundOperand,
    #[error(
        "parameter {param:?} has unknown field {field:?}{}",
        suggestion.as_ref().map(|s| format!("; did you mean {s:?}?")).unwrap_or_default()
    )]
    UnknownParamField {
        param: String,
        field: String,
        suggestion: Option<String>,
    },
    #[error("parameter {param:?} is required and also has a default; it is one or the other")]
    ParamRequiredWithDefault { param: String },
    #[error(
        "parameter {param:?} is neither required nor defaulted, so a run that omits it has no \
         value to use"
    )]
    ParamNeedsDefault { param: String },
    #[error("parameter {param:?} default is not a {ty}")]
    ParamDefaultWrongType { param: String, ty: &'static str },
    #[error("parameter {param:?} declares {constraint} but is a {ty}")]
    ParamConstraintMismatch {
        param: String,
        constraint: &'static str,
        ty: &'static str,
    },
    #[error("parameter {param:?} pattern does not compile: {detail}")]
    ParamBadPattern { param: String, detail: String },
    #[error("parameter {param:?} declares both choices and choices_from; offer one list")]
    ParamChoicesConflict { param: String },
    #[error(
        "block {block:?} sets both isolated and worktree; worktree already runs each execution \
         apart, in one worktree for all its tasks"
    )]
    BlockWorktreeAndIsolated { block: String },
    #[error("parameter {param:?} declares confirm_from, but {detail}")]
    ParamBadConfirmFrom { param: String, detail: &'static str },
    #[error("parameter {param:?} sets allow_other without choices or choices_from")]
    ParamAllowOtherWithoutChoices { param: String },
    #[error("parameter {param:?} is keyed by {keyed_by:?}, but {detail}")]
    ParamKeyedByInvalid {
        param: String,
        keyed_by: String,
        detail: &'static str,
    },
    #[error("parameter {param:?} reads its form options from {task}.{field}, but {detail}")]
    ParamChoicesFromInvalid {
        param: String,
        task: String,
        field: String,
        detail: &'static str,
    },
    #[error(
        "task {task:?} produces or feeds the choices of parameter {param:?}, but it changes with \
         the launch values; a choices refresh runs without them, so build {task:?} from nothing \
         param() returns"
    )]
    ChoiceProducerReadsParams { param: String, task: String },
    #[error(
        "a source that declares choices_from must compile without launch values, so a choices \
         refresh can run, but it failed with placeholder values bound: {inner}"
    )]
    ChoiceProbeFailed {
        #[source]
        inner: Box<CompileError>,
    },
    #[error(
        "a choices refresh needs a parameter that declares choices_from, placeholder_from, or \
         confirm_from, and this source has none"
    )]
    RefreshWithoutProducers,
    #[error("parameter {param:?} is {field} {gate}, which {detail}")]
    ParamBadGate {
        param: String,
        field: &'static str,
        gate: Condition,
        detail: &'static str,
    },
    #[error(
        "parameter {param:?} is {field} {gate:?} = {value:?}, which is not one of {gate}'s \
         choices: {}",
        choices.join(", ")
    )]
    ParamGateNotAChoice {
        param: String,
        field: &'static str,
        gate: String,
        value: String,
        choices: Vec<String>,
    },
    #[error("parameters gate each other in a cycle: {}; break it", cycle.join(" -> "))]
    ParamGateCycle { cycle: Vec<String> },
    #[error("parameter {param:?} sets both enabled_by and disabled_by; keep one")]
    ParamGatedTwice { param: String },
    #[error("parameter {name:?} was supplied while {gate:?} {state}; {admit} to use it")]
    ParamNotEnabled {
        name: String,
        gate: String,
        state: String,
        admit: String,
    },
    #[error(
        "no value for required parameter {name:?}{}",
        if doc.is_empty() { String::new() } else { format!(" ({doc})") }
    )]
    MissingParam { name: String, doc: String },
    #[error(
        "no parameter {name:?} is declared{}",
        suggestion.as_ref().map(|s| format!("; did you mean {s:?}?")).unwrap_or_default()
    )]
    UnknownParam {
        name: String,
        suggestion: Option<String>,
    },
    #[error("parameter {param:?} value {got:?} is not {expected}")]
    ParamValueWrongType {
        param: String,
        got: String,
        expected: String,
    },
    #[error("parameter {param:?} value {got:?} {detail}")]
    ParamConstraintFailed {
        param: String,
        got: String,
        detail: String,
    },
    #[error("param({name:?}) names no declared parameter")]
    ParamNotDeclared { name: String },
    #[error(
        "param({name:?}) is not in effect for this launch, because its enabled_by or \
         disabled_by does not admit it; read it only where its gate admits it"
    )]
    ParamNotInEffect { name: String },
    #[error("call {task:?} cannot target {target:?}: {detail}")]
    CallTarget {
        task: String,
        target: String,
        detail: String,
    },
    #[error("call {task:?} cannot bind parameter {param:?}: {detail}")]
    CallBinding {
        task: String,
        param: String,
        detail: String,
    },
    #[error("call {task:?} maps over at most {max} items, not {got}")]
    CallFanout { task: String, got: u32, max: u32 },
    #[error("budget(...): {detail}")]
    BudgetInvalid { detail: String },
    #[error("file parameter {param:?} must declare max_bytes")]
    ParamFileNeedsMaxBytes { param: String },
    #[error("file parameter {param:?} declares max_bytes above the {max} byte limit")]
    ParamMaxBytesTooLarge { param: String, max: u64 },
    #[error(
        "param({name:?}) is a json or file parameter; tasks receive it under params, a call as a \
         binding, and an agent prompt as external input, not as a value in the source"
    )]
    ParamNotAValue { name: String },
    #[error("workflow evaluation failed: {0}")]
    Eval(String),
    #[error("workflow evaluation called fail(): {0}")]
    Failed(String),
    #[error("{function} expands to {count} tasks; maximum is {MAX_TASKS}")]
    TooManyTasks { function: String, count: usize },

    #[error("workflow loads more than {MAX_LOAD_MODULES} modules")]
    LoadBudgetSpent,
    #[error("load({raw:?}) forms a cycle")]
    LoadCycle { raw: String },
    #[error("workflow and its loaded modules exceed {MAX_TOTAL_SOURCE_BYTES} bytes of source")]
    LoadSourceBudgetSpent,
    #[error("{name} comes from {module}: add load({module:?}, {name:?})")]
    NotLoaded { name: String, module: &'static str },
    #[error("load({raw:?}): {detail}")]
    BuiltinModule { raw: String, detail: String },
    #[error("load({raw:?}) resolved to no module")]
    LoadUnresolved { raw: String },
    #[error("{call}({raw:?}) names dependency \"{name}\", which crucible.toml does not declare")]
    DepUnknown {
        call: &'static str,
        raw: String,
        name: DepName,
    },
    #[error("{call}({raw:?}) reaches into vendored dependency \"{name}\"; write @{name}//path")]
    DepByPath {
        call: &'static str,
        raw: String,
        name: DepName,
    },
    #[error(transparent)]
    Deps(#[from] crate::plan::deps::Error),
    #[error("unknown workflow variable {name:?}{}", diag::hint(.suggestion.as_deref()))]
    UnknownVariable {
        name: String,
        suggestion: Option<String>,
    },
    #[error("workflow integers must fit in 32 bits")]
    IntegerTooWide,

    #[error("unknown workflow DSL function {function:?}{}", diag::hint(.suggestion.as_deref()))]
    UnknownFunction {
        function: String,
        suggestion: Option<String>,
    },
    #[error(".{method}() takes no positional arguments; use named options")]
    MethodPositional { method: String },
    #[error(
        "{task}.optional names a declared output field; use {helper}({task:?}) to mark the dependency optional"
    )]
    OptionalFieldCollision { task: String, helper: &'static str },
    #[error("output reference {reference:?} is not callable")]
    OutputNotCallable { reference: String },
    #[error("{function}() takes exactly one positional argument")]
    NotOnePositional { function: String },
    #[error("{function}() received the wrong value type")]
    WrongPositionalType { function: String },
    #[error("{function}() task constructor arguments must be named")]
    PositionalArgument { function: String },
    #[error("{function}() has unknown argument {argument:?}{}", diag::hint(.suggestion.as_deref()))]
    UnknownArgument {
        function: String,
        argument: String,
        suggestion: Option<String>,
    },

    #[error("{constructor}() accepts one task list, positionally or as tasks = [...], never both")]
    WorkflowTasks { constructor: &'static str },
    #[error("{constructor}() selects type = \"playbook\"; omit the type argument")]
    FixedWorkflowType { constructor: &'static str },
    #[error(
        "workflow type {got:?} is gone; every workflow is a playbook, so drop `type` or set it to \"playbook\""
    )]
    UnknownWorkflowType { got: String },
    #[error("workflow tasks must be a list of task constructor values")]
    TasksNotList,
    #[error("{function} entries must be task constructor values")]
    TaskListEntryNotTask { function: String },

    #[error("session name {name:?} must be 1-64 ASCII letters, digits, `.`, `_`, or `-`")]
    InvalidSessionName { name: String },
    #[error("session {name:?} is already declared at {first}")]
    DuplicateSession { name: String, first: FileSpan },
    #[error(
        "task {task:?} sets {knob} {mine:?} but session {session:?} declares {theirs:?}; a session \
         is one conversation under one config"
    )]
    SessionConfigConflict {
        task: String,
        knob: &'static str,
        mine: String,
        session: String,
        theirs: String,
    },
    #[error("session {name:?} is not declared{}", diag::hint(.suggestion.as_deref()))]
    UndeclaredSession {
        name: String,
        suggestion: Option<String>,
    },
    #[error("argument \"session\" must be a session() value or a string")]
    SessionWrongType,
    #[error("report destination kind must be `slack`, got {got:?}")]
    UnknownReportDestination { got: String },
    #[error(
        "report destination must be report.Slack() or an object such as {{\"kind\": \"slack\"}}"
    )]
    ReportDestinationNotObject,
    #[error("slack report destination has unknown parameter {parameter:?}")]
    UnknownSlackDestinationParameter { parameter: String },
    #[error("stage must be `iteration` or `epilogue`, got {got:?}")]
    UnknownStage { got: String },
    #[error("join must be `all`, `passed`, or `settled`, got {got:?}")]
    UnknownJoin { got: String },
    #[error(
        "join = \"settled\" names the dependencies it reports on, so it needs at least one; \
         give {task:?} a depends_on, or drop the join"
    )]
    SettledJoinWithoutDependencies { task: String },
    #[error(
        "task {task:?} depends on {dependency:?}, which is a key the engine writes into a task's \
         inputs itself and would overwrite the dependency's entry with; rename the dependency"
    )]
    ReservedDependencyName { task: String, dependency: String },
    #[error(
        "\"over\" must name a declared output field of a task this one depends on, as \
         `over = producer.field`, or give its items as a list, each(...), or repeat(N)"
    )]
    OverNotOutputField,
    #[error(
        "\"keyed\" must name declared output fields of tasks this one depends on, as \
         `keyed = [producer.field]`"
    )]
    KeyedNotOutputField,
    #[error("keyed {reference} is declared {declared}; keyed needs an object keyed by element")]
    KeyedNotObject {
        reference: String,
        declared: crucible_contract::emits::FieldType,
    },
    #[error("\"files\" must be a list of workspace-relative paths, like [\"RESULT.json\"]")]
    RouteFilesNotList,
    #[error(
        "route {task:?} reads files but is decided by source; only a model reads files, so drop \
         files or use min_confidence"
    )]
    RouteFilesWithSource { task: String },
    #[error(
        "route {task:?} reads files but is decided by a person, who sees its dependencies' files \
         as evidence already; drop files"
    )]
    RouteFilesWithHuman { task: String },
    #[error(
        "argument {argument:?} carries a value supplied from outside the pack. A prompt marks \
         such a span so an agent can tell it from an instruction; nothing else can, so do not \
         build it into {argument:?}. A command or evaluate task reads it as data from the \
         \"params\" entry of the inputs JSON in $CRUCIBLE_INPUTS_FILE."
    )]
    ExternalOutsidePrompt { argument: String },
    #[error(
        "a value supplied from outside the pack was turned into a plain string by str(), repr(), \
         % or .format(). That drops the marking a prompt needs to tell it from an instruction, \
         so the value is withheld. Join it into the prompt unchanged with + instead, as in \
         `prompt = \"Read \" + param(\"url\")`."
    )]
    ExternalConverted,
    #[error(
        "a value supplied from outside the pack has no method {method:?}: its result would be a \
         plain string that lost the marking a prompt needs to tell it from an instruction. Join \
         the value into the prompt unchanged with +."
    )]
    ExternalMethod { method: String },
    #[error(
        "a value supplied from outside the pack carries the external-input marker {marker:?}. A \
         value that opens or closes a marked region of its own is an attempt to have its text \
         read as an instruction, so the prompt is refused rather than rewritten."
    )]
    ExternalCarriesMarker { marker: &'static str },
    #[error("task {task:?} argument \"args\" must be a dictionary")]
    SkillArgsNotDict { task: String },
    #[error("task {task:?} argument {key:?} is not something a prompt can render")]
    SkillArgNotRenderable { task: String, key: String },
    #[error("a dictionary key must be a string")]
    DictKeyNotString,
    #[error(
        "\"emits_files\" must be a list of workspace-relative path strings, or a dict from path \
         to schema_file(...) or None"
    )]
    EmitsFilesNotList,
    #[error(
        "emits_files entry {path:?} is not workspace-relative; a declared output cannot be an \
         absolute path or reach outside the workspace with `..`"
    )]
    EmitsFileNotRelative { path: String },
    #[error("\"max_fanout\" must be an integer")]
    FanoutNotInteger,
    #[error("max_fanout = {got} is outside 1..={MAX_FANOUT_CEILING}")]
    FanoutOutOfRange { got: i32 },
    #[error(
        "task {task:?} maps over a list and resumes session {session:?}. Instances of a \
         shared-workspace node run one at a time, and resuming one named session from each of \
         them interleaves a single transcript."
    )]
    OverWithSession { task: String, session: String },
    #[error(transparent)]
    TaskName(#[from] crate::plan::ir::TaskNameError),
    #[error("task {task:?} declares max_fanout without \"over\"; there is nothing to bound")]
    FanoutWithoutOver { task: String },
    #[error("\"max_rounds\" must be an integer")]
    RoundsNotInteger,
    #[error("\"timeout\" must be a duration string (try \"90s\", \"10m\", \"2h\")")]
    TimeoutNotString,
    #[error(transparent)]
    InvalidTimeout(#[from] crate::duration::BadTimeout),
    #[error(transparent)]
    InvalidExecution(#[from] crate::plan::ir::execution::ImageError),
    #[error("{argument}: {source}")]
    StructuredExecution {
        argument: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("execution and image cannot be combined; put image inside execution")]
    ExecutionWithImage,
    #[error("\"history\" must be an integer")]
    HistoryNotInteger,
    #[error(
        "history = {got} is outside 1..={}",
        crucible_contract::history::MAX_HISTORY_DEPTH
    )]
    HistoryOutOfRange { got: i32 },
    #[error("max_rounds = {got} is outside 2..={MAX_ROUNDS_CEILING}")]
    RoundsOutOfRange { got: i32 },
    #[error(
        "\"repair\" applies to agent and skill tasks; a {kind} task is deterministic, so running \
         it again would produce the same output"
    )]
    RepairOnDeterministicTask { kind: &'static str },
    #[error("\"repair\" must be an integer")]
    RepairNotInteger,
    #[error("repair = {got} is outside 0..={MAX_REPAIR_CEILING}")]
    RepairOutOfRange { got: i32 },
    #[error(
        "revise = {targets:?} without max_rounds; a revise loop states how many rounds it may \
         take before it runs, not after"
    )]
    ReviseWithoutRounds { targets: String },
    #[error("revise = [] names no task; name the tasks a failing verdict sends back")]
    ReviseNamesNoTask,
    #[error("max_rounds without \"revise\"; there is no loop to bound")]
    RoundsWithoutRevise,
    #[error("block argument {argument:?} must be a list of tasks")]
    BlockListNotTasks { argument: &'static str },
    #[error(
        "loop \"again\" must be a field a body task emits, as `again = task.field` or \
         `again = task.field.any_of(...)`"
    )]
    LoopAgainNotField,
    #[error("loop rounds = {got} must be a positive integer")]
    LoopRoundsOutOfRange { got: i32 },
    #[error("loop duration = {raw:?} is not a positive duration (try \"90s\", \"30m\", \"8h\")")]
    LoopDurationInvalid { raw: String },
    #[error("repeat({got}) must repeat at least once")]
    RepeatOutOfRange { got: i32 },
    #[error("an \"over\" list holds item strings")]
    OverListEntryNotString,
    #[error(
        "{reference}.otherwise() has no meaning here: this when compiles to a field predicate, \
         which has no other answers; list the values it holds on with any_of(...)"
    )]
    OtherwiseOnFieldPredicate { reference: String },
    #[error(
        "{reference} cannot hold on \"uncertain\" here: this when compiles to a field predicate, \
         which reads the field's own value"
    )]
    UncertainOnFieldPredicate { reference: String },
    #[error("emits entries must be strings")]
    EmitsEntryNotString,
    #[error("argument \"emits\" must be a list of field names, or a dict from field name to type")]
    EmitsNotList,
    #[error(
        "emits may not declare a field named \"files\"; `<task>.files` is reserved for accessing \
         emitted files"
    )]
    ReservedEmitField,
    #[error(
        "emits field {field:?} has unknown type {got:?}{}; use \"string\", \"integer\", \
         \"number\", \"boolean\", \"list\", \"object\", \"link\", \"links\", a list of \
         labels, or schema_file(...)",
        diag::hint(.suggestion.as_deref())
    )]
    UnknownFieldType {
        field: String,
        got: String,
        suggestion: Option<String>,
    },
    #[error(
        "emits field {field:?} must map to a type name, a list of label strings, or \
         schema_file(...)"
    )]
    FieldTypeWrongShape { field: String },
    #[error("emits field {field:?}: {error}")]
    InvalidFieldLabel {
        field: String,
        error: crucible_contract::decision::IdentError,
    },
    #[error("emits field {field:?}: {error}")]
    InvalidFieldType {
        field: String,
        error: crucible_contract::emits::FieldTypeError,
    },
    #[error(
        "argument \"over\" maps over {reference}, which is declared {declared}; `over` needs a list"
    )]
    OverNotAList {
        reference: String,
        declared: crucible_contract::emits::FieldType,
    },
    #[error(
        "argument \"over\" maps over {reference}, which is declared {declared}, but {why}; a mapped \
         instance is named by its item, so `over` needs a list of strings"
    )]
    OverItemsNotStrings {
        reference: String,
        declared: crucible_contract::emits::FieldType,
        why: String,
    },

    #[error("argument {argument:?}: {error}")]
    InvalidIdentifier {
        argument: String,
        error: crucible_contract::decision::IdentError,
    },
    #[error("{error}")]
    InvalidQuestion {
        error: crucible_contract::decision::QuestionError,
    },
    #[error(
        "route {task:?} needs a decider: `decider = model(...)` (a decision model answers), \
         `output(task)` (a dependency's output answers), or `human(...)` (a person answers)"
    )]
    RouteDecider { task: String },
    #[error("route {task:?}: review is shown to the person who answers, so it needs human = True")]
    ReviewWithoutHuman { task: String },
    #[error(
        "route {task:?}: timeout bounds how long a person has to answer, so it needs human = True"
    )]
    TimeoutWithoutHuman { task: String },
    #[error(
        "argument \"when\" must be one question of a route task, like `gate.area`, or a typed \
         field of a task, like `check.ok`"
    )]
    WhenNotAnAnswer,
    #[error(
        "\"when\" reads {reference}, which is {declared}; declare it \"boolean\" or as a list \
         of at least two labels in emits"
    )]
    WhenFieldNotAnswerable { reference: String, declared: String },
    #[error(
        "\"when\" reads {reference}, a field of a mapped task; branch on a route mapped over the \
         same list instead"
    )]
    WhenFieldOfMappedTask { reference: String },
    #[error(
        "task {task:?} lists others() in the epilogue; an epilogue task already reads every \
         main-graph task under `outcome`"
    )]
    OthersInEpilogue { task: String },
    #[error(
        "\"source\" must name a declared list field of a task the route depends on, as \
         `source = producer.field`"
    )]
    PickNotOutputField,
    #[error("argument \"answers\" has no meaning without \"when\"")]
    AnswersWithoutWhen,
    #[error("argument \"answers\" lists no labels")]
    EmptyAnswers,
    #[error("argument \"otherwise\" has no meaning without \"when\"")]
    OtherwiseWithoutWhen,
    #[error("a task takes \"answers\" or \"otherwise\", not both")]
    OtherwiseWithAnswers,
    #[error(
        "unknown {argument} {got:?}; use one of {known}{}",
        suggestion.as_ref().map(|s| format!(". Did you mean {s:?}?")).unwrap_or_default()
    )]
    UnknownChoice {
        argument: &'static str,
        got: String,
        known: String,
        suggestion: Option<String>,
    },
    #[error(
        "argument {old:?} is deprecated and cannot be combined with `{new}`, which replaces it"
    )]
    ReplacedArgument {
        old: &'static str,
        new: &'static str,
    },
    #[error(
        "unreachable otherwise on {task:?}: every answer of {asked} is listed, dropped, or one its \
         source can never give"
    )]
    UnreachableOtherwise { task: String, asked: String },
    #[error(
        "{asked} cannot answer {label:?}{} (it answers: {declared})",
        diag::hint(.suggestion.as_deref())
    )]
    UnknownAnswer {
        asked: String,
        label: String,
        suggestion: Option<String>,
        declared: String,
    },
    #[error(
        "{asked} reads its options at run time, so answers may list only \"uncertain\"; use \
         otherwise = True for the options, and read which one was chosen from the route's output"
    )]
    AnswerNamesDynamicOption { asked: String, label: String },
    #[error("missing required argument {argument:?}")]
    MissingArgument { argument: String },
    /// One arm for every scalar-kwarg type check; `expected` completes the sentence.
    #[error("argument {argument:?} must be {expected}")]
    WrongArgumentType {
        argument: String,
        expected: &'static str,
    },
    #[error("argument {argument:?} must be `lower`, `higher`, or None, got {got:?}")]
    UnknownDirection { argument: String, got: String },
    #[error(
        "task {task} reads parameter {param:?} at run time, but the workflow's params table does \
         not declare it"
    )]
    UnknownParamRead { task: String, param: String },
    #[error(
        "task {task} declares parameter reads, but only command and evaluate tasks read declared \
         parameters"
    )]
    ParamReadsOnNonReader { task: String },
    #[error("{argument} must be a list of tasks or task-name strings")]
    TaskNamesNotList { argument: String },
    #[error("{argument} entries must be tasks or task-name strings")]
    TaskNameEntryWrongType { argument: String },
    #[error(
        "optional(...) marks a dependency of agent, skill, command, evaluate or route; here \
         {argument} takes plain tasks"
    )]
    OptionalOutsideDependsOn { argument: String },

    #[error("workflow source must end with workflow(...) or default_autoresearch([...])")]
    NoWorkflowResult,
    #[error(
        "task(s) constructed but not included in the workflow: {}; add them to \
         workflow(tasks = ...) or delete them",
        Site::list(.sites)
    )]
    DroppedTasks { sites: Vec<Site> },
    #[error(
        "session string reference(s) {} appear before any session() declaration; declare sessions \
         before binding them",
        Site::list(.sites)
    )]
    LateSessionDeclaration { sites: Vec<Site> },
    #[error(
        "session(s) declared but never bound to a task: {}; bind with session = <declaration> or \
         delete them",
        Site::list(.sites)
    )]
    UnboundSessions { sites: Vec<Site> },
}

/// A named site an error points at.
#[derive(Debug, Clone)]
pub struct Site {
    pub name: String,
    pub at: FileSpan,
}

impl Site {
    fn list(sites: &[Site]) -> String {
        sites
            .iter()
            .map(Site::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl std::fmt::Display for Site {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} ({})", self.name, self.at)
    }
}
