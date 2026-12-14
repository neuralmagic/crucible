//! The opaque starlark values the DSL constructors hand back. Each wraps owned, immutable
//! compiler data, and nothing here reaches into the compiler except to refuse a call: a workflow
//! can only pass these along to another constructor.
//!

use std::collections::BTreeMap;
use std::fmt::{self, Display};

use allocative::Allocative;
use starlark::eval::{Arguments, Evaluator};
use starlark::starlark_simple_value;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, starlark_value,
};

use crate::plan::diag;
use crucible_contract::decision::{CompiledQuestion, QuestionId};
use crucible_contract::emits::{FieldType, JsonSchema};

use crate::crucible::Direction;
use crate::duration::TaskTimeout;
use crate::knobs::{Harness, ReasoningEffort};
use crate::plan::ir::block::Loop;
use crate::plan::ir::predicate::PredValue;
use crate::plan::ir::{
    Decider, Declared, Emits, OutputField, OutputRef, Revise, Task, TaskKind, TaskName,
};
use crate::plan::starlark::error::CompileError;
use crate::plan::workflow::{WorkflowCfg, WorkflowType};

/// A `session(...)` declaration: a durable conversation name plus optional agent
/// defaults that materialize onto the agent tasks bound to it.
#[derive(Clone, Debug)]
pub(crate) struct SessionDecl {
    pub(crate) name: String,
    pub(crate) harness: Option<Harness>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<ReasoningEffort>,
}

impl SessionDecl {
    pub(crate) fn has_defaults(&self) -> bool {
        self.harness.is_some() || self.model.is_some() || self.effort.is_some()
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct TaskValue(
    #[allocative(skip)] pub(crate) Task,
    #[allocative(skip)] pub(crate) MethodContext,
);

starlark_simple_value!(TaskValue);

impl Display for TaskValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "task({})", self.0.name)
    }
}

#[starlark_value(type = "task")]
impl<'v> StarlarkValue<'v> for TaskValue {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        if attribute == "optional" && self.1.lane != WorkflowType::Autoresearch {
            let declared = match &self.0.task {
                TaskKind::Route { questions, .. } => {
                    questions.keys().any(|id| id.as_str() == attribute)
                }
                _ => self.0.effective_emits().is_some_and(|emits| {
                    matches!(
                        emits.field(attribute),
                        Declared::Typed(_) | Declared::Untyped
                    )
                }),
            };
            if !declared {
                return Some(heap.alloc(ValueMethod {
                    subject: MethodSubject::Optional(self.0.name.clone()),
                    context: self.1,
                }));
            }
        }
        if let TaskKind::Route { questions, .. } = &self.0.task {
            let asked = QuestionId::new(attribute)
                .ok()
                .and_then(|id| questions.get_key_value(&id));
            return Some(match asked {
                Some((question, asked)) if asked.pick_source().is_some() => {
                    heap.alloc(OutputRefValue {
                        methods: self.1,
                        reference: OutputRef {
                            task: self.0.name.clone(),
                            field: OutputField(question.to_string()),
                        },
                        declared: Emits::Typed(BTreeMap::from([(
                            OutputField(question.to_string()),
                            FieldType::List,
                        )])),
                    })
                }
                Some((question, asked)) => heap.alloc(AnswerRefValue(
                    AnswerRef {
                        task: self.0.name.clone(),
                        question: question.clone(),
                        asked: asked.clone(),
                    },
                    self.1,
                )),
                None => heap.alloc(OutputRefValue {
                    methods: self.1,
                    reference: OutputRef {
                        task: self.0.name.clone(),
                        field: OutputField(attribute.to_owned()),
                    },
                    declared: Emits::Fields(
                        questions
                            .keys()
                            .map(|id| OutputField(id.to_string()))
                            .collect(),
                    ),
                }),
            });
        }
        if attribute == FILES_ATTRIBUTE {
            return Some(
                heap.alloc(FilesValue {
                    task: self.0.name.clone(),
                    declared: self
                        .0
                        .effective_files()
                        .iter()
                        .map(|f| f.path.clone())
                        .collect(),
                }),
            );
        }
        Some(heap.alloc(OutputRefValue {
            methods: self.1,
            reference: OutputRef {
                task: self.0.name.clone(),
                field: OutputField(attribute.to_owned()),
            },
            declared: self.0.effective_emits().unwrap_or_default(),
        }))
    }
}

const FILES_ATTRIBUTE: &str = "files";

