//! Rerunning a finished playbook run from a task (RFC-0002:C-PLAYBOOK-RERUN): which tasks run
//! again, which of the parent's results the rerun reuses, and the parent evidence that carries
//! them.
//!
//! A parent is a finished run's state directory: its session log, run start record, captured
//! files, and git memory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crucible_contract::path::{Key, PathError, TaskPath};
use crucible_contract::session::SessionEvent;
use crucible_vcs::git_memory::TaskCommit;

use crate::plan::exec::Prior;
use crate::plan::files::CapturedFiles;
use crate::plan::ir::block::Section;
use crate::plan::ir::over::Over;
use crate::plan::ir::scope::{ListId, resolve_path};
use crate::plan::ir::{Isolation, Stage, Task, TaskKind, TaskName, ValidPlan};
use crate::plan::resume::{ResumeError, RunStart, settled_row};
use crucible_contract::session::TaskStatus;

/// Where a playbook run keeps its git memory: one patch per task commit, in commit order.
pub const GIT_MEMORY_DIR: &str = "git-memory";
pub(crate) const GIT_MEMORY_INDEX: &str = "tasks.json";
const FETCHED_BLOBS: &str = "fetched-blobs";
/// Where a run keeps each block worktree's git memory as the worktree makes it, beside the
/// worktrees themselves: a settled execution's worktree is deleted, but what its tasks
/// committed survives here until the run folds it into its git memory.
pub const BLOCK_MEMORY_DIR: &str = "git-memory-blocks";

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

pub fn nested_digests(plan: &ValidPlan) -> BTreeMap<String, String> {
    let placed = plan.walk();
    let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
    let mut out: BTreeMap<String, String> = definition_digests(plan)
        .into_iter()
        .map(|(name, digest)| (name.0, digest))
        .collect();
    for p in placed.iter().filter(|p| p.parent.is_some()) {
        let deps = p.task.depends_on.iter().map(|dep| {
            resolve_path(&every, p.parent.as_deref(), dep).and_then(|path| out.get(&path))
        });
        let digest = digest(plan, p.task, true, deps);
        out.insert(p.path.clone(), digest);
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
        "--from names {name:?}, a task deeper than a block's own body; name {outer}, which \
         reruns the block it sits in whole"
    )]
    NestedTooDeep { name: String, outer: String },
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

/// One `--from` name: a main-graph task, or a task inside a block's body.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selection {
    Main(TaskName),
    Inside {
        block: TaskName,
        /// The instance's key; `None` names the task in every instance the parent opened.
        instance: Option<String>,
        /// The body task; `None` selects the instance whole.
        task: Option<TaskName>,
    },
}

