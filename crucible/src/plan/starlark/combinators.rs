use std::collections::BTreeMap;

use starlark_syntax::syntax::AstModule;
use starlark_syntax::syntax::ast::{
    ArgumentP, AssignTarget, AstAssignTarget, AstExpr, AstLiteral, AstNoPayload, ClauseP, Expr,
    Stmt,
};
use starlark_syntax::syntax::uniplate::Visit;

use crate::plan::starlark::namespaces;
use crate::plan::workflow::WorkflowType;

pub const MAX_HOPS: usize = 16;
const TASKS: &[&str] = &[
    "agent", "apply", "block", "call", "command", "decide", "evaluate", "grade", "measure",
    "propose", "report", "route", "skill", "top_k", "watch",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Each,
    Optional,
}

impl Method {
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "each" => Some(Self::Each),
            "optional" => Some(Self::Optional),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Each => "each",
            Self::Optional => "optional",
        }
    }
}

#[derive(Debug, Default)]
pub struct Facts {
    bindings: BTreeMap<String, Option<AstExpr>>,
}

enum Shape {
    Task(Option<BTreeMap<String, Field>>),
    Route(Option<BTreeMap<String, Field>>),
    Output,
    Answer,
}

#[derive(Clone, Copy)]
enum Field {
    Output,
    Answer,
    Unknown,
}

pub fn path(expression: &Expr) -> Option<String> {
    fn read(expression: &Expr, remaining: usize) -> Option<String> {
        if remaining == 0 {
            return None;
        }
        match expression {
            Expr::Identifier(name) => Some(name.node.ident.clone()),
            Expr::Dot(object, member) => Some(format!(
                "{}.{}",
                read(&object.node, remaining - 1)?,
                member.node
            )),
            _ => None,
        }
    }
    read(expression, MAX_HOPS)
}

impl Facts {
    pub fn build(module: &AstModule) -> Self {
        let mut facts = Self::default();
        facts.walk(Visit::Stmt(module.statement()));
        facts
    }

    pub fn method(&self, callee: &str, lane: Option<WorkflowType>) -> Option<Method> {
        let (receiver, method) = callee.rsplit_once('.')?;
        let method = Method::named(method)?;
        if method == Method::Optional && lane == Some(WorkflowType::Autoresearch) {
            return None;
        }
        let mut components = receiver.split('.');
        let name = components.next()?;
        let expression = self.bindings.get(name)?.as_ref()?;
        let mut shape = self.shape(expression, MAX_HOPS)?;
        for field in components {
            shape = Self::field(shape, field)?;
        }
        match (method, shape) {
            (Method::Each, Shape::Output) => Some(method),
            (Method::Optional, Shape::Task(Some(fields)) | Shape::Route(Some(fields)))
                if !fields.contains_key("optional") =>
            {
                Some(method)
            }
            _ => None,
        }
    }

    fn field(shape: Shape, field: &str) -> Option<Shape> {
        let (Shape::Task(Some(fields)) | Shape::Route(Some(fields))) = shape else {
            return None;
        };
        match fields.get(field)? {
            Field::Output => Some(Shape::Output),
            Field::Answer => Some(Shape::Answer),
            Field::Unknown => None,
        }
    }

    fn shape(&self, expression: &AstExpr, remaining: usize) -> Option<Shape> {
        let remaining = remaining.checked_sub(1)?;
        match &expression.node {
            Expr::Identifier(name) => {
                self.shape(self.bindings.get(&name.node.ident)?.as_ref()?, remaining)
            }
            Expr::Dot(object, member) => Self::field(self.shape(object, remaining)?, &member.node),
            Expr::Call(function, arguments) => {
                let name = namespaces::callee(&function.node)?;
                if self.bindings.contains_key(namespaces::root(&name))
                    || !TASKS.contains(&namespaces::canonical(&name))
                {
                    return None;
                }
                if arguments
                    .args
                    .iter()
                    .any(|arg| matches!(arg.node, ArgumentP::Args(_) | ArgumentP::KwArgs(_)))
                {
                    return Some(Shape::Task(None));
                }
                let argument = |key: &str| {
                    arguments.args.iter().find_map(|arg| match &arg.node {
                        ArgumentP::Named(name, value) if name.node == key => Some(value),
                        _ => None,
                    })
                };
                let fields = match namespaces::canonical(&name) {
                    "route" => self.fields(argument("questions"), true),
                    "call" | "watch" => None,
                    "block" => {
                        let exports = self.fields(argument("exports"), false);
                        if exports.as_ref().is_none_or(|fields| !fields.is_empty()) {
                            exports
                        } else if let Some(result) = argument("result") {
                            match self.shape(result, remaining)? {
                                Shape::Task(fields) => fields,
                                _ => None,
                            }
                        } else {
                            Some(BTreeMap::new())
                        }
                    }
                    _ => self.fields(argument("emits"), false),
                };
                Some(if namespaces::canonical(&name) == "route" {
                    Shape::Route(fields)
                } else {
                    Shape::Task(fields)
                })
            }
            _ => None,
        }
    }