/// `producer.field` once checked against what the producer declares, with the type it declares
/// for the field when it gave one.
#[derive(Clone, Debug)]
pub(crate) struct DeclaredOutput {
    pub(crate) reference: OutputRef,
    pub(crate) ty: Option<FieldType>,
}

/// One task's output field, as `over = producer.field` yields it. `declared` travels with it so
/// the constructor can tell an undeclared field from a declared one without a second lookup.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct OutputRefValue {
    #[allocative(skip)]
    pub(crate) reference: OutputRef,
    #[allocative(skip)]
    pub(crate) declared: Emits,
    #[allocative(skip)]
    pub(crate) methods: MethodContext,
}

impl OutputRefValue {
    pub(crate) fn resolve(&self) -> Result<DeclaredOutput, CompileError> {
        resolve_output(&self.reference, &self.declared)
    }
}

/// `reference` checked against what its producer declares.
pub(crate) fn resolve_output(
    reference: &OutputRef,
    declared: &Emits,
) -> Result<DeclaredOutput, CompileError> {
    {
        let ty = match declared.field(&reference.field.0) {
            Declared::Untyped => None,
            Declared::Typed(ty) => Some(ty.clone()),
            Declared::Unchecked | Declared::Omitted => {
                let names = declared.names();
                return Err(CompileError::UndeclaredOutputField {
                    task: reference.task.0.clone(),
                    field: reference.field.0.clone(),
                    suggestion: diag::suggest(&reference.field.0, names.iter().map(String::as_str))
                        .map(str::to_owned),
                    declared: names.join(", "),
                });
            }
        };
        Ok(DeclaredOutput {
            reference: reference.clone(),
            ty,
        })
    }
}

starlark_simple_value!(OutputRefValue);

impl Display for OutputRefValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reference)
    }
}

#[starlark_value(type = "output")]
impl<'v> StarlarkValue<'v> for OutputRefValue {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        if attribute == "each" {
            return Some(heap.alloc(ValueMethod {
                subject: MethodSubject::Each {
                    reference: self.reference.clone(),
                    declared: self.declared.clone(),
                },
                context: self.methods,
            }));
        }
        let method = AnswerMethodKind::named(attribute)?;
        Some(heap.alloc(AnswerMethod {
            subject: Subject::Field {
                reference: self.reference.clone(),
                declared: self.declared.clone(),
            },
            method,
        }))
    }

    fn dir_attr(&self) -> Vec<String> {
        ["each", "any_of", "otherwise"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        (self.methods.invoke)(
            &MethodSubject::OutputCall {
                reference: self.reference.clone(),
                declared: self.declared.clone(),
            },
            self.methods,
            args,
            eval,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MethodContext {
    pub(crate) lane: WorkflowType,
    pub(crate) invoke: for<'v> fn(
        &MethodSubject,
        MethodContext,
        &Arguments<'v, '_>,
        &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>>,
}

#[derive(Debug)]
pub(crate) enum MethodSubject {
    Each {
        reference: OutputRef,
        declared: Emits,
    },
    Optional(TaskName),
    OutputCall {
        reference: OutputRef,
        declared: Emits,
    },
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
struct ValueMethod {
    #[allocative(skip)]
    subject: MethodSubject,
    #[allocative(skip)]
    context: MethodContext,
}

starlark_simple_value!(ValueMethod);

impl Display for ValueMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.subject {
            MethodSubject::Each { reference, .. } => write!(f, "{reference}.each"),
            MethodSubject::Optional(task) => write!(f, "{task}.optional"),
            MethodSubject::OutputCall { reference, .. } => write!(f, "{reference}"),
        }
    }
}

#[starlark_value(type = "workflow_method")]
impl<'v> StarlarkValue<'v> for ValueMethod {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        (self.context.invoke)(&self.subject, self.context, args, eval)
    }
}

/// A `noul(...)`, `choice(...)`, or `score(...)` declaration, consumed by `route(questions = ...)`.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct QuestionValue(#[allocative(skip)] pub(crate) CompiledQuestion);

starlark_simple_value!(QuestionValue);

impl Display for QuestionValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "question({})", self.0.instructions())
    }
}

#[starlark_value(type = "question")]
impl<'v> StarlarkValue<'v> for QuestionValue {}

