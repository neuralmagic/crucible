//! Compiling a pack for what calls need of it: a target's interface, the
//! call tasks of a calling pack, and a finished playbook run's verdict (RFC-0002
//! C-PLAYBOOK-LANE).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use crucible_contract::calls::{
    CallAlias, NodeDetail, NodeStatus, ProgressEdge, ProgressGraph, ProgressNode, TargetInterface,
};
use crucible_contract::emits::{DeclaredFile, EmitWire};
use crucible_contract::pack_tree::{PackTree, TreeDigest};
use crucible_contract::session::{SessionEvent, TaskStatus};
use serde::Deserialize;
use serde_json::Value;

use crate::calls::CallError;

/// A compiled pack: its interface, the task whose output is its result, and its call tasks by
/// template path.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Compiled {
    pub interface: TargetInterface,
    pub result: Option<String>,
    pub calls: BTreeMap<String, CallTask>,
}

/// A call task as the compiled plan declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallTask {
    pub alias: CallAlias,
    pub mapped: bool,
}

#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    result: Option<String>,
    #[serde(default, rename = "task")]
    tasks: Vec<PlanTask>,
}

#[derive(Deserialize)]
struct PlanTask {
    name: String,
    kind: String,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    emits: crucible::plan::ir::Emits,
    #[serde(default)]
    emits_files: Vec<DeclaredFile>,
    #[serde(default)]
    alias: Option<CallAlias>,
    #[serde(default)]
    over: Option<Value>,
    #[serde(default)]
    task: Vec<PlanTask>,
    #[serde(default)]
    catch: Vec<PlanTask>,
    #[serde(default)]
    ensure: Vec<PlanTask>,
}

pub(crate) fn call_template(task: &str) -> String {
    crucible_contract::path::TaskPath::parse(task, |_| true)
        .map_or_else(|_| task.to_string(), |path| path.template().to_string())
}

fn call_tasks(prefix: &str, list: &[PlanTask], calls: &mut BTreeMap<String, CallTask>) {
    for t in list {
        let path = format!("{prefix}{}", t.name);
        if t.kind == "call"
            && let Some(alias) = t.alias.clone()
        {
            calls.insert(
                path.clone(),
                CallTask {
                    alias,
                    mapped: t.over.as_ref().is_some_and(|o| !o.is_null()),
                },
            );
        }
        let inner = format!("{path}/");
        for body in [&t.task, &t.catch, &t.ensure] {
            call_tasks(&inner, body, calls);
        }
    }
}

pub(crate) fn compile(
    root: &Path,
    variant: Option<&crucible::manifest::variant::VariantName>,
) -> Result<Compiled, String> {
    let workflow = crate::playbooks::registry::workflow_source_for(
        root,
        crate::playbooks::registry::PackWorkflowKind::Playbook,
        variant,
    )
    .map_err(|e| e.to_string())?;
    let source = workflow.path;
    let text = std::fs::read_to_string(&source)
        .map_err(|e| format!("reading {}: {e}", source.display()))?;
    let schema = crucible::plan::starlark::declared_params(&text, &source)
        .map_err(|e| crucible::errors::report(&e))?;
    let values = crate::playbooks::preview::effective(
        Some(&schema),
        &BTreeMap::new(),
        crate::playbooks::preview::Unvalued::Placeholder,
    );
    let compiled = crucible::plan::starlark::compile_source_in(
        &text,
        &source,
        crucible::plan::starlark::CompileRoot {
            directory: root,
            edition: workflow.edition,
        },
        &values,
    )
    .map_err(|e| crucible::errors::report(&e))?;
    let plan: Plan = serde_json::from_str(&compiled.canonical_json)
        .map_err(|e| format!("the engine's compiled plan did not parse: {e}"))?;
    Ok(compiled_of(schema, plan))
}

