//! The typed graph document a compiled plan reduces to: nodes, edges, and the per-task metadata a
//! renderer needs to draw them (kind, advisory tasks, join mode, isolation, fan-out, routing).
//!
//! The linked engine's compiled plan (`canonical_json`, what `crucible plan compile-workflow`
//! prints) is the input; nothing else in the controller
//! interprets a plan's semantics, and nothing here does either — the reduction is structural, so a
//! kind, join or needs value this build does not know still rides to the client as itself.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What executes a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    Agent,
    Command,
    Engine,
    Route,
    Call,
    Block,
    #[serde(other)]
    Other,
}

/// The target a call task dispatches, by its `[calls]` alias and kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CallDto {
    pub alias: String,
    pub target: crucible_contract::calls::CallKind,
}

/// Which of a task's dependencies have to be admitted before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Needs {
    Any,
    All,
    #[serde(other)]
    Other,
}

/// Which of a task's dependencies have to have passed before it runs. `Settled` waits for every
/// dependency to reach a terminal status and runs whatever they settled as; a source spells it
/// `finished` or `settled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Join {
    All,
    Passed,
    #[serde(alias = "finished")]
    Settled,
    #[serde(other)]
    Other,
}

/// A task mapped over a producer's emitted field: one instance per item, capped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FanOutDto {
    /// The task whose emitted field is mapped over.
    pub over_task: String,
    pub over_field: String,
    /// The instance cap the pack declared, if any.
    pub max_fanout: Option<u32>,
}

/// A task that runs only on some answers to one question of a route it depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WhenDto {
    pub route: String,
    pub question: String,
    pub labels: Vec<String>,
}

/// A task mapped over a list its source gives, or run a given number of times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GivenDto {
    #[serde(default)]
    #[schema(required = true)]
    pub items: Vec<String>,
    pub repeat: Option<u32>,
    pub max_fanout: Option<u32>,
}

/// Which of its block's lists holds a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Task,
    Catch,
    Ensure,
}

/// What a block declares beyond its lists, its tasks named by template path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BlockDto {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub exports: std::collections::BTreeMap<String, String>,
    pub result: Option<String>,
    pub again: Option<String>,
    pub rounds: Option<u32>,
    pub duration: Option<String>,
}

/// A reviewer's send-back: the tasks a failing verdict runs again, by path, and the most rounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReviseDto {
    pub tasks: Vec<String>,
    pub max_rounds: u32,
}

/// A node of the graph: a root task by name, a task inside a block by template path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GraphNodeDto {
    #[serde(default)]
    pub inputs: Option<std::collections::BTreeMap<String, String>>,
    pub name: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub section: Option<Section>,
    #[serde(default)]
    pub block: Option<BlockDto>,
    #[serde(default)]
    pub given: Option<GivenDto>,
    #[serde(default)]
    pub condition: Option<String>,
    pub kind: TaskKind,
    /// False for an advisory task: the graph runs on without it.
    pub required: bool,
    pub needs: Needs,
    pub join: Join,
    /// The workspace the task runs in, as the engine resolved it; null for the shared one.
    pub isolation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<crucible_contract::execution::Execution>,
    /// Result fields the task declares.
    pub emits: Vec<String>,
    /// Workspace files the task declares.
    pub emits_files: Vec<String>,
    /// Set when this task is mapped over a producer's field.
    pub fanout: Option<FanOutDto>,
    /// `producer.field` references each instance receives narrowed to its own entry.
    #[serde(default)]
    #[schema(required = true)]
    pub keyed: Vec<String>,
    /// Set when the task runs only on some answers of a route.
    pub when: Option<WhenDto>,
    /// Set on a reviewer.
    #[serde(default)]
    pub revise: Option<ReviseDto>,
    /// A route's question ids; empty for any other task.
    #[serde(default)]
    #[schema(required = true)]
    pub questions: Vec<String>,
    /// The conversation an agent turn belongs to; null when the turn stands alone.
    pub session: Option<String>,
    /// The agent knobs the task set, null where it inherits the pack's defaults.
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// An agent task's prompt, as the engine assembled it: a `skill()` task's is its skill's
    /// instructions plus the arguments the pack passed.
    pub prompt: Option<String>,
    /// What a command task runs.
    pub command: Option<crucible_contract::command::CommandSpec>,
    #[serde(default)]
    pub call: Option<CallDto>,
    #[serde(default)]
    pub broken: bool,
    #[serde(default)]
    pub errors: Vec<String>,
}

