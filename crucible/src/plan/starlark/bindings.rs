use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use starlark_syntax::codemap::Span;
use starlark_syntax::syntax::AstModule;
use starlark_syntax::syntax::ast::{
    AssignTarget, AstAssignTarget, AstNoPayload, AstParameter, AstStmt, ClauseP, Expr, ParameterP,
    Stmt,
};
use starlark_syntax::syntax::uniplate::Visit;

#[derive(Default)]
pub(crate) struct Bindings {
    expressions: BTreeMap<(u32, u32), Arc<BTreeSet<String>>>,
}

fn target(value: &AstAssignTarget, names: &mut BTreeSet<String>) {
    match &value.node {
        AssignTarget::Identifier(name) => {
            names.insert(name.node.ident.clone());
        }
        AssignTarget::Tuple(items) => {
            for item in items {
                target(item, names);
            }
        }
        AssignTarget::Index(_) | AssignTarget::Dot(_, _) => {}
    }
}

fn locals(statement: &AstStmt, names: &mut BTreeSet<String>) {
    match &statement.node {
        Stmt::Statements(items) => {
            for item in items {
                locals(item, names);
            }
        }
        Stmt::Assign(assign) => target(&assign.lhs, names),
        Stmt::AssignModify(lhs, _, _) => target(lhs, names),
        Stmt::Def(def) => {
            names.insert(def.name.node.ident.clone());
        }
        Stmt::Load(load) => {
            names.extend(load.args.iter().map(|arg| arg.local.node.ident.clone()));
        }
        Stmt::If(_, body) => locals(body, names),
        Stmt::IfElse(_, bodies) => {
            locals(&bodies.0, names);
            locals(&bodies.1, names);
        }
        Stmt::For(looping) => {
            target(&looping.var, names);
            locals(&looping.body, names);
        }
        _ => {}
    }
}

impl Bindings {
    pub(crate) fn build(module: &AstModule) -> Self {
        let mut names = BTreeSet::new();
        locals(module.statement(), &mut names);
        let mut bindings = Self::default();
        bindings.walk(Visit::Stmt(module.statement()), Arc::new(names));
        bindings
    }

    pub(crate) fn at(&self, span: Span) -> Arc<BTreeSet<String>> {
        self.expressions
            .get(&(span.begin().get(), span.end().get()))
            .cloned()
            .unwrap_or_default()
    }

    fn parameters(
        &mut self,
        parameters: &[AstParameter],
        outer: &Arc<BTreeSet<String>>,
        inner: &mut BTreeSet<String>,
    ) {
        for parameter in parameters {
            if let Some(name) = parameter.node.ident() {
                inner.insert(name.node.ident.clone());
            }
            if let ParameterP::Normal(_, _, Some(default)) = &parameter.node {
                self.walk(Visit::Expr(default), outer.clone());
            }
        }
    }

    fn walk(&mut self, node: Visit<'_, AstNoPayload>, names: Arc<BTreeSet<String>>) {
        match &node {
            Visit::Stmt(statement) => {
                if let Stmt::Def(def) = &statement.node {
                    let mut inner = (*names).clone();
                    locals(&def.body, &mut inner);
                    self.parameters(&def.params, &names, &mut inner);
                    self.walk(Visit::Stmt(&def.body), Arc::new(inner));
                    return;
                }
            }
            Visit::Expr(expression) => {
                self.expressions.insert(
                    (expression.span.begin().get(), expression.span.end().get()),
                    names.clone(),
                );
                match &expression.node {
                    Expr::Lambda(lambda) => {
                        let mut inner = (*names).clone();
                        self.parameters(&lambda.params, &names, &mut inner);
                        self.walk(Visit::Expr(&lambda.body), Arc::new(inner));
                        return;
                    }
                    Expr::ListComprehension(_, first, rest)
                    | Expr::DictComprehension(_, first, rest) => {
                        self.walk(Visit::Expr(&first.over), names.clone());
                        let mut inner = (*names).clone();
                        target(&first.var, &mut inner);
                        for clause in rest {
                            match clause {
                                ClauseP::For(clause) => {
                                    self.walk(Visit::Expr(&clause.over), Arc::new(inner.clone()));
                                    target(&clause.var, &mut inner);
                                }
                                ClauseP::If(condition) => {
                                    self.walk(Visit::Expr(condition), Arc::new(inner.clone()))
                                }
                            }
                        }
                        let inner = Arc::new(inner);
                        match &expression.node {
                            Expr::ListComprehension(body, _, _) => {
                                self.walk(Visit::Expr(body), inner)
                            }
                            Expr::DictComprehension(pair, _, _) => {
                                self.walk(Visit::Expr(&pair.0), inner.clone());
                                self.walk(Visit::Expr(&pair.1), inner);
                            }
                            _ => {}
                        }
                        return;
                    }
                    _ => {}
                }
            }
        }
        node.visit_children(|child| self.walk(child, names.clone()));
    }
}
