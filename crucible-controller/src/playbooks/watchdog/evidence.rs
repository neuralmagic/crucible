//! The failed run's evidence, bounded and formatted for one repair turn: the task nodes, the
//! first failures with their notes and outputs, and the tail of each failed task's transcript.
//!
//! Everything here is untrusted text produced by a run. The prompt marks it as evidence; the
//! repair turn reads it to decide what to change, never to execute anything.

#![allow(clippy::disallowed_macros)]

use anyhow::{Context, Result};
use crucible_contract::event::AgentEvent;
use crucible_contract::session::{PlanTaskWire, SessionEvent};
use serde::{Deserialize, Serialize};

/// Bytes of one failed task's transcript the repair prompt carries.
const TRANSCRIPT_BYTES_PER_TASK: usize = 8 * 1024;
/// Bytes of command output one failed task contributes.
const OUTPUT_BYTES_PER_TASK: usize = 4 * 1024;
/// Bytes of all evidence together.
const TOTAL_BYTES: usize = 48 * 1024;
/// A note or output line longer than this is cut with a marker.
const LINE_CAP: usize = 600;

/// One admitted graph node, as the plan event carried it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct GraphNode {
    pub name: String,
    pub kind: String,
    pub depends_on: Vec<String>,
    pub required: bool,
    pub stage: String,
    pub over: String,
    pub when: String,
}

/// One task the run settled, whatever its status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct TaskNode {
    pub task: String,
    pub status: String,
    pub note: String,
    pub secs: Option<f64>,
    pub cost_usd: Option<f64>,
    pub output: Option<serde_json::Value>,
}

/// One non-passing task with the evidence a repair needs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct FailedTask {
    pub task: String,
    pub status: String,
    pub note: String,
    pub blocked: Option<serde_json::Value>,
    pub output: Option<serde_json::Value>,
    pub transcript: String,
    pub output_lines: String,
}

/// The whole brief handed to the repair turn and stored on the attempt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub(crate) struct FailureBrief {
    pub run_id: String,
    pub run_status: String,
    pub shutdown_reason: String,
    pub run_cost_usd: f64,
    /// The launch key the run belongs to, when it came from a playbook launch.
    #[serde(default)]
    pub launch_key: Option<String>,
    /// The values the launch froze, so a repair knows what it must not change.
    #[serde(default)]
    pub launch_params: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub launch_max_cost: Option<f64>,
    #[serde(default)]
    pub launch_max_time: Option<String>,
    #[serde(default)]
    pub launch_draft_version: Option<i64>,
    #[serde(default)]
    pub launch_provider: Option<String>,
    #[serde(default)]
    pub launch_model: Option<String>,
    #[serde(default)]
    pub launch_dispatch_target: Option<String>,
    /// Where the run itself executed, so a reader can find its pod logs.
    #[serde(default)]
    pub run_dispatch: String,
    #[serde(default)]
    pub run_cluster: Option<String>,
    #[serde(default)]
    pub run_namespace: Option<String>,
    #[serde(default)]
    pub run_pod: Option<String>,
    pub tasks: Vec<TaskNode>,
    pub failed: Vec<FailedTask>,
    pub graph: Vec<GraphNode>,
    /// The last part of the run's engine log. Not serialized: it is prompt context, not a record
    /// worth carrying on the attempt row.
    #[serde(skip_serializing, default)]
    pub engine_log: String,
}

fn cap(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_string();
    }
    let mut cut = String::new();
    for ch in text.chars() {
        if cut.len() + ch.len_utf8() > bytes {
            break;
        }
        cut.push(ch);
    }
    cut.push('…');
    cut
}

fn clip_line(line: &str) -> String {
    if line.chars().count() <= LINE_CAP {
        line.to_string()
    } else {
        let cut: String = line.chars().take(LINE_CAP).collect();
        format!("{cut}…")
    }
}

/// Format one agent event as a line of transcript. Thinking is omitted: it is the model's private
/// reasoning and says nothing a repair needs that the tool calls do not.
fn agent_line(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::Text { delta } => (!delta.trim().is_empty()).then(|| clip_line(delta)),
        AgentEvent::Tool {
            name,
            summary,
            failed,
            ..
        } => {
            let mark = if *failed { " (failed)" } else { "" };
            Some(clip_line(&format!("tool {name}{mark}: {summary}")))
        }
        AgentEvent::Error {
            error_type,
            message,
        } => Some(clip_line(&format!("error ({error_type}): {message}"))),
        AgentEvent::Log { label, value, .. } => {
            let line = match value {
                Some(value) if !value.is_empty() => format!("{label}: {value}"),
                _ => label.clone(),
            };
            (!line.trim().is_empty()).then(|| clip_line(&line))
        }
        AgentEvent::Gate {
            phase,
            name,
            status,
            error,
        } => Some(clip_line(&format!(
            "gate {phase} {name}: {status}{}",
            error
                .as_deref()
                .map(|e| format!(" — {e}"))
                .unwrap_or_default()
        ))),
        AgentEvent::Retry {
            attempt,
            max,
            error,
        } => Some(clip_line(&format!("retry {attempt}/{max}: {error}"))),
        _ => None,
    }
}

