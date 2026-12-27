//! Rerunning a finished playbook run from a task (RFC-0002:C-PLAYBOOK-RERUN): which tasks run
//! again, which of the parent's results the rerun reuses, and the parent evidence that carries
//! them.
//!
//! A parent is a finished run's state directory: its session log, run start record, captured
//! files, and git memory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crucible_contract::path::{Component, Key, PathError, TaskPath};
use crucible_contract::session::SessionEvent;
use crucible_vcs::git_memory::TaskCommit;

use crate::plan::exec::Prior;
use crate::plan::files::CapturedFiles;
use crate::plan::git_memory::{self, GitMemoryError};
use crate::plan::ir::block::Section;
use crate::plan::ir::over::Over;
use crate::plan::ir::scope::{ListId, resolve_path};
use crate::plan::ir::{Isolation, Stage, Task, TaskKind, TaskName, ValidPlan};
use crate::plan::resume::{ResumeError, RunStart, settled_row};
use crucible_contract::session::TaskStatus;

pub use crate::plan::git_memory::{BLOCK_MEMORY_DIR, BlockMemory, GIT_MEMORY_DIR, worktree_name};

/// Where a rerun reads its parent from: a finished run's state directory, or that run's evidence
/// on the controller (`https://controller/api/evidence/runs/<id>`), fetched into a directory laid out the
/// same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentRef {
    Dir(PathBuf),
    Url(Box<url::Url>),
}

#[derive(Debug, thiserror::Error)]
#[error("--rerun-of {raw:?} is not a URL: {source}")]
pub struct BadParentUrl {
    raw: String,
    source: url::ParseError,
}

impl std::str::FromStr for ParentRef {
    type Err = BadParentUrl;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return url::Url::parse(raw)
                .map(|url| ParentRef::Url(Box::new(url)))
                .map_err(|source| BadParentUrl {
                    raw: raw.to_string(),
                    source,
                });
        }
        Ok(ParentRef::Dir(PathBuf::from(raw)))
    }
}

/// Each task's definition digest: the compiled task, the run's parameter values, and the
/// definition digests of its dependencies. Tasks read parameter values at run time (command,
/// evaluate and call tasks as an input, agent tasks as staged file parameters), so a result
/// computed with other values is not this task's.
pub fn definition_digests(plan: &ValidPlan) -> BTreeMap<TaskName, String> {
    digests(plan, true)
}

/// Digests as parents logged them before parameter values were part of a definition.
fn definitions_without_params(plan: &ValidPlan) -> BTreeMap<TaskName, String> {
    digests(plan, false)
}

fn digests(plan: &ValidPlan, with_params: bool) -> BTreeMap<TaskName, String> {
    let mut out: BTreeMap<TaskName, String> = BTreeMap::new();
    for task in plan.tasks_topo() {
        let deps = task.depends_on.iter().map(|dep| out.get(dep));
        let digest = digest(plan, task, with_params, deps);
        out.insert(task.name.clone(), digest);
    }
    out
}

fn block_header(task: &Task) -> Task {
    let mut header = task.clone();
    if let TaskKind::Block(ref mut block) = header.task {
        block.task.clear();
        block.catch.clear();
        block.ensure.clear();
    }
    header
}

pub fn nested_digests(plan: &ValidPlan) -> BTreeMap<String, String> {
    let placed = plan.walk();
    let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
    let mut out: BTreeMap<String, String> = definition_digests(plan)
        .into_iter()
        .map(|(name, digest)| (name.0, digest))
        .collect();
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for p in &placed {
        let parent_header = p
            .parent
            .as_deref()
            .and_then(|parent| headers.get(parent))
            .cloned();
        if p.task.block().is_some() {
            let header = block_header(p.task);
            let deps =
                std::iter::once(parent_header.as_ref()).chain(references(p.task).map(|dep| {
                    resolve_path(&every, p.parent.as_deref(), dep).and_then(|path| out.get(&path))
                }));
            headers.insert(p.path.clone(), digest(plan, &header, true, deps));
        }
        if p.parent.is_some() {
            let deps =
                std::iter::once(parent_header.as_ref()).chain(references(p.task).map(|dep| {
                    resolve_path(&every, p.parent.as_deref(), dep).and_then(|path| out.get(&path))
                }));
            out.insert(p.path.clone(), digest(plan, p.task, true, deps));
        }
    }
    out
}

/// The parameters `task` can read at run time: the ones it declares, or every parameter when it
/// is a runtime reader that declares none. A block covers what its body can read: the union of
/// its body's declarations, or every parameter while any body reader is undeclared. `None` is
/// every parameter.
fn read_params(plan: &ValidPlan, task: &Task) -> Option<BTreeSet<String>> {
    let reads = match &task.task {
        TaskKind::Command { .. } | TaskKind::Evaluate { .. } | TaskKind::Call { .. } => {
            task.params.clone()
        }
        _ if task.block().is_some() => {
            let mut union = BTreeSet::new();
            let mut all = false;
            for member in task.block()?.members() {
                match read_params(plan, member) {
                    Some(reads) => union.extend(reads),
                    None => {
                        all = true;
                        break;
                    }
                }
            }
            (!all).then_some(union)
        }
        _ => Some(BTreeSet::new()),
    };
    // A declared reader of parameters the plan does not bind reads nothing at run time.
    reads.map(|reads| {
        reads
            .into_iter()
            .filter(|name| plan.plan().params.contains_key(name))
            .collect()
    })
}

fn digest<'a>(
    plan: &ValidPlan,
    task: &Task,
    with_params: bool,
    deps: impl Iterator<Item = Option<&'a String>>,
) -> String {
    let params = &plan.plan().params;
    let mut bytes = serde_json::to_vec(task).unwrap_or_default();
    if with_params && !params.is_empty() {
        match read_params(plan, task) {
            None => {
                bytes.extend_from_slice(b"\nparams\n");
                bytes.extend_from_slice(&serde_json::to_vec(params).unwrap_or_default());
            }
            Some(reads) if !reads.is_empty() => {
                bytes.extend_from_slice(b"\nparams\n");
                for name in reads {
                    let value = plan
                        .plan()
                        .params
                        .get(&name)
                        .map(|value| value.json())
                        .unwrap_or(serde_json::Value::Null);
                    bytes.extend_from_slice(name.as_bytes());
                    bytes.push(b'=');
                    bytes.extend_from_slice(&serde_json::to_vec(&value).unwrap_or_default());
                    bytes.push(b'\n');
                }
            }
            Some(_) => {}
        }
    }
    for dep in deps {
        bytes.push(b'\n');
        bytes.extend_from_slice(dep.map(String::as_bytes).unwrap_or_default());
    }
    crucible_contract::artifact::content_digest(&bytes)
}

#[derive(Debug, thiserror::Error)]
pub enum RerunError {
    #[error("reading the parent run: {0}")]
    Parent(#[from] ResumeError),
    #[error("the parent run has not shut down, so it cannot be rerun")]
    NotFinished,
    #[error("--from names {0:?}, which is not a task of this playbook")]
    UnknownTask(String),
    #[error("--from names {name:?}: {source}")]
    BadPath { name: String, source: PathError },
    #[error(
        "--from names {name:?}, one instance or round of {node}; name {node}, which reruns as \
         one task"
    )]
    InstanceNamed { name: String, node: String },
    #[error("--from names {name:?}, inside a block that loops; name {block}, which reruns whole")]
    LoopingBlock { name: String, block: String },
    #[error(
        "--from names {name:?}, an instance of {block} the parent run did not open; it opened \
         {opened}"
    )]
    UnknownInstance {
        name: String,
        block: String,
        opened: String,
    },
    #[error(
        "{} changed since the parent run, in its definition or in the run's parameter values; \
         rerun from it, or launch with the parent's definition and parameters",
        .0.iter().map(|t| t.0.as_str()).collect::<Vec<_>>().join(", ")
    )]
    DefinitionsChanged(Vec<TaskName>),
    #[error("the parent run's {0} is missing")]
    MissingEvidence(String),
    #[error("{}: {source}", .path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{} is not a git memory index: {source}", .path.display())]
    BadIndex {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{} lists {id:?}, which is not an object id", .path.display())]
    BadObjectId { path: PathBuf, id: String },
}

impl From<GitMemoryError> for RerunError {
    fn from(error: GitMemoryError) -> Self {
        match error {
            GitMemoryError::Start(source) => RerunError::Parent(source),
            GitMemoryError::Missing(what) => RerunError::MissingEvidence(what),
            GitMemoryError::Read { path, source } => RerunError::Read { path, source },
            GitMemoryError::BadIndex { path, source } => RerunError::BadIndex { path, source },
            GitMemoryError::BadObjectId { path, id } => RerunError::BadObjectId { path, id },
        }
    }
}

/// A finished run, read from its session log.
#[derive(Debug)]
pub struct Parent {
    /// The run's id, credited on every row a rerun reuses from it.
    pub run: String,
    definitions: BTreeMap<TaskName, String>,
    nested: BTreeMap<String, String>,
    rows: Vec<SessionEvent>,
}

impl Parent {
    /// Read `run`'s session log, refusing one that has not shut down.
    pub fn from_log(run: &str, log: &str) -> Result<Self, RerunError> {
        let mut definitions = BTreeMap::new();
        let mut nested = BTreeMap::new();
        let mut rows = Vec::new();
        let mut shut_down = false;
        for event in log.lines().filter_map(crucible_contract::session::decode) {
            shut_down = false;
            match event {
                SessionEvent::PlanAdmitted {
                    ref tasks,
                    nested: ref logged,
                    ..
                } => {
                    definitions = tasks
                        .iter()
                        .map(|t| (TaskName(t.name.clone()), t.definition.clone()))
                        .collect();
                    nested = logged
                        .iter()
                        .map(|t| (t.name.clone(), t.definition.clone()))
                        .collect();
                }
                SessionEvent::TaskResult { .. } => rows.push(event),
                SessionEvent::Shutdown { .. } => shut_down = true,
                _ => {}
            }
        }
        if !shut_down {
            return Err(RerunError::NotFinished);
        }
        Ok(Parent {
            run: run.to_string(),
            definitions,
            nested,
            rows,
        })
    }

