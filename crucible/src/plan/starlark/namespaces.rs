use starlark_syntax::syntax::ast::Expr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Function(&'static str),
    Workflow,
}

impl Target {
    pub fn function(self) -> &'static str {
        match self {
            Self::Function(name) => name,
            Self::Workflow => "workflow",
        }
    }
}

#[derive(Debug)]
pub struct Alias {
    pub name: &'static str,
    pub namespace: &'static str,
    pub member: &'static str,
    pub target: Target,
}

pub const CALL_HELPERS: &[Alias] = &[
    Alias {
        name: "Budget",
        namespace: "@crucible//calls",
        member: "Budget",
        target: Target::Function("budget"),
    },
    Alias {
        name: "Item",
        namespace: "@crucible//calls",
        member: "Item",
        target: Target::Function("item"),
    },
];

pub const ALIASES: &[Alias] = &[
    Alias {
        name: "condition.All",
        namespace: "condition",
        member: "All",
        target: Target::Function("condition.All"),
    },
    Alias {
        name: "condition.Any",
        namespace: "condition",
        member: "Any",
        target: Target::Function("condition.Any"),
    },
    Alias {
        name: "param.String",
        namespace: "param",
        member: "String",
        target: Target::Function("param.String"),
    },
    Alias {
        name: "param.Int",
        namespace: "param",
        member: "Int",
        target: Target::Function("param.Int"),
    },
    Alias {
        name: "param.Number",
        namespace: "param",
        member: "Number",
        target: Target::Function("param.Number"),
    },
    Alias {
        name: "param.Bool",
        namespace: "param",
        member: "Bool",
        target: Target::Function("param.Bool"),
    },
    Alias {
        name: "param.StringList",
        namespace: "param",
        member: "StringList",
        target: Target::Function("param.StringList"),
    },
    Alias {
        name: "param.Json",
        namespace: "param",
        member: "Json",
        target: Target::Function("param.Json"),
    },
    Alias {
        name: "param.File",
        namespace: "param",
        member: "File",
        target: Target::Function("param.File"),
    },
    Alias {
        name: "param.Enum",
        namespace: "param",
        member: "Enum",
        target: Target::Function("param.Enum"),
    },
    Alias {
        name: "task.Each",
        namespace: "task",
        member: "Each",
        target: Target::Function("each"),
    },
    Alias {
        name: "task.Optional",
        namespace: "task",
        member: "Optional",
        target: Target::Function("optional"),
    },
    Alias {
        name: "task.Repeat",
        namespace: "task",
        member: "Repeat",
        target: Target::Function("repeat"),
    },
    Alias {
        name: "report.Slack",
        namespace: "report",
        member: "Slack",
        target: Target::Function("report.Slack"),
    },
    Alias {
        name: "task.Agent",
        namespace: "task",
        member: "Agent",
        target: Target::Function("agent"),
    },
    Alias {
        name: "task.Skill",
        namespace: "task",
        member: "Skill",
        target: Target::Function("skill"),
    },
    Alias {
        name: "task.Command",
        namespace: "task",
        member: "Command",
        target: Target::Function("command"),
    },
    Alias {
        name: "task.Evaluate",
        namespace: "task",
        member: "Evaluate",
        target: Target::Function("evaluate"),
    },
    Alias {
        name: "task.Report",
        namespace: "task",
        member: "Report",
        target: Target::Function("report"),
    },
    Alias {
        name: "task.Session",
        namespace: "task",
        member: "Session",
        target: Target::Function("session"),
    },
    Alias {
        name: "task.Defaults",
        namespace: "task",
        member: "Defaults",
        target: Target::Function("task_defaults"),
    },
    Alias {
        name: "task.Others",
        namespace: "task",
        member: "Others",
        target: Target::Function("others"),
    },
    Alias {
        name: "task.SendBack",
        namespace: "task",
        member: "SendBack",
        target: Target::Function("send_back"),
    },
    Alias {
        name: "task.Route",
        namespace: "task",
        member: "Route",
        target: Target::Function("route"),
    },
    Alias {
        name: "task.Call",
        namespace: "task",
        member: "Call",
        target: Target::Function("call"),
    },
    Alias {
        name: "task.Watch",
        namespace: "task",
        member: "Watch",
        target: Target::Function("watch"),
    },
    Alias {
        name: "task.Block",
        namespace: "task",
        member: "Block",
        target: Target::Function("block"),
    },
    Alias {
        name: "task.Loop",
        namespace: "task",
        member: "Loop",
        target: Target::Function("loop"),
    },
    Alias {
        name: "pack.prompt",
        namespace: "pack",
        member: "prompt",
        target: Target::Function("prompt_file"),
    },
    Alias {
        name: "pack.schema",
        namespace: "pack",
        member: "schema",
        target: Target::Function("schema_file"),
    },
    Alias {
        name: "pack.param",
        namespace: "pack",
        member: "param",
        target: Target::Function("param"),
    },
    Alias {
        name: "bound.AtLeast",
        namespace: "bound",
        member: "AtLeast",
        target: Target::Function("at_least"),
    },
    Alias {
        name: "bound.AtMost",
        namespace: "bound",
        member: "AtMost",
        target: Target::Function("at_most"),
    },
    Alias {
        name: "route.Model",
        namespace: "route",
        member: "Model",
        target: Target::Function("model"),
    },
    Alias {
        name: "route.Human",
        namespace: "route",
        member: "Human",
        target: Target::Function("human"),
    },
    Alias {
        name: "route.Output",
        namespace: "route",
        member: "Output",
        target: Target::Function("output"),
    },
    Alias {
        name: "route.Noul",
        namespace: "route",
        member: "Noul",
        target: Target::Function("noul"),
    },
    Alias {
        name: "route.Choice",
        namespace: "route",
        member: "Choice",
        target: Target::Function("choice"),
    },
    Alias {
        name: "route.Pick",
        namespace: "route",
        member: "Pick",
        target: Target::Function("pick"),
    },
    Alias {
        name: "route.Score",
        namespace: "route",
        member: "Score",
        target: Target::Function("score"),
    },
    Alias {
        name: "workflow.Playbook",
        namespace: "workflow",
        member: "Playbook",
        target: Target::Workflow,
    },
];

