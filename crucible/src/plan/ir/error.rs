//! Everything plan validation can reject.

use std::collections::BTreeMap;

use crucible_contract::decision::{CompiledQuestion, Question, QuestionError, QuestionId};
use crucible_contract::emits::{FieldType, FieldTypeError};

use crate::plan::ir::over::GivenItemError;
use crate::plan::ir::types::{
    FILES_INPUT, MAX_FANOUT_CEILING, MAX_REPAIR_CEILING, MAX_ROUNDS_CEILING, Stage, TaskName,
    TaskNameError,
};

pub(crate) type Located = Box<(Vec<TaskName>, PlanError)>;

/// Everything [`Plan::validate`] can reject. Structural only: capability admission and
/// autoresearch shape live in [`crate::plan::workflow::WorkflowCfg`].
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlanError {
    #[error("task {task:?}: {error}")]
    Input {
        task: String,
        error: crate::plan::ir::inputs::InputError,
    },
    #[error("task {task:?} has an invalid condition: {error}")]
    InvalidPredicate {
        task: String,
        error: crate::plan::ir::predicate::PredicateError,
    },

    #[error(
        "task {task:?} declares execution for kind {kind:?}; execution requires a command or evaluate task"
    )]
    ExecutionKind { task: String, kind: &'static str },
    #[error("{}", .errors.iter().map(|(_, error)| error.to_string()).collect::<Vec<_>>().join("\n"))]
    Many { errors: Vec<(TaskName, PlanError)> },
    #[error("unsupported plan version {version}; this build supports versions 1 and 2")]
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
        "task {task:?} declares {field:?} in emits, but {field:?} is reserved {}; drop it from \
         emits",
        reserved_use(field)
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
    #[error(
        "block {task:?} declares {field}, which a block does not take; what a block runs, needs, \
         and emits is what its tasks do"
    )]
    BlockField { task: String, field: &'static str },
    #[error("block {task:?} lists no tasks; a block runs the tasks under task")]
    BlockWithoutBody { task: String },
    #[error("block {task:?} cannot export {field:?}: {reason}")]
    BlockExport {
        task: String,
        field: String,
        reason: String,
    },
    #[error("task {task:?} is a block, and only a playbook runs blocks")]
    BlockOutsidePlaybook { task: String },
    #[error(
        "block {task:?} declares both loop and over; put a loop inside a mapped block, or a \
         mapped block inside a loop"
    )]
    BlockLoopAndOver { task: String },
    #[error("block {task:?} names result {result:?}, which is not in its task list")]
    ResultNotInBody { task: String, result: String },
    #[error("block {task:?} loops on {again:?}, which is not in its task list")]
    AgainNotInBody { task: String, again: String },
    #[error("block {task:?} loops on {again:?}, which maps over a list and has no one output")]
    AgainMapped { task: String, again: String },
    #[error(
        "task {task:?} has the name of {outer:?}, which is in a scope that encloses it; a task's \
         inputs are keyed by name, so rename one"
    )]
    ShadowedName { task: String, outer: String },
    #[error(
        "task {task:?} depends on {dependency:?}, which is in the lists of block {block:?}; \
         depend on the block, or move the task into its list"
    )]
    DependencyIntoBlock {
        task: String,
        dependency: String,
        block: String,
    },
    #[error(
        "task {task:?} depends on {dependency:?}, which is neither in its list nor a dependency \
         of block {block:?}; add {dependency:?} to the block's depends_on"
    )]
    DependencyOutOfScope {
        task: String,
        dependency: String,
        block: String,
    },
    #[error(
        "task {task:?} in a handler of block {block:?} depends on {dependency:?} in its body; a \
         handler reads the body through its outcome input"
    )]
    HandlerOnBody {
        task: String,
        dependency: String,
        block: String,
    },
    #[error(
        "task {task:?} runs in a loop and reads {other:?}, a name the loop gives its own input; \
         rename {other:?}"
    )]
    LoopInputCollision { task: String, other: String },
    #[error(
        "task {task:?} has `%` in its name; in a plan with blocks a path's directory escapes \
         with `%`, so two paths could share one"
    )]
    PercentInBlockPlan { task: String },
    #[error("task {task:?} in a block declares stage; a block's tasks run with the main graph")]
    StageInBlock { task: String },
    #[error("task {task:?} in a block declares history; only a root-scope task reads it")]
    HistoryInBlock { task: String },
    #[error(
        "human-decided route {task:?} is inside {block:?}, which runs it more than once; a \
         person answers one request per route"
    )]
    HumanRouteRepeated { task: String, block: String },
    #[error(
        "task {task:?} has isolation \"block\", which only a block takes: it gives each of the \
         block's executions one worktree for all its tasks"
    )]
    BlockIsolationOnTask { task: String },
    #[error(
        "task {task:?} is isolated inside block {block:?}, whose executions each already run in \
         a worktree of their own; leave it unisolated"
    )]
    IsolatedInBlockWorktree { task: String, block: String },
    #[error(
        "task {task:?} maps over a list inside block {block:?}, whose execution runs its tasks \
         in one worktree; its instances would run in that worktree at once. Map the block instead"
    )]
    MappedInBlockWorktree { task: String, block: String },
    #[error(
        "task {task:?} resumes a session inside mapped block {block:?}; items run apart and \
         would interleave one transcript"
    )]
    SessionInMap { task: String, block: String },
    #[error(
        "tasks {first:?} and {second:?} share session {session:?} but are in different lists; \
         a session is ordered within one list"
    )]
    SessionAcrossLists {
        session: String,
        first: String,
        second: String,
    },
    #[error("task {task:?} reads {producer}.{field}, which {producer:?} does not declare in emits")]
    FieldNotDeclared {
        task: String,
        producer: String,
        field: String,
    },
    #[error("task {task:?}: {predicate} reads a field declared {declared}, but {why}")]
    PredicateType {
        task: String,
        predicate: String,
        declared: Box<FieldType>,
        why: String,
    },
    #[error("task {task:?}: {predicate} lists {value} twice")]
    PredicateRepeatedValue {
        task: String,
        predicate: String,
        value: String,
    },
    #[error(
        "task {task:?}: when reads {producer:?}, which maps over {over}, so only a task aligned \
         with it reads its output per item"
    )]
    PredicateOnUnaligned {
        task: String,
        producer: String,
        over: String,
    },
    #[error("task {task:?} maps over a given list it cannot run: {error}")]
    OverItemsInvalid { task: String, error: GivenItemError },
    #[error("task {task:?} maps over {over}, {items} items, more than its max_fanout {max}")]
    OverExceedsMaxFanout {
        task: String,
        over: String,
        items: usize,
        max: u32,
    },
    #[error("task {task:?} reads {field:?} from block {block:?}, which declares no result")]
    BlockFieldNoResult {
        task: String,
        block: String,
        field: String,
    },
    #[error(
        "task {task:?} revises {target:?}, which is not in its list; a revise loop's body lies \
         in one list"
    )]
    ReviseAcrossLists { task: String, target: String },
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

fn reserved_use(_field: &str) -> &'static str {
    "for early completion and appears only on the attempt that ends the run"
}

impl PlanError {
    pub(crate) fn all_located(mut errors: Vec<(TaskName, PlanError)>) -> Result<(), Located> {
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