fn compiled_of(params: Value, plan: Plan) -> Compiled {
    let result_task = plan
        .result
        .as_deref()
        .and_then(|r| plan.tasks.iter().find(|t| t.name == r));
    let result = result_task
        .map(|t| {
            t.emits
                .fields()
                .into_iter()
                .map(|(field, ty)| EmitWire {
                    field: field.0.clone(),
                    ty: ty.cloned(),
                })
                .collect()
        })
        .unwrap_or_default();
    let result_files = result_task
        .map(|t| t.emits_files.clone())
        .unwrap_or_default();
    let edges = plan
        .tasks
        .iter()
        .flat_map(|t| {
            t.depends_on.iter().map(|dep| ProgressEdge {
                from: dep.clone(),
                to: t.name.clone(),
            })
        })
        .collect();
    let nodes = plan
        .tasks
        .iter()
        .map(|t| ProgressNode {
            id: t.name.clone(),
            label: t.name.clone(),
            status: NodeStatus::Pending,
            group: None,
            started: None,
            ended: None,
            detail: Some(NodeDetail::PlaybookTask {
                task_kind: t.kind.clone(),
            }),
            link: None,
        })
        .collect();
    let mut calls = BTreeMap::new();
    call_tasks("", &plan.tasks, &mut calls);
    Compiled {
        interface: TargetInterface {
            params,
            result,
            result_files,
            graph: ProgressGraph::bounded(nodes, edges),
        },
        result: plan.result,
        calls,
    }
}

pub(crate) async fn compile_tree(
    tree: crucible_contract::pack_tree::PackTree,
    variant: Option<crucible::manifest::variant::VariantName>,
) -> Result<Compiled, CallError> {
    tokio::task::spawn_blocking(move || {
        let scratch = tempfile::tempdir().context("a scratch dir for the pack")?;
        let root = scratch.path().join("pack");
        crate::playbooks::packs::write_checked_tree(&tree, &root)?;
        Ok::<_, anyhow::Error>(compile(&root, variant.as_ref()))
    })
    .await
    .context("joining the pack compile")??
    .map_err(|e| CallError::Refused(format!("the pack does not compile: {e}")))
}

const CALL_TASKS_KEPT: usize = 256;

type CallTaskKey = (TreeDigest, Option<crucible::manifest::variant::VariantName>);

/// The call tasks of each pack tree and manifest variant compiled so far, oldest dropped first.
#[derive(Clone, Default)]
pub(crate) struct CallTasks {
    kept: Arc<std::sync::Mutex<Kept>>,
}

#[derive(Default)]
struct Kept {
    calls: HashMap<CallTaskKey, Arc<BTreeMap<String, CallTask>>>,
    order: VecDeque<CallTaskKey>,
}

impl Kept {
    fn keep(&mut self, key: CallTaskKey, calls: Arc<BTreeMap<String, CallTask>>) {
        if self.calls.insert(key.clone(), calls).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > CALL_TASKS_KEPT {
            if let Some(oldest) = self.order.pop_front() {
                self.calls.remove(&oldest);
            }
        }
    }
}

impl CallTasks {
    pub(crate) async fn of(
        &self,
        tree: PackTree,
        variant: Option<crucible::manifest::variant::VariantName>,
    ) -> Result<Arc<BTreeMap<String, CallTask>>, CallError> {
        let key = (tree.digest(), variant);
        if let Some(hit) = self
            .kept
            .lock()
            .ok()
            .and_then(|kept| kept.calls.get(&key).cloned())
        {
            return Ok(hit);
        }
        let calls = Arc::new(compile_tree(tree, key.1.clone()).await?.calls);
        if let Ok(mut kept) = self.kept.lock() {
            kept.keep(key, calls.clone());
        }
        Ok(calls)
    }
}

/// A finished playbook run's verdict (RFC-0002 C-PLAYBOOK-LANE), read from its session log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Valid,
    Invalid(String),
}

