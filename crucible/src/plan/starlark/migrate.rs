//! Source-to-source migration for workflow Starlark files.
//!
//! Rewrites deprecated DSL syntax using the compiler's own AST parser and verifies that the
//! migrated source compiles to the exact same canonical IR before any file is modified.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use starlark_syntax::codemap::{Span, Spanned};
use starlark_syntax::syntax::AstModule;
use starlark_syntax::syntax::ast::{
    ArgumentP, AssignTarget, AstArgument, AstAssignTarget, AstExpr, AstLiteral, AstStmt, Expr,
    ParameterP, Stmt,
};
use starlark_syntax::syntax::module::AstModuleFields;

use crate::plan::starlark::{
    compile_source_with, declared_params, dialect, parse_error, placeholder,
};

use crate::plan::starlark::{combinators, namespaces};

const MAX_PASSES: usize = 10_000;

/// Result of migrating one Starlark workflow source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub source: String,
    pub changes: Vec<String>,
}

impl Migration {
    pub fn changed(&self) -> bool {
        !self.changes.is_empty()
    }
}

/// Failure during migration or IR-equivalence verification.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error(transparent)]
    Compile(#[from] crate::plan::starlark::error::CompileError),
    #[error("migration did not converge after {MAX_PASSES} rewrites")]
    DidNotConverge,
    #[error("migrated source compiled to a different workflow graph; refusing to write changes")]
    IrChanged,
}

#[derive(Debug, Clone)]
struct Edit {
    title: String,
    edits: Vec<(Range<usize>, String)>,
}

#[derive(Debug, Clone)]
struct CallArg {
    name: Option<(String, Range<usize>)>,
    value_span: Range<usize>,
    value: AstExpr,
}

#[derive(Debug, Clone)]
struct CallSite {
    callee: String,
    written: String,
    callee_span: Range<usize>,
    span: Span,
    shadowed: std::sync::Arc<BTreeSet<String>>,
    dynamic: bool,
    args: Vec<CallArg>,
}

#[derive(Default)]
struct Collected {
    shadowed: BTreeSet<String>,
    routes: BTreeSet<String>,
    calls: Vec<CallSite>,
}

fn byte_range(span: Span) -> Range<usize> {
    span.begin().get() as usize..span.end().get() as usize
}

fn collect_target(target: &AstAssignTarget, out: &mut Collected) {
    match &target.node {
        AssignTarget::Identifier(name) => {
            out.shadowed.insert(name.node.ident.clone());
        }
        AssignTarget::Tuple(items) => {
            for item in items {
                collect_target(item, out);
            }
        }
        AssignTarget::Index(pair) => {
            collect_expr(&pair.0, out);
            collect_expr(&pair.1, out);
        }
        AssignTarget::Dot(object, _) => collect_expr(object, out),
    }
}

fn collect_parameters(params: &[starlark_syntax::syntax::ast::AstParameter], out: &mut Collected) {
    for parameter in params {
        if let Some(name) = parameter.node.ident() {
            out.shadowed.insert(name.node.ident.clone());
        }
        if let ParameterP::Normal(_, _, Some(default)) = &parameter.node {
            collect_expr(default, out);
        }
    }
}

fn collect_stmt(stmt: &AstStmt, out: &mut Collected) {
    match &stmt.node {
        Stmt::Statements(stmts) => {
            for s in stmts {
                collect_stmt(s, out);
            }
        }
        Stmt::Assign(assign) => {
            collect_target(&assign.lhs, out);
            if let AssignTarget::Identifier(ident) = &assign.lhs.node {
                let name = ident.node.ident.clone();
                out.shadowed.insert(name.clone());
                if let Expr::Call(callee, _) = &assign.rhs.node
                    && let Some(func) = namespaces::callee(&callee.node)
                    && namespaces::canonical(&func) == "route"
                {
                    out.routes.insert(name);
                }
            }
            collect_expr(&assign.rhs, out);
        }
        Stmt::AssignModify(target, _, rhs) => {
            collect_target(target, out);
            collect_expr(rhs, out);
        }
        Stmt::Def(def) => {
            out.shadowed.insert(def.name.node.ident.clone());
            collect_parameters(&def.params, out);
            collect_stmt(&def.body, out);
        }
        Stmt::Load(load) => {
            for arg in &load.args {
                out.shadowed.insert(arg.local.node.ident.clone());
            }
        }
        Stmt::If(cond, then_branch) => {
            collect_expr(cond, out);
            collect_stmt(then_branch, out);
        }
        Stmt::IfElse(cond, branches) => {
            collect_expr(cond, out);
            collect_stmt(&branches.0, out);
            collect_stmt(&branches.1, out);
        }
        Stmt::For(for_stmt) => {
            collect_target(&for_stmt.var, out);
            collect_expr(&for_stmt.over, out);
            collect_stmt(&for_stmt.body, out);
        }
        Stmt::Return(Some(expr)) | Stmt::Expression(expr) => collect_expr(expr, out),
        Stmt::Return(None) | Stmt::Break | Stmt::Continue | Stmt::Pass => {}
    }
}

