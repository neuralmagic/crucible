use std::collections::{BTreeMap, BTreeSet};

use crucible_contract::decision::{Label, QuestionId};

use crate::plan::ir::block::every_task;
use crate::plan::ir::check::check_task;
use crate::plan::ir::error::{Located, PlanError};
use crate::plan::ir::order::order_list;
use crate::plan::ir::scope::{ListAt, ListId, Placed, Scope, lists_of, place};
use crate::plan::ir::task::reads_keyed_source;

pub use crate::plan::ir::error::declared_questions;
pub use crate::plan::ir::task::{Plan, ReviseLoop, Task, TaskKind, aligned};
pub(crate) use crate::plan::ir::task::{may_settle_not_taken, typed_answers};
pub use crate::plan::ir::types::{
    ANY_OPTION, Binding, COMPLETE_FIELD, Decider, Declared, Emits, EngineOp, FILES_INPUT,
    HISTORY_INPUT, ITEM_INPUT, Isolation, ItemKey, ItemKeyError, Join, KEPT_INPUT,
    MAX_FANOUT_CEILING, MAX_REPAIR_CEILING, MAX_ROUNDS_CEILING, ModelAsk, NEEDS_ANY,
    NEEDS_DECISION, NEEDS_HUMAN, NOTE_FIELD, OUTCOME_INPUT, OutputField, OutputRef, PARAMS_INPUT,
    PlanBudget, REASON_FIELD, RESERVED_INPUTS, RESERVED_OUTPUTS, REVISION_INPUT, ReportDestination,
    Revise, SlackDestination, Stage, TaskName, TaskNameError, TimeoutPastCeiling, When,
};

pub mod block;
mod check;
mod check_route;
pub mod error;
pub mod execution;
pub mod input_graph;
pub mod inputs;
pub mod limits;
mod order;
pub mod over;
pub mod predicate;
pub mod scope;
mod task;
mod types;

/// A plan that passed structural validation, carrying its topological order.
/// The executor only accepts this type: an unvalidated `Plan` cannot run.
#[derive(Debug)]
pub struct ValidPlan {
    plan: Plan,
    wire_version: u32,
    scopes: BTreeMap<ListId, Vec<usize>>,
    ancestors: BTreeMap<ListId, BTreeMap<TaskName, BTreeSet<TaskName>>>,
}

impl ValidPlan {
    pub fn wire_plan(&self) -> Plan {
        let mut plan = self.plan.clone();
        plan.version = self.wire_version;
        plan
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Replace the plan's budget with the launcher's. A pack's own figure is authoring data;
    /// a ceiling is the operator's, and this is where the second overrides the first.
    pub fn with_budget(mut self, usd: f64) -> Result<Self, PlanError> {
        self.plan.budget = PlanBudget { usd };
        self.plan.version = self.wire_version;
        self.plan.validate()
    }

    pub fn tasks_topo(&self) -> impl Iterator<Item = &Task> {
        self.topo_of(&ListId::Root)
    }

    pub fn get(&self, name: &TaskName) -> Option<&Task> {
        self.plan.tasks.iter().find(|t| &t.name == name)
    }

    pub fn revise_loops(&self) -> Vec<ReviseLoop<'_>> {
        self.revise_loops_in(&ListId::Root)
    }

    /// Refuse a plan whose task declares a timeout the run's wall-clock ceiling does not allow.
    pub fn check_timeouts(&self, ceiling: std::time::Duration) -> Result<(), TimeoutPastCeiling> {
        match self.walk().into_iter().find_map(|placed| {
            Some((placed.path, placed.task.timeout?)).filter(|(_, limit)| limit.get() > ceiling)
        }) {
            Some((task, timeout)) => Err(TimeoutPastCeiling {
                task: TaskName(task),
                timeout,
                ceiling,
            }),
            None => Ok(()),
        }
    }

    pub fn topo_of(&self, list: &ListId) -> impl Iterator<Item = &Task> {
        let tasks = self.list(list).unwrap_or_default();
        self.scopes
            .get(list)
            .into_iter()
            .flatten()
            .filter_map(move |&i| tasks.get(i))
    }

    pub fn list(&self, id: &ListId) -> Option<&[Task]> {
        match id {
            ListId::Root => Some(&self.plan.tasks),
            ListId::Block { path, section } => {
                Some(self.by_template(path)?.block()?.list(*section))
            }
        }
    }

    pub fn revise_loops_in(&self, list: &ListId) -> Vec<ReviseLoop<'_>> {
        self.topo_of(list)
            .filter_map(|reviewer| {
                let revise = reviewer.revise.as_ref()?;
                Some(ReviseLoop {
                    reviewer,
                    body: self
                        .topo_of(list)
                        .filter(|t| t.name == reviewer.name || revise.tasks.contains(&t.name))
                        .collect(),
                    max_rounds: revise.max_rounds,
                })
            })
            .collect()
    }

    pub fn inherits(&self, list: &ListId, block: &TaskName, source: &TaskName) -> bool {
        self.ancestors.get(list).is_some_and(|names| {
            !names.contains_key(source)
                || names
                    .get(block)
                    .is_some_and(|wanted| wanted.contains(source))
        })
    }

    pub fn by_template(&self, path: &str) -> Option<&Task> {
        let mut names = path.split('/');
        let first = names.next()?;
        let mut task = self.plan.tasks.iter().find(|t| t.name.0 == first)?;
        for name in names {
            task = task.block()?.members().find(|t| t.name.0 == name)?;
        }
        Some(task)
    }

    pub fn walk(&self) -> Vec<Placed<'_>> {
        let mut out = Vec::new();
        place(
            &self.plan.tasks,
            None,
            &|id, list| {
                self.scopes
                    .get(id)
                    .into_iter()
                    .flatten()
                    .filter_map(move |&i| list.get(i))
            },
            &mut out,
        );
        out
    }
}

fn one(task: String, error: PlanError) -> Located {
    Box::new((vec![TaskName(task)], error))
}

fn sandbox_of(t: &Task) -> Option<Option<&str>> {
    match &t.task {
        TaskKind::Agent { sandbox, .. } => Some(sandbox.as_deref()),
        TaskKind::Engine {
            op: EngineOp::Propose,
            ..
        } => Some(None),
        _ => None,
    }
}

struct Reader<'a> {
    labels: BTreeSet<&'a Label>,
    any_option: bool,
    route: &'a Task,
    list: usize,
}

fn check_lists(root: &[Task]) -> Result<BTreeMap<ListId, Vec<usize>>, Located> {
    let lists = lists_of(root);
    let blocks = root.iter().any(|t| t.block().is_some());
    let mut session_sandbox: BTreeMap<&str, (String, Option<&str>)> = BTreeMap::new();
    for level in &lists {
        for t in level.list {
            let (Some(session), Some(sandbox)) = (&t.session, sandbox_of(t)) else {
                continue;
            };
            let (first, theirs) = session_sandbox
                .entry(session.as_str())
                .or_insert((level.path(&t.name), sandbox));
            if *theirs != sandbox {
                let second = level.path(&t.name);
                return Err(Box::new((
                    vec![TaskName(first.clone()), TaskName(second.clone())],
                    PlanError::SessionSpansSandboxes {
                        session: session.clone(),
                        first: first.clone(),
                        second,
                    },
                )));
            }
        }
    }
    let mut scope_names: BTreeMap<&str, BTreeMap<&TaskName, String>> = BTreeMap::new();
    for level in &lists {
        for t in level.list {
            TaskName::declared(&t.name.0)
                .map_err(|e| Box::new((Vec::new(), PlanError::from(e))))?;
            let path = level.path(&t.name);
            if scope_names
                .entry(level.block_path.as_str())
                .or_default()
                .insert(&t.name, path.clone())
                .is_some()
            {
                return Err(one(path.clone(), PlanError::DuplicateTask { task: path }));
            }
            if blocks && t.name.0.contains('%') {
                return Err(one(
                    path.clone(),
                    PlanError::PercentInBlockPlan { task: path },
                ));
            }
        }
    }
    for (at, level) in lists.iter().enumerate() {
        let Some(scope) = Scope::new(&lists, at) else {
            continue;
        };
        for t in level.list {
            if let Some(outer) = scope
                .enclosing()
                .skip(1)
                .find_map(|l| scope_names.get(l.block_path.as_str())?.get(&t.name))
            {
                let path = level.path(&t.name);
                return Err(one(
                    path.clone(),
                    PlanError::ShadowedName {
                        task: path,
                        outer: outer.clone(),
                    },
                ));
            }
        }
    }
    let mut errors: Vec<(TaskName, PlanError)> = Vec::new();
    let mut conditional: Vec<BTreeSet<&TaskName>> = Vec::with_capacity(lists.len());
    for (at, level) in lists.iter().enumerate() {
        if let Some(scope) = Scope::new(&lists, at) {
            for t in level.list {
                if let Err(error) = check_task(t, &scope) {
                    errors.push((TaskName(level.path(&t.name)), error));
                }
            }
        }
        let seed = match (level.block, level.parent.and_then(|p| conditional.get(p))) {
            (Some(block), Some(outer)) => block
                .depends_on
                .iter()
                .filter(|d| {
                    outer.contains(d) && (block.join != Join::All || block.optional.contains(d))
                })
                .collect(),
            _ => BTreeSet::new(),
        };
        let settles = may_settle_not_taken(level.list, seed);
        for t in level.list {
            if let Some(d) = t.optional.iter().find(|d| !settles.contains(d)) {
                let path = level.path(&t.name);
                errors.push((
                    TaskName(path.clone()),
                    PlanError::OptionalNeverNotTaken {
                        task: path,
                        dependency: d.0.clone(),
                    },
                ));
            }
        }
        conditional.push(settles);
    }
    PlanError::all_located(std::mem::take(&mut errors))?;
    check_coverage(&lists)?;
    let mut scopes = BTreeMap::new();
    let mut sessions: BTreeMap<&str, (usize, String)> = BTreeMap::new();
    for (at, level) in lists.iter().enumerate() {
        let topo = order_list(level.list, &level.prefix(), &mut errors)?;
        for t in level.list {
            let Some(session) = t.session.as_deref() else {
                continue;
            };
            let path = level.path(&t.name);
            let (list, first) = sessions.entry(session).or_insert((at, path.clone()));
            if *list != at {
                errors.push((
                    TaskName(path.clone()),
                    PlanError::SessionAcrossLists {
                        session: session.to_owned(),
                        first: first.clone(),
                        second: path,
                    },
                ));
            }
        }
        scopes.insert(level.id.clone(), topo);
    }
    PlanError::all_located(errors)?;
    Ok(scopes)
}