    fn fields(
        &self,
        expression: Option<&AstExpr>,
        questions: bool,
    ) -> Option<BTreeMap<String, Field>> {
        match expression.map(|expression| &expression.node) {
            None => Some(BTreeMap::new()),
            Some(Expr::Identifier(name)) if name.node.ident == "None" => Some(BTreeMap::new()),
            Some(Expr::List(fields)) if !questions => fields
                .iter()
                .map(|field| Some((literal(field)?.to_owned(), Field::Output)))
                .collect(),
            Some(Expr::Dict(entries)) => entries
                .iter()
                .map(|(key, value)| {
                    let field = if !questions {
                        Field::Output
                    } else {
                        match &value.node {
                            Expr::Call(function, _) => {
                                let name = namespaces::callee(&function.node)?;
                                if self.bindings.contains_key(namespaces::root(&name)) {
                                    Field::Unknown
                                } else {
                                    match namespaces::canonical(&name) {
                                        "pick" => Field::Output,
                                        "noul" | "choice" | "score" => Field::Answer,
                                        _ => Field::Unknown,
                                    }
                                }
                            }
                            _ => Field::Unknown,
                        }
                    };
                    Some((literal(key)?.to_owned(), field))
                })
                .collect(),
            _ => None,
        }
    }

    fn bind(&mut self, name: &str, value: Option<&AstExpr>) {
        use std::collections::btree_map::Entry;
        match self.bindings.entry(name.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(value.cloned());
            }
            Entry::Occupied(mut entry) => {
                entry.insert(None);
            }
        }
    }

    fn target(&mut self, target: &AstAssignTarget, value: Option<&AstExpr>) {
        match &target.node {
            AssignTarget::Identifier(name) => self.bind(&name.node.ident, value),
            AssignTarget::Tuple(items) => {
                for item in items {
                    self.target(item, None);
                }
            }
            AssignTarget::Index(_) | AssignTarget::Dot(_, _) => {}
        }
    }

    fn walk<'a>(&mut self, node: Visit<'a, AstNoPayload>) {
        match &node {
            Visit::Stmt(statement) => match &statement.node {
                Stmt::Assign(assign) => self.target(&assign.lhs, Some(&assign.rhs)),
                Stmt::AssignModify(target, _, _) => self.target(target, None),
                Stmt::Def(def) => {
                    self.bind(&def.name.node.ident, None);
                    for parameter in &def.params {
                        if let Some(name) = parameter.node.ident() {
                            self.bind(&name.node.ident, None);
                        }
                    }
                }
                Stmt::Load(load) => {
                    for arg in &load.args {
                        self.bind(&arg.local.node.ident, None);
                    }
                }
                Stmt::For(looping) => self.target(&looping.var, None),
                _ => {}
            },
            Visit::Expr(expression) => match &expression.node {
                Expr::Lambda(lambda) => {
                    for parameter in &lambda.params {
                        if let Some(name) = parameter.node.ident() {
                            self.bind(&name.node.ident, None);
                        }
                    }
                }
                Expr::ListComprehension(_, first, rest)
                | Expr::DictComprehension(_, first, rest) => {
                    self.target(&first.var, None);
                    for clause in rest {
                        if let ClauseP::For(looping) = clause {
                            self.target(&looping.var, None);
                        }
                    }
                }
                _ => {}
            },
        }
        node.visit_children(|child| self.walk(child));
    }
}