/// Read one `--from` name against the plan and the parent, refusing a name that selects
/// nothing or selects what a rerun reruns as a unit.
fn selection(plan: &ValidPlan, parent: &Parent, name: &TaskName) -> Result<Selection, RerunError> {
    if plan.get(name).is_some() {
        return Ok(Selection::Main(name.clone()));
    }
    let path =
        TaskPath::parse(name.as_str(), is_block(plan)).map_err(|source| RerunError::BadPath {
            name: name.0.clone(),
            source,
        })?;
    let components: Vec<_> = path.components().collect();
    let first = &components[0];
    let Some(task) = plan.get(&TaskName(first.name.clone())) else {
        return Err(RerunError::UnknownTask(name.0.clone()));
    };
    let Some(blockdef) = task.block() else {
        return Err(RerunError::InstanceNamed {
            name: name.0.clone(),
            node: first.name.clone(),
        });
    };
    if blockdef.looping.is_some() {
        return Err(RerunError::LoopingBlock {
            name: name.0.clone(),
            block: first.name.clone(),
        });
    }
    if task.stage != Stage::Iteration {
        return Err(RerunError::UnknownTask(name.0.clone()));
    }
    let instance = match &first.key {
        None => None,
        Some(Key::Item(key)) => Some(key.clone()),
        Some(Key::Round(_)) => {
            return Err(RerunError::LoopingBlock {
                name: name.0.clone(),
                block: first.name.clone(),
            });
        }
    };
    if components.len() == 1 {
        if instance.is_some() && !opened(parent, plan, &first.name, instance.as_deref()) {
            return Err(unknown_instance(name, &first.name, parent, plan));
        }
        return Ok(Selection::Inside {
            block: TaskName(first.name.clone()),
            instance,
            task: None,
        });
    }
    if components.len() > 2 {
        return Err(RerunError::NestedTooDeep {
            name: name.0.clone(),
            outer: format!("{}/{}", first.name, components[1].name),
        });
    }
    let last = &components[1];
    let member = format!("{}/{}", first.name, last.name);
    if last.key.is_some() {
        return Err(RerunError::InstanceNamed {
            name: name.0.clone(),
            node: member,
        });
    }
    if plan.by_template(&member).is_none() {
        return Err(RerunError::UnknownTask(name.0.clone()));
    }
    if !opened(parent, plan, &first.name, instance.as_deref()) {
        return Err(unknown_instance(name, &first.name, parent, plan));
    }
    Ok(Selection::Inside {
        block: TaskName(first.name.clone()),
        instance,
        task: Some(TaskName(last.name.clone())),
    })
}

/// Whether the parent opened block `block` — the instance `instance`, when named.
fn opened(parent: &Parent, plan: &ValidPlan, block: &str, instance: Option<&str>) -> bool {
    parent.rows.iter().any(|event| {
        let SessionEvent::TaskResult { task, .. } = event else {
            return false;
        };
        TaskPath::parse(task, is_block(plan)).is_ok_and(|path| {
            path.components().next().is_some_and(|c| {
                c.name == block
                    && instance.is_none_or(
                        |key| matches!(&c.key, Some(Key::Item(opened)) if opened == key),
                    )
            })
        })
    })
}

fn unknown_instance(name: &TaskName, block: &str, parent: &Parent, plan: &ValidPlan) -> RerunError {
    let mut opened: BTreeSet<String> = BTreeSet::new();
    for event in &parent.rows {
        let SessionEvent::TaskResult { task, .. } = event else {
            continue;
        };
        let Ok(path) = TaskPath::parse(task, is_block(plan)) else {
            continue;
        };
        let Some(first) = path.components().next() else {
            continue;
        };
        if first.name == block && (first.key.is_some() || path.components().count() > 1) {
            opened.insert(first.to_string());
        }
    }
    RerunError::UnknownInstance {
        name: name.0.clone(),
        block: block.to_owned(),
        opened: if opened.is_empty() {
            "no instance of it".to_owned()
        } else {
            opened.into_iter().collect::<Vec<_>>().join(", ")
        },
    }
}

/// What reruns inside one block the parent ran, instance by instance. A block that loops, or
/// one whose own inputs dispatch again, has no partial reuse: its body runs whole.
struct PartialBlock<'a> {
    plan: &'a ValidPlan,
    block: TaskName,
    /// Whether the block's executions run in a worktree of their own, whose memory a rerun
    /// must rebuild before re-entering the instance.
    worktree: bool,
    /// The block's direct members, all sections, by name.
    body: BTreeMap<TaskName, Section>,
    instances: BTreeMap<Option<String>, PartialInstance>,
}

/// One instance of a block: the prefix its rows sit under, and the members that run again.
struct PartialInstance {
    prefix: String,
    rerun: BTreeSet<TaskName>,
}

