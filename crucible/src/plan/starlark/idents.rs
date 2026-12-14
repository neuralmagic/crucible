//! An AST pre-pass, and the starlark-error mapping that depends on it.
//!
//! starlark resolves names before it evaluates, so an undefined identifier arrives as an
//! `ErrorKind::Scope` with the name quoted in its message and no clue whether the author meant a
//! DSL constructor or a variable. Reading the callee names out of the AST answers that, and the
//! module's bindings feed the did-you-mean.

use std::collections::{BTreeMap, BTreeSet};

use starlark_syntax::codemap::CodeMap;
use starlark_syntax::codemap::FileSpan;
use starlark_syntax::syntax::AstModule;
use starlark_syntax::syntax::ast::{ArgumentP, AssignTarget, AstLiteral, AstNoPayload, Expr, Stmt};
use starlark_syntax::syntax::module::AstModuleFields;
use starlark_syntax::syntax::uniplate::Visit;

use crate::plan::diag;
use crate::plan::ir::error::PlanError;
use crate::plan::starlark::error::CompileError;
use crate::plan::starlark::namespaces;
use crate::plan::starlark::state::{CompileState, dsl_functions};
use crate::plan::workflow::{WorkflowError, WorkflowType};

/// One call's named arguments, and where each was written.
#[derive(Debug)]
struct CallArgs {
    call: FileSpan,
    function: String,
    named: BTreeMap<String, FileSpan>,
}

#[derive(Debug, Default)]
pub(crate) struct Idents {
    callees: BTreeSet<String>,
    bindings: BTreeSet<String>,
    lane: WorkflowType,
    edition: crate::manifest::edition::Edition,
    /// The evaluator knows only the call site, so an unknown-kwarg error can point at the whole
    /// call and nothing narrower. A multi-line `agent(...)` then underlines fourteen lines to
    /// say one of them is misspelled. The AST knows where each argument was written.
    calls: Vec<CallArgs>,
    helpers: BTreeMap<String, &'static str>,
}

pub(crate) fn scan(
    module: &AstModule,
    lane: WorkflowType,
    edition: crate::manifest::edition::Edition,
) -> Idents {
    let mut idents = Idents {
        lane,
        edition,
        ..Idents::default()
    };
    for load in module.loads() {
        if load.module_id == crate::plan::starlark::targets::MODULE {
            for (local, export) in &load.symbols {
                if let Some(helper) = namespaces::CALL_HELPERS
                    .iter()
                    .find(|helper| helper.member == *export)
                {
                    idents
                        .helpers
                        .insert((*local).to_owned(), helper.target.function());
                }
            }
        }
    }
    walk(
        Visit::Stmt(module.statement()),
        module.codemap(),
        &mut idents,
    );
    idents
}

/// The lane declared by `workflow(type = ...)` or a `workflow` namespace constructor.
/// The lane decides which constructors exist, so it has to be known before the globals are built.
/// An unreadable or absent declaration yields the default and the evaluator reports the real
/// error, which keeps this pre-pass out of the business of diagnosing anything.
pub fn declared_lane(module: &AstModule) -> WorkflowType {
    let mut lane = WorkflowType::default();
    find_lane(Visit::Stmt(module.statement()), &mut lane);
    lane
}

fn find_lane<'a>(node: Visit<'a, AstNoPayload>, lane: &mut WorkflowType) {
    if let Visit::Expr(expression) = &node
        && let Expr::Call(function, arguments) = &expression.node
        && let Some(name) = namespaces::callee(&function.node)
        && namespaces::canonical(&name) == "workflow"
    {
        if let Some(declared) = namespaces::ALIASES
            .iter()
            .find(|alias| alias.name == name)
            .and_then(|alias| alias.target.workflow_type())
        {
            *lane = declared;
            return;
        }
        for argument in arguments.args.iter() {
            if let ArgumentP::Named(key, value) = &argument.node
                && key.node == "type"
                && let Expr::Literal(AstLiteral::String(declared)) = &value.node
                && let Some(declared) = WorkflowType::parse(&declared.node)
            {
                *lane = declared;
            }
        }
    }
    node.visit_children(|child| find_lane(child, lane));
}