fn literal(expression: &AstExpr) -> Option<&str> {
    match &expression.node {
        Expr::Literal(AstLiteral::String(value)) => Some(&value.node),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::plan::starlark::{
        combinators::{Facts, Method},
        dialect, migrate,
    };
    use starlark_syntax::syntax::AstModule;

    const SOURCE: &str = r#"read = task.Command("read", run = "true", emits = {"items": "list", "ready": "boolean"})
gate = task.Route("gate", decider = route.Output(read), questions = {"ready": route.Noul(ask = "ready?", drop = ["no", "uncertain"])})
branch = task.Command("branch", run = "true", when = gate.ready.any_of("yes"))
fan = task.Command("fan", run = "true", over = each(read.items, max = 4))
join = task.Command("join", run = "true", depends_on = [optional(branch), fan])
workflow.Playbook([read, gate, branch, fan, join])
"#;

    #[test]
    fn namespace_migration_adopts_methods_and_preserves_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for expression in [
            "each(read.items, max = 4)",
            "each(list = read.items, max = 4)",
            "each(max = 4, list = read.items)",
            "each(\n    # items to process\n    read.items, # bounded fan-out\n    max = 4,\n)",
        ] {
            let source = SOURCE.replace("each(read.items, max = 4)", expression);
            let result =
                migrate::migrate_namespaced_and_verify(&source, &file, dir.path()).unwrap();
            assert!(
                result.source.contains("read.items.each("),
                "{}",
                result.source
            );
            assert!(
                result.source.contains("branch.optional()"),
                "{}",
                result.source
            );
            for line in expression.lines().filter(|line| line.contains('#')) {
                let comment = line.split_once('#').unwrap().1;
                assert!(result.source.contains(comment), "{}", result.source);
            }
            assert!(
                !migrate::migrate_namespaced_and_verify(&result.source, &file, dir.path())
                    .unwrap()
                    .changed()
            );
        }
    }

    #[test]
    fn migration_preserves_optional_fields_and_dynamic_or_shadowed_receivers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source = SOURCE.replace(
            "branch = task.Command(\"branch\",",
            "branch = task.Command(\"branch\", emits = [\"optional\"],",
        );
        let result = migrate::migrate_namespaced_and_verify(&source, &file, dir.path()).unwrap();
        assert!(result.source.contains("optional(branch)"));
        for source in [
            "t = factory()\noptional(t)\n",
            "t = task.Call(\"t\", target = target)\noptional(t)\n",
            "t = task.Watch(\"t\", target = target)\noptional(t)\n",
            "t = task.Command(\"t\", emits = fields)\noptional(t)\n",
            "t = task.Command(\"t\", **options)\noptional(t)\n",
            "t = task.Command(\"t\")\nt = other\noptional(t)\n",
            "t = task.Command(\"t\")\ndef f(t):\n    return optional(t)\n",
            "def optional(t):\n    return t\nt = task.Command(\"t\")\noptional(t)\n",
            "t = task.Command(\"t\", emits = [\"items\"])\neach([\"a\"], max = 4)\noptional(\"t\")\neach(t.items, **options)\n",
            "task = custom\nt = task.Command(\"t\", emits = [\"items\"])\neach(t.items)\noptional(t)\n",
        ] {
            assert_eq!(
                migrate::migrate_namespaced(source, &file).unwrap().source,
                source
            );
        }
    }

    #[test]
    fn static_methods_respect_blocks_route_questions_and_aliases() {
        let source = r#"read = task.Command("read", emits = {"each": "list", "optional": "list"})
plain = task.Command("plain")
unit = task.Block("unit", tasks = [read], result = read)
exported = task.Block("exported", tasks = [read], exports = {"optional": read.optional})
picked = task.Route("picked", questions = {"items": route.Pick(source = read.each), "optional": route.Noul(ask = "ok?")})
items = read.each
alias = plain
"#;
        let ast = AstModule::parse("workflow.star", source.to_owned(), &dialect()).unwrap();
        let facts = Facts::build(&ast);
        for method in [
            "read.each.each",
            "read.optional.each",
            "unit.optional.each",
            "exported.optional.each",
            "picked.items.each",
            "items.each",
        ] {
            assert_eq!(facts.method(method, None), Some(Method::Each), "{method}");
        }
        assert_eq!(facts.method("alias.optional", None), Some(Method::Optional));
        for method in [
            "read.optional",
            "unit.optional",
            "exported.optional",
            "picked.optional",
            "picked.optional.each",
            "read.missing.each",
        ] {
            assert_eq!(facts.method(method, None), None, "{method}");
        }
        assert!(migrate::migrate_namespaced(source, Path::new("workflow.star")).is_ok());
    }
}
