//! Plan validation across the root scope and every block's lists, and the order each list runs in.

use std::collections::{BTreeMap, BTreeSet};

use crate::plan::ir::error::PlanError;
use crate::plan::ir::limits::LOOP_INPUTS;
use crate::plan::ir::over::Over;
use crate::plan::ir::task::{Section, Task, TaskKind, aligned};
use crate::plan::ir::types::{Decider, Isolation, Stage, TaskName};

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
    let mut out = Vec::new();
    place(root, None, &|_, list| list.iter(), &mut out);
    out
}

pub(crate) fn place<'a, I: Iterator<Item = &'a Task>>(
    list: &'a [Task],
    parent: Option<(&str, Section)>,
    order: &impl Fn(&ListId, &'a [Task]) -> I,
    out: &mut Vec<Placed<'a>>,
) {
    let id = match parent {
        None => ListId::Root,
        Some((path, section)) => ListId::Block {
            path: path.to_owned(),
            section,
        },
    };
    let prefix = parent.map_or(String::new(), |(path, _)| format!("{path}/"));
    for task in order(&id, list) {
        let path = format!("{prefix}{}", task.name);
        out.push(Placed {
            path: path.clone(),
            parent: parent.map(|(path, _)| path.to_owned()),
            section: parent.map(|(_, section)| section),
            task,
        });
        if let Some(block) = task.block() {
            for (section, inner) in block.lists() {
                place(inner, Some((&path, section)), order, out);
            }
        }
    }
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
    pub(crate) id: ListId,
    pub(crate) block: Option<&'a Task>,
    pub(crate) block_path: String,
    pub(crate) list: &'a [Task],
    index: BTreeMap<&'a TaskName, usize>,
    pub(crate) parent: Option<usize>,
}

impl ListAt<'_> {
    pub(crate) fn prefix(&self) -> String {
        if self.block_path.is_empty() {
            String::new()
        } else {
            format!("{}/", self.block_path)
        }
    }

    pub(crate) fn path(&self, name: &TaskName) -> String {
        if self.block_path.is_empty() {
            name.0.clone()
        } else {
            format!("{}/{name}", self.block_path)
        }
    }
}