pub fn modern_replacement(replacement: &str) -> String {
    let mut text = replacement.to_owned();
    for (old, new) in [
        (
            "each(producer.field, max = N)",
            "producer.field.each(max = N)",
        ),
        ("send_back(", "task.SendBack("),
        ("at_least(", "bound.AtLeast("),
        ("at_most(", "bound.AtMost("),
        ("model(", "route.Model("),
        ("human(", "route.Human("),
        ("output(", "route.Output("),
    ] {
        text = text.replace(old, new);
    }
    text
}

pub fn modern_name(name: &str) -> Option<&'static str> {
    match name {
        "each" => Some("output.each(max = N) or task.Each(items, max = N)"),
        "budget" => Some("Budget from @crucible//calls"),
        "item" => Some("Item from @crucible//calls"),
        _ => ALIASES
            .iter()
            .find(|alias| alias.target.function() == name)
            .map(|alias| alias.name),
    }
}

pub fn canonical(name: &str) -> &str {
    ALIASES
        .iter()
        .find(|alias| alias.name == name)
        .map_or(name, |alias| alias.target.function())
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

#[cfg(test)]
mod tests {
    use crate::plan::starlark::{compile_source, edition_globals, migrate, namespaces, reference};

    #[test]
    fn namespace_migration_preserves_loops() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source = "x = command(\"x\", run = \"true\", emits = {\"more\": \"boolean\"})\nb = block(\"b\", tasks = [x], exports = {\"more\": x.more}, loop = loop(again = x.more, rounds = 3))\nworkflow(type = \"playbook\", tasks = [b])\n";
        let migrated = migrate::migrate_namespaced_and_verify(source, &file, dir.path()).unwrap();
        assert!(migrated.changed());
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
        for name in [
            "task.Command",
            "task.Route",
            "task.Block",
            "task.Defaults",
            "route.Output",
            "route.Noul",
            "workflow.Playbook",
        ] {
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
    fn aliases_are_documented_and_registered() {
        let globals = edition_globals(crate::manifest::edition::Edition::One);
        let docs = globals.documentation();
        for alias in namespaces::ALIASES {
            assert!(
                reference::namespaced_functions()
                    .iter()
                    .any(|f| f.name == alias.name),
                "{}",
                alias.name
            );
            assert!(docs.members.contains_key(alias.namespace), "{}", alias.name);
        }
    }

    #[test]
    fn migration_leaves_shadowed_names_in_every_binding_form_untouched() {
        for binding in [
            "task = None\n",
            "task, other = (None, None)\n",
            "load(\"lib.star\", \"task\")\n",
            "for task in []:\n    pass\n",
            "def command(**kw):\n    return kw\n",
        ] {
            let source = format!(
                "{binding}x = command(\"x\", run = \"true\")\nworkflow(type = \"playbook\", tasks = [x])\n"
            );
            let result =
                migrate::migrate_namespaced(&source, std::path::Path::new("workflow.star"))
                    .unwrap();
            assert_eq!(
                result.source,
                source.replace("workflow(type = \"playbook\", ", "workflow.Playbook(")
            );
        }
    }

    #[test]
    fn workflow_declarations_migrate_to_workflow_playbook() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for (prefix, declaration, expected) in [
            (
                "x = command(\"x\", run = \"true\")\n",
                "workflow(type = \"playbook\", tasks = [x])",
                "workflow.Playbook",
            ),
            (
                "x = command(\"x\", run = \"true\")\n",
                "workflow(tasks = [x], result = x,)",
                "workflow.Playbook",
            ),
        ] {
            let source = format!("{prefix}{declaration}\n");
            let migrated =
                migrate::migrate_namespaced_and_verify(&source, &file, dir.path()).unwrap();
            assert!(migrated.source.contains(expected), "{}", migrated.source);
            assert!(!migrated.source.contains("type ="), "{}", migrated.source);
            assert!(
                !migrate::migrate_namespaced_and_verify(&migrated.source, &file, dir.path())
                    .unwrap()
                    .changed()
            );
        }
    }

    #[test]
    fn fixed_workflows_accept_a_positional_task_list_and_named_options() {
        let dir = tempfile::tempdir().unwrap();
        let source = "x = task.Command(\"x\", run = \"true\")\nworkflow.Playbook([x], result = x, defaults = task.Defaults(isolated = True))\n";
        compile_source(source, &dir.path().join("workflow.star"), dir.path()).unwrap();
    }

    #[test]
    fn fixed_workflows_refuse_lane_overrides_and_duplicate_task_lists() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for arguments in [
            "tasks = [x],\n    type = \"playbook\"",
            "tasks = [x],\n    type = \"playbook\"",
            "tasks = [x],\n    **{\"type\": \"playbook\"}",
        ] {
            let source = format!(
                "x = task.Command(\"x\", run = \"true\")\nworkflow.Playbook({arguments})\n"
            );
            let error =
                crate::errors::report(&compile_source(&source, &file, dir.path()).unwrap_err());
            assert!(
                error.contains(
                    "workflow.Playbook() selects type = \"playbook\"; omit the type argument"
                ),
                "{error}"
            );
            assert!(error.contains("workflow.star:"), "{error}");
            if !arguments.contains("**") {
                assert!(error.contains("workflow.star:3:"), "{error}");
            }
        }
        for arguments in ["[x], tasks = [x]", "[x], [x]"] {
            let source = format!(
                "x = task.Command(\"x\", run = \"true\")\nworkflow.Playbook({arguments})\n"
            );
            assert!(compile_source(&source, &file, dir.path()).is_err());
        }
    }

    #[test]
    fn retired_namespaces_are_unknown_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for (source, absent) in [
            (
                "x = scored.Measure(\"x\")\nworkflow.Playbook(tasks = [x])",
                "scored",
            ),
            (
                "x = task.Command(\"x\", run = \"true\")\nworkflow.Custom(tasks = [x])",
                "Custom",
            ),
            (
                "x = task.Command(\"x\", run = \"true\")\nworkflow.Autoresearch(tasks = [x])",
                "Autoresearch",
            ),
        ] {
            let error =
                crate::errors::report(&compile_source(source, &file, dir.path()).unwrap_err());
            assert!(error.contains(absent), "{error}");
            assert!(error.contains("workflow.star:"), "{error}");
        }
        std::fs::write(dir.path().join("helper.star"), "def build():\n    gate = task.Route(\"gate\", decider = route.Model(min_confidence = 0.8), questions = {\"ok\": route.Noul(ask = \"ok?\", drop = [\"yes\", \"no\", \"uncertain\"])})\n    return task.Block(\"unit\", tasks = [gate])\n").unwrap();
        compile_source(
            "load(\"helper.star\", \"build\")\nworkflow.Playbook([build()])",
            &file,
            dir.path(),
        )
        .unwrap();
    }

    #[test]
    fn route_members_migrate_every_decider_and_question_kind() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let source = r#"source = command("source", run = "true", emits = {"items": "list"})