    /// The status the parent settled each row with, by the row's own name: the last one logged.
    fn statuses(&self) -> BTreeMap<String, TaskStatus> {
        self.rows
            .iter()
            .filter_map(|event| match event {
                SessionEvent::TaskResult { task, status, .. } => Some((task.clone(), *status)),
                _ => None,
            })
            .collect()
    }
}

fn captures(plan: &ValidPlan, row: &TaskName) -> bool {
    let is_block = |template: &str| {
        plan.by_template(template)
            .is_some_and(|t| t.block().is_some())
    };
    let Ok(path) = TaskPath::parse(row.as_str(), is_block) else {
        return false;
    };
    let Some(task) = plan.by_template(&path.template().to_string()) else {
        return false;
    };
    let instance = path.last().key.is_some();
    task.block().is_none() && !task.emits_files.is_empty() && task.over.is_some() == instance
}

fn root_of(path: &str) -> TaskName {
    match TaskPath::parse(path, |_| true) {
        Ok(path) => TaskName(
            path.components()
                .next()
                .map_or_else(String::new, |c| c.name.clone()),
        ),
        Err(_) => TaskName(path.to_owned()).node(),
    }
}

fn is_block(plan: &ValidPlan) -> impl Fn(&str) -> bool + '_ {
    move |template: &str| {
        plan.by_template(template)
            .is_some_and(|t| t.block().is_some())
    }
}

/// Every task a block task reads: its declared dependencies, its fan-out's producer, its keyed
/// producers, and the tasks its `when` routes on. A reference the plan does not declare is a
/// dependency all the same: rerunning it invalidates every reader.
fn references(t: &Task) -> impl Iterator<Item = &TaskName> + '_ {
    t.depends_on
        .iter()
        .chain(t.over.as_ref().and_then(Over::reference).map(|r| &r.task))
        .chain(t.keyed.iter().map(|r| &r.task))
        .chain(
            t.when
                .iter()
                .flat_map(|when| when.leaves())
                .filter_map(|leaf| leaf.task()),
        )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Hop {
    name: TaskName,
    instance: Option<String>,
}

/// One `--from` name: a main-graph task, or a path into a block's body at any non-looping depth.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Selection {
    hops: Vec<Hop>,
}

impl Selection {
    fn main_task(&self) -> Option<&TaskName> {
        (self.hops.len() == 1 && self.hops[0].instance.is_none()).then_some(&self.hops[0].name)
    }

    fn root(&self) -> &TaskName {
        &self.hops[0].name
    }
}

fn held(status: Option<&TaskStatus>) -> bool {
    matches!(status, Some(TaskStatus::Pass | TaskStatus::NotTaken))
}

fn selection(plan: &ValidPlan, parent: &Parent, name: &TaskName) -> Result<Selection, RerunError> {
    if plan.get(name).is_some() {
        return Ok(Selection {
            hops: vec![Hop {
                name: name.clone(),
                instance: None,
            }],
        });
    }
    let path =
        TaskPath::parse(name.as_str(), is_block(plan)).map_err(|source| RerunError::BadPath {
            name: name.0.clone(),
            source,
        })?;
    let components: Vec<Component> = path.components().cloned().collect();
    let mut hops = Vec::with_capacity(components.len());
    let mut template_prefix: Option<String> = None;
    for (i, c) in components.iter().enumerate() {
        let is_last = i + 1 == components.len();
        let template = match &template_prefix {
            None => c.name.clone(),
            Some(prefix) => format!("{prefix}/{}", c.name),
        };
        let Some(task) = plan.by_template(&template) else {
            return Err(RerunError::UnknownTask(name.0.clone()));
        };
        if i == 0 && task.stage != Stage::Iteration {
            return Err(RerunError::UnknownTask(name.0.clone()));
        }
        match task.block() {
            None => {
                if !is_last || c.key.is_some() {
                    return Err(RerunError::InstanceNamed {
                        name: name.0.clone(),
                        node: template,
                    });
                }
                hops.push(Hop {
                    name: TaskName(c.name.clone()),
                    instance: None,
                });
            }
            Some(blockdef) => {
                if blockdef.looping.is_some() {
                    if !is_last || c.key.is_some() {
                        return Err(RerunError::LoopingBlock {
                            name: name.0.clone(),
                            block: template,
                        });
                    }
                    hops.push(Hop {
                        name: TaskName(c.name.clone()),
                        instance: None,
                    });
                } else {
                    let instance = match &c.key {
                        None => None,
                        Some(Key::Item(key)) => Some(key.clone()),
                        Some(Key::Round(_)) => {
                            return Err(RerunError::LoopingBlock {
                                name: name.0.clone(),
                                block: template,
                            });
                        }
                    };
                    hops.push(Hop {
                        name: TaskName(c.name.clone()),
                        instance,
                    });
                }
            }
        }
        template_prefix = Some(template);
    }

    let check_len = if hops.last().is_some_and(|h| h.instance.is_some()) {
        hops.len()
    } else {
        hops.len().saturating_sub(1)
    };
    if check_len > 0 {
        for depth in 1..=check_len {
            let prefix_hops = &hops[..depth];
            let need_opened = depth < hops.len() || prefix_hops[depth - 1].instance.is_some();
            if need_opened && !opened_path(parent, plan, prefix_hops, depth < hops.len()) {
                return Err(unknown_instance_at(name, prefix_hops, parent, plan));
            }
        }
    }
    Ok(Selection { hops })
}

fn component_matches_hop(comp: &Component, hop: &Hop) -> bool {
    comp.name == hop.name.0
        && hop
            .instance
            .as_deref()
            .is_none_or(|key| matches!(&comp.key, Some(Key::Item(opened)) if opened == key))
}

fn opened_path(parent: &Parent, plan: &ValidPlan, hops: &[Hop], has_child: bool) -> bool {
    parent.rows.iter().any(|event| {
        let SessionEvent::TaskResult { task, .. } = event else {
            return false;
        };
        let Ok(path) = TaskPath::parse(task, is_block(plan)) else {
            return false;
        };
        let comps: Vec<&Component> = path.components().collect();
        if comps.len() < hops.len() {
            return false;
        }
        if !hops
            .iter()
            .enumerate()
            .all(|(i, hop)| component_matches_hop(comps[i], hop))
        {
            return false;
        }
        if has_child {
            comps.len() > hops.len() || comps[hops.len() - 1].key.is_some()
        } else {
            true
        }
    })
}

fn unknown_instance_at(
    name: &TaskName,
    hops: &[Hop],
    parent: &Parent,
    plan: &ValidPlan,
) -> RerunError {
    let depth = hops.len() - 1;
    let block = hops
        .iter()
        .enumerate()
        .map(|(i, h)| match (&h.instance, i == depth) {
            (Some(k), false) => format!("{}[{k}]", h.name.0),
            _ => h.name.0.clone(),
        })
        .collect::<Vec<_>>()
        .join("/");
    let mut opened: BTreeSet<String> = BTreeSet::new();
    for event in &parent.rows {
        let SessionEvent::TaskResult { task, .. } = event else {
            continue;
        };
        let Ok(path) = TaskPath::parse(task, is_block(plan)) else {
            continue;
        };
        let comps: Vec<&Component> = path.components().collect();
        if comps.len() <= depth {
            continue;
        }
        if !hops[..depth]
            .iter()
            .enumerate()
            .all(|(i, hop)| component_matches_hop(comps[i], hop))
        {
            continue;
        }
        let here = comps[depth];
        if here.name == hops[depth].name.0 && (here.key.is_some() || comps.len() > depth + 1) {
            let label = comps[..=depth]
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join("/");
            opened.insert(label);
        }
    }
    RerunError::UnknownInstance {
        name: name.0.clone(),
        block,
        opened: if opened.is_empty() {
            "no instance of it".to_owned()
        } else {
            opened.into_iter().collect::<Vec<_>>().join(", ")
        },
    }
}

/// What reruns inside one non-looping block at any nesting depth, instance by instance.
struct PartialBlock<'a> {
    plan: &'a ValidPlan,
    template: String,
    name: TaskName,
    worktree: bool,
    body: BTreeMap<TaskName, Section>,
    instances: BTreeMap<Option<String>, PartialInstance<'a>>,
}

/// One instance of a partially reused block: its run prefix, settled statuses, rerunning members,
/// and any nested partially reused blocks.
struct PartialInstance<'a> {
    prefix: String,
    statuses: BTreeMap<TaskName, TaskStatus>,
    rerun: BTreeSet<TaskName>,
    nested: BTreeMap<TaskName, PartialBlock<'a>>,
    reuses_own_worktree: bool,
}