/// One question of one route, as `when = gate.area` yields it.
#[derive(Clone, Debug)]
pub(crate) struct AnswerRef {
    pub(crate) task: TaskName,
    pub(crate) question: QuestionId,
    pub(crate) asked: CompiledQuestion,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct AnswerRefValue(
    #[allocative(skip)] pub(crate) AnswerRef,
    #[allocative(skip)] pub(crate) MethodContext,
);

starlark_simple_value!(AnswerRefValue);

impl Display for AnswerRefValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.0.task, self.0.question)
    }
}

#[starlark_value(type = "answer")]
impl<'v> StarlarkValue<'v> for AnswerRefValue {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        let method = AnswerMethodKind::named(attribute)?;
        Some(heap.alloc(AnswerMethod {
            subject: Subject::Question(self.0.clone()),
            method,
        }))
    }
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        (self.1.invoke)(
            &MethodSubject::OutputCall {
                reference: OutputRef {
                    task: self.0.task.clone(),
                    field: OutputField(self.0.question.to_string()),
                },
                declared: Emits::Fields(vec![OutputField(self.0.question.to_string())]),
            },
            self.1,
            args,
            eval,
        )
    }
}

/// Which answers of a question a `when` runs on.
#[derive(Clone, Debug)]
pub(crate) enum Selection {
    Answers(Vec<PredValue>),
    Otherwise,
    /// `.any_of(...)` was handed something other than strings.
    NotLabels,
}

/// What a `when` branches on: a route's question, or a typed field a task emits.
#[derive(Clone, Debug)]
pub(crate) enum Subject {
    Question(AnswerRef),
    Field {
        reference: OutputRef,
        declared: Emits,
    },
}

impl Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Subject::Question(asked) => write!(f, "{}.{}", asked.task, asked.question),
            Subject::Field { reference, .. } => write!(f, "{reference}"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ConditionKind {
    All,
    Any,
}

#[derive(Clone, Debug)]
pub(crate) enum ConditionOperand {
    When(WhenSpec),
    Answer(AnswerRef),
    Output(DeclaredOutput),
    Compound(CompoundSpec),
}

#[derive(Clone, Debug)]
pub(crate) struct CompoundSpec {
    pub(crate) kind: ConditionKind,
    pub(crate) operands: Vec<ConditionOperand>,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct CompoundValue(#[allocative(skip)] pub(crate) CompoundSpec);

starlark_simple_value!(CompoundValue);

impl Display for CompoundValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0.kind {
            ConditionKind::All => "condition.All(...)",
            ConditionKind::Any => "condition.Any(...)",
        })
    }
}

#[starlark_value(type = "compound_condition")]
impl<'v> StarlarkValue<'v> for CompoundValue {}

/// `subject.any_of(...)` or `subject.otherwise()`.
#[derive(Clone, Debug)]
pub(crate) struct WhenSpec {
    pub(crate) subject: Subject,
    pub(crate) selection: Selection,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct WhenValue(#[allocative(skip)] pub(crate) WhenSpec);

starlark_simple_value!(WhenValue);

impl Display for WhenValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let subject = &self.0.subject;
        match &self.0.selection {
            Selection::Answers(values) => {
                let values: Vec<String> = values.iter().map(ToString::to_string).collect();
                write!(f, "{subject}.any_of({})", values.join(", "))
            }
            Selection::Otherwise => write!(f, "{subject}.otherwise()"),
            Selection::NotLabels => write!(f, "{subject}.any_of(...)"),
        }
    }
}

#[starlark_value(type = "when")]
impl<'v> StarlarkValue<'v> for WhenValue {}

#[derive(Clone, Copy, Debug)]
enum AnswerMethodKind {
    AnyOf,
    Otherwise,
}

impl AnswerMethodKind {
    fn named(attribute: &str) -> Option<Self> {
        match attribute {
            "any_of" => Some(AnswerMethodKind::AnyOf),
            "otherwise" => Some(AnswerMethodKind::Otherwise),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            AnswerMethodKind::AnyOf => "any_of",
            AnswerMethodKind::Otherwise => "otherwise",
        }
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct AnswerMethod {
    #[allocative(skip)]
    subject: Subject,
    #[allocative(skip)]
    method: AnswerMethodKind,
}

starlark_simple_value!(AnswerMethod);

impl Display for AnswerMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.subject, self.method.name())
    }
}