fn collect_expr(expr: &AstExpr, out: &mut Collected) {
    match &expr.node {
        Expr::Call(callee, args) => {
            if let Some(name) = namespaces::callee(&callee.node) {
                let call_args = args.args.iter().filter_map(extract_arg).collect::<Vec<_>>();
                out.calls.push(CallSite {
                    callee: namespaces::canonical(&name).to_owned(),
                    written: name,
                    callee_span: byte_range(callee.span),
                    span: callee.span,
                    shadowed: Default::default(),
                    dynamic: args
                        .args
                        .iter()
                        .any(|arg| matches!(arg.node, ArgumentP::Args(_) | ArgumentP::KwArgs(_))),
                    args: call_args,
                });
            }
            collect_expr(callee, out);
            for arg in &args.args {
                match &arg.node {
                    ArgumentP::Positional(v)
                    | ArgumentP::Named(_, v)
                    | ArgumentP::Args(v)
                    | ArgumentP::KwArgs(v) => collect_expr(v, out),
                }
            }
        }
        Expr::List(items) | Expr::Tuple(items) => {
            for item in items {
                collect_expr(item, out);
            }
        }
        Expr::Dict(entries) => {
            for (k, v) in entries {
                collect_expr(k, out);
                collect_expr(v, out);
            }
        }
        Expr::Dot(obj, _) => collect_expr(obj, out),
        Expr::Index(pair) => {
            collect_expr(&pair.0, out);
            collect_expr(&pair.1, out);
        }
        Expr::If(triple) => {
            collect_expr(&triple.0, out);
            collect_expr(&triple.1, out);
            collect_expr(&triple.2, out);
        }
        Expr::Op(lhs, _, rhs) => {
            collect_expr(lhs, out);
            collect_expr(rhs, out);
        }
        Expr::Not(inner) | Expr::Minus(inner) | Expr::Plus(inner) | Expr::BitNot(inner) => {
            collect_expr(inner, out);
        }
        Expr::Lambda(lambda) => {
            collect_parameters(&lambda.params, out);
            collect_expr(&lambda.body, out);
        }
        Expr::ListComprehension(body, first, rest) => {
            collect_expr(body, out);
            collect_target(&first.var, out);
            collect_expr(&first.over, out);
            for clause in rest {
                match clause {
                    starlark_syntax::syntax::ast::ClauseP::For(f) => {
                        collect_target(&f.var, out);
                        collect_expr(&f.over, out);
                    }
                    starlark_syntax::syntax::ast::ClauseP::If(c) => collect_expr(c, out),
                }
            }
        }
        Expr::DictComprehension(kv, first, rest) => {
            collect_expr(&kv.0, out);
            collect_expr(&kv.1, out);
            collect_target(&first.var, out);
            collect_expr(&first.over, out);
            for clause in rest {
                match clause {
                    starlark_syntax::syntax::ast::ClauseP::For(f) => {
                        collect_target(&f.var, out);
                        collect_expr(&f.over, out);
                    }
                    starlark_syntax::syntax::ast::ClauseP::If(c) => collect_expr(c, out),
                }
            }
        }
        Expr::Slice(obj, start, stop, step) => {
            collect_expr(obj, out);
            if let Some(s) = start {
                collect_expr(s, out);
            }
            if let Some(s) = stop {
                collect_expr(s, out);
            }
            if let Some(s) = step {
                collect_expr(s, out);
            }
        }
        Expr::Index2(triple) => {
            collect_expr(&triple.0, out);
            collect_expr(&triple.1, out);
            collect_expr(&triple.2, out);
        }
        Expr::Identifier(_) | Expr::Literal(_) | Expr::FString(_) => {}
    }
}

fn extract_arg(arg: &AstArgument) -> Option<CallArg> {
    match &arg.node {
        ArgumentP::Positional(value) => Some(CallArg {
            name: None,
            value_span: byte_range(value.span),
            value: value.clone(),
        }),
        ArgumentP::Named(name, value) => Some(CallArg {
            name: Some((name.node.clone(), byte_range(name.span))),
            value_span: byte_range(value.span),
            value: value.clone(),
        }),
        ArgumentP::Args(_) | ArgumentP::KwArgs(_) => None,
    }
}

fn is_dsl_task(name: &str) -> bool {
    matches!(
        name,
        "agent" | "skill" | "command" | "evaluate" | "route" | "call" | "watch"
    )
}

fn is_none_lit(expr: &AstExpr) -> bool {
    matches!(&expr.node, Expr::Identifier(id) if id.node.ident == "None")
}

fn bool_lit(expr: &AstExpr) -> Option<bool> {
    match &expr.node {
        Expr::Identifier(id) if id.node.ident == "True" => Some(true),
        Expr::Identifier(id) if id.node.ident == "False" => Some(false),
        _ => None,
    }
}

fn str_lit(expr: &AstExpr) -> Option<&str> {
    match &expr.node {
        Expr::Literal(AstLiteral::String(s)) => Some(s.node.as_str()),
        _ => None,
    }
}

fn dot_receiver(expr: &AstExpr) -> Option<&str> {
    match &expr.node {
        Expr::Dot(obj, _) => match &obj.node {
            Expr::Identifier(id) => Some(id.node.ident.as_str()),
            _ => dot_receiver(obj),
        },
        _ => None,
    }
}

struct Site<'a> {
    call: &'a CallSite,
    source: &'a str,
    routes: &'a BTreeSet<String>,
    shadowed: &'a BTreeSet<String>,
    facts: &'a combinators::Facts,
}

impl<'a> Site<'a> {
    fn arg(&self, name: &str) -> Option<(usize, &'a CallArg)> {
        self.call
            .args
            .iter()
            .enumerate()
            .find(|(_, arg)| arg.name.as_ref().is_some_and(|(n, _)| n == name))
    }