impl<'a> PartialBlock<'a> {
    fn of(
        plan: &'a ValidPlan,
        parent: &Parent,
        block: &TaskName,
        rerun_main: &BTreeSet<TaskName>,
        selections: &[Selection],
    ) -> Option<PartialBlock<'a>> {
        let task = plan.get(block)?;
        let blockdef = task.block()?;
        if blockdef.looping.is_some() {
            return None;
        }
        let placed = plan.walk();
        let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
        let outer = |dep: &TaskName| {
            resolve_path(&every, None, dep).is_none_or(|path| rerun_main.contains(&TaskName(path)))
        };
        if references(task).any(outer) {
            return None;
        }
        let mut body: BTreeMap<TaskName, Section> = BTreeMap::new();
        for (section, _) in blockdef.lists() {
            let list = ListId::Block {
                path: block.0.clone(),
                section,
            };
            for t in plan.topo_of(&list) {
                body.insert(t.name.clone(), section);
            }
        }
        // A block-isolated member of the body runs in a worktree of its own that the run
        // keeps no memory of, so its parent results cannot be reused.
        let unrecorded: BTreeSet<TaskName> = body
            .keys()
            .filter(|name| {
                plan.by_template(&format!("{}/{}", block.0, name.0))
                    .is_some_and(|t| t.isolation == Some(Isolation::Block))
            })
            .cloned()
            .collect();
        let mut grouped: BTreeMap<Option<String>, Vec<&SessionEvent>> = BTreeMap::new();
        for event in &parent.rows {
            let SessionEvent::TaskResult { task, .. } = event else {
                continue;
            };
            let Ok(path) = TaskPath::parse(task, is_block(plan)) else {
                continue;
            };
            let Some(first) = path.components().next() else {
                continue;
            };
            if first.name != block.0 {
                continue;
            }
            if first.key.is_none() && path.components().count() == 1 {
                continue;
            }
            let key = match &first.key {
                Some(Key::Item(key)) => Some(key.clone()),
                _ => None,
            };
            grouped.entry(key).or_default().push(event);
        }
        let scoped = |template: &str| {
            plan.by_template(&format!("{}/{}", block.0, template))
                .is_some_and(|t| t.block().is_some())
        };
        let mut instances = BTreeMap::new();
        for (key, events) in grouped {
            let prefix = match &key {
                Some(key) => format!("{block}[{key}]/"),
                None => format!("{block}/"),
            };
            let mut statuses: BTreeMap<TaskName, TaskStatus> = BTreeMap::new();
            for event in &events {
                let SessionEvent::TaskResult { task, status, .. } = event else {
                    continue;
                };
                let Some(local) = task.strip_prefix(&prefix) else {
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
                .keys()
                .filter(|name| statuses.get(*name) != Some(&TaskStatus::Pass))
                .cloned()
                .chain(unrecorded.iter().cloned())
                .collect();
            for selection in selections {
                let Selection::Inside {
                    block: selected,
                    instance,
                    task,
                } = selection
                else {
                    continue;
                };
                if selected != block
                    || instance
                        .as_deref()
                        .is_some_and(|want| Some(want) != key.as_deref())
                {
                    continue;
                }
                match task {
                    Some(task) => {
                        rerun.insert(task.clone());
                    }
                    None => rerun.extend(body.keys().cloned()),
                }
            }
            let member = |name: &TaskName| plan.by_template(&format!("{}/{}", block.0, name.0));
            let local = |dep: &TaskName| {
                resolve_path(&every, Some(&block.0), dep).and_then(|path| {
                    path.strip_prefix(&format!("{}/", block.0))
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
                        path: block.0.clone(),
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
            }
            instances.insert(key, PartialInstance { prefix, rerun });
        }
        Some(PartialBlock {
            plan,
            block: block.clone(),
            worktree: task.isolation == Some(Isolation::Block),
            body,
            instances,
        })
    }

    /// The block's members whose parent results the rerun reuses, as template paths.
    fn reused_templates(&self) -> BTreeSet<String> {
        let mut reused = BTreeSet::new();
        for instance in self.instances.values() {
            reused.extend(
                self.body
                    .keys()
                    .filter(|name| !instance.rerun.contains(*name))
                    .map(|name| format!("{}/{}", self.block.0, name.0)),
            );
        }
        reused
    }

    /// Whether the parent's row `task`, whose root is this block, seeds the rerun. The block's
    /// own row never seeds: the block dispatches again to open the instance frames, and a
    /// reused instance's own row seeds so the block skips it without opening a frame.
    fn seeds(&self, task: &str) -> bool {
        let Ok(path) = TaskPath::parse(task, is_block(self.plan)) else {
            return false;
        };
        let mut components = path.components();
        let Some(first) = components.next() else {
            return false;
        };
        let key = first.key.as_ref().map(|key| match key {
            Key::Item(key) => key.clone(),
            Key::Round(_) => String::new(),
        });
        let Some(instance) = self.instances.get(&key) else {
            return false;
        };
        let Some(head) = components.next() else {
            return first.key.is_some() && instance.rerun.is_empty();
        };
        let head = TaskName(head.name.clone());
        if !self.body.contains_key(&head) {
            return false;
        }
        instance.rerun.is_empty() || !instance.rerun.contains(&head)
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
/// partial clone fetched, and the memory of the block worktrees it re-enters.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// The reused rows' commits, in the order the parent made them.
    pub commits: Vec<TaskCommit>,
    /// The blobs the parent's partial clone fetched, by id.
    pub fetched: Vec<String>,
    /// The block worktrees a rerun re-enters, by worktree name.
    pub blocks: BTreeMap<String, BlockMemory>,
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
            let inside = self.reused.contains(row)
                && plan.get(&root).is_some_and(|t| t.block().is_some())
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
            let name = crate::plan::workspace_state::worktree_name(key.as_str());
            let memory = memories.get(&name).ok_or_else(|| {
                RerunError::MissingEvidence(format!("git memory of {key}'s worktree"))
            })?;
            blocks.insert(
                name,
                BlockMemory {
                    commits: memory
                        .commits
                        .iter()
                        .filter(|c| self.reused.contains(&TaskName(c.task.clone())))
                        .cloned()
                        .collect(),
                    fetched: memory.fetched.clone(),
                },
            );
        }
        Ok(Evidence {
            commits: read_git_memory(&parent.dir)?
                .into_iter()
                .filter(|c| {
                    self.reused.contains(&TaskName(c.task.clone()))
                        || self.reused.contains(&root_of(&c.task))
                })
                .collect(),
            fetched: read_fetched_blobs(&parent.dir)?,
            blocks,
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
    if let Some(unknown) = selections.iter().find_map(|s| match s {
        Selection::Main(name) if !main.contains(&name) => Some(name.0.clone()),
        _ => None,
    }) {
        return Err(RerunError::UnknownTask(unknown));
    }
    let statuses = parent.statuses();
    let passed = |name: &TaskName| {
        statuses
            .get(&name.0)
            .is_some_and(|s| *s == TaskStatus::Pass)
    };
    let mut rerun: BTreeSet<TaskName> = selections
        .iter()
        .map(|s| match s {
            Selection::Main(name) => name.clone(),
            // a block named inside dispatches again so its frames can re-seed from the parent
            Selection::Inside { block, .. } => block.clone(),
        })
        .collect();
    rerun.extend(
        main.iter()
            .filter(|name| !passed(name) || !parent.definitions.contains_key(*name))
            .map(|name| (*name).clone()),
    );
    let loops = plan.revise_loops();
    loop {
        let before = rerun.len();
        for task in plan.tasks_topo() {
            if task.depends_on.iter().any(|dep| rerun.contains(dep)) {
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
    // a block named as itself is selected whole: everything inside it dispatches again
    let forced: BTreeSet<&TaskName> = selections
        .iter()
        .filter_map(|s| match s {
            Selection::Main(name) => Some(name),
            _ => None,
        })
        .collect();
    for block in rerun_main
        .iter()
        .filter(|name| plan.get(name).is_some_and(|t| t.block().is_some()))
    {
        if forced.contains(block) {
            continue;
        }
        if let Some(built) = PartialBlock::of(plan, parent, block, &rerun_main, &selections) {
            partial.insert(block.clone(), built);
        }
    }
    if !partial.is_empty() {
        let nested = nested_digests(plan);
        for built in partial.values() {
            changed.extend(
                built
                    .reused_templates()
                    .into_iter()
                    .filter(|template| nested.get(template) != parent.nested.get(template))
                    .map(TaskName),
            );
        }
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
    reused.extend(prior.results.keys().cloned());
    let mut again = rerun_main.clone();
    let mut worktrees = BTreeSet::new();
    for block in partial.values() {
        for instance in block.instances.values() {
            if instance.rerun.is_empty() {
                continue;
            }
            again.insert(TaskName(instance.prefix.trim_end_matches('/').to_owned()));
            again.extend(
                instance
                    .rerun
                    .iter()
                    .map(|name| TaskName(format!("{}{}", instance.prefix, name.0))),
            );
            if block.worktree {
                worktrees.insert(TaskName(instance.prefix.trim_end_matches('/').to_owned()));
            }
        }
    }
    Ok(Rerun {
        prior,
        reused,
        rerun: again,
        worktrees,
    })
}

/// One block worktree's git memory: what its tasks committed, and the file contents its
/// clone fetched.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockMemory {
    pub commits: Vec<TaskCommit>,
    pub fetched: Vec<String>,
}

/// Start worktree `name`'s remembered memory under `state`, replacing any earlier copy: an
/// empty index, whose presence says the run is keeping this worktree's memory.
pub(crate) fn start_block_memory(state: &Path, name: &str) -> Result<(), std::io::Error> {
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(GIT_MEMORY_INDEX), "[]")
}

/// Keep `commit` as worktree `name`'s next remembered commit, beside the worktrees under
/// `state`. The worktree is deleted once its execution settles; what its tasks committed
/// survives here until the run folds it into its git memory.
pub(crate) fn append_block_memory(
    state: &Path,
    name: &str,
    commit: &TaskCommit,
) -> Result<(), std::io::Error> {
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    let index = dir.join(GIT_MEMORY_INDEX);
    let bytes = std::fs::read(&index).unwrap_or_else(|_| b"[]".to_vec());
    let mut tasks: Vec<String> = serde_json::from_slice(&bytes)
        .map_err(|source| std::io::Error::new(std::io::ErrorKind::InvalidData, source))?;
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{:06}.patch", tasks.len())), &commit.patch)?;
    tasks.push(commit.task.clone());
    std::fs::write(&index, serde_json::json!(tasks).to_string())
}

/// Keep what the worktree at `worktree` fetched from its origin, as part of its memory under
/// `state`. Called as the run deletes the worktree, so its clone's fetched contents outlive it.
pub(crate) fn capture_block_blobs(state: &Path, worktree: &Path) -> Result<(), std::io::Error> {
    let Some(name) = worktree.file_name() else {
        return Ok(());
    };
    let blobs = crate::workspace::fetched_blobs(worktree).map_err(|source| {
        std::io::Error::other(format!("listing the worktree's fetched blobs: {source:#}"))
    })?;
    let dir = state.join(BLOCK_MEMORY_DIR).join(name);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(FETCHED_BLOBS), blobs.join("\n"))
}

/// Drop worktree `name`'s remembered memory under `state`: what it holds can no longer be
/// trusted, so a rerun must not reuse the execution that ran in it.
pub(crate) fn forget_block_memory(state: &Path, name: &str) {
    let _ = std::fs::remove_dir_all(state.join(BLOCK_MEMORY_DIR).join(name));
}

/// The block worktrees' remembered memory under `state`, by worktree name, as the run folds
/// it into its git memory.
pub fn read_block_staging(state: &Path) -> Result<BTreeMap<String, BlockMemory>, RerunError> {
    let staging = state.join(BLOCK_MEMORY_DIR);
    let entries = match std::fs::read_dir(&staging) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => {
            return Err(RerunError::Read {
                path: staging.clone(),
                source,
            });
        }
    };
    let mut out = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|source| RerunError::Read {
            path: staging.clone(),
            source,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(memory) = read_memory_dir(&entry.path())? {
            out.insert(name, memory);
        }
    }
    Ok(out)
}

fn write_memory_dir(
    dir: &Path,
    commits: &[TaskCommit],
    fetched: &[String],
) -> Result<(), RerunError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| RerunError::Read { path, source }
    };
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    for (i, commit) in commits.iter().enumerate() {
        let path = dir.join(format!("{i:06}.patch"));
        std::fs::write(&path, &commit.patch).map_err(io(&path))?;
    }
    let tasks: Vec<&str> = commits.iter().map(|c| c.task.as_str()).collect();
    let index = dir.join(GIT_MEMORY_INDEX);
    std::fs::write(&index, serde_json::json!(tasks).to_string()).map_err(io(&index))?;
    let blobs = dir.join(FETCHED_BLOBS);
    std::fs::write(&blobs, fetched.join("\n")).map_err(io(&blobs))
}

/// One memory dir's commits and fetched blobs; `None` for a dir that keeps no index.
fn read_memory_dir(dir: &Path) -> Result<Option<BlockMemory>, RerunError> {
    let index = dir.join(GIT_MEMORY_INDEX);
    let bytes = match std::fs::read(&index) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RerunError::Read {
                path: index.clone(),
                source,
            });
        }
    };
    let tasks: Vec<String> =
        serde_json::from_slice(&bytes).map_err(|source| RerunError::BadIndex {
            path: index.clone(),
            source,
        })?;
    let mut commits = Vec::new();
    for (i, task) in tasks.into_iter().enumerate() {
        let path = dir.join(format!("{i:06}.patch"));
        let patch = std::fs::read(&path).map_err(|source| RerunError::Read { path, source })?;
        commits.push(TaskCommit { task, patch });
    }
    Ok(Some(BlockMemory {
        commits,
        fetched: fetched_in(&dir.join(FETCHED_BLOBS))?,
    }))
}