#[starlark_value(type = "answer_method")]
impl<'v> StarlarkValue<'v> for AnswerMethod {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let heap = eval.heap();
        args.no_named_args()?;
        let selection = match self.method {
            AnswerMethodKind::Otherwise => {
                args.no_positional_args(heap)?;
                Selection::Otherwise
            }
            AnswerMethodKind::AnyOf => args
                .positions(heap)?
                .map(|value| match (value.unpack_str(), value.unpack_bool()) {
                    (Some(text), _) => Some(PredValue::Text(text.to_owned())),
                    (None, Some(flag)) => Some(PredValue::Bool(flag)),
                    (None, None) => None,
                })
                .collect::<Option<Vec<_>>>()
                .map_or(Selection::NotLabels, Selection::Answers),
        };
        Ok(heap.alloc(WhenValue(WhenSpec {
            subject: self.subject.clone(),
            selection,
        })))
    }
}

/// `each(producer.field)` or `each([...])`, with an optional `max`.
#[derive(Clone, Debug)]
pub(crate) struct Each {
    pub(crate) list: EachList,
    pub(crate) max: Option<u32>,
}

/// What `each()` maps over: a declared list field or items the source gives, or `repeat(N)`.
#[derive(Clone, Debug)]
pub(crate) enum EachList {
    Field(DeclaredOutput),
    Items(Vec<String>),
    Repeat(std::num::NonZeroU32),
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct EachValue(#[allocative(skip)] pub(crate) Each);

starlark_simple_value!(EachValue);

impl Display for EachValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.list {
            EachList::Field(output) => write!(f, "each({}", output.reference)?,
            EachList::Items(items) => write!(f, "each([{}]", items.join(", "))?,
            EachList::Repeat(times) => return write!(f, "repeat({times})"),
        }
        match self.0.max {
            Some(max) => write!(f, ", max = {max})"),
            None => f.write_str(")"),
        }
    }
}

#[starlark_value(type = "each")]
impl<'v> StarlarkValue<'v> for EachValue {}

/// `send_back(tasks, rounds = N)`.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct SendBackValue(#[allocative(skip)] pub(crate) Revise);

starlark_simple_value!(SendBackValue);

impl Display for SendBackValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "send_back(rounds = {})", self.0.max_rounds)
    }
}

#[starlark_value(type = "send_back")]
impl<'v> StarlarkValue<'v> for SendBackValue {}

/// `at_least(n)` or `at_most(n)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bound {
    pub(crate) threshold: f64,
    pub(crate) direction: Direction,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct BoundValue(#[allocative(skip)] pub(crate) Bound);

starlark_simple_value!(BoundValue);

impl Display for BoundValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let function = match self.0.direction {
            Direction::Higher => "at_least",
            Direction::Lower => "at_most",
        };
        write!(f, "{function}({})", self.0.threshold)
    }
}

#[starlark_value(type = "bound")]
impl<'v> StarlarkValue<'v> for BoundValue {}

/// `model(...)`, `human(...)`, or `output(task)`, with the timeout a human decider carries.
#[derive(Clone, Debug)]
pub(crate) struct DeciderSpec {
    pub(crate) decider: Decider,
    pub(crate) timeout: Option<TaskTimeout>,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct DeciderValue(#[allocative(skip)] pub(crate) DeciderSpec);

starlark_simple_value!(DeciderValue);

impl Display for DeciderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0.decider {
            Decider::Model { .. } => "model(...)",
            Decider::Human { .. } => "human(...)",
            Decider::Output { .. } => "output(...)",
        })
    }
}

#[starlark_value(type = "decider")]
impl<'v> StarlarkValue<'v> for DeciderValue {}

/// Text that carries where each of its spans came from.
///
/// A value a launcher supplied did not originate inside the pack, so a prompt containing it has
/// to say which span is which: an agent reading `Read the paper at <url>` cannot otherwise tell
/// the pack's instruction from whatever the URL's author put there. Concatenation keeps the
/// spans apart, which is what lets the rendered prompt mark exactly the outside text and nothing
/// else.
///
/// A defaulted value is not external. It was written in the pack by the same author as the
/// prompt around it.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct ExternalText(pub(crate) Vec<Segment>);

/// One run of text, and whether it came from outside the pack.
#[derive(Debug, Clone, PartialEq, Eq, Allocative)]
pub(crate) struct Segment {
    pub(crate) text: String,
    pub(crate) external: bool,
}

impl ExternalText {
    pub(crate) fn external(text: impl Into<String>) -> Self {
        ExternalText(vec![Segment {
            text: text.into(),
            external: true,
        }])
    }