/// Read a run's stored session and fold the events belonging to `failed` into per-task
/// transcripts and command-output tails. The session is append-only NDJSON; an undecodable line
/// (a session written by another engine version) is skipped rather than failing the brief.
fn fold_session(
    session: &str,
    failed: &[String],
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
) {
    use std::collections::BTreeMap;
    let mut transcripts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut outputs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let failed: std::collections::BTreeSet<&str> = failed.iter().map(String::as_str).collect();
    for line in session.lines() {
        let Ok(event) = serde_json::from_str::<SessionEvent>(line) else {
            continue;
        };
        match event {
            SessionEvent::TaskAgent { task, event, .. } => {
                if !failed.contains(task.as_str()) {
                    continue;
                }
                if let Some(line) = agent_line(&event) {
                    transcripts.entry(task).or_default().push(line);
                }
            }
            SessionEvent::TaskOutput { task, lines, .. } => {
                if !failed.contains(task.as_str()) {
                    continue;
                }
                let entry = outputs.entry(task).or_default();
                for line in lines {
                    entry.push(clip_line(&line));
                }
            }
            _ => {}
        }
    }
    let join_tail = |lines: Vec<String>, bytes: usize| -> String {
        let mut out = Vec::new();
        let mut used = 0;
        for line in lines.into_iter().rev() {
            let cost = line.len() + 1;
            if used + cost > bytes {
                break;
            }
            used += cost;
            out.push(line);
        }
        out.reverse();
        out.join("\n")
    };
    (
        transcripts
            .into_iter()
            .map(|(task, lines)| (task, join_tail(lines, TRANSCRIPT_BYTES_PER_TASK)))
            .collect(),
        outputs
            .into_iter()
            .map(|(task, lines)| (task, join_tail(lines, OUTPUT_BYTES_PER_TASK)))
            .collect(),
    )
}

fn parse_graph(graph_json: &str) -> Vec<GraphNode> {
    serde_json::from_str::<Vec<PlanTaskWire>>(graph_json)
        .unwrap_or_default()
        .into_iter()
        .map(|task| GraphNode {
            name: task.name,
            kind: task.kind,
            depends_on: task.depends_on,
            required: task.required,
            stage: task.stage,
            over: task.over,
            when: task.when,
        })
        .collect()
}

fn parse_shutdown(session: &str) -> String {
    session
        .lines()
        .filter_map(|line| serde_json::from_str::<SessionEvent>(line).ok())
        .find_map(|event| match event {
            SessionEvent::Shutdown { reason, .. } => Some(reason),
            _ => None,
        })
        .unwrap_or_default()
}

/// The last `bytes` of `text`, cut at a character boundary and marked.
fn tail(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_string();
    }
    let mut start = text.len() - bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

