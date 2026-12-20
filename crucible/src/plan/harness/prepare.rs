use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use serde_json::Value;

use crate::args::Args;
use crate::knobs::{Harness, ReasoningEffort};
use crate::plan::STAGED_INPUTS;
use crate::plan::ir::{Task, TaskKind, TaskName};
use crate::plan::workspace_runner::{confined, engine_mode};

pub(crate) const RESULT_FILE: &str = "PLAN_TASK_RESULT.json";

/// Upstream results larger than this reach an agent as a file instead of inline in its prompt.
const MAX_INLINE_INPUTS_BYTES: usize = 64 * 1024;

/// An agent task's whole prompt: its own, then its inputs, then the result contract. History
/// leaves the inputs JSON and reaches the prompt only inside the external-input markers.
pub(crate) fn agent_prompt(
    prompt: &str,
    inputs: &BTreeMap<TaskName, Value>,
    workspace: &Path,
) -> anyhow::Result<String> {
    let history_key = TaskName::reserved(crate::plan::ir::HISTORY_INPUT);
    let mut upstream = inputs.clone();
    let history = upstream.remove(&history_key);
    let inputs_json =
        serde_json::to_string_pretty(&upstream).context("serializing upstream task results")?;

    let inputs_section = if inputs_json.len() > MAX_INLINE_INPUTS_BYTES {
        let declared = format!("{STAGED_INPUTS}/.task-results.json");
        let path = confined(workspace, &declared).map_err(anyhow::Error::msg)?;

        std::fs::create_dir_all(workspace.join(STAGED_INPUTS))
            .context("creating the agent inputs directory")?;
        engine_mode(&path);
        std::fs::write(&path, &inputs_json).context("writing complete agent task inputs")?;

        let mut permissions = std::fs::metadata(&path)
            .context("reading agent input file permissions")?
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions)
            .context("making agent task inputs read-only")?;

        format!(
            "Full upstream task results are in `{declared}` ({} bytes). Read and query this JSON file as needed; it contains every upstream result.",
            inputs_json.len(),
        )
    } else {
        format!("Upstream task results, as JSON:\n\n{inputs_json}")
    };

    let history_section = match history {
        Some(history) => crate::plan::history::history_section(&history)
            .context("rendering agent task history")?,
        None => String::new(),
    };
    Ok(format!(
        "{prompt}\n\n## Task inputs\n\n{inputs_section}\n\n\
         {history_section}## Result contract\n\nWhen done, write your final result as a single \
         JSON object to `{RESULT_FILE}` in the workspace root. The run is graded on that file."
    ))
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum SandboxError {
    #[error(
        "task runs in sandbox {name:?}, which only the openshell backend provides; this run's \
         backend is {backend}"
    )]
    NotOpenshell { name: String, backend: String },
    #[error("task names sandbox {name:?}, which the manifest does not declare")]
    Undeclared { name: String },
}

/// Point a turn at its named sandbox: the profile's image, its endpoints added to the pack's
/// egress, and every relayed secret, relay file, and MCP server it does not list withheld.
pub(crate) fn enter_sandbox(args: &mut Args, name: &str) -> Result<(), SandboxError> {
    if !args.agent_backend.is_sandboxed() {
        return Err(SandboxError::NotOpenshell {
            name: name.to_string(),
            backend: args.agent_backend.as_str().to_string(),
        });
    }
    let Some(profile) = args.sandboxes.get(name).cloned() else {
        return Err(SandboxError::Undeclared {
            name: name.to_string(),
        });
    };
    let withheld: std::collections::BTreeSet<&str> = args
        .relayed_secrets
        .iter()
        .filter(|(secret, _)| !profile.secrets.contains(secret))
        .map(|(_, env)| env.as_str())
        .collect();
    args.env.retain(|(key, _)| !withheld.contains(key.as_str()));
    args.relay
        .retain(|relay| profile.relays.contains(&relay.dest));
    if let Some(backend) = profile.backend {
        args.agent_backend = backend;
    }
    args.mcp_scope = profile.mcp;
    if !profile.image.trim().is_empty() {
        args.sandbox_image = Some(profile.image.trim().to_string());
    }
    if let Some(template) = profile
        .actor_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.substrate_actor_template = Some(template.to_string());
    }
    if let Some(pool) = profile
        .worker_pool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.substrate_worker_pool = Some(pool.to_string());
    }
    for endpoint in profile.endpoints {
        if !args.openshell.endpoints.contains(&endpoint) {
            args.openshell.endpoints.push(endpoint);
        }
    }
    for binary in profile.binaries {
        if !args.openshell.binaries.contains(&binary) {
            args.openshell.binaries.push(binary);
        }
    }
    for ro in profile.read_only_paths {
        if !args.openshell.read_only_paths.contains(&ro) {
            args.openshell.read_only_paths.push(ro);
        }
    }
    Ok(())
}

/// The run's agent knobs with a task's own applied over them.
pub(crate) fn agent_knobs(
    args: &Args,
    harness: Option<Harness>,
    model: Option<&String>,
    effort: Option<ReasoningEffort>,
) -> Args {
    let mut args = args.clone();
    if harness.is_some() {
        args.harness = harness;
    }
    if let Some(m) = model {
        args.model = Some(m.clone());
    }
    if effort.is_some() {
        args.reasoning_effort = effort;
    }
    args
}

/// What a task's attempts run on, as the result event reports it. None for a task that runs no
/// agent and for one whose knobs do not parse. The model comes off the backend rather than off
/// `Args`, so a harness with a model slot of its own reports what it hands the turn. An unset
/// effort stays empty rather than naming a default the harness may not use.
pub(crate) fn resolved_agent(
    args: &Args,
    task: &Task,
) -> Option<crucible_contract::session::TaskAgent> {
    let knobs = match &task.task {
        TaskKind::Agent {
            harness,
            model,
            effort,
            ..
        } => (*harness, model.as_ref(), *effort),
        _ => return None,
    };
    let args = agent_knobs(args, knobs.0, knobs.1, knobs.2);
    let backend = crate::agent::harness::backend(args.harness());
    Some(crucible_contract::session::TaskAgent {
        harness: args.harness().as_str().to_string(),
        model: backend.model(&args.turn_agent()).to_string(),
        effort: args
            .reasoning_effort
            .map(|e| e.as_flag().to_string())
            .unwrap_or_default(),
    })
}

/// Tokens for `task` to each of `[workflow].servers`, kept fresh until dropped; none when the
/// pack names no servers.
pub(crate) fn task_tokens(
    state: &Path,
    servers: &[crucible_contract::agent_servers::ServerName],
    task: &str,
) -> Result<Option<crate::plan::task_tokens::TaskTokens>, crate::plan::task_tokens::TaskTokenError>
{
    use crate::plan::task_tokens::{TaskTokens, TokenEndpoint, wanted};
    if servers.is_empty() {
        return Ok(None);
    }
    let wanted = wanted(servers)?;
    TaskTokens::grant_in(
        &state.join("task-tokens"),
        TokenEndpoint::from_env()?,
        wanted,
        task,
    )
    .map(Some)
}