fn walk<'a>(node: Visit<'a, AstNoPayload>, codemap: &CodeMap, idents: &mut Idents) {
    match &node {
        Visit::Stmt(statement) => match &statement.node {
            Stmt::Assign(assign) => {
                if let AssignTarget::Identifier(name) = &assign.lhs.node {
                    idents.bindings.insert(name.node.ident.clone());
                }
            }
            Stmt::Def(def) => {
                idents.bindings.insert(def.name.node.ident.clone());
            }
            Stmt::Load(load) => {
                for argument in &load.args {
                    idents.bindings.insert(argument.local.node.ident.clone());
                }
            }
            _ => {}
        },
        Visit::Expr(expression) => {
            if let Expr::Call(function, arguments) = &expression.node
                && let Some(name) =
                    namespaces::callee(&function.node).or_else(|| match &function.node {
                        Expr::Dot(_, member)
                            if matches!(member.node.as_str(), "each" | "optional") =>
                        {
                            Some(member.node.clone())
                        }
                        _ => None,
                    })
            {
                idents.callees.insert(name.clone());
                let named: BTreeMap<String, FileSpan> = arguments
                    .args
                    .iter()
                    .filter_map(|argument| match &argument.node {
                        ArgumentP::Named(key, _) => {
                            Some((key.node.clone(), codemap.file_span(argument.span)))
                        }
                        _ => None,
                    })
                    .collect();
                if !named.is_empty() {
                    idents.calls.push(CallArgs {
                        call: codemap.file_span(expression.span),
                        function: idents
                            .helpers
                            .get(&name)
                            .copied()
                            .unwrap_or_else(|| namespaces::canonical(&name))
                            .to_owned(),
                        named,
                    });
                }
            }
        }
    }
    node.visit_children(|child| walk(child, codemap, idents));
}

/// Re-point a whole-call error at the argument it is actually about.
///
/// The evaluator throws with the call site, which is all it knows. This walks the AST's record
/// of where each named argument was written and swaps in the narrower span, so a misspelled
/// kwarg in a multi-line call underlines the kwarg rather than the call.
pub(crate) fn narrow(error: CompileError, idents: &Idents) -> CompileError {
    let CompileError::At { at, inner } = error else {
        return error;
    };
    if let Some(arguments) = block_arguments(inner.as_ref()) {
        let narrower = arguments
            .iter()
            .find_map(|argument| idents.argument_in_call(&at, argument));
        return CompileError::At {
            at: narrower.unwrap_or(at),
            inner,
        };
    }
    let (function, argument) = match inner.as_ref() {
        CompileError::UnknownArgument {
            function, argument, ..
        }
        | CompileError::EditionArgument {
            function, argument, ..
        } => (Some(namespaces::canonical(function)), argument.as_str()),
        // Both come from the `session =` argument of an agent or propose call, and `session`
        // is a kwarg on nothing else, so the call site alone identifies it.
        CompileError::UndeclaredSession { .. } | CompileError::SessionWrongType => {
            (None, "session")
        }
        CompileError::FanoutNotInteger | CompileError::FanoutOutOfRange { .. } => {
            (Some("each"), "max")
        }
        CompileError::FixedWorkflowType { .. } => (Some("workflow"), "type"),
        CompileError::WhenNotAnAnswer => (None, "when"),
        CompileError::InvalidExecution(_) => (None, "image"),
        CompileError::StructuredExecution { argument, .. } => (None, *argument),
        CompileError::ExecutionWithImage => (None, "execution"),
        CompileError::UnknownAnswer { .. }
        | CompileError::AnswersWithoutWhen
        | CompileError::EmptyAnswers => (None, "answers"),
        CompileError::OtherwiseWithoutWhen
        | CompileError::OtherwiseWithAnswers
        | CompileError::UnreachableOtherwise { .. } => (None, "otherwise"),
        CompileError::RouteDecider { .. } => (Some("route"), "name"),
        CompileError::CallCredentialUndeclared { ctor, argument, .. }
        | CompileError::CallCredentialWrongKind { ctor, argument, .. } => (Some(*ctor), *argument),
        CompileError::OverNotAList { .. } | CompileError::OverItemsNotStrings { .. } => {
            (None, "over")
        }
        CompileError::EmitsNotList
        | CompileError::EmitsEntryNotString
        | CompileError::ReservedEmitField
        | CompileError::UnknownFieldType { .. }
        | CompileError::FieldTypeWrongShape { .. }
        | CompileError::InvalidFieldLabel { .. }
        | CompileError::InvalidFieldType { .. } => (None, "emits"),
        _ => {
            return CompileError::At { at, inner };
        }
    };
    match idents.argument_span(&at, function, argument) {
        Some(narrower) => CompileError::At {
            at: narrower,
            inner,
        },
        None => CompileError::At { at, inner },
    }
}