/// Collect the brief for one terminal run. The run row supplies the status and cost; the stored
/// plan supplies the graph; the task rows and session supply the failures and their context.
pub(crate) async fn collect(db: &crate::client::Db, run_id: &str) -> Result<FailureBrief> {
    let run = crate::runs::store::get_run(db.pool(), run_id)
        .await?
        .with_context(|| format!("no run {run_id} to diagnose"))?;
    let session = crate::runs::blob_store::get_run_session(db.pool(), run_id)
        .await?
        .unwrap_or_default();
    let graph = match crate::runs::task_results::latest_run_plan(db.pool(), run_id).await? {
        Some(plan) => parse_graph(&plan.graph_json),
        None => Vec::new(),
    };
    let results = crate::runs::task_results::list_task_results(db.pool(), run_id).await?;
    let tasks: Vec<TaskNode> = results
        .iter()
        .map(|task| TaskNode {
            task: task.task.clone(),
            status: task.status.clone(),
            note: task.note.clone(),
            secs: task.secs,
            cost_usd: task.cost_usd,
            output: task.output.clone(),
        })
        .collect();
    let failures: Vec<&crate::runs::model::TaskResult> = results
        .iter()
        .filter(|task| {
            matches!(
                task.status.as_str(),
                "fail" | "transport" | "blocked" | "truncated" | "not_taken"
            )
        })
        .collect();
    let failed_names: Vec<String> = failures.iter().map(|task| task.task.clone()).collect();
    let (transcripts, outputs) = fold_session(&session, &failed_names);
    let mut failed: Vec<FailedTask> = failures
        .iter()
        .map(|task| FailedTask {
            task: task.task.clone(),
            status: task.status.clone(),
            note: cap(&task.note, LINE_CAP),
            blocked: task
                .blocked
                .as_ref()
                .and_then(|b| serde_json::to_value(b).ok()),
            output: task.output.clone(),
            transcript: transcripts.get(&task.task).cloned().unwrap_or_default(),
            output_lines: outputs.get(&task.task).cloned().unwrap_or_default(),
        })
        .collect();
    // Bound the whole brief: failures keep their place, but the transcript tails shrink together.
    let mut total: usize = failed
        .iter()
        .map(|task| task.transcript.len() + task.output_lines.len())
        .sum();
    while total > TOTAL_BYTES {
        let Some(longest) = failed
            .iter_mut()
            .max_by_key(|task| task.transcript.len() + task.output_lines.len())
        else {
            break;
        };
        if longest.transcript.is_empty() && longest.output_lines.is_empty() {
            break;
        }
        total -= longest.transcript.len() + longest.output_lines.len();
        if longest.transcript.len() >= longest.output_lines.len() {
            longest.transcript = cap(&longest.transcript, longest.transcript.len() / 2);
        } else {
            longest.output_lines = cap(&longest.output_lines, longest.output_lines.len() / 2);
        }
        total += longest.transcript.len() + longest.output_lines.len();
    }
    let launch_key = run.issue.clone();
    let mut launch_params = std::collections::BTreeMap::new();
    let mut launch_max_cost = None;
    let mut launch_max_time = None;
    let mut launch_draft_version = None;
    let mut launch_provider = None;
    let mut launch_model = None;
    let mut launch_dispatch_target = None;
    if let Some(key) = launch_key.as_deref() {
        if let Ok(Some(launch)) = crate::launches::store::get_playbook_launch(db.pool(), key).await
        {
            launch_params = launch.params.iter().cloned().collect();
            launch_max_cost = Some(launch.max_cost);
            launch_max_time = Some(launch.max_time.as_str().to_string());
            launch_draft_version = launch.draft_version;
        }
        if let Ok(Some(issue)) = crate::issues::store::get_issue(db.pool(), key).await {
            launch_provider = issue.agent_provider.clone();
            launch_model = issue.agent_model.clone();
            launch_dispatch_target = issue.dispatch_target.clone();
        }
    }
    let engine_log = crate::runs::blob_store::get_run_engine_log(db.pool(), run_id)
        .await
        .ok()
        .flatten()
        .map(|log| tail(&log, 4 * 1024))
        .unwrap_or_default();
    Ok(FailureBrief {
        run_id: run_id.to_string(),
        run_status: run.status.clone(),
        shutdown_reason: parse_shutdown(&session),
        run_cost_usd: run.cost_usd.unwrap_or(0.0),
        launch_key,
        launch_params,
        launch_max_cost,
        launch_max_time,
        launch_draft_version,
        launch_provider,
        launch_model,
        launch_dispatch_target,
        run_dispatch: run.dispatch.as_str().to_string(),
        run_cluster: Some(run.location.cluster.clone()),
        run_namespace: run.location.namespace.clone(),
        run_pod: run.pod.clone(),
        tasks,
        failed,
        graph,
        engine_log,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_keeps_the_tail_and_cuts_old_lines() {
        let events: Vec<String> = (0..3000)
            .map(|i| {
                serde_json::json!({
                    "kind": "task_agent",
                    "task": "draft",
                    "attempt": 1,
                    "event": {"kind": "text", "delta": format!("line {i}")},
                })
                .to_string()
            })
            .collect();
        let session = events.join("\n");
        let (transcripts, _) = fold_session(&session, &["draft".to_string()]);
        let transcript = &transcripts["draft"];
        assert!(transcript.contains("line 2999"), "{transcript}");
        assert!(
            !transcript.contains("line 0\n"),
            "the oldest lines fall off"
        );
        assert!(transcript.len() <= TRANSCRIPT_BYTES_PER_TASK + 4);
    }

    #[test]
    fn only_failed_tasks_contribute_evidence() {
        let session = [
            serde_json::json!({
                "kind": "task_output", "task": "build", "attempt": 1,
                "stream": "stdout", "lines": ["failed line"]
            }),
            serde_json::json!({
                "kind": "task_output", "task": "lint", "attempt": 1,
                "stream": "stdout", "lines": ["passing noise"]
            }),
        ]
        .map(|v| v.to_string())
        .join("\n");
        let (_, outputs) = fold_session(&session, &["build".to_string()]);
        assert_eq!(
            outputs.get("build").map(String::as_str),
            Some("failed line")
        );
        assert!(!outputs.contains_key("lint"));
    }

    #[test]
    fn a_shutdown_reason_is_read_from_the_last_shutdown_line() {
        let session = serde_json::json!({
            "kind": "shutdown", "outcome": "error", "reason": "task build failed"
        })
        .to_string();
        assert_eq!(parse_shutdown(&session), "task build failed");
    }
}