    fn text(&self, arg: &CallArg) -> &'a str {
        &self.source[arg.value_span.clone()]
    }

    fn start(&self, index: usize) -> usize {
        let arg = &self.call.args[index];
        arg.name
            .as_ref()
            .map_or(arg.value_span.start, |(_, at)| at.start)
    }

    fn end(&self, index: usize) -> usize {
        self.call.args[index].value_span.end
    }

    fn whole(&self, index: usize) -> Range<usize> {
        self.start(index)..self.end(index)
    }

    fn remove_argument(&self, index: usize) -> Vec<(Range<usize>, String)> {
        let mut argument = self.whole(index);
        let comma = match next_token(self.source, argument.end) {
            Some((at, ',')) => Some(at),
            _ if index > 0 => next_token(self.source, self.end(index - 1))
                .filter(|(_, token)| *token == ',')
                .map(|(at, _)| at),
            _ => None,
        };
        let mut edits = Vec::new();
        if let Some(comma) = comma {
            if comma >= argument.end && self.source[argument.end..comma].trim().is_empty() {
                argument.end = comma + 1;
            } else {
                edits.push((comma..comma + 1, String::new()));
            }
        }
        let whitespace = self.source[argument.end..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .map(char::len_utf8)
            .sum::<usize>();
        argument.end += whitespace;
        let line_start = self.source[..argument.start]
            .rfind('\n')
            .map_or(0, |at| at + 1);
        if self.source[line_start..argument.start].trim().is_empty() {
            if self.source[argument.end..].starts_with("\r\n") {
                argument.start = line_start;
                argument.end += 2;
            } else if self.source[argument.end..].starts_with('\n') {
                argument.start = line_start;
                argument.end += 1;
            }
        }
        let comments = self.source[argument.clone()]
            .split_inclusive('\n')
            .filter_map(|line| line.find('#').map(|at| &line[at..]))
            .collect::<String>();
        edits.push((argument, comments));
        edits
    }

    fn removal(&self, mut removed: Vec<usize>) -> Vec<(Range<usize>, String)> {
        removed.sort_unstable();
        let mut edits = Vec::new();
        let mut run = removed.into_iter().peekable();
        while let Some(first) = run.next() {
            let mut last = first;
            while run.peek() == Some(&(last + 1)) {
                last += 1;
                run.next();
            }
            let range = if last + 1 < self.call.args.len() {
                self.start(first)..self.start(last + 1)
            } else if first > 0 {
                self.end(first - 1)..self.end(last)
            } else {
                self.start(first)..self.end(last)
            };
            edits.push((range, String::new()));
        }
        edits
    }

    fn rewrite(&self, title: &str, replaced: (Range<usize>, String), removed: Vec<usize>) -> Edit {
        let mut edits = vec![replaced];
        edits.extend(self.removal(removed));
        Edit {
            title: title.to_owned(),
            edits,
        }
    }

    fn next_edit(&self) -> Option<Edit> {
        self.fanout()
            .or_else(|| self.revise())
            .or_else(|| self.bound())
            .or_else(|| self.when())
            .or_else(|| self.decider())
            .or_else(|| self.implied_dep())
    }

    fn fanout(&self) -> Option<Edit> {
        let (_, over) = self.arg("over")?;
        let (width_at, width) = self.arg("max_fanout")?;
        if matches!(over.value.node, Expr::Call(..)) {
            return None;
        }
        let value = format!("each({}, max = {})", self.text(over), self.text(width));
        Some(self.rewrite(
            "over = each(..., max = N)",
            (over.value_span.clone(), value),
            vec![width_at],
        ))
    }

    fn revise(&self) -> Option<Edit> {
        let (_, tasks) = self.arg("revise")?;
        let (rounds_at, rounds) = self.arg("max_rounds")?;
        if matches!(tasks.value.node, Expr::Call(..)) {
            return None;
        }
        let value = format!(
            "send_back({}, rounds = {})",
            self.text(tasks),
            self.text(rounds)
        );
        Some(self.rewrite(
            "revise = send_back(..., rounds = N)",
            (tasks.value_span.clone(), value),
            vec![rounds_at],
        ))
    }

    fn bound(&self) -> Option<Edit> {
        if self.call.callee != "evaluate" {
            return None;
        }
        let (_, threshold) = self.arg("threshold")?;
        let (direction_at, direction) = self.arg("direction")?;
        let function = match str_lit(&direction.value)? {
            "higher" => "at_least",
            "lower" => "at_most",
            _ => return None,
        };
        if matches!(threshold.value.node, Expr::Call(..)) {
            return None;
        }
        let value = format!("{function}({})", self.text(threshold));
        Some(self.rewrite(
            &format!("threshold = {function}(n)"),
            (threshold.value_span.clone(), value),
            vec![direction_at],
        ))
    }

    fn when(&self) -> Option<Edit> {
        let (_, when) = self.arg("when")?;
        if matches!(when.value.node, Expr::Call(..)) {
            return None;
        }
        if let Some((at, otherwise)) = self.arg("otherwise")
            && bool_lit(&otherwise.value) == Some(true)
            && self.arg("answers").is_none()
        {
            let value = format!("{}.otherwise()", self.text(when));
            return Some(self.rewrite(
                "when = question.otherwise()",
                (when.value_span.clone(), value),
                vec![at],
            ));
        }
        let (at, answers) = self.arg("answers")?;
        let labels = match &answers.value.node {
            Expr::Literal(AstLiteral::String(_)) => self.text(answers).to_owned(),
            Expr::List(items) => {
                let first = byte_range(items.first()?.span).start;
                let last = byte_range(items.last()?.span).end;
                self.source[first..last].to_owned()
            }
            _ => return None,
        };
        let mut removed = vec![at];
        removed.extend(self.arg("otherwise").map(|(i, _)| i));
        let value = format!("{}.any_of({labels})", self.text(when));
        Some(self.rewrite(
            "when = question.any_of(...)",
            (when.value_span.clone(), value),
            removed,
        ))
    }

    fn decider(&self) -> Option<Edit> {
        if self.call.callee != "route" || self.arg("decider").is_some() {
            return None;
        }
        let set = |name: &str| self.arg(name).filter(|(_, arg)| !is_none_lit(&arg.value));
        let human = set("human").filter(|(_, arg)| bool_lit(&arg.value) == Some(true));
        match (set("min_confidence"), set("source"), human) {
            (Some((at, confidence)), None, None) => {
                let files = set("files");
                let mut value =
                    format!("decider = model(min_confidence = {}", self.text(confidence));
                if let Some((_, files)) = files {
                    value.push_str(&format!(", files = {}", self.text(files)));
                }
                value.push(')');
                let removed: Vec<usize> = files.iter().map(|(i, _)| *i).collect();
                Some(self.rewrite("decider = model(...)", (self.whole(at), value), removed))
            }
            (None, Some((at, task)), None) => Some(self.rewrite(
                "decider = output(task)",
                (
                    self.whole(at),
                    format!("decider = output({})", self.text(task)),
                ),
                Vec::new(),
            )),
            (None, None, Some((at, _))) => {
                let knobs: Vec<(usize, String)> = ["review", "timeout"]
                    .into_iter()
                    .filter_map(|name| {
                        let (i, arg) = set(name)?;
                        Some((i, format!("{name} = {}", self.text(arg))))
                    })
                    .collect();
                let inner: Vec<&str> = knobs.iter().map(|(_, t)| t.as_str()).collect();
                let removed: Vec<usize> = knobs.iter().map(|(i, _)| *i).collect();
                Some(self.rewrite(
                    "decider = human(...)",
                    (
                        self.whole(at),
                        format!("decider = human({})", inner.join(", ")),
                    ),
                    removed,
                ))
            }
            _ => None,
        }
    }

    fn implied_names(&self) -> Vec<(String, &'static str)> {
        let mut implied = Vec::new();
        if let Some((_, over)) = self.arg("over") {
            let target = match &over.value.node {
                Expr::Call(callee, _)
                    if combinators::path(&callee.node).is_some_and(|path| {
                        self.facts.method(&path, None) == Some(combinators::Method::Each)
                    }) =>
                {
                    match &callee.node {
                        Expr::Dot(receiver, _) => Some(receiver.as_ref()),
                        _ => None,
                    }
                }
                Expr::Call(callee, args) if matches!(&callee.node, Expr::Identifier(id) if id.node.ident == "each") => {
                    args.args.iter().find_map(|a| match &a.node {
                        ArgumentP::Positional(v) => Some(v),
                        ArgumentP::Named(k, v) if k.node == "list" => Some(v),
                        _ => None,
                    })
                }
                _ => Some(&over.value),
            };
            if let Some(name) = target.and_then(dot_receiver) {
                implied.push((name.to_owned(), "over"));
            }
        }
        if let Some((_, keyed)) = self.arg("keyed")
            && let Expr::List(items) = &keyed.value.node
        {
            for item in items {
                if let Some(name) = dot_receiver(item) {
                    implied.push((name.to_owned(), "keyed"));
                }
            }
        }
        if let Some((_, when)) = self.arg("when") {
            let subject = match &when.value.node {
                Expr::Call(callee, _) => callee.as_ref(),
                _ => &when.value,
            };
            if let Some(name) = dot_receiver(subject)
                && self.routes.contains(name)
            {
                implied.push((name.to_owned(), "when"));
            }
        }
        if let Some((_, decider)) = self.arg("decider")
            && let Expr::Call(callee, args) = &decider.value.node
            && let Some(name) = namespaces::callee(&callee.node)
            && namespaces::canonical(&name) == "output"
            && !self.shadowed.contains(namespaces::root(&name))
        {
            let task_expr = args.args.iter().find_map(|a| match &a.node {
                ArgumentP::Positional(v) => Some(v),
                ArgumentP::Named(k, v) if k.node == "task" => Some(v),
                _ => None,
            });
            if let Some(Spanned {
                node: Expr::Identifier(id),
                ..
            }) = task_expr
            {
                implied.push((id.node.ident.clone(), "decider"));
            }
        }
        if let Some((_, questions)) = self.arg("questions")
            && let Expr::Dict(entries) = &questions.value.node
        {
            for (_, q) in entries {
                if let Expr::Call(callee, args) = &q.node
                    && let Some(name) = namespaces::callee(&callee.node)
                    && !self.shadowed.contains(namespaces::root(&name))
                {
                    let key = match namespaces::canonical(&name) {
                        "choice" => "options",
                        "pick" => "source",
                        _ => continue,
                    };
                    for a in &args.args {
                        if let ArgumentP::Named(k, v) = &a.node
                            && k.node == key
                            && let Some(name) = dot_receiver(v)
                        {
                            implied.push((name.to_owned(), "questions"));
                        }
                    }
                }
            }
        }
        implied
    }

    fn implied_dep(&self) -> Option<Edit> {
        let (dep_idx, deps) = self.arg("depends_on")?;
        let Expr::List(entries) = &deps.value.node else {
            return None;
        };
        let implied = self.implied_names();
        for (pos, entry) in entries.iter().enumerate() {
            let Expr::Identifier(ident) = &entry.node else {
                continue;
            };
            let name = ident.node.ident.as_str();
            let Some((_, by)) = implied.iter().find(|(n, _)| n == name) else {
                continue;
            };
            let span = byte_range(entry.span);
            let edits = if entries.len() == 1 {
                self.removal(vec![dep_idx])
            } else if pos + 1 < entries.len() {
                vec![(
                    span.start..byte_range(entries[pos + 1].span).start,
                    String::new(),
                )]
            } else {
                vec![(
                    byte_range(entries[pos - 1].span).end..span.end,
                    String::new(),
                )]
            };
            return Some(Edit {
                title: format!("remove `{name}` from `depends_on` (`{by}` already implies it)"),
                edits,
            });
        }
        None
    }
}

