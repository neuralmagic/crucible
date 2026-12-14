//! Completion.

use std::collections::BTreeSet;
use std::ops::Range;

use crucible::plan::starlark::params::{FIELDS, ParamType};
use crucible::plan::starlark::reference::Function;
use crucible_contract::emits::FieldType;
use starlark_syntax::syntax::AstModule;
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Documentation, InsertTextFormat,
    MarkupContent, MarkupKind, TextEdit,
};

use crate::docs::{self, Reference, enum_values};
use crate::index::{BindingKind, Index, TASK_CONSTRUCTORS, ValueKind};
use crate::pack::Want;
use crate::scan::Literal;
use crate::snapshot::{Snapshot, StringSlot};

const KEYWORDS: &[&str] = &[
    "and", "break", "continue", "elif", "else", "for", "if", "in", "not", "or", "pass", "return",
];

pub struct Completer<'a> {
    pub reference: &'a Reference,
    pub snapshot: &'a Snapshot,
    pub snippets: bool,
    /// Reads another module of the pack, for the names a `load()` can import.
    pub read: &'a dyn Fn(&std::path::Path) -> Option<String>,
}

impl Completer<'_> {
    pub fn complete(&self, offset: usize) -> Vec<CompletionItem> {
        let structure = &self.snapshot.structure;
        if structure.in_comment(offset) {
            return Vec::new();
        }
        if let Some(literal) = structure.string_at(offset) {
            return self.in_string(literal, offset);
        }
        let word = self.snapshot.word_before(offset);
        if let Some(object) = self.snapshot.receiver(word.start) {
            let members = self.namespace_members(&object, &word, offset);
            if !members.is_empty() {
                return members;
            }
            let mut fields = if self.snapshot.root_receiver(word.start).is_some() {
                self.fields(&object, &word)
            } else {
                Vec::new()
            };
            let receiver = self.snapshot.receiver_path(word.start);
            if let Some(receiver) = receiver {
                for method in &self.reference.methods {
                    let Some((_, name)) = method.name.rsplit_once('.') else {
                        continue;
                    };
                    if self
                        .reference
                        .resolve(
                            self.snapshot.index.as_deref(),
                            &format!("{receiver}.{name}"),
                            offset,
                            self.snapshot.context.lane,
                            self.snapshot.context.edition,
                        )
                        .is_some()
                    {
                        let mut item = self.item(name, CompletionItemKind::METHOD, &word);
                        item.documentation = Some(docs::function_documentation(method));
                        fields.push(self.snippet(
                            item,
                            if method.kwargs.is_empty() {
                                format!("{name}()")
                            } else {
                                format!("{name}($0)")
                            },
                        ));
                    }
                }
            }
            if fields.is_empty() || self.snapshot.root_receiver(word.start).is_none() {
                fields.extend(self.answer_methods(&object, &word));
            }
            return fields;
        }
        let call = structure.call_at(offset);
        if let Some(call) = call
            && structure.frame_at(offset) == Some(call)
            && let Some(frame) = structure.frame(call)
            && let Some(callee) = frame.callee.as_deref()
            && let Some(function) = self.constructor(callee, offset)
        {
            let slot = structure.slot_at(call, offset);
            let editing_key = slot
                .and_then(|slot| slot.key.as_ref())
                .is_none_or(|key| offset <= key.span.end);
            if editing_key {
                let used: BTreeSet<&str> = frame
                    .slots
                    .iter()
                    .filter(|s| slot.is_none_or(|current| current.span != s.span))
                    .filter_map(|s| s.key.as_ref().map(|k| k.name.as_str()))
                    .collect();
                let mut items = self.kwargs(function, &used, &word);
                if function.kwargs.is_empty() && function.positional.is_some() {
                    items.extend(self.expression(offset, &word, None));
                }
                return items;
            }
            let kwarg = slot
                .and_then(|slot| slot.key.as_ref())
                .and_then(|key| function.kwargs.iter().find(|k| k.name == key.name));
            return self.expression(offset, &word, kwarg.map(|k| k.ty));
        }
        self.expression(offset, &word, None)
    }

    /// The DSL constructor a call at `offset` reaches, unless a local binding took the name.
    fn constructor(&self, callee: &str, offset: usize) -> Option<&Function> {
        self.reference.resolve(
            self.snapshot.index.as_deref(),
            callee,
            offset,
            self.snapshot.context.lane,
            self.snapshot.context.edition,
        )
    }

    fn namespace_members(
        &self,
        object: &str,
        word: &Range<usize>,
        offset: usize,
    ) -> Vec<CompletionItem> {
        if self.snapshot.root_receiver(word.start).as_deref() != Some(object) {
            return Vec::new();
        }
        if self
            .snapshot
            .index
            .as_ref()
            .is_some_and(|index| index.resolve(object, offset).is_some())
        {
            return Vec::new();
        }
        crucible::plan::starlark::namespaces::ALIASES
            .iter()
            .filter(|alias| {
                alias.namespace == object
                    && self
                        .snapshot
                        .context
                        .lane
                        .is_none_or(|lane| alias.lane.includes(lane))
            })
            .filter_map(|alias| {
                let function = self
                    .reference
                    .function_in(alias.name, self.snapshot.context.edition)?;
                let mut item = self.item(alias.member, CompletionItemKind::FUNCTION, word);
                item.detail = Some(docs::signature_label(function).0);
                item.documentation = Some(docs::function_documentation(function));
                Some(self.snippet(item, format!("{}($0)", alias.member)))
            })
            .collect()
    }

    fn edit(&self, range: Range<usize>, new_text: String) -> Option<CompletionTextEdit> {
        Some(CompletionTextEdit::Edit(TextEdit {
            range: self.snapshot.text.range(range),
            new_text,
        }))
    }

    fn item(&self, label: &str, kind: CompletionItemKind, range: &Range<usize>) -> CompletionItem {
        CompletionItem {
            label: label.to_owned(),
            kind: Some(kind),
            text_edit: self.edit(range.clone(), label.to_owned()),
            ..CompletionItem::default()
        }
    }

    fn snippet(&self, mut item: CompletionItem, snippet: String) -> CompletionItem {
        if self.snippets {
            item.text_edit = match item.text_edit {
                Some(CompletionTextEdit::Edit(edit)) => Some(CompletionTextEdit::Edit(TextEdit {
                    range: edit.range,
                    new_text: snippet,
                })),
                other => other,
            };
            item.insert_text_format = Some(InsertTextFormat::SNIPPET);
        }
        item
    }

    fn kwargs(
        &self,
        function: &Function,
        used: &BTreeSet<&str>,
        word: &Range<usize>,
    ) -> Vec<CompletionItem> {
        function
            .kwargs
            .iter()
            .enumerate()
            .filter(|(_, kwarg)| !used.contains(kwarg.name) && kwarg.replaced_by.is_none())
            .map(|(rank, kwarg)| {
                let mut item = self.item(kwarg.name, CompletionItemKind::FIELD, word);
                item.detail = Some(kwarg.ty.to_owned());
                item.documentation = Some(docs::kwarg_documentation(kwarg));
                item.sort_text = Some(format!("0{rank:03}"));
                item.text_edit = self.edit(word.clone(), format!("{} = ", kwarg.name));
                self.snippet(item, format!("{} = $0", kwarg.name))
            })
            .collect()
    }

    /// Names that can start an expression at `offset`.
    fn expression(
        &self,
        offset: usize,
        word: &Range<usize>,
        ty: Option<&str>,
    ) -> Vec<CompletionItem> {
        let mut seen = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        let mut items = Vec::new();
        if ty == Some("bool") {
            for value in ["True", "False"] {
                seen.insert(value.to_owned());
                let mut item = self.item(value, CompletionItemKind::CONSTANT, word);
                item.sort_text = Some(format!("00{value}"));
                items.push(item);
            }
        }
        if let Some(index) = &self.snapshot.index {
            let mut visible: Vec<_> = index
                .bindings
                .iter()
                .filter(|b| b.scope.as_ref().is_none_or(|scope| scope.contains(&offset)))
                .collect();
            visible.sort_by_key(|b| b.scope.as_ref().map_or(usize::MAX, Range::len));
            for binding in visible {
                shadowed.insert(binding.name.clone());
                if !seen.insert(binding.name.clone()) {
                    continue;
                }
                let (kind, detail) = describe(index, &binding.kind);
                let mut item = self.item(&binding.name, kind, word);
                item.detail = Some(detail);
                item.sort_text = Some(format!("1{}", binding.name));
                items.push(item);
            }
        }
        let lane = self.snapshot.context.lane;
        for function in self.reference.functions_for(self.snapshot.context.edition) {
            if lane.is_some_and(|lane| !function.lane.includes(lane))
                || shadowed.contains(crucible::plan::starlark::namespaces::root(function.name))
                || !seen.insert(function.name.to_owned())
            {
                continue;
            }
            let mut item = self.item(function.name, CompletionItemKind::FUNCTION, word);
            item.detail = Some(docs::signature_label(function).0);
            item.documentation = Some(docs::function_documentation(function));
            item.sort_text = Some(format!("2{}", function.name));
            items.push(self.snippet(item, format!("{}($0)", function.name)));
        }
        for constant in ["True", "False", "None"] {
            if seen.insert(constant.to_owned()) {
                let mut item = self.item(constant, CompletionItemKind::CONSTANT, word);
                item.sort_text = Some(format!("3{constant}"));
                items.push(item);
            }
        }
        for name in self.reference.builtin_names() {
            if !seen.insert(name.to_owned()) {
                continue;
            }
            let mut item = self.item(name, CompletionItemKind::FUNCTION, word);
            item.documentation = self.reference.builtin(name).map(markdown);
            item.sort_text = Some(format!("3{name}"));
            items.push(item);
        }
        let dialect = crucible::plan::starlark::dialect();
        let gated = [
            ("def", dialect.enable_def),
            ("lambda", dialect.enable_lambda),
            ("load", dialect.enable_load),
        ];
        let keywords = KEYWORDS
            .iter()
            .copied()
            .chain(gated.iter().filter(|(_, on)| *on).map(|(k, _)| *k));
        for keyword in keywords {
            if seen.insert(keyword.to_owned()) {
                let mut item = self.item(keyword, CompletionItemKind::KEYWORD, word);
                item.sort_text = Some(format!("4{keyword}"));
                items.push(item);
            }
        }
        items
    }

    /// `review.` offers the fields `review` emits; `gate.` the questions a route asks.
    fn fields(&self, object: &str, word: &Range<usize>) -> Vec<CompletionItem> {
        let Some(index) = &self.snapshot.index else {
            return Vec::new();
        };
        let Some(call) = index.emitting_call(object) else {
            return Vec::new();
        };
        let (argument, detail) = match call.canonical() {
            "route" => ("questions", format!("question of route {object}")),
            callee if TASK_CONSTRUCTORS.contains(&callee) => {
                ("emits", format!("emitted by {object}"))
            }
            _ => return Vec::new(),
        };
        let names: Vec<(String, Option<String>)> = match call.kwarg(argument).map(|v| &v.kind) {
            Some(ValueKind::List(items)) => items
                .iter()
                .filter_map(|v| Some((v.as_str()?.to_owned(), None)))
                .collect(),
            Some(ValueKind::Dict(entries)) => entries
                .iter()
                .filter_map(|(k, v)| Some((k.as_str()?.to_owned(), type_of(index, &v.kind))))
                .collect(),
            _ => Vec::new(),
        };
        names
            .into_iter()
            .map(|(name, ty)| {
                let mut item = self.item(&name, CompletionItemKind::FIELD, word);
                item.detail = Some(ty.map_or(detail.clone(), |ty| format!("{ty} · {detail}")));
                item
            })
            .collect()
    }

    /// `gate.question.` and `task.field.` offer the selections a `when` takes.
    fn answer_methods(&self, question: &str, word: &Range<usize>) -> Vec<CompletionItem> {
        let Some(index) = &self.snapshot.index else {
            return Vec::new();
        };
        let object = word.start.saturating_sub(question.len() + 1);
        let asks = self
            .snapshot
            .receiver(object)
            .and_then(|object| index.emitting_call(&object))
            .and_then(|call| match call.canonical() {
                "route" => call.kwarg("questions"),
                callee if TASK_CONSTRUCTORS.contains(&callee) => call.kwarg("emits"),
                _ => None,
            })
            .is_some_and(|declared| match &declared.kind {
                ValueKind::Dict(entries) => entries
                    .iter()
                    .any(|(key, _)| key.as_str() == Some(question)),
                _ => false,
            });
        if !asks {
            return Vec::new();
        }
        [
            ("any_of", "any_of($0)", "run on the listed answers"),
            (
                "otherwise",
                "otherwise()",
                "run on every answer no other task lists",
            ),
        ]
        .into_iter()
        .map(|(name, snippet, detail)| {
            let mut item = self.item(name, CompletionItemKind::METHOD, word);
            item.detail = Some(detail.to_owned());
            self.snippet(item, snippet.to_owned())
        })
        .collect()
    }

    fn in_string(&self, literal: &Literal, offset: usize) -> Vec<CompletionItem> {
        let typed = self.snapshot.text.slice(literal.content.start..offset);
        let whole = literal.content.start..offset;
        let values = |values: Vec<String>, kind: CompletionItemKind| -> Vec<CompletionItem> {
            values
                .iter()
                .map(|value| self.item(value, kind, &whole))
                .collect()
        };
        match self.snapshot.string_slot(literal) {
            StringSlot::Positional { callee, index: 0 } => {
                match crucible::plan::starlark::namespaces::canonical(&callee) {
                    "prompt_file" => self.paths(typed, offset, Want::File { extension: None }),
                    "schema_file" => self.paths(
                        typed,
                        offset,
                        Want::File {
                            extension: Some(".json"),
                        },
                    ),
                    "load" => {
                        let mut items = self.paths(
                            typed,
                            offset,
                            Want::File {
                                extension: Some(".star"),
                            },
                        );
                        items.extend(self.reference.modules.iter().map(|module| {
                            let mut item =
                                self.item(module.label, CompletionItemKind::MODULE, &whole);
                            item.documentation = Some(markdown(module.purpose));
                            item
                        }));
                        items
                    }
                    "param" => self
                        .snapshot
                        .context
                        .params
                        .iter()
                        .map(|spec| {
                            let mut item =
                                self.item(&spec.name, CompletionItemKind::VARIABLE, &whole);
                            item.detail = Some(spec.ty.as_str().to_owned());
                            item.documentation = Some(markdown(&docs::param_markdown(spec)));
                            item
                        })
                        .collect(),
                    _ => Vec::new(),
                }
            }
            StringSlot::Positional { callee, .. } if callee == "load" => {
                values(self.loadable(literal, offset), CompletionItemKind::VARIABLE)
            }
            StringSlot::Positional { .. } => Vec::new(),
            StringSlot::Kwarg { callee, name } => match (
                crucible::plan::starlark::namespaces::canonical(&callee),
                name.as_str(),
            ) {
                ("report", "template") => self.paths(typed, offset, Want::File { extension: None }),
                ("skill", "skill") => self.paths(typed, offset, Want::Skill),
                ("agent" | "skill", "sandbox") => values(
                    self.snapshot
                        .context
                        .sandboxes
                        .iter()
                        .flatten()
                        .cloned()
                        .collect(),
                    CompletionItemKind::ENUM_MEMBER,
                ),
                _ => self
                    .reference
                    .function(&callee)
                    .and_then(|f| f.kwargs.iter().find(|k| k.name == name))
                    .and_then(|kwarg| enum_values(kwarg.ty))
                    .map(|v| {
                        values(
                            v.into_iter().map(str::to_owned).collect(),
                            CompletionItemKind::ENUM_MEMBER,
                        )
                    })
                    .unwrap_or_default(),
            },
            StringSlot::ParamField { key: true, .. } => values(
                FIELDS.iter().map(|f| (*f).to_owned()).collect(),
                CompletionItemKind::PROPERTY,
            ),
            StringSlot::ParamField {
                field: Some(field), ..
            } if field == "type" => values(
                ParamType::ALL
                    .iter()
                    .map(|t| t.as_str().to_owned())
                    .collect(),
                CompletionItemKind::TYPE_PARAMETER,
            ),
            StringSlot::EmitsType => values(
                FieldType::SCALARS
                    .iter()
                    .map(|(name, _)| (*name).to_owned())
                    .collect(),
                CompletionItemKind::TYPE_PARAMETER,
            ),
            StringSlot::ParamField { .. } | StringSlot::Other => Vec::new(),
        }
    }

    fn paths(&self, typed: &str, offset: usize, want: Want) -> Vec<CompletionItem> {
        let Some(pack) = &self.snapshot.context.pack else {
            return Vec::new();
        };
        let segment = typed.rfind('/').map_or(0, |slash| slash + 1);
        let range = offset.saturating_sub(typed.len().saturating_sub(segment))..offset;
        pack.complete(typed, want)
            .into_iter()
            .map(|candidate| {
                let label = if candidate.dir {
                    format!("{}/", candidate.name)
                } else {
                    candidate.name
                };
                let kind = if candidate.dir {
                    CompletionItemKind::FOLDER
                } else {
                    CompletionItemKind::FILE
                };
                self.item(&label, kind, &range)
            })
            .collect()
    }

    /// The module-level names of the module a `load()` names in its first argument.
    fn loadable(&self, literal: &Literal, offset: usize) -> Vec<String> {
        let structure = &self.snapshot.structure;
        let module = literal
            .frame
            .and_then(|frame| self.snapshot.argument_string(frame, 0))
            .filter(|_| structure.call_at(offset).is_some());
        if let Some(builtin) = module.and_then(|label| self.reference.module(label)) {
            return builtin
                .functions
                .iter()
                .map(|f| f.name)
                .chain(builtin.enums.iter().map(|(name, _, _)| *name))
                .map(str::to_owned)
                .collect();
        }
        let Some(path) = module
            .zip(self.snapshot.context.pack.as_ref())
            .and_then(|(module, pack)| pack.resolve(module))
        else {
            return Vec::new();
        };
        let Some(source) = (self.read)(&path) else {
            return Vec::new();
        };
        let dialect = crucible::plan::starlark::dialect();
        let Ok(module) = AstModule::parse(&path.display().to_string(), source, &dialect) else {
            return Vec::new();
        };
        Index::build(&module)
            .bindings
            .into_iter()
            .filter(|b| b.scope.is_none() && !b.name.starts_with('_'))
            .map(|b| b.name)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

fn markdown(value: &str) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value: value.to_owned(),
    })
}