impl<'a> PartialBlock<'a> {
    fn of(
        plan: &'a ValidPlan,
        parent: &Parent,
        enclosing_prefix: &str,
        template: &str,
        task: &'a Task,
        outer_rerun: &BTreeSet<String>,
        selections: &[&[Hop]],
    ) -> Option<PartialBlock<'a>> {
        let blockdef = task.block()?;
        if blockdef.looping.is_some() {
            return None;
        }
        let placed = plan.walk();
        let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
        let enclosing_template = template.rsplit_once('/').map(|(parent, _)| parent);
        let outer = |dep: &TaskName| {
            resolve_path(&every, enclosing_template, dep)
                .is_none_or(|path| outer_rerun.contains(&path))
        };
        if references(task).any(outer) {
            return None;
        }
        let mut body: BTreeMap<TaskName, Section> = BTreeMap::new();
        for (section, _) in blockdef.lists() {
            let list = ListId::Block {
                path: template.to_owned(),
                section,
            };
            for t in plan.topo_of(&list) {
                body.insert(t.name.clone(), section);
            }
        }
        let mut grouped: BTreeMap<Option<String>, Vec<&SessionEvent>> = BTreeMap::new();
        for event in &parent.rows {
            let SessionEvent::TaskResult { task: row_name, .. } = event else {
                continue;
            };
            let Some(rest) = row_name.strip_prefix(enclosing_prefix) else {
                continue;
            };
            let scoped_here = |sub: &str| {
                let full = match enclosing_template {
                    Some(parent) => format!("{parent}/{sub}"),
                    None => sub.to_owned(),
                };
                plan.by_template(&full).is_some_and(|t| t.block().is_some())
            };
            let Ok(path) = TaskPath::parse(rest, scoped_here) else {
                continue;
            };
            let mut comps = path.components();
            let Some(first) = comps.next() else {
                continue;
            };
            if first.name != task.name.0 {
                continue;
            }
            if first.key.is_none() && comps.next().is_none() {
                continue;
            }
            let key = match &first.key {
                Some(Key::Item(key)) => Some(key.clone()),
                _ => None,
            };
            grouped.entry(key).or_default().push(event);
        }
        let scoped = |sub: &str| {
            plan.by_template(&format!("{template}/{sub}"))
                .is_some_and(|t| t.block().is_some())
        };
        let mut instances = BTreeMap::new();
        for (key, events) in grouped {
            let instance_name = match &key {
                Some(key) => format!("{enclosing_prefix}{}[{key}]", task.name.0),
                None => format!("{enclosing_prefix}{}", task.name.0),
            };
            let prefix = format!("{instance_name}/");
            let mut statuses: BTreeMap<TaskName, TaskStatus> = BTreeMap::new();
            for event in &events {
                let SessionEvent::TaskResult {
                    task: row_name,
                    status,
                    ..
                } = event
                else {
                    continue;
                };
                let Some(local) = row_name.strip_prefix(&prefix) else {
                    continue;
                };
                let Ok(path) = TaskPath::parse(local, scoped) else {
                    continue;
                };
                let mut components = path.components();
                let Some(head) = components.next() else {
                    continue;
                };
                if components.next().is_some() || head.key.is_some() {
                    continue;
                }
                statuses.insert(TaskName(head.name.clone()), *status);
            }
            let mut rerun: BTreeSet<TaskName> = body
                .iter()
                .filter(|(name, section)| {
                    let member_template = format!("{template}/{}", name.0);
                    let known = parent.nested.contains_key(&member_template);
                    match section {
                        Section::Task | Section::Ensure => !held(statuses.get(*name)) || !known,
                        Section::Catch => {
                            statuses.contains_key(*name) && !held(statuses.get(*name))
                        }
                    }
                })
                .map(|(name, _)| name.clone())
                .collect();
            let mut forced_members: BTreeSet<TaskName> = BTreeSet::new();
            let mut deeper_selections: Vec<&[Hop]> = Vec::new();
            for hops in selections {
                let Some(first) = hops.first() else {
                    continue;
                };
                if first.name != task.name
                    || first
                        .instance
                        .as_deref()
                        .is_some_and(|want| Some(want) != key.as_deref())
                {
                    continue;
                }
                let rest = &hops[1..];
                if rest.is_empty() {
                    rerun.extend(body.keys().cloned());
                    forced_members.extend(body.keys().cloned());
                } else if rest.len() == 1 && rest[0].instance.is_none() {
                    rerun.insert(rest[0].name.clone());
                    forced_members.insert(rest[0].name.clone());
                } else {
                    rerun.insert(rest[0].name.clone());
                    deeper_selections.push(rest);
                }
            }
            let member = |name: &TaskName| plan.by_template(&format!("{template}/{}", name.0));
            let local = |dep: &TaskName| {
                resolve_path(&every, Some(template), dep).and_then(|path| {
                    path.strip_prefix(&format!("{template}/"))
                        .map(str::to_owned)
                })
            };
            loop {
                let before = rerun.len();
                for name in body.keys() {
                    let Some(t) = member(name) else { continue };
                    let rerun_dep = references(t)
                        .filter_map(&local)
                        .any(|dep| rerun.contains(&TaskName(dep)));
                    if rerun_dep {
                        rerun.insert(name.clone());
                    }
                }
                for section in [Section::Task, Section::Catch, Section::Ensure] {
                    for l in plan.revise_loops_in(&ListId::Block {
                        path: template.to_owned(),
                        section,
                    }) {
                        if l.body.iter().any(|t| rerun.contains(&t.name)) {
                            rerun.extend(l.body.iter().map(|t| t.name.clone()));
                        }
                    }
                }
                if rerun.len() == before {
                    break;
                }
            }
            if body
                .iter()
                .any(|(name, section)| *section == Section::Task && rerun.contains(name))
            {
                rerun.extend(
                    body.keys()
                        .filter(|name| body[name] != Section::Task)
                        .cloned(),
                );
            } else if body
                .iter()
                .any(|(name, section)| *section == Section::Catch && rerun.contains(name))
            {
                rerun.extend(
                    body.keys()
                        .filter(|name| body[name] == Section::Ensure)
                        .cloned(),
                );
            }
            let mut child_outer_rerun = outer_rerun.clone();
            for name in &rerun {
                child_outer_rerun.insert(format!("{template}/{}", name.0));
            }
            let mut nested = BTreeMap::new();
            for name in &rerun {
                if forced_members.contains(name) {
                    continue;
                }
                let member_template = format!("{template}/{}", name.0);
                let Some(member_task) = plan.by_template(&member_template) else {
                    continue;
                };
                if member_task.block().is_none() {
                    continue;
                }
                if let Some(child) = PartialBlock::of(
                    plan,
                    parent,
                    &prefix,
                    &member_template,
                    member_task,
                    &child_outer_rerun,
                    &deeper_selections,
                ) {
                    nested.insert(name.clone(), child);
                }
            }
            let reuses_own_worktree = body.keys().any(|name| {
                let Some(member_task) = member(name) else {
                    return false;
                };
                if member_task.isolation == Some(Isolation::Block) {
                    return false;
                }
                if !rerun.contains(name) {
                    statuses.contains_key(name)
                } else {
                    nested
                        .get(name)
                        .is_some_and(PartialBlock::reuses_enclosing_worktree)
                }
            });
            instances.insert(
                key,
                PartialInstance {
                    prefix,
                    statuses,
                    rerun,
                    nested,
                    reuses_own_worktree,
                },
            );
        }
        Some(PartialBlock {
            plan,
            template: template.to_owned(),
            name: task.name.clone(),
            worktree: task.isolation == Some(Isolation::Block),
            body,
            instances,
        })
    }

    fn reuses_enclosing_worktree(&self) -> bool {
        if self.worktree {
            return false;
        }
        self.instances
            .values()
            .any(|instance| instance.reuses_own_worktree)
    }

    fn collect_reused_templates(&self, reused: &mut BTreeSet<String>) {
        for instance in self.instances.values() {
            for name in self.body.keys() {
                if !instance.rerun.contains(name) && instance.statuses.contains_key(name) {
                    reused.insert(format!("{}/{}", self.template, name.0));
                } else if let Some(child) = instance.nested.get(name) {
                    child.collect_reused_templates(reused);
                }
            }
        }
    }

    fn seeds(&self, task: &str) -> bool {
        let Ok(path) = TaskPath::parse(task, is_block(self.plan)) else {
            return false;
        };
        let components: Vec<&Component> = path.components().collect();
        self.seeds_components(&components)
    }

    fn seeds_components(&self, components: &[&Component]) -> bool {
        let Some(first) = components.first() else {
            return false;
        };
        if first.name != self.name.0 {
            return false;
        }
        let key = first.key.as_ref().map(|key| match key {
            Key::Item(key) => key.clone(),
            Key::Round(_) => String::new(),
        });
        let Some(instance) = self.instances.get(&key) else {
            return false;
        };
        let Some(head) = components.get(1) else {
            return first.key.is_some() && instance.rerun.is_empty();
        };
        let head = TaskName(head.name.clone());
        if !self.body.contains_key(&head) {
            return false;
        }
        if instance.rerun.is_empty() || !instance.rerun.contains(&head) {
            return true;
        }
        instance
            .nested
            .get(&head)
            .is_some_and(|child| child.seeds_components(&components[1..]))
    }

    fn collect_rerun_and_worktrees(
        &self,
        again: &mut BTreeSet<TaskName>,
        worktrees: &mut BTreeSet<TaskName>,
    ) {
        for instance in self.instances.values() {
            if instance.rerun.is_empty() {
                continue;
            }
            let exec_name = TaskName(instance.prefix.trim_end_matches('/').to_owned());
            again.insert(exec_name.clone());
            if self.worktree && instance.reuses_own_worktree {
                worktrees.insert(exec_name);
            }
            for name in &instance.rerun {
                again.insert(TaskName(format!("{}{}", instance.prefix, name.0)));
                if let Some(child) = instance.nested.get(name) {
                    child.collect_rerun_and_worktrees(again, worktrees);
                }
            }
        }
    }
}

/// A finished run's state directory: its session log, captured files, and git memory, which
/// carries the record of where the run started.
#[derive(Debug)]
pub struct ParentDir {
    pub dir: PathBuf,
    pub start: RunStart,
    pub parent: Parent,
}

impl ParentDir {
    pub fn read(dir: &Path) -> Result<Self, RerunError> {
        let memory = dir.join(GIT_MEMORY_DIR);
        if !memory.is_dir() {
            return Err(RerunError::MissingEvidence("git memory".to_string()));
        }
        let start = RunStart::read(&memory)?;
        let path = dir.join("session.jsonl");
        let log = std::fs::read_to_string(&path).map_err(|source| match source.kind() {
            std::io::ErrorKind::NotFound => RerunError::MissingEvidence("session log".to_string()),
            _ => RerunError::Read { path, source },
        })?;
        let parent = Parent::from_log(&start.run, &log)?;
        Ok(ParentDir {
            dir: dir.to_path_buf(),
            start,
            parent,
        })
    }

