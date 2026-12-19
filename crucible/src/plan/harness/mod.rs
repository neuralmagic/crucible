//! The real-harness runner. `Agent` tasks execute through [`crate::agent::run_turn`], the
//! same path the loop uses (local claude, openshell, or the free `command` backend),
//! with the task's harness/model/effort overriding the manifest's `[agent]` defaults.
//! `Command` tasks run in the workspace via the shell runner.
//!
//! Result contract: the turn writes its structured output to `PLAN_TASK_RESULT.json` in the
//! workspace root; the runner drains it (read + remove) after the turn, like the loop drains
//! its sentinel files. No file, no pass.

pub(crate) mod prepare;
#[cfg(test)]
mod tests;
mod turn;

use crate::args::{Args, Paths};
use crate::plan::attempt::Attempt;
use crate::plan::harness::prepare::{
    RESULT_FILE, agent_knobs, agent_prompt, enter_sandbox, resolved_agent, task_tokens,
};
use crate::plan::harness::turn::{TurnCx, agent_turn, repaired};
use crate::plan::ir::{Task, TaskKind};
use crate::plan::runner::ShellRunner;
use crate::plan::task_runner::TaskRunner;
use crate::plan::workspace_runner::{Dispatch, Job, WorkspaceRunner};
use crucible_contract::TransportCause;

/// The full engine's runner: `Agent` tasks through the harness, the rest through the shell.
pub type HarnessRunner = WorkspaceRunner<Args>;

impl Dispatch for Args {
    fn prepare(&mut self) {
        self.compile_secret_rules();
    }

    fn run_in(&self, paths: &Paths, task: &Task, job: Job<'_>) -> Attempt {
        run_in(self, paths, task, job)
    }

    fn task_agent(&self, task: &Task) -> Option<crucible_contract::session::TaskAgent> {
        resolved_agent(self, task)
    }
}