pub(crate) fn block_arguments(error: &CompileError) -> Option<Vec<&'static str>> {
    let arguments: &[&'static str] = match error {
        CompileError::Workflow(WorkflowError::Plan(error)) => match error {
            PlanError::BlockField { field, .. } => return Some(vec![*field]),
            PlanError::BlockWithoutBody { .. } => &["tasks"],
            PlanError::ResultNotInBody { .. } => &["result"],
            PlanError::BlockLoopAndOver { .. }
            | PlanError::AgainNotInBody { .. }
            | PlanError::AgainMapped { .. } => &["loop"],
            PlanError::FieldNotDeclared { .. }
            | PlanError::PredicateType { .. }
            | PlanError::PredicateRepeatedValue { .. } => &["when", "loop"],
            PlanError::PredicateOnUnaligned { .. } => &["when"],
            PlanError::OverItemsInvalid { .. } | PlanError::OverExceedsMaxFanout { .. } => {
                &["over"]
            }
            PlanError::DependencyIntoBlock { .. }
            | PlanError::DependencyOutOfScope { .. }
            | PlanError::HandlerOnBody { .. }
            | PlanError::LoopInputCollision { .. } => &["depends_on"],
            PlanError::ShadowedName { .. } => &["name"],
            PlanError::StageInBlock { .. } => &["stage"],
            PlanError::HistoryInBlock { .. } => &["history"],
            PlanError::SessionInMap { .. } | PlanError::SessionAcrossLists { .. } => &["session"],
            _ => return None,
        },
        CompileError::BlockListNotTasks { argument } => return Some(vec![*argument]),
        CompileError::OtherwiseOnFieldPredicate { .. }
        | CompileError::UncertainOnFieldPredicate { .. } => &["when", "again"],
        CompileError::LoopAgainNotField => &["again"],
        CompileError::LoopRoundsOutOfRange { .. } => &["rounds"],
        CompileError::LoopDurationInvalid { .. } => &["duration"],
        CompileError::RepeatOutOfRange { .. } => &["times"],
        CompileError::OverListEntryNotString => &["over", "list"],
        _ => return None,
    };
    Some(arguments.to_vec())
}

impl Idents {
    fn argument_in_call(&self, call: &FileSpan, argument: &str) -> Option<FileSpan> {
        self.calls
            .iter()
            .filter(|c| {
                c.call.file.filename() == call.file.filename()
                    && c.call.span.begin() <= call.span.begin()
                    && c.call.span.end() >= call.span.end()
            })
            .min_by_key(|c| c.call.span.end().get() - c.call.span.begin().get())
            .and_then(|c| c.named.get(argument).cloned())
    }

    pub(crate) fn argument_or_call(&self, call: FileSpan, argument: &str) -> FileSpan {
        self.argument_span(&call, None, argument).unwrap_or(call)
    }

    /// The span of `argument` in the call the evaluator reported. Several calls to one
    /// constructor can carry the same argument name, so the call site picks between them; a
    /// call that cannot be identified falls back to the only unambiguous candidate, and to
    /// nothing when there is more than one.
    fn argument_span(
        &self,
        call: &FileSpan,
        function: Option<&str>,
        argument: &str,
    ) -> Option<FileSpan> {
        let candidates: Vec<&CallArgs> = self
            .calls
            .iter()
            .filter(|c| function.is_none_or(|f| c.function == f))
            .filter(|c| c.call.file.filename() == call.file.filename())
            .filter(|c| c.named.contains_key(argument))
            .collect();
        let containing = candidates.iter().find(|c| {
            c.call.file.filename() == call.file.filename()
                && c.call.span.begin() <= call.span.begin()
                && c.call.span.end() >= call.span.end()
        });
        match containing.or(candidates.first().filter(|_| candidates.len() == 1)) {
            Some(found) => found.named.get(argument).cloned(),
            None => None,
        }
    }