/// Write a run's git memory under `state`, with the record of where the run started and the
/// blobs its partial clone fetched, replacing any earlier copy whole.
pub fn write_git_memory(
    state: &Path,
    start: &RunStart,
    commits: &[TaskCommit],
    fetched: &[String],
) -> Result<(), RerunError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let staging = state.join(format!("{GIT_MEMORY_DIR}.tmp"));
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| RerunError::Read { path, source }
    };
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(io(&staging))?;
    write_memory_dir(&staging, commits, fetched)?;
    start.write(&staging)?;
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&staging, &dir).map_err(io(&dir))
}

/// Write the block worktrees' remembered memory into a run's git memory, by worktree name,
/// replacing any earlier copy whole.
pub fn write_block_memory(
    state: &Path,
    blocks: &BTreeMap<String, BlockMemory>,
) -> Result<(), RerunError> {
    let dir = state.join(GIT_MEMORY_DIR).join("blocks");
    let _ = std::fs::remove_dir_all(&dir);
    for (name, memory) in blocks {
        write_memory_dir(&dir.join(name), &memory.commits, &memory.fetched)?;
    }
    Ok(())
}

pub fn append_git_memory(
    state: &Path,
    tasks: &mut Vec<String>,
    commit: &TaskCommit,
) -> Result<(), RerunError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| RerunError::Read { path, source }
    };
    let patch_path = dir.join(format!("{:06}.patch", tasks.len()));
    std::fs::write(&patch_path, &commit.patch).map_err(io(&patch_path))?;
    let mut updated = tasks.clone();
    updated.push(commit.task.clone());
    let tmp_index = dir.join(format!("{GIT_MEMORY_INDEX}.tmp"));
    let index = dir.join(GIT_MEMORY_INDEX);
    std::fs::write(&tmp_index, serde_json::json!(updated).to_string()).map_err(io(&tmp_index))?;
    std::fs::rename(&tmp_index, &index).map_err(io(&index))?;
    *tasks = updated;
    Ok(())
}