fn check_coverage(lists: &[ListAt<'_>]) -> Result<(), Located> {
    let mut handled: BTreeMap<(String, &QuestionId), Reader<'_>> = BTreeMap::new();
    for (at, level) in lists.iter().enumerate() {
        let Some(scope) = Scope::new(lists, at) else {
            continue;
        };
        for when in level.list.iter().flat_map(|task| {
            task.when
                .iter()
                .flat_map(|when| when.leaves())
                .filter_map(|leaf| leaf.route())
        }) {
            let Some(route) = scope.lookup(&when.task) else {
                continue;
            };
            let reader = handled
                .entry((route.path, &when.question))
                .or_insert(Reader {
                    labels: BTreeSet::new(),
                    any_option: false,
                    route: route.task,
                    list: route.list,
                });
            reader.labels.extend(&when.is);
            reader.any_option |= when.any_option;
        }
    }
    let mut errors: Vec<(TaskName, PlanError)> = Vec::new();
    for ((path, question), reader) in &handled {
        let TaskKind::Route { questions, .. } = &reader.route.task else {
            continue;
        };
        let Some(asked) = questions.get(*question) else {
            continue;
        };
        if asked.options_from().is_some() && !reader.any_option {
            errors.push((
                TaskName(path.clone()),
                PlanError::UnroutedOptions {
                    route: path.clone(),
                    question: question.to_string(),
                },
            ));
            continue;
        }
        let Some(scope) = Scope::new(lists, reader.list) else {
            continue;
        };
        let lookup = |name: &TaskName| scope.find(name);
        let possible = typed_answers(reader.route, question, lookup)
            .filter(|_| !reads_keyed_source(reader.route, lookup))
            .map(|(_, _, possible)| possible);
        let unrouted: Vec<String> = asked
            .labels()
            .into_iter()
            .chain([Label::uncertain()])
            .filter(|l| {
                possible
                    .as_ref()
                    .is_none_or(|possible| possible.contains(l))
            })
            .filter(|l| !reader.labels.contains(l) && !asked.drop().contains(l))
            .map(|l| l.to_string())
            .collect();
        if !unrouted.is_empty() {
            errors.push((
                TaskName(path.clone()),
                PlanError::UnroutedLabels {
                    route: path.clone(),
                    question: question.to_string(),
                    labels: unrouted,
                },
            ));
        }
    }
    PlanError::all_located(errors)
}

impl Plan {
    pub fn has_interactive_tasks(&self) -> bool {
        !self.interactive_task_names().is_empty()
    }

    pub fn interactive_task_names(&self) -> Vec<String> {
        every_task(&self.tasks)
            .into_iter()
            .filter(|(_, t)| {
                matches!(
                    t.task,
                    TaskKind::Agent {
                        interactive: true,
                        ..
                    } | TaskKind::Agent {
                        keep_open: true,
                        ..
                    }
                )
            })
            .map(|(path, _)| path)
            .collect()
    }

    pub fn keep_open_task_names(&self) -> Vec<String> {
        every_task(&self.tasks)
            .into_iter()
            .filter(|(_, t)| {
                matches!(
                    t.task,
                    TaskKind::Agent {
                        keep_open: true,
                        ..
                    }
                )
            })
            .map(|(path, _)| path)
            .collect()
    }

    /// Validate structure and compute dependency order.
    pub fn validate(self) -> Result<ValidPlan, PlanError> {
        self.validate_located().map_err(|boxed| boxed.1)
    }

    pub(crate) fn validate_located(mut self) -> Result<ValidPlan, Located> {
        if ![1, 2].contains(&self.version) {
            return Err(Box::new((
                Vec::new(),
                PlanError::UnsupportedVersion {
                    version: self.version,
                },
            )));
        }
        if self.tasks.is_empty() {
            return Err(Box::new((Vec::new(), PlanError::NoTasks)));
        }
        if !self.budget.usd.is_finite() || self.budget.usd <= 0.0 {
            return Err(Box::new((
                Vec::new(),
                PlanError::NonPositiveBudget {
                    usd: self.budget.usd,
                },
            )));
        }
        let wire_version = self.version;
        if wire_version == 1
            && every_task(&self.tasks)
                .iter()
                .any(|(_, t)| !t.inputs.is_legacy())
        {
            return Err(one(
                String::new(),
                PlanError::Input {
                    task: String::new(),
                    error: inputs::InputError::Version {
                        version: wire_version,
                    },
                },
            ));
        }
        input_graph::infer(&mut self.tasks);
        let scopes = check_lists(&self.tasks)?;
        input_graph::resolve(&mut self.tasks);
        self.version = 2;
        let mut valid = ValidPlan {
            plan: self,
            wire_version,
            scopes,
            ancestors: BTreeMap::new(),
        };
        valid.ancestors = valid
            .scopes
            .keys()
            .map(|list| {
                let mut ancestors: BTreeMap<TaskName, BTreeSet<TaskName>> = BTreeMap::new();
                for task in valid.topo_of(list) {
                    let mut wanted: BTreeSet<TaskName> = task.depends_on.iter().cloned().collect();
                    for dep in &task.depends_on {
                        if let Some(above) = ancestors.get(dep) {
                            wanted.extend(above.iter().cloned());
                        }
                    }
                    ancestors.insert(task.name.clone(), wanted);
                }
                (list.clone(), ancestors)
            })
            .collect();
        Ok(valid)
    }
}

#[cfg(test)]
mod tests {
    use crate::crucible::Direction;
    use crate::knobs::Harness;
    use crate::plan::ir::error::{NeverAnswered, PlanError};
    use crate::plan::ir::over::Over;
    use crate::plan::ir::predicate::Predicate;
    use crate::plan::ir::*;
    use crate::plan::param::ParamValue;
    use crucible_contract::decision::{CompiledQuestion, Question, QuestionError, QuestionKind};
    use crucible_contract::emits::{DeclaredFile, FieldType, FieldTypeError};
    use serde_json::json;

    fn agent(name: &str, deps: &[&str]) -> Task {
        Task {
            inputs: Default::default(),
            bounded_outputs: false,
            name: name.into(),
            task: TaskKind::Agent {
                prompt: "p".into(),
                harness: None,
                model: None,
                effort: None,
                sandbox: None,
                interactive: false,
                keep_open: false,
            },
            depends_on: deps.iter().map(|d| (*d).into()).collect(),
            session: None,
            needs: "any".into(),
            required: true,
            execution: None,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        }
    }

    fn plan(tasks: Vec<Task>) -> Plan {
        Plan {
            version: 1,
            reason: None,
            budget: PlanBudget { usd: 5.0 },
            params: BTreeMap::new(),
            tasks,
        }
    }

    fn label(s: &str) -> Label {
        Label::new(s).unwrap()
    }

    fn qid(s: &str) -> QuestionId {
        QuestionId::new(s).unwrap()
    }

    fn area_question(drop: &[&str]) -> Question {
        use crucible_contract::decision::{ChoiceOption, QuestionKind};
        Question {
            instructions: "Which component?".into(),
            kind: QuestionKind::Choice {
                options: ["scheduler", "frontend"]
                    .iter()
                    .map(|o| ChoiceOption {
                        label: label(o),
                        description: None,
                    })
                    .collect(),
                multiple: false,
            },
            drop: drop.iter().map(|l| label(l)).collect(),
        }
    }

    fn model_route(name: &str, deps: &[&str], drop: &[&str]) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("area"), area_question(drop).into())]),
                decider: Decider::Model {
                    min_confidence: 0.8,
                    files: Vec::new(),
                },
            },
            needs: NEEDS_DECISION.into(),
            ..agent(name, deps)
        }
    }

    fn output_route(name: &str, source: &str, drop: &[&str]) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("area"), area_question(drop).into())]),
                decider: Decider::Output {
                    task: source.into(),
                },
            },
            ..agent(name, &[source])
        }
    }

    fn on(mut task: Task, route: &str, question: &str, is: &[&str]) -> Task {
        task.when = Some(Predicate::Route(When {
            task: route.into(),
            question: qid(question),
            is: is.iter().map(|l| label(l)).collect(),
            any_option: false,
        }));
        task
    }

    fn routed() -> Vec<Task> {
        vec![
            agent("scan", &[]),
            model_route("gate", &["scan"], &[]),
            on(agent("fix", &["gate"]), "gate", "area", &["scheduler"]),
            on(
                agent("punt", &["gate"]),
                "gate",
                "area",
                &["frontend", "uncertain"],
            ),
        ]
    }

    #[test]
    fn a_thresholded_evaluate_parses_from_json() {
        let json = r#"{"version":1,"budget":{"usd":5.0},"task":[{"name":"e","kind":"evaluate","command":"x","threshold":0.5,"direction":"higher"}]}"#;
        let plan = Plan::from_json_str(json).unwrap();
        let TaskKind::Evaluate { threshold, .. } = &plan.tasks[0].task else {
            panic!("e is not an evaluate");
        };
        assert_eq!(*threshold, Some(0.5));
    }

    #[test]
    fn a_fully_routed_question_validates() {
        plan(routed()).validate().unwrap();
    }

    fn optional_on(mut task: Task, optional: &[&str]) -> Task {
        task.optional = optional.iter().map(|d| (*d).into()).collect();
        task
    }

    #[test]
    fn an_optional_dependency_on_a_conditional_task_validates_and_round_trips() {
        let mut tasks = routed();
        tasks.push(optional_on(agent("report", &["scan", "fix"]), &["fix"]));
        tasks.push(agent("verify", &["fix"]));
        tasks.push(optional_on(agent("summary", &["verify"]), &["verify"]));
        let original = plan(tasks);
        let text = toml::to_string(&original).unwrap();
        assert!(text.contains(r#"optional = ["fix"]"#), "{text}");
        let json = serde_json::to_value(&original).unwrap();
        assert!(json["task"][0].get("optional").is_none(), "{json}");
        for back in [
            Plan::from_toml_str(&text).unwrap(),
            Plan::from_json_str(&json.to_string()).unwrap(),
        ] {
            assert_eq!(back.tasks[4].optional, vec![TaskName::from("fix")]);
            assert_eq!(back.tasks[6].optional, vec![TaskName::from("verify")]);
            back.validate().unwrap();
        }
    }

    #[test]
    fn an_optional_dependency_is_refused_where_it_cannot_apply() {
        let with = |task: Task| {
            let mut tasks = routed();
            tasks.push(task);
            plan(tasks).validate().unwrap_err()
        };
        assert_eq!(
            with(optional_on(agent("report", &["scan"]), &["fix"])),
            PlanError::OptionalNotADependency {
                task: "report".into(),
                dependency: "fix".into(),
            }
        );
        assert_eq!(
            with(optional_on(agent("report", &["fix"]), &["fix", "fix"])),
            PlanError::RepeatedOptional {
                task: "report".into(),
                dependency: "fix".into(),
            }
        );
        for join in [Join::Passed, Join::Settled] {
            let mut report = optional_on(agent("report", &["fix"]), &["fix"]);
            report.join = join;
            assert_eq!(
                with(report),
                PlanError::OptionalOutsideAllJoin {
                    task: "report".into(),
                    join: join.as_str(),
                }
            );
        }
        assert_eq!(
            with(optional_on(agent("report", &["scan", "fix"]), &["scan"])),
            PlanError::OptionalNeverNotTaken {
                task: "report".into(),
                dependency: "scan".into(),
            }
        );

        let mut tasks = routed();
        tasks.push(optional_on(agent("report", &["fix"]), &["fix"]));
        tasks.push(optional_on(agent("tail", &["report"]), &["report"]));
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::OptionalNeverNotTaken {
                task: "tail".into(),
                dependency: "report".into(),
            },
            "a task that dispatches past every untaken dependency is not conditional"
        );

        let mut tasks = routed();
        tasks.push(optional_on(reviewer("check", &["fix"], "fix", 3), &["fix"]));
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::OptionalReviseTarget {
                task: "check".into(),
                target: "fix".into(),
            }
        );
    }

    #[test]
    fn a_route_and_its_when_round_trip_through_toml_and_json() {
        let original = plan(routed());
        let text = toml::to_string(&original).unwrap();
        let from_toml = Plan::from_toml_str(&text).unwrap();
        let from_json = Plan::from_json_str(&serde_json::to_string(&original).unwrap()).unwrap();
        for back in [from_toml, from_json] {
            assert_eq!(back.tasks[2].when, original.tasks[2].when);
            let TaskKind::Route { questions, decider } = &back.tasks[1].task else {
                panic!("gate is not a route");
            };
            assert_eq!(questions[&qid("area")], area_question(&[]).into());
            assert_eq!(
                *decider,
                Decider::Model {
                    min_confidence: 0.8,
                    files: Vec::new(),
                }
            );
            back.validate().unwrap();
        }
    }

    #[test]
    fn an_integer_min_confidence_parses_from_toml() {
        let text = toml::to_string(&plan(routed()))
            .unwrap()
            .replace("min_confidence = 0.8", "min_confidence = 1");
        Plan::from_toml_str(&text).unwrap().validate().unwrap();
    }

    /// A frozen plan carries its bound values, so whatever loads it back gives every command
    /// the same ones, each in the type it was bound with.
    #[test]
    fn bound_params_round_trip_through_toml_and_json_in_their_types() {
        let mut original = plan(vec![agent("a", &[])]);
        original.params = BTreeMap::from([
            (
                "url".to_string(),
                ParamValue::String("https://x.test".into()),
            ),
            ("steps".to_string(), ParamValue::Int(3)),
            ("ratio".to_string(), ParamValue::Number(2.0)),
            ("dry_run".to_string(), ParamValue::Bool(false)),
            (
                "labels".to_string(),
                ParamValue::StringList(vec!["ci".into()]),
            ),
        ]);
        let text = toml::to_string(&original).unwrap();
        let from_toml = Plan::from_toml_str(&text).unwrap();
        let from_json = Plan::from_json_str(&serde_json::to_string(&original).unwrap()).unwrap();
        for back in [from_toml, from_json] {
            assert_eq!(back.params, original.params);
        }

        let bare = toml::to_string(&plan(vec![agent("a", &[])])).unwrap();
        assert!(!bare.contains("params"), "{bare}");
    }

    #[test]
    fn a_task_without_when_serializes_without_the_key() {
        let text = toml::to_string(&plan(vec![agent("a", &[])])).unwrap();
        assert!(!text.contains("when"), "{text}");
    }

    #[test]
    fn a_route_needs_questions() {
        let mut gate = model_route("gate", &[], &[]);
        gate.task = TaskKind::Route {
            questions: BTreeMap::new(),
            decider: Decider::Model {
                min_confidence: 0.8,
                files: Vec::new(),
            },
        };
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::RouteWithoutQuestions {
                task: "gate".into()
            }
        );
    }

    #[test]
    fn a_route_rejects_an_invalid_question() {
        let mut gate = model_route("gate", &[], &["ghost"]);
        assert_eq!(
            plan(vec![gate.clone()]).validate().unwrap_err(),
            PlanError::InvalidQuestion {
                task: "gate".into(),
                question: "area".into(),
                error: QuestionError::UnknownDrop {
                    label: label("ghost")
                },
            }
        );
        if let TaskKind::Route { questions, .. } = &mut gate.task {
            let Some(CompiledQuestion::Declared(q)) = questions.get_mut(&qid("area")) else {
                panic!("area is declared");
            };
            q.drop.clear();
            q.instructions = String::new();
        }
        assert!(matches!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::InvalidQuestion {
                error: QuestionError::EmptyInstructions,
                ..
            }
        ));
    }

    #[test]
    fn min_confidence_must_lie_in_zero_exclusive_to_one_inclusive() {
        for (value, ok) in [
            (0.0, false),
            (-0.5, false),
            (1.01, false),
            (f64::NAN, false),
            (0.01, true),
            (1.0, true),
        ] {
            let mut gate = model_route("gate", &[], &[]);
            if let TaskKind::Route { decider, .. } = &mut gate.task {
                *decider = Decider::Model {
                    min_confidence: value,
                    files: Vec::new(),
                };
            }
            let got = plan(vec![gate]).validate();
            assert_eq!(got.is_ok(), ok, "min_confidence = {value}");
            if !ok {
                assert!(matches!(
                    got.unwrap_err(),
                    PlanError::MinConfidenceOutOfRange { .. }
                ));
            }
        }
    }

    #[test]
    fn a_model_route_must_need_decision_and_an_output_route_need_not() {
        let mut gate = model_route("gate", &[], &[]);
        gate.needs = "any".into();
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::RouteNeeds {
                task: "gate".into(),
                decider: "model",
                want: NEEDS_DECISION,
                got: "any".into()
            }
        );
        plan(vec![
            agent("classify", &[]),
            output_route("gate", "classify", &[]),
        ])
        .validate()
        .unwrap();
    }

    #[test]
    fn a_human_route_must_need_human() {
        let mut gate = model_route("gate", &[], &[]);
        if let TaskKind::Route { decider, .. } = &mut gate.task {
            *decider = Decider::Human { review: None };
        }
        gate.needs = NEEDS_DECISION.into();
        assert_eq!(
            plan(vec![gate.clone()]).validate().unwrap_err(),
            PlanError::RouteNeeds {
                task: "gate".into(),
                decider: "human",
                want: NEEDS_HUMAN,
                got: NEEDS_DECISION.into()
            }
        );
        gate.needs = NEEDS_HUMAN.into();
        plan(vec![gate]).validate().unwrap();
    }

    #[test]
    fn a_human_route_round_trips_through_toml_with_its_review() {
        let decider = Decider::Human {
            review: Some("reviews/gate.md.j2".into()),
        };
        let text = toml::to_string(&decider).unwrap();
        assert_eq!(toml::from_str::<Decider>(&text).unwrap(), decider);
        let bare = toml::to_string(&Decider::Human { review: None }).unwrap();
        assert!(!bare.contains("review"), "{bare}");
    }

    #[test]
    fn a_human_route_does_not_spend() {
        let gate = human_route("gate", &[], &[("pick", pick_question("a", "items", false))]);
        assert!(!gate.task.spends());
    }

    /// One task of every kind that differs on whether it asks a model.
    fn every_kind() -> Vec<Task> {
        let propose = Task {
            task: TaskKind::Engine {
                op: EngineOp::Propose,
                source: None,
                tiebreak: None,
            },
            ..agent("propose", &[])
        };
        vec![
            agent("scan", &[]),
            model_route("gate", &["scan"], &[]),
            propose,
            human_route(
                "human",
                &[],
                &[("pick", pick_question("a", "items", false))],
            ),
            output_route("read", "scan", &[]),
        ]
    }

    #[test]
    fn model_ask_names_what_each_spending_task_asks() {
        let tasks = every_kind();
        let asks: Vec<(&str, ModelAsk)> = tasks
            .iter()
            .filter_map(|t| Some((t.name.0.as_str(), t.task.model_ask()?)))
            .collect();
        assert_eq!(
            asks,
            [
                ("scan", ModelAsk::AgentTurn),
                ("gate", ModelAsk::DecisionRoute),
                ("propose", ModelAsk::ProposeTurn),
            ]
        );
    }

    #[test]
    fn model_ask_agrees_with_spends_over_every_kind() {
        for task in every_kind() {
            assert_eq!(
                task.task.spends(),
                task.task.model_ask().is_some(),
                "{}",
                task.name.0
            );
        }
    }

    fn human_route(name: &str, deps: &[&str], questions: &[(&str, Question)]) -> Task {
        Task {
            task: TaskKind::Route {
                questions: questions
                    .iter()
                    .map(|(id, q)| (qid(id), q.clone().into()))
                    .collect(),
                decider: Decider::Human { review: None },
            },
            needs: NEEDS_HUMAN.into(),
            ..agent(name, deps)
        }
    }

    fn pick_question(task: &str, field: &str, multiple: bool) -> Question {
        Question {
            instructions: "which?".into(),
            kind: QuestionKind::Pick {
                source: crucible_contract::decision::OptionSource {
                    task: task.into(),
                    field: field.into(),
                },
                multiple,
            },
            drop: Vec::new(),
        }
    }

    fn multiple_area() -> Question {
        let mut q = area_question(&[]);
        if let QuestionKind::Choice { multiple, .. } = &mut q.kind {
            *multiple = true;
        }
        q
    }

    #[test]
    fn only_a_human_route_takes_a_pick_or_a_multiple_choice() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("nodes", FieldType::List)]);
        for (question, what) in [
            (pick_question("scan", "nodes", false), "pick"),
            (multiple_area(), "multiple choice"),
        ] {
            let mut gate = model_route("gate", &["scan"], &[]);
            if let TaskKind::Route { questions, .. } = &mut gate.task {
                questions.insert(qid("area"), question.clone().into());
            }
            assert_eq!(
                plan(vec![scan.clone(), gate]).validate().unwrap_err(),
                PlanError::HumanOnlyQuestion {
                    task: "gate".into(),
                    question: "area".into(),
                    what,
                }
            );
            let mut gate = output_route("gate", "scan", &[]);
            if let TaskKind::Route { questions, .. } = &mut gate.task {
                questions.insert(qid("area"), question.clone().into());
            }
            assert!(matches!(
                plan(vec![scan.clone(), gate]).validate().unwrap_err(),
                PlanError::HumanOnlyQuestion { .. }
            ));
            let gate = human_route("gate", &["scan"], &[("area", question)]);
            let routed = on(
                agent("go", &["gate"]),
                "gate",
                "area",
                &["frontend", "scheduler", "uncertain"],
            );
            let tasks = if what == "pick" {
                vec![scan.clone(), gate]
            } else {
                vec![scan.clone(), gate, routed]
            };
            plan(tasks).validate().unwrap();
        }
    }

    #[test]
    fn a_human_route_may_not_map_over_a_list() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("items", FieldType::List)]);
        let mut gate = human_route("gate", &["scan"], &[("area", area_question(&[]))]);
        gate.over = Some(Over::Ref(OutputRef {
            task: "scan".into(),
            field: OutputField("items".into()),
        }));
        gate.max_fanout = Some(4);
        assert_eq!(
            plan(vec![scan, gate]).validate().unwrap_err(),
            PlanError::HumanRouteWithOver {
                task: "gate".into()
            }
        );
    }

    #[test]
    fn a_human_route_may_not_ask_a_question_named_decision() {
        let gate = human_route("gate", &[], &[("decision", area_question(&[]))]);
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::ReservedQuestion {
                task: "gate".into(),
                question: "decision".into(),
            }
        );
    }

    #[test]
    fn a_pick_reads_a_list_of_strings_from_a_dependency() {
        let gate = |deps: &[&str]| {
            human_route(
                "gate",
                deps,
                &[("nodes", pick_question("scan", "nodes", true))],
            )
        };
        let scan = |emits: Emits| Task {
            emits,
            ..agent("scan", &[])
        };
        assert!(matches!(
            plan(vec![scan(Emits::default()), gate(&[])])
                .validate()
                .unwrap_err(),
            PlanError::PickNotADependency { .. }
        ));
        assert!(matches!(
            plan(vec![scan(fields(&["other"])), gate(&["scan"])])
                .validate()
                .unwrap_err(),
            PlanError::PickFieldOmitted { .. }
        ));
        assert!(matches!(
            plan(vec![
                scan(typed(&[("nodes", FieldType::String)])),
                gate(&["scan"])
            ])
            .validate()
            .unwrap_err(),
            PlanError::PickNotAList { .. }
        ));
        let numbers = crucible_contract::emits::JsonSchema::new(
            serde_json::json!({"type": "array", "items": {"type": "integer"}}),
        )
        .unwrap();
        assert!(matches!(
            plan(vec![
                scan(typed(&[("nodes", FieldType::Schema(numbers))])),
                gate(&["scan"])
            ])
            .validate()
            .unwrap_err(),
            PlanError::PickItemsNotStrings { .. }
        ));
        for emits in [
            Emits::default(),
            fields(&["nodes"]),
            typed(&[("nodes", FieldType::List)]),
        ] {
            plan(vec![scan(emits), gate(&["scan"])]).validate().unwrap();
        }
    }

    #[test]
    fn no_when_routes_on_a_pick() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("nodes", FieldType::List)]);
        let gate = human_route(
            "gate",
            &["scan"],
            &[("nodes", pick_question("scan", "nodes", false))],
        );
        let go = on(agent("go", &["gate"]), "gate", "nodes", &["uncertain"]);
        assert_eq!(
            plan(vec![scan, gate, go]).validate().unwrap_err(),
            PlanError::WhenOnPick {
                task: "go".into(),
                route: "gate".into(),
                question: "nodes".into(),
            }
        );
    }

    #[test]
    fn a_pick_question_round_trips_through_toml() {
        let mut scan = agent("scan", &[]);
        scan.emits = typed(&[("nodes", FieldType::List)]);
        let gate = human_route(
            "gate",
            &["scan"],
            &[
                ("nodes", pick_question("scan", "nodes", true)),
                ("area", multiple_area()),
            ],
        );
        let original = plan(vec![
            scan,
            gate,
            on(
                agent("go", &["gate"]),
                "gate",
                "area",
                &["frontend", "scheduler", "uncertain"],
            ),
        ]);
        let text = toml::to_string(&original).unwrap();
        assert!(text.contains("multiple = true"), "{text}");
        let back = Plan::from_toml_str(&text).unwrap();
        let (
            TaskKind::Route { questions: got, .. },
            TaskKind::Route {
                questions: want, ..
            },
        ) = (&back.tasks[1].task, &original.tasks[1].task)
        else {
            panic!("gate is not a route");
        };
        assert_eq!(got, want);
        back.validate().unwrap();
    }

    #[test]
    fn a_route_may_map_over_a_list_but_not_declare_emits() {
        let mut gate = model_route("gate", &["scan"], &[]);
        gate.over = Some(Over::Ref(OutputRef {
            task: "scan".into(),
            field: OutputField("issues".into()),
        }));
        gate.max_fanout = Some(4);
        plan(vec![agent("scan", &[]), gate]).validate().unwrap();
        let mut gate = model_route("gate", &[], &[]);
        gate.emits = fields(&["area"]);
        assert_eq!(
            plan(vec![gate]).validate().unwrap_err(),
            PlanError::EmitsOnEngineTask {
                task: "gate".into(),
                kind: "route"
            }
        );
    }

    #[test]
    fn an_output_route_reads_a_dependency_that_declares_the_question() {
        let mut gate = output_route("gate", "classify", &[]);
        gate.depends_on.clear();
        assert_eq!(
            plan(vec![agent("classify", &[]), gate])
                .validate()
                .unwrap_err(),
            PlanError::RouteSourceNotADependency {
                task: "gate".into(),
                source_task: "classify".into()
            }
        );
        let mut classify = agent("classify", &[]);
        classify.emits = fields(&["severity"]);
        assert_eq!(
            plan(vec![
                classify.clone(),
                output_route("gate", "classify", &[])
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteSourceOmitsQuestion {
                task: "gate".into(),
                source_task: "classify".into(),
                question: "area".into()
            }
        );
        classify.emits = fields(&["severity", "area"]);
        plan(vec![classify, output_route("gate", "classify", &[])])
            .validate()
            .unwrap();
    }

    #[test]
    fn when_must_name_a_route_among_the_dependencies() {
        let mut tasks = routed();
        tasks[2].depends_on = vec!["scan".into()];
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenNotADependency {
                task: "fix".into(),
                route: "gate".into()
            }
        );
        let mut tasks = routed();
        tasks[2] = on(
            agent("fix", &["scan", "gate"]),
            "scan",
            "area",
            &["scheduler"],
        );
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenNotARoute {
                task: "fix".into(),
                route: "scan".into(),
                kind: "agent"
            }
        );
    }

    #[test]
    fn when_must_name_a_declared_question_and_labels() {
        let mut tasks = routed();
        tasks[2] = on(agent("fix", &["gate"]), "gate", "aria", &["scheduler"]);
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenUnknownQuestion {
                task: "fix".into(),
                route: "gate".into(),
                question: "aria".into(),
                declared: vec!["area".into()]
            }
        );
        let mut tasks = routed();
        tasks[2] = on(agent("fix", &["gate"]), "gate", "area", &["schedular"]);
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenUnknownLabel {
                task: "fix".into(),
                route: "gate".into(),
                question: "area".into(),
                label: "schedular".into(),
                declared: vec!["scheduler".into(), "frontend".into(), "uncertain".into()]
            }
        );
        let mut tasks = routed();
        tasks[2] = on(agent("fix", &["gate"]), "gate", "area", &[]);
        assert!(matches!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenWithoutLabels { .. }
        ));
        let mut tasks = routed();
        tasks[2] = on(
            agent("fix", &["gate"]),
            "gate",
            "area",
            &["scheduler", "scheduler"],
        );
        assert!(matches!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenRepeatedLabel { .. }
        ));
    }

    #[test]
    fn every_label_of_a_routed_question_is_handled_or_dropped() {
        let mut tasks = routed();
        tasks.pop();
        assert_eq!(
            plan(tasks.clone()).validate().unwrap_err(),
            PlanError::UnroutedLabels {
                route: "gate".into(),
                question: "area".into(),
                labels: vec!["frontend".into(), "uncertain".into()]
            }
        );
        tasks[1] = model_route("gate", &["scan"], &["frontend", "uncertain"]);
        plan(tasks).validate().unwrap();
    }

    #[test]
    fn a_question_no_when_refers_to_need_not_be_routed() {
        plan(vec![
            agent("scan", &[]),
            model_route("gate", &["scan"], &[]),
        ])
        .validate()
        .unwrap();
    }

    #[test]
    fn a_when_displays_as_route_question_in_labels() {
        let task = on(
            agent("punt", &["gate"]),
            "gate",
            "area",
            &["frontend", "uncertain"],
        );
        assert_eq!(
            task.when.unwrap().to_string(),
            "gate.area in frontend|uncertain"
        );
    }

    #[test]
    fn valid_chain_topo_orders_dependencies_first() {
        let p = plan(vec![
            agent("b", &["a"]),
            agent("a", &[]),
            agent("c", &["b"]),
        ]);
        let v = p.validate().unwrap();
        let order: Vec<&str> = v.tasks_topo().map(|t| t.name.0.as_str()).collect();
        let pos = |n: &str| order.iter().position(|x| *x == n).unwrap();
        assert!(pos("a") < pos("b"));
        assert!(pos("b") < pos("c"));
    }

    #[test]
    fn topo_is_declaration_stable_for_independent_tasks() {
        let p = plan(vec![agent("z", &[]), agent("m", &[]), agent("a", &[])]);
        let v = p.validate().unwrap();
        let order: Vec<&str> = v.tasks_topo().map(|t| t.name.0.as_str()).collect();
        assert_eq!(
            order,
            vec!["z", "m", "a"],
            "ties break in declaration order"
        );
    }

    #[test]
    fn duplicate_names_rejected() {
        let err = plan(vec![agent("a", &[]), agent("a", &[])])
            .validate()
            .unwrap_err();
        assert!(matches!(err, PlanError::DuplicateTask { task } if task == "a"));
    }

    #[test]
    fn unknown_dependency_rejected() {
        let err = plan(vec![agent("a", &["ghost"])]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::UnknownDependency {
                task: "a".to_owned(),
                dependency: "ghost".to_owned(),
            }
        );
    }

    #[test]
    fn self_dependency_rejected() {
        let err = plan(vec![agent("a", &["a"])]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::SelfDependency {
                task: "a".to_owned()
            }
        );
    }

    #[test]
    fn cycle_rejected_and_named() {
        let err = plan(vec![agent("a", &["b"]), agent("b", &["a"])])
            .validate()
            .unwrap_err();
        let PlanError::DependencyCycle { tasks } = err else {
            panic!("expected a cycle, got {err}");
        };
        assert_eq!(tasks, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn unsupported_plan_versions_are_rejected() {
        for version in [0, 3, u32::MAX] {
            let mut p = plan(vec![agent("a", &[])]);
            p.version = version;
            assert_eq!(
                p.validate().unwrap_err(),
                PlanError::UnsupportedVersion { version }
            );
        }
    }

    #[test]
    fn a_session_stays_in_one_sandbox() {
        let in_session = |name: &str, deps: &[&str], sandbox: Option<&str>| {
            let mut task = agent(name, deps);
            if let TaskKind::Agent { sandbox: slot, .. } = &mut task.task {
                *slot = sandbox.map(str::to_string);
            }
            task.session = Some("s".into());
            task
        };
        plan(vec![
            in_session("a", &[], Some("go")),
            in_session("b", &["a"], Some("go")),
        ])
        .validate()
        .expect("one sandbox");
        for second in [Some("jira"), None] {
            let err = plan(vec![
                in_session("a", &[], Some("go")),
                in_session("b", &["a"], second),
            ])
            .validate()
            .expect_err("a transcript would cross sandboxes");
            assert_eq!(
                err,
                PlanError::SessionSpansSandboxes {
                    session: "s".into(),
                    first: "a".into(),
                    second: "b".into(),
                }
            );
        }
    }

    #[test]
    fn a_propose_session_runs_in_the_default_sandbox() {
        let propose = || {
            let mut task = agent("propose", &[]);
            task.task = TaskKind::Engine {
                op: EngineOp::Propose,
                source: None,
                tiebreak: None,
            };
            task.session = Some("s".into());
            task
        };
        let review = |sandbox: Option<&str>| {
            let mut task = agent("review", &["propose"]);
            if let TaskKind::Agent { sandbox: slot, .. } = &mut task.task {
                *slot = sandbox.map(str::to_string);
            }
            task.session = Some("s".into());
            task
        };
        plan(vec![propose(), review(None)])
            .validate()
            .expect("both in the default sandbox");
        assert_eq!(
            plan(vec![propose(), review(Some("bare"))])
                .validate()
                .unwrap_err(),
            PlanError::SessionSpansSandboxes {
                session: "s".into(),
                first: "propose".into(),
                second: "review".into(),
            }
        );
    }

    #[test]
    fn shared_sessions_must_be_serial_and_nonisolated() {
        let mut first = agent("first", &[]);
        first.session = Some("solver".into());
        let mut next = agent("next", &["first"]);
        next.session = Some("solver".into());
        assert!(plan(vec![first.clone(), next]).validate().is_ok());

        let mut racing = agent("racing", &[]);
        racing.session = Some("solver".into());
        let err = plan(vec![first.clone(), racing]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::UnorderedSession {
                left: "first".to_owned(),
                right: "racing".to_owned(),
                session: "solver".to_owned(),
            }
        );

        first.isolation = Some(Isolation::Worktree);
        let err = plan(vec![first]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::SessionWithIsolation {
                task: "first".to_owned(),
                session: "solver".to_owned(),
            }
        );
    }

    #[test]
    fn zero_or_negative_budget_rejected() {
        for usd in [0.0, -1.0, f64::NAN] {
            let mut p = plan(vec![agent("a", &[])]);
            p.budget = PlanBudget { usd };
            assert!(p.validate().is_err(), "budget {usd} should be rejected");
        }
    }

    #[test]
    fn top_k_without_dependencies_rejected() {
        let t = Task {
            inputs: Default::default(),
            bounded_outputs: false,
            name: "pick".into(),
            task: TaskKind::TopK {
                k: 1,
                direction: Direction::Lower,
            },
            depends_on: vec![],
            session: None,
            needs: "any".into(),
            required: true,
            execution: None,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        };
        let err = plan(vec![t]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::TopKWithoutDependencies {
                task: "pick".to_owned()
            }
        );
    }

    #[test]
    fn engine_tasks_are_authorable_data_but_legacy_kind_aliases_are_rejected() {
        let authored = "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"score\"\nkind = \"engine\"\nop = \"measure\"\n";
        let plan = Plan::from_toml_str(authored).unwrap();
        assert!(matches!(
            plan.tasks[0].task,
            TaskKind::Engine {
                op: EngineOp::Measure,
                source: None,
                tiebreak: None
            }
        ));

        for kind in ["engine_apply", "engine_measure", "engine_decide"] {
            let src = format!(
                "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"x\"\nkind = \"{kind}\"\n"
            );
            assert!(
                Plan::from_toml_str(&src).is_err(),
                "legacy kind alias {kind:?} must not parse"
            );
        }
    }

    #[test]
    fn toml_front_end_parses_all_kinds() {
        let src = r#"
            version = 1
            [budget]
            usd = 2.5

            [[task]]
            name = "propose-a"
            kind = "agent"
            prompt = "try the cache approach"
            model = "opus"
            effort = "high"

            [[task]]
            name = "propose-b"
            kind = "agent"
            prompt = "try the algorithm swap"
            harness = "codex"

            [[task]]
            name = "measure-a"
            kind = "command"
            command = "bench.sh"
            depends_on = ["propose-a"]
            needs = "gpu"

            [[task]]
            name = "measure-b"
            kind = "command"
            command = "bench.sh"
            depends_on = ["propose-b"]
            needs = "gpu"

            [[task]]
            name = "pick"
            kind = "top_k"
            k = 1
            direction = "lower"
            depends_on = ["measure-a", "measure-b"]
        "#;
        let v = Plan::from_toml_str(src).unwrap().validate().unwrap();
        assert_eq!(v.plan().tasks.len(), 5);
        let pick = v.get(&"pick".into()).unwrap();
        assert!(matches!(
            pick.task,
            TaskKind::TopK {
                k: 1,
                direction: Direction::Lower
            }
        ));
        let b = v.get(&"propose-b".into()).unwrap();
        match &b.task {
            TaskKind::Agent { harness, .. } => assert_eq!(*harness, Some(Harness::Codex)),
            other => panic!("expected agent task, got {other:?}"),
        }
    }

    #[test]
    fn json_front_end_round_trips() {
        let p = plan(vec![agent("a", &[]), agent("b", &["a"])]);
        let json = serde_json::to_string(&p).unwrap();
        let back = Plan::from_json_str(&json).unwrap().validate().unwrap();
        assert_eq!(back.plan().tasks.len(), 2);
    }

    fn emitting(name: &str, deps: &[&str], emits: &[&str]) -> Task {
        let mut t = agent(name, deps);
        t.emits = fields(emits);
        t
    }

    fn fields(names: &[&str]) -> Emits {
        Emits::Fields(
            names
                .iter()
                .map(|f| OutputField((*f).to_string()))
                .collect(),
        )
    }

    fn typed(pairs: &[(&str, FieldType)]) -> Emits {
        Emits::Typed(
            pairs
                .iter()
                .map(|(f, ty)| (OutputField((*f).to_string()), ty.clone()))
                .collect(),
        )
    }

    fn one_of(labels: &[&str]) -> FieldType {
        FieldType::OneOf(labels.iter().map(|l| Label::new(*l).unwrap()).collect())
    }

    fn top_k(name: &str, deps: &[&str]) -> Task {
        Task {
            inputs: Default::default(),
            bounded_outputs: false,
            name: name.into(),
            task: TaskKind::TopK {
                k: 1,
                direction: Direction::Higher,
            },
            depends_on: deps.iter().map(|d| (*d).into()).collect(),
            session: None,
            needs: "any".into(),
            required: true,
            execution: None,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        }
    }

    #[test]
    fn emits_fields_must_be_short_identifiers_without_duplicates() {
        for bad in ["", "has-dash", "sp ace", &"x".repeat(65)] {
            let err = plan(vec![emitting("a", &[], &[bad])])
                .validate()
                .unwrap_err();
            assert!(
                matches!(err, PlanError::InvalidOutputField { ref field, .. } if field == bad),
                "{bad:?}: {err}"
            );
        }
        let err = plan(vec![emitting("a", &[], &["score", "score"])])
            .validate()
            .unwrap_err();
        assert_eq!(
            err,
            PlanError::DuplicateOutputField {
                task: "a".to_owned(),
                field: "score".to_owned(),
            }
        );
        assert!(
            plan(vec![emitting("a", &[], &["score", "pass", "note_1"])])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn emits_is_rejected_on_top_k_and_engine_tasks() {
        let mut pick = top_k("pick", &["a"]);
        pick.emits = fields(&["kept"]);
        let err = plan(vec![agent("a", &[]), pick]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::EmitsOnEngineTask {
                task: "pick".to_owned(),
                kind: "top_k",
            }
        );

        let mut measure = agent("measure", &[]);
        measure.task = TaskKind::Engine {
            op: EngineOp::Measure,
            source: None,
            tiebreak: None,
        };
        measure.emits = fields(&["score"]);
        let err = plan(vec![measure]).validate().unwrap_err();
        assert!(matches!(err, PlanError::EmitsOnEngineTask { .. }), "{err}");
    }

    #[test]
    fn top_k_dependency_declaring_emits_must_include_score() {
        let err = plan(vec![
            emitting("m", &[], &["latency_ms"]),
            top_k("pick", &["m"]),
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::TopKSourceOmitsScore {
                task: "pick".to_owned(),
                dependency: "m".to_owned(),
            }
        );

        assert!(
            plan(vec![emitting("m", &[], &["score"]), top_k("pick", &["m"])])
                .validate()
                .is_ok()
        );
        // Empty emits = undeclared = unchecked.
        assert!(
            plan(vec![agent("m", &[]), top_k("pick", &["m"])])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn top_k_dependency_on_an_engine_task_without_a_score_is_rejected() {
        let engine = |name: &str, op: EngineOp| {
            let mut t = agent(name, &[]);
            t.task = TaskKind::Engine {
                op,
                source: None,
                tiebreak: None,
            };
            t
        };
        for op in [EngineOp::Propose, EngineOp::Apply] {
            let err = plan(vec![engine("e", op), top_k("pick", &["e"])])
                .validate()
                .unwrap_err();
            assert_eq!(
                err,
                PlanError::TopKSourceOmitsScore {
                    task: "pick".to_owned(),
                    dependency: "e".to_owned(),
                },
                "{op:?}"
            );
        }
        // Measure reports a score, so it stays a valid top_k input.
        assert!(
            plan(vec![engine("e", EngineOp::Measure), top_k("pick", &["e"])])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn grade_source_declaring_emits_must_include_score() {
        let mut source = emitting("score", &[], &["latency_ms"]);
        source.task = TaskKind::Evaluate {
            command: "./x.sh".into(),
            threshold: None,
            direction: None,
        };
        let mut grade = agent("grade", &["score"]);
        grade.task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("score".into()),
            tiebreak: None,
        };
        let err = plan(vec![source, grade]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::GradeSourceOmitsScore {
                task: "grade".to_owned(),
                from: "score".to_owned(),
            }
        );
    }

    #[test]
    fn thresholded_evaluate_declaring_emits_must_include_score() {
        let mut t = emitting("latency", &[], &["latency_ms"]);
        t.task = TaskKind::Evaluate {
            command: "./x.sh".into(),
            threshold: Some(10.0),
            direction: Some(Direction::Lower),
        };
        let err = plan(vec![t.clone()]).validate().unwrap_err();
        assert_eq!(
            err,
            PlanError::ThresholdedEvaluateOmitsScore {
                task: "latency".to_owned()
            }
        );

        t.emits = fields(&["latency_ms", "score"]);
        assert!(plan(vec![t]).validate().is_ok());
    }

    #[test]
    fn typed_emits_parse_from_toml_and_json_and_keep_their_form() {
        let toml = r#"
version = 1
[budget]
usd = 1.0
[[task]]
name = "classify"
kind = "command"
command = "./c.sh"
emits = { score = "number", tier = ["high", "low"], notes = "list" }
[[task]]
name = "legacy"
kind = "command"
command = "./l.sh"
emits = ["lines"]
"#;
        let plan = Plan::from_toml_str(toml).unwrap().validate().unwrap();
        let tasks = &plan.plan().tasks;
        assert_eq!(
            tasks[0].emits,
            typed(&[
                ("score", FieldType::Number),
                ("tier", one_of(&["high", "low"])),
                ("notes", FieldType::List),
            ])
        );
        assert_eq!(tasks[1].emits, fields(&["lines"]));

        let json = serde_json::to_value(&tasks[0]).unwrap();
        assert_eq!(
            json["emits"],
            serde_json::json!({"notes": "list", "score": "number", "tier": ["high", "low"]})
        );
        let back: Task = serde_json::from_value(json).unwrap();
        assert_eq!(back.emits, tasks[0].emits);
        let legacy = serde_json::to_value(&tasks[1]).unwrap();
        assert_eq!(legacy["emits"], serde_json::json!(["lines"]));

        let text = toml::to_string(plan.plan()).unwrap();
        let again = Plan::from_toml_str(&text).unwrap();
        assert_eq!(again.tasks[0].emits, tasks[0].emits);
        assert_eq!(again.tasks[1].emits, tasks[1].emits);
    }

    #[test]
    fn a_malformed_typed_emits_does_not_parse_or_validate() {
        let parse = |emits: &str| {
            let toml = format!(
                "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"x\"\nemits = {emits}\n"
            );
            format!("{:#}", Plan::from_toml_str(&toml).unwrap_err())
        };
        for (emits, needle) in [
            (r#"{ score = "float" }"#, "a field type"),
            (r#"{ score = 3 }"#, "a field type"),
            (r#"{ tier = ["hi-gh"] }"#, "not an identifier"),
            (r#"{ tier = [] }"#, "names no labels"),
            (r#"{ tier = ["a", "a"] }"#, "listed twice"),
            (r#""score""#, "a list of field names, or a table"),
        ] {
            let err = parse(emits);
            assert!(err.contains(needle), "{emits}: {err}");
        }
        let duplicate = serde_json::from_str::<Emits>(r#"{"a": "string", "a": "list"}"#)
            .unwrap_err()
            .to_string();
        assert!(duplicate.contains("declared twice"), "{duplicate}");

        let mut t = agent("a", &[]);
        t.emits = typed(&[("tier", FieldType::OneOf(Vec::new()))]);
        assert_eq!(
            plan(vec![t]).validate().unwrap_err(),
            PlanError::InvalidFieldType {
                task: "a".into(),
                field: "tier".into(),
                error: FieldTypeError::NoLabels,
            }
        );
        let mut t = agent("a", &[]);
        t.emits = typed(&[("bad-name", FieldType::String)]);
        assert!(matches!(
            plan(vec![t]).validate().unwrap_err(),
            PlanError::InvalidOutputField { .. }
        ));
    }

    #[test]
    fn a_score_source_that_types_its_score_must_type_it_numeric() {
        for ty in [FieldType::Number, FieldType::Integer] {
            let mut m = agent("m", &[]);
            m.emits = typed(&[("score", ty)]);
            plan(vec![m, top_k("pick", &["m"])]).validate().unwrap();
        }
        for ty in [
            FieldType::String,
            FieldType::Boolean,
            FieldType::List,
            FieldType::Object,
            one_of(&["high"]),
        ] {
            let mut m = agent("m", &[]);
            m.emits = typed(&[("score", ty.clone())]);
            assert_eq!(
                plan(vec![m, top_k("pick", &["m"])]).validate().unwrap_err(),
                PlanError::ScoreNotNumeric {
                    task: "pick".into(),
                    source_task: "m".into(),
                    declared: ty,
                }
            );
        }
        let mut m = agent("m", &[]);
        m.emits = typed(&[("latency_ms", FieldType::Number)]);
        assert_eq!(
            plan(vec![m, top_k("pick", &["m"])]).validate().unwrap_err(),
            PlanError::TopKSourceOmitsScore {
                task: "pick".into(),
                dependency: "m".into(),
            }
        );

        let evaluate = |emits: Emits| {
            let mut e = agent("e", &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: None,
                direction: None,
            };
            e.emits = emits;
            e
        };
        let mut grade = agent("grade", &["e"]);
        grade.task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("e".into()),
            tiebreak: None,
        };
        assert_eq!(
            plan(vec![
                evaluate(typed(&[("score", FieldType::Boolean)])),
                grade.clone()
            ])
            .validate()
            .unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "grade".into(),
                source_task: "e".into(),
                declared: FieldType::Boolean,
            }
        );
        assert_eq!(
            plan(vec![
                evaluate(typed(&[("pass", FieldType::Boolean)])),
                grade.clone()
            ])
            .validate()
            .unwrap_err(),
            PlanError::GradeSourceOmitsScore {
                task: "grade".into(),
                from: "e".into(),
            }
        );
        plan(vec![
            evaluate(typed(&[("score", FieldType::Integer)])),
            grade,
        ])
        .validate()
        .unwrap();

        let mut thresholded = evaluate(typed(&[("score", FieldType::String)]));
        thresholded.task = TaskKind::Evaluate {
            command: "./x.sh".into(),
            threshold: Some(1.0),
            direction: Some(Direction::Lower),
        };
        assert_eq!(
            plan(vec![thresholded.clone()]).validate().unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "e".into(),
                source_task: "e".into(),
                declared: FieldType::String,
            }
        );
        thresholded.emits = typed(&[("pass", FieldType::Boolean)]);
        assert_eq!(
            plan(vec![thresholded.clone()]).validate().unwrap_err(),
            PlanError::ThresholdedEvaluateOmitsScore { task: "e".into() }
        );
        thresholded.emits = typed(&[("score", FieldType::Number)]);
        plan(vec![thresholded]).validate().unwrap();
    }

    #[test]
    fn a_grade_tiebreak_that_declares_emits_must_declare_a_numeric_score() {
        let evaluate = |name: &str, emits: Emits| {
            let mut e = agent(name, &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: None,
                direction: None,
            };
            e.emits = emits;
            e
        };
        let mut grade = agent("grade", &["e", "tb"]);
        grade.task = TaskKind::Engine {
            op: EngineOp::Grade,
            source: Some("e".into()),
            tiebreak: Some("tb".into()),
        };
        let with = |tiebreak: Emits| {
            plan(vec![
                evaluate("e", typed(&[("score", FieldType::Number)])),
                evaluate("tb", tiebreak),
                grade.clone(),
            ])
            .validate()
        };
        with(Emits::default()).unwrap();
        with(fields(&["score"])).unwrap();
        with(typed(&[("score", FieldType::Integer)])).unwrap();
        with(typed(&[("score", FieldType::Number)])).unwrap();
        assert_eq!(
            with(typed(&[("score", FieldType::String)])).unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "grade".into(),
                source_task: "tb".into(),
                declared: FieldType::String,
            }
        );
        for omitted in [fields(&["pass"]), typed(&[("pass", FieldType::Boolean)])] {
            assert_eq!(
                with(omitted).unwrap_err(),
                PlanError::GradeSourceOmitsScore {
                    task: "grade".into(),
                    from: "tb".into(),
                }
            );
        }
    }

    fn noul_route(name: &str, source: &str) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(
                    qid("urgent"),
                    Question {
                        instructions: "Urgent?".into(),
                        kind: QuestionKind::Noul,
                        drop: Vec::new(),
                    }
                    .into(),
                )]),
                decider: Decider::Output {
                    task: source.into(),
                },
            },
            ..agent(name, &[source])
        }
    }

    #[test]
    fn an_output_route_question_must_be_answerable_by_the_declared_type() {
        let check = |question: &str, ty: FieldType| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[(question, ty)]);
            let gate = if question == "area" {
                output_route("gate", "classify", &[])
            } else {
                noul_route("gate", "classify")
            };
            plan(vec![classify, gate]).validate()
        };
        for ok in [
            one_of(&["scheduler", "frontend"]),
            one_of(&["frontend"]),
            one_of(&["scheduler", "uncertain"]),
        ] {
            check("area", ok).unwrap();
        }
        for (bad, expected) in [
            (
                FieldType::String,
                "labels from scheduler|frontend|uncertain",
            ),
            (
                FieldType::Boolean,
                "labels from scheduler|frontend|uncertain",
            ),
            (
                one_of(&["scheduler", "backend"]),
                "labels from scheduler|frontend|uncertain",
            ),
        ] {
            assert_eq!(
                check("area", bad.clone()).unwrap_err(),
                PlanError::RouteSourceUnanswerable {
                    task: "gate".into(),
                    source_task: "classify".into(),
                    question: "area".into(),
                    declared: Box::new(bad),
                    expected: expected.into(),
                }
            );
        }
        for ok in [
            FieldType::Boolean,
            one_of(&["yes", "no"]),
            one_of(&["no", "uncertain"]),
        ] {
            check("urgent", ok).unwrap();
        }
        for bad in [
            FieldType::String,
            FieldType::Integer,
            one_of(&["yes", "maybe"]),
        ] {
            let err = check("urgent", bad.clone()).unwrap_err();
            assert_eq!(
                err,
                PlanError::RouteSourceUnanswerable {
                    task: "gate".into(),
                    source_task: "classify".into(),
                    question: "urgent".into(),
                    declared: Box::new(bad),
                    expected: "\"boolean\" or labels from yes|no|uncertain".into(),
                }
            );
        }
        let mut classify = agent("classify", &[]);
        classify.emits = typed(&[("severity", one_of(&["high"]))]);
        assert_eq!(
            plan(vec![classify, output_route("gate", "classify", &[])])
                .validate()
                .unwrap_err(),
            PlanError::RouteSourceOmitsQuestion {
                task: "gate".into(),
                source_task: "classify".into(),
                question: "area".into(),
            }
        );
        let message = check("area", FieldType::String).unwrap_err().to_string();
        assert!(
            message.contains("which declares it string; \"area\" answers labels from"),
            "{message}"
        );
    }

    #[test]
    fn over_must_name_a_declared_list() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let audit = || {
            let mut t = agent("audit", &["discover"]);
            t.over = Some(Over::Ref(targets.clone()));
            t.max_fanout = Some(4);
            t
        };
        let with = |emits: Emits| {
            let mut discover = agent("discover", &[]);
            discover.emits = emits;
            plan(vec![discover, audit()]).validate()
        };
        with(Emits::default()).unwrap();
        with(fields(&["targets"])).unwrap();
        with(typed(&[("targets", FieldType::List)])).unwrap();
        for bad in [FieldType::Object, FieldType::String, one_of(&["a"])] {
            assert_eq!(
                with(typed(&[("targets", bad.clone())])).unwrap_err(),
                PlanError::OverNotAList {
                    task: "audit".into(),
                    reference: "discover.targets".into(),
                    producer: "discover".into(),
                    declared: bad,
                }
            );
        }
        for omitted in [fields(&["other"]), typed(&[("other", FieldType::List)])] {
            assert_eq!(
                with(omitted).unwrap_err(),
                PlanError::OverFieldOmitted {
                    task: "audit".into(),
                    reference: "discover.targets".into(),
                    producer: "discover".into(),
                    field: "targets".into(),
                }
            );
        }
    }

    fn schema(document: serde_json::Value) -> FieldType {
        FieldType::Schema(crucible_contract::emits::JsonSchema::new(document).unwrap())
    }

    #[test]
    fn a_schema_field_satisfies_a_consumer_through_its_top_level_type() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let over = |ty: FieldType| {
            let mut discover = agent("discover", &[]);
            discover.emits = typed(&[("targets", ty)]);
            let mut audit = agent("audit", &["discover"]);
            audit.over = Some(Over::Ref(targets.clone()));
            audit.max_fanout = Some(4);
            plan(vec![discover, audit]).validate()
        };
        over(schema(
            serde_json::json!({"type": "array", "items": {"type": "string"}}),
        ))
        .unwrap();
        for bad in [
            schema(serde_json::json!({"type": "object"})),
            schema(serde_json::json!({"items": {"type": "string"}})),
            schema(serde_json::json!({"type": ["array", "null"]})),
        ] {
            assert_eq!(
                over(bad.clone()).unwrap_err(),
                PlanError::OverNotAList {
                    task: "audit".into(),
                    reference: "discover.targets".into(),
                    producer: "discover".into(),
                    declared: bad,
                }
            );
        }

        let scored = |ty: FieldType| {
            let mut e = agent("e", &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: Some(0.5),
                direction: Some(Direction::Higher),
            };
            e.emits = typed(&[("score", ty)]);
            plan(vec![e]).validate()
        };
        scored(schema(serde_json::json!({"type": "number", "minimum": 0}))).unwrap();
        scored(schema(serde_json::json!({"type": "integer"}))).unwrap();
        let unscored = schema(serde_json::json!({"minimum": 0}));
        assert_eq!(
            scored(unscored.clone()).unwrap_err(),
            PlanError::ScoreNotNumeric {
                task: "e".into(),
                source_task: "e".into(),
                declared: unscored,
            }
        );

        let routed = |ty: FieldType| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[("urgent", ty)]);
            plan(vec![classify, noul_route("gate", "classify")]).validate()
        };
        routed(schema(serde_json::json!({"type": "boolean"}))).unwrap();
        routed(schema(
            serde_json::json!({"enum": ["yes", "no", "uncertain"]}),
        ))
        .unwrap();
        routed(schema(serde_json::json!({"enum": [true, false]}))).unwrap();
        let unanswerable = schema(serde_json::json!({"enum": ["yes", "maybe"]}));
        assert_eq!(
            routed(unanswerable.clone()).unwrap_err(),
            PlanError::RouteSourceUnanswerable {
                task: "gate".into(),
                source_task: "classify".into(),
                question: "urgent".into(),
                declared: Box::new(unanswerable),
                expected: "\"boolean\" or labels from yes|no|uncertain".into(),
            }
        );
    }

    #[test]
    fn over_a_schema_field_needs_items_that_are_provably_strings() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let over = |document: serde_json::Value| {
            let mut discover = agent("discover", &[]);
            discover.emits = typed(&[("targets", schema(document))]);
            let mut audit = agent("audit", &["discover"]);
            audit.over = Some(Over::Ref(targets.clone()));
            audit.max_fanout = Some(4);
            plan(vec![discover, audit]).validate()
        };
        for ok in [
            serde_json::json!({"type": "array", "items": {"type": "string"}}),
            serde_json::json!({"type": "array", "items": {"enum": ["a", "b"]}}),
            serde_json::json!({"type": "array", "items": {"const": "only"}}),
            serde_json::json!({
                "type": "array",
                "$defs": {"lane": {"type": "string", "minLength": 1}},
                "items": {"$ref": "#/$defs/lane"}
            }),
            serde_json::json!({"type": "array", "items": {"anyOf": [{"const": "a"}, {"type": "string"}]}}),
            serde_json::json!({"type": "array", "prefixItems": [{"const": "x"}], "items": false}),
        ] {
            over(ok.clone()).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, why) in [
            (
                serde_json::json!({"type": "array"}),
                "it declares no `items`, so an item may be anything",
            ),
            (
                serde_json::json!({"type": "array", "items": {"type": "integer"}}),
                "its `items` is {\"type\":\"integer\"}, which does not make every item a string",
            ),
            (
                serde_json::json!({"type": "array", "items": {"enum": ["a", 1]}}),
                "its `items` is {\"enum\":[\"a\",1]}, which does not make every item a string",
            ),
            (
                serde_json::json!({"type": "array", "items": {"anyOf": [{"type": "string"}, {"type": "null"}]}}),
                "which does not make every item a string",
            ),
            (
                serde_json::json!({"type": "array", "prefixItems": [{"type": "integer"}], "items": {"type": "string"}}),
                "its `prefixItems[0]` is {\"type\":\"integer\"}",
            ),
            (
                serde_json::json!({"type": "array", "prefixItems": [{"type": "string"}]}),
                "an item past its `prefixItems` may be anything",
            ),
        ] {
            match over(bad.clone()).unwrap_err() {
                PlanError::OverItemsNotStrings {
                    task,
                    reference,
                    why: got,
                    ..
                } => {
                    assert_eq!(
                        (task.as_str(), reference.as_str()),
                        ("audit", "discover.targets")
                    );
                    assert!(got.contains(why), "{bad}: {got}");
                }
                other => panic!("{bad}: {other}"),
            }
        }
    }

    #[test]
    fn a_toml_plan_gets_the_same_exact_checks() {
        let toml = |items: &str| {
            format!(
                "version = 1\n[budget]\nusd = 1.0\n\
                 [[task]]\nname = \"discover\"\nkind = \"command\"\ncommand = \"true\"\n\
                 emits = {{ lanes = {{ schema = '{{\"type\":\"array\",\"items\":{items}}}' }} }}\n\
                 [[task]]\nname = \"audit\"\nkind = \"command\"\ncommand = \"true\"\n\
                 depends_on = [\"discover\"]\nover = {{ task = \"discover\", field = \"lanes\" }}\nmax_fanout = 4\n"
            )
        };
        Plan::from_toml_str(&toml(r#"{"type":"string"}"#))
            .unwrap()
            .validate()
            .unwrap();
        let err = Plan::from_toml_str(&toml(r#"{"type":"number"}"#))
            .unwrap()
            .validate()
            .unwrap_err();
        assert!(
            matches!(err, PlanError::OverItemsNotStrings { .. }),
            "{err}"
        );
    }

    #[test]
    fn a_numeric_schema_whose_enum_holds_a_non_number_is_no_score() {
        let scored = |document: serde_json::Value| {
            let mut e = agent("e", &[]);
            e.task = TaskKind::Evaluate {
                command: "./x.sh".into(),
                threshold: Some(0.5),
                direction: Some(Direction::Higher),
            };
            e.emits = typed(&[("score", schema(document))]);
            plan(vec![e]).validate()
        };
        scored(serde_json::json!({"type": "number", "enum": [0, 0.5, 1]})).unwrap();
        assert!(matches!(
            scored(serde_json::json!({"type": "number", "enum": [0, "high"]})).unwrap_err(),
            PlanError::ScoreNotNumeric { .. }
        ));
    }

    #[test]
    fn a_when_label_a_typed_source_can_never_give_is_refused() {
        let with = |ty: FieldType, is: &[&str], rest: &[&str]| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[("area", ty)]);
            plan(vec![
                classify,
                output_route("gate", "classify", &[]),
                on(agent("fix", &["gate"]), "gate", "area", is),
                on(agent("rest", &["gate"]), "gate", "area", rest),
            ])
            .validate()
        };
        let enum_of = |labels: &[&str]| schema(serde_json::json!({"enum": labels}));
        for ty in [
            one_of(&["scheduler", "frontend"]),
            enum_of(&["scheduler", "frontend"]),
        ] {
            with(ty.clone(), &["scheduler"], &["frontend"]).unwrap_or_else(|e| {
                panic!("{ty}: labels the source cannot give need no task: {e}")
            });
            assert_eq!(
                with(ty.clone(), &["scheduler"], &["frontend", "uncertain"]).unwrap_err(),
                PlanError::WhenNeverAnswered(Box::new(NeverAnswered {
                    task: "rest".into(),
                    route: "gate".into(),
                    question: "area".into(),
                    label: "uncertain".into(),
                    source_task: "classify".into(),
                    declared: ty.clone(),
                    possible: vec!["frontend".into(), "scheduler".into()],
                })),
                "{ty}"
            );
            assert!(
                matches!(
                    with(ty.clone(), &["scheduler"], &[]).unwrap_err(),
                    PlanError::WhenWithoutLabels { .. }
                ),
                "{ty}"
            );
        }
        let untyped = with(FieldType::String, &["scheduler"], &["frontend"]);
        assert!(
            matches!(untyped, Err(PlanError::RouteSourceUnanswerable { .. })),
            "{untyped:?}"
        );
        let message = with(
            enum_of(&["scheduler", "frontend"]),
            &["scheduler"],
            &["frontend", "uncertain"],
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains("gate.area can never be answered \"uncertain\""),
            "{message}"
        );
    }

    #[test]
    fn a_task_with_schema_types_round_trips_through_json_and_toml() {
        let mut t = agent("probe", &[]);
        t.emits = typed(&[(
            "lanes",
            schema(serde_json::json!({"type": "array", "items": {"default": null}})),
        )]);
        t.emits_files = vec![
            "REPORT.md".into(),
            DeclaredFile {
                path: "RESULT.json".into(),
                schema: Some(
                    crucible_contract::emits::JsonSchema::new(
                        serde_json::json!({"type": "object", "properties": {"x": {"const": null}}}),
                    )
                    .unwrap(),
                ),
            },
        ];
        let json = serde_json::to_string(&t).unwrap();
        let back: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(back.emits, t.emits);
        assert_eq!(back.emits_files, t.emits_files);
        let toml = toml::to_string(&t).unwrap();
        let back: Task = toml::from_str(&toml).unwrap();
        assert_eq!(back.emits, t.emits);
        assert_eq!(back.emits_files, t.emits_files);

        let untyped = agent("plain", &[]);
        let mut listed = untyped.clone();
        listed.emits_files = vec!["A.md".into(), "B.md".into()];
        assert!(
            serde_json::to_string(&listed)
                .unwrap()
                .contains(r#""emits_files":["A.md","B.md"]"#)
        );
    }

    #[test]
    fn declared_names_the_field_in_either_form() {
        assert_eq!(Emits::default().field("a"), Declared::Unchecked);
        assert_eq!(typed(&[]).field("a"), Declared::Unchecked);
        assert_eq!(fields(&["a"]).field("a"), Declared::Untyped);
        assert_eq!(fields(&["a"]).field("b"), Declared::Omitted);
        assert_eq!(
            typed(&[("a", FieldType::List)]).field("a"),
            Declared::Typed(&FieldType::List)
        );
        assert_eq!(
            typed(&[("a", FieldType::List)]).field("b"),
            Declared::Omitted
        );
        assert_eq!(
            typed(&[("b", FieldType::List), ("a", FieldType::String)]).names(),
            ["a", "b"]
        );
        assert_eq!(fields(&["b", "a"]).names(), ["b", "a"]);
    }

    fn advisory(name: &str, deps: &[&str]) -> Task {
        let mut t = agent(name, deps);
        t.required = false;
        t
    }

    fn folding(name: &str, deps: &[&str]) -> Task {
        let mut t = agent(name, deps);
        t.join = Join::Passed;
        t
    }

    #[test]
    fn a_required_task_cannot_join_all_on_an_advisory_dependency() {
        let err = plan(vec![advisory("copy", &[]), agent("gate", &["copy"])])
            .validate()
            .unwrap_err();
        assert_eq!(
            err,
            PlanError::AdvisoryGatesRequired {
                task: "gate".to_owned(),
                dependency: "copy".to_owned(),
            }
        );
        let rendered = err.to_string();
        assert!(rendered.contains("\"gate\""), "{rendered}");
        assert!(rendered.contains("\"copy\""), "{rendered}");
    }

    #[test]
    fn advisory_gating_through_all_join_hops_is_reported_at_the_closest_edge() {
        // root -> mid -> near -> copy, every hop join = "all" and everything but the
        // advisory tail required: the violation is the near/copy edge.
        let err = plan(vec![
            advisory("copy", &[]),
            agent("near", &["copy"]),
            agent("mid", &["near"]),
            agent("root", &["mid"]),
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::AdvisoryGatesRequired {
                task: "near".to_owned(),
                dependency: "copy".to_owned(),
            }
        );
    }

    #[test]
    fn a_passed_join_exempts_the_gate_and_everything_above_it() {
        let p = plan(vec![
            agent("propose", &[]),
            agent("correctness", &["propose"]),
            advisory("copy", &["propose"]),
            folding("gate", &["correctness", "copy"]),
            agent("apply", &["gate"]),
            agent("measure", &["apply"]),
        ]);
        assert!(p.validate().is_ok());
    }

    /// A settled join names the dependencies it reports on, so a task that names none has
    /// nothing to wait for and nothing to read.
    #[test]
    fn a_settled_join_needs_at_least_one_dependency() {
        let mut tip = agent("report", &[]);
        tip.join = Join::Settled;
        assert_eq!(
            plan(vec![tip]).validate().unwrap_err(),
            PlanError::JoinSettledWithoutDependencies {
                task: "report".to_owned()
            }
        );
    }

    /// The reducer, the engine-owned report, and every engine operation read their inputs
    /// against a fixed typed context, so a per-dependency envelope has nowhere to land. `top_k`
    /// and `report` never accept `join` from the DSL at all, so this arm is the JSON route's.
    #[test]
    fn a_settled_join_is_refused_on_a_task_with_a_fixed_input_context() {
        let settled = |kind: TaskKind| {
            let mut t = agent("tip", &["source"]);
            t.task = kind;
            t.join = Join::Settled;
            let json = serde_json::to_string(&plan(vec![agent("source", &[]), t])).unwrap();
            Plan::from_json_str(&json)
                .unwrap()
                .validate()
                .expect_err("the plan validated")
        };
        for (kind, label) in [
            (
                TaskKind::TopK {
                    k: 1,
                    direction: Direction::Higher,
                },
                "top_k",
            ),
            (
                TaskKind::Report {
                    destination: ReportDestination::Slack(SlackDestination {}),
                    template: "t".into(),
                    result: None,
                    severity_field: None,
                },
                "report",
            ),
            (
                TaskKind::Engine {
                    op: EngineOp::Grade,
                    source: None,
                    tiebreak: None,
                },
                "engine_grade",
            ),
        ] {
            assert_eq!(
                settled(kind),
                PlanError::SettledJoinOnFixedContext {
                    task: "tip".to_owned(),
                    kind: label,
                }
            );
        }
    }

    /// A required task joining settled declares that it runs on whatever settled, so the
    /// advisory-gates-required rule does not reach it.
    #[test]
    fn a_required_settled_task_may_join_an_advisory_dependency() {
        let mut tip = agent("report", &["copy"]);
        tip.join = Join::Settled;
        assert!(plan(vec![advisory("copy", &[]), tip]).validate().is_ok());
    }

    #[test]
    fn advisory_work_may_gate_advisory_consumers() {
        let p = plan(vec![
            agent("propose", &[]),
            advisory("copy", &["propose"]),
            advisory("summarize", &["copy"]),
            agent("apply", &["propose"]),
        ]);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn empty_emits_is_omitted_from_the_wire_and_round_trips() {
        let bare = serde_json::to_value(agent("a", &[])).unwrap();
        assert!(bare.get("emits").is_none(), "{bare}");

        let declared = emitting("a", &[], &["score"]);
        let json = serde_json::to_string(&plan(vec![declared])).unwrap();
        let back = Plan::from_json_str(&json).unwrap().validate().unwrap();
        assert_eq!(back.plan().tasks[0].emits, fields(&["score"]));
    }
    /// A plan that arrives as JSON never passes through the starlark front end, so the
    /// structural facts about a mapped node are checked here or nowhere.
    /// A task's files live under `state/files/<name>` and are staged under `inputs/<name>`, so a
    /// name that climbs, roots, or nests a path would put them outside that directory or on top
    /// of another task's. The JSON route is what a plan file or the controller hands the engine,
    /// so the rule holds there as well as at compile.
    #[test]
    fn a_task_name_that_is_not_one_path_component_does_not_validate() {
        let refuse = |name: &str| -> PlanError {
            let json = serde_json::to_string(&plan(vec![agent(name, &[])])).unwrap();
            Plan::from_json_str(&json)
                .unwrap()
                .validate()
                .expect_err(name)
        };
        for name in ["", "  "] {
            assert_eq!(refuse(name), PlanError::TaskName(TaskNameError::Empty));
        }
        for name in [".", ".."] {
            assert_eq!(
                refuse(name),
                PlanError::TaskName(TaskNameError::DotComponent { name: name.into() })
            );
        }
        for (name, separator, suggest) in [
            ("/x", '/', "-x"),
            ("a/b", '/', "a-b"),
            ("../escape", '/', "..-escape"),
            ("a\\b", '\\', "a-b"),
        ] {
            let error = refuse(name);
            assert_eq!(
                error,
                PlanError::TaskName(TaskNameError::Separator {
                    name: name.into(),
                    separator,
                    suggest: suggest.into(),
                })
            );
            assert!(
                error.to_string().contains(&format!("{suggest:?}")),
                "{error}"
            );
        }
        for name in ["review", "review-1.final", "...", ".hidden", "a b"] {
            plan(vec![agent(name, &[])])
                .validate()
                .unwrap_or_else(|error| panic!("{name:?}: {error}"));
        }
    }

    /// A fan-out key is runtime data: a list a producer returned may hold a repo slug, a
    /// relative path, or a dotfile, and each names an instance. Only an empty item and one with
    /// the brackets an instance's name is made of are refused.
    #[test]
    fn an_item_key_is_any_string_but_an_empty_one_or_one_with_a_bracket() {
        for key in [
            "llm-d/llm-d-router",
            "..",
            ".",
            "../../escape",
            "/abs",
            "a\\b",
            "50%",
            "nul\0byte",
            "  ",
        ] {
            assert_eq!(ItemKey::new(key).unwrap().as_str(), key);
        }
        assert_eq!(ItemKey::new(""), Err(ItemKeyError::Empty));
        for key in ["a[b", "a]b", "[x]"] {
            let error = ItemKey::new(key).unwrap_err();
            assert_eq!(error, ItemKeyError::Bracket { key: key.into() });
            assert!(error.to_string().contains(&format!("{key:?}")), "{error}");
        }
    }

    fn instance_dir(key: &str) -> String {
        TaskName::instance(&"audit".into(), &ItemKey::new(key).unwrap())
            .dir_name()
            .into_owned()
    }

    /// The escape table: `%`, `/`, `\`, NUL, and a leading `.` are percent-encoded, nothing else
    /// is, and the instance's name keeps the raw key.
    #[test]
    fn an_instance_directory_escapes_its_key_into_one_path_component() {
        for (key, dir) in [
            ("alpha", "audit[alpha]"),
            ("llm-d/llm-d-router", "audit[llm-d%2Fllm-d-router]"),
            ("..", "audit[%2E.]"),
            (".", "audit[%2E]"),
            ("../../escape", "audit[%2E.%2F..%2Fescape]"),
            (".hidden", "audit[%2Ehidden]"),
            ("a.b", "audit[a.b]"),
            ("/abs", "audit[%2Fabs]"),
            ("a\\b", "audit[a%5Cb]"),
            ("50%", "audit[50%25]"),
            ("a%2Fb", "audit[a%252Fb]"),
            ("nul\0byte", "audit[nul%00byte]"),
            ("é/ü", "audit[é%2Fü]"),
        ] {
            assert_eq!(instance_dir(key), dir, "{key:?}");
            let name = TaskName::instance(&"audit".into(), &ItemKey::new(key).unwrap());
            assert_eq!(name.as_str(), format!("audit[{key}]"), "the name stays raw");
            assert_eq!(name.instance_of(), Some(("audit", key)));
        }
        for declared in ["audit", "review-1.final", "history"] {
            assert_eq!(TaskName::from(declared).dir_name(), declared);
        }
        assert_eq!(TaskName::round(&"fix".into(), 2).dir_name(), "fix[round-2]");
    }

    /// Decoding the escape recovers every key, so no two keys share a directory and none climbs
    /// out of the one it is joined onto.
    #[test]
    fn distinct_keys_escape_to_distinct_directories_and_back() {
        let keys = [
            "a/b", "a%2Fb", "a%252Fb", "%2Fa", "/a", ".a", "%2Ea", "a\\b", "a%5Cb", "a\0", "a%00",
            "..", "%2E.", ".", "%", "%%", "%zz", "plain",
        ];
        let mut dirs = std::collections::BTreeSet::new();
        for key in keys {
            let dir = instance_dir(key);
            let escaped = dir
                .strip_prefix("audit[")
                .and_then(|d| d.strip_suffix(']'))
                .unwrap();
            assert_eq!(
                TaskName::from_dir_name(&dir),
                TaskName::instance(&"audit".into(), &ItemKey::new(key).unwrap()),
                "{dir}"
            );
            assert!(!escaped.contains(['/', '\\', '\0']), "{dir}");
            assert!(!escaped.starts_with('.'), "{dir}");
            assert!(dirs.insert(dir.clone()), "{key:?} shares {dir}");
            let root = std::path::Path::new("files");
            assert_eq!(
                root.join(&dir).parent(),
                Some(root),
                "{dir} is one component"
            );
        }
        for name in ["audit", "fix[round-2]", "audit[plain]"] {
            assert_eq!(TaskName::from_dir_name(name), TaskName::from(name));
        }
        assert_eq!(
            TaskName::from_dir_name("audit[50%zz]"),
            TaskName::from("audit[50%zz]"),
            "a % that starts no escape is kept as written"
        );
    }

    #[test]
    fn a_path_directory_is_one_component_and_reads_back() {
        for (name, dir) in [
            ("search/a", "search%2Fa"),
            ("search[round-2]/decide", "search[round-2]%2Fdecide"),
            (
                "outer/inner[round-3]/x[a/b]",
                "outer%2Finner[round-3]%2Fx[a%2Fb]",
            ),
            ("search/fix[round-2]", "search%2Ffix[round-2]"),
        ] {
            let name = TaskName::from(name);
            assert_eq!(name.dir_name(), dir);
            assert_eq!(TaskName::from_dir_name(dir), name);
            let root = std::path::Path::new("files");
            assert_eq!(root.join(dir).parent(), Some(root), "{dir}");
        }
    }

    #[test]
    fn validate_checks_a_mapped_node_on_the_json_route() {
        let mapped = |over: Option<OutputRef>, max_fanout: Option<u32>, deps: &[&str]| {
            let mut t = agent("audit", deps);
            t.over = over.map(Over::Ref);
            t.max_fanout = max_fanout;
            t
        };
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let refuse = |tasks: Vec<Task>| -> PlanError {
            let json = serde_json::to_string(&plan(tasks)).unwrap();
            Plan::from_json_str(&json)
                .unwrap()
                .validate()
                .expect_err("the plan validated")
        };

        assert_eq!(
            refuse(vec![agent("audit[x]", &[])]),
            PlanError::TaskName(TaskNameError::Bracket {
                name: "audit[x]".into()
            })
        );
        assert_eq!(
            refuse(vec![
                emitting("discover", &[], &["targets"]),
                mapped(Some(targets.clone()), Some(4), &[]),
            ]),
            PlanError::OverNotADependency {
                task: "audit".into(),
                reference: "discover.targets".into(),
                producer: "discover".into(),
            }
        );
        let unbounded = serde_json::to_string(&plan(vec![
            emitting("discover", &[], &["targets"]),
            mapped(Some(targets.clone()), None, &["discover"]),
        ]))
        .unwrap();
        Plan::from_json_str(&unbounded)
            .unwrap()
            .validate()
            .expect("a fan-out over a producer may omit max_fanout");
        assert_eq!(
            refuse(vec![agent("a", &[]), mapped(None, Some(4), &["a"])]),
            PlanError::FanoutWithoutOver {
                task: "audit".into()
            }
        );
        for got in [0, MAX_FANOUT_CEILING + 1] {
            assert_eq!(
                refuse(vec![
                    emitting("discover", &[], &["targets"]),
                    mapped(Some(targets.clone()), Some(got), &["discover"]),
                ]),
                PlanError::FanoutOutOfRange {
                    task: "audit".into(),
                    got
                }
            );
        }
        let mut with_session = mapped(Some(targets.clone()), Some(4), &["discover"]);
        with_session.session = Some("scribe".into());
        assert_eq!(
            refuse(vec![emitting("discover", &[], &["targets"]), with_session]),
            PlanError::OverWithSession {
                task: "audit".into(),
                reference: "discover.targets".into(),
                session: "scribe".into(),
            }
        );

        let json = serde_json::to_string(&plan(vec![
            emitting("discover", &[], &["targets"]),
            mapped(Some(targets), Some(MAX_FANOUT_CEILING), &["discover"]),
        ]))
        .unwrap();
        let ok = Plan::from_json_str(&json).unwrap().validate().unwrap();
        assert_eq!(ok.plan().tasks.len(), 2);
    }

    /// The engine writes its own keys into a task's inputs after the dependency envelope is
    /// built, so a dependency named after one of them loses the entry the plan promised it.
    #[test]
    fn a_dependency_named_after_a_reserved_input_is_refused() {
        for reserved in crate::plan::ir::RESERVED_INPUTS {
            assert_eq!(
                plan(vec![agent(reserved, &[]), agent("consumer", &[reserved])])
                    .validate()
                    .unwrap_err(),
                PlanError::ReservedDependencyName {
                    task: "consumer".to_owned(),
                    dependency: reserved.to_owned(),
                }
            );
        }
        let ok = plan(vec![agent("items", &[]), agent("consumer", &["items"])])
            .validate()
            .expect("a name that only looks like a reserved one");
        assert_eq!(ok.plan().tasks.len(), 2);
    }

    /// The two stages are scheduled against each other: an epilogue task waits for every
    /// main-graph task to settle, and a main-graph task waits for its dependencies. An edge
    /// either way is a deadlock the executor cannot see, so it dispatches nothing and reports a
    /// completed run with no rows at all.
    #[test]
    fn a_dependency_that_crosses_a_stage_is_refused() {
        let mut wrap = agent("wrap", &[]);
        wrap.stage = Stage::Epilogue;
        assert_eq!(
            plan(vec![wrap.clone(), agent("build", &["wrap"])])
                .validate()
                .unwrap_err(),
            PlanError::CrossStageDependency {
                task: "build".to_owned(),
                stage: Stage::Iteration,
                dependency: "wrap".to_owned(),
                dependency_stage: Stage::Epilogue,
            }
        );

        let mut wrap_on_build = agent("wrap", &["build"]);
        wrap_on_build.stage = Stage::Epilogue;
        assert_eq!(
            plan(vec![agent("build", &[]), wrap_on_build])
                .validate()
                .unwrap_err(),
            PlanError::CrossStageDependency {
                task: "wrap".to_owned(),
                stage: Stage::Epilogue,
                dependency: "build".to_owned(),
                dependency_stage: Stage::Iteration,
            }
        );

        let mut publish = agent("publish", &["wrap"]);
        publish.stage = Stage::Epilogue;
        let ok = plan(vec![wrap, publish])
            .validate()
            .expect("one stage, one graph");
        assert_eq!(ok.plan().tasks.len(), 2);
    }

    fn reviewer(name: &str, deps: &[&str], target: &str, max_rounds: u32) -> Task {
        chain_reviewer(name, deps, &[target], max_rounds)
    }

    fn chain_reviewer(name: &str, deps: &[&str], targets: &[&str], max_rounds: u32) -> Task {
        let mut t = agent(name, deps);
        t.revise = Some(Revise {
            tasks: targets.iter().map(|target| (*target).into()).collect(),
            max_rounds,
        });
        t
    }

    fn refused(tasks: Vec<Task>) -> PlanError {
        plan(tasks).validate().unwrap_err()
    }

    /// A plan that arrives as JSON never passes through the starlark front end, so every
    /// structural fact about a revise loop is checked here or nowhere.
    #[test]
    fn a_revise_loop_round_trips_and_validates_on_the_json_route() {
        let p = plan(vec![
            agent("author", &[]),
            reviewer("repro", &["author"], "author", 3),
        ]);
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json["task"][1]["revise"],
            serde_json::json!({"task": "author", "max_rounds": 3})
        );
        assert!(json["task"][0].get("revise").is_none(), "{json}");
        let back = Plan::from_json_str(&json.to_string())
            .unwrap()
            .validate()
            .unwrap();
        assert_eq!(
            back.get(&"repro".into()).and_then(|t| t.revise.clone()),
            Some(Revise {
                tasks: vec!["author".into()],
                max_rounds: 3
            })
        );
    }

    #[test]
    fn a_chain_revise_serializes_as_tasks_and_one_target_as_task() {
        let p = plan(vec![
            agent("author", &[]),
            agent("build", &["author"]),
            chain_reviewer("confirm", &["build"], &["author", "build"], 2),
        ]);
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json["task"][2]["revise"],
            serde_json::json!({"tasks": ["author", "build"], "max_rounds": 2})
        );
        let toml = toml::to_string(&p).unwrap();
        let back = Plan::from_toml_str(&toml).unwrap().validate().unwrap();
        assert_eq!(
            back.get(&"confirm".into()).and_then(|t| t.revise.clone()),
            Some(Revise {
                tasks: vec!["author".into(), "build".into()],
                max_rounds: 2
            })
        );
        for (body, why) in [
            (
                r#"{"task": "a", "tasks": ["b"], "max_rounds": 2}"#,
                "both `task` and `tasks`",
            ),
            (r#"{"max_rounds": 2}"#, "names no task"),
            (r#"{"tasks": [], "max_rounds": 2}"#, "names no task"),
        ] {
            let err = serde_json::from_str::<Revise>(body).unwrap_err();
            assert!(err.to_string().contains(why), "{body}: {err}");
        }
    }

    #[test]
    fn a_reviewer_cannot_be_conditional_and_what_it_revises_can() {
        let gate = output_route("gate", "classify", &["frontend", "uncertain"]);
        let base = || vec![agent("classify", &[]), gate.clone()];
        let mut tasks = base();
        tasks.push(on(
            agent("author", &["gate"]),
            "gate",
            "area",
            &["scheduler"],
        ));
        tasks.push(reviewer("repro", &["author"], "author", 3));
        plan(tasks).validate().unwrap();

        let mut tasks = base();
        tasks.push(agent("author", &[]));
        tasks.push(on(
            reviewer("repro", &["author", "gate"], "author", 3),
            "gate",
            "area",
            &["scheduler"],
        ));
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenOnReviewer {
                task: "repro".into(),
            }
        );
    }

    #[test]
    fn a_reviewer_must_reach_what_it_revises() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                reviewer("repro", &[], "author", 3)
            ]),
            PlanError::ReviseTargetUnreachable {
                task: "repro".into(),
                target: "author".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                agent("side", &[]),
                chain_reviewer("repro", &["author"], &["author", "side"], 3)
            ]),
            PlanError::ReviseTargetUnreachable {
                task: "repro".into(),
                target: "side".into()
            }
        );
        assert_eq!(
            refused(vec![chain_reviewer("repro", &[], &["repro"], 3)]),
            PlanError::ReviseTargetUnreachable {
                task: "repro".into(),
                target: "repro".into()
            }
        );
    }

    #[test]
    fn a_revise_built_in_code_still_names_a_task() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                chain_reviewer("repro", &["author"], &[], 3)
            ]),
            PlanError::ReviseNamesNoTask {
                task: "repro".into()
            }
        );
    }

    #[test]
    fn a_revise_names_known_tasks_once() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                chain_reviewer("repro", &["author"], &["author", "ghost"], 3)
            ]),
            PlanError::ReviseUnknownTarget {
                task: "repro".into(),
                target: "ghost".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                chain_reviewer("repro", &["author"], &["author", "author"], 3)
            ]),
            PlanError::ReviseTargetRepeated {
                task: "repro".into(),
                target: "author".into()
            }
        );
    }

    #[test]
    fn max_rounds_is_bounded_on_both_sides() {
        for got in [0, 1, MAX_ROUNDS_CEILING + 1] {
            assert_eq!(
                refused(vec![
                    agent("author", &[]),
                    reviewer("repro", &["author"], "author", got)
                ]),
                PlanError::RoundsOutOfRange {
                    task: "repro".into(),
                    got
                }
            );
        }
        for ok in [2, MAX_ROUNDS_CEILING] {
            assert!(
                plan(vec![
                    agent("author", &[]),
                    reviewer("repro", &["author"], "author", ok)
                ])
                .validate()
                .is_ok()
            );
        }
    }

    #[test]
    fn only_agent_command_and_evaluate_tasks_take_part_in_a_revise_loop() {
        let mut reducer = top_k("pick", &["author"]);
        reducer.revise = Some(Revise {
            tasks: vec!["author".into()],
            max_rounds: 2,
        });
        assert_eq!(
            refused(vec![emitting("author", &[], &["score"]), reducer]),
            PlanError::ReviseOnUnsupportedTask {
                task: "pick".into(),
                member: "pick".into(),
                kind: "top_k"
            }
        );
        assert_eq!(
            refused(vec![
                emitting("author", &[], &["score"]),
                top_k("fold", &["author"]),
                chain_reviewer("repro", &["fold"], &["author", "fold"], 2),
            ]),
            PlanError::ReviseOnUnsupportedTask {
                task: "repro".into(),
                member: "fold".into(),
                kind: "top_k"
            }
        );
    }

    #[test]
    fn repair_is_bounded_and_belongs_to_agent_tasks() {
        for ok in [0, 1, MAX_REPAIR_CEILING] {
            let mut t = agent("plan", &[]);
            t.repair = ok;
            plan(vec![t]).validate().unwrap();
        }
        let mut t = agent("plan", &[]);
        t.repair = MAX_REPAIR_CEILING + 1;
        assert_eq!(
            refused(vec![t]),
            PlanError::RepairOutOfRange {
                task: "plan".into(),
                got: MAX_REPAIR_CEILING + 1,
            }
        );
        let mut t = agent("probe", &[]);
        t.task = TaskKind::Command {
            command: "./probe.sh".into(),
        };
        t.repair = 1;
        assert_eq!(
            refused(vec![t]),
            PlanError::RepairOnUnsupportedTask {
                task: "probe".into(),
                kind: "command",
            }
        );
        let mut t = agent("plan", &[]);
        t.repair = 2;
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains(r#""repair":2"#), "{json}");
        assert!(
            !serde_json::to_string(&agent("plain", &[]))
                .unwrap()
                .contains("repair")
        );
    }

    #[test]
    fn a_revise_loop_does_not_run_over_a_fanout() {
        let targets = OutputRef {
            task: "discover".into(),
            field: OutputField("targets".into()),
        };
        let mut mapped = agent("audit", &["discover"]);
        mapped.over = Some(Over::Ref(targets));
        mapped.max_fanout = Some(4);
        assert_eq!(
            refused(vec![
                emitting("discover", &[], &["targets"]),
                mapped,
                reviewer("repro", &["audit"], "audit", 2),
            ]),
            PlanError::ReviseWithFanout {
                task: "repro".into(),
                member: "audit".into()
            }
        );
    }

    #[test]
    fn a_task_is_in_one_loop_and_loops_do_not_chain() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                reviewer("left", &["author"], "author", 2),
                reviewer("right", &["author"], "author", 2),
            ]),
            PlanError::ReviseBodiesOverlap {
                left: "left".into(),
                right: "right".into(),
                member: "author".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                reviewer("repro", &["author"], "author", 2),
                reviewer("confirm", &["repro"], "repro", 2),
            ]),
            PlanError::NestedRevise {
                task: "confirm".into(),
                target: "repro".into()
            }
        );
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                agent("build", &["author"]),
                chain_reviewer("check", &["build"], &["author", "build"], 2),
                reviewer("lint", &["build"], "build", 2),
            ]),
            PlanError::ReviseBodiesOverlap {
                left: "check".into(),
                right: "lint".into(),
                member: "build".into()
            }
        );
    }

    #[test]
    fn a_revise_loop_lists_every_task_between_its_members() {
        assert_eq!(
            refused(vec![
                agent("author", &[]),
                agent("build", &["author"]),
                reviewer("repro", &["author", "build"], "author", 2),
            ]),
            PlanError::ReviseSkipsATask {
                task: "repro".into(),
                skipped: "build".into(),
                body: vec!["author".into(), "repro".into()]
            }
        );
        assert_eq!(
            refused(vec![
                agent("pick", &[]),
                agent("build", &["pick"]),
                agent("rig", &["build"]),
                chain_reviewer("confirm", &["rig"], &["pick", "rig"], 3),
            ]),
            PlanError::ReviseSkipsATask {
                task: "confirm".into(),
                skipped: "build".into(),
                body: vec!["pick".into(), "rig".into(), "confirm".into()]
            }
        );
        let ok = plan(vec![
            agent("resolve", &[]),
            agent("pick", &["resolve"]),
            agent("build", &["pick"]),
            agent("rig", &["build", "resolve"]),
            chain_reviewer("confirm", &["rig", "resolve"], &["pick", "build", "rig"], 3),
            agent("deliver", &["confirm", "build"]),
        ])
        .validate()
        .expect("a chain with inputs and dependents outside it");
        let loops = ok.revise_loops();
        assert_eq!(loops.len(), 1);
        let names: Vec<&str> = loops[0].body.iter().map(|t| t.name.0.as_str()).collect();
        assert_eq!(names, ["pick", "build", "rig", "confirm"]);
        assert_eq!(loops[0].reviewer.name.0, "confirm");
        assert_eq!(loops[0].max_rounds, 3);
    }

    #[test]
    fn a_timeout_round_trips_and_is_refused_where_nothing_would_enforce_it() {
        let parsed = Plan::from_toml_str(
            r#"
            version = 1
            [budget]
            usd = 1.0
            [[task]]
            name = "build"
            kind = "command"
            command = "make"
            timeout = "90m"
            "#,
        )
        .unwrap();
        assert_eq!(
            parsed.tasks[0].timeout.map(|t| t.get()),
            Some(std::time::Duration::from_secs(5400))
        );
        let json = serde_json::to_string(&parsed).unwrap();
        assert!(json.contains("\"timeout\":\"90m\""), "{json}");
        let back = Plan::from_json_str(&json).unwrap();
        assert_eq!(back.tasks[0].timeout, parsed.tasks[0].timeout);
        back.validate().unwrap();

        let zero = Plan::from_toml_str(
            "version = 1\n[budget]\nusd = 1.0\n[[task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"true\"\ntimeout = \"0s\"\n",
        )
        .unwrap_err();
        assert!(format!("{zero:#}").contains("positive"), "{zero:#}");

        let mut fold = top_k("fold", &["a"]);
        fold.timeout = Some("1m".parse().unwrap());
        assert_eq!(
            refused(vec![agent("a", &[]), fold]),
            PlanError::TimeoutOnUntimedTask {
                task: "fold".into(),
                kind: "top_k",
            }
        );
    }

    #[test]
    fn a_timeout_past_the_wall_clock_ceiling_is_refused_naming_the_task() {
        let timed = |name: &str, deps: &[&str], timeout: &str| {
            let mut t = agent(name, deps);
            t.timeout = Some(timeout.parse().unwrap());
            t
        };
        let graph = plan(vec![
            agent("scan", &[]),
            timed("prepare", &["scan"], "110m"),
            timed("report", &["prepare"], "3h"),
        ])
        .validate()
        .unwrap();
        let hour = std::time::Duration::from_secs(3600);

        let refused = graph.check_timeouts(hour).unwrap_err();
        assert_eq!(
            refused,
            TimeoutPastCeiling {
                task: "prepare".into(),
                timeout: "110m".parse().unwrap(),
                ceiling: hour,
            },
            "the first task in dependency order past the ceiling is the one named"
        );
        assert_eq!(
            refused.to_string(),
            "task \"prepare\" declares timeout 110m, longer than this run's --max-time 1h. The \
             run's ceiling is the longest any task may declare; shorten the timeout or raise \
             --max-time"
        );
        assert_eq!(
            graph.check_timeouts(2 * hour).unwrap_err().task,
            TaskName::from("report")
        );
        assert_eq!(
            graph.check_timeouts(3 * hour),
            Ok(()),
            "a timeout equal to the ceiling fits"
        );
        assert_eq!(
            plan(vec![agent("a", &[])])
                .validate()
                .unwrap()
                .check_timeouts(std::time::Duration::from_secs(1)),
            Ok(()),
            "a task without a timeout is bounded by the ceiling alone"
        );
    }

    #[test]
    fn revision_is_a_reserved_input_name() {
        assert_eq!(
            refused(vec![agent("revision", &[]), agent("author", &["revision"])]),
            PlanError::ReservedDependencyName {
                task: "author".into(),
                dependency: "revision".into()
            }
        );
    }

    #[test]
    fn early_completion_fields_cannot_be_promised_in_emits() {
        for field in RESERVED_OUTPUTS {
            assert_eq!(
                plan(vec![emitting("done", &[], &["verdict", field])])
                    .validate()
                    .unwrap_err(),
                PlanError::ReservedOutputField {
                    task: "done".into(),
                    field: field.into()
                }
            );
        }
    }

    fn mapped(mut task: Task, producer: &str, field: &str) -> Task {
        task.over = Some(Over::Ref(OutputRef {
            task: producer.into(),
            field: OutputField(field.into()),
        }));
        task.max_fanout = Some(8);
        task
    }

    fn keyed(mut task: Task, refs: &[(&str, &str)]) -> Task {
        task.keyed = refs
            .iter()
            .map(|(task, field)| OutputRef {
                task: (*task).into(),
                field: OutputField((*field).into()),
            })
            .collect();
        task
    }

    fn producer() -> Task {
        Task {
            emits: fields(&["members", "others", "facts"]),
            ..agent("prepare", &[])
        }
    }

    /// prepare -> gate[k] -> fix[k] (scheduler) | punt[k] (frontend, uncertain)
    fn mapped_routing() -> Vec<Task> {
        vec![
            producer(),
            mapped(model_route("gate", &["prepare"], &[]), "prepare", "members"),
            on(
                mapped(agent("fix", &["prepare", "gate"]), "prepare", "members"),
                "gate",
                "area",
                &["scheduler"],
            ),
            on(
                mapped(agent("punt", &["prepare", "gate"]), "prepare", "members"),
                "gate",
                "area",
                &["frontend", "uncertain"],
            ),
        ]
    }

    #[test]
    fn a_task_mapped_over_the_same_list_may_gate_on_a_mapped_route() {
        plan(mapped_routing()).validate().unwrap();
    }

    #[test]
    fn a_when_on_a_mapped_route_needs_a_task_mapped_over_the_same_list() {
        let mut tasks = mapped_routing();
        tasks[2] = on(
            agent("fix", &["prepare", "gate"]),
            "gate",
            "area",
            &["scheduler"],
        );
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenOnUnalignedRoute {
                task: "fix".into(),
                route: "gate".into(),
                route_over: "prepare.members".into(),
                task_over: "is not mapped".into(),
            }
        );
        let mut tasks = mapped_routing();
        tasks[2] = on(
            mapped(agent("fix", &["prepare", "gate"]), "prepare", "others"),
            "gate",
            "area",
            &["scheduler"],
        );
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenOnUnalignedRoute {
                task: "fix".into(),
                route: "gate".into(),
                route_over: "prepare.members".into(),
                task_over: "maps over prepare.others".into(),
            }
        );
    }

    #[test]
    fn a_mapped_route_still_has_to_route_every_label() {
        let mut tasks = mapped_routing();
        tasks.pop();
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::UnroutedLabels {
                route: "gate".into(),
                question: "area".into(),
                labels: vec!["frontend".into(), "uncertain".into()],
            }
        );
    }

    #[test]
    fn keyed_narrows_an_object_field_of_an_unmapped_dependency() {
        let tasks = vec![
            producer(),
            keyed(
                mapped(agent("analyze", &["prepare"]), "prepare", "members"),
                &[("prepare", "facts")],
            ),
        ];
        plan(tasks).validate().unwrap();
        let tasks = vec![
            Task {
                emits: typed(&[("members", FieldType::List), ("facts", FieldType::Object)]),
                ..agent("prepare", &[])
            },
            keyed(
                mapped(
                    model_route(
                        "gate",
                        &["prepare"],
                        &["scheduler", "frontend", "uncertain"],
                    ),
                    "prepare",
                    "members",
                ),
                &[("prepare", "facts")],
            ),
        ];
        plan(tasks).validate().unwrap();
    }

    #[test]
    fn keyed_is_refused_where_it_cannot_narrow() {
        let analyze = || mapped(agent("analyze", &["prepare"]), "prepare", "members");
        let cases: Vec<(Vec<Task>, PlanError)> = vec![
            (
                vec![
                    producer(),
                    keyed(agent("analyze", &["prepare"]), &[("prepare", "facts")]),
                ],
                PlanError::KeyedWithoutOver {
                    task: "analyze".into(),
                },
            ),
            (
                vec![
                    producer(),
                    agent("other", &[]),
                    keyed(analyze(), &[("other", "facts")]),
                ],
                PlanError::KeyedNotADependency {
                    task: "analyze".into(),
                    reference: "other.facts".into(),
                },
            ),
            (
                vec![
                    producer(),
                    Task {
                        emits: fields(&["facts"]),
                        ..mapped(agent("probe", &["prepare"]), "prepare", "members")
                    },
                    keyed(
                        mapped(
                            agent("analyze", &["prepare", "probe"]),
                            "prepare",
                            "members",
                        ),
                        &[("probe", "facts")],
                    ),
                ],
                PlanError::KeyedFromMapped {
                    task: "analyze".into(),
                    reference: "probe.facts".into(),
                },
            ),
            (
                vec![producer(), keyed(analyze(), &[("prepare", "nope")])],
                PlanError::KeyedUndeclared {
                    task: "analyze".into(),
                    reference: "prepare.nope".into(),
                    producer: "prepare".into(),
                    field: "nope".into(),
                },
            ),
            (
                vec![
                    agent("prepare", &[]),
                    keyed(analyze(), &[("prepare", "facts")]),
                ],
                PlanError::KeyedUndeclared {
                    task: "analyze".into(),
                    reference: "prepare.facts".into(),
                    producer: "prepare".into(),
                    field: "facts".into(),
                },
            ),
            (
                vec![
                    Task {
                        emits: typed(&[("members", FieldType::List), ("facts", FieldType::List)]),
                        ..agent("prepare", &[])
                    },
                    keyed(analyze(), &[("prepare", "facts")]),
                ],
                PlanError::KeyedNotObject {
                    task: "analyze".into(),
                    reference: "prepare.facts".into(),
                    declared: Box::new(FieldType::List),
                },
            ),
        ];
        for (tasks, expected) in cases {
            assert_eq!(plan(tasks).validate().unwrap_err(), expected);
        }
    }

    #[test]
    fn a_route_may_not_depend_on_a_task_named_files() {
        let tasks = vec![
            agent("files", &[]),
            model_route("gate", &["files"], &["scheduler", "frontend", "uncertain"]),
        ];
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::RouteDependsOnFiles {
                task: "gate".into()
            }
        );
    }

    fn reading(mut route: Task, files: &[&str]) -> Task {
        if let TaskKind::Route { decider, .. } = &mut route.task {
            *decider = Decider::Model {
                min_confidence: 0.8,
                files: files.iter().map(|f| (*f).to_string()).collect(),
            };
        }
        route
    }

    fn with_file(mut task: Task, path: &str, schema: bool) -> Task {
        task.emits_files.push(DeclaredFile {
            path: path.into(),
            schema: schema.then(|| {
                crucible_contract::emits::JsonSchema::parse(r#"{"type": "object"}"#).unwrap()
            }),
        });
        task
    }

    #[test]
    fn a_route_reads_only_files_its_dependencies_declare_with_a_schema() {
        let all = &["scheduler", "frontend", "uncertain"];
        plan(vec![
            with_file(agent("analyze", &[]), "RESULT.json", true),
            reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
        ])
        .validate()
        .unwrap();
        assert_eq!(
            plan(vec![
                agent("analyze", &[]),
                reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteFileUndeclared {
                task: "judge".into(),
                path: "RESULT.json".into(),
            }
        );
        assert_eq!(
            plan(vec![
                with_file(agent("analyze", &[]), "RESULT.json", false),
                reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteFileWithoutSchema {
                task: "judge".into(),
                path: "RESULT.json".into(),
            }
        );
    }

    #[test]
    fn a_route_reads_a_mapped_dependencys_file_only_when_aligned_with_it() {
        let all = &["scheduler", "frontend", "uncertain"];
        let analyze = || {
            with_file(
                mapped(agent("analyze", &["prepare"]), "prepare", "members"),
                "RESULT.json",
                true,
            )
        };
        plan(vec![
            producer(),
            analyze(),
            reading(
                mapped(
                    model_route("judge", &["prepare", "analyze"], all),
                    "prepare",
                    "members",
                ),
                &["RESULT.json"],
            ),
        ])
        .validate()
        .unwrap();
        assert_eq!(
            plan(vec![
                producer(),
                analyze(),
                reading(model_route("judge", &["analyze"], all), &["RESULT.json"]),
            ])
            .validate()
            .unwrap_err(),
            PlanError::RouteFileFromUnaligned {
                task: "judge".into(),
                path: "RESULT.json".into(),
            }
        );
    }

    #[test]
    fn a_mapped_output_route_reads_an_unaligned_source_as_objects_keyed_by_element() {
        let gate = || {
            let mut gate = mapped(output_route("gate", "facts", &[]), "prepare", "members");
            gate.depends_on.push("prepare".into());
            gate
        };
        let routed = |source: Task| {
            vec![
                producer(),
                source,
                gate(),
                on(
                    mapped(agent("act", &["prepare", "gate"]), "prepare", "members"),
                    "gate",
                    "area",
                    &["scheduler", "frontend", "uncertain"],
                ),
            ]
        };
        plan(routed(Task {
            emits: typed(&[("area", FieldType::Object)]),
            ..agent("facts", &[])
        }))
        .validate()
        .unwrap();
        assert_eq!(
            plan(routed(Task {
                emits: typed(&[("area", one_of(&["scheduler", "frontend"]))]),
                ..agent("facts", &[])
            }))
            .validate()
            .unwrap_err(),
            PlanError::RouteSourceNotKeyed {
                task: "gate".into(),
                route_over: "prepare.members".into(),
                source_task: "facts".into(),
                question: "area".into(),
                declared: Box::new(one_of(&["scheduler", "frontend"])),
            }
        );
    }

    fn score_route(levels: &[&str]) -> Task {
        use crucible_contract::decision::ChoiceOption;
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(
                    qid("risk"),
                    Question {
                        instructions: "How risky?".into(),
                        kind: QuestionKind::Score {
                            levels: levels
                                .iter()
                                .map(|l| ChoiceOption {
                                    label: Label::new(*l).unwrap(),
                                    description: None,
                                })
                                .collect(),
                        },
                        drop: Vec::new(),
                    }
                    .into(),
                )]),
                decider: Decider::Output {
                    task: "classify".into(),
                },
            },
            ..agent("gate", &["classify"])
        }
    }

    #[test]
    fn an_output_score_is_answerable_only_by_level_labels() {
        let check = |levels: &[&str], ty: FieldType| {
            let mut classify = agent("classify", &[]);
            classify.emits = typed(&[("risk", ty)]);
            plan(vec![classify, score_route(levels)]).validate()
        };
        for ok in [
            one_of(&["low", "high"]),
            one_of(&["high", "uncertain"]),
            schema(serde_json::json!({"enum": ["low", "medium"]})),
        ] {
            check(&["low", "medium", "high"], ok).unwrap();
        }
        for (levels, bad) in [
            (&["low", "high"][..], FieldType::Boolean),
            (&["no", "yes"][..], FieldType::Boolean),
            (
                &["no", "yes"][..],
                schema(serde_json::json!({"type": "boolean"})),
            ),
            (
                &["no", "yes"][..],
                schema(serde_json::json!({"enum": ["no", true]})),
            ),
            (&["low", "high"][..], FieldType::String),
            (&["low", "high"][..], one_of(&["low", "extreme"])),
        ] {
            let expected = format!("labels from {}|uncertain", levels.join("|"));
            assert_eq!(
                check(levels, bad.clone()).unwrap_err(),
                PlanError::RouteSourceUnanswerable {
                    task: "gate".into(),
                    source_task: "classify".into(),
                    question: "risk".into(),
                    declared: Box::new(bad),
                    expected,
                }
            );
        }
    }

    #[test]
    fn a_mapped_output_route_refuses_a_source_mapped_over_another_list() {
        let mut gate = mapped(
            output_route("gate", "facts", &["scheduler", "frontend", "uncertain"]),
            "prepare",
            "members",
        );
        gate.depends_on.push("prepare".into());
        let facts = Task {
            emits: typed(&[("area", FieldType::Object)]),
            ..mapped(agent("facts", &["prepare"]), "prepare", "others")
        };
        assert_eq!(
            plan(vec![producer(), facts, gate]).validate().unwrap_err(),
            PlanError::RouteSourceMappedUnaligned {
                task: "gate".into(),
                source_task: "facts".into(),
            }
        );
    }

    fn package_question(field: &str, drop: &[&str]) -> CompiledQuestion {
        use crucible_contract::decision::{DynamicChoice, OptionSource};
        CompiledQuestion::Dynamic(DynamicChoice {
            instructions: "Which shipped package does the flaw affect?".into(),
            options_from: OptionSource {
                task: "prepare".into(),
                field: field.into(),
            },
            drop: drop.iter().map(|l| label(l)).collect(),
        })
    }

    fn dynamic_route(question: CompiledQuestion) -> Task {
        Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("package"), question)]),
                decider: Decider::Model {
                    min_confidence: 0.8,
                    files: Vec::new(),
                },
            },
            needs: NEEDS_DECISION.into(),
            ..agent("match", &["prepare"])
        }
    }

    fn any_option(mut task: Task, is: &[&str]) -> Task {
        task = on(task, "match", "package", is);
        if let Some(when) = task.when.as_mut().and_then(Predicate::route_mut) {
            when.any_option = true;
        }
        task
    }

    /// prepare -> match[k] -> analyze[k] (any option) | review[k] (uncertain)
    fn dynamic_routing(prepare: Task) -> Vec<Task> {
        vec![
            prepare,
            mapped(
                dynamic_route(package_question("packages", &[])),
                "prepare",
                "members",
            ),
            any_option(
                mapped(
                    agent("analyze", &["prepare", "match"]),
                    "prepare",
                    "members",
                ),
                &[],
            ),
            on(
                mapped(agent("review", &["prepare", "match"]), "prepare", "members"),
                "match",
                "package",
                &["uncertain"],
            ),
        ]
    }

    fn packages_producer(packages: FieldType) -> Task {
        Task {
            emits: typed(&[("members", FieldType::List), ("packages", packages)]),
            ..agent("prepare", &[])
        }
    }

    #[test]
    fn a_dynamic_choice_routed_by_any_option_and_uncertain_validates_and_round_trips() {
        let original = plan(dynamic_routing(packages_producer(FieldType::Object)));
        original.clone().validate().unwrap();
        let text = toml::to_string(&original).unwrap();
        assert!(text.contains("type = \"dynamic_choice\""), "{text}");
        assert!(text.contains("any_option = true"), "{text}");
        let back = Plan::from_toml_str(&text).unwrap();
        assert_eq!(back.tasks[2].when, original.tasks[2].when);
        assert_eq!(back.tasks[3].when, original.tasks[3].when);
        let TaskKind::Route { questions, .. } = &back.tasks[1].task else {
            panic!("match is not a route");
        };
        assert_eq!(
            questions[&qid("package")],
            package_question("packages", &[])
        );
        back.validate().unwrap();
        let unchanged = toml::to_string(&plan(routed())).unwrap();
        assert!(!unchanged.contains("any_option"), "{unchanged}");
    }

    #[test]
    fn an_unmapped_dynamic_choice_reads_a_list_and_a_mapped_one_an_object() {
        let unmapped = |packages: FieldType| {
            plan(vec![
                packages_producer(packages),
                dynamic_route(package_question("packages", &[])),
            ])
            .validate()
        };
        unmapped(FieldType::List).unwrap();
        assert_eq!(
            unmapped(FieldType::Object).unwrap_err(),
            PlanError::DynamicOptionsWrongType {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
                declared: Box::new(FieldType::Object),
                expected: "an unmapped route reads its options from a list",
            }
        );
        assert_eq!(
            plan(dynamic_routing(packages_producer(FieldType::List)))
                .validate()
                .unwrap_err(),
            PlanError::DynamicOptionsWrongType {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
                declared: Box::new(FieldType::List),
                expected: "a mapped route reads each element's options from an object keyed by \
                           element",
            }
        );
        let untyped = Task {
            emits: Emits::default(),
            ..agent("prepare", &[])
        };
        plan(dynamic_routing(untyped)).validate().unwrap();
    }

    #[test]
    fn a_dynamic_choice_reference_is_checked_the_way_keyed_is() {
        let reject = |tasks: Vec<Task>| plan(tasks).validate().unwrap_err();
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing[1] = mapped(
            dynamic_route(package_question("nope", &[])),
            "prepare",
            "members",
        );
        assert_eq!(
            reject(routing),
            PlanError::DynamicOptionsUndeclared {
                task: "match".into(),
                question: "package".into(),
                producer: "prepare".into(),
                field: "nope".into(),
            }
        );

        assert_eq!(
            reject(vec![
                packages_producer(FieldType::List),
                agent("other", &[]),
                Task {
                    depends_on: vec!["other".into()],
                    ..dynamic_route(package_question("packages", &[]))
                },
            ]),
            PlanError::DynamicOptionsNotADependency {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
            }
        );

        let mapped_prepare = Task {
            depends_on: vec!["seed".into()],
            ..mapped(packages_producer(FieldType::Object), "seed", "members")
        };
        assert_eq!(
            reject(vec![
                emitting("seed", &[], &["members"]),
                mapped_prepare,
                dynamic_route(package_question("packages", &[])),
            ]),
            PlanError::DynamicOptionsFromMapped {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
            }
        );
    }

    #[test]
    fn a_dynamic_choice_needs_a_decision_model() {
        let route = Task {
            task: TaskKind::Route {
                questions: BTreeMap::from([(qid("package"), package_question("packages", &[]))]),
                decider: Decider::Output {
                    task: "prepare".into(),
                },
            },
            ..agent("match", &["prepare"])
        };
        assert_eq!(
            plan(vec![packages_producer(FieldType::List), route])
                .validate()
                .unwrap_err(),
            PlanError::DynamicOptionsOnOutputRoute {
                task: "match".into(),
                question: "package".into(),
                reference: "prepare.packages".into(),
            }
        );
    }

    #[test]
    fn a_when_on_a_dynamic_choice_lists_only_uncertain_and_any_option() {
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing[3] = on(
            mapped(agent("review", &["prepare", "match"]), "prepare", "members"),
            "match",
            "package",
            &["uncertain", "p1"],
        );
        assert_eq!(
            plan(routing).validate().unwrap_err(),
            PlanError::WhenNamesDynamicOption {
                task: "review".into(),
                route: "match".into(),
                question: "package".into(),
                label: "p1".into(),
            }
        );

        let mut tasks = routed();
        tasks[2] = any_option(agent("fix", &["gate"]), &["scheduler"]);
        if let Some(when) = tasks[2].when.as_mut().and_then(Predicate::route_mut) {
            when.task = "gate".into();
            when.question = qid("area");
        }
        assert_eq!(
            plan(tasks).validate().unwrap_err(),
            PlanError::WhenAnyOptionOnDeclared {
                task: "fix".into(),
                route: "gate".into(),
                question: "area".into(),
            }
        );
    }

    #[test]
    fn a_dynamic_choice_drops_only_uncertain() {
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing[1] = mapped(
            dynamic_route(package_question("packages", &["none"])),
            "prepare",
            "members",
        );
        assert!(matches!(
            plan(routing).validate().unwrap_err(),
            PlanError::InvalidQuestion { .. }
        ));
    }

    #[test]
    fn a_routed_dynamic_choice_needs_a_when_for_its_options() {
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing.remove(2);
        assert_eq!(
            plan(routing.clone()).validate().unwrap_err(),
            PlanError::UnroutedOptions {
                route: "match".into(),
                question: "package".into(),
            }
        );
        let mut routing = dynamic_routing(packages_producer(FieldType::Object));
        routing.remove(3);
        assert_eq!(
            plan(routing.clone()).validate().unwrap_err(),
            PlanError::UnroutedLabels {
                route: "match".into(),
                question: "package".into(),
                labels: vec!["uncertain".into()],
            }
        );
        routing[1] = mapped(
            dynamic_route(package_question("packages", &["uncertain"])),
            "prepare",
            "members",
        );
        plan(routing).validate().unwrap();
    }

    #[test]
    fn an_any_option_when_admits_every_label_but_uncertain() {
        let when = any_option(agent("analyze", &["match"]), &[])
            .when
            .and_then(|w| w.route().cloned())
            .unwrap();
        assert!(when.admits("p1"));
        assert!(when.admits("none"));
        assert!(!when.admits("uncertain"));
        assert!(!when.admits("not a label"));
        assert_eq!(when.to_string(), "match.package in *");
        let both = any_option(agent("analyze", &["match"]), &["uncertain"])
            .when
            .and_then(|w| w.route().cloned())
            .unwrap();
        assert!(both.admits("uncertain"));
        assert_eq!(both.to_string(), "match.package in *|uncertain");
        let listed = on(agent("fix", &["gate"]), "gate", "area", &["scheduler"])
            .when
            .and_then(|w| w.route().cloned())
            .unwrap();
        assert!(listed.admits("scheduler"));
        assert!(!listed.admits("frontend"));
    }

    #[test]
    fn a_call_task_kind_round_trips() {
        let kind: TaskKind = serde_json::from_value(serde_json::json!({
            "kind": "call",
            "alias": "release",
            "target": "github_workflow",
            "bindings": {
                "version": {"from": "field", "producer": "plan", "field": "version"},
                "notes": {"from": "file", "producer": "plan", "path": "notes.md"},
            },
            "budget": {"wall_clock_secs": 600},
        }))
        .unwrap();
        let TaskKind::Call {
            alias,
            target,
            bindings,
            budget,
            ..
        } = &kind
        else {
            panic!("decoded {kind:?}");
        };
        assert_eq!(alias.as_str(), "release");
        assert_eq!(*target, crucible_contract::calls::CallKind::GithubWorkflow);
        assert_eq!(bindings.len(), 2);
        assert_eq!(budget.and_then(|b| b.wall_clock_secs), Some(600));
        assert_eq!(kind.label(), "call");
        assert!(!kind.spends());
        assert!(!kind.may_complete_early());
        let again: TaskKind = serde_json::from_value(serde_json::to_value(&kind).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&kind).unwrap()
        );
        assert!(
            serde_json::from_value::<TaskKind>(
                serde_json::json!({"kind": "call", "alias": "Bad", "target": "playbook"})
            )
            .is_err()
        );
    }

    #[test]
    fn bindings_round_trip_by_source() {
        for (binding, wire) in [
            (
                Binding::Literal {
                    value: json!({"a": [1]}),
                },
                json!({"from": "literal", "value": {"a": [1]}}),
            ),
            (
                Binding::Param {
                    name: "repo".into(),
                },
                json!({"from": "param", "name": "repo"}),
            ),
            (
                Binding::Field {
                    producer: TaskName("plan".into()),
                    field: OutputField("version".into()),
                },
                json!({"from": "field", "producer": "plan", "field": "version"}),
            ),
            (
                Binding::File {
                    producer: TaskName("plan".into()),
                    path: "notes.md".into(),
                },
                json!({"from": "file", "producer": "plan", "path": "notes.md"}),
            ),
            (Binding::Item { field: None }, json!({"from": "item"})),
        ] {
            assert_eq!(serde_json::to_value(&binding).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<Binding>(wire).unwrap(),
                binding.clone()
            );
        }
        assert_eq!(
            Binding::File {
                producer: TaskName("p".into()),
                path: "x".into()
            }
            .producer(),
            Some(&TaskName("p".into()))
        );
        assert!(serde_json::from_value::<Binding>(json!({"from": "env"})).is_err());
    }

    #[test]
    fn every_task_with_an_error_is_reported_with_its_name() {
        let mut lonely = agent("lonely", &[]);
        lonely.join = Join::Passed;
        let error = plan(vec![
            agent("a", &["a"]),
            agent("fine", &[]),
            agent("b", &["nope"]),
            lonely,
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            error,
            PlanError::Many {
                errors: vec![
                    ("a".into(), PlanError::SelfDependency { task: "a".into() }),
                    (
                        "b".into(),
                        PlanError::UnknownDependency {
                            task: "b".into(),
                            dependency: "nope".into()
                        }
                    ),
                    (
                        "lonely".into(),
                        PlanError::JoinPassedWithoutDependencies {
                            task: "lonely".into()
                        }
                    ),
                ]
            }
        );
        let rendered = error.to_string();
        assert_eq!(rendered.lines().count(), 3, "{rendered}");
        assert!(
            rendered.contains("depends on unknown task \"nope\""),
            "{rendered}"
        );
    }

    #[test]
    fn one_error_is_returned_as_itself_and_only_the_first_per_task() {
        let mut both = agent("both", &["both"]);
        both.join = Join::Passed;
        assert_eq!(
            plan(vec![both, agent("fine", &[])]).validate().unwrap_err(),
            PlanError::SelfDependency {
                task: "both".into()
            }
        );
    }

    #[test]
    fn a_cycle_is_looked_for_only_once_every_task_stands_alone() {
        let error = plan(vec![
            agent("a", &["b"]),
            agent("b", &["a"]),
            agent("c", &["nope"]),
        ])
        .validate()
        .unwrap_err();
        assert_eq!(
            error,
            PlanError::UnknownDependency {
                task: "c".into(),
                dependency: "nope".into()
            }
        );
        let error = plan(vec![agent("a", &["b"]), agent("b", &["a"])])
            .validate()
            .unwrap_err();
        assert!(
            matches!(error, PlanError::DependencyCycle { .. }),
            "{error}"
        );
    }

    const EVERY_FIELD: &str = r#"{"name":"fix","kind":"agent","prompt":"fix it","harness":"codex","model":"m","effort":"high","sandbox":"gpu","interactive":true,"keep_open":true,"depends_on":["scan","gate"],"session":"s","needs":"gpu","required":false,"isolation":"worktree","join":"passed","stage":"epilogue","emits":{"note":"string"},"emits_files":["out.json"],"over":{"task":"scan","field":"items"},"max_fanout":4,"keyed":[{"task":"scan","field":"notes"}],"when":{"task":"gate","question":"area","is":["scheduler"],"any_option":true},"optional":["gate"],"revise":{"task":"scan","max_rounds":3},"timeout":"10m","history":3,"repair":2}"#;

    #[test]
    fn a_task_with_every_field_set_writes_back_byte_for_byte() {
        let task: Task = serde_json::from_str(EVERY_FIELD).unwrap();
        assert_eq!(serde_json::to_string(&task).unwrap(), EVERY_FIELD);
        let original = Plan {
            tasks: vec![task],
            ..plan(Vec::new())
        };
        let text = toml::to_string(&original).unwrap();
        let back = Plan::from_toml_str(&text).unwrap();
        assert_eq!(toml::to_string(&back).unwrap(), text);
        assert_eq!(serde_json::to_string(&back.tasks[0]).unwrap(), EVERY_FIELD);
    }

    #[test]
    fn a_nested_task_reads_its_knobs_and_numbers_as_a_root_task_does() {
        let authored = r#"
version = 1
[budget]
usd = 1.0

[[task]]
name = "search"
kind = "block"
result = "grade"
loop = { again = { task = "grade", field = "go" }, rounds = 3 }

[[task.task]]
name = "fix"
kind = "agent"
prompt = "go"
harness = "codex"
effort = "high"

[[task.task]]
name = "grade"
kind = "evaluate"
command = "make score"
threshold = 1
direction = "higher"
depends_on = ["fix"]
emits = { go = "boolean", score = "number" }
"#;
        let parsed = Plan::from_toml_str(authored).unwrap();
        let block = parsed.tasks[0].block().unwrap();
        assert!(matches!(
            block.task[0].task,
            TaskKind::Agent {
                harness: Some(Harness::Codex),
                effort: Some(crate::knobs::ReasoningEffort::High),
                ..
            }
        ));
        assert!(matches!(
            block.task[1].task,
            TaskKind::Evaluate {
                threshold: Some(t),
                ..
            } if t == 1.0
        ));
        let json = serde_json::to_string(&parsed).unwrap();
        let text = toml::to_string(&parsed).unwrap();
        for back in [
            Plan::from_json_str(&json).unwrap(),
            Plan::from_toml_str(&text).unwrap(),
        ] {
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
        let valid = parsed.validate().unwrap();
        assert_eq!(
            crate::plan::resume::plan_digest(&valid),
            crate::plan::resume::plan_digest(
                &Plan::from_json_str(&json).unwrap().validate().unwrap()
            )
        );
    }

    #[test]
    fn interactive_names_reach_into_blocks() {
        let mut inner = agent("talk", &[]);
        if let TaskKind::Agent { keep_open, .. } = &mut inner.task {
            *keep_open = true;
        }
        let mut outer = agent("search", &[]);
        outer.task = TaskKind::Block(crate::plan::ir::block::Block {
            task: vec![inner],
            ..Default::default()
        });
        let p = plan(vec![outer]);
        assert!(p.has_interactive_tasks());
        assert_eq!(p.interactive_task_names(), ["search/talk"]);
        assert_eq!(p.keep_open_task_names(), ["search/talk"]);
    }
}
