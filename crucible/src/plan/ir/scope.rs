//! Plan validation across the root scope and every block's lists, and the order each list runs in.

use std::collections::{BTreeMap, BTreeSet};

use crucible_contract::decision::{Label, QuestionId};

use crate::plan::ir::block::Section;
use crate::plan::ir::error::PlanError;
use crate::plan::ir::limits::LOOP_INPUTS;
use crate::plan::ir::over::Over;
use crate::plan::ir::{
    EngineOp, Join, Plan, ReviseLoop, Task, TaskKind, TaskName, ValidPlan, aligned,
    may_settle_not_taken, reads_keyed_source, typed_answers,
};

pub(crate) type Located = Box<(Vec<TaskName>, PlanError)>;

/// One list of tasks in a plan: the root list, or one of a block's three lists.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListId {
    Root,
    Block { path: String, section: Section },
}

/// A task as a depth-first walk of the plan meets it, with where it sits.
#[derive(Debug)]
pub struct Placed<'a> {
    pub path: String,
    pub parent: Option<String>,
    pub section: Option<Section>,
    pub task: &'a Task,
}

pub fn placed(root: &[Task]) -> Vec<Placed<'_>> {
    fn add<'a>(list: &'a [Task], parent: Option<(&str, Section)>, out: &mut Vec<Placed<'a>>) {
        let prefix = parent.map_or(String::new(), |(path, _)| format!("{path}/"));
        for task in list {
            let path = format!("{prefix}{}", task.name);
            out.push(Placed {
                path: path.clone(),
                parent: parent.map(|(path, _)| path.to_owned()),
                section: parent.map(|(_, section)| section),
                task,
            });
            if let Some(block) = task.block() {
                for (section, inner) in block.lists() {
                    add(inner, Some((&path, section)), out);
                }
            }
        }
    }
    let mut out = Vec::new();
    add(root, None, &mut out);
    out
}

pub fn resolve_path(
    every: &BTreeSet<&str>,
    parent: Option<&str>,
    name: &TaskName,
) -> Option<String> {
    let mut scope = parent;
    loop {
        let path = scope.map_or_else(|| name.0.clone(), |s| format!("{s}/{name}"));
        if every.contains(path.as_str()) {
            return Some(path);
        }
        scope = scope?.rsplit_once('/').map(|(outer, _)| outer);
    }
}

/// One list with what lookups from inside it need.
pub(crate) struct ListAt<'a> {
    id: ListId,
    block: Option<&'a Task>,
    block_path: String,
    list: &'a [Task],
    index: BTreeMap<&'a TaskName, usize>,
    prefix: String,
    parent: Option<usize>,
}

fn lists_of(root: &[Task]) -> Vec<ListAt<'_>> {
    fn add<'a>(
        out: &mut Vec<ListAt<'a>>,
        id: ListId,
        block: Option<&'a Task>,
        block_path: String,
        list: &'a [Task],
        parent: Option<usize>,
    ) {
        let prefix = if block_path.is_empty() {
            String::new()
        } else {
            format!("{block_path}/")
        };
        let at = out.len();
        out.push(ListAt {
            id,
            block,
            block_path,
            list,
            index: list.iter().enumerate().map(|(i, t)| (&t.name, i)).collect(),
            prefix: prefix.clone(),
            parent,
        });
        for t in list {
            let Some(inner) = t.block() else { continue };
            let path = format!("{prefix}{}", t.name);
            for (section, tasks) in inner.lists() {
                let id = ListId::Block {
                    path: path.clone(),
                    section,
                };
                add(out, id, Some(t), path.clone(), tasks, Some(at));
            }
        }
    }
    let mut out = Vec::new();
    add(&mut out, ListId::Root, None, String::new(), root, None);
    out
}