pub fn write_fetched_blobs(state: &Path, fetched: &[String]) -> Result<(), RerunError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| RerunError::Read { path, source }
    };
    let tmp = dir.join(format!("{FETCHED_BLOBS}.tmp"));
    let blobs = dir.join(FETCHED_BLOBS);
    std::fs::write(&tmp, fetched.join("\n")).map_err(io(&tmp))?;
    std::fs::rename(&tmp, &blobs).map_err(io(&blobs))
}

/// Read the git memory a run wrote under `state`.
pub fn read_git_memory(state: &Path) -> Result<Vec<TaskCommit>, RerunError> {
    let dir = state.join(GIT_MEMORY_DIR);
    let index = dir.join(GIT_MEMORY_INDEX);
    let bytes = std::fs::read(&index).map_err(|source| match source.kind() {
        std::io::ErrorKind::NotFound => RerunError::MissingEvidence("git memory".to_string()),
        _ => RerunError::Read {
            path: index.clone(),
            source,
        },
    })?;
    let tasks: Vec<String> =
        serde_json::from_slice(&bytes).map_err(|source| RerunError::BadIndex {
            path: index.clone(),
            source,
        })?;
    tasks
        .into_iter()
        .enumerate()
        .map(|(i, task)| {
            let path = dir.join(format!("{i:06}.patch"));
            let patch = std::fs::read(&path).map_err(|source| RerunError::Read { path, source })?;
            Ok(TaskCommit { task, patch })
        })
        .collect()
}