    pub(crate) fn joined(before: &[Segment], after: &[Segment]) -> Self {
        let mut segments: Vec<Segment> = Vec::with_capacity(before.len() + after.len());
        for segment in before.iter().chain(after) {
            match segments.last_mut() {
                Some(last) if last.external == segment.external => {
                    last.text.push_str(&segment.text)
                }
                _ => segments.push(segment.clone()),
            }
        }
        ExternalText(segments)
    }

    pub(crate) fn plain(text: &str) -> Vec<Segment> {
        vec![Segment {
            text: text.to_owned(),
            external: false,
        }]
    }
}

/// The character that stands in for external text turned into a plain string.
///
/// `str()`, `repr()`, `%` and `.format()` all reach [`Display`], and starlark gives none of them
/// a way to fail. So the conversion yields this placeholder instead of the value, and a
/// constructor handed a string carrying it refuses the string. A noncharacter survives case
/// changes and is never in text a pack author wrote.
pub(crate) const CONVERTED: char = '\u{FDD0}';

starlark_simple_value!(ExternalText);

impl Display for ExternalText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{CONVERTED}external text{CONVERTED}")
    }
}

#[starlark_value(type = "external")]
impl<'v> StarlarkValue<'v> for ExternalText {
    /// Every attribute is a method that refuses when called. A string method on external text
    /// would hand back a plain string and quietly lose the fact that it came from outside, and
    /// starlark's own missing-attribute error would not say what to write instead.
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc(ExternalMethod(attribute.to_owned())))
    }

    /// `external + "text"`.
    fn add(&self, rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let after = match rhs.unpack_str() {
            Some(text) => ExternalText::plain(text),
            None => ExternalText::from_value(rhs)?.0.clone(),
        };
        Some(Ok(heap.alloc(ExternalText::joined(&self.0, &after))))
    }

    /// `"text" + external`.
    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let before = ExternalText::plain(lhs.unpack_str()?);
        Some(Ok(heap.alloc(ExternalText::joined(&before, &self.0))))
    }
}

/// `external.method`, which exists only to refuse being called.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct ExternalMethod(String);

starlark_simple_value!(ExternalMethod);

impl Display for ExternalMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "external.{}", self.0)
    }
}

#[starlark_value(type = "external_method")]
impl<'v> StarlarkValue<'v> for ExternalMethod {
    fn invoke(
        &self,
        _me: Value<'v>,
        _args: &Arguments<'v, '_>,
        _eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        Err(starlark::Error::new_native(anyhow::Error::new(
            CompileError::ExternalMethod {
                method: self.0.clone(),
            },
        )))
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct SessionValue(#[allocative(skip)] pub(crate) SessionDecl);

starlark_simple_value!(SessionValue);

impl Display for SessionValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session({})", self.0.name)
    }
}

#[starlark_value(type = "session")]
impl<'v> StarlarkValue<'v> for SessionValue {}

/// `schema_file(path)`: a JSON Schema read from the pack, and the path it was read from.
#[derive(Clone, Debug)]
pub(crate) struct SchemaFile {
    pub(crate) path: String,
    pub(crate) schema: JsonSchema,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct SchemaValue(#[allocative(skip)] pub(crate) SchemaFile);

starlark_simple_value!(SchemaValue);

impl Display for SchemaValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "schema_file({:?})", self.0.path)
    }
}

#[starlark_value(type = "schema")]
impl<'v> StarlarkValue<'v> for SchemaValue {}

/// `optional(task)`: an entry of `depends_on` whose settling not taken satisfies an `all` join.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct OptionalValue(#[allocative(skip)] pub(crate) TaskName);

starlark_simple_value!(OptionalValue);

impl Display for OptionalValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "optional({})", self.0)
    }
}

#[starlark_value(type = "optional")]
impl<'v> StarlarkValue<'v> for OptionalValue {}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct WorkflowValue(#[allocative(skip)] pub(crate) WorkflowCfg);

starlark_simple_value!(WorkflowValue);

impl Display for WorkflowValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "workflow({} tasks)", self.0.tasks.len())
    }
}

#[starlark_value(type = "workflow")]
impl<'v> StarlarkValue<'v> for WorkflowValue {}

/// `others()`: an entry of `depends_on` that stands for every other main-graph task.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct OthersValue;

starlark_simple_value!(OthersValue);

impl Display for OthersValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("others()")
    }
}

#[starlark_value(type = "others")]
impl<'v> StarlarkValue<'v> for OthersValue {}

