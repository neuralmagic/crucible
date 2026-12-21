//! Compile a pack tree with the pinned engine and return everything the import wizard's preview
//! gate shows: the params schema the launch form renders, the graph of the compiled plan, and the
//! engine's diagnostics verbatim.
//!
//! The tree is any local directory — a fetched checkout's pack subtree — so one function serves
//! both the import flow and anything else that needs to see a pack before it is registered.
//! Nothing here writes the registry: a refused compile is a preview that carries the engine's
//! `file:line:col` error, not a failed registration.

use crate::playbooks::plan_graph::{WorkflowGraphDto, graph_from_compiled, graph_from_sketch};
use crate::playbooks::registry::RegisterError;
use anyhow::Context;
use crucible::plan::starlark::gate::Gates;
use crucible::plan::starlark::params::ParamType;
use crucible::plan::starlark::{CompileRoot, check_file_in, declared_params};
use std::collections::BTreeMap;
use std::path::Path;

/// What the preview gate renders. Every field is optional because a pack that does not compile
/// still has a preview to show: its diagnostics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PackPreview {
    /// The engine's params JSON Schema, the same document registration stores.
    pub params_schema: Option<serde_json::Value>,
    pub schema_digest: Option<String>,
    /// The compiled plan reduced to nodes and edges.
    pub graph: Option<WorkflowGraphDto>,
    /// The engine's stderr, verbatim, for whichever step refused.
    pub diagnostics: Vec<String>,
    pub warnings: Vec<String>,
    /// The substrate the pack's `[agent]` asks for. `None` when the manifest did not parse.
    pub agent: Option<crate::playbooks::dispatch::PackAgent>,
    /// The credentials the pack's manifest declares. A binding is the only thing that maps one of
    /// these names to a value, so the gate shows them before anything is registered.
    pub declared_secrets: Vec<crate::secrets::manifest::DeclaredSecret>,
    /// The exposure the pinned engine computed: where a run of this pack may write and what reach
    /// it holds. `None` when the manifest could not be loaded; the diagnostics say why.
    pub exposure: Option<crate::playbooks::exposure::Exposure>,
    pub exposure_digest: Option<String>,
}

/// What a required parameter with no value means to a compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unvalued {
    /// The engine's refusal is the preview: the import wizard's gate, where the form is what
    /// supplies the value and the diagnostic is what asks for it.
    Refuse,
    /// A synthesized value stands in, so the graph and the schema derive anyway: compile-on-save,
    /// where the pack is being written and nobody has typed a value yet.
    Placeholder,
}