pub(crate) fn verdict(session: &str) -> Verdict {
    let mut required: Vec<String> = Vec::new();
    let mut settled: BTreeMap<String, TaskStatus> = BTreeMap::new();
    let mut outcome: Option<String> = None;
    for event in session
        .lines()
        .filter_map(crucible_contract::session::decode)
    {
        match event {
            SessionEvent::PlanAdmitted { tasks, .. } => {
                required = tasks
                    .into_iter()
                    .filter(|t| t.required && t.stage != "epilogue")
                    .map(|t| t.name)
                    .collect();
            }
            SessionEvent::TaskResult { task, status, .. } => {
                settled.insert(task, status);
            }
            SessionEvent::Shutdown { outcome: o, .. } => outcome = Some(o),
            _ => {}
        }
    }
    let Some(outcome) = outcome else {
        return Verdict::Invalid("the run recorded no shutdown".to_string());
    };
    if outcome == "budget" {
        return Verdict::Invalid("the run exhausted a ceiling".to_string());
    }
    let complete = outcome == "complete";
    for task in &required {
        match settled.get(task) {
            Some(TaskStatus::Pass | TaskStatus::NotTaken | TaskStatus::Skipped) => {}
            Some(status) => {
                return Verdict::Invalid(format!(
                    "required task {task} settled {}",
                    status.as_str()
                ));
            }
            None if complete => {}
            None => {
                return Verdict::Invalid(format!(
                    "required task {task} never settled (the run ended {outcome})"
                ));
            }
        }
    }
    Verdict::Valid
}

#[cfg(test)]
mod tests {
    use crate::calls::compile::*;
    use crate::testing::fixtures::write_playbook_pack;