/// `task_defaults(...)`: what a task takes for an argument it does not set.
#[derive(Clone, Debug, Default)]
pub(crate) struct TaskDefaults {
    pub(crate) required: Option<bool>,
    pub(crate) isolated: Option<bool>,
    pub(crate) timeout: Option<TaskTimeout>,
    pub(crate) repair: Option<u32>,
    pub(crate) sandbox: Option<String>,
    pub(crate) join: Option<crate::plan::ir::Join>,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct TaskDefaultsValue(#[allocative(skip)] pub(crate) TaskDefaults);

starlark_simple_value!(TaskDefaultsValue);

impl Display for TaskDefaultsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("task_defaults(...)")
    }
}

#[starlark_value(type = "task_defaults")]
impl<'v> StarlarkValue<'v> for TaskDefaultsValue {}

/// `producer.files`: the files a task declares in `emits_files`, indexed by path.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct FilesValue {
    #[allocative(skip)]
    pub(crate) task: TaskName,
    pub(crate) declared: Vec<String>,
}

starlark_simple_value!(FilesValue);

impl Display for FilesValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.files", self.task)
    }
}

#[starlark_value(type = "files")]
impl<'v> StarlarkValue<'v> for FilesValue {
    fn at(
        &self,
        index: starlark::values::Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<starlark::values::Value<'v>> {
        let path = index.unpack_str().unwrap_or_default().to_owned();
        Ok(heap.alloc(CallFileValue(CallFile {
            producer: self.task.clone(),
            declared: self.declared.contains(&path),
            path,
        })))
    }
}

/// `producer.files["path"]`.
#[derive(Clone, Debug)]
pub(crate) struct CallFile {
    pub(crate) producer: TaskName,
    pub(crate) path: String,
    pub(crate) declared: bool,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct CallFileValue(#[allocative(skip)] pub(crate) CallFile);

starlark_simple_value!(CallFileValue);

impl Display for CallFileValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.files[{:?}]", self.0.producer, self.0.path)
    }
}

#[starlark_value(type = "file")]
impl<'v> StarlarkValue<'v> for CallFileValue {}

/// What a constructor hands back once its error is recorded, so evaluation goes on and later
/// errors are found too. Anything read off it, called on it, or added to it is the same value.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct PoisonValue;

starlark_simple_value!(PoisonValue);

impl Display for PoisonValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<error>")
    }
}

#[starlark_value(type = "error")]
impl<'v> StarlarkValue<'v> for PoisonValue {
    fn get_attr(&self, _attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc(PoisonValue))
    }

    fn invoke(
        &self,
        _me: Value<'v>,
        _args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        Ok(eval.heap().alloc(PoisonValue))
    }

    fn add(&self, _rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        Some(Ok(heap.alloc(PoisonValue)))
    }

    fn radd(&self, _lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        Some(Ok(heap.alloc(PoisonValue)))
    }
}

/// A task whose constructor failed, kept by name so the tasks that depend on it are still
/// checked. Its fields are [`PoisonValue`].
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct BrokenTask(#[allocative(skip)] pub(crate) TaskName);

starlark_simple_value!(BrokenTask);

impl Display for BrokenTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "task({})", self.0)
    }
}

#[starlark_value(type = "task")]
impl<'v> StarlarkValue<'v> for BrokenTask {
    fn get_attr(&self, _attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc(PoisonValue))
    }
}

/// `loop(again = task.field, rounds = N, duration = "8h")`.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct LoopValue(#[allocative(skip)] pub(crate) Loop);

starlark_simple_value!(LoopValue);

impl Display for LoopValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "loop(again = {})", self.0.again)
    }
}

#[starlark_value(type = "loop")]
impl<'v> StarlarkValue<'v> for LoopValue {}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct DestinationValue(
    #[allocative(skip)] pub(crate) crate::plan::ir::ReportDestination,
);

starlark_simple_value!(DestinationValue);

impl Display for DestinationValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            crate::plan::ir::ReportDestination::Slack(_) => f.write_str("report.Slack()"),
        }
    }
}

#[starlark_value(type = "report_destination")]
impl<'v> StarlarkValue<'v> for DestinationValue {}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::compile_source;

    const SOURCE: &str = r#"read = task.Command("read", run = "true", emits = {"items": "list", "ready": "boolean"})