/// The value each declared param compiles with: the caller's, else the pack's own declared
/// default, else — under [`Unvalued::Placeholder`] — a stand-in derived from its declaration. A
/// pack whose optional params carry defaults compiles with no values supplied at all.
pub(crate) fn effective(
    schema: Option<&serde_json::Value>,
    params: &BTreeMap<String, String>,
    unvalued: Unvalued,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let properties = schema
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.as_object());
    let gates = schema.map(Gates::of_schema).unwrap_or_default();
    let effect = gates.in_effect(|name| {
        let property = properties?.get(name)?;
        match params.get(name) {
            Some(raw) => ParamType::from_schema(property)
                .read(raw)
                .ok()
                .map(|value| value.json()),
            None => property.get("default").cloned(),
        }
    });
    if let Some(properties) = properties {
        for (name, property) in properties {
            if !effect.takes(name) {
                continue;
            }
            if let Some(default) = property.get("default").and_then(|d| d.as_str()) {
                out.insert(name.clone(), default.to_string());
            }
        }
    }
    out.extend(
        params
            .iter()
            .filter(|(name, _)| properties.is_some_and(|p| p.contains_key(name.as_str())))
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    if unvalued == Unvalued::Refuse {
        return out;
    }
    let required = schema
        .and_then(|s| s.get("required"))
        .and_then(|r| r.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    for name in required.iter().filter_map(|n| n.as_str()) {
        if out.contains_key(name) {
            continue;
        }
        let Some(property) = properties.and_then(|p| p.get(name)) else {
            continue;
        };
        if let Some(value) = crucible::plan::starlark::placeholder::placeholder(name, property) {
            out.insert(name.to_string(), value);
        }
    }
    out
}

/// Compile `pack_root` through the linked engine and collect the preview. `Err` is a tree that is
/// not a pack at all (no manifest, no playbook workflow, no source file); a source the engine
/// refuses is an `Ok` preview whose diagnostics carry the refusal. Blocking — callers
/// spawn_blocking.
pub fn preview_pack(
    pack_root: &Path,
    params: &BTreeMap<String, String>,
    unvalued: Unvalued,
    variant: Option<&crucible::manifest::variant::VariantName>,
) -> Result<PackPreview, RegisterError> {
    let workflow = crate::playbooks::registry::workflow_source(pack_root, variant)?;
    let source = workflow.path;
    let mut preview = PackPreview {
        agent: crate::playbooks::dispatch::pack_agent(pack_root, variant).ok(),
        ..PackPreview::default()
    };
    match crate::secrets::manifest::declared_secrets(pack_root, variant) {
        Ok(declared) => preview.declared_secrets = declared,
        Err(e) => preview.diagnostics.push(format!("{e:#}")),
    }
    match crate::playbooks::exposure::extract(pack_root, None, variant) {
        Ok(exposure) => {
            preview.exposure_digest = Some(exposure.digest().map_err(RegisterError::Internal)?);
            preview.exposure = Some(exposure);
        }
        Err(e) => preview.diagnostics.push(format!("{e}")),
    }

    let text = std::fs::read_to_string(&source)
        .with_context(|| format!("reading {}", source.display()))
        .map_err(RegisterError::Internal)?;
    match declared_params(&text, &source) {
        Ok(schema) => {
            preview.schema_digest = Some(
                crate::playbooks::registry::schema_digest(&schema)
                    .map_err(RegisterError::Internal)?,
            );
            preview.params_schema = Some(schema);
        }
        Err(e) => {
            preview.diagnostics.push(crucible::errors::report(&e));
            return Ok(preview);
        }
    }

    let params = effective(preview.params_schema.as_ref(), params, unvalued);
    let checked = check_file_in(
        &source,
        CompileRoot {
            directory: pack_root,
            edition: workflow.edition,
        },
        &params,
    );
    preview
        .warnings
        .extend(checked.warnings.iter().map(ToString::to_string));
    let compiled = match checked.outcome {
        Ok(compiled) => compiled,
        Err(e) => {
            preview.diagnostics.extend(
                e.each()
                    .into_iter()
                    .map(|error| crucible::errors::report(error)),
            );
            if let Some(sketch) = &checked.sketch
                && let Ok(graph) = graph_from_sketch(sketch)
            {
                preview.graph = Some(graph);
            }
            return Ok(preview);
        }
    };

    if let Some(err) =
        crucible::manifest::agent::undeclared_sandbox(&compiled.workflow.tasks, |name| {
            preview
                .agent
                .as_ref()
                .is_some_and(|agent| agent.sandboxes.contains_key(name))
        })
    {
        preview.diagnostics.push(err.to_string());
    }
    match graph_from_compiled(compiled.canonical_json.as_bytes()) {
        Ok(graph) => preview.graph = Some(graph),
        Err(message) => preview.diagnostics.push(message),
    }
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixtures::{
        WORKFLOW_BROKEN, WORKFLOW_NO_PARAMS, WORKFLOW_TOPIC, schema_of, write_playbook_pack,
    };

    #[test]
    fn a_task_naming_an_undeclared_sandbox_is_a_preview_diagnostic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            "a = agent(name = \"analyze\", prompt = \"p\", sandbox = \"rust\")\n\
             b = agent(name = \"file\", prompt = \"p\", sandbox = \"go\")\n\
             workflow(type = \"playbook\", tasks = [a, b])\n",
        );
        let manifest = root.join("crucible.toml");
        let text = std::fs::read_to_string(&manifest).expect("manifest");
        std::fs::write(
            &manifest,
            format!("{text}\n[agent.sandbox.go]\nimage = \"ghcr.io/acme/go@sha256:bb\"\n"),
        )
        .expect("manifest");
        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert_eq!(
            preview.diagnostics,
            [r#"task "analyze" runs in sandbox "rust", which no [agent.sandbox.rust] declares"#],
        );
    }

    #[test]
    fn a_compiling_pack_previews_a_schema_a_digest_and_a_graph() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(dir.path(), WORKFLOW_TOPIC);

        let values = BTreeMap::from([("topic".to_string(), "fences".to_string())]);
        let preview = preview_pack(&root, &values, Unvalued::Refuse, None).expect("previews");
        assert_eq!(preview.params_schema, Some(schema_of(WORKFLOW_TOPIC)));
        assert!(preview.schema_digest.is_some_and(|d| !d.is_empty()));
        let graph = preview.graph.expect("the graph rides the preview");
        assert_eq!(graph.result.as_deref(), Some("hello"));
        assert_eq!(
            graph
                .nodes
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>(),
            vec!["hello"]
        );
        assert!(preview.diagnostics.is_empty(), "{:?}", preview.diagnostics);
    }

    #[test]
    fn a_pack_with_typed_emits_previews_its_graph() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            concat!(
                "scan = command(name = \"scan\", run = \"true\", ",
                "emits = {\"targets\": \"list\", \"tier\": [\"high\", \"low\"]})\n",
                "audit = command(name = \"audit\", run = \"true\", depends_on = [scan], ",
                "over = scan.targets, max_fanout = 4, emits = [\"note\"])\n",
                "workflow(type = \"playbook\", tasks = [scan, audit], result = audit)\n",
            ),
        );

        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert!(preview.diagnostics.is_empty(), "{:?}", preview.diagnostics);
        let graph = preview.graph.expect("the graph rides the preview");
        let emits = |name: &str| {
            graph
                .nodes
                .iter()
                .find(|n| n.name == name)
                .map(|n| n.emits.clone())
                .expect("the node")
        };
        assert_eq!(emits("scan"), ["targets", "tier"]);
        assert_eq!(emits("audit"), ["note"]);
    }

    #[test]
    fn every_error_of_a_refused_compile_is_its_own_diagnostic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            "a = agent(name = \"a\", prompt = \"p\", effort = \"hgih\")\n\
             b = command(name = \"b\", run = \"true\", depends_on = [a], join = \"some\")\n\
             workflow(type = \"playbook\", tasks = [a, b])\n",
        );
        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert_eq!(preview.diagnostics.len(), 2, "{:?}", preview.diagnostics);
        assert!(
            preview.diagnostics[0].contains("workflow.star:1:")
                && preview.diagnostics[0].contains("hgih"),
            "{:?}",
            preview.diagnostics
        );
        assert!(
            preview.diagnostics[1].contains("workflow.star:2:")
                && preview.diagnostics[1].contains("\"some\""),
            "{:?}",
            preview.diagnostics
        );
    }

    #[test]
    fn a_refused_compile_keeps_the_schema_and_carries_the_engine_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(dir.path(), WORKFLOW_BROKEN);

        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert!(preview.params_schema.is_some(), "the form still renders");
        assert_eq!(preview.graph, None, "no graph without a compiled plan");
        assert_eq!(preview.diagnostics.len(), 1, "{:?}", preview.diagnostics);
        assert!(
            preview.diagnostics[0].contains("workflow.star:3:39"),
            "the engine's anchored diagnostic rides verbatim: {:?}",
            preview.diagnostics
        );
        assert!(
            preview.diagnostics[0].contains("dpeth"),
            "the span alone is not a diagnostic: the source chain names the identifier: {:?}",
            preview.diagnostics
        );
    }

    /// A required param with no value is the engine's refusal, and the form still renders.
    #[test]
    fn an_unvalued_required_param_is_a_diagnostic_not_a_graph() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(dir.path(), WORKFLOW_TOPIC);

        let bare = preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert!(bare.params_schema.is_some());
        assert_eq!(bare.graph, None);
        assert!(
            bare.diagnostics.iter().any(|d| d.contains("topic")),
            "{:?}",
            bare.diagnostics
        );

        let filled =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Placeholder, None).expect("previews");
        assert!(filled.diagnostics.is_empty(), "{:?}", filled.diagnostics);
        assert!(
            filled.graph.is_some(),
            "a placeholder stands in for the unvalued required param"
        );
    }

    /// A source the engine refuses before it can read a params block previews nothing but its
    /// error.
    #[test]
    fn a_failing_params_extraction_previews_nothing_but_its_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(dir.path(), &format!("x = {}1\n", "lambda: ".repeat(4800)));

        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert_eq!(preview.params_schema, None);
        assert_eq!(preview.schema_digest, None);
        assert_eq!(preview.graph, None);
        assert_eq!(preview.diagnostics.len(), 1, "{:?}", preview.diagnostics);
        assert!(
            preview.diagnostics[0].contains("levels deep"),
            "{:?}",
            preview.diagnostics
        );
    }

    /// A directory that is not a pack is an error, not an empty preview: the wizard's 422 is what
    /// tells the importer they picked the wrong path.
    #[test]
    fn a_tree_without_a_playbook_manifest_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = preview_pack(dir.path(), &BTreeMap::new(), Unvalued::Refuse, None)
            .expect_err("refused");
        assert!(matches!(err, RegisterError::Invalid(_)), "{err:#}");
    }

    /// The reduction is a claim about the engine's compiled-plan JSON: every node kind, dependency
    /// edge, and agent field the studio draws comes through.
    #[test]
    fn a_parameterized_pack_previews_its_whole_graph() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            concat!(
                "params = {\n",
                "    \"repo\": {\"type\": \"string\", \"required\": True, \"pattern\": \"^[a-z]+/[a-z]+$\"},\n",
                "    \"limit\": {\"type\": \"string\", \"default\": \"6\"},\n",
                "}\n",
                "s = command(name = \"s\", run = \"true\")\n",
                "t = command(name = \"t\", run = \"true\", depends_on = [s])\n",
                "a = agent(name = \"a\", prompt = \"go\", model = \"opus\", effort = \"high\", depends_on = [t])\n",
                "workflow(type = \"playbook\", tasks = [s, t, a])\n",
            ),
        );

        let values = BTreeMap::from([("repo".to_string(), "owner/pack".to_string())]);
        let preview = preview_pack(&root, &values, Unvalued::Refuse, None).expect("previews");
        assert!(preview.diagnostics.is_empty(), "{:?}", preview.diagnostics);
        let schema = preview.params_schema.expect("schema");
        assert_eq!(schema["required"], serde_json::json!(["repo"]));
        assert_eq!(schema["properties"]["limit"]["default"], "6");
        let graph = preview.graph.expect("graph");
        assert_eq!(graph.workflow_type, "playbook");
        assert_eq!(
            graph
                .nodes
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>(),
            vec!["s", "t", "a"]
        );
        assert_eq!(
            graph.nodes[1].kind,
            crate::playbooks::plan_graph::TaskKind::Command
        );
        assert_eq!(
            graph.nodes[1]
                .command
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("true")
        );
        assert_eq!(
            graph.nodes[2].kind,
            crate::playbooks::plan_graph::TaskKind::Agent
        );
        assert_eq!(graph.nodes[2].model.as_deref(), Some("opus"));
        assert_eq!(graph.nodes[2].effort.as_deref(), Some("high"));
        assert_eq!(graph.nodes[2].prompt.as_deref(), Some("go"));
        assert_eq!(
            graph.edges,
            vec![
                crate::playbooks::plan_graph::GraphEdgeDto {
                    from: "s".to_string(),
                    to: "t".to_string(),
                    join: crate::playbooks::plan_graph::Join::All,
                    required: true,
                    when: None,
                    condition: None,
                    aligned: false,
                    keyed: Vec::new(),
                },
                crate::playbooks::plan_graph::GraphEdgeDto {
                    from: "t".to_string(),
                    to: "a".to_string(),
                    join: crate::playbooks::plan_graph::Join::All,
                    required: true,
                    when: None,
                    condition: None,
                    aligned: false,
                    keyed: Vec::new(),
                }
            ],
            "the dependency edge is drawn"
        );
    }

    /// A gated param's default is not a supplied value while its gate is off, so the engine does
    /// not refuse a preview the launch form would have compiled.
    #[test]
    fn a_gated_default_is_supplied_only_while_its_gate_is_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            concat!(
                "params = {\n",
                "    \"override_branch\": {\"type\": \"bool\", \"default\": False},\n",
                "    \"target_branch\": {\"type\": \"string\", \"default\": \"\", \"enabled_by\": \"override_branch\"},\n",
                "}\n",
                "s = command(name = \"s\", run = \"true\")\n",
                "workflow(type = \"playbook\", tasks = [s])\n",
            ),
        );

        for values in [
            BTreeMap::new(),
            BTreeMap::from([("override_branch".to_string(), "true".to_string())]),
        ] {
            let preview = preview_pack(&root, &values, Unvalued::Refuse, None).expect("previews");
            assert!(
                preview.diagnostics.is_empty(),
                "{values:?}: {:?}",
                preview.diagnostics
            );
            assert!(preview.graph.is_some(), "{values:?}");
        }
    }

    #[test]
    fn a_disabled_by_default_is_supplied_only_while_its_gate_is_off() {
        let schema: serde_json::Value = serde_json::from_str(
            r#"{"properties":{"auto_release":{"type":"boolean","default":true},
                "target_release":{"type":"string","default":"","x-disabled-by":"auto_release"}}}"#,
        )
        .expect("fixture");
        assert_eq!(
            effective(Some(&schema), &BTreeMap::new(), Unvalued::Refuse),
            BTreeMap::new()
        );
        let off = BTreeMap::from([("auto_release".to_string(), "false".to_string())]);
        assert_eq!(
            effective(Some(&schema), &off, Unvalued::Refuse),
            BTreeMap::from([
                ("auto_release".to_string(), "false".to_string()),
                ("target_release".to_string(), String::new()),
            ])
        );
    }

    #[test]
    fn a_default_behind_a_gate_out_of_effect_is_not_supplied() {
        let schema: serde_json::Value = serde_json::from_str(
            r#"{"properties":{"change_type":{"type":"string","default":"bugfix","enum":["bugfix","feature"]},
                "auto":{"type":"boolean","default":true,"x-enabled-by":{"change_type":"bugfix"}},
                "release":{"type":"string","default":"","x-disabled-by":"auto"},
                "note":{"type":"string","default":"","x-enabled-by":"auto"}}}"#,
        )
        .expect("fixture");
        assert_eq!(
            effective(Some(&schema), &BTreeMap::new(), Unvalued::Refuse),
            BTreeMap::from([
                ("change_type".to_string(), "bugfix".to_string()),
                ("note".to_string(), String::new()),
            ])
        );
        let feature = BTreeMap::from([("change_type".to_string(), "feature".to_string())]);
        assert_eq!(
            effective(Some(&schema), &feature, Unvalued::Refuse),
            BTreeMap::from([
                ("change_type".to_string(), "feature".to_string()),
                ("release".to_string(), String::new()),
            ])
        );
    }

    /// A pack with no parameters compiles with nothing supplied.
    #[test]
    fn a_pack_without_params_needs_no_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(dir.path(), WORKFLOW_NO_PARAMS);
        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Refuse, None).expect("previews");
        assert!(preview.diagnostics.is_empty(), "{:?}", preview.diagnostics);
        assert_eq!(preview.params_schema, Some(schema_of(WORKFLOW_NO_PARAMS)));
        assert!(preview.graph.is_some());
    }

    /// A supplied value wins over the placeholder, and a required param with no value only gets
    /// one under `Placeholder`.
    #[test]
    fn a_placeholder_fills_only_an_unvalued_required_param() {
        let schema: serde_json::Value = serde_json::from_str(
            r#"{"properties":{"topic":{"type":"string"},"depth":{"type":"string","default":"deep"}},
                "required":["topic"]}"#,
        )
        .expect("fixture");
        assert_eq!(
            effective(Some(&schema), &BTreeMap::new(), Unvalued::Refuse),
            BTreeMap::from([("depth".to_string(), "deep".to_string())])
        );
        assert_eq!(
            effective(Some(&schema), &BTreeMap::new(), Unvalued::Placeholder),
            BTreeMap::from([
                ("depth".to_string(), "deep".to_string()),
                ("topic".to_string(), "<topic>".to_string()),
            ])
        );
        let supplied = BTreeMap::from([("topic".to_string(), "fences".to_string())]);
        assert_eq!(
            effective(Some(&schema), &supplied, Unvalued::Placeholder),
            BTreeMap::from([
                ("depth".to_string(), "deep".to_string()),
                ("topic".to_string(), "fences".to_string()),
            ])
        );
    }

    /// Only params the pack declares reach the compiler.
    #[test]
    fn undeclared_values_are_dropped_before_the_engine_sees_them() {
        let schema: serde_json::Value =
            serde_json::from_str(r#"{"properties":{"topic":{},"depth":{}}}"#).expect("fixture");
        let supplied = BTreeMap::from([
            ("topic".to_string(), "fences".to_string()),
            ("stray".to_string(), "value".to_string()),
        ]);
        assert_eq!(
            effective(Some(&schema), &supplied, Unvalued::Refuse),
            BTreeMap::from([("topic".to_string(), "fences".to_string())])
        );
        assert_eq!(
            effective(Some(&serde_json::json!({})), &supplied, Unvalued::Refuse),
            BTreeMap::new()
        );
        assert_eq!(
            effective(None, &supplied, Unvalued::Refuse),
            BTreeMap::new()
        );
    }

    #[test]
    fn a_broken_pack_previews_a_sketched_graph_with_broken_nodes_and_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            "a = command(name = \"a\", run = \"true\")\n\
             b = command(name = \"b\", run = \"true\", depends_on = [a], bogus = 1)\n\
             c = command(name = \"c\", run = \"true\", depends_on = [b])\n\
             workflow(type = \"playbook\", tasks = [a, b, c])\n",
        );
        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Placeholder, None).expect("previews");
        assert!(!preview.diagnostics.is_empty());
        let graph = preview.graph.expect("sketched graph rides the preview");
        assert!(graph.sketched);
        let b = graph
            .nodes
            .iter()
            .find(|node| node.name == "b")
            .expect("broken task b is in the sketch");
        assert!(b.broken);
        assert!(
            b.errors.iter().any(|e| e.contains("bogus")),
            "{:?}",
            b.errors
        );
        assert!(
            !graph
                .nodes
                .iter()
                .find(|node| node.name == "a")
                .expect("a")
                .broken
        );
    }

    #[test]
    fn a_pack_with_deprecated_arguments_previews_compiler_warnings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            "a = command(name = \"a\", run = \"true\", emits = {\"items\": \"list\"})\n\
             b = command(name = \"b\", run = \"true\", over = a.items, max_fanout = 2)\n\
             workflow(type = \"playbook\", tasks = [a, b])\n",
        );
        let preview =
            preview_pack(&root, &BTreeMap::new(), Unvalued::Placeholder, None).expect("previews");
        assert!(preview.diagnostics.is_empty(), "{:?}", preview.diagnostics);
        assert!(
            preview.warnings.iter().any(|w| w.contains("max_fanout")),
            "{:?}",
            preview.warnings
        );
    }
}