pub(crate) fn lists_of(root: &[Task]) -> Vec<ListAt<'_>> {
    fn add<'a>(
        out: &mut Vec<ListAt<'a>>,
        id: ListId,
        block: Option<&'a Task>,
        block_path: String,
        list: &'a [Task],
        parent: Option<usize>,
    ) {
        let at = out.len();
        out.push(ListAt {
            id,
            block,
            block_path: block_path.clone(),
            list,
            index: list.iter().enumerate().map(|(i, t)| (&t.name, i)).collect(),
            parent,
        });
        for t in list {
            let Some(inner) = t.block() else { continue };
            let path = if block_path.is_empty() {
                t.name.0.clone()
            } else {
                format!("{block_path}/{}", t.name)
            };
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
}

impl<'c, 'a> Scope<'c, 'a> {
    pub(crate) fn new(lists: &'c [ListAt<'a>], at: usize) -> Option<Self> {
        Some(Scope {
            lists,
            here: lists.get(at)?,
            at,
        })
    }

    pub fn path(&self, t: &Task) -> String {
        self.here.path(&t.name)
    }

    pub(crate) fn observes(&self, name: &TaskName) -> bool {
        match self.here.block {
            None => self
                .find(name)
                .is_some_and(|t| t.stage == crate::plan::ir::Stage::Iteration),
            Some(block) => {
                self.here.parent == Some(0)
                    && block.independent_loop()
                    && &block.name != name
                    && !self.in_list(name)
                    && self
                        .outer(0)
                        .and_then(|root| root.find(name))
                        .is_some_and(Task::independent_loop)
            }
        }
    }

    pub fn in_block(&self) -> bool {
        self.here.block.is_some()
    }

    pub fn in_list(&self, name: &TaskName) -> bool {
        self.here.index.contains_key(name)
    }

    pub fn outer(&self, list: usize) -> Option<Scope<'c, 'a>> {
        Scope::new(self.lists, list)
    }

    pub fn lookup(&self, name: &TaskName) -> Option<Found<'a>> {
        let mut at = Some(self.at);
        let mut through_map = None;
        while let Some(i) = at {
            let level = self.lists.get(i)?;
            if let Some(&k) = level.index.get(name) {
                return Some(Found {
                    task: level.list.get(k)?,
                    path: level.path(name),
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

    pub(crate) fn enclosing(&self) -> impl Iterator<Item = &'c ListAt<'a>> + '_ {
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

    /// The innermost enclosing block whose executions each run in a worktree of their own.
    pub fn enclosing_worktree(&self) -> Option<String> {
        self.enclosing()
            .find(|level| {
                level
                    .block
                    .is_some_and(|b| b.isolation == Some(Isolation::Block))
            })
            .map(|level| level.block_path.clone())
    }

    /// The innermost enclosing block that runs every task in a disposable worktree.
    pub fn enclosing_isolated(&self) -> Option<String> {
        self.enclosing()
            .find(|level| {
                level
                    .block
                    .is_some_and(|b| b.isolation == Some(Isolation::Worktree))
            })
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

pub(crate) fn check_placement(t: &Task, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let task = || scope.path(t);
    if scope.in_block() {
        if t.stage != Stage::Iteration {
            return Err(PlanError::StageInBlock { task: task() });
        }
        if t.history.is_some() {
            return Err(PlanError::HistoryInBlock { task: task() });
        }
    }
    if let TaskKind::Route {
        decider: Decider::Human { .. },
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
    if t.isolation == Some(Isolation::Block) && t.block().is_none() {
        return Err(PlanError::BlockIsolationOnTask { task: task() });
    }
    if t.isolation.is_some()
        && let Some(block) = scope.enclosing_worktree()
    {
        return Err(PlanError::IsolatedInBlockWorktree {
            task: task(),
            block,
        });
    }
    if t.isolation == Some(Isolation::Block)
        && let Some(block) = scope.enclosing_isolated()
    {
        return Err(PlanError::BlockWorktreeInIsolated {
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
        let other = other.map(|name| name.0.as_str()).or_else(|| {
            t.inputs
                .bindings()
                .map(|(name, _)| name.as_str())
                .find(|name| LOOP_INPUTS.contains(name))
        });
        if let Some(other) = other {
            return Err(PlanError::LoopInputCollision {
                task: task(),
                other: other.to_owned(),
            });
        }
    }
    Ok(())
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
                    json!([command("b", &["a"]), command("a", &["seed"])])
                ),
                json!({"catch": [command("c", &[])], "ensure": [command("e", &[])]}),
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
                ("seed".into(), None, None),
                ("search".into(), None, None),
                at("search/a", Section::Task),
                at("search/b", Section::Task),
                at("search/c", Section::Catch),
                at("search/e", Section::Ensure),
                ("tip".into(), None, None),
            ]
        );
        let body = ListId::Block {
            path: "search".into(),
            section: Section::Task,
        };
        assert_eq!(
            valid
                .topo_of(&body)
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            valid
                .tasks_topo()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["seed", "search", "tip"]
        );
        assert_eq!(valid.by_template("search/b").unwrap().name.as_str(), "b");
        assert!(valid.by_template("search/zz").is_none() && valid.by_template("seed/a").is_none());
        assert_eq!(valid.list(&body).unwrap().len(), 2);
    }

    #[test]
    fn names_follow_block_scoping_and_shadowing_rules() {
        assert_eq!(
            refused(json!([with(
                block("search", &[], json!([command("x", &[])])),
                json!({"catch": [command("x", &[])]})
            )])),
            PlanError::DuplicateTask {
                task: "search/x".into()
            }
        );
        assert_eq!(
            refused(json!([
                seed(),
                block("search", &[], json!([command("seed", &[])]))
            ])),
            PlanError::ShadowedName {
                task: "search/seed".into(),
                outer: "seed".into()
            }
        );
        assert_eq!(
            refused(json!([
                command("a%b", &[]),
                block("search", &[], json!([command("x", &[])]))
            ])),
            PlanError::PercentInBlockPlan { task: "a%b".into() }
        );
        plan(json!([
            block("left", &[], json!([command("x", &[])])),
            block("right", &[], json!([command("x", &[])]))
        ]))
        .validate()
        .unwrap();
        plan(json!([command("a%b", &[])])).validate().unwrap();
    }

    #[test]
    fn dependencies_cannot_cross_block_or_section_boundaries() {
        let nested = block(
            "outer",
            &[],
            json!([
                command("x", &[]),
                block("inner", &[], json!([command("t", &["x"])]))
            ]),
        );
        let out_of_scope = PlanError::DependencyOutOfScope {
            task: "outer/inner/t".into(),
            dependency: "x".into(),
            block: "outer/inner".into(),
        };
        assert_eq!(
            refused(json!([
                block("search", &[], json!([command("a", &[])])),
                command("tip", &["a"])
            ])),
            PlanError::DependencyIntoBlock {
                task: "tip".into(),
                dependency: "a".into(),
                block: "search".into()
            }
        );
        assert_eq!(
            refused(json!([
                seed(),
                block("search", &[], json!([command("a", &["seed"])]))
            ])),
            PlanError::DependencyOutOfScope {
                task: "search/a".into(),
                dependency: "seed".into(),
                block: "search".into()
            }
        );
        assert_eq!(
            refused(json!([with(
                block("search", &[], json!([command("a", &[])])),
                json!({"catch": [command("c", &["a"])]})
            )])),
            PlanError::HandlerOnBody {
                task: "search/c".into(),
                dependency: "a".into(),
                block: "search".into()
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
                dependency: "ghost".into()
            }
        );
        assert_eq!(refused(json!([nested.clone()])), out_of_scope);
        assert_eq!(
            refused(json!([
                nested,
                block("other", &[], json!([command("x", &[])]))
            ])),
            out_of_scope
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
                block: "other".into()
            }
        );
    }

    #[test]
    fn a_task_in_a_loop_reads_no_task_named_like_a_loop_input() {
        for (tasks, other) in [
            (
                json!([
                    command("prev", &[]),
                    with(
                        looping(json!([decide(&["prev"])])),
                        json!({"depends_on": ["prev"]})
                    )
                ]),
                "prev",
            ),
            (
                json!([
                    command("round", &[]),
                    command("mid", &["round"]),
                    with(
                        looping(json!([decide(&["mid"])])),
                        json!({"depends_on": ["mid"]})
                    )
                ]),
                "round",
            ),
        ] {
            assert_eq!(
                refused(tasks),
                PlanError::LoopInputCollision {
                    task: "search/decide".into(),
                    other: other.into()
                }
            );
        }
        plan(json!([
            command("prev", &[]),
            block("plain", &["prev"], json!([command("a", &["prev"])]))
        ]))
        .validate()
        .unwrap();
    }

    #[test]
    fn placement_rules_refuse_disallowed_fields_routes_and_sessions() {
        let human = json!({
            "name": "gate",
            "kind": "route",
            "decider": {"kind": "human"},
            "questions": {"ok": {"instructions": "Ship?", "type": "noul"}},
        });
        let resumed = |name: &str| with(agent(name, &[]), json!({"session": "s"}));
        assert_eq!(
            refused(json!([block(
                "search",
                &[],
                json!([with(command("a", &[]), json!({"stage": "epilogue"}))])
            )])),
            PlanError::StageInBlock {
                task: "search/a".into()
            }
        );
        assert_eq!(
            refused(json!([block(
                "search",
                &[],
                json!([with(agent("a", &[]), json!({"history": 2}))])
            )])),
            PlanError::HistoryInBlock {
                task: "search/a".into()
            }
        );
        assert_eq!(
            refused(json!([looping(json!([human.clone(), decide(&[])]))])),
            PlanError::HumanRouteRepeated {
                task: "search/gate".into(),
                block: "search".into()
            }
        );
        assert_eq!(
            refused(json!([seed(), mapped("each", json!([human]))])),
            PlanError::HumanRouteRepeated {
                task: "each/gate".into(),
                block: "each".into()
            }
        );
        assert_eq!(
            refused(json!([seed(), mapped("each", json!([resumed("a")]))])),
            PlanError::SessionInMap {
                task: "each/a".into(),
                block: "each".into()
            }
        );
        assert_eq!(
            refused(json!([with(
                command("a", &[]),
                json!({"isolation": "block"})
            )])),
            PlanError::BlockIsolationOnTask { task: "a".into() }
        );
        let worktree = |body: Value| with(block("rel", &[], body), json!({"isolation": "block"}));
        assert_eq!(
            refused(json!([worktree(json!([block(
                "inner",
                &[],
                json!([with(command("a", &[]), json!({"isolation": "worktree"}))])
            )]))])),
            PlanError::IsolatedInBlockWorktree {
                task: "rel/inner/a".into(),
                block: "rel".into()
            }
        );
        assert_eq!(
            refused(json!([with(
                block("iso", &[], json!([worktree(json!([command("a", &[])]))])),
                json!({"isolation": "worktree"})
            )])),
            PlanError::BlockWorktreeInIsolated {
                task: "iso/rel".into(),
                block: "iso".into()
            }
        );
        assert_eq!(
            refused(json!([with(
                block(
                    "iso",
                    &[],
                    json!([block("inner", &[], json!([resumed("a")]))])
                ),
                json!({"isolation": "worktree"})
            )])),
            PlanError::SessionWithIsolation {
                task: "iso/inner/a".into(),
                session: "s".into()
            }
        );
        let (tasks, error) = located(json!([
            resumed("w"),
            block("search", &[], json!([resumed("a")]))
        ]));
        assert_eq!(
            error,
            PlanError::SessionAcrossLists {
                session: "s".into(),
                first: "w".into(),
                second: "search/a".into()
            }
        );
        assert_eq!(tasks, [TaskName::from("search/a")]);
    }

    #[test]
    fn an_optional_dependency_inside_a_block_follows_what_may_not_be_taken() {
        let base = [
            with(
                command("seed", &[]),
                json!({"emits": {"ok": ["yes", "no"]}}),
            ),
            json!({
                "name": "gate",
                "kind": "route",
                "depends_on": ["seed"],
                "decider": {"kind": "output", "task": "seed"},
                "questions": {"ok": {"instructions": "Ship?", "type": "noul"}},
            }),
            with(
                command("fix", &["gate"]),
                json!({"when": {"task": "gate", "question": "ok", "is": ["yes"]}}),
            ),
            with(
                command("punt", &["gate"]),
                json!({"when": {"task": "gate", "question": "ok", "is": ["no"]}}),
            ),
        ];
        let with_join = |join: &str| {
            let mut tasks = base.to_vec();
            tasks.push(with(
                block(
                    "search",
                    &["fix"],
                    json!([with(command("a", &["fix"]), json!({"optional": ["fix"]}))]),
                ),
                json!({"join": join}),
            ));
            Value::Array(tasks)
        };
        plan(with_join("settled")).validate().unwrap();
        assert_eq!(
            refused(with_join("all")),
            PlanError::OptionalNeverNotTaken {
                task: "search/a".into(),
                dependency: "fix".into()
            }
        );
    }

    #[test]
    fn named_inputs_cannot_shadow_values_in_the_enclosing_loop() {
        for alias in ["prev", "round"] {
            let tasks = json!([looping(json!([
                with(
                    command("producer", &[]),
                    json!({"emits":{"value":"integer"}})
                ),
                with(
                    decide(&[]),
                    json!({"inputs":{alias:{"task":"producer","field":"value"}}})
                )
            ]))]);
            let mut p = plan(tasks);
            p.version = 2;
            assert!(
                matches!(p.validate(), Err(PlanError::LoopInputCollision { other, .. }) if other == alias)
            );
        }
    }
}
