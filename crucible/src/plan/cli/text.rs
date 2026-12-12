//! The plain-text listing `plan show` prints.

use std::collections::BTreeSet;

use crate::knobs::Harness;
use crate::plan::exec::Substrate;
use crate::plan::exec::runnable::{runnable_paths, truncated_at};
use crate::plan::ir::{TaskKind, ValidPlan};

/// Render the compiled plan: tasks in dependency-first order, plus the truncation verdict
/// for the given substrate caps (fail-closed preview of what `execute` would refuse).
pub fn render(plan: &ValidPlan, caps: &BTreeSet<String>) -> String {
    let p = plan.plan();
    let mut out = format!(
        "plan v{} — {} tasks, budget ${}\n",
        p.version,
        plan.walk().len(),
        p.budget.usd
    );
    if let Some(reason) = &p.reason {
        out.push_str(&format!("reason: {reason}\n"));
    }
    let runnable = runnable_paths(plan, &Substrate { caps: caps.clone() });
    for placed in plan.walk() {
        let t = placed.task;
        let ok = runnable.contains(&placed.path);
        let deps = if t.depends_on.is_empty() {
            "-".to_string()
        } else {
            t.depends_on
                .iter()
                .map(|d| d.0.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut detail = match &t.task {
            TaskKind::Agent { model, harness, .. } => format!(
                "agent[{}/{}]",
                harness.map_or("default", Harness::as_str),
                model.as_deref().unwrap_or("default")
            ),
            TaskKind::Command { command } => format!("command[{command}]"),
            TaskKind::Evaluate {
                command,
                threshold,
                direction,
            } => format!(
                "evaluate[{command}]{}",
                threshold
                    .zip(*direction)
                    .map(|(value, direction)| format!(" {direction:?} {value}"))
                    .unwrap_or_default()
            ),
            TaskKind::TopK { k, .. } => format!("top_k[k={k}]"),
            TaskKind::Route { questions, decider } => format!(
                "route[{}; {}]",
                questions
                    .keys()
                    .map(|q| q.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                match decider {
                    crate::plan::ir::Decider::Model { min_confidence, .. } =>
                        format!("model >= {min_confidence}"),
                    crate::plan::ir::Decider::Output { task } => format!("from {task}"),
                    crate::plan::ir::Decider::Human { .. } => "human".to_string(),
                }
            ),
            TaskKind::Report { .. } => "report".to_string(),
            TaskKind::Call { alias, target, .. } => format!("call[{alias} {target}]"),
            TaskKind::Engine { .. } => t.task.label().to_string(),
            TaskKind::Block(block) => {
                let members: Vec<&str> = block.members().map(|t| t.name.as_str()).collect();
                format!("block[{}]", members.join(", "))
            }
        };
        if let Some(section) = placed.section {
            detail.push_str(&format!(" section={}", section.as_str()));
        }
        if let Some(over) = &t.over {
            detail.push_str(&format!(
                " over={over} max={}",
                t.max_fanout
                    .map_or_else(|| "default".into(), |n| n.to_string())
            ));
        }
        if let Some(looping) = t.block().and_then(|b| b.looping.as_ref()) {
            detail.push_str(&format!(
                " again={} rounds={} duration={}",
                looping.again,
                looping
                    .rounds
                    .map_or_else(|| "run ceiling".into(), |n| n.to_string()),
                looping
                    .duration
                    .map_or_else(|| "run ceiling".into(), |d| d.to_string())
            ));
        }
        if let Some(session) = &t.session {
            detail.push_str(&format!(" session={session}"));
        }
        if let Some(when) = &t.when {
            detail.push_str(&format!(" when={when}"));
        }
        if let Some(timeout) = &t.timeout {
            detail.push_str(&format!(" timeout={timeout}"));
        }
        if let Some(crucible_contract::execution::Execution::Container { image, .. }) = &t.execution
        {
            detail.push_str(&format!(" image={image}"));
        }
        if let Some(execution) = &t.execution {
            if let Some(directory) = execution.working_dir() {
                detail.push_str(&format!(" cwd={}", directory.as_str()));
            }
            if let Some(resources) = execution.resources() {
                for (label, amounts) in [
                    ("requests", resources.requests()),
                    ("limits", resources.limits()),
                ] {
                    if let Some(cpu) = amounts.cpu_millis {
                        detail.push_str(&format!(" {label}.cpu_millis={cpu}"));
                    }
                    if let Some(memory) = amounts.memory_mib {
                        detail.push_str(&format!(" {label}.memory_mib={memory}"));
                    }
                }
            }
        }
        out.push_str(&format!(
            "  {:<20} {:<28} needs={:<8} {} deps: {}{}\n",
            placed.path,
            detail,
            t.needs,
            if t.required { "required" } else { "advisory" },
            deps,
            if ok { "" } else { "  [UNRUNNABLE]" },
        ));
    }
    match truncated_at(plan, &runnable) {
        Some(t) => out.push_str(&format!(
            "verdict: TRUNCATED — required task {} unrunnable with caps [{}]; execute would \
             refuse fail-closed\n",
            t,
            caps.iter().cloned().collect::<Vec<_>>().join(", ")
        )),
        None => out.push_str("verdict: runnable\n"),
    }
    out
}

pub fn explain(plan: &ValidPlan, caps: &BTreeSet<String>) -> String {
    let mut out = render(plan, caps);
    let placed = plan.walk();
    let every = placed.iter().map(|p| p.path.as_str()).collect();
    for p in &placed {
        let dependencies: Vec<_> = p
            .task
            .depends_on
            .iter()
            .filter_map(|d| crate::plan::ir::scope::resolve_path(&every, p.parent.as_deref(), d))
            .collect();
        out.push_str(&format!(
            "\n{}\n  dependencies: {}\n",
            p.path,
            if dependencies.is_empty() {
                "-".into()
            } else {
                dependencies.join(", ")
            }
        ));
        let mut scope = p.parent.as_deref();
        while let Some(parent) = scope {
            let Some(owner) = placed.iter().find(|owner| owner.path == parent) else {
                break;
            };
            let list = match (&owner.parent, owner.section) {
                (Some(path), Some(section)) => crate::plan::ir::scope::ListId::Block {
                    path: path.clone(),
                    section,
                },
                _ => crate::plan::ir::scope::ListId::Root,
            };
            let inherited: Vec<_> = placed
                .iter()
                .filter(|source| {
                    source.parent == owner.parent
                        && source.section == owner.section
                        && plan.inherits(&list, &owner.task.name, &source.task.name)
                })
                .map(|source| source.path.as_str())
                .collect();
            out.push_str(&format!(
                "  inherited via {parent}: {}\n",
                if inherited.is_empty() {
                    "-".into()
                } else {
                    inherited.join(", ")
                }
            ));
            if let Some(looping) = owner.task.block().and_then(|b| b.looping.as_ref()) {
                out.push_str(&format!(
                    "  loop {parent}: again={}, rounds={}, duration={}\n",
                    looping.again,
                    looping
                        .rounds
                        .map_or_else(|| "run ceiling".into(), |n| n.to_string()),
                    looping
                        .duration
                        .map_or_else(|| "run ceiling".into(), |d| d.to_string())
                ));
            }
            scope = owner.parent.as_deref();
        }
        if let Some(block) = p.task.block() {
            for (name, reference) in &block.exports {
                out.push_str(&format!("  exports {} = {}/{reference}\n", name.0, p.path));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::plan::cli::text::render;
    use crate::plan::ir::Plan;
    use std::collections::BTreeSet;

    #[test]
    fn a_required_nested_capability_is_named_before_execution() {
        let plan = Plan::from_json_str(r#"{"version":1,"budget":{"usd":1},"task":[{"name":"outer","kind":"block","task":[{"name":"gpu","kind":"command","command":"true","needs":"gpu"}]}]}"#).unwrap().validate().unwrap();
        let shown = render(&plan, &BTreeSet::new());
        assert!(shown.contains("2 tasks"), "{shown}");
        assert!(
            shown.contains("required task outer/gpu unrunnable"),
            "{shown}"
        );
        assert!(!shown.contains("verdict: runnable"));
        assert!(render(&plan, &BTreeSet::from(["gpu".into()])).contains("verdict: runnable"));
    }
}