gate = task.Route("gate", decider = route.Output(read), questions = {"ready": route.Noul(ask = "ready?", drop = ["no", "uncertain"])})
branch = task.Command("branch", run = "true", when = gate.ready.any_of("yes"))
fan = task.Command("fan", run = "true", over = each(read.items, max = 4))
join = task.Command("join", run = "true", depends_on = [optional(branch), fan])
workflow.Playbook([read, gate, branch, fan, join])
"#;

    #[test]
    fn method_combinators_compile_to_the_flat_helpers_graph() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let methods = SOURCE
            .replace("each(read.items, max = 4)", "read.items.each(max = 4)")
            .replace("optional(branch)", "branch.optional()");
        let before = compile_source(SOURCE, &file, dir.path()).unwrap();
        let after = compile_source(&methods, &file, dir.path()).unwrap();
        assert_eq!(before.canonical_json, after.canonical_json);
    }

    #[test]
    fn emitted_method_names_keep_their_output_meaning() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for field in ["each", "optional"] {
            let source = SOURCE.replace("items", field);
            let methods = source.replace(
                &format!("each(read.{field}, max = 4)"),
                &format!("read.{field}.each(max = 4)"),
            );
            assert_eq!(
                compile_source(&source, &file, dir.path())
                    .unwrap()
                    .canonical_json,
                compile_source(&methods, &file, dir.path())
                    .unwrap()
                    .canonical_json
            );
        }
        let source = SOURCE.replace(
            "branch = task.Command(\"branch\",",
            "branch = task.Command(\"branch\", emits = [\"optional\"],",
        );
        compile_source(&source, &file, dir.path()).unwrap();
        let error = compile_source(
            &source.replace("optional(branch)", "branch.optional()"),
            &file,
            dir.path(),
        )
        .unwrap_err();
        let error = crate::errors::report(&error);
        assert!(error.contains("use optional(\"branch\")"), "{error}");
        assert!(error.contains("workflow.star:5:"), "{error}");
    }

    #[test]
    fn optional_methods_are_absent_from_the_autoresearch_lane() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source =
            "x = task.Command(\"x\", run = \"true\")\nx.optional()\nworkflow.Autoresearch([x])\n";
        let error = crate::errors::report(&compile_source(source, &file, dir.path()).unwrap_err());
        assert!(error.contains("not callable"), "{error}");
        assert!(error.contains("workflow.star:2:"), "{error}");
    }

    #[test]
    fn method_arguments_keep_validation_and_precise_typo_hints() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for (expression, needle) in [
            ("read.items.each(mx = 4)", "did you mean \"max\""),
            (
                "read.items.each(list = read.items)",
                "unknown argument \"list\"",
            ),
            ("read.items.each(4)", "takes no positional arguments"),
            ("read.items.each(max = 0)", "outside 1..="),
            ("read.items.each(max = True)", "must be an integer"),
            ("read.items.each(max = 1000000)", "outside 1..="),
            ("read.missing.each(max = 4)", "missing"),
            ("read.ready.each(max = 4)", "list"),
        ] {
            let source = SOURCE.replace("each(read.items, max = 4)", expression);
            let error =
                crate::errors::report(&compile_source(&source, &file, dir.path()).unwrap_err());
            assert!(error.contains(needle), "{expression}: {error}");
            assert!(error.contains("workflow.star:4:"), "{error}");
        }
        for expression in ["branch.optional(1)", "branch.optional(task = branch)"] {
            let source = SOURCE.replace("optional(branch)", expression);
            assert!(compile_source(&source, &file, dir.path()).is_err());
        }
        let source = SOURCE.replace(
            "each(read.items, max = 4)",
            "read.items.each(\n    mx = 4,\n)",
        );
        let error = crate::errors::report(&compile_source(&source, &file, dir.path()).unwrap_err());
        assert!(error.contains("workflow.star:5:"), "{error}");
    }

    #[test]
    fn blocks_and_route_picks_preserve_method_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for declaration in [
            "task.Block(\"read\", tasks = [body], result = body)",
            "task.Block(\"read\", tasks = [body], exports = {\"optional\": body.optional, \"ready\": body.ready})",
        ] {
            let source = SOURCE.replace("items", "optional").replacen(
                "read = task.Command(\"read\", run = \"true\", emits = {\"optional\": \"list\", \"ready\": \"boolean\"})",
                &format!("body = task.Command(\"body\", run = \"true\", emits = {{\"optional\": \"list\", \"ready\": \"boolean\"}})\nread = {declaration}"),
                1,
            );
            let methods = source.replace(
                "each(read.optional, max = 4)",
                "read.optional.each(max = 4)",
            );
            assert_eq!(
                compile_source(&source, &file, dir.path())
                    .unwrap()
                    .canonical_json,
                compile_source(&methods, &file, dir.path())
                    .unwrap()
                    .canonical_json,
            );
            let error = crate::errors::report(
                &compile_source(
                    &source.replace("optional(branch)", "read.optional()"),
                    &file,
                    dir.path(),
                )
                .unwrap_err(),
            );
            assert!(error.contains("use optional(\"read\")"), "{error}");
        }
        let source = SOURCE.replace("ready", "optional");
        let error = crate::errors::report(
            &compile_source(
                &source.replace("optional(branch)", "gate.optional()"),
                &file,
                dir.path(),
            )
            .unwrap_err(),
        );
        assert!(error.contains("use optional(\"gate\")"), "{error}");
        let source = r#"seed = task.Command("seed", run = "true", emits = {"items": "list"})