/// One task against a specific workspace. `Command` tasks go to the shell runner; `Agent`
/// tasks run through the real [`crate::agent::run_turn`] with the task's knob overrides.
fn run_in(args: &Args, paths: &Paths, task: &Task, job: Job<'_>) -> Attempt {
    if let Err(error) = crate::plan::ir::execution::require_local(task, "the harness runner") {
        return Attempt::failed(0.0, error.to_string());
    }
    if matches!(
        task.execution,
        Some(crucible_contract::execution::Execution::Container { .. })
    ) {
        use crucible_contract::agent_servers::{LocalServer, Transport};
        let servers = match crate::openshell::agent_servers::AgentServers::from_env() {
            Ok(servers) => servers,
            Err(error) => {
                return Attempt::failed(
                    0.0,
                    format!(
                        "container task {} cannot resolve host service declarations: {error}",
                        task.name
                    ),
                );
            }
        };
        let service = if !args.workflow_servers.is_empty() {
            Some("workflow MCP servers")
        } else if servers.iter().any(|granted| {
            matches!(
                granted.server.transport,
                Transport::Local(LocalServer::Git(_))
            )
        }) {
            Some("GitHub")
        } else if args.buildit_socket.is_some()
            && servers.iter().any(|granted| {
                matches!(
                    granted.server.transport,
                    Transport::Local(LocalServer::Buildit(_))
                )
            })
        {
            Some("buildit socket")
        } else if crucible::openshell::kueue_tunnel::ProxyConfig::from_env().is_some() {
            Some("Kueue tunnel")
        } else {
            None
        };
        if let Some(service) = service {
            return Attempt::failed(
                0.0,
                crate::plan::ir::execution::ExecutionRefused::Service {
                    task: task.name.0.clone(),
                    service,
                }
                .to_string(),
            );
        }
    }
    let Job {
        attempt,
        inputs,
        deadline,
        budget_left,
        lane,
    } = job;
    let (prompt, harness, model, effort, sandbox) = match &task.task {
        TaskKind::Agent {
            prompt,
            harness,
            model,
            effort,
            sandbox,
            ..
        } => (prompt, harness, model, effort, sandbox),
        TaskKind::Command { .. }
        | TaskKind::Evaluate { .. }
        | TaskKind::Route { .. }
        | TaskKind::Report { .. } => {
            let buildit_socket = match task.task {
                TaskKind::Command { .. } | TaskKind::Evaluate { .. } => {
                    match crate::openshell::agent_servers::run_buildit(args.buildit_socket.as_ref())
                    {
                        Ok(socket) => socket,
                        Err(e) => {
                            return Attempt::transport(TransportCause::Other, format!("{e:#}"));
                        }
                    }
                }
                _ => None,
            };
            let github = match task.task {
                TaskKind::Command { .. } | TaskKind::Evaluate { .. } => {
                    match crate::openshell::agent_servers::run_git() {
                        Ok(github) => github,
                        Err(e) => {
                            return Attempt::transport(TransportCause::Other, format!("{e:#}"));
                        }
                    }
                }
                _ => false,
            };
            let kueue_tunnel_proxy = match task.task {
                TaskKind::Command { .. } | TaskKind::Evaluate { .. } => {
                    match crucible::openshell::kueue_tunnel::ensure_running() {
                        Ok(tunnel) => tunnel.map(|t| t.local_proxy_url),
                        Err(e) => {
                            return Attempt::transport(TransportCause::Other, format!("{e:#}"));
                        }
                    }
                }
                _ => None,
            };
            let tokens = match task.task {
                TaskKind::Command { .. } | TaskKind::Evaluate { .. } => {
                    match task_tokens(&args.workflow_servers, &task.name.0) {
                        Ok(tokens) => tokens,
                        Err(e) => {
                            return Attempt::transport(TransportCause::Other, e.to_string());
                        }
                    }
                }
                _ => None,
            };
            let mut shell = ShellRunner {
                workdir: paths.workspace.clone(),
                agent_cmd: None,
                env: args.workflow_env.clone(),
                buildit_socket,
                kueue_tunnel_proxy,
                github,
                task_servers: tokens
                    .as_ref()
                    .map(|t| t.servers().to_vec())
                    .unwrap_or_default(),
                model_route: Some(crate::plan::route::model_attempt_from_env),
                confine: Some(crate::plan::confine::Confinement::engine(
                    &paths.state,
                    std::env::var_os(crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET)
                        .as_deref()
                        .map(std::path::Path::new),
                )),
            };
            return if task.in_prepared_worktree() {
                shell.run_in_prepared_worktree(task, inputs, deadline, lane)
            } else {
                shell.run(task, attempt, inputs, lane)
            };
        }
        TaskKind::TopK { .. } => {
            return Attempt::failed(0.0, "reducer task reached the runner".to_string());
        }
        TaskKind::Block(_) => {
            return Attempt::failed(0.0, "block task reached the runner".to_string());
        }
        TaskKind::Call { alias, .. } => {
            return Attempt::failed(
                0.0,
                format!("call {alias} refused: this engine does not dispatch call targets yet"),
            );
        }
    };

    let input_redactor = crucible_harness::redact::Redactor::with_rules(args.secret_rules.clone());
    for (name, value) in &args.env {
        if args.relayed_secrets.values().any(|env| env == name) {
            input_redactor.add(value);
        }
    }
    // Per-task knob overrides on a cloned Args: the heterogeneity axis.
    let mut args = agent_knobs(args, *harness, model.as_ref(), *effort);
    // Name the task to the turn. A deterministic stand-in needs to know which task it is
    // without matching prompt prose, and a real harness gets it for free in its transcript.
    args.env
        .push((crate::plan::TASK_NAME_ENV.to_string(), task.name.0.clone()));
    if let Some(interactive) = &mut args.interactive {
        if interactive.matches_task(&task.name.0) {
            interactive.task_name = task.name.0.clone();
        } else {
            args.interactive = None;
        }
    }
    if let Some(name) = sandbox
        && let Err(err) = enter_sandbox(&mut args, name)
    {
        return Attempt::failed(0.0, err.to_string());
    }
    if let Err(e) = crate::cli::workspace::install_toolbox(
        paths,
        &args.workflow_toolbox_exclude,
        args.harness().spec().skills_dir,
    ) {
        return Attempt::transport(
            TransportCause::Workspace,
            format!("installing the task toolbox failed: {e:#}"),
        );
    }

    let named_inputs = match crate::plan::input_delivery::stage(task, inputs, &paths.workspace) {
        Ok(staged) => staged,
        Err(error) => return Attempt::failed(0.0, format!("preparing named inputs: {error:#}")),
    };
    if let Some(staged) = &named_inputs {
        args.env.retain(|(key, _)| {
            ![
                crate::plan::INPUTS_ENV,
                crate::plan::INPUTS_FILE_ENV,
                crate::plan::input_delivery::ENV,
            ]
            .contains(&key.as_str())
        });
        args.env.push((
            crate::plan::input_delivery::ENV.to_owned(),
            if args.agent_backend.is_sandboxed() {
                staged.relative().to_string_lossy().into_owned()
            } else {
                staged.path().to_string_lossy().into_owned()
            },
        ));
    }
    let prepared_prompt = match &named_inputs {
        Some(staged) => Ok(format!(
            "{prompt}\n\n## Task inputs\n\n{}\n\n## Result contract\n\nWrite your final result as a single JSON object to `{RESULT_FILE}` in the workspace root.",
            staged.prompt(&input_redactor)
        )),
        None => agent_prompt(prompt, inputs, &paths.workspace),
    };
    let full_prompt = match prepared_prompt {
        Ok(p) => p,
        Err(e) => return Attempt::failed(0.0, format!("preparing task prompt failed: {e:#}")),
    };

    let ledgered = task.session.is_some();
    let session =
        match crate::agent::agent_session::prepare_named(&paths.state, task.session.as_deref()) {
            Ok(Some(turn)) => Some(turn),
            Ok(None) if task.repair > 0 => Some(crate::agent::agent_session::SessionTurn {
                logical_name: task.name.0.clone(),
                provider_id: uuid::Uuid::now_v7().to_string(),
                completed_turns: 0,
            }),
            Ok(None) => None,
            Err(note) => return Attempt::transport(TransportCause::Workspace, note),
        };
    let cx = TurnCx {
        args: &args,
        paths,
        name: &task.name.0,
        deadline,
        ledgered,
        lane,
    };
    let (cost, end) = agent_turn(&cx, &full_prompt, session.as_ref(), 0.0);
    let attempt = end.into_attempt(cost);
    match session {
        Some(session) if task.repair > 0 => repaired(&cx, task, session, attempt, budget_left),
        _ => attempt,
    }
}