    /// The parent's captured set for `task`, when it captured one.
    fn captured(&self, task: &TaskName) -> PathBuf {
        CapturedFiles::new(&self.dir).dir(task)
    }
}

/// What a rerun reuses and what it dispatches again.
#[derive(Debug)]
pub struct Rerun {
    /// The reused rows, terminal before anything dispatches.
    pub prior: Prior,
    /// Every row the parent settled that the rerun reuses: main-graph tasks, block instances,
    /// and the tasks inside them.
    pub reused: BTreeSet<TaskName>,
    /// What dispatches again: main-graph tasks, and the tasks inside a partially rerun block,
    /// by the names they run under.
    pub rerun: BTreeSet<TaskName>,
    /// The block instances the rerun re-enters inside a worktree, by their run names.
    pub worktrees: BTreeSet<TaskName>,
}

/// What a rerun rebuilds its workspace from: the parent's reused commits, the blobs its
/// partial clone fetched, and the memory of the block worktrees it re-enters or carries forward.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// The reused rows' commits, in the order the parent made them.
    pub commits: Vec<TaskCommit>,
    /// The blobs the parent's partial clone fetched, by id.
    pub fetched: Vec<String>,
    /// The block worktrees a rerun re-enters, by worktree name.
    pub blocks: BTreeMap<String, BlockMemory>,
    pub carried_blocks: BTreeMap<String, BlockMemory>,
}

impl Rerun {
    /// What the rerun rebuilds the parent's work from, once the parent's captured sets are
    /// known to be there: the reused rows' commits, and the memory of the block worktrees it
    /// re-enters. A worktree the parent kept no memory of refuses its instance's reuse: the
    /// rerun cannot rebuild what it ran on.
    pub fn evidence(&self, plan: &ValidPlan, parent: &ParentDir) -> Result<Evidence, RerunError> {
        for name in &self.reused {
            let declares = plan
                .get(name)
                .is_some_and(|t| !t.emits_files.is_empty() && t.over.is_none());
            if declares && !parent.captured(name).is_dir() {
                return Err(RerunError::MissingEvidence(format!(
                    "captured files of {name}"
                )));
            }
        }
        for (row, r) in &self.prior.results {
            let root = root_of(row.as_str());
            let inside = plan.get(&root).is_some_and(|t| t.block().is_some())
                && r.status == TaskStatus::Pass;
            if inside && captures(plan, row) && !parent.captured(row).is_dir() {
                return Err(RerunError::MissingEvidence(format!(
                    "captured files of {row}"
                )));
            }
        }
        let memories = read_block_memory(&parent.dir)?;
        let mut blocks = BTreeMap::new();
        for key in &self.worktrees {
            let name = worktree_name(key.as_str());
            let memory = memories.get(&name).ok_or_else(|| {
                RerunError::MissingEvidence(format!("git memory of {key}'s worktree"))
            })?;
            blocks.insert(
                name,
                BlockMemory {
                    commits: memory
                        .commits
                        .iter()
                        .filter(|c| self.prior.results.contains_key(&TaskName(c.task.clone())))
                        .cloned()
                        .collect(),
                    fetched: memory.fetched.clone(),
                },
            );
        }
        let worktree_templates: BTreeSet<String> = plan
            .walk()
            .into_iter()
            .filter(|p| p.task.isolation == Some(Isolation::Block))
            .map(|p| p.path)
            .collect();
        let mut carried_blocks = BTreeMap::new();
        if !worktree_templates.is_empty() && !memories.is_empty() {
            for row in self.prior.results.keys() {
                if self.worktrees.contains(row) {
                    continue;
                }
                let Ok(path) = TaskPath::parse(row.as_str(), is_block(plan)) else {
                    continue;
                };
                if worktree_templates.contains(&path.template().to_string()) {
                    let name = worktree_name(row.as_str());
                    if let Some(memory) = memories.get(&name) {
                        carried_blocks.entry(name).or_insert_with(|| memory.clone());
                    }
                }
            }
        }
        Ok(Evidence {
            commits: read_git_memory(&parent.dir)?
                .into_iter()
                .filter(|c| {
                    self.prior.results.contains_key(&TaskName(c.task.clone()))
                        || self.reused.contains(&root_of(&c.task))
                })
                .collect(),
            fetched: read_fetched_blobs(&parent.dir)?,
            blocks,
            carried_blocks,
        })
    }

    /// Copy the reused rows' captured sets from the parent into `state`, as the parent left them.
    pub fn restore_captured(&self, parent: &ParentDir, state: &Path) -> std::io::Result<()> {
        for name in &self.prior.order {
            let from = parent.captured(name);
            if !from.is_dir() {
                continue;
            }
            let to = CapturedFiles::new(state).dir(name);
            let _ = std::fs::remove_dir_all(&to);
            copy_tree(&from, &to)?;
        }
        Ok(())
    }
}

/// Captured sets hold regular files only: the engine publishes them with `fs::copy`.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Decide what a rerun of `parent` from `from` reuses, refusing a reuse whose task changed.
pub fn plan(plan: &ValidPlan, parent: &Parent, from: &[TaskName]) -> Result<Rerun, RerunError> {
    let main: Vec<&TaskName> = plan
        .tasks_topo()
        .filter(|t| t.stage == Stage::Iteration)
        .map(|t| &t.name)
        .collect();
    let selections = from
        .iter()
        .map(|name| selection(plan, parent, name))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(unknown) = selections.iter().find_map(|s| {
        s.main_task()
            .filter(|name| !main.contains(name))
            .map(|name| name.0.clone())
    }) {
        return Err(RerunError::UnknownTask(unknown));
    }
    let statuses = parent.statuses();
    let passed = |name: &TaskName| {
        statuses
            .get(&name.0)
            .is_some_and(|s| *s == TaskStatus::Pass)
    };
    let mut rerun: BTreeSet<TaskName> = selections.iter().map(|s| s.root().clone()).collect();
    rerun.extend(
        main.iter()
            .filter(|name| !passed(name) || !parent.definitions.contains_key(*name))
            .map(|name| (*name).clone()),
    );
    let loops = plan.revise_loops();
    loop {
        let before = rerun.len();
        for task in plan.tasks_topo() {
            let observes = |task: &Task| {
                matches!(
                    task.inputs,
                    crate::plan::ir::inputs::InputDelivery::Observed(_)
                )
            };
            if observes(task)
                || task.block().is_some_and(|b| b.task.iter().any(observes))
                || task.depends_on.iter().any(|dep| rerun.contains(dep))
            {
                rerun.insert(task.name.clone());
            }
        }
        for revise in &loops {
            if revise.body.iter().any(|t| rerun.contains(&t.name)) {
                rerun.extend(revise.body.iter().map(|t| t.name.clone()));
            }
        }
        if rerun.len() == before {
            break;
        }
    }
    let (rerun_main, reused_main): (BTreeSet<TaskName>, BTreeSet<TaskName>) = main
        .into_iter()
        .cloned()
        .partition(|name| rerun.contains(name));

    let now = definition_digests(plan);
    let legacy = definitions_without_params(plan);
    let mut changed: Vec<TaskName> = reused_main
        .iter()
        .filter(|name| {
            let logged = parent.definitions.get(*name);
            logged != now.get(*name) && logged != legacy.get(*name)
        })
        .cloned()
        .collect();

    let mut partial: BTreeMap<TaskName, PartialBlock> = BTreeMap::new();
    let forced: BTreeSet<&TaskName> = selections.iter().filter_map(Selection::main_task).collect();
    let outer_rerun: BTreeSet<String> = rerun_main.iter().map(|n| n.0.clone()).collect();
    let selection_slices: Vec<&[Hop]> = selections.iter().map(|s| s.hops.as_slice()).collect();
    for block in rerun_main
        .iter()
        .filter(|name| plan.get(name).is_some_and(|t| t.block().is_some()))
    {
        if forced.contains(block) {
            continue;
        }
        let Some(task) = plan.get(block) else {
            continue;
        };
        if let Some(built) = PartialBlock::of(
            plan,
            parent,
            "",
            &block.0,
            task,
            &outer_rerun,
            &selection_slices,
        ) {
            partial.insert(block.clone(), built);
        }
    }
    if !partial.is_empty() {
        let nested = nested_digests(plan);
        let mut templates = BTreeSet::new();
        for built in partial.values() {
            built.collect_reused_templates(&mut templates);
        }
        changed.extend(
            templates
                .into_iter()
                .filter(|template| nested.get(template) != parent.nested.get(template))
                .map(TaskName),
        );
    }
    if !changed.is_empty() {
        return Err(RerunError::DefinitionsChanged(changed));
    }

    let mut prior = Prior {
        blocks: crate::plan::exec::blocks_of(plan),
        ..Prior::default()
    };
    for event in &parent.rows {
        let SessionEvent::TaskResult { task, .. } = event else {
            continue;
        };
        if !reused_main.contains(&root_of(task)) {
            let Some(built) = partial.get(&root_of(task)) else {
                continue;
            };
            if !built.seeds(task) {
                continue;
            }
        }
        let Some(row) = settled_row(plan, event.clone())? else {
            continue;
        };
        prior.reused.insert(
            row.name.clone(),
            row.reused_from.unwrap_or_else(|| parent.run.clone()),
        );
        if prior.results.insert(row.name.clone(), row.result).is_none() {
            prior.order.push(row.name);
        }
    }

    let mut reused = reused_main.clone();
    for name in prior.results.keys() {
        if selection(plan, parent, name).is_ok() {
            reused.insert(name.clone());
        }
    }
    let mut again = rerun_main.clone();
    let mut worktrees = BTreeSet::new();
    for block in partial.values() {
        block.collect_rerun_and_worktrees(&mut again, &mut worktrees);
    }
    prior.worktrees = worktrees.clone();
    Ok(Rerun {
        prior,
        reused,
        rerun: again,
        worktrees,
    })
}

