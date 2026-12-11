//! Which tasks a substrate can run, through every block's lists.

use std::collections::BTreeSet;

use crate::plan::exec::types::Substrate;
use crate::plan::ir::scope::resolve_path;
use crate::plan::ir::{Join, Stage, TaskName, ValidPlan};

/// The tasks that can run on this substrate. Runnability is transitive: `needs` satisfied and
/// every dependency runnable. Computed for the whole plan before anything dispatches, so
/// truncation costs zero spend; the CLI preview folds the same set so it can't drift.
pub fn runnable_set<'a>(plan: &'a ValidPlan, substrate: &Substrate) -> BTreeSet<&'a TaskName> {
    runnable_roots(plan, &runnable_paths(plan, substrate))
}

pub fn runnable_roots<'a>(plan: &'a ValidPlan, paths: &BTreeSet<String>) -> BTreeSet<&'a TaskName> {
    plan.tasks_topo()
        .filter(|t| paths.contains(t.name.as_str()))
        .map(|t| &t.name)
        .collect()
}

pub fn runnable_paths(plan: &ValidPlan, substrate: &Substrate) -> BTreeSet<String> {
    let placed = plan.walk();
    let every: BTreeSet<&str> = placed.iter().map(|p| p.path.as_str()).collect();
    let mut runnable: BTreeSet<String> = BTreeSet::new();
    for p in &placed {
        let t = p.task;
        let resolved = |d: &TaskName| {
            resolve_path(&every, p.parent.as_deref(), d)
                .is_some_and(|path| runnable.contains(&path))
        };
        let deps_runnable = match t.join {
            Join::All => t.depends_on.iter().all(resolved),
            // A lossy join remains runnable if any dependency can run.
            Join::Passed => t.depends_on.iter().any(resolved),
            // A settled join imposes no runnability condition: a reporting tip stays reachable
            // on a substrate that cannot run the half of the graph it reports on.
            Join::Settled => true,
        };
        let enclosing = p.parent.as_ref().is_none_or(|b| runnable.contains(b));
        if enclosing && substrate.supports(&t.needs) && deps_runnable {
            runnable.insert(p.path.clone());
        }
    }
    runnable
}

pub fn truncated_at(plan: &ValidPlan, runnable: &BTreeSet<String>) -> Option<TaskName> {
    let mut required: BTreeSet<String> = BTreeSet::new();
    for p in plan.walk() {
        let held = p.task.required
            && p.task.stage == Stage::Iteration
            && p.parent.as_ref().is_none_or(|b| required.contains(b));
        if !held {
            continue;
        }
        if !runnable.contains(&p.path) {
            return Some(TaskName(p.path));
        }
        required.insert(p.path);
    }
    None
}