    fn undefined(&self, name: &str) -> CompileError {
        if let Some(export) = crate::plan::starlark::targets::known(name) {
            return CompileError::NotLoaded {
                name: export.to_owned(),
                module: crate::plan::starlark::targets::MODULE,
            };
        }
        if self.callees.contains(name) {
            if self.edition == crate::manifest::edition::Edition::Three
                && let Some(replacement) = namespaces::modern_name(name, self.lane)
            {
                return CompileError::EditionSyntax {
                    syntax: name.to_owned(),
                    replacement: replacement.to_owned(),
                };
            }
            let lane = if self.edition == crate::manifest::edition::Edition::Three {
                namespaces::ALIASES
                    .iter()
                    .filter(|alias| alias.lane.includes(self.lane))
                    .map(|alias| alias.name)
                    .collect()
            } else {
                dsl_functions(self.lane)
            };
            let reachable = lane
                .iter()
                .copied()
                .chain(self.bindings.iter().map(String::as_str));
            return CompileError::UnknownFunction {
                function: name.to_owned(),
                suggestion: diag::suggest(name, reachable).map(str::to_owned),
            };
        }
        CompileError::UnknownVariable {
            name: name.to_owned(),
            suggestion: diag::suggest(name, self.bindings.iter().map(String::as_str))
                .map(str::to_owned),
        }
    }
}

/// A starlark failure the DSL constructors did not raise themselves.
pub(crate) fn map_error(error: &starlark::Error, idents: &Idents) -> CompileError {
    let text = error.without_diagnostic().to_string();
    let inner = match error.kind() {
        starlark::ErrorKind::Scope(_) => match undefined_name(&text) {
            Some(name) => idents.undefined(name),
            None => CompileError::Eval(text),
        },
        starlark::ErrorKind::Fail(_) => CompileError::Failed(text),
        starlark::ErrorKind::Native(native) => match native.downcast_ref::<CompileError>() {
            Some(CompileError::ExternalMethod { method }) => CompileError::ExternalMethod {
                method: method.clone(),
            },
            _ => CompileError::Eval(text),
        },
        _ => CompileError::Eval(text),
    };
    match error.span() {
        Some(at) => CompileError::At {
            at: at.clone(),
            inner: Box::new(inner),
        },
        None => inner,
    }
}

/// starlark keeps `ScopeError` private, so the name comes out of the message: it is the only
/// backtick-quoted run before any "did you mean" tail.
fn undefined_name(text: &str) -> Option<&str> {
    text.split('`').nth(1)
}

pub(crate) fn narrow_state_from(state: &CompileState, from: (usize, usize), idents: &Idents) {
    let mut context = state.context_mut();
    for (at, kind) in context.warnings.iter_mut().skip(from.1) {
        *at = idents.argument_or_call(at.clone(), kind.argument());
    }
    let recorded: Vec<CompileError> = context.errors.drain(from.0..).collect();
    context
        .errors
        .extend(recorded.into_iter().map(|error| narrow(error, idents)));
}

#[cfg(test)]
mod tests {
    use super::*;

    use starlark::environment::{Globals, GlobalsBuilder, Module};
    use starlark::eval::Evaluator;
    use starlark_syntax::syntax::Dialect;

    /// The mapping reads a name out of a message starlark owns. If upstream rewords it this
    /// fails here rather than silently degrading every unknown-name error to `Eval`.
    #[test]
    fn a_live_scope_error_still_yields_the_undefined_name() {
        let source = "candidate = 1\nmissing_name\n";
        let ast = AstModule::parse("workflow.star", source.to_owned(), &Dialect::Standard).unwrap();
        let idents = scan(&ast, WorkflowType::default(), Default::default());
        let globals: Globals = GlobalsBuilder::standard().build();
        let error = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.eval_module(ast, &globals).map(|_| ()).unwrap_err()
        });
        assert!(
            matches!(error.kind(), starlark::ErrorKind::Scope(_)),
            "{error}"
        );
        let mapped = crate::errors::report(&map_error(&error, &idents));
        assert!(
            mapped.contains("unknown workflow variable \"missing_name\""),
            "{mapped}"
        );
        assert!(mapped.contains("workflow.star:2:"), "{mapped}");
    }

    #[test]
    fn callees_are_told_apart_from_variables() {
        let source = "a = agnt(name = \"a\")\nworkflow([candidat])\n";
        let ast = AstModule::parse("workflow.star", source.to_owned(), &Dialect::Standard).unwrap();
        let idents = scan(&ast, WorkflowType::default(), Default::default());
        assert!(matches!(
            idents.undefined("agnt"),
            CompileError::UnknownFunction { .. }
        ));
        assert!(matches!(
            idents.undefined("candidat"),
            CompileError::UnknownVariable { .. }
        ));
    }
}
