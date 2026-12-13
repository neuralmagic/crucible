//! The order one list of tasks runs in, and the rules that order decides: shared sessions and
//! revise loops.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use crate::plan::ir::error::{Located, PlanError};
use crate::plan::ir::task::{Task, TaskKind};
use crate::plan::ir::types::TaskName;

pub(crate) fn order_list(
    list: &[Task],
    prefix: &str,
    errors: &mut Vec<(TaskName, PlanError)>,
) -> Result<Vec<usize>, Located> {
    let path = |i: usize| {
        list.get(i)
            .map_or_else(String::new, |t| format!("{prefix}{}", t.name))
    };
    let index: BTreeMap<&TaskName, usize> =
        list.iter().enumerate().map(|(i, t)| (&t.name, i)).collect();
    // Kahn's algorithm; leftovers mean a cycle. The ready set is a min-heap on the
    // declaration index so the order is deterministic and declaration-stable: ties
    // dispatch in the order the author wrote them, which the UI, the cache, and the
    // budget cutoff all depend on.
    let n = list.len();
    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, t) in list.iter().enumerate() {
        for d in &t.depends_on {
            if let Some(&j) = index.get(d) {
                indegree[i] += 1;
                dependents[j].push(i);
            }
        }
    }
    let mut ready: BinaryHeap<Reverse<usize>> =
        (0..n).filter(|&i| indegree[i] == 0).map(Reverse).collect();
    let mut topo = Vec::with_capacity(n);
    while let Some(Reverse(i)) = ready.pop() {
        topo.push(i);
        for &j in &dependents[i] {
            indegree[j] -= 1;
            if indegree[j] == 0 {
                ready.push(Reverse(j));
            }
        }
    }
    if topo.len() != n {
        let tasks: Vec<String> = (0..n).filter(|&i| indegree[i] > 0).map(path).collect();
        let names = tasks.iter().cloned().map(TaskName).collect();
        return Err(Box::new((names, PlanError::DependencyCycle { tasks })));
    }
    // One native conversation is serial, so shared sessions require an ordering path.
    let reaches = |from: usize, to: usize| {
        let mut stack = vec![from];
        let mut seen = BTreeSet::new();
        while let Some(i) = stack.pop() {
            if !seen.insert(i) {
                continue;
            }
            for dependent in &dependents[i] {
                if *dependent == to {
                    return true;
                }
                stack.push(*dependent);
            }
        }
        false
    };
    let mut sessions: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, task) in list.iter().enumerate() {
        if let Some(session) = task.session.as_deref() {
            sessions.entry(session).or_default().push(i);
        }
    }
    for (session, tasks) in sessions {
        for (offset, left) in tasks.iter().enumerate() {
            for right in &tasks[offset + 1..] {
                if !reaches(*left, *right) && !reaches(*right, *left) {
                    errors.push((
                        TaskName(path(*right)),
                        PlanError::UnorderedSession {
                            left: path(*left),
                            right: path(*right),
                            session: session.to_owned(),
                        },
                    ));
                }
            }
        }
    }
    let mut loop_of: BTreeMap<&TaskName, &TaskName> = BTreeMap::new();
    for (reviewer, t) in list.iter().enumerate() {
        let Some(revise) = &t.revise else { continue };
        let checked = (|| -> Result<(), PlanError> {
            let body: Vec<usize> = revise
                .tasks
                .iter()
                .filter_map(|target| index.get(target).copied())
                .chain([reviewer])
                .collect();
            for &target in &body[..body.len() - 1] {
                if !reaches(target, reviewer) {
                    return Err(PlanError::ReviseTargetUnreachable {
                        task: path(reviewer),
                        target: path(target),
                    });
                }
            }
            for &m in &body {
                let Some(member) = list.get(m) else { continue };
                let offending = || (path(reviewer), path(m));
                if !matches!(
                    member.task,
                    TaskKind::Agent { .. } | TaskKind::Command { .. } | TaskKind::Evaluate { .. }
                ) {
                    let (task, member_name) = offending();
                    return Err(PlanError::ReviseOnUnsupportedTask {
                        task,
                        member: member_name,
                        kind: member.task.label(),
                    });
                }
                if member.over.is_some() {
                    let (task, member) = offending();
                    return Err(PlanError::ReviseWithFanout { task, member });
                }
                if m != reviewer && member.revise.is_some() {
                    let (task, target) = offending();
                    return Err(PlanError::NestedRevise { task, target });
                }
                if let Some(other) = loop_of.insert(&member.name, &t.name) {
                    return Err(PlanError::ReviseBodiesOverlap {
                        left: format!("{prefix}{other}"),
                        right: path(reviewer),
                        member: path(m),
                    });
                }
            }
            if let Some(skipped) = (0..n).find(|&x| {
                !body.contains(&x)
                    && body.iter().any(|&from| reaches(from, x))
                    && body.iter().any(|&to| reaches(x, to))
            }) {
                return Err(PlanError::ReviseSkipsATask {
                    task: path(reviewer),
                    skipped: path(skipped),
                    body: body.iter().map(|&m| path(m)).collect(),
                });
            }
            Ok(())
        })();
        if let Err(error) = checked {
            errors.push((TaskName(path(reviewer)), error));
        }
    }
    Ok(topo)
}