/// The git memory of the block worktrees a run kept under `state`, by worktree name. A rerun
/// rebuilds a reused instance's worktree from its entry here.
pub fn read_block_memory(state: &Path) -> Result<BTreeMap<String, BlockMemory>, RerunError> {
    let mut out = BTreeMap::new();
    let dir = state.join(GIT_MEMORY_DIR).join("blocks");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(source) => {
            return Err(RerunError::Read {
                path: dir.clone(),
                source,
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|source| RerunError::Read {
            path: dir.clone(),
            source,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(memory) = read_memory_dir(&entry.path())? {
            out.insert(name, memory);
        }
    }
    Ok(out)
}

/// The blobs the partial clone of the run under `state` fetched, by id. None for a full clone,
/// and for a run that finished before these were recorded.
pub fn read_fetched_blobs(state: &Path) -> Result<Vec<String>, RerunError> {
    fetched_in(&state.join(GIT_MEMORY_DIR).join(FETCHED_BLOBS))
}

fn fetched_in(path: &Path) -> Result<Vec<String>, RerunError> {
    let listed = match std::fs::read_to_string(path) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(RerunError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    listed
        .lines()
        .map(|id| {
            let hex = matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit());
            if hex {
                Ok(id.to_owned())
            } else {
                Err(RerunError::BadObjectId {
                    path: path.to_path_buf(),
                    id: id.to_owned(),
                })
            }
        })
        .collect()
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
        name = "deep"
        kind = "command"
        command = "true"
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
    fn a_selection_deeper_than_a_blocks_own_body_names_the_block_it_sits_in() {
        let graph = compile(NESTED);
        let dir = parent_dir(&graph, &[], &[]);
        let parent = read(&dir).parent;
        assert!(matches!(
            plan(&graph, &parent, &names(&["outer/inner/deep"])),
            Err(RerunError::NestedTooDeep { outer, .. }) if outer == "outer/inner"
        ));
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