pub fn read_block_staging(state: &Path) -> Result<BTreeMap<String, BlockMemory>, RerunError> {
    git_memory::read_block_staging(state).map_err(Into::into)
}

pub fn write_git_memory(
    state: &Path,
    start: &RunStart,
    commits: &[TaskCommit],
    fetched: &[String],
) -> Result<(), RerunError> {
    git_memory::write_git_memory(state, start, commits, fetched).map_err(Into::into)
}

pub fn write_block_memory(
    state: &Path,
    blocks: &BTreeMap<String, BlockMemory>,
) -> Result<(), RerunError> {
    git_memory::write_block_memory(state, blocks).map_err(Into::into)
}

pub fn append_git_memory(
    state: &Path,
    tasks: &mut Vec<String>,
    commit: &TaskCommit,
) -> Result<(), RerunError> {
    git_memory::append_git_memory(state, tasks, commit).map_err(Into::into)
}

pub fn write_fetched_blobs(state: &Path, fetched: &[String]) -> Result<(), RerunError> {
    git_memory::write_fetched_blobs(state, fetched).map_err(Into::into)
}

pub fn read_git_memory(state: &Path) -> Result<Vec<TaskCommit>, RerunError> {
    git_memory::read_git_memory(state).map_err(Into::into)
}

pub fn read_block_memory(state: &Path) -> Result<BTreeMap<String, BlockMemory>, RerunError> {
    git_memory::read_block_memory(state).map_err(Into::into)
}