    #[test]
    fn a_pack_compiles_to_its_params_result_and_graph() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            "params = {\"pr\": {\"type\": \"int\", \"required\": True}}\n\
             scan = command(name = \"scan\", run = \"true\")\n\
             report = command(name = \"report\", run = \"true\", depends_on = [scan], \
             emits = {\"verdict\": \"string\"}, emits_files = [\"report.md\"])\n\
             workflow(type = \"playbook\", tasks = [scan, report], result = report)\n",
        );
        let compiled = compile(&root, None).expect("compiles");
        assert_eq!(compiled.result.as_deref(), Some("report"));
        assert!(compiled.calls.is_empty());
        let interface = &compiled.interface;
        assert!(
            interface.params["properties"]["pr"].is_object(),
            "{}",
            interface.params
        );
        assert_eq!(interface.result.len(), 1);
        assert_eq!(interface.result[0].field, "verdict");
        assert!(interface.result[0].ty.is_some());
        assert_eq!(interface.result_files[0].path, "report.md");
        let ids: Vec<&str> = interface
            .graph
            .nodes
            .iter()
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(ids, ["scan", "report"]);
        assert!(
            interface
                .graph
                .nodes
                .iter()
                .all(|n| n.status == NodeStatus::Pending)
        );
        assert_eq!(interface.graph.edges.len(), 1);
        assert_eq!(
            compile(&root, None).expect("again").interface.digest().ok(),
            interface.digest().ok(),
            "the same pack compiles to the same interface"
        );
    }

    #[test]
    fn a_pack_with_no_result_has_an_empty_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = write_playbook_pack(
            dir.path(),
            "a = command(name = \"a\", run = \"true\")\n\
             workflow(type = \"playbook\", tasks = [a])\n",
        );
        let compiled = compile(&root, None).expect("compiles");
        assert_eq!(compiled.result, None);
        assert!(compiled.interface.result.is_empty());
        assert!(compiled.interface.result_files.is_empty());
    }

    #[test]
    fn a_plans_call_tasks_carry_their_alias_and_whether_they_map() {
        let plan: Plan = serde_json::from_value(serde_json::json!({
            "task": [
                {"name": "prep", "kind": "command", "run": "true"},
                {"name": "ask", "kind": "call", "alias": "child", "target": "playbook"},
                {"name": "each", "kind": "call", "alias": "child", "target": "playbook",
                 "over": {"task": "prep", "field": "items"}, "max_fanout": 4},
            ]
        }))
        .expect("plan");
        let compiled = compiled_of(serde_json::json!({}), plan);
        let child = CallAlias::parse("child").expect("alias");
        assert_eq!(
            compiled.calls.get("ask"),
            Some(&CallTask {
                alias: child.clone(),
                mapped: false
            })
        );
        assert_eq!(
            compiled.calls.get("each"),
            Some(&CallTask {
                alias: child,
                mapped: true
            })
        );
        assert!(!compiled.calls.contains_key("prep"));
    }

    #[test]
    fn a_call_task_inside_a_block_is_named_by_its_template_path() {
        let call = |name: &str, over: serde_json::Value| {
            serde_json::json!({"name": name, "kind": "call", "alias": "child",
                               "target": "playbook", "over": over})
        };
        let plan: Plan = serde_json::from_value(serde_json::json!({
            "task": [
                {"name": "prep", "kind": "command", "run": "true"},
                {"name": "trials", "kind": "block", "over": ["a", "b"],
                 "task": [
                     call("ask", serde_json::Value::Null),
                     {"name": "inner", "kind": "block",
                      "task": [call("each", serde_json::json!({"task": "ask", "field": "items"}))]},
                 ],
                 "catch": [call("triage", serde_json::Value::Null)],
                 "ensure": [call("tidy", serde_json::Value::Null)]},
            ]
        }))
        .expect("plan");
        let compiled = compiled_of(serde_json::json!({}), plan);
        let mapped: Vec<(&str, bool)> = compiled
            .calls
            .iter()
            .map(|(name, call)| (name.as_str(), call.mapped))
            .collect();
        assert_eq!(
            mapped,
            [
                ("trials/ask", false),
                ("trials/inner/each", true),
                ("trials/tidy", false),
                ("trials/triage", false),
            ],
            "a call inside a mapped block runs once per frame, and is mapped only by its own over"
        );
        assert_eq!(compiled.interface.graph.nodes.len(), 2, "the root list");
        for (dispatched, template) in [
            ("ask", "ask"),
            ("trials[a]/ask", "trials/ask"),
            ("trials[b]/inner/each", "trials/inner/each"),
            ("search[round-3]/fix[x/y]/ask", "search/fix/ask"),
        ] {
            assert_eq!(call_template(dispatched), template, "{dispatched}");
        }
    }

    #[test]
    fn a_real_runs_blocks_settle_its_verdict_on_its_root_rows() {
        let fixture = include_str!("../../../crucible/tests/fixtures/blocks-session.jsonl");
        assert_eq!(verdict(fixture), Verdict::Valid);
        let failed: String = fixture
            .lines()
            .map(
                |line| match line.contains(r#""task":"ship","status":"pass""#) {
                    true => line.replace(r#""status":"pass""#, r#""status":"fail""#),
                    false => line.to_string(),
                },
            )
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(
            verdict(&failed),
            Verdict::Invalid("required task ship settled fail".to_string())
        );
    }

    fn session(lines: &[&str]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    const PLAN: &str = r#"{"v":1,"kind":"plan_admitted","plan_version":1,"budget_usd":1.0,"tasks":[{"name":"a","kind":"command","required":true},{"name":"b","kind":"command","required":true},{"name":"tip","kind":"command","required":false},{"name":"wrap","kind":"command","required":true,"stage":"epilogue"}]}"#;

    #[test]
    fn a_run_is_valid_only_when_its_required_main_graph_passed() {
        let pass =
            |t: &str| format!(r#"{{"v":1,"kind":"task_result","task":"{t}","status":"pass"}}"#);
        let fail =
            |t: &str| format!(r#"{{"v":1,"kind":"task_result","task":"{t}","status":"fail"}}"#);
        let shutdown =
            |o: &str| format!(r#"{{"v":1,"kind":"shutdown","outcome":"{o}","reason":""}}"#);
        assert_eq!(
            verdict(&session(&[
                PLAN,
                &pass("a"),
                &pass("b"),
                &fail("tip"),
                &fail("wrap"),
                &shutdown("finished")
            ])),
            Verdict::Valid,
            "advisory and epilogue failures leave the verdict alone"
        );
        assert_eq!(
            verdict(&session(&[
                PLAN,
                &pass("a"),
                &fail("b"),
                &shutdown("error")
            ])),
            Verdict::Invalid("required task b settled fail".into())
        );
        assert_eq!(
            verdict(&session(&[PLAN, &pass("a"), &shutdown("complete")])),
            Verdict::Valid,
            "early completion leaves undispatched tasks out"
        );
        assert_eq!(
            verdict(&session(&[PLAN, &fail("a"), &shutdown("complete")])),
            Verdict::Invalid("required task a settled fail".into()),
            "early completion does not launder an earlier failure"
        );
        assert!(matches!(
            verdict(&session(&[PLAN, &pass("a"), &shutdown("stopped")])),
            Verdict::Invalid(why) if why.contains("never settled")
        ));
        assert!(matches!(
            verdict(&session(&[PLAN, &pass("a"), &pass("b"), &shutdown("budget")])),
            Verdict::Invalid(why) if why.contains("ceiling")
        ));
        assert!(matches!(
            verdict(&session(&[PLAN, &pass("a"), &pass("b")])),
            Verdict::Invalid(why) if why.contains("no shutdown")
        ));
    }

    fn pack(workflow: &str) -> PackTree {
        use crucible_contract::calls::{CallsLock, LOCK_VERSION, LockedCall, Pin};
        let locked = LockedCall::new(
            Pin::Revision {
                playbook: "triage".into(),
                digest: "sha256:0".into(),
            },
            TargetInterface {
                params: serde_json::json!({"type": "object", "properties": {}, "required": []}),
                result: vec![],
                result_files: vec![],
                graph: Default::default(),
            },
        )
        .expect("locked");
        let lock = CallsLock {
            version: LOCK_VERSION,
            calls: BTreeMap::from([(CallAlias::parse("ask").expect("alias"), locked)]),
        }
        .render()
        .expect("lock");
        PackTree::from_pairs(&[
            (
                "crucible.toml",
                b"[agent]\n\n[workflow]\ntype = \"playbook\"\nfile = \"workflow.star\"\n",
            ),
            ("workflow.star", workflow.as_bytes()),
            ("calls.lock", lock.as_bytes()),
        ])
        .expect("tree")
    }

    const CALLING: &str = concat!(
        "params = {}\n",
        "load(\"@crucible//calls\", \"playbook\")\n",
        "hello = command(name = \"hello\", run = \"echo hello\")\n",
        "ask = call(name = \"ask\", target = playbook(\"triage\"), params = {})\n",
        "workflow(type = \"playbook\", tasks = [hello, ask], result = hello)\n",
    );

    #[tokio::test]
    async fn a_pack_tree_compiles_once_for_its_call_tasks() {
        let tasks = CallTasks::default();
        let first = tasks.of(pack(CALLING), None).await.expect("compiles");
        assert_eq!(first.get("ask").map(|t| t.mapped), Some(false));
        assert!(!first.contains_key("hello"));
        let again = tasks.of(pack(CALLING), None).await.expect("kept");
        assert!(Arc::ptr_eq(&first, &again));
        let shared = tasks.clone();
        let other = shared
            .of(pack(&CALLING.replace("echo hello", "echo again")), None)
            .await
            .expect("compiles");
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(tasks.kept.lock().unwrap().calls.len(), 2);
    }

    #[tokio::test]
    async fn a_pack_that_does_not_compile_is_refused_every_time_and_never_kept() {
        let tasks = CallTasks::default();
        for _ in 0..2 {
            assert!(matches!(
                tasks.of(pack("workflow(\n"), None).await,
                Err(CallError::Refused(note)) if note.starts_with("the pack does not compile")
            ));
        }
        assert!(tasks.kept.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn the_oldest_compiled_pack_is_dropped_past_the_cap() {
        let mut kept = Kept::default();
        let key = |n: usize| {
            let name = format!("f{n}");
            let digest = PackTree::from_pairs(&[(name.as_str(), b"x".as_slice())])
                .expect("tree")
                .digest();
            (digest, None)
        };
        for n in 0..=CALL_TASKS_KEPT {
            kept.keep(key(n), Arc::new(BTreeMap::new()));
        }
        kept.keep(key(3), Arc::new(BTreeMap::new()));
        assert_eq!(kept.calls.len(), CALL_TASKS_KEPT);
        assert_eq!(kept.order.len(), CALL_TASKS_KEPT);
        assert!(!kept.calls.contains_key(&key(0)));
        assert!(kept.calls.contains_key(&key(1)));
        assert!(kept.calls.contains_key(&key(CALL_TASKS_KEPT)));
    }
}