fn next_token(source: &str, start: usize) -> Option<(usize, char)> {
    let mut comment = false;
    for (offset, character) in source[start..].char_indices() {
        if character == '\n' {
            comment = false;
        } else if character == '#' {
            comment = true;
        } else if !comment && !character.is_whitespace() {
            return Some((start + offset, character));
        }
    }
    None
}

fn apply_edit(source: &str, edit: &Edit) -> String {
    let mut edits = edit.edits.clone();
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut out = source.to_owned();
    for (range, text) in edits {
        out.replace_range(range, &text);
    }
    out
}

fn next_edit(source: &str, filename: &Path) -> Result<Option<Edit>, MigrateError> {
    let module = AstModule::parse(
        &filename.display().to_string(),
        source.to_owned(),
        &dialect(),
    )
    .map_err(parse_error)?;
    let facts = combinators::Facts::build(&module);
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(&module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    for call in &collected.calls {
        if !is_dsl_task(&call.callee) || call.shadowed.contains(namespaces::root(&call.written)) {
            continue;
        }
        let site = Site {
            call,
            source,
            routes: &collected.routes,
            shadowed: &call.shadowed,
            facts: &facts,
        };
        if let Some(edit) = site.next_edit() {
            return Ok(Some(edit));
        }
    }
    Ok(None)
}

pub fn migrate_source(source: &str, filename: &Path) -> Result<Migration, MigrateError> {
    let mut current = source.to_owned();
    let mut changes = Vec::new();
    for _ in 0..MAX_PASSES {
        let Some(edit) = next_edit(&current, filename)? else {
            return Ok(Migration {
                source: current,
                changes,
            });
        };
        current = apply_edit(&current, &edit);
        changes.push(edit.title);
    }
    Err(MigrateError::DidNotConverge)
}

pub(crate) fn probe_params(source: &str, filename: &Path) -> BTreeMap<String, String> {
    let Ok(schema) = declared_params(source, filename) else {
        return BTreeMap::new();
    };
    let Some(properties) = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
    else {
        return BTreeMap::new();
    };
    let required: BTreeSet<&str> = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let mut bound = BTreeMap::new();
    for (name, prop) in properties {
        if !required.contains(name.as_str()) {
            continue;
        }
        if let Some(value) = placeholder::placeholder(name, prop) {
            bound.insert(name.clone(), value);
        }
    }
    bound
}

pub fn migrate_namespaced(source: &str, filename: &Path) -> Result<Migration, MigrateError> {
    let mut migration = migrate_source(source, filename)?;
    let module = AstModule::parse(
        &filename.display().to_string(),
        migration.source.clone(),
        &dialect(),
    )
    .map_err(parse_error)?;
    let facts = combinators::Facts::build(&module);
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(&module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    let mut edits = Vec::new();
    for call in &collected.calls {
        if call.written != call.callee || call.shadowed.contains(&call.callee) {
            continue;
        }
        let site = Site {
            call,
            source: &migration.source,
            routes: &collected.routes,
            shadowed: &call.shadowed,
            facts: &facts,
        };
        let workflow_type = if call.callee == "workflow" {
            if call.dynamic {
                continue;
            }
            let lane = match site.arg("type") {
                Some((_, argument)) => {
                    str_lit(&argument.value).and_then(crate::plan::workflow::WorkflowType::parse)
                }
                None => Some(crate::plan::workflow::WorkflowType::Autoresearch),
            };
            let Some(lane) = lane else {
                continue;
            };
            Some(lane)
        } else {
            None
        };
        let Some(alias) = namespaces::ALIASES.iter().find(|alias| {
            alias.name != call.written
                && !["task.Optional", "task.Each"].contains(&alias.name)
                && alias.target.function() == call.callee
                && alias.target.workflow_type() == workflow_type
        }) else {
            continue;
        };
        if call.shadowed.contains(alias.namespace) {
            continue;
        }
        if workflow_type.is_some()
            && let Some((index, _)) = site.arg("type")
        {
            edits.extend(site.remove_argument(index));
        }
        edits.push((call.callee_span.clone(), alias.name.to_owned()));
        migration
            .changes
            .push(format!("{}() → {}()", call.callee, alias.name));
    }
    migration.source = apply_edit(
        &migration.source,
        &Edit {
            title: String::new(),
            edits,
        },
    );
    migrate_surface(migrate_methods(migration, filename)?, filename)
}

pub fn migrate_edition_three(source: &str, filename: &Path) -> Result<Migration, MigrateError> {
    if source.len() > crate::plan::starlark::error::MAX_SOURCE_BYTES {
        return Err(crate::plan::starlark::error::CompileError::SourceTooLarge {
            bytes: source.len(),
        }
        .into());
    }
    crate::plan::starlark::reject_deep_nesting(source, filename)?;
    let mut migration = migrate_namespaced(source, filename)?;
    let module = AstModule::parse(
        &filename.display().to_string(),
        migration.source.clone(),
        &dialect(),
    )
    .map_err(parse_error)?;
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(&module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    let mut edits = Vec::new();
    for (flat, qualified) in [("optional", "task.Optional"), ("each", "task.Each")] {
        for call in &collected.calls {
            if call.written == flat
                && !call.shadowed.contains(flat)
                && !call.shadowed.contains("task")
            {
                edits.push((call.callee_span.clone(), qualified.to_owned()));
                migration
                    .changes
                    .push(format!("{flat}(...) → {qualified}(...)"));
            }
        }
    }
    migration.source = apply_edit(
        &migration.source,
        &Edit {
            title: String::new(),
            edits,
        },
    );
    Ok(migration)
}

fn source_span(range: &Range<usize>) -> Result<Span, crate::plan::starlark::error::CompileError> {
    let pos = |offset| {
        u32::try_from(offset)
            .map(starlark_syntax::codemap::Pos::new)
            .map_err(
                |_| crate::plan::starlark::error::CompileError::SourceTooLarge { bytes: offset },
            )
    };
    Ok(Span::new(pos(range.start)?, pos(range.end)?))
}

pub(crate) fn validate_migration_arguments(
    module: &AstModule,
) -> Result<(), crate::plan::starlark::error::CompileError> {
    use crate::plan::starlark::error::CompileError;
    use starlark_syntax::syntax::ast::AstNoPayload;
    use starlark_syntax::syntax::uniplate::Visit;
    fn visit<'a>(
        node: Visit<'a, AstNoPayload>,
        module: &AstModule,
        collected: &Collected,
        bindings: &crate::plan::starlark::bindings::Bindings,
        error: &mut Option<CompileError>,
    ) {
        if error.is_some() {
            return;
        }
        if let Visit::Expr(expression) = &node {
            let refusal = match &expression.node {
                Expr::Call(function, args)
                    if args.args.iter().any(|arg| {
                        matches!(arg.node, ArgumentP::Args(_) | ArgumentP::KwArgs(_))
                    }) =>
                {
                    Some((
                        function.span,
                        namespaces::callee(&function.node)
                            .unwrap_or_else(|| "indirect call".to_owned()),
                        "expand its argument spreads explicitly",
                    ))
                }
                _ => namespaces::callee(&expression.node)
                    .filter(|name| {
                        !bindings
                            .at(expression.span)
                            .contains(namespaces::root(name))
                            && (namespaces::ALIASES.iter().any(|alias| alias.name == name)
                                || [
                                    "task", "pack", "scored", "bound", "route", "report",
                                    "workflow",
                                ]
                                .contains(&name.as_str()))
                            && !collected.calls.iter().any(|call| {
                                call.callee_span == byte_range(expression.span)
                                    || (call.callee_span.start == byte_range(expression.span).start
                                        && call.callee_span.end > byte_range(expression.span).end
                                        && call.written.starts_with(&format!("{name}."))
                                        && namespaces::ALIASES
                                            .iter()
                                            .any(|alias| alias.name == call.written))
                            })
                    })
                    .map(|name| {
                        (
                            expression.span,
                            name,
                            "call the constructor directly instead of passing or aliasing it",
                        )
                    }),
            };
            if let Some((at, function, replacement)) = refusal {
                *error = Some(CompileError::At {
                    at: module.codemap().file_span(at),
                    inner: Box::new(CompileError::EditionMigrationDynamic {
                        function,
                        replacement,
                    }),
                });
                return;
            }
        }
        node.visit_children(|child| visit(child, module, collected, bindings, error));
    }
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    for call in &collected.calls {
        if call.callee == "report" && !call.shadowed.contains(namespaces::root(&call.written)) {
            for argument in &call.args {
                if let Some((name, range)) = &argument.name
                    && name == "destination"
                    && !(matches!(&argument.value.node, Expr::Call(function, _) if namespaces::callee(&function.node).as_deref() == Some("report.Slack"))
                        && !call.shadowed.contains("report"))
                {
                    return Err(CompileError::At {
                        at: module.codemap().file_span(source_span(range)?),
                        inner: Box::new(CompileError::EditionMigrationDynamic {
                            function: call.written.clone(),
                            replacement: "use report.Slack() directly for its destination",
                        }),
                    });
                }
            }
        }
    }
    let mut error = None;
    visit(
        Visit::Stmt(module.statement()),
        module,
        &collected,
        &bindings,
        &mut error,
    );
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub(crate) fn validate_edition_three(
    module: &AstModule,
    lane: crate::plan::workflow::WorkflowType,
) -> Result<(), crate::plan::starlark::error::CompileError> {
    use crate::plan::starlark::error::CompileError;
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    for call in &collected.calls {
        if call.shadowed.contains(namespaces::root(&call.written)) {
            continue;
        }
        let error = if call.written == call.callee {
            namespaces::modern_name(&call.written, lane)
                .filter(|replacement| *replacement != call.written)
                .map(|replacement| CompileError::EditionSyntax {
                    syntax: call.written.clone(),
                    replacement: namespaces::modern_replacement(replacement),
                })
        } else {
            None
        };
        if let Some(error) = error {
            return Err(CompileError::At {
                at: module.codemap().file_span(source_span(&call.callee_span)?),
                inner: Box::new(error),
            });
        }
        if !namespaces::ALIASES
            .iter()
            .any(|alias| alias.name == call.written)
        {
            continue;
        }
        for argument in &call.args {
            let Some((name, range)) = &argument.name else {
                continue;
            };
            let replacement = crate::plan::starlark::state::replacement(&call.callee, name)
                .map(|(_, replacement)| replacement)
                .or_else(|| {
                    (call.callee == "report"
                        && name == "destination"
                        && matches!(argument.value.node, Expr::Dict(_)))
                    .then_some("destination = report.Slack()")
                });
            if let Some(replacement) = replacement {
                return Err(CompileError::At {
                    at: module.codemap().file_span(source_span(range)?),
                    inner: Box::new(CompileError::EditionArgument {
                        function: call.callee.clone(),
                        argument: name.clone(),
                        replacement: namespaces::modern_replacement(replacement),
                    }),
                });
            }
        }
    }
    Ok(())
}

fn migrate_surface(mut migration: Migration, filename: &Path) -> Result<Migration, MigrateError> {
    let module = AstModule::parse(
        &filename.display().to_string(),
        migration.source.clone(),
        &dialect(),
    )
    .map_err(parse_error)?;
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(&module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    let mut edits = Vec::new();
    {
        for call in &collected.calls {
            if call.callee != "report"
                || call.shadowed.contains("report")
                || call.dynamic
                || call.shadowed.contains(namespaces::root(&call.written))
            {
                continue;
            }
            let Some(argument) = call.args.iter().find(|arg| {
                arg.name
                    .as_ref()
                    .is_some_and(|(name, _)| name == "destination")
            }) else {
                continue;
            };
            let Expr::Dict(entries) = &argument.value.node else {
                continue;
            };
            if entries.len() != 1
                || str_lit(&entries[0].0) != Some("kind")
                || str_lit(&entries[0].1) != Some("slack")
            {
                continue;
            }
            let span = byte_range(argument.value.span);
            if migration.source[span.clone()].contains('#') {
                continue;
            }
            edits.push((span, "report.Slack()".to_owned()));
            migration
                .changes
                .push("Slack destination dictionary → report.Slack()".to_owned());
        }
    }
    let mut imports = Vec::new();
    for helper in namespaces::CALL_HELPERS {
        let function = helper.target.function();
        let calls: Vec<_> = collected
            .calls
            .iter()
            .filter(|call| call.written == function && !call.shadowed.contains(function))
            .collect();
        if calls.is_empty() {
            continue;
        }
        let mut name = helper.member.to_owned();
        for suffix in 0..=collected.shadowed.len() {
            if !collected.shadowed.contains(&name) {
                break;
            }
            name = format!("_crucible_{}{suffix}", helper.member);
        }
        imports.push(if name == helper.member {
            format!("{:?}", helper.member)
        } else {
            format!("{name} = {:?}", helper.member)
        });
        for call in calls {
            edits.push((call.callee_span.clone(), name.clone()));
        }
        migration
            .changes
            .push(format!("{function}() → {name}() from @crucible//calls"));
    }
    if !imports.is_empty() {
        let statements = match &module.statement().node {
            Stmt::Statements(items) => items.as_slice(),
            _ => std::slice::from_ref(module.statement()),
        };
        let mut at = statements
            .first()
            .map_or(0, |stmt| byte_range(stmt.span).start);
        if let Some(first) = statements.first()
            && matches!(&first.node, Stmt::Expression(expr) if matches!(&expr.node, Expr::Literal(AstLiteral::String(_))))
        {
            at = statements
                .get(1)
                .map_or(migration.source.len(), |stmt| byte_range(stmt.span).start);
        }
        let prefix = if at > 0 && !migration.source[..at].ends_with('\n') {
            "\n"
        } else {
            ""
        };
        edits.push((
            at..at,
            format!(
                "{prefix}load(\"@crucible//calls\", {})\n",
                imports.join(", ")
            ),
        ));
    }
    migration.source = apply_edit(
        &migration.source,
        &Edit {
            title: String::new(),
            edits,
        },
    );
    Ok(migration)
}

fn migrate_methods(mut migration: Migration, filename: &Path) -> Result<Migration, MigrateError> {
    let module = AstModule::parse(
        &filename.display().to_string(),
        migration.source.clone(),
        &dialect(),
    )
    .map_err(parse_error)?;
    let facts = combinators::Facts::build(&module);
    let mut collected = Collected::default();
    collect_stmt(module.statement(), &mut collected);
    let bindings = crate::plan::starlark::bindings::Bindings::build(&module);
    for call in &mut collected.calls {
        call.shadowed = bindings.at(call.span);
    }
    let mut edits = Vec::new();
    for call in &collected.calls {
        let Some(method) = combinators::Method::named(&call.written) else {
            continue;
        };
        if call.dynamic || call.shadowed.contains(&call.written) {
            continue;
        }
        let receiver =
            call.args
                .iter()
                .enumerate()
                .find(|(_, argument)| match (&argument.name, method) {
                    (None, _) => true,
                    (Some((name, _)), combinators::Method::Each) => name == "list",
                    _ => false,
                });
        let Some((index, receiver)) = receiver else {
            continue;
        };
        let Some(path) = combinators::path(&receiver.value.node) else {
            continue;
        };
        if facts.method(&format!("{path}.{}", method.name()), None) != Some(method) {
            continue;
        }
        let site = Site {
            call,
            source: &migration.source,
            routes: &collected.routes,
            shadowed: &call.shadowed,
            facts: &facts,
        };
        if site.text(receiver).contains(['#', '\n', '\r']) {
            continue;
        }
        edits.push((
            call.callee_span.clone(),
            format!("{path}.{}", method.name()),
        ));
        edits.extend(site.remove_argument(index));
        migration
            .changes
            .push(format!("{}() → .{}()", method.name(), method.name()));
    }
    migration.source = apply_edit(
        &migration.source,
        &Edit {
            title: String::new(),
            edits,
        },
    );
    Ok(migration)
}

pub fn migrate_namespaced_and_verify(
    source: &str,
    filename: &Path,
    pack_dir: &Path,
) -> Result<Migration, MigrateError> {
    let migration = migrate_namespaced(source, filename)?;
    verify(source, filename, pack_dir, migration)
}

pub fn migrate_and_verify(
    source: &str,
    filename: &Path,
    pack_dir: &Path,
) -> Result<Migration, MigrateError> {
    let migration = migrate_source(source, filename)?;
    verify(source, filename, pack_dir, migration)
}

fn verify(
    source: &str,
    filename: &Path,
    pack_dir: &Path,
    migration: Migration,
) -> Result<Migration, MigrateError> {
    if !migration.changed() {
        return Ok(migration);
    }
    let supplied = probe_params(source, filename);
    let before = compile_source_with(source, filename, pack_dir, &supplied)?;
    let after = compile_source_with(&migration.source, filename, pack_dir, &supplied)?;
    if before.canonical_json != after.canonical_json {
        return Err(MigrateError::IrChanged);
    }
    Ok(migration)
}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::migrate::{migrate_namespaced, migrate_namespaced_and_verify};
    use std::path::Path;

    use crate::plan::starlark::migrate::{MigrateError, migrate_and_verify, migrate_source};

    const DEPRECATED: &str = r#"scan = command(name = "scan", run = "true", emits = {"items": "list", "q": "boolean"})
author = agent(name = "author", prompt = "p")
gate = route(
    name = "gate",
    min_confidence = 0.8,
    files = [],
    depends_on = [scan],
    questions = {
        "area": choice(ask = "which?", options = ["x", "y", "z"]),
        "go": noul(ask = "go?", drop = ["no", "uncertain"]),
    },
)
a = command(name = "a", run = "true", depends_on = [gate], when = gate.area, answers = ["x", "y"])
b = command(
    name = "b",
    run = "true",
    depends_on = [gate],
    when = gate.area,
    otherwise = True,
)
c = command(name = "c", run = "true", depends_on = [gate], when = gate.go, answers = "yes")
fan = command(name = "fan", run = "true", max_fanout = 4, depends_on = [scan], over = scan.items)
review = evaluate(name = "review", run = "true", depends_on = [author], threshold = 1, direction = "higher", revise = author, max_rounds = 3)
ask = route(name = "ask", human = True, review = "review.md", timeout = "1h", depends_on = [scan], questions = {"ok": noul(ask = "ok?")})
src = route(name = "src", source = scan, depends_on = [scan], questions = {"q": noul(ask = "q?")})
workflow(type = "playbook", tasks = [scan, author, gate, a, b, c, fan, review, ask, src])
"#;

    const EXPECTED: &str = r#"scan = command(name = "scan", run = "true", emits = {"items": "list", "q": "boolean"})
author = agent(name = "author", prompt = "p")
gate = route(
    name = "gate",
    decider = model(min_confidence = 0.8, files = []),
    depends_on = [scan],
    questions = {
        "area": choice(ask = "which?", options = ["x", "y", "z"]),
        "go": noul(ask = "go?", drop = ["no", "uncertain"]),
    },
)
a = command(name = "a", run = "true", when = gate.area.any_of("x", "y"))
b = command(
    name = "b",
    run = "true",
    when = gate.area.otherwise(),
)
c = command(name = "c", run = "true", when = gate.go.any_of("yes"))
fan = command(name = "fan", run = "true", over = each(scan.items, max = 4))
review = evaluate(name = "review", run = "true", depends_on = [author], threshold = at_least(1), revise = send_back(author, rounds = 3))
ask = route(name = "ask", decider = human(review = "review.md", timeout = "1h"), depends_on = [scan], questions = {"ok": noul(ask = "ok?")})
src = route(name = "src", decider = output(scan), questions = {"q": noul(ask = "q?")})
workflow(type = "playbook", tasks = [scan, author, gate, a, b, c, fan, review, ask, src])
"#;

    #[test]
    fn namespace_migration_covers_library_constructors_without_guessing_a_lane() {
        let source = "def build(src):\n    gate = route(\"gate\", decider = output(src))\n    job = call(\"job\", target = target)\n    observed = watch(\"observed\", target = target)\n    step = command(\"step\", run = \"true\")\n    return block(\"unit\", tasks = [gate, job, observed, step], loop = loop(again = gate.ok))\n";
        for suffix in ["", "workflow(type = lane, tasks = [])\n"] {
            let source = format!("{source}{suffix}");
            let result = crate::plan::starlark::migrate::migrate_namespaced(
                &source,
                Path::new("helpers.star"),
            )
            .unwrap();
            for member in ["Route", "Call", "Watch", "Command", "Block", "Loop"] {
                assert!(
                    result.source.contains(&format!("task.{member}(")),
                    "{}",
                    result.source
                );
            }
            assert!(
                !crate::plan::starlark::migrate::migrate_namespaced(
                    &result.source,
                    Path::new("helpers.star")
                )
                .unwrap()
                .changed()
            );
        }
    }

    #[test]
    fn namespace_migration_visits_assignment_target_expressions() {
        let source = "params = {\"key\": {\"type\": \"string\", \"default\": \"x\"}}\nitems = {}\nitems[param(\"key\")] = command(\"c\", run = \"true\")\nworkflow(type = \"playbook\", tasks = [items[param(\"key\")]])\n";
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let result = crate::plan::starlark::migrate::migrate_namespaced_and_verify(
            source,
            &file,
            dir.path(),
        )
        .unwrap();
        assert_eq!(result.source.matches("pack.param(").count(), 2);
        for source in [
            "items[param(\"key\")] += 1\n",
            "items[param(\"key\")].field = 1\n",
        ] {
            let result = crate::plan::starlark::migrate::migrate_namespaced(source, &file).unwrap();
            assert!(result.source.contains("pack.param("), "{}", result.source);
        }
    }

    #[test]
    fn migrates_deprecated_arguments_and_verifies_identical_ir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("review.md"), "launch?\n").unwrap();
        let file = dir.path().join("workflow.star");
        let result = migrate_and_verify(DEPRECATED, &file, dir.path()).unwrap();
        assert_eq!(result.source, EXPECTED);
        assert!(!result.changes.is_empty());

        let second = migrate_and_verify(&result.source, &file, dir.path()).unwrap();
        assert!(!second.changed());
        assert_eq!(second.source, EXPECTED);
    }

    #[test]
    fn migrates_parameterized_workflow_with_required_params() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source = r#"params = {
    "target": {"type": "string", "required": True, "pattern": "^[a-z]+$"},
}
scan = command(name = "scan", run = "true", emits = {"items": "list"})
fan = command(name = "fan", run = "true", depends_on = [scan], over = scan.items, max_fanout = 8)
workflow(type = "playbook", tasks = [scan, fan])
"#;
        let result = migrate_and_verify(source, &file, dir.path()).unwrap();
        assert!(result.source.contains("over = each(scan.items, max = 8)"));
        assert!(!result.source.contains("depends_on"));
    }

    #[test]
    fn leaves_shadowed_and_dynamic_calls_untouched() {
        for source in [
            "def command(**kw):\n    return kw\nx = command(over = s.items, max_fanout = 4)\n",
            "e = evaluate(name = \"e\", run = \"true\", threshold = 1, direction = side)\n",
            "a = command(name = \"a\", run = \"true\", when = g.q, answers = labels)\n",
        ] {
            let result = migrate_source(source, Path::new("workflow.star")).unwrap();
            assert!(!result.changed(), "{source}");
        }
    }

    #[test]
    fn reports_parse_error_on_invalid_starlark() {
        let err = migrate_source("a = command(", Path::new("workflow.star")).unwrap_err();
        assert!(matches!(err, MigrateError::Compile(_)), "{err:?}");
    }

    #[test]
    fn surface_migration_preserves_comments_and_avoids_bound_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        std::fs::write(dir.path().join("summary.md.j2"), "Run: {{ verdict }}").unwrap();
        let source = "# header\n\"\"\"Module contract.\"\"\"\nBudget = None\nItem = None\nb = budget(cost = 2)\nx = item()\nr = report(\"r\", template = \"summary.md.j2\", destination = {\"kind\": \"slack\"})\nworkflow.Playbook([r])\n";
        let result = migrate_namespaced_and_verify(source, &file, dir.path()).unwrap();
        assert!(
            result
                .source
                .starts_with("# header\n\"\"\"Module contract.\"\"\"\nload("),
            "{}",
            result.source
        );
        assert!(result.source.contains("_crucible_Budget0 = \"Budget\""));
        assert!(result.source.contains("_crucible_Item0 = \"Item\""));
        assert!(result.source.contains("destination = report.Slack()"));
        assert!(
            !migrate_namespaced_and_verify(&result.source, &file, dir.path())
                .unwrap()
                .changed()
        );
        for source in [
            "def budget(**args):\n    return args\nb = budget(cost = 2)\n",
            "load(\"lib.star\", \"item\")\nx = item()\n",
            "def f(report):\n    return task.Report(\"r\", destination = {\"kind\": \"slack\"})\n",
            "r = task.Report(\"r\", template = \"summary.md.j2\", destination = {\"kind\": \"slack\", # preserve\n})\n",
            "r = task.Report(\"r\", template = \"summary.md.j2\", destination = {\"kind\": \"slack\", \"channel\": \"x\"})\n",
        ] {
            assert_eq!(migrate_namespaced(source, &file).unwrap().source, source);
        }
        let source = "budget(cost = 1)\nr = task.Report(\"r\", template = \"summary.md.j2\", destination = report.Slack())\nworkflow.Playbook([r])\n";
        assert!(migrate_namespaced_and_verify(source, &file, dir.path()).is_ok());
        let source = format!("\"\"\"contract\"\"\"; {source}");
        assert!(migrate_namespaced_and_verify(&source, &file, dir.path()).is_ok());
    }

    #[test]
    fn edition_three_fallback_edits_share_offsets_and_preserve_unicode() {
        let source = "read = task.Command(\"read\", run = \"true\", emits = {\"ready\": \"boolean\"})\ngate = task.Route(\"gate\", decider = route.Output(read), questions = {\"ready\": route.Noul(ask = \"ready?\", drop = [\"no\", \"uncertain\"])})\na = command(\"a\", run = \"true\", when = gate.ready.any_of(\"yes\"), emits = [\"optional\"])\nb = command(\"b\", run = \"café 🙂\", depends_on = [optional(a)], over = each([\"é\", \"🙂\"], max = 2))\nworkflow(type = \"playbook\", tasks = [read, gate, a, b])\n";
        let migrated = crate::plan::starlark::migrate::migrate_edition_three(
            source,
            Path::new("workflow.star"),
        )
        .unwrap();
        assert!(migrated.source.contains("task.Optional(a)"));
        assert!(
            migrated
                .source
                .contains("task.Each([\"é\", \"🙂\"], max = 2)")
        );
        let dir = tempfile::tempdir().unwrap();
        let compile = |source, edition| {
            crate::plan::starlark::compile_source_in(
                source,
                &dir.path().join("workflow.star"),
                crate::plan::starlark::CompileRoot {
                    directory: dir.path(),
                    edition,
                },
                &Default::default(),
            )
            .unwrap()
        };
        assert_eq!(
            compile(source, crate::manifest::edition::Edition::Two).canonical_json,
            compile(&migrated.source, crate::manifest::edition::Edition::Three).canonical_json
        );
    }

    #[test]
    fn local_bindings_do_not_shadow_unrelated_module_constructors() {
        for local in [
            "def identity(task):\n    return task\n",
            "xs = [task for task in []]\n",
            "f = lambda task: task\n",
            "def helper():\n    task = None\n    return task\n",
        ] {
            let source = format!(
                "{local}a = command(\"a\", run = \"true\")\nworkflow(type = \"playbook\", tasks = [a])\n"
            );
            let migrated = crate::plan::starlark::migrate::migrate_edition_three(
                &source,
                Path::new("workflow.star"),
            )
            .unwrap();
            assert!(
                migrated.source.contains("a = task.Command("),
                "{}",
                migrated.source
            );
        }
        let source = "def local(command):\n    return command(\"custom\")\ndef outer():\n    task = None\n    return lambda: task.Command(\"custom\")\na = command(\"a\", run = \"true\")\nworkflow.Playbook([a])\n";
        let migrated = crate::plan::starlark::migrate::migrate_edition_three(
            source,
            Path::new("workflow.star"),
        )
        .unwrap();
        assert!(migrated.source.contains("return command(\"custom\")"));
        assert!(migrated.source.contains("a = task.Command("));
    }

    #[test]
    fn local_names_cannot_hide_deprecated_syntax_in_another_function() {
        let source = "def identity(task):\n    return task\ndef unused():\n    return task.Command(\"a\", run = \"true\", max_rounds = 2)\nworkflow.Playbook([])\n";
        let module = starlark_syntax::syntax::AstModule::parse(
            "workflow.star",
            source.to_owned(),
            &crate::plan::starlark::dialect(),
        )
        .unwrap();
        let error = crate::plan::starlark::migrate::validate_edition_three(
            &module,
            crate::plan::workflow::WorkflowType::Playbook,
        )
        .unwrap_err();
        assert!(error.to_string().contains("workflow.star:4:"));
    }
}