pub fn read_fetched_blobs(state: &Path) -> Result<Vec<String>, RerunError> {
    git_memory::read_fetched_blobs(state).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::{Plan, TaskName, ValidPlan};
    use crate::plan::rerun::{
        BlockMemory, GIT_MEMORY_DIR, ParentDir, ParentRef, RerunError, definition_digests, plan,
        read_fetched_blobs, read_git_memory, write_block_memory, write_git_memory,
    };
    use crate::plan::resume::RunStart;
    use crucible_contract::session::TaskStatus;
    use crucible_vcs::git_memory::TaskCommit;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tempdir() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "rerun-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    const GRAPH: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [[task]]
        name = "discover"
        kind = "command"
        command = "true"
        [[task]]
        name = "fix"
        kind = "command"
        command = "edit"
        depends_on = ["discover"]
        [[task]]
        name = "test"
        kind = "command"
        command = "check"
        depends_on = ["fix"]
        [[task]]
        name = "report"
        kind = "command"
        command = "true"
        depends_on = ["test"]
        [[task]]
        name = "lint"
        kind = "command"
        command = "true"
        depends_on = ["discover"]
        [[task]]
        name = "author"
        kind = "command"
        command = "true"
        depends_on = ["discover"]
        [[task]]
        name = "repro"
        kind = "command"
        command = "true"
        depends_on = ["author"]
        revise = { task = "author", max_rounds = 2 }
        [[task]]
        name = "notify"
        kind = "command"
        command = "true"
        stage = "epilogue"
    "#;

    fn compile(src: &str) -> ValidPlan {
        Plan::from_toml_str(src).unwrap().validate().unwrap()
    }

    fn names(list: &[&str]) -> Vec<TaskName> {
        list.iter().map(|n| TaskName((*n).to_string())).collect()
    }

    fn admitted(plan: &ValidPlan) -> String {
        crucible_contract::session::encode(&crate::plan::admitted::plan_admitted(plan, None))
    }

    fn row(task: &str, status: &str, cost: f64) -> String {
        serde_json::json!({
            "v": 1, "kind": "task_result", "task": task, "status": status, "attempts": 1,
            "cost_usd": cost,
        })
        .to_string()
    }

    const SHUTDOWN: &str = r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"done"}"#;

    /// A finished parent of `plan` that settled `rows`, with git memory `commits`.
    fn parent_dir(plan: &ValidPlan, rows: &[String], commits: &[(&str, &str)]) -> Dir {
        let dir = tempdir();
        let mut log = vec![admitted(plan)];
        log.extend(rows.iter().cloned());
        log.push(SHUTDOWN.to_string());
        std::fs::write(dir.0.join("session.jsonl"), log.join("\n")).unwrap();
        let commits: Vec<TaskCommit> = commits
            .iter()
            .map(|(task, patch)| TaskCommit {
                task: (*task).to_string(),
                patch: patch.as_bytes().to_vec(),
            })
            .collect();
        write_git_memory(&dir.0, &start(plan), &commits, &[]).unwrap();
        dir
    }

    fn start(plan: &ValidPlan) -> RunStart {
        RunStart::begin("parent-run", "abc".into(), "tree".into(), plan, None)
    }

    fn read(dir: &Dir) -> ParentDir {
        ParentDir::read(&dir.0).unwrap()
    }

    fn settled_all_but_test() -> Vec<String> {
        vec![
            row("discover", "pass", 0.1),
            row("fix", "pass", 1.0),
            row("lint", "pass", 0.2),
            row("author", "pass", 0.3),
            row("repro", "pass", 0.4),
            row("test", "fail", 0.5),
            row("report", "blocked", 0.0),
            row("notify", "pass", 0.0),
        ]
    }

    const BLOCKS: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [[task]]
        name = "discover"
        kind = "command"
        command = "true"
        emits = ["targets"]
        [[task]]
        name = "search"
        kind = "block"
        depends_on = ["discover"]
        over = { task = "discover", field = "targets" }
        [[task.task]]
        name = "scan"
        kind = "command"
        command = "true"
        [[task.task]]
        name = "grade"
        kind = "command"
        command = "check"
        depends_on = ["scan"]
        [[task.task]]
        name = "wrap"
        kind = "command"
        command = "true"
        depends_on = ["grade"]
        [[task.ensure]]
        name = "report"
        kind = "command"
        command = "true"
        [[task]]
        name = "finish"
        kind = "command"
        command = "true"
        depends_on = ["search"]
    "#;

    /// A parent of BLOCKS whose instance "a" passed whole and whose instance "b" failed at
    /// grade, short-circuiting the run before finish.
    fn block_rows() -> Vec<String> {
        vec![
            row("discover", "pass", 0.1),
            row("search[a]/scan", "pass", 0.2),
            row("search[a]/grade", "pass", 0.3),
            row("search[a]/wrap", "pass", 0.4),
            row("search[a]/report", "pass", 0.5),
            row("search[a]", "pass", 1.4),
            row("search[b]/scan", "pass", 0.2),
            row("search[b]/grade", "fail", 0.3),
            row("search[b]/wrap", "blocked", 0.0),
            row("search[b]/report", "pass", 0.1),
            row("search[b]", "fail", 0.6),
            row("search", "fail", 2.0),
            row("finish", "blocked", 0.0),
        ]
    }

    /// A parent of BLOCKS where every instance passed.
    fn passed_block_rows() -> Vec<String> {
        vec![
            row("discover", "pass", 0.1),
            row("search[a]/scan", "pass", 0.2),
            row("search[a]/grade", "pass", 0.3),
            row("search[a]/wrap", "pass", 0.4),
            row("search[a]/report", "pass", 0.5),
            row("search[a]", "pass", 1.4),
            row("search[b]/scan", "pass", 0.2),
            row("search[b]/grade", "pass", 0.3),
            row("search[b]/wrap", "pass", 0.4),
            row("search[b]/report", "pass", 0.5),
            row("search[b]", "pass", 1.4),
            row("search", "pass", 2.8),
            row("finish", "pass", 0.1),
        ]
    }

    fn block_commits() -> Vec<(&'static str, &'static str)> {
        vec![
            ("discover", "discover.patch"),
            ("search[a]/scan", "scan-a.patch"),
            ("search[a]/grade", "grade-a.patch"),
            ("search[a]/wrap", "wrap-a.patch"),
            ("search[a]/report", "report-a.patch"),
            ("search[b]/scan", "scan-b.patch"),
            ("search[b]/grade", "grade-b.patch"),
            ("search[b]/wrap", "wrap-b.patch"),
            ("search[b]/report", "report-b.patch"),
        ]
    }

    const PLAIN: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [[task]]
        name = "search"
        kind = "block"
        [[task.task]]
        name = "scan"
        kind = "command"
        command = "true"
        [[task.task]]
        name = "grade"
        kind = "command"
        command = "check"
        depends_on = ["scan"]
    "#;

    const WORKTREES: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [[task]]
        name = "discover"
        kind = "command"
        command = "true"
        emits = ["targets"]
        [[task]]
        name = "search"
        kind = "block"
        depends_on = ["discover"]
        over = { task = "discover", field = "targets" }
        isolation = "block"
        [[task.task]]
        name = "scan"
        kind = "command"
        command = "true"
        [[task.task]]
        name = "grade"
        kind = "command"
        command = "check"
        depends_on = ["scan"]
        [[task.task]]
        name = "wrap"
        kind = "command"
        command = "true"
        depends_on = ["grade"]
        [[task.ensure]]
        name = "report"
        kind = "command"
        command = "true"
        [[task]]
        name = "finish"
        kind = "command"
        command = "true"
        depends_on = ["search"]
    "#;

    const LOOPING: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [[task]]
        name = "seed"
        kind = "command"
        command = "true"
        [[task]]
        name = "search"
        kind = "block"
        depends_on = ["seed"]
        result = "grade"
        loop = { again = { task = "grade", field = "go" }, rounds = 3 }
        [[task.task]]
        name = "scan"
        kind = "command"
        command = "true"
        [[task.task]]
        name = "grade"
        kind = "command"
        command = "true"
        depends_on = ["scan"]
        emits = { go = "boolean" }
    "#;

    const NESTED: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [[task]]
        name = "outer"
        kind = "block"
        [[task.task]]
        name = "inner"
        kind = "block"
        [[task.task.task]]
        name = "scan"
        kind = "command"
        command = "true"
        [[task.task.task]]
        name = "deep"
        kind = "command"
        command = "true"
        depends_on = ["scan"]
    "#;

    #[test]
    fn a_rerun_from_a_task_reuses_its_upstream_and_reruns_everything_downstream() {
        let graph = compile(GRAPH);
        let dir = parent_dir(
            &graph,
            &settled_all_but_test(),
            &[
                ("fix", "fix.patch"),
                ("lint", "lint.patch"),
                ("test", "never"),
            ],
        );
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &names(&["test"])).unwrap();
        assert_eq!(
            rerun.reused,
            names(&["author", "discover", "fix", "lint", "repro"])
                .into_iter()
                .collect::<BTreeSet<_>>()
        );
        assert_eq!(
            rerun.prior.order,
            names(&["discover", "fix", "lint", "author", "repro"]),
            "reused rows keep the order the parent settled them in"
        );
        assert!(rerun.prior.reused.values().all(|from| from == "parent-run"));
        assert_eq!(
            rerun.prior.results[&TaskName("fix".into())].status,
            TaskStatus::Pass
        );
        assert_eq!(
            rerun.prior.spent_usd(),
            0.0,
            "reused spend is not this run's"
        );
        assert!((rerun.prior.reused_usd() - 2.0).abs() < 1e-9);
        assert_eq!(
            rerun
                .evidence(&graph, &parent)
                .unwrap()
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            ["fix", "lint"],
            "only reused tasks' commits replay"
        );
        assert_eq!(
            rerun.rerun,
            names(&["report", "test"])
                .into_iter()
                .collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn a_failed_task_reruns_with_nothing_named() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let rerun = plan(&graph, &read(&dir).parent, &[]).unwrap();
        assert!(!rerun.reused.contains(&TaskName("test".into())));
        assert!(!rerun.reused.contains(&TaskName("report".into())));
        assert!(rerun.reused.contains(&TaskName("fix".into())));
        assert!(
            !rerun.prior.results.contains_key(&TaskName("notify".into())),
            "an epilogue always reruns"
        );
    }

    #[test]
    fn editing_the_task_rerun_from_is_allowed_and_an_upstream_edit_is_refused() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let parent = read(&dir).parent;

        let edited_test =
            compile(&GRAPH.replace(r#"command = "check""#, r#"command = "check --fixed""#));
        plan(&edited_test, &parent, &names(&["test"])).unwrap();

        let edited_fix =
            compile(&GRAPH.replace(r#"command = "edit""#, r#"command = "edit --again""#));
        match plan(&edited_fix, &parent, &names(&["test"])) {
            Err(RerunError::DefinitionsChanged(changed)) => {
                assert_eq!(changed, names(&["fix"]));
            }
            other => panic!("expected the fix edit refused, got {other:?}"),
        }
        let rerun = plan(&edited_fix, &parent, &names(&["fix"])).unwrap();
        assert!(!rerun.reused.contains(&TaskName("fix".into())));
        assert!(rerun.reused.contains(&TaskName("lint".into())));
    }

    fn with_target(target: &str) -> ValidPlan {
        compile(&GRAPH.replace(
            "usd = 10.0\n",
            &format!("usd = 10.0\n        [params]\n        target = \"{target}\"\n"),
        ))
    }

    #[test]
    fn a_rerun_with_other_parameter_values_reuses_nothing_that_read_them() {
        let parent = read(&parent_dir(
            &with_target("3.6"),
            &settled_all_but_test(),
            &[],
        ))
        .parent;
        plan(&with_target("3.6"), &parent, &names(&["test"])).unwrap();
        match plan(&with_target("3.7"), &parent, &names(&["test"])) {
            Err(RerunError::DefinitionsChanged(changed)) => {
                assert_eq!(
                    changed,
                    names(&["author", "discover", "fix", "lint", "repro"])
                );
            }
            other => panic!("expected the changed target refused, got {other:?}"),
        }
    }

    const READS: &str = r#"
        version = 1
        [budget]
        usd = 10.0
        [params]
        target = "3.6"
        validation = "how"
        [[task]]
        name = "discover"
        kind = "command"
        command = "true"
        params = ["target"]
        [[task]]
        name = "spec"
        kind = "command"
        command = "write"
        params = ["validation"]
        depends_on = ["discover"]
        [[task]]
        name = "test"
        kind = "command"
        command = "check"
        params = ["target"]
        depends_on = ["spec"]
    "#;

    fn reads_rows() -> Vec<String> {
        vec![
            row("discover", "pass", 0.1),
            row("spec", "pass", 1.0),
            row("test", "fail", 0.5),
        ]
    }

    #[test]
    fn a_moved_parameter_refuses_only_the_tasks_that_declare_reading_it() {
        let graph = compile(READS);
        let dir = parent_dir(&graph, &reads_rows(), &[]);
        let parent = read(&dir).parent;
        let moved = compile(&READS.replace(r#"validation = "how""#, r#"validation = "now""#));
        match plan(&moved, &parent, &names(&["test"])) {
            Err(RerunError::DefinitionsChanged(changed)) => {
                assert_eq!(
                    changed,
                    names(&["spec"]),
                    "a parameter no reused task reads moves nothing"
                );
            }
            other => panic!("expected only the reader refused, got {other:?}"),
        }
        let moved = compile(&READS.replace(r#"target = "3.6""#, r#"target = "3.7""#));
        match plan(&moved, &parent, &names(&["test"])) {
            Err(RerunError::DefinitionsChanged(changed)) => {
                assert_eq!(changed, names(&["discover", "spec"]));
            }
            other => panic!("expected the target readers refused, got {other:?}"),
        }
    }

    #[test]
    fn an_undeclared_reader_still_covers_every_parameter() {
        let undeclared = READS.replace(
            "        command = \"true\"\n        params = [\"target\"]",
            "        command = \"true\"",
        );
        assert_ne!(undeclared, READS, "the declaration was not stripped");
        let graph = compile(&undeclared);
        let dir = parent_dir(&graph, &reads_rows(), &[]);
        let parent = read(&dir).parent;
        let moved = compile(&undeclared.replace(r#"validation = "how""#, r#"validation = "now""#));
        match plan(&moved, &parent, &names(&["test"])) {
            Err(RerunError::DefinitionsChanged(changed)) => {
                assert_eq!(changed, names(&["discover", "spec"]));
            }
            other => panic!("expected the undeclared reader refused too, got {other:?}"),
        }
    }

    #[test]
    fn a_task_that_declares_reading_nothing_survives_every_parameter_change() {
        let src = READS
            .replace("params = [\"target\"]", "params = []")
            .replace("params = [\"validation\"]", "params = []");
        assert!(
            !src.contains("params = [\""),
            "the declarations were not emptied: {src}"
        );
        let graph = compile(&src);
        let dir = parent_dir(&graph, &reads_rows(), &[]);
        let parent = read(&dir).parent;
        let moved = compile(&src.replace(r#"validation = "how""#, r#"validation = "now""#));
        let rerun = plan(&moved, &parent, &names(&["test"])).unwrap();
        assert!(rerun.reused.contains(&TaskName("discover".into())));
        assert!(rerun.reused.contains(&TaskName("spec".into())));
    }

    #[test]
    fn a_block_covers_the_parameters_its_body_declares_reading() {
        let src = r#"
        version = 1
        [budget]
        usd = 10.0
        [params]
        target = "3.6"
        validation = "how"
        [[task]]
        name = "discover"
        kind = "command"
        command = "true"
        params = ["target"]
        emits = ["items"]
        [[task]]
        name = "search"
        kind = "block"
        depends_on = ["discover"]
        over = { task = "discover", field = "items" }
        [[task.task]]
        name = "scan"
        kind = "command"
        command = "true"
        params = ["validation"]
        [[task]]
        name = "finish"
        kind = "command"
        command = "true"
        params = ["target"]
        depends_on = ["search"]
    "#;
        let graph = compile(src);
        let dir = parent_dir(
            &graph,
            &[
                row("discover", "pass", 0.1),
                row("search[a]/scan", "pass", 0.2),
                row("search[a]", "pass", 0.2),
                row("search", "pass", 0.4),
                row("finish", "fail", 0.1),
            ],
            &[],
        );
        let parent = read(&dir).parent;
        let moved = compile(&src.replace(r#"validation = "how""#, r#"validation = "now""#));
        match plan(&moved, &parent, &names(&["finish"])) {
            Err(RerunError::DefinitionsChanged(changed)) => {
                assert_eq!(
                    changed,
                    names(&["search"]),
                    "only the block whose body reads validation refuses"
                );
            }
            other => panic!("expected the reading block refused, got {other:?}"),
        }
    }

    #[test]
    fn a_parent_logged_before_parameter_values_were_digested_still_reruns() {
        let graph = with_target("3.6");
        let legacy = crate::plan::rerun::definitions_without_params(&graph);
        let tasks: Vec<serde_json::Value> = graph
            .tasks_topo()
            .map(|t| serde_json::json!({"name": t.name.0, "kind": "command", "definition": legacy[&t.name]}))
            .collect();
        let mut log = vec![serde_json::json!({
            "v": 1, "kind": "plan_admitted", "plan_version": 1, "budget_usd": 10.0, "tasks": tasks,
        })
        .to_string()];
        log.extend(settled_all_but_test());
        log.push(SHUTDOWN.to_string());
        let parent = super::Parent::from_log("parent-run", &log.join("\n")).unwrap();
        assert!(
            plan(&graph, &parent, &names(&["test"]))
                .unwrap()
                .reused
                .contains(&TaskName("fix".into()))
        );
    }

    #[test]
    fn an_edit_upstream_of_a_reused_task_moves_its_definition() {
        let graph = compile(GRAPH);
        let edited = compile(&GRAPH.replace(r#"command = "edit""#, r#"command = "edit --again""#));
        let (before, after) = (definition_digests(&graph), definition_digests(&edited));
        for unchanged in ["discover", "lint", "author", "repro", "notify"] {
            let name = TaskName(unchanged.into());
            assert_eq!(before[&name], after[&name], "{unchanged}");
        }
        for moved in ["fix", "test", "report"] {
            let name = TaskName(moved.into());
            assert_ne!(before[&name], after[&name], "{moved}");
        }
    }

    #[test]
    fn rerunning_any_member_of_a_revise_loop_reruns_the_whole_loop() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let rerun = plan(&graph, &read(&dir).parent, &names(&["repro"])).unwrap();
        assert!(!rerun.reused.contains(&TaskName("author".into())));
        assert!(!rerun.reused.contains(&TaskName("repro".into())));
        assert!(rerun.reused.contains(&TaskName("discover".into())));
    }

    #[test]
    fn a_mapped_node_is_reused_whole_with_its_instance_rows() {
        let graph = compile(
            r#"
            version = 1
            [budget]
            usd = 10.0
            [[task]]
            name = "discover"
            kind = "command"
            command = "true"
            emits = ["targets"]
            [[task]]
            name = "audit"
            kind = "command"
            command = "true"
            depends_on = ["discover"]
            over = { task = "discover", field = "targets" }
            max_fanout = 4
            [[task]]
            name = "wrap"
            kind = "command"
            command = "true"
            depends_on = ["audit"]
            "#,
        );
        let dir = parent_dir(
            &graph,
            &[
                row("discover", "pass", 0.1),
                row("audit[a]", "pass", 0.2),
                row("audit[b]", "pass", 0.3),
                row("audit", "pass", 0.5),
                row("wrap", "fail", 0.1),
            ],
            &[("audit[a]", "a"), ("audit[b]", "b"), ("wrap", "never")],
        );
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &[]).unwrap();
        assert_eq!(
            rerun.prior.order,
            names(&["discover", "audit[a]", "audit[b]", "audit"])
        );
        assert!(
            (rerun.prior.reused_usd() - 0.6).abs() < 1e-9,
            "a node counts its items once"
        );
        assert_eq!(
            rerun
                .evidence(&graph, &parent)
                .unwrap()
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            ["audit[a]", "audit[b]"]
        );
    }

    #[test]
    fn a_rerun_of_a_rerun_credits_the_run_that_settled_each_row() {
        let graph = compile(GRAPH);
        let mut rows = settled_all_but_test();
        rows[0] = serde_json::json!({
            "v": 1, "kind": "task_result", "task": "discover", "status": "pass", "attempts": 1,
            "cost_usd": 0.1, "reused_from": "grandparent-run",
        })
        .to_string();
        let dir = parent_dir(&graph, &rows, &[]);
        let rerun = plan(&graph, &read(&dir).parent, &names(&["test"])).unwrap();
        assert_eq!(
            rerun.prior.reused[&TaskName("discover".into())],
            "grandparent-run"
        );
        assert_eq!(rerun.prior.reused[&TaskName("fix".into())], "parent-run");
    }

    #[test]
    fn a_selection_must_name_a_main_graph_task() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let parent = read(&dir).parent;
        for bad in ["nope", "notify"] {
            assert!(
                matches!(plan(&graph, &parent, &names(&[bad])), Err(RerunError::UnknownTask(t)) if t == bad),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_parent_still_running_is_refused() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let log = std::fs::read_to_string(dir.0.join("session.jsonl")).unwrap();
        std::fs::write(
            dir.0.join("session.jsonl"),
            log.trim_end_matches(SHUTDOWN).trim_end(),
        )
        .unwrap();
        assert!(matches!(
            ParentDir::read(&dir.0),
            Err(RerunError::NotFinished)
        ));
    }

    #[test]
    fn missing_parent_evidence_is_named() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        std::fs::remove_file(dir.0.join("session.jsonl")).unwrap();
        assert!(
            matches!(ParentDir::read(&dir.0), Err(RerunError::MissingEvidence(what)) if what == "session log")
        );
        std::fs::remove_dir_all(dir.0.join(GIT_MEMORY_DIR)).unwrap();
        assert!(
            matches!(ParentDir::read(&dir.0), Err(RerunError::MissingEvidence(what)) if what == "git memory")
        );
    }

    #[test]
    fn a_reused_task_that_captured_files_needs_them_in_the_parent() {
        let src = GRAPH.replace(
            "        command = \"true\"\n        [[task]]\n        name = \"fix\"",
            "        command = \"true\"\n        emits_files = [\"targets.json\"]\n        [[task]]\n        name = \"fix\"",
        );
        let graph = compile(&src);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &[]).unwrap();
        assert!(
            matches!(rerun.evidence(&graph, &parent), Err(RerunError::MissingEvidence(what)) if what.contains("discover"))
        );
        let set = dir.0.join("files").join("discover");
        std::fs::create_dir_all(&set).unwrap();
        std::fs::write(set.join("targets.json"), "[]").unwrap();
        rerun.evidence(&graph, &parent).unwrap();
        let state = tempdir();
        rerun.restore_captured(&parent, &state.0).unwrap();
        assert_eq!(
            std::fs::read_to_string(state.0.join("files/discover/targets.json")).unwrap(),
            "[]"
        );
    }

    #[test]
    fn a_parent_that_predates_definitions_reuses_nothing() {
        let graph = compile(GRAPH);
        let dir = parent_dir(&graph, &settled_all_but_test(), &[]);
        let log = std::fs::read_to_string(dir.0.join("session.jsonl")).unwrap();
        let mut lines: Vec<String> = log.lines().map(str::to_string).collect();
        let mut admitted: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        for task in admitted["tasks"].as_array_mut().unwrap() {
            task.as_object_mut().unwrap().remove("definition");
        }
        lines[0] = admitted.to_string();
        std::fs::write(dir.0.join("session.jsonl"), lines.join("\n")).unwrap();
        assert!(matches!(
            plan(&graph, &read(&dir).parent, &names(&["test"])),
            Err(RerunError::DefinitionsChanged(_))
        ));
    }

    #[test]
    fn git_memory_round_trips_and_replaces_an_earlier_copy() {
        let dir = tempdir();
        let plan = compile(GRAPH);
        let first = vec![TaskCommit {
            task: "old".into(),
            patch: b"x".to_vec(),
        }];
        write_git_memory(&dir.0, &start(&plan), &first, &[]).unwrap();
        let second = vec![
            TaskCommit {
                task: "audit[a b]".into(),
                patch: vec![0, 255, 7],
            },
            TaskCommit {
                task: "fix".into(),
                patch: b"diff".to_vec(),
            },
        ];
        let fetched = vec!["a".repeat(40), "0f".repeat(32)];
        write_git_memory(&dir.0, &start(&plan), &second, &fetched).unwrap();
        assert_eq!(read_git_memory(&dir.0).unwrap(), second);
        assert_eq!(read_fetched_blobs(&dir.0).unwrap(), fetched);
        assert_eq!(
            ParentDir::read(&dir.0).err().map(|e| e.to_string()),
            Some("the parent run's session log is missing".to_string())
        );
        write_git_memory(&dir.0, &start(&plan), &[], &[]).unwrap();
        assert_eq!(read_git_memory(&dir.0).unwrap(), Vec::new());
        assert_eq!(read_fetched_blobs(&dir.0).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn fetched_blobs_are_object_ids_or_refused_and_absent_for_an_older_parent() {
        let dir = tempdir();
        let plan = compile(GRAPH);
        write_git_memory(&dir.0, &start(&plan), &[], &[]).unwrap();
        let listed = dir.0.join(GIT_MEMORY_DIR).join("fetched-blobs");
        for bad in ["+refs/heads/*:refs/heads/*", "--upload-pack=x", "abc"] {
            std::fs::write(&listed, format!("{}\n{bad}\n", "a".repeat(40))).unwrap();
            assert!(
                matches!(
                    read_fetched_blobs(&dir.0),
                    Err(RerunError::BadObjectId { ref id, .. }) if id == bad
                ),
                "{bad}"
            );
        }
        std::fs::remove_file(&listed).unwrap();
        assert_eq!(read_fetched_blobs(&dir.0).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_parent_is_a_url_only_when_it_says_http() {
        assert_eq!(
            "https://controller.example/api/runs/acme-1"
                .parse::<ParentRef>()
                .unwrap(),
            ParentRef::Url(Box::new(
                url::Url::parse("https://controller.example/api/runs/acme-1").unwrap()
            ))
        );
        assert!(matches!(
            "http://127.0.0.1:8080/api/runs/acme-1".parse::<ParentRef>(),
            Ok(ParentRef::Url(_))
        ));
        assert_eq!(
            "runs/acme-1/state".parse::<ParentRef>().unwrap(),
            ParentRef::Dir("runs/acme-1/state".into())
        );
        let err = "https://".parse::<ParentRef>().unwrap_err();
        assert!(err.to_string().contains("not a URL"), "{err}");
    }

    #[test]
    fn a_reused_mapped_node_needs_no_captured_set_per_instance() {
        let graph = compile(
            r#"
            version = 1
            [budget]
            usd = 10.0
            [[task]]
            name = "discover"
            kind = "command"
            command = "true"
            emits = ["targets"]
            [[task]]
            name = "audit"
            kind = "command"
            command = "true"
            depends_on = ["discover"]
            over = { task = "discover", field = "targets" }
            emits_files = ["out.json"]
            [[task]]
            name = "wrap"
            kind = "command"
            command = "true"
            depends_on = ["audit"]
            "#,
        );
        let dir = parent_dir(
            &graph,
            &[
                row("discover", "pass", 0.1),
                row("audit[a]", "pass", 0.2),
                row("audit", "pass", 0.2),
                row("wrap", "fail", 0.1),
            ],
            &[],
        );
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &[]).unwrap();
        assert!(rerun.reused.contains(&TaskName::from("audit")));
        rerun.evidence(&graph, &parent).unwrap();
    }

    #[test]
    fn a_failed_block_resumes_inside_the_failed_instance_and_skips_the_passed_one() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &block_rows(), &block_commits());
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &[]).unwrap();
        assert!(rerun.reused.contains(&TaskName("discover".into())));
        assert!(rerun.rerun.contains(&TaskName("search".into())));
        assert!(rerun.rerun.contains(&TaskName("finish".into())));
        for row in [
            "search[a]",
            "search[a]/scan",
            "search[a]/grade",
            "search[a]/wrap",
        ] {
            assert!(
                rerun.prior.results.contains_key(&TaskName(row.into())),
                "{row} is reused: the passed instance is skipped whole"
            );
        }
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("search[a]/report".into()))
        );
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("search[b]/scan".into()))
        );
        for row in [
            "search",
            "search[b]",
            "search[b]/grade",
            "search[b]/wrap",
            "search[b]/report",
        ] {
            assert!(
                !rerun.prior.results.contains_key(&TaskName(row.into())),
                "{row} reruns inside the failed instance"
            );
        }
        for row in [
            "search[b]",
            "search[b]/grade",
            "search[b]/wrap",
            "search[b]/report",
        ] {
            assert!(rerun.rerun.contains(&TaskName(row.into())), "{row}");
        }
        assert!((rerun.prior.reused_usd() - 1.7).abs() < 1e-9);
        assert_eq!(
            rerun
                .evidence(&graph, &parent)
                .unwrap()
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            [
                "discover",
                "search[a]/scan",
                "search[a]/grade",
                "search[a]/wrap",
                "search[a]/report",
                "search[b]/scan",
            ],
            "only the reused rows' commits replay"
        );
    }

    #[test]
    fn a_rerun_named_inside_a_block_resumes_that_instance_at_the_named_task() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &passed_block_rows(), &block_commits());
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &names(&["search[a]/grade"])).unwrap();
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("search[a]/scan".into()))
        );
        for row in [
            "search",
            "search[a]",
            "search[a]/grade",
            "search[a]/wrap",
            "search[a]/report",
        ] {
            assert!(
                !rerun.prior.results.contains_key(&TaskName(row.into())),
                "{row} reruns: the named instance re-opens"
            );
        }
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("search[b]".into()))
        );
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("search[b]/grade".into()))
        );
        for row in [
            "search[a]",
            "search[a]/grade",
            "search[a]/wrap",
            "search[a]/report",
        ] {
            assert!(rerun.rerun.contains(&TaskName(row.into())), "{row}");
        }
        assert!(rerun.rerun.contains(&TaskName("finish".into())));
        assert_eq!(
            rerun
                .evidence(&graph, &parent)
                .unwrap()
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            [
                "discover",
                "search[a]/scan",
                "search[b]/scan",
                "search[b]/grade",
                "search[b]/wrap",
                "search[b]/report",
            ]
        );
    }

    #[test]
    fn a_selection_without_an_instance_names_the_task_in_every_instance() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &passed_block_rows(), &block_commits());
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &names(&["search/grade"])).unwrap();
        for row in ["search[a]/grade", "search[b]/grade"] {
            assert!(
                !rerun.prior.results.contains_key(&TaskName(row.into())),
                "{row}"
            );
        }
        for row in ["search[a]/scan", "search[b]/scan"] {
            assert!(
                rerun.prior.results.contains_key(&TaskName(row.into())),
                "{row}"
            );
        }
    }

    #[test]
    fn editing_a_task_inside_a_block_is_refused_until_it_is_named() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &block_rows(), &[]);
        let parent = read(&dir).parent;
        let edited =
            compile(&BLOCKS.replace(r#"command = "check""#, r#"command = "check --fixed""#));
        match plan(&edited, &parent, &[]) {
            Err(RerunError::DefinitionsChanged(changed)) => assert_eq!(
                changed,
                names(&["search/grade", "search/wrap"]),
                "the passed instance's reuse names what moved"
            ),
            other => panic!("expected the edit refused, got {other:?}"),
        }
        plan(&edited, &parent, &names(&["search/grade"])).unwrap();
    }

    #[test]
    fn a_block_whose_own_dependency_reruns_runs_whole() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &block_rows(), &[]);
        let rerun = plan(&graph, &read(&dir).parent, &names(&["discover"])).unwrap();
        assert!(rerun.prior.results.is_empty());
        assert!(rerun.rerun.contains(&TaskName("search".into())));
        assert!(!rerun.rerun.iter().any(|name| name.0.starts_with("search[")));
    }

    #[test]
    fn a_worktree_instance_reuse_needs_its_memory_in_the_parent() {
        let graph = compile(WORKTREES);
        let dir = parent_dir(&graph, &block_rows(), &[]);
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &[]).unwrap();
        assert_eq!(
            rerun.worktrees,
            names(&["search[b]"]).into_iter().collect::<BTreeSet<_>>(),
            "only the instance the rerun re-enters needs its worktree rebuilt"
        );
        match rerun.evidence(&graph, &parent) {
            Err(RerunError::MissingEvidence(what)) => {
                assert_eq!(what, "git memory of search[b]'s worktree");
            }
            other => panic!("expected the missing worktree memory refused, got {other:?}"),
        }
        let name = crate::plan::workspace_state::worktree_name("search[b]");
        let remembered = BlockMemory {
            commits: vec![
                TaskCommit {
                    task: "search[b]/scan".into(),
                    patch: b"scan".to_vec(),
                },
                TaskCommit {
                    task: "search[b]/grade".into(),
                    patch: b"grade".to_vec(),
                },
            ],
            fetched: Vec::new(),
        };
        let mut blocks = BTreeMap::new();
        blocks.insert(name.clone(), remembered);
        let start = crate::plan::resume::RunStart::read(&dir.0.join(GIT_MEMORY_DIR)).unwrap();
        write_git_memory(&dir.0, &start, &[], &[]).unwrap();
        write_block_memory(&dir.0, &blocks).unwrap();
        let evidence = rerun.evidence(&graph, &parent).unwrap();
        assert!(evidence.blocks.contains_key(&name));
        assert_eq!(
            evidence.blocks[&name]
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            ["search[b]/scan"],
            "the rerun replays only what the instance reused"
        );
    }

    #[test]
    fn a_plain_block_resumes_at_its_failed_task() {
        let graph = compile(PLAIN);
        let dir = parent_dir(
            &graph,
            &[
                row("search/scan", "pass", 0.2),
                row("search/grade", "fail", 0.3),
                row("search", "fail", 0.5),
            ],
            &[("search/scan", "scan.patch")],
        );
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &[]).unwrap();
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("search/scan".into()))
        );
        assert!(
            !rerun
                .prior
                .results
                .contains_key(&TaskName("search/grade".into()))
        );
        assert!(!rerun.prior.results.contains_key(&TaskName("search".into())));
        assert_eq!(
            rerun
                .evidence(&graph, &parent)
                .unwrap()
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            ["search/scan"]
        );
    }

    #[test]
    fn a_selection_inside_a_looping_block_is_refused_with_the_block_named() {
        let graph = compile(LOOPING);
        let dir = parent_dir(&graph, &[row("seed", "pass", 0.1)], &[]);
        let parent = read(&dir).parent;
        for name in ["search/scan", "search[round-1]/scan"] {
            assert!(
                matches!(
                    plan(&graph, &parent, &names(&[name])),
                    Err(RerunError::LoopingBlock { block, .. }) if block == "search"
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn a_selection_inside_a_nested_block_resumes_at_the_named_task() {
        let graph = compile(NESTED);
        let empty = parent_dir(&graph, &[], &[]);
        assert!(matches!(
            plan(&graph, &read(&empty).parent, &names(&["outer/inner/deep"])),
            Err(RerunError::UnknownInstance { block, .. }) if block == "outer"
        ));
        let dir = parent_dir(
            &graph,
            &[
                row("outer/inner/scan", "pass", 0.2),
                row("outer/inner/deep", "pass", 0.3),
                row("outer/inner", "pass", 0.5),
                row("outer", "pass", 0.5),
            ],
            &[
                ("outer/inner/scan", "scan.patch"),
                ("outer/inner/deep", "deep.patch"),
            ],
        );
        let parent = read(&dir);
        let rerun = plan(&graph, &parent.parent, &names(&["outer/inner/deep"])).unwrap();
        assert!(
            rerun
                .prior
                .results
                .contains_key(&TaskName("outer/inner/scan".into()))
        );
        assert!(
            !rerun
                .prior
                .results
                .contains_key(&TaskName("outer/inner/deep".into()))
        );
        assert!(rerun.rerun.contains(&TaskName("outer/inner/deep".into())));
        assert_eq!(
            rerun
                .evidence(&graph, &parent)
                .unwrap()
                .commits
                .iter()
                .map(|c| c.task.as_str())
                .collect::<Vec<_>>(),
            ["outer/inner/scan"]
        );
    }

    #[test]
    fn naming_an_instance_of_a_mapped_task_is_refused_with_the_task_named() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &block_rows(), &[]);
        let parent = read(&dir).parent;
        for (name, node) in [
            ("discover[a]", "discover"),
            ("search[b]/grade[0]", "search/grade"),
        ] {
            assert!(
                matches!(
                    plan(&graph, &parent, &names(&[name])),
                    Err(RerunError::InstanceNamed { node: hit, .. }) if hit == node
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn naming_an_instance_the_parent_did_not_open_lists_what_it_opened() {
        let graph = compile(BLOCKS);
        let dir = parent_dir(&graph, &block_rows(), &[]);
        let parent = read(&dir).parent;
        match plan(&graph, &parent, &names(&["search[nope]/grade"])) {
            Err(RerunError::UnknownInstance {
                name,
                block,
                opened,
                ..
            }) => {
                assert_eq!(name, "search[nope]/grade");
                assert_eq!(block, "search");
                assert_eq!(opened, "search[a], search[b]");
            }
            other => panic!("expected the unopened instance refused, got {other:?}"),
        }
    }
}