model_gate = route("model", decider = model(min_confidence = 0.8), questions = {
    "ok": noul(ask = "ok?", drop = ["yes", "no", "uncertain"]),
    "kind": choice(ask = "kind?", options = ["first", "second"], drop = ["first", "second", "uncertain"]),
    "risk": score(ask = "risk?", levels = ["low", "high"], drop = ["low", "high", "uncertain"]),
})
human_gate = route("human", decider = human(), depends_on = [source], questions = {"items": pick(ask = "items?", source = source.items, multiple = True)})
workflow(type = "playbook", tasks = [source, model_gate, human_gate])
"#;
        let migrated = migrate::migrate_namespaced_and_verify(source, &file, dir.path()).unwrap();
        for member in ["Model", "Human", "Noul", "Choice", "Pick", "Score"] {
            assert!(
                migrated.source.contains(&format!("route.{member}(")),
                "{}",
                migrated.source
            );
        }
        let legacy_route = migrated.source.replace("task.Route(", "route(");
        compile_source(&legacy_route, &file, dir.path()).unwrap();
    }

    #[test]
    fn namespace_migration_leaves_dynamic_workflows_and_shadowed_roots_untouched() {
        let file = std::path::Path::new("workflow.star");
        for source in [
            "workflow(type = lane, tasks = tasks)\n",
            "workflow(tasks = tasks, **options)\n",
            "workflow(*args)\n",
            "workflow = custom\nworkflow(type = \"playbook\", tasks = tasks)\n",
            "route = custom\ndecider = model(min_confidence = 0.8)\n",
        ] {
            assert_eq!(
                migrate::migrate_namespaced(source, file).unwrap().source,
                source
            );
        }
        let source = "def build():\n    return human()\n";
        assert_eq!(
            migrate::migrate_namespaced(source, file).unwrap().source,
            "def build():\n    return route.Human()\n"
        );
    }

    #[test]
    fn route_member_typos_offer_the_correct_member_at_the_call_site() {
        let dir = tempfile::tempdir().unwrap();
        let source = "decider = route.Modle()\nworkflow.Playbook([])\n";
        let error = crate::errors::report(
            &compile_source(source, &dir.path().join("workflow.star"), dir.path()).unwrap_err(),
        );
        assert!(error.contains("Model"), "{error}");
        assert!(error.contains("workflow.star:1:"), "{error}");
    }

    #[test]
    fn the_reference_describes_fixed_workflow_arguments_for_agents() {
        let reference = reference::json();
        let functions = reference["functions"].as_array().unwrap();
        let function = functions
            .iter()
            .find(|function| function["name"] == "workflow.Playbook")
            .unwrap();
        let kwargs = function["kwargs"].as_array().unwrap();
        assert!(kwargs.iter().any(|kwarg| kwarg["name"] == "tasks"));
        assert!(!kwargs.iter().any(|kwarg| kwarg["name"] == "type"));
    }

    #[test]
    fn fixed_workflow_typo_hints_only_offer_accepted_arguments() {
        let dir = tempfile::tempdir().unwrap();
        for (argument, value, suggested) in [
            ("typ", "\"playbook\"", None),
            ("taks", "[x]", Some("tasks")),
        ] {
            let source = format!(
                "x = task.Command(\"x\", run = \"true\")\nworkflow.Playbook(\n    tasks = [x],\n    {argument} = {value},\n)\n"
            );
            let error = crate::errors::report(
                &compile_source(&source, &dir.path().join("workflow.star"), dir.path())
                    .unwrap_err(),
            );
            assert!(
                error.contains("workflow.Playbook() has unknown argument"),
                "{error}"
            );
            assert!(error.contains("workflow.star:4:"), "{error}");
            assert!(!error.contains("did you mean \"type\""), "{error}");
            if let Some(suggested) = suggested {
                assert!(
                    error.contains(&format!("did you mean {suggested:?}")),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn lane_migration_preserves_comments_around_the_removed_argument() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for declaration in [
            "workflow(\n    tasks = [x],  # core pipeline tasks\n    type = \"playbook\",\n)\n",
            "workflow(\n    type = \"playbook\", # fixed lane\n    # pipeline tasks\n    tasks = [x],\n)\n",
            "workflow(\n    tasks = [x], # core pipeline tasks\n    # fixed lane\n    type = \"playbook\" # lane suffix\n)\n",
            "workflow(\n    tasks = [x], # tasks\n    type = \"playbook\", # lane\n    # public result\n    result = x,\n)\n",
            "workflow(\n    type = \"playbook\" # , ' ) ü\n    , tasks = [x],\n)\n",
            "workflow(type = \"playbook\", tasks = [x])\n",
            "workflow(\n    type = # fixed lane\n        \"playbook\",\n    tasks = [x],\n)\n",
        ] {
            for newline in ["\n", "\r\n"] {
                let source = format!("x = task.Command(\"x\", run = \"true\")\n{declaration}")
                    .replace('\n', newline);
                let migrated =
                    migrate::migrate_namespaced_and_verify(&source, &file, dir.path()).unwrap();
                let comments = |source: &str| {
                    source
                        .lines()
                        .filter_map(|line| {
                            line.split_once('#').map(|(_, comment)| comment.to_owned())
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    comments(&migrated.source),
                    comments(&source),
                    "{}",
                    migrated.source
                );
                assert!(migrated.source.contains("workflow.Playbook("));
                assert!(
                    !migrate::migrate_namespaced_and_verify(&migrated.source, &file, dir.path())
                        .unwrap()
                        .changed()
                );
            }
        }
    }

    #[test]
    fn namespaced_route_helpers_preserve_explicit_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        for (decider, question, downstream) in [
            (
                "route.Output(read)",
                "route.Noul(ask = \"ok?\", drop = [\"yes\", \"no\", \"uncertain\"])",
                "",
            ),
            (
                "route.Human()",
                "route.Pick(ask = \"items?\", source = read.items)",
                "",
            ),
            (
                "route.Model(min_confidence = 0.8)",
                "route.Choice(ask = \"items?\", options = read.items)",
                "child = task.Command(\"child\", run = \"true\", when = gate.ok.otherwise())\n",
            ),
        ] {
            let tasks = if downstream.is_empty() {
                "read, gate"
            } else {
                "read, gate, child"
            };
            let source = format!(
                "read = task.Command(\"read\", run = \"true\", emits = {{\"ok\": \"boolean\", \"items\": \"list\"}})\ngate = task.Route(\"gate\", decider = {decider}, questions = {{\"ok\": {question}}}, depends_on = [read])\n{downstream}workflow.Playbook([{tasks}])\n"
            );
            let migrated =
                migrate::migrate_namespaced_and_verify(&source, &file, dir.path()).unwrap();
            assert!(
                migrated.source.contains("depends_on = [read]"),
                "{}",
                migrated.source
            );
            assert!(
                !migrate::migrate_namespaced_and_verify(&migrated.source, &file, dir.path())
                    .unwrap()
                    .changed()
            );
        }
        for helper in [
            "route.Output(read)",
            "route.Choice(options = read.items)",
            "route.Pick(source = read.items)",
        ] {
            let source = format!(
                "route = local\ngate = task.Route(\"gate\", decider = {helper}, questions = {{\"q\": {helper}}}, depends_on = [read])\n"
            );
            assert_eq!(
                migrate::migrate_source(&source, &file).unwrap().source,
                source
            );
        }
    }
}
