use std::fmt::{self, Display};

use allocative::Allocative;
use starlark::environment::GlobalsBuilder;
use starlark::eval::{Arguments, Evaluator};
use starlark::starlark_simple_value;
use starlark::values::tuple::UnpackTuple;
use starlark::values::{NoSerialize, ProvidesStaticType, StarlarkValue, Value, starlark_value};
use starlark_syntax::syntax::ast::Expr;

use crate::plan::starlark::globals;
use crate::plan::starlark::reference::Lane;
use crate::plan::workflow::WorkflowType;

pub struct Alias {
    pub name: &'static str,
    pub namespace: &'static str,
    pub member: &'static str,
    pub function: &'static str,
    pub lane: Lane,
}

pub const ALIASES: &[Alias] = &[
    Alias {
        name: "task.Agent",
        namespace: "task",
        member: "Agent",
        function: "agent",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Skill",
        namespace: "task",
        member: "Skill",
        function: "skill",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Command",
        namespace: "task",
        member: "Command",
        function: "command",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Evaluate",
        namespace: "task",
        member: "Evaluate",
        function: "evaluate",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Report",
        namespace: "task",
        member: "Report",
        function: "report",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Session",
        namespace: "task",
        member: "Session",
        function: "session",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Defaults",
        namespace: "task",
        member: "Defaults",
        function: "task_defaults",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Others",
        namespace: "task",
        member: "Others",
        function: "others",
        lane: Lane::Common,
    },
    Alias {
        name: "task.SendBack",
        namespace: "task",
        member: "SendBack",
        function: "send_back",
        lane: Lane::Common,
    },
    Alias {
        name: "task.Route",
        namespace: "task",
        member: "Route",
        function: "route",
        lane: Lane::Routed,
    },
    Alias {
        name: "task.Call",
        namespace: "task",
        member: "Call",
        function: "call",
        lane: Lane::Routed,
    },
    Alias {
        name: "task.Watch",
        namespace: "task",
        member: "Watch",
        function: "watch",
        lane: Lane::Routed,
    },
    Alias {
        name: "task.Block",
        namespace: "task",
        member: "Block",
        function: "block",
        lane: Lane::Playbook,
    },
    Alias {
        name: "task.Loop",
        namespace: "task",
        member: "Loop",
        function: "loop",
        lane: Lane::Playbook,
    },
    Alias {
        name: "pack.prompt",
        namespace: "pack",
        member: "prompt",
        function: "prompt_file",
        lane: Lane::Common,
    },
    Alias {
        name: "pack.schema",
        namespace: "pack",
        member: "schema",
        function: "schema_file",
        lane: Lane::Common,
    },
    Alias {
        name: "pack.param",
        namespace: "pack",
        member: "param",
        function: "param",
        lane: Lane::Common,
    },
    Alias {
        name: "scored.Propose",
        namespace: "scored",
        member: "Propose",
        function: "propose",
        lane: Lane::Scored,
    },
    Alias {
        name: "scored.Apply",
        namespace: "scored",
        member: "Apply",
        function: "apply",
        lane: Lane::Scored,
    },
    Alias {
        name: "scored.Measure",
        namespace: "scored",
        member: "Measure",
        function: "measure",
        lane: Lane::Scored,
    },
    Alias {
        name: "scored.Grade",
        namespace: "scored",
        member: "Grade",
        function: "grade",
        lane: Lane::Scored,
    },
    Alias {
        name: "scored.Decide",
        namespace: "scored",
        member: "Decide",
        function: "decide",
        lane: Lane::Scored,
    },
    Alias {
        name: "scored.TopK",
        namespace: "scored",
        member: "TopK",
        function: "top_k",
        lane: Lane::Scored,
    },
    Alias {
        name: "scored.Default",
        namespace: "scored",
        member: "Default",
        function: "default_autoresearch",
        lane: Lane::Scored,
    },
    Alias {
        name: "bound.AtLeast",
        namespace: "bound",
        member: "AtLeast",
        function: "at_least",
        lane: Lane::Common,
    },
    Alias {
        name: "bound.AtMost",
        namespace: "bound",
        member: "AtMost",
        function: "at_most",
        lane: Lane::Common,
    },
];

pub fn canonical(name: &str) -> &str {
    ALIASES
        .iter()
        .find(|alias| alias.name == name)
        .map_or(name, |alias| alias.function)
}

pub fn root(name: &str) -> &str {
    name.split_once('.').map_or(name, |(root, _)| root)
}

pub fn callee(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Identifier(name) => Some(name.node.ident.clone()),
        Expr::Dot(object, member) => {
            let Expr::Identifier(namespace) = &object.node else {
                return None;
            };
            let name = format!("{}.{}", namespace.node.ident, member.node);
            ALIASES
                .iter()
                .any(|alias| alias.name == name)
                .then_some(name)
        }
        _ => None,
    }
}