gate = task.Route("gate", decider = route.Human(), questions = {"optional": route.Pick(ask = "which?", source = seed.items, multiple = True)})
fan = task.Command("fan", run = "true", over = each(gate.optional, max = 2))
workflow.Playbook([seed, gate, fan])
"#;
        assert_eq!(
            compile_source(source, &file, dir.path())
                .unwrap()
                .canonical_json,
            compile_source(
                &source.replace(
                    "each(gate.optional, max = 2)",
                    "gate.optional.each(max = 2)"
                ),
                &file,
                dir.path()
            )
            .unwrap()
            .canonical_json,
        );
    }

    #[test]
    fn loaded_helpers_can_invoke_and_return_bound_methods() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        std::fs::write(dir.path().join("helpers.star"), "def mapped(output):\n    return output.each\ndef dependency(task):\n    return task.optional()\n").unwrap();
        let source = format!(
            "load(\"helpers.star\", \"mapped\", \"dependency\")\n{}",
            SOURCE
                .replace("each(read.items, max = 4)", "mapped(read.items)(max = 4)")
                .replace("optional(branch)", "dependency(branch)")
        );
        assert_eq!(
            compile_source(SOURCE, &file, dir.path())
                .unwrap()
                .canonical_json,
            compile_source(&source, &file, dir.path())
                .unwrap()
                .canonical_json,
        );
    }

    #[test]
    fn autoresearch_collision_errors_do_not_suggest_routed_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source = "x = task.Command(\"x\", run = \"true\", emits = [\"optional\"])\nx.optional()\nworkflow.Autoresearch([x])\n";
        let error = crate::errors::report(&compile_source(source, &file, dir.path()).unwrap_err());
        assert!(error.contains("not callable"), "{error}");
        assert!(!error.contains("use optional"), "{error}");
    }

    #[test]
    fn typed_report_destinations_preserve_the_legacy_graph_and_loaded_values() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        std::fs::write(dir.path().join("summary.md.j2"), "Run: {{ verdict }}").unwrap();
        let source = "r = report(\"r\", template = \"summary.md.j2\", destination = {\"kind\": \"slack\"})\nworkflow.Playbook([r])\n";
        let before = compile_source(source, &file, dir.path()).unwrap();
        let typed = source.replace("{\"kind\": \"slack\"}", "report.Slack()");
        assert_eq!(
            before.canonical_json,
            compile_source(&typed, &file, dir.path())
                .unwrap()
                .canonical_json
        );
        std::fs::write(dir.path().join("dest.star"), "slack = report.Slack()\n").unwrap();
        let loaded = format!(
            "load(\"dest.star\", \"slack\")\n{}",
            typed.replace("destination = report.Slack()", "destination = slack")
        );
        assert_eq!(
            before.canonical_json,
            compile_source(&loaded, &file, dir.path())
                .unwrap()
                .canonical_json
        );
        for destination in [
            "report.Slack(webhook = \"secret-value\")",
            "report.Slack(channel = \"secret-value\")",
            "report.Slack(blocks = [])",
            "report.Slack(1)",
            "report.Slack",
            "{\"kind\": \"slack\", \"channel\": \"secret-value\"}",
        ] {
            let source = source.replace("{\"kind\": \"slack\"}", destination);
            let error =
                crate::errors::report(&compile_source(&source, &file, dir.path()).unwrap_err());
            assert!(error.contains("workflow.star:1:"), "{error}");
            assert!(!error.contains("secret-value"), "{error}");
        }
    }
}