/// One dependency, from producer to consumer. The join and required flags are the consumer's:
/// they are what the edge means, so a renderer can label the edge without a node lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GraphEdgeDto {
    pub from: String,
    pub to: String,
    pub join: Join,
    pub required: bool,
    /// The consumer's `when`, on the edge from the route it names.
    pub when: Option<WhenDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// Both ends map over the same `producer.field`: instance k reads the producer's instance k.
    #[serde(default)]
    #[schema(required = true)]
    pub aligned: bool,
    /// The producer's fields the consumer narrows to each instance's entry.
    #[serde(default)]
    #[schema(required = true)]
    pub keyed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WorkflowGraphDto {
    /// The workflow type the pack declares, `playbook` for anything the registry takes.
    pub workflow_type: String,
    /// The task whose output is the workflow's result, when one is named.
    pub result: Option<String>,
    pub nodes: Vec<GraphNodeDto>,
    pub edges: Vec<GraphEdgeDto>,
    #[serde(default)]
    pub sketched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct CompiledRef {
    task: String,
    field: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum CompiledOver {
    Items(Vec<String>),
    Ref(CompiledRef),
    Repeat { repeat: u32 },
}

type CompiledWhen = crucible::plan::ir::predicate::Predicate;

#[derive(Debug, Deserialize)]
struct CompiledField {
    task: String,
    field: String,
    #[serde(default)]
    is: Vec<serde_json::Value>,
}

impl CompiledField {
    fn label(&self, prefix: &str) -> String {
        let mut label = format!("{prefix}{}.{}", self.task, self.field);
        if !self.is.is_empty() {
            let values: Vec<String> = self
                .is
                .iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect();
            label.push_str(" in ");
            label.push_str(&values.join("|"));
        }
        label
    }
}

#[derive(Debug, Deserialize)]
struct CompiledLoop {
    again: CompiledField,
    #[serde(default)]
    rounds: Option<u32>,
    #[serde(default)]
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CompiledTask {
    #[serde(default)]
    inputs: Option<std::collections::BTreeMap<String, CompiledRef>>,
    name: String,
    kind: TaskKind,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default = "any")]
    needs: Needs,
    #[serde(default = "yes")]
    required: bool,
    #[serde(default = "all")]
    join: Join,
    #[serde(default)]
    isolation: Option<String>,
    #[serde(default)]
    execution: Option<crucible_contract::execution::Execution>,
    #[serde(default)]
    emits: crucible::plan::ir::Emits,
    #[serde(default)]
    emits_files: Vec<crucible_contract::emits::DeclaredFile>,
    #[serde(default)]
    over: Option<CompiledOver>,
    #[serde(default)]
    max_fanout: Option<u32>,
    #[serde(default)]
    keyed: Vec<CompiledRef>,
    #[serde(default)]
    when: Option<CompiledWhen>,
    #[serde(default)]
    revise: Option<crucible::plan::ir::Revise>,
    #[serde(default)]
    questions: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    command: Option<crucible_contract::command::CommandSpec>,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    target: Option<crucible_contract::calls::CallKind>,
    #[serde(default)]
    task: Vec<CompiledTask>,
    #[serde(default)]
    catch: Vec<CompiledTask>,
    #[serde(default)]
    ensure: Vec<CompiledTask>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    exports: std::collections::BTreeMap<String, CompiledRef>,
    #[serde(default, rename = "loop")]
    looping: Option<CompiledLoop>,
}

fn any() -> Needs {
    Needs::Any
}

fn all() -> Join {
    Join::All
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CompiledPlan {
    #[serde(rename = "type")]
    workflow_type: String,
    #[serde(default)]
    result: Option<String>,
    #[serde(default, rename = "task")]
    tasks: Vec<CompiledTask>,
}

fn route_dto(when: &CompiledWhen, path: &impl Fn(&str) -> String) -> Option<WhenDto> {
    let route = when.route()?;
    Some(WhenDto {
        route: path(route.task.as_str()),
        question: route.question.to_string(),
        labels: route
            .is
            .iter()
            .map(ToString::to_string)
            .chain(route.any_option.then(|| "*".to_owned()))
            .collect(),
    })
}

fn condition_label(when: &CompiledWhen, path: &impl Fn(&str) -> String) -> Option<String> {
    when.route().is_none().then(|| {
        when.renamed(&|task| crucible::plan::ir::TaskName(path(task.as_str())))
            .to_string()
    })
}

/// Reduce a compiled plan's canonical JSON to the graph document. `Err` carries a message fit
/// for a preview's diagnostics: a plan that will not parse is the engine's output changing shape,
/// not a caller's mistake.
pub fn graph_from_compiled(compiled: &[u8]) -> Result<WorkflowGraphDto, String> {
    let plan: CompiledPlan = serde_json::from_slice(compiled)
        .map_err(|e| format!("the engine's compiled plan did not parse as JSON: {e}"))?;
    let mut graph = WorkflowGraphDto {
        workflow_type: plan.workflow_type,
        result: plan.result,
        nodes: Vec::new(),
        edges: Vec::new(),
        sketched: false,
    };
    let mut mappings = std::collections::BTreeMap::new();
    collect_mappings(&plan.tasks, "", &mut mappings);
    reduce(plan.tasks, None, &mappings, &mut graph);
    Ok(graph)
}

fn collect_mappings(
    tasks: &[CompiledTask],
    prefix: &str,
    mappings: &mut std::collections::BTreeMap<String, Option<CompiledOver>>,
) {
    for task in tasks {
        let name = format!("{prefix}{}", task.name);
        mappings.insert(name.clone(), task.over.clone());
        for body in [&task.task, &task.catch, &task.ensure] {
            collect_mappings(body, &format!("{name}/"), mappings);
        }
    }
}

fn reduce(
    mut list: Vec<CompiledTask>,
    place: Option<(&str, Section)>,
    mappings: &std::collections::BTreeMap<String, Option<CompiledOver>>,
    graph: &mut WorkflowGraphDto,
) {
    let prefix = place.map_or_else(String::new, |(parent, _)| format!("{parent}/"));
    let every = mappings.keys().map(String::as_str).collect();
    let path = |name: &str| {
        crucible::plan::ir::scope::resolve_path(
            &every,
            place.map(|(parent, _)| parent),
            &crucible::plan::ir::TaskName(name.to_owned()),
        )
        .unwrap_or_else(|| format!("{prefix}{name}"))
    };
    for task in &mut list {
        for reference in task.inputs.iter().flat_map(|inputs| inputs.values()) {
            if !task.depends_on.contains(&reference.task) {
                task.depends_on.push(reference.task.clone());
            }
        }
    }
    let local: std::collections::BTreeSet<&str> =
        list.iter().map(|task| task.name.as_str()).collect();
    for task in &list {
        for dep in &task.depends_on {
            if !local.contains(dep.as_str())
                && !task
                    .inputs
                    .iter()
                    .flat_map(|inputs| inputs.values())
                    .any(|reference| reference.task == *dep)
                && !task
                    .when
                    .iter()
                    .flat_map(|when| when.leaves())
                    .any(|leaf| leaf.task().is_some_and(|source| source.as_str() == dep))
            {
                continue;
            }
            let dep_path = path(dep);
            let Some(dep_over) = mappings.get(&dep_path) else {
                continue;
            };
            graph.edges.push(GraphEdgeDto {
                from: path(dep),
                to: format!("{prefix}{}", task.name),
                join: task.join,
                required: task.required,
                when: task
                    .when
                    .as_ref()
                    .filter(|when| when.task().is_some_and(|task| task.as_str() == dep))
                    .and_then(|when| route_dto(when, &path)),
                condition: task
                    .when
                    .as_ref()
                    .filter(|when| {
                        when.leaves()
                            .iter()
                            .any(|leaf| leaf.task().is_some_and(|task| task.as_str() == dep))
                    })
                    .and_then(|when| condition_label(when, &path)),
                aligned: match (&task.over, dep_over) {
                    (Some(CompiledOver::Ref(own)), Some(CompiledOver::Ref(source))) => {
                        own.field == source.field
                            && crucible::plan::ir::scope::resolve_path(
                                &every,
                                dep_path.rsplit_once('/').map(|(parent, _)| parent),
                                &crucible::plan::ir::TaskName(source.task.clone()),
                            )
                            .is_some_and(|source| source == path(&own.task))
                    }
                    _ => false,
                },
                keyed: task
                    .keyed
                    .iter()
                    .filter(|keyed| keyed.task == *dep)
                    .map(|keyed| keyed.field.clone())
                    .collect(),
            });
        }
    }

    for task in list {
        let name = format!("{prefix}{}", task.name);
        let inner = format!("{name}/");
        let (fanout, given) = match task.over {
            Some(CompiledOver::Ref(over)) => (
                Some(FanOutDto {
                    over_task: path(&over.task),
                    over_field: over.field,
                    max_fanout: task.max_fanout,
                }),
                None,
            ),
            Some(CompiledOver::Items(items)) => (
                None,
                Some(GivenDto {
                    items,
                    repeat: None,
                    max_fanout: task.max_fanout,
                }),
            ),
            Some(CompiledOver::Repeat { repeat }) => (
                None,
                Some(GivenDto {
                    items: Vec::new(),
                    repeat: Some(repeat),
                    max_fanout: task.max_fanout,
                }),
            ),
            None => (None, None),
        };
        let block = (task.kind == TaskKind::Block).then(|| BlockDto {
            exports: task
                .exports
                .iter()
                .map(|(field, reference)| {
                    (
                        field.clone(),
                        format!("{inner}{}.{}", reference.task, reference.field),
                    )
                })
                .collect(),
            result: task.result.as_ref().map(|r| format!("{inner}{r}")),
            again: task.looping.as_ref().map(|l| l.again.label(&inner)),
            rounds: task.looping.as_ref().and_then(|l| l.rounds),
            duration: task.looping.as_ref().and_then(|l| l.duration.clone()),
        });
        graph.nodes.push(GraphNodeDto {
            inputs: task.inputs.as_ref().map(|inputs| {
                inputs
                    .iter()
                    .map(|(name, r)| (name.clone(), format!("{}.{}", path(&r.task), r.field)))
                    .collect()
            }),
            name: name.clone(),
            parent: place.map(|(parent, _)| parent.to_string()),
            section: place.map(|(_, section)| section),
            block,
            given,
            condition: task
                .when
                .as_ref()
                .and_then(|when| condition_label(when, &path)),
            kind: task.kind,
            required: task.required,
            needs: task.needs,
            join: task.join,
            isolation: task.isolation,
            execution: task.execution,
            emits: task.emits.names(),
            emits_files: task.emits_files.into_iter().map(|file| file.path).collect(),
            fanout,
            keyed: task
                .keyed
                .iter()
                .map(|keyed| format!("{}.{}", path(&keyed.task), keyed.field))
                .collect(),
            when: task.when.as_ref().and_then(|when| route_dto(when, &path)),
            revise: task.revise.map(|revise| ReviseDto {
                tasks: revise.tasks.iter().map(|t| path(t.as_str())).collect(),
                max_rounds: revise.max_rounds,
            }),
            questions: task.questions.into_keys().collect(),
            session: task.session,
            harness: task.harness,
            model: task.model,
            effort: task.effort,
            prompt: task.prompt,
            command: task.command,
            call: match (task.kind, task.alias, task.target) {
                (TaskKind::Call, Some(alias), Some(target)) => Some(CallDto { alias, target }),
                _ => None,
            },
            broken: false,
            errors: Vec::new(),
        });
        for (section, body) in [
            (Section::Task, task.task),
            (Section::Catch, task.catch),
            (Section::Ensure, task.ensure),
        ] {
            reduce(body, Some((&name, section)), mappings, graph);
        }
    }
}

pub fn graph_from_sketch(
    sketch: &crucible::plan::starlark::Sketch,
) -> Result<WorkflowGraphDto, String> {
    let encoded = serde_json::to_vec(&serde_json::json!({
        "type": "playbook",
        "task": sketch.tasks,
    }))
    .map_err(|e| format!("encoding sketched plan as JSON: {e}"))?;
    let mut graph = graph_from_compiled(&encoded)?;
    graph.sketched = true;
    let broken: std::collections::BTreeSet<&str> =
        sketch.broken.iter().map(|name| name.0.as_str()).collect();
    for node in &mut graph.nodes {
        node.broken = broken.contains(node.name.as_str());
        if let Some(errors) = sketch
            .task_errors
            .get(&crucible::plan::ir::TaskName(node.name.clone()))
        {
            node.errors = errors.clone();
        }
    }
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use crate::playbooks::plan_graph::*;

    const PLAN: &[u8] = br#"{
      "type": "playbook",
      "result": "final",
      "task": [
        {"name":"seed","kind":"command","command":"./seed.sh --all","depends_on":[],"needs":"any",
         "required":true,"isolation":null,"join":"all"},
        {"name":"fan","kind":"agent","prompt":"go","harness":"claude","model":"opus",
         "effort":"high","session":"scribe","depends_on":["seed"],"needs":"any",
         "required":true,"isolation":"worktree","join":"all","emits":["idea"]},
        {"name":"work","kind":"command","command":"echo","depends_on":["fan"],"needs":"any",
         "required":true,"isolation":null,"join":"all","over":{"task":"fan","field":"idea"},
         "max_fanout":4},
        {"name":"check","kind":"command","command":"true","depends_on":["work"],"needs":"all",
         "required":false,"isolation":null,"join":"passed","emits_files":["out.json",
         {"path":"result.json","schema":"{\"type\":\"object\"}"}],
         "emits":{"rows":{"schema":"{\"type\":\"array\"}"}}},
        {"name":"final","kind":"command","command":"true","depends_on":["check","ghost"],
         "needs":"any","required":true,"isolation":null,"join":"passed"}
      ]
    }"#;

    fn node<'a>(graph: &'a WorkflowGraphDto, name: &str) -> &'a GraphNodeDto {
        graph
            .nodes
            .iter()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("{name} is in the graph"))
    }

    #[test]
    fn a_compiled_plan_reduces_to_nodes_and_edges() {
        let graph = graph_from_compiled(PLAN).expect("reduces");
        assert_eq!(graph.workflow_type, "playbook");
        assert_eq!(graph.result.as_deref(), Some("final"));
        assert_eq!(graph.nodes.len(), 5);
        assert_eq!(node(&graph, "fan").kind, TaskKind::Agent);
        assert_eq!(node(&graph, "fan").emits, vec!["idea".to_string()]);
        assert_eq!(node(&graph, "fan").isolation.as_deref(), Some("worktree"));
        assert!(!node(&graph, "check").required, "an advisory task says so");
        assert_eq!(node(&graph, "check").join, Join::Passed);
        assert_eq!(node(&graph, "check").needs, Needs::All);
        assert_eq!(
            node(&graph, "check").emits_files,
            vec!["out.json".to_string(), "result.json".to_string()]
        );
        assert_eq!(node(&graph, "check").emits, vec!["rows".to_string()]);
    }

    /// What a task actually runs: the agent knobs and prompt, or the command line.
    #[test]
    fn a_call_task_carries_its_alias_and_target_kind() {
        let graph = graph_from_compiled(
            br#"{"type":"playbook","task":[
              {"name":"ship","kind":"call","alias":"release","target":"github_workflow",
               "bindings":{"version":{"from":"literal","value":"1.0"}},"depends_on":[]},
              {"name":"seed","kind":"command","command":"true","depends_on":[]}
            ]}"#,
        )
        .expect("reduces");
        let ship = node(&graph, "ship");
        assert_eq!(ship.kind, TaskKind::Call);
        assert_eq!(
            ship.call,
            Some(CallDto {
                alias: "release".into(),
                target: crucible_contract::calls::CallKind::GithubWorkflow,
            })
        );
        assert_eq!(node(&graph, "seed").call, None);
    }

    /// Inside a block a reviewer names what it sends back by path, as every other reference is.
    #[test]
    fn a_reviewer_carries_what_it_sends_back_by_path() {
        let graph = graph_from_compiled(
            br#"{"type":"playbook","task":[
              {"name":"trial","kind":"block","depends_on":[],"task":[
                {"name":"draft","kind":"command","command":"true","depends_on":[]},
                {"name":"test","kind":"command","command":"true","depends_on":["draft"]},
                {"name":"judge","kind":"agent","prompt":"judge","depends_on":["test"],
                 "revise":{"tasks":["draft","test"],"max_rounds":3}}
              ]},
              {"name":"lone","kind":"command","command":"true","depends_on":[]},
              {"name":"check","kind":"agent","prompt":"check","depends_on":["lone"],
               "revise":{"task":"lone","max_rounds":2}}
            ]}"#,
        )
        .expect("reduces");
        assert_eq!(
            node(&graph, "trial/judge").revise,
            Some(ReviseDto {
                tasks: vec!["trial/draft".into(), "trial/test".into()],
                max_rounds: 3,
            })
        );
        assert_eq!(
            node(&graph, "check").revise,
            Some(ReviseDto {
                tasks: vec!["lone".into()],
                max_rounds: 2
            })
        );
        assert_eq!(node(&graph, "trial/test").revise, None);
    }

    #[test]
    fn a_task_carries_the_source_it_runs() {
        let graph = graph_from_compiled(PLAN).expect("reduces");
        let fan = node(&graph, "fan");
        assert_eq!(fan.model.as_deref(), Some("opus"));
        assert_eq!(fan.effort.as_deref(), Some("high"));
        assert_eq!(fan.harness.as_deref(), Some("claude"));
        assert_eq!(fan.session.as_deref(), Some("scribe"));
        assert_eq!(fan.prompt.as_deref(), Some("go"));
        assert_eq!(fan.command, None);

        let seed = node(&graph, "seed");
        assert_eq!(
            seed.command.as_ref().map(ToString::to_string).as_deref(),
            Some("./seed.sh --all")
        );
        assert_eq!(seed.prompt, None);
        assert_eq!(seed.model, None, "a command has no agent knobs");
    }

    #[test]
    fn a_mapped_task_carries_its_producer_field_and_cap() {
        let graph = graph_from_compiled(PLAN).expect("reduces");
        assert_eq!(
            node(&graph, "work").fanout,
            Some(FanOutDto {
                over_task: "fan".to_string(),
                over_field: "idea".to_string(),
                max_fanout: Some(4),
            })
        );
        assert_eq!(node(&graph, "seed").fanout, None);
    }

    #[test]
    fn a_settled_join_reaches_the_client_as_itself() {
        let plan = String::from_utf8_lossy(PLAN).replace(
            r#""join":"passed","emits_files""#,
            r#""join":"settled","emits_files""#,
        );
        let graph = graph_from_compiled(plan.as_bytes()).expect("reduces");
        assert_eq!(node(&graph, "check").join, Join::Settled);
        assert_eq!(
            serde_json::to_value(Join::Settled).expect("serializes"),
            serde_json::json!("settled")
        );
    }

    /// The edge carries the consumer's join and required flags, and a dependency on a name the
    /// plan does not carry is dropped rather than drawn to nothing.
    #[test]
    fn edges_carry_the_consumers_join_and_drop_unknown_dependencies() {
        let graph = graph_from_compiled(PLAN).expect("reduces");
        assert_eq!(
            graph.edges,
            vec![
                GraphEdgeDto {
                    from: "seed".to_string(),
                    to: "fan".to_string(),
                    join: Join::All,
                    required: true,
                    when: None,
                    condition: None,
                    aligned: false,
                    keyed: Vec::new(),
                },
                GraphEdgeDto {
                    from: "fan".to_string(),
                    to: "work".to_string(),
                    join: Join::All,
                    required: true,
                    when: None,
                    condition: None,
                    aligned: false,
                    keyed: Vec::new(),
                },
                GraphEdgeDto {
                    from: "work".to_string(),
                    to: "check".to_string(),
                    join: Join::Passed,
                    required: false,
                    when: None,
                    condition: None,
                    aligned: false,
                    keyed: Vec::new(),
                },
                GraphEdgeDto {
                    from: "check".to_string(),
                    to: "final".to_string(),
                    join: Join::Passed,
                    required: true,
                    when: None,
                    condition: None,
                    aligned: false,
                    keyed: Vec::new(),
                },
            ]
        );
    }

    /// A vocabulary this build does not know rides as `other` instead of refusing the preview.
    #[test]
    fn an_unknown_kind_join_or_needs_still_reduces() {
        let graph = graph_from_compiled(
            br#"{"type":"playbook","task":[
                 {"name":"a","kind":"oracle","needs":"quorum","join":"majority"}]}"#,
        )
        .expect("reduces");
        assert_eq!(node(&graph, "a").kind, TaskKind::Other);
        assert_eq!(node(&graph, "a").needs, Needs::Other);
        assert_eq!(node(&graph, "a").join, Join::Other);
        assert!(node(&graph, "a").required, "a task is required by default");
    }

    #[test]
    fn a_typed_emits_reduces_to_its_field_names() {
        let graph = graph_from_compiled(
            br#"{"type":"playbook","task":[
                 {"name":"a","kind":"command","emits":{"tier":["high","low"],"count":"integer"}}]}"#,
        )
        .expect("reduces");
        assert_eq!(node(&graph, "a").emits, ["count", "tier"]);
    }

    const ROUTED: &[u8] = br#"{
      "type": "playbook",
      "task": [
        {"name":"scan","kind":"command","command":"scan","emits":["targets","notes"]},
        {"name":"triage","kind":"route","depends_on":["scan"],"needs":"decision",
         "over":{"task":"scan","field":"targets"},"max_fanout":120,
         "keyed":[{"task":"scan","field":"notes"}],
         "questions":{"tier":{"instructions":"how bad","type":"choice","options":[]},
                      "scope":{"instructions":"how wide","type":"noul"}},
         "decider":{"kind":"model","min_confidence":0.6}},
        {"name":"fix","kind":"agent","prompt":"fix","depends_on":["scan","triage"],
         "over":{"task":"scan","field":"targets"},"max_fanout":120,
         "keyed":[{"task":"scan","field":"notes"}],
         "when":{"task":"triage","question":"tier","is":["high","low"]}},
        {"name":"roll","kind":"command","command":"roll","depends_on":["fix"]}
      ]
    }"#;

    #[test]
    fn a_route_reduces_to_a_route_node_with_its_question_ids() {
        let graph = graph_from_compiled(ROUTED).expect("reduces");
        let triage = node(&graph, "triage");
        assert_eq!(triage.kind, TaskKind::Route);
        assert_eq!(triage.questions, ["scope", "tier"]);
        assert_eq!(triage.keyed, ["scan.notes"]);
        assert!(node(&graph, "fix").questions.is_empty());
        assert_eq!(
            node(&graph, "fix").when,
            Some(WhenDto {
                route: "triage".to_string(),
                question: "tier".to_string(),
                labels: vec!["high".to_string(), "low".to_string()],
            })
        );
    }

    #[test]
    fn edges_carry_the_when_alignment_and_keyed_fields_they_are_read_through() {
        let graph = graph_from_compiled(ROUTED).expect("reduces");
        let edge = |from: &str, to: &str| {
            graph
                .edges
                .iter()
                .find(|e| e.from == from && e.to == to)
                .unwrap_or_else(|| panic!("{from} -> {to} is drawn"))
        };
        let into_route = edge("scan", "triage");
        assert!(
            !into_route.aligned,
            "the producer of the list is not mapped"
        );
        assert_eq!(into_route.keyed, ["notes"]);
        assert_eq!(into_route.when, None);

        let routed = edge("triage", "fix");
        assert!(routed.aligned, "both map over scan.targets");
        assert!(routed.keyed.is_empty());
        assert_eq!(
            routed.when.as_ref().map(|w| w.question.as_str()),
            Some("tier")
        );

        let narrowed = edge("scan", "fix");
        assert_eq!(narrowed.when, None, "the when is on the route's edge only");
        assert_eq!(narrowed.keyed, ["notes"]);

        let fold = edge("fix", "roll");
        assert!(!fold.aligned, "an unmapped consumer reads the fold");
    }

    #[test]
    fn a_graph_stored_before_routes_decodes_with_defaults() {
        let stored = serde_json::json!({
            "workflow_type": "playbook",
            "result": "b",
            "nodes": [
                {"name": "a", "kind": "command", "required": true, "needs": "any", "join": "all",
                 "isolation": null, "emits": ["idea"], "emits_files": [], "fanout": null,
                 "session": null, "harness": null, "model": null, "effort": null,
                 "prompt": null, "command": "true"},
                {"name": "b", "kind": "agent", "required": false, "needs": "all", "join": "passed",
                 "isolation": "worktree", "emits": [], "emits_files": ["out.json"],
                 "fanout": {"over_task": "a", "over_field": "idea", "max_fanout": 2},
                 "session": "scribe", "harness": "claude", "model": "opus", "effort": "high",
                 "prompt": "go", "command": null}
            ],
            "edges": [{"from": "a", "to": "b", "join": "passed", "required": false}]
        });
        let graph: WorkflowGraphDto = serde_json::from_value(stored).expect("decodes");

        for name in ["a", "b"] {
            let node = node(&graph, name);
            assert!(node.keyed.is_empty(), "{name}: keyed defaults to empty");
            assert!(
                node.questions.is_empty(),
                "{name}: questions default to empty"
            );
            assert_eq!(node.when, None, "{name}: when defaults to none");
        }
        assert_eq!(
            graph.edges,
            [GraphEdgeDto {
                from: "a".into(),
                to: "b".into(),
                join: Join::Passed,
                required: false,
                when: None,
                condition: None,
                aligned: false,
                keyed: Vec::new(),
            }]
        );
        let b = node(&graph, "b");
        assert_eq!(b.session.as_deref(), Some("scribe"));
        assert_eq!(b.emits_files, ["out.json"]);
        assert_eq!(b.fanout.as_ref().and_then(|f| f.max_fanout), Some(2));

        let reencoded = serde_json::to_value(&graph).expect("encodes");
        assert_eq!(reencoded["edges"][0]["aligned"], false);
        assert_eq!(reencoded["edges"][0]["keyed"], serde_json::json!([]));
        assert_eq!(reencoded["nodes"][0]["questions"], serde_json::json!([]));
        assert_eq!(reencoded["nodes"][0]["keyed"], serde_json::json!([]));
    }

    #[test]
    fn a_block_reduces_to_its_node_and_each_of_its_tasks_by_template_path() {
        let graph = graph_from_compiled(
            br#"{"type":"playbook","task":[
              {"name":"seed","kind":"command","command":"true","emits":{"configs":"list"}},
              {"name":"search","kind":"block","depends_on":["seed"],"result":"step",
               "loop":{"again":{"task":"step","field":"verdict","is":["more",true]},
                       "rounds":60,"duration":"8h"},
               "task":[
                 {"name":"step","kind":"command","command":"true","depends_on":["seed"]},
                 {"name":"fan","kind":"command","command":"true","depends_on":["step"],
                  "over":{"task":"step","field":"items"},"keyed":[{"task":"step","field":"by"}],
                  "when":{"task":"step","field":"go"}}
               ],
               "catch":[{"name":"triage","kind":"route","depends_on":[],"questions":{"q":{}}}],
               "ensure":[{"name":"tidy","kind":"command","command":"true","depends_on":[],
                          "when":{"task":"triage","question":"q","is":["yes"]}}]},
              {"name":"each","kind":"block","depends_on":["search"],"over":["a","b"],
               "max_fanout":2,"task":[{"name":"one","kind":"command","command":"true"}]},
              {"name":"thrice","kind":"command","command":"true","over":{"repeat":3},
               "join":"finished","depends_on":["each"]}
            ]}"#,
        )
        .expect("reduces");
        let names: Vec<(&str, Option<&str>, Option<Section>)> = graph
            .nodes
            .iter()
            .map(|n| (n.name.as_str(), n.parent.as_deref(), n.section))
            .collect();
        assert_eq!(
            names,
            [
                ("seed", None, None),
                ("search", None, None),
                ("search/step", Some("search"), Some(Section::Task)),
                ("search/fan", Some("search"), Some(Section::Task)),
                ("search/triage", Some("search"), Some(Section::Catch)),
                ("search/tidy", Some("search"), Some(Section::Ensure)),
                ("each", None, None),
                ("each/one", Some("each"), Some(Section::Task)),
                ("thrice", None, None),
            ]
        );
        let search = node(&graph, "search");
        assert_eq!(search.kind, TaskKind::Block);
        assert_eq!(
            search.block,
            Some(BlockDto {
                exports: Default::default(),
                result: Some("search/step".into()),
                again: Some("search/step.verdict in more|true".into()),
                rounds: Some(60),
                duration: Some("8h".into()),
            })
        );
        let fan = node(&graph, "search/fan");
        assert_eq!(
            fan.fanout,
            Some(FanOutDto {
                over_task: "search/step".into(),
                over_field: "items".into(),
                max_fanout: None,
            })
        );
        assert_eq!(fan.keyed, ["search/step.by"]);
        assert_eq!(fan.condition.as_deref(), Some("search/step.go"));
        assert_eq!(fan.when, None, "a field condition is not a route's answer");
        assert_eq!(
            node(&graph, "search/tidy")
                .when
                .as_ref()
                .map(|w| w.route.as_str()),
            Some("search/triage")
        );
        assert_eq!(
            node(&graph, "each").given,
            Some(GivenDto {
                items: vec!["a".into(), "b".into()],
                repeat: None,
                max_fanout: Some(2),
            })
        );
        let thrice = node(&graph, "thrice");
        assert_eq!(thrice.given.as_ref().and_then(|g| g.repeat), Some(3));
        assert_eq!(thrice.join, Join::Settled, "finished reads as settled");
        assert_eq!(node(&graph, "seed").block, None);

        let edges: Vec<(&str, &str)> = graph
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            edges,
            [
                ("seed", "search"),
                ("search", "each"),
                ("each", "thrice"),
                ("search/step", "search/fan"),
            ],
            "an edge joins two tasks of one list; a block's body draws none to its block's \
             dependency"
        );
        assert!(
            graph.edges[3].when.is_none() && graph.edges[3].keyed == ["by"],
            "{:?}",
            graph.edges[3]
        );
    }

    #[test]
    fn a_plan_that_will_not_parse_is_an_error_not_an_empty_graph() {
        assert!(graph_from_compiled(b"not json").is_err());
        assert!(graph_from_compiled(b"[]").is_err());
        assert!(
            graph_from_compiled(br#"{"task":[]}"#).is_err(),
            "a plan with no workflow type is not a plan"
        );
    }

    #[test]
    fn graph_nodes_preserve_declared_container_execution() {
        let graph = graph_from_compiled(br#"{"type":"playbook","task":[{"name":"test","kind":"command","execution":{"kind":"container","image":"python:3.13-slim"}}]}"#).unwrap();
        let execution = node(&graph, "test").execution.as_ref().unwrap();
        assert_eq!(
            serde_json::to_value(execution).unwrap(),
            serde_json::json!({"kind":"container","image":"python:3.13-slim"})
        );
    }
    #[test]
    fn compound_conditions_label_every_source_edge_and_nested_task() {
        let graph = graph_from_compiled(br#"{"type":"playbook","task":[{"name":"root","kind":"block","task":[{"name":"a","kind":"command"},{"name":"b","kind":"command"},{"name":"c","kind":"command","depends_on":["a","b"],"when":{"any":[{"task":"a","field":"ready"},{"task":"b","field":"ready"}]}}]}]}"#).unwrap();
        let c = graph
            .nodes
            .iter()
            .find(|node| node.name == "root/c")
            .unwrap();
        assert_eq!(
            c.condition.as_deref(),
            Some("any(root/a.ready, root/b.ready)")
        );
        assert!(c.when.is_none());
        let edges: Vec<_> = graph
            .edges
            .iter()
            .filter(|edge| edge.to == "root/c")
            .collect();
        assert_eq!(edges.len(), 2);
        assert!(edges.iter().all(|edge| edge.condition == c.condition));
    }
    #[test]
    fn graph_inputs_keep_aliases_scoped_sources_and_empty_selection() {
        let graph = graph_from_compiled(br#"{"type":"playbook","task":[{"name":"root","kind":"block","task":[{"name":"scan","kind":"command"},{"name":"review","kind":"command","depends_on":["scan"],"inputs":{"issues":{"task":"scan","field":"findings"}}},{"name":"empty","kind":"command","inputs":{}}]}]}"#).unwrap();
        assert_eq!(
            node(&graph, "root/review").inputs.as_ref().unwrap()["issues"],
            "root/scan.findings"
        );
        assert!(
            node(&graph, "root/empty")
                .inputs
                .as_ref()
                .unwrap()
                .is_empty()
        );
        assert!(node(&graph, "root/scan").inputs.is_none());
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.from == "root/scan" && e.to == "root/review")
        );
    }
    #[test]
    fn input_graph_edges_resolve_outer_scope_producers() {
        let graph = graph_from_compiled(br#"{"type":"playbook","task":[{"name":"scan","kind":"command"},{"name":"root","kind":"block","depends_on":["scan"],"task":[{"name":"review","kind":"command","depends_on":["scan"],"inputs":{"issues":{"task":"scan","field":"findings"}}}]}]}"#).unwrap();
        assert_eq!(
            node(&graph, "root/review").inputs.as_ref().unwrap()["issues"],
            "scan.findings"
        );
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.from == "scan" && e.to == "root/review")
        );
    }

    #[test]
    fn inferred_edges_keep_alignment_keyed_fields_and_outer_conditions() {
        let graph = graph_from_compiled(br#"{"type":"playbook","task":[{"name":"seed","kind":"command"},{"name":"root","kind":"block","depends_on":["seed"],"task":[{"name":"scan","kind":"command","over":{"task":"seed","field":"items"}},{"name":"read","kind":"command","over":{"task":"seed","field":"items"},"inputs":{"own":{"task":"scan","field":"value"},"ready":{"task":"seed","field":"ready"}},"keyed":[{"task":"scan","field":"notes"}],"when":{"all":[{"task":"seed","field":"ready"},{"task":"scan","field":"ok"}]}}]}]}"#).unwrap();
        assert_eq!(
            node(&graph, "root/read").condition.as_deref(),
            Some("all(seed.ready, root/scan.ok)")
        );
        let edge = graph
            .edges
            .iter()
            .find(|edge| edge.from == "root/scan" && edge.to == "root/read")
            .unwrap();
        assert!(edge.aligned);
        assert_eq!(
            node(&graph, "root/read").fanout.as_ref().unwrap().over_task,
            "seed"
        );
        assert_eq!(edge.keyed, ["notes"]);
        assert_eq!(edge.condition, node(&graph, "root/read").condition);
        assert!(
            graph.edges.iter().any(|edge| edge.from == "seed"
                && edge.to == "root/read"
                && edge.condition.is_some())
        );
    }
}