pub(crate) fn register(builder: &mut GlobalsBuilder, lane: WorkflowType) {
    for namespace in ["task", "pack", "scored", "bound"] {
        if !ALIASES
            .iter()
            .any(|alias| alias.namespace == namespace && alias.lane.includes(lane))
        {
            continue;
        }
        builder.namespace(namespace, |builder| {
            for alias in ALIASES
                .iter()
                .filter(|alias| alias.namespace == namespace && alias.lane.includes(lane))
            {
                builder.set(alias.member, Constructor(alias.function));
            }
        });
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
struct Constructor(&'static str);

starlark_simple_value!(Constructor);

impl Display for Constructor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

#[starlark_value(type = "workflow_constructor")]
impl<'v> StarlarkValue<'v> for Constructor {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let positional = UnpackTuple {
            items: args.positions(eval.heap())?.collect(),
        };
        let named = args
            .names_map()?
            .into_iter()
            .map(|(name, value)| (name.as_str().to_owned(), value))
            .collect();
        globals::dispatch(self.0, positional, named, eval)
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::{compile_source, lane_globals, migrate, namespaces, reference};
    use crate::plan::workflow::WorkflowType;

    #[test]
    fn namespace_migration_preserves_loops_and_scored_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for source in [
            "x = command(\"x\", run = \"true\", emits = {\"more\": \"boolean\"})\nb = block(\"b\", tasks = [x], exports = {\"more\": x.more}, loop = loop(again = x.more, rounds = 3))\nworkflow(type = \"playbook\", tasks = [b])\n",
            "review = evaluate(\"review\", run = \"true\", threshold = at_least(1))\ndefault_autoresearch([review])\n",
        ] {
            let migrated =
                migrate::migrate_namespaced_and_verify(source, &file, dir.path()).unwrap();
            assert!(migrated.changed());
        }
    }

    #[test]
    fn aliases_preserve_blocks_routes_and_container_execution() {
        let source = r#"read = command("read", run = {"executable": "echo", "args": ["ok"]}, execution = {"kind": "container", "image": "alpine:3", "resources": {"limits": {"cpu_millis": 1000}}}, emits = {"ready": "boolean"})
gate = route("gate", decider = output(read), questions = {"ready": noul(ask = "ready?", drop = ["no", "uncertain"])})
child = command("child", run = "true", when = gate.ready.any_of("yes"))
unit = block("unit", tasks = [read, gate, child], result = child)
workflow(type = "playbook", tasks = [unit], defaults = task_defaults(isolated = True))
"#;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let result = migrate::migrate_namespaced_and_verify(source, &file, dir.path()).unwrap();
        for name in ["task.Command", "task.Route", "task.Block", "task.Defaults"] {
            assert!(result.source.contains(name), "{}", result.source);
        }
        assert!(
            !migrate::migrate_namespaced_and_verify(&result.source, &file, dir.path())
                .unwrap()
                .changed()
        );
    }

    #[test]
    fn aliases_keep_inline_call_targets_discoverable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source = "load(\"@crucible//calls\", \"playbook\")\nt = call(\"t\", target = playbook(\"example\"))\nworkflow(type = \"playbook\", tasks = [t])\n";
        let result = migrate::migrate_namespaced(source, &file).unwrap();
        assert!(result.source.contains("task.Call"));
        let read = |source: &str| {
            let ast = starlark_syntax::syntax::AstModule::parse(
                "workflow.star",
                source.to_owned(),
                &crate::plan::starlark::dialect(),
            )
            .unwrap();
            crate::plan::starlark::targets::read(&ast).unwrap()
        };
        assert_eq!(read(source), read(&result.source));
        assert_eq!(read(&result.source).len(), 1);
    }

    #[test]
    fn namespaced_arguments_keep_precise_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let error = compile_source("t = task.Command(\n    name = \"t\", run = \"true\",\n    rnu = \"true\",\n)\nworkflow(type = \"playbook\", tasks = [t])\n", &file, dir.path()).unwrap_err();
        let error = crate::errors::report(&error);
        assert!(error.contains("workflow.star:3:"), "{error}");
        assert!(error.contains("did you mean \"run\""), "{error}");
    }

    #[test]
    fn aliases_are_documented_and_restricted_to_their_lanes() {
        for lane in [
            WorkflowType::Playbook,
            WorkflowType::Custom,
            WorkflowType::Autoresearch,
        ] {
            let globals = lane_globals(lane);
            let docs = globals.documentation();
            for alias in namespaces::ALIASES {
                assert!(
                    reference::namespaced_functions()
                        .iter()
                        .any(|f| f.name == alias.name && f.lane == alias.lane)
                );
                if alias.lane.includes(lane) {
                    assert!(
                        docs.members.contains_key(alias.namespace),
                        "{} {lane:?}",
                        alias.name
                    );
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        for source in [
            "x = task.Route(\"x\")\nworkflow(tasks = [x])\n",
            "x = task.Block(\"x\")\nworkflow(type = \"custom\", tasks = [x])\n",
            "x = scored.Measure(\"x\")\nworkflow(type = \"playbook\", tasks = [x])\n",
        ] {
            assert!(compile_source(source, &dir.path().join("workflow.star"), dir.path()).is_err());
        }
    }

    #[test]
    fn migration_leaves_shadowed_names_in_every_binding_form_untouched() {
        for binding in [
            "task = None\n",
            "task, other = (None, None)\n",
            "load(\"lib.star\", \"task\")\n",
            "def build(task):\n    pass\n",
            "for task in []:\n    pass\n",
            "xs = [task for task in []]\n",
            "def command(**kw):\n    return kw\n",
            "def build(command):\n    pass\n",
        ] {
            let source = format!(
                "{binding}x = command(\"x\", run = \"true\")\nworkflow(type = \"playbook\", tasks = [x])\n"
            );
            let result =
                migrate::migrate_namespaced(&source, std::path::Path::new("workflow.star"))
                    .unwrap();
            assert_eq!(result.source, source);
        }
    }
}