/// A field's declared type in a typed `emits`, as written.
fn type_of(index: &Index, value: &ValueKind) -> Option<String> {
    match value {
        ValueKind::Str(ty) => Some(ty.clone()),
        ValueKind::List(labels) => Some(
            labels
                .iter()
                .filter_map(|l| l.as_str().map(|s| format!("{s:?}")))
                .collect::<Vec<_>>()
                .join(" | "),
        ),
        ValueKind::Call(call) => index
            .call(*call)
            .filter(|c| c.canonical() == "schema_file")
            .map(|_| "schema".to_owned()),
        _ => None,
    }
}

/// The completion kind and one-line detail for a binding.
pub fn describe(index: &Index, kind: &BindingKind) -> (CompletionItemKind, String) {
    match kind {
        BindingKind::Assign { call: Some(call) } => match index.call(*call) {
            Some(call) => match call.declared_name() {
                Some(name) => (
                    CompletionItemKind::VARIABLE,
                    format!("{} {name:?}", call.callee),
                ),
                None => (
                    CompletionItemKind::VARIABLE,
                    format!("{}(...)", call.callee),
                ),
            },
            None => (CompletionItemKind::VARIABLE, String::new()),
        },
        BindingKind::Assign { call: None } => (CompletionItemKind::VARIABLE, "variable".to_owned()),
        BindingKind::Def => (CompletionItemKind::FUNCTION, "def".to_owned()),
        BindingKind::Load { module, original } => (
            CompletionItemKind::VARIABLE,
            format!("{original} from {module}"),
        ),
        BindingKind::Loop => (CompletionItemKind::VARIABLE, "loop variable".to_owned()),
        BindingKind::Parameter => (CompletionItemKind::VARIABLE, "parameter".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use crucible::plan::starlark::read_params;
    use crucible::plan::workflow::WorkflowType;

    use crate::check::parse;
    use crate::complete::*;
    use crate::pack::Pack;
    use crate::snapshot::PackContext;
    use crate::text::Text;

    struct Case {
        reference: Reference,
        _root: tempfile::TempDir,
        pack: Pack,
    }

    fn case() -> Case {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().to_path_buf();
        std::fs::create_dir_all(dir.join("prompts")).expect("prompts");
        std::fs::create_dir_all(dir.join("skills/triage")).expect("skills");
        std::fs::write(dir.join("prompts/review.md"), "r").expect("prompt");
        std::fs::write(dir.join("skills/triage/SKILL.md"), "s").expect("skill");
        std::fs::write(
            dir.join("lib.star"),
            "helper = 1\n_private = 2\ndef make():\n    return 3\n",
        )
        .expect("lib");
        Case {
            reference: Reference::new(),
            _root: root,
            pack: Pack { dir },
        }
    }

    impl Case {
        fn context(&self) -> PackContext {
            PackContext {
                pack: Some(self.pack.clone()),
                ..PackContext::default()
            }
        }

        /// Complete at `|` in `typed`, with `parsed` standing in for the last version that parsed.
        fn complete(
            &self,
            typed: &str,
            parsed: &str,
            context: PackContext,
            snippets: bool,
        ) -> Vec<CompletionItem> {
            let offset = typed.find('|').expect("cursor");
            let text = Arc::new(Text::new(typed.replacen('|', "", 1)));
            let index = parse(parsed, Path::new("workflow.star"))
                .ok()
                .map(|m| Arc::new(Index::build(&m)));
            let snapshot = Snapshot::new(None, text, index, Arc::new(context));
            let read = |path: &Path| std::fs::read_to_string(path).ok();
            Completer {
                reference: &self.reference,
                snapshot: &snapshot,
                snippets,
                read: &read,
            }
            .complete(offset)
        }

        fn labels(&self, typed: &str, parsed: &str) -> Vec<String> {
            labels(&self.complete(typed, parsed, self.context(), false))
        }
    }

    fn labels(items: &[CompletionItem]) -> Vec<String> {
        items.iter().map(|item| item.label.clone()).collect()
    }

    fn new_text(item: &CompletionItem) -> String {
        match &item.text_edit {
            Some(CompletionTextEdit::Edit(edit)) => edit.new_text.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn namespace_names_in_question_fields_offer_answer_methods() {
        let case = case();
        for name in ["task", "pack", "scored", "bound", "route", "workflow"] {
            let parsed = format!(
                "gate = task.Route(\"gate\", decider = human(), questions = {{\"{name}\": noul(ask = \"go?\")}})\n"
            );
            let names = case.labels(&format!("{parsed}gate.{name}.|"), &parsed);
            assert_eq!(names, ["any_of", "otherwise"], "{name}: {names:?}");
        }
    }

    #[test]
    fn expression_completion_does_not_offer_shadowed_namespaces() {
        let case = case();
        for name in ["task", "pack", "scored", "bound", "route", "workflow"] {
            let typed = format!("def build({name}):\n    x = {}|\n", &name[..2]);
            let parsed = format!("def build({name}):\n    x = {name}\n");
            let names = case.labels(&typed, &parsed);
            assert!(names.contains(&name.to_owned()), "{names:?}");
            assert!(
                !names
                    .iter()
                    .any(|candidate| candidate.starts_with(&format!("{name}."))),
                "{names:?}"
            );
        }
    }

    #[test]
    fn callable_namespaces_are_offered_in_expression_completion() {
        let case = case();
        for typed in ["x = |", "task.Route(\"gate\", decider = |)"] {
            let names = case.labels(typed, "");
            for name in [
                "route",
                "route.Model",
                "route.Human",
                "route.Output",
                "workflow",
                "workflow.Playbook",
                "workflow.Autoresearch",
                "workflow.Custom",
            ] {
                assert!(
                    names.contains(&name.to_owned()),
                    "{typed}: missing {name} in {names:?}"
                );
            }
        }
    }

    #[test]
    fn namespaces_offer_members_arguments_and_task_outputs() {
        let case = case();
        let members = case.labels("task.|", "");
        assert!(members.contains(&"Command".to_owned()), "{members:?}");
        let kwargs = case.labels("x = task.Command(name = \"x\", |)", "");
        assert!(kwargs.contains(&"run".to_owned()), "{kwargs:?}");
        assert!(!kwargs.contains(&"name".to_owned()));
        let outputs = case.labels(
            "x = task.Command(\"x\", run = \"true\", emits = {\"items\": \"list\"})\nx.|",
            "x = task.Command(\"x\", run = \"true\", emits = {\"items\": \"list\"})\n",
        );
        assert!(outputs.contains(&"items".to_owned()), "{outputs:?}");
        let shadowed = case.labels("task = 1\ntask.|", "task = 1\n");
        assert!(!shadowed.contains(&"Command".to_owned()));
    }

    #[test]
    fn typed_parameters_and_compounds_offer_their_names_and_options() {
        let case = case();
        for member in [
            "String",
            "Int",
            "Number",
            "Bool",
            "StringList",
            "Json",
            "File",
            "Enum",
        ] {
            assert!(
                case.labels("params = {\"x\": param.|}", "")
                    .contains(&member.to_owned())
            );
        }
        let options = case.labels("params = {\"x\": param.Int(|)}", "");
        assert!(options.contains(&"default".to_owned()));
        assert!(options.contains(&"min".to_owned()));
        assert!(!options.contains(&"type".to_owned()));
        assert_eq!(case.labels("condition.|", ""), ["All", "Any"]);
    }

    #[test]
    fn workflow_and_route_members_offer_their_own_arguments() {
        let case = case();
        assert_eq!(
            case.labels("workflow.|", ""),
            ["Playbook", "Autoresearch", "Custom"]
        );
        for member in ["Playbook", "Autoresearch", "Custom"] {
            let kwargs = case.labels(&format!("workflow.{member}(|)"), "");
            assert!(kwargs.contains(&"tasks".to_owned()), "{kwargs:?}");
            assert!(kwargs.contains(&"result".to_owned()), "{kwargs:?}");
            assert!(!kwargs.contains(&"type".to_owned()), "{kwargs:?}");
        }
        let kwargs = case.labels("route.Model(|)", "");
        assert!(kwargs.contains(&"min_confidence".to_owned()), "{kwargs:?}");
        let mut autoresearch = case.context();
        autoresearch.lane = Some(WorkflowType::Autoresearch);
        assert!(case.complete("route.|", "", autoresearch, false).is_empty());
        for namespace in ["route", "workflow"] {
            let source = format!("{namespace} = None\n");
            assert!(
                case.labels(&format!("{source}{namespace}.|"), &source)
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_call_offers_the_arguments_not_yet_written() {
        let case = case();
        let items = case.complete("a = agent(name = \"a\", |)", "", case.context(), false);
        let names = labels(&items);
        assert!(names.contains(&"prompt".to_owned()));
        assert!(!names.contains(&"name".to_owned()), "already written");
        assert_eq!(
            names.first().map(String::as_str),
            Some("prompt"),
            "arguments come in reference order"
        );
        let prompt = items.iter().find(|i| i.label == "prompt").expect("prompt");
        assert_eq!(new_text(prompt), "prompt = ");
        assert!(
            !names.contains(&"len".to_owned()),
            "a named-only call offers only its arguments"
        );
    }

    #[test]
    fn arguments_written_after_the_cursor_count_as_used() {
        let case = case();
        let names = case.labels("agent(na|, prompt = \"p\")", "");
        assert!(names.contains(&"name".to_owned()));
        assert!(!names.contains(&"prompt".to_owned()));
    }

    #[test]
    fn snippets_place_the_cursor_after_the_equals() {
        let case = case();
        let items = case.complete("agent(|)", "", case.context(), true);
        let name = items.iter().find(|i| i.label == "name").expect("name");
        assert_eq!(new_text(name), "name = $0");
        assert_eq!(name.insert_text_format, Some(InsertTextFormat::SNIPPET));
        let items = case.complete("x = ag|", "", case.context(), true);
        let agent = items.iter().find(|i| i.label == "agent").expect("agent");
        assert_eq!(new_text(agent), "agent($0)");
    }

    #[test]
    fn the_lane_decides_which_constructors_are_offered() {
        let case = case();
        let mut playbook = case.context();
        playbook.lane = Some(WorkflowType::Playbook);
        let names = labels(&case.complete("x = |", "", playbook, false));
        assert!(names.contains(&"route".to_owned()) && !names.contains(&"measure".to_owned()));
        let names = case.labels("x = |", "");
        assert!(
            names.contains(&"route".to_owned()) && names.contains(&"measure".to_owned()),
            "a library sees every lane"
        );
    }

    #[test]
    fn module_names_and_builtins_are_in_scope() {
        let case = case();
        let parsed =
            "review = agent(name = \"review\", prompt = \"p\")\ndef helper(n):\n    return n\n";
        let items = case.complete(&format!("{parsed}x = |"), parsed, case.context(), false);
        let review = items.iter().find(|i| i.label == "review").expect("binding");
        assert_eq!(review.detail.as_deref(), Some("agent \"review\""));
        assert!(labels(&items).contains(&"helper".to_owned()));
        assert!(labels(&items).contains(&"len".to_owned()));
        assert!(
            !labels(&items).contains(&"n".to_owned()),
            "a parameter is local to its def"
        );
    }

    #[test]
    fn a_bool_argument_offers_true_and_false_first() {
        let case = case();
        let items = case.complete("agent(required = |)", "", case.context(), false);
        assert_eq!(labels(&items[..2]), ["True", "False"]);
    }

    #[test]
    fn a_literal_union_argument_offers_its_values() {
        let case = case();
        assert_eq!(
            case.labels("agent(join = \"|\")", ""),
            ["all", "passed", "settled"]
        );
        assert_eq!(
            case.labels("workflow(type = \"p|\")", ""),
            ["autoresearch", "custom", "playbook"]
        );
        assert!(case.labels("agent(prompt = \"|\")", "").is_empty());
    }

    #[test]
    fn path_arguments_complete_from_the_pack() {
        let case = case();
        let items = case.complete("p = prompt_file(\"prompts/r|\")", "", case.context(), false);
        assert_eq!(labels(&items), ["review.md"]);
        let Some(CompletionTextEdit::Edit(edit)) = &items[0].text_edit else {
            panic!("edit")
        };
        assert_eq!(
            edit.range.start.character,
            "p = prompt_file(\"prompts/".len() as u32,
            "only the last segment is replaced"
        );
        assert_eq!(
            case.labels("load(\"|\")", ""),
            ["lib.star", "prompts/", "skills/", "@crucible//calls"]
        );
        assert_eq!(case.labels("skill(skill = \"skills/|\")", ""), ["triage/"]);
    }

    #[test]
    fn a_load_offers_the_public_names_of_the_module() {
        let case = case();
        assert_eq!(
            case.labels("load(\"lib.star\", \"|\")", ""),
            ["helper", "make"]
        );
        let calls = case.labels("load(\"@crucible//calls\", \"|\")", "");
        assert!(calls.contains(&"gitlab_pipeline".to_owned()), "{calls:?}");
        assert!(calls.contains(&"event".to_owned()), "{calls:?}");
    }

    #[test]
    fn an_imported_constructor_completes_its_arguments() {
        let case = case();
        let labels = case.labels(
            "load(\"@crucible//calls\", gl = \"gitlab_pipeline\")\nt = gl(|)",
            "load(\"@crucible//calls\", gl = \"gitlab_pipeline\")\nt = gl()",
        );
        for argument in ["host", "project", "ref", "outputs"] {
            assert!(
                labels.iter().any(|l| l.starts_with(argument)),
                "{argument}: {labels:?}"
            );
        }
    }

    #[test]
    fn param_names_come_from_the_entry() {
        let case = case();
        let source = "params = {\"repo\": {\"type\": \"string\", \"required\": True, \"doc\": \"Where.\"}}\n";
        let mut context = case.context();
        context.params = read_params(source, Path::new("workflow.star"))
            .expect("params")
            .specs()
            .to_vec();
        let items = case.complete("x = param(\"|\")", "", context, false);
        assert_eq!(labels(&items), ["repo"]);
        assert_eq!(items[0].detail.as_deref(), Some("string"));
    }

    #[test]
    fn sandboxes_come_from_the_manifest() {
        let case = case();
        let mut context = case.context();
        context.sandboxes = Some(["go".to_owned(), "rust".to_owned()].into());
        assert_eq!(
            labels(&case.complete("agent(sandbox = \"|\")", "", context, false)),
            ["go", "rust"]
        );
    }

    #[test]
    fn a_params_block_offers_fields_and_types() {
        let case = case();
        assert_eq!(case.labels("params = {\"repo\": {\"|\"}}", ""), FIELDS);
        assert_eq!(
            case.labels("params = {\"repo\": {\"type\": \"|\"}}", ""),
            [
                "string",
                "int",
                "number",
                "bool",
                "list<string>",
                "json",
                "file"
            ]
        );
    }

    #[test]
    fn typed_emits_offer_the_field_types() {
        let case = case();
        let names = case.labels("agent(emits = {\"verdict\": \"|\"})", "");
        assert!(
            names.contains(&"string".to_owned()) && names.contains(&"links".to_owned()),
            "{names:?}"
        );
    }

    #[test]
    fn a_block_variable_offers_the_fields_its_result_emits() {
        let case = case();
        let parsed = "probe = command(name = \"probe\", run = \"true\", emits = {\"advance\": \"boolean\"})\n\
                      screen = block(name = \"screen\", tasks = [probe], result = probe)\n\
                      bare = block(name = \"bare\", tasks = [probe])\n";
        assert_eq!(
            case.labels(&format!("{parsed}x = command(when = screen.|"), parsed),
            ["advance", "optional"]
        );
        assert_eq!(
            case.labels(
                &format!("{parsed}x = command(when = screen.advance.|"),
                parsed
            ),
            ["each", "any_of", "otherwise"]
        );
        assert_eq!(
            case.labels(&format!("{parsed}x = command(when = bare.|"), parsed),
            ["optional"]
        );
    }

    #[test]
    fn a_task_variable_offers_the_fields_it_emits() {
        let case = case();
        let parsed = "review = agent(name = \"review\", prompt = \"p\", emits = {\"verdict\": [\"ok\", \"bad\"], \"links\": \"links\"})\n\
                      gate = route(name = \"gate\", questions = {\"ship\": noul(ask = \"?\")})\n";
        let items = case.complete(
            &format!("{parsed}x = command(name = \"x\", run = \"y\", over = review.|"),
            parsed,
            case.context(),
            false,
        );
        assert_eq!(labels(&items), ["verdict", "links", "optional"]);
        assert_eq!(
            items[0].detail.as_deref(),
            Some("\"ok\" | \"bad\" · emitted by review")
        );
        assert_eq!(
            case.labels(&format!("{parsed}x = agent(when = gate.|"), parsed),
            ["ship", "optional"]
        );
        assert_eq!(
            case.labels(&format!("{parsed}x = agent(when = gate.ship.|"), parsed),
            ["any_of", "otherwise"]
        );
        assert!(
            case.labels(&format!("{parsed}x = agent(when = gate.nope.|"), parsed)
                .is_empty()
        );
        assert_eq!(
            case.labels(
                &format!("{parsed}x = agent(when = review.verdict.|"),
                parsed
            ),
            ["each", "any_of", "otherwise"]
        );
        assert!(
            case.labels(&format!("{parsed}x = agent(when = review.nope.|"), parsed)
                .is_empty()
        );
    }

    #[test]
    fn nothing_is_offered_inside_a_comment() {
        let case = case();
        assert!(case.labels("# agent(|", "").is_empty());
    }

    #[test]
    fn a_local_function_named_like_a_constructor_gets_no_constructor_arguments() {
        let case = case();
        let parsed = "def agent(**kw):\n    return kw\n";
        let names = case.labels(&format!("{parsed}agent(|)"), parsed);
        assert!(!names.contains(&"prompt".to_owned()));
    }

    #[test]
    fn value_methods_complete_only_on_proven_receivers_and_preserve_fields() {
        let case = case();
        let parsed = "read = task.Command(\"read\", run = \"true\", emits = {\"each\": \"list\", \"optional\": \"list\"})\nplain = task.Command(\"plain\", run = \"true\")\nbox = task.Block(\"box\", tasks = [read], exports = {\"items\": read.each})\n";
        let items = case.complete(
            &format!("{parsed}x = read.|"),
            parsed,
            case.context(),
            false,
        );
        assert_eq!(labels(&items), ["each", "optional"]);
        assert!(
            items
                .iter()
                .all(|item| item.kind == Some(CompletionItemKind::FIELD))
        );
        for receiver in ["read.each", "read.optional", "box.items"] {
            assert!(
                case.labels(&format!("{parsed}x = {receiver}.|"), parsed)
                    .contains(&"each".to_owned())
            );
        }
        assert_eq!(
            case.labels(&format!("{parsed}x = plain.|"), parsed),
            ["optional"]
        );
        assert_eq!(
            case.labels(&format!("{parsed}x = read.each.each(|)"), parsed),
            ["max"]
        );
        assert!(
            case.labels(&format!("{parsed}x = unknown.|"), parsed)
                .is_empty()
        );
        let mut context = case.context();
        context.lane = Some(WorkflowType::Autoresearch);
        assert!(
            case.complete(&format!("{parsed}x = plain.|"), parsed, context, false)
                .is_empty()
        );
    }

    #[test]
    fn output_fields_named_after_namespaces_offer_value_methods() {
        let case = case();
        for field in ["task", "route", "pack", "scored", "bound", "workflow"] {
            let parsed = format!(
                "read = task.Command(\"read\", run = \"true\", emits = {{\"{field}\": \"list\"}})\n"
            );
            let names = case.labels(&format!("{parsed}x = read.{field}.|"), &parsed);
            assert_eq!(names, ["each", "any_of", "otherwise"], "{field}");
        }
    }

    #[test]
    fn report_destinations_and_imported_call_helpers_offer_their_surface() {
        let case = case();
        assert_eq!(case.labels("x = report.|", ""), ["Slack"]);
        assert!(case.labels("x = report.Slack(|)", "").is_empty());
        let names = case.labels("load(\"@crucible//calls\", \"|\")", "");
        assert!(names.contains(&"Budget".to_owned()) && names.contains(&"Item".to_owned()));
        let parsed = "load(\"@crucible//calls\", B = \"Budget\", I = \"Item\")\n";
        assert!(case.labels(&format!("{parsed}x = I(|)"), parsed).is_empty());
        assert_eq!(
            case.labels(&format!("{parsed}x = B(|)"), parsed),
            ["cost", "wall_clock"]
        );
        let parsed =
            "report = task.Command(\"r\", run = \"true\", emits = {\"Slack\": \"list\"})\n";
        let items = case.complete(
            &format!("{parsed}x = report.|"),
            parsed,
            case.context(),
            false,
        );
        let slack = items.iter().find(|item| item.label == "Slack").unwrap();
        assert_eq!(slack.kind, Some(CompletionItemKind::FIELD));
    }

    #[test]
    fn edition_three_completion_omits_flat_constructors_and_deprecated_arguments() {
        let case = case();
        let context = || PackContext {
            edition: Some(crucible::manifest::edition::Edition::Three),
            lane: Some(WorkflowType::Playbook),
            ..case.context()
        };
        let names = labels(&case.complete("|", "", context(), false));
        assert!(
            !names
                .iter()
                .any(|name| ["command", "budget", "item", "optional"].contains(&name.as_str())),
            "{names:?}"
        );
        let members = labels(&case.complete("task.|", "", context(), false));
        assert!(members.contains(&"Command".to_owned()));
        assert!(members.contains(&"Optional".to_owned()));
        assert!(members.contains(&"Repeat".to_owned()));
        let arguments = labels(&case.complete("task.Command(|)", "", context(), false));
        assert!(arguments.iter().any(|name| name.starts_with("revise")));
        assert!(
            !arguments
                .iter()
                .any(|name| name.starts_with("max_rounds") || name.starts_with("max_fanout")),
            "{arguments:?}"
        );
    }
}