/// A task a name resolves to from some list, with its template path, the list it is in, and the
/// innermost mapped block the lookup left to reach it.
pub(crate) struct Found<'a> {
    pub task: &'a Task,
    pub path: String,
    pub list: usize,
    pub through_map: Option<&'a Over>,
}

/// Where a task sits during validation: its list among every list of the plan.
#[derive(Clone, Copy)]
pub(crate) struct Scope<'c, 'a> {
    lists: &'c [ListAt<'a>],
    here: &'c ListAt<'a>,
    at: usize,
    blocks: bool,
}

impl<'c, 'a> Scope<'c, 'a> {
    fn new(lists: &'c [ListAt<'a>], at: usize, blocks: bool) -> Option<Self> {
        Some(Scope {
            lists,
            here: lists.get(at)?,
            at,
            blocks,
        })
    }

    pub fn path(&self, t: &Task) -> String {
        format!("{}{}", self.here.prefix, t.name)
    }

    pub fn in_block(&self) -> bool {
        self.here.block.is_some()
    }

    pub fn in_list(&self, name: &TaskName) -> bool {
        self.here.index.contains_key(name)
    }

    pub fn outer(&self, list: usize) -> Option<Scope<'c, 'a>> {
        Scope::new(self.lists, list, self.blocks)
    }

    pub fn lookup(&self, name: &TaskName) -> Option<Found<'a>> {
        let mut at = Some(self.at);
        let mut through_map = None;
        while let Some(i) = at {
            let level = self.lists.get(i)?;
            if let Some(&k) = level.index.get(name) {
                return Some(Found {
                    task: level.list.get(k)?,
                    path: format!("{}{name}", level.prefix),
                    list: i,
                    through_map,
                });
            }
            let block = level.block?;
            if !block.depends_on.contains(name) {
                return None;
            }
            through_map = through_map.or(block.over.as_ref());
            at = level.parent;
        }
        None
    }

    pub fn find(&self, name: &TaskName) -> Option<&'a Task> {
        self.lookup(name).map(|found| found.task)
    }

    pub fn aligned(&self, t: &Task, found: &Found<'_>) -> bool {
        aligned(t, found.task)
            || (t.over.is_none()
                && matches!(
                    (found.through_map, &found.task.over),
                    (Some(Over::Ref(block)), Some(Over::Ref(producer))) if block == producer
                ))
    }

    fn enclosing(&self) -> impl Iterator<Item = &'c ListAt<'a>> + '_ {
        std::iter::successors(Some(self.here), |level| {
            level.parent.and_then(|p| self.lists.get(p))
        })
    }

    pub fn enclosing_loop(&self) -> Option<String> {
        self.enclosing()
            .find(|level| {
                level
                    .block
                    .and_then(Task::block)
                    .is_some_and(|b| b.looping.is_some())
            })
            .map(|level| level.block_path.clone())
    }

    pub fn enclosing_map(&self) -> Option<String> {
        self.enclosing()
            .find(|level| level.block.is_some_and(|b| b.over.is_some()))
            .map(|level| level.block_path.clone())
    }

    fn isolated(&self) -> bool {
        self.enclosing()
            .any(|level| level.block.is_some_and(|b| b.isolation.is_some()))
    }

    pub fn ancestors(&self, t: &'a Task) -> BTreeSet<&'a TaskName> {
        let mut found = BTreeSet::new();
        let mut wanted: Vec<&'a TaskName> = t.depends_on.iter().collect();
        for level in self.enclosing() {
            while let Some(name) = wanted.pop() {
                let Some(task) = level.index.get(name).and_then(|&i| level.list.get(i)) else {
                    continue;
                };
                if found.insert(&task.name) {
                    wanted.extend(task.depends_on.iter());
                }
            }
            if let Some(block) = level.block {
                wanted.extend(block.depends_on.iter());
            }
        }
        found
    }

    pub fn misplaced(&self, task: String, dependency: &TaskName) -> PlanError {
        if let (Some(block), ListId::Block { section, .. }) = (self.here.block, &self.here.id)
            && *section != Section::Task
            && block
                .block()
                .is_some_and(|b| b.task.iter().any(|t| &t.name == dependency))
        {
            return PlanError::HandlerOnBody {
                task,
                dependency: dependency.0.clone(),
                block: self.here.block_path.clone(),
            };
        }
        if self
            .enclosing()
            .any(|level| level.index.contains_key(dependency))
        {
            let unlisted = self
                .enclosing()
                .find(|level| {
                    level
                        .block
                        .is_some_and(|b| !b.depends_on.contains(dependency))
                })
                .unwrap_or(self.here);
            return PlanError::DependencyOutOfScope {
                task,
                dependency: dependency.0.clone(),
                block: unlisted.block_path.clone(),
            };
        }
        if let Some(holder) = self
            .lists
            .iter()
            .find(|level| level.block.is_some() && level.index.contains_key(dependency))
        {
            return PlanError::DependencyIntoBlock {
                task,
                dependency: dependency.0.clone(),
                block: holder.block_path.clone(),
            };
        }
        PlanError::UnknownDependency {
            task,
            dependency: dependency.0.clone(),
        }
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

impl Plan {
    pub(crate) fn validate_located(self) -> Result<ValidPlan, Located> {
        if self.version != 1 {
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
        let scopes = check_lists(&self.tasks)?;
        Ok(ValidPlan { plan: self, scopes })
    }
}

fn check_lists(root: &[Task]) -> Result<BTreeMap<ListId, Vec<usize>>, Located> {
    let lists = lists_of(root);
    let blocks = root.iter().any(|t| t.block().is_some());
    let placed = |level: &ListAt<'_>, t: &Task| format!("{}{}", level.prefix, t.name);
    let mut session_sandbox: BTreeMap<&str, (String, Option<&str>)> = BTreeMap::new();
    for level in &lists {
        for t in level.list {
            let (Some(session), Some(sandbox)) = (&t.session, sandbox_of(t)) else {
                continue;
            };
            let (first, theirs) = session_sandbox
                .entry(session.as_str())
                .or_insert((placed(level, t), sandbox));
            if *theirs != sandbox {
                let second = placed(level, t);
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
            let path = placed(level, t);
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
    for level in &lists {
        for t in level.list {
            let outer = std::iter::successors(level.parent.and_then(|p| lists.get(p)), |l| {
                l.parent.and_then(|p| lists.get(p))
            })
            .find_map(|l| scope_names.get(l.block_path.as_str())?.get(&t.name));
            if let Some(outer) = outer {
                let path = placed(level, t);
                return Err(Box::new((
                    vec![TaskName(path.clone())],
                    PlanError::ShadowedName {
                        task: path,
                        outer: outer.clone(),
                    },
                )));
            }
        }
    }
    let mut errors: Vec<(TaskName, PlanError)> = Vec::new();
    let mut conditional: Vec<BTreeSet<&TaskName>> = Vec::with_capacity(lists.len());
    for (at, level) in lists.iter().enumerate() {
        if let Some(scope) = Scope::new(&lists, at, blocks) {
            for t in level.list {
                if let Err(error) = crate::plan::ir::check::check_task(t, &scope) {
                    errors.push((TaskName(placed(level, t)), error));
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
                let path = placed(level, t);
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
    check_coverage(&lists, blocks)?;
    let mut scopes = BTreeMap::new();
    let mut sessions: BTreeMap<&str, (usize, String)> = BTreeMap::new();
    for (at, level) in lists.iter().enumerate() {
        let topo = crate::plan::ir::order::order_list(level.list, &level.prefix, &mut errors)?;
        for t in level.list {
            let Some(session) = t.session.as_deref() else {
                continue;
            };
            let path = placed(level, t);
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

fn check_coverage(lists: &[ListAt<'_>], blocks: bool) -> Result<(), Located> {
    let mut handled: BTreeMap<(String, &QuestionId), Reader<'_>> = BTreeMap::new();
    for (at, level) in lists.iter().enumerate() {
        let Some(scope) = Scope::new(lists, at, blocks) else {
            continue;
        };
        for t in level.list {
            let Some(when) = t.when.as_ref().and_then(|w| w.route()) else {
                continue;
            };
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
        let Some(scope) = Scope::new(lists, reader.list, blocks) else {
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

pub(crate) fn check_placement(t: &Task, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let task = || scope.path(t);
    if scope.in_block() {
        if t.stage != crate::plan::ir::Stage::Iteration {
            return Err(PlanError::StageInBlock { task: task() });
        }
        if t.history.is_some() {
            return Err(PlanError::HistoryInBlock { task: task() });
        }
    }
    if let TaskKind::Route {
        decider: crate::plan::ir::Decider::Human { .. },
        ..
    } = &t.task
        && let Some(block) = scope.enclosing_loop().or_else(|| scope.enclosing_map())
    {
        return Err(PlanError::HumanRouteRepeated {
            task: task(),
            block,
        });
    }
    if t.session.is_some()
        && let Some(block) = scope.enclosing_map()
    {
        return Err(PlanError::SessionInMap {
            task: task(),
            block,
        });
    }
    if let Some(session) = &t.session
        && scope.isolated()
    {
        return Err(PlanError::SessionWithIsolation {
            task: task(),
            session: session.clone(),
        });
    }
    if scope.enclosing_loop().is_some() {
        let reserved = |name: &&TaskName| LOOP_INPUTS.contains(&name.0.as_str());
        let other = t
            .depends_on
            .iter()
            .find(reserved)
            .or_else(|| scope.ancestors(t).into_iter().find(reserved));
        if let Some(other) = other {
            return Err(PlanError::LoopInputCollision {
                task: task(),
                other: other.0.clone(),
            });
        }
    }
    Ok(())
}

impl ValidPlan {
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
                let block = self.by_template(path)?.block()?;
                Some(match section {
                    Section::Task => &block.task,
                    Section::Catch => &block.catch,
                    Section::Ensure => &block.ensure,
                })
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
        self.walk_list(&ListId::Root, None, &mut out);
        out
    }

    fn walk_list<'a>(
        &'a self,
        id: &ListId,
        parent: Option<(&str, Section)>,
        out: &mut Vec<Placed<'a>>,
    ) {
        let prefix = parent.map_or(String::new(), |(path, _)| format!("{path}/"));
        for task in self.topo_of(id) {
            let path = format!("{prefix}{}", task.name);
            out.push(Placed {
                path: path.clone(),
                parent: parent.map(|(path, _)| path.to_owned()),
                section: parent.map(|(_, section)| section),
                task,
            });
            if task.block().is_some() {
                for section in [Section::Task, Section::Catch, Section::Ensure] {
                    let id = ListId::Block {
                        path: path.clone(),
                        section,
                    };
                    self.walk_list(&id, Some((&path, section)), out);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};

    use crate::plan::ir::block::Section;
    use crate::plan::ir::error::PlanError;
    use crate::plan::ir::scope::ListId;
    use crate::plan::ir::{Plan, TaskName};

    pub(crate) fn plan(tasks: Value) -> Plan {
        Plan::from_json_str(
            &json!({"version": 1, "budget": {"usd": 1.0}, "task": tasks}).to_string(),
        )
        .unwrap()
    }

    pub(crate) fn refused(tasks: Value) -> PlanError {
        plan(tasks).validate().unwrap_err()
    }

    pub(crate) fn command(name: &str, deps: &[&str]) -> Value {
        json!({"name": name, "kind": "command", "command": "true", "depends_on": deps})
    }

    pub(crate) fn agent(name: &str, deps: &[&str]) -> Value {
        json!({"name": name, "kind": "agent", "prompt": "go", "depends_on": deps})
    }

    pub(crate) fn block(name: &str, deps: &[&str], body: Value) -> Value {
        json!({"name": name, "kind": "block", "depends_on": deps, "task": body})
    }

    pub(crate) fn with(mut task: Value, extra: Value) -> Value {
        if let (Some(task), Value::Object(extra)) = (task.as_object_mut(), extra) {
            task.extend(extra);
        }
        task
    }

    pub(crate) fn looping(body: Value) -> Value {
        with(
            block("search", &[], body),
            json!({"loop": {"again": {"task": "decide", "field": "go"}, "rounds": 3}}),
        )
    }

    pub(crate) fn decide(deps: &[&str]) -> Value {
        with(command("decide", deps), json!({"emits": {"go": "boolean"}}))
    }

    pub(crate) fn mapped(name: &str, body: Value) -> Value {
        with(
            block(name, &["seed"], body),
            json!({"over": {"task": "seed", "field": "items"}, "max_fanout": 4}),
        )
    }

    pub(crate) fn seed() -> Value {
        with(command("seed", &[]), json!({"emits": {"items": "list"}}))
    }

    fn located(tasks: Value) -> (Vec<TaskName>, PlanError) {
        *plan(tasks).validate_located().unwrap_err()
    }

    #[test]
    fn a_nested_plan_validates_and_walks_each_list_in_its_order() {
        let valid = plan(json!([
            seed(),
            command("tip", &["search"]),
            with(
                block(
                    "search",
                    &["seed"],
                    json!([command("b", &["a"]), command("a", &["seed"])]),
                ),
                json!({
                    "catch": [command("c", &[])],
                    "ensure": [command("e", &[])],
                }),
            ),
        ]))
        .validate()
        .unwrap();
        let walked: Vec<(String, Option<String>, Option<Section>)> = valid
            .walk()
            .into_iter()
            .map(|p| (p.path, p.parent, p.section))
            .collect();
        let at = |path: &str, section| (path.to_owned(), Some("search".to_owned()), Some(section));
        assert_eq!(
            walked,
            [
                ("seed".to_owned(), None, None),
                ("search".to_owned(), None, None),
                at("search/a", Section::Task),
                at("search/b", Section::Task),
                at("search/c", Section::Catch),
                at("search/e", Section::Ensure),
                ("tip".to_owned(), None, None),
            ]
        );
        let body = ListId::Block {
            path: "search".into(),
            section: Section::Task,
        };
        let names: Vec<&str> = valid.topo_of(&body).map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        let root: Vec<&str> = valid.tasks_topo().map(|t| t.name.as_str()).collect();
        assert_eq!(root, ["seed", "search", "tip"]);
        assert_eq!(valid.by_template("search/b").unwrap().name.as_str(), "b");
        assert!(valid.by_template("search/zz").is_none());
        assert!(valid.by_template("seed/a").is_none());
        assert_eq!(
            valid.list(&body).unwrap().len(),
            2,
            "the body lists both of its tasks"
        );
    }

    #[test]
    fn names_are_unique_within_a_block_and_free_across_sibling_blocks() {
        assert_eq!(
            refused(json!([with(
                block("search", &[], json!([command("x", &[])])),
                json!({"catch": [command("x", &[])]}),
            )])),
            PlanError::DuplicateTask {
                task: "search/x".into()
            }
        );
        plan(json!([
            block("left", &[], json!([command("x", &[])])),
            block("right", &[], json!([command("x", &[])])),
        ]))
        .validate()
        .unwrap();
    }

    #[test]
    fn a_name_in_a_block_cannot_shadow_one_that_encloses_it() {
        assert_eq!(
            refused(json!([
                seed(),
                block("search", &[], json!([command("seed", &[])])),
            ])),
            PlanError::ShadowedName {
                task: "search/seed".into(),
                outer: "seed".into(),
            }
        );
    }

    #[test]
    fn a_dependency_reaches_into_no_block_and_out_only_through_the_block() {
        assert_eq!(
            refused(json!([
                block("search", &[], json!([command("a", &[])])),
                command("tip", &["a"]),
            ])),
            PlanError::DependencyIntoBlock {
                task: "tip".into(),
                dependency: "a".into(),
                block: "search".into(),
            }
        );
        assert_eq!(
            refused(json!([
                seed(),
                block("search", &[], json!([command("a", &["seed"])])),
            ])),
            PlanError::DependencyOutOfScope {
                task: "search/a".into(),
                dependency: "seed".into(),
                block: "search".into(),
            }
        );
        assert_eq!(
            refused(json!([with(
                block("search", &[], json!([command("a", &[])])),
                json!({"catch": [command("c", &["a"])]}),
            )])),
            PlanError::HandlerOnBody {
                task: "search/c".into(),
                dependency: "a".into(),
                block: "search".into(),
            }
        );
        assert_eq!(
            refused(json!([block(
                "search",
                &[],
                json!([command("a", &["ghost"])])
            )])),
            PlanError::UnknownDependency {
                task: "search/a".into(),
                dependency: "ghost".into(),
            }
        );
    }

    #[test]
    fn a_task_in_a_loop_reads_no_task_named_like_a_loop_input() {
        assert_eq!(
            refused(json!([
                command("prev", &[]),
                with(
                    looping(json!([decide(&["prev"])])),
                    json!({"depends_on": ["prev"]})
                ),
            ])),
            PlanError::LoopInputCollision {
                task: "search/decide".into(),
                other: "prev".into(),
            }
        );
        assert_eq!(
            refused(json!([
                command("round", &[]),
                command("mid", &["round"]),
                with(
                    looping(json!([decide(&["mid"])])),
                    json!({"depends_on": ["mid"]})
                ),
            ])),
            PlanError::LoopInputCollision {
                task: "search/decide".into(),
                other: "round".into(),
            },
            "a staged ancestor counts"
        );
        plan(json!([
            command("prev", &[]),
            block("plain", &["prev"], json!([command("a", &["prev"])])),
        ]))
        .validate()
        .unwrap();
    }

    #[test]
    fn a_percent_in_a_name_is_refused_only_beside_a_block() {
        assert_eq!(
            refused(json!([
                command("a%b", &[]),
                block("search", &[], json!([command("x", &[])])),
            ])),
            PlanError::PercentInBlockPlan { task: "a%b".into() }
        );
        plan(json!([command("a%b", &[])])).validate().unwrap();
    }

    #[test]
    fn a_task_in_a_block_takes_no_stage_and_no_history() {
        assert_eq!(
            refused(json!([block(
                "search",
                &[],
                json!([with(command("a", &[]), json!({"stage": "epilogue"}))]),
            )])),
            PlanError::StageInBlock {
                task: "search/a".into()
            }
        );
        assert_eq!(
            refused(json!([block(
                "search",
                &[],
                json!([with(agent("a", &[]), json!({"history": 2}))]),
            )])),
            PlanError::HistoryInBlock {
                task: "search/a".into()
            }
        );
    }

    #[test]
    fn a_person_answers_no_route_a_block_repeats() {
        let human = json!({
            "name": "gate",
            "kind": "route",
            "decider": {"kind": "human"},
            "questions": {"ok": {"instructions": "Ship?", "type": "noul"}},
        });
        assert_eq!(
            refused(json!([looping(json!([human.clone(), decide(&[])]))])),
            PlanError::HumanRouteRepeated {
                task: "search/gate".into(),
                block: "search".into(),
            }
        );
        assert_eq!(
            refused(json!([seed(), mapped("each", json!([human]))])),
            PlanError::HumanRouteRepeated {
                task: "each/gate".into(),
                block: "each".into(),
            }
        );
    }

    #[test]
    fn a_session_stays_out_of_mapped_blocks_and_within_one_list() {
        let resumed = |name: &str| with(agent(name, &[]), json!({"session": "s"}));
        assert_eq!(
            refused(json!([seed(), mapped("each", json!([resumed("a")]))])),
            PlanError::SessionInMap {
                task: "each/a".into(),
                block: "each".into(),
            }
        );
        let isolated =
            |body: Value| with(block("iso", &[], body), json!({"isolation": "worktree"}));
        assert_eq!(
            refused(json!([isolated(json!([block(
                "inner",
                &[],
                json!([resumed("a")])
            )]))])),
            PlanError::SessionWithIsolation {
                task: "iso/inner/a".into(),
                session: "s".into(),
            }
        );
        let (tasks, error) = located(json!([
            resumed("w"),
            block("search", &[], json!([resumed("a")])),
        ]));
        assert_eq!(
            error,
            PlanError::SessionAcrossLists {
                session: "s".into(),
                first: "w".into(),
                second: "search/a".into(),
            }
        );
        assert_eq!(tasks, [TaskName::from("search/a")]);
    }

    #[test]
    fn an_optional_dependency_inside_a_block_follows_what_may_not_be_taken() {
        let gate = json!({
            "name": "gate",
            "kind": "route",
            "depends_on": ["seed"],
            "decider": {"kind": "output", "task": "seed"},
            "questions": {"ok": {"instructions": "Ship?", "type": "noul"}},
        });
        let fix = with(
            command("fix", &["gate"]),
            json!({"when": {"task": "gate", "question": "ok", "is": ["yes"]}}),
        );
        let punt = with(
            command("punt", &["gate"]),
            json!({"when": {"task": "gate", "question": "ok", "is": ["no"]}}),
        );
        let seed = with(
            command("seed", &[]),
            json!({"emits": {"ok": ["yes", "no"]}}),
        );
        let inside = |join: &str| {
            with(
                block(
                    "search",
                    &["fix"],
                    json!([with(command("a", &["fix"]), json!({"optional": ["fix"]}))]),
                ),
                json!({"join": join}),
            )
        };
        plan(json!([
            seed.clone(),
            gate.clone(),
            fix.clone(),
            punt.clone(),
            inside("finished")
        ]))
        .validate()
        .unwrap();
        assert_eq!(
            refused(json!([seed, gate, fix, punt, inside("all")])),
            PlanError::OptionalNeverNotTaken {
                task: "search/a".into(),
                dependency: "fix".into(),
            },
            "an all-join block settles not taken itself, so its body never sees fix untaken"
        );
    }

    #[test]
    fn an_enclosing_dependency_is_out_of_scope_at_any_depth() {
        let nested = |siblings: Vec<Value>| {
            let mut tasks = vec![block(
                "outer",
                &[],
                json!([
                    command("x", &[]),
                    block("inner", &[], json!([command("t", &["x"])])),
                ]),
            )];
            tasks.extend(siblings);
            refused(Value::Array(tasks))
        };
        let out_of_scope = PlanError::DependencyOutOfScope {
            task: "outer/inner/t".into(),
            dependency: "x".into(),
            block: "outer/inner".into(),
        };
        assert_eq!(nested(Vec::new()), out_of_scope);
        assert_eq!(
            nested(vec![block("other", &[], json!([command("x", &[])]))]),
            out_of_scope,
            "a block elsewhere holding the name does not hide the enclosing one"
        );
        assert_eq!(
            refused(json!([
                block(
                    "outer",
                    &[],
                    json!([block("inner", &[], json!([command("t", &["x"])]))])
                ),
                block("other", &[], json!([command("x", &[])])),
            ])),
            PlanError::DependencyIntoBlock {
                task: "outer/inner/t".into(),
                dependency: "x".into(),
                block: "other".into(),
            }
        );
    }
}
