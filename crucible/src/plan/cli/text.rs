//! The plain-text listing `plan show` prints.

use std::collections::BTreeSet;

use crate::knobs::Harness;
use crate::plan::exec::Substrate;
use crate::plan::exec::runnable::runnable_set;
use crate::plan::ir::{TaskKind, ValidPlan};

/// Render the compiled plan: tasks in dependency-first order, plus the truncation verdict
/// for the given substrate caps (fail-closed preview of what `execute` would refuse).
pub fn render(plan: &ValidPlan, caps: &BTreeSet<String>) -> String {
    let p = plan.plan();
    let mut out = format!(
        "plan v{} — {} tasks, budget ${}\n",
        p.version,
        p.tasks.len(),
        p.budget.usd
    );
    if let Some(reason) = &p.reason {
        out.push_str(&format!("reason: {reason}\n"));
    }
    let runnable = runnable_set(plan, &Substrate { caps: caps.clone() });
    for t in plan.tasks_topo() {
        let ok = runnable.contains(&t.name);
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
        if let Some(session) = &t.session {
            detail.push_str(&format!(" session={session}"));
        }
        if let Some(when) = &t.when {
            detail.push_str(&format!(" when={when}"));
        }
        if let Some(timeout) = &t.timeout {
            detail.push_str(&format!(" timeout={timeout}"));
        }
        out.push_str(&format!(
            "  {:<20} {:<28} needs={:<8} {} deps: {}{}\n",
            t.name.0,
            detail,
            t.needs,
            if t.required { "required" } else { "advisory" },
            deps,
            if ok { "" } else { "  [UNRUNNABLE]" },
        ));
    }
    match plan
        .tasks_topo()
        .find(|t| t.required && !runnable.contains(&t.name))
    {
        Some(t) => out.push_str(&format!(
            "verdict: TRUNCATED — required task {} unrunnable with caps [{}]; execute would \
             refuse fail-closed\n",
            t.name,
            caps.iter().cloned().collect::<Vec<_>>().join(", ")
        )),
        None => out.push_str("verdict: runnable\n"),
    }
    out
}
