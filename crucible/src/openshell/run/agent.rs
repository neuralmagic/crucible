use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::harness::{SandboxLayout, backend};
use crate::args::SandboxTurn;
use crate::openshell::grpc::Gateway;
use crate::openshell::run::error::OpenshellCliError;
use crate::openshell::run::progress::{CostMeter, stage};
use crate::openshell::run::transcript::newest_transcript_path;
use crate::openshell::run::transfer::{run_os, write_temp};
use crate::openshell::{grpc, provider, sandbox};
use anyhow::{Context, Result};
use crucible::harness::{AuthProvider, TranscriptLocator};
use crucible_harness::otel::OtelCollector;
use crucible_harness::redact::Redactor;
use tokio_util::sync::CancellationToken;

/// Fetch the sandbox's recent supervisor log lines and replay every policy-denial through the
/// sink (the network proxy logs blocked connections / SSRF / L7 rejections). Best-effort by
/// design: denial telemetry must never fail or block the turn, a logs RPC failure yields an
/// empty set. Classification is structured ([`grpc::logs::is_denial`]).
/// How many trailing sandbox log lines a failed exec replays. Enough to carry a stack trace or an
/// OOM notice, bounded so a chatty sandbox cannot flood the turn's own log.
const SANDBOX_LOG_TAIL: usize = 40;

/// What the sandbox's own log is being read for.
pub(crate) enum LogReplay {
    /// A healthy turn: only the blocked-egress lines, which are turn telemetry (an agent probing
    /// what it cannot reach is signal).
    DenialsOnly,
    /// A failed turn: the tail, whatever it says. The agent's stderr is empty in the cases that
    /// matter most — a process killed outright, a wrapper that died before exec — and this is the
    /// only other place its last words exist.
    Tail,
}

/// Replay the sandbox's own log into the turn's stream as typed events, carrying each line's
/// level, target, fields, and whether the engine read it as a denial. Best-effort: a logs failure
/// never fails the turn.
pub(crate) async fn replay_sandbox_log(
    gw: &Gateway,
    name: &str,
    what: LogReplay,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    let lines = gw.sandbox_logs(name).await;
    let skip = match what {
        LogReplay::DenialsOnly => 0,
        LogReplay::Tail => lines.len().saturating_sub(SANDBOX_LOG_TAIL),
    };
    for line in lines.iter().skip(skip) {
        let denial = grpc::logs::is_denial(line);
        if matches!(what, LogReplay::DenialsOnly) && !denial {
            continue;
        }
        let ev = AgentEvent::SandboxLog {
            ts_ms: grpc::logs::event_time_ms(line),
            level: line.level.clone(),
            target: line.target.clone(),
            message: line.message.trim_end().to_string(),
            denial,
            fields: line.fields.clone().into_iter().collect(),
        };
        let ev = redactor.event(&ev);
        let message = redactor.text(line.message.trim_end());
        sink(&message, RawStream::Stderr, Some(&ev));
    }
}

/// The exec turn's knobs, bundled so [`exec_and_stream`] keeps a small signature: the front-end
/// mode and the turn's cancellation token.
pub(crate) struct ExecOpts<'a> {
    pub(crate) json: bool,
    pub(crate) cancel: &'a CancellationToken,
}

/// Exec the agent over the gateway's `ExecSandbox` stream, driving `pump` with the stdout lines the
/// stream yields, and return the turn's running cost. The stream's stderr is replayed through the
/// sink after the agent exits, mirroring the old CLI-child behavior. `cancel` unwinds the exec on
/// Ctrl-C (see [`Gateway::exec`]); a tool chain stop unwinds only the exec, so teardown still runs.
#[allow(clippy::too_many_arguments)]
async fn exec_and_stream(
    gw: &Gateway,
    name: &str,
    command: &[String],
    mut pump: crate::agent::turn::StreamPump,
    opts: &ExecOpts<'_>,
    spent: &CostMeter,
    redactor: &Redactor,
    mut sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<crate::agent::turn::TurnCost> {
    let stop = opts.cancel.child_token();
    let exec = gw
        .exec(name, command, &stop, |line| {
            pump.push(line, opts.json, Some(redactor), &mut sink);
            if pump.stopped().is_some() {
                stop.cancel();
            }
        })
        .await?;
    let crate::agent::turn::PumpEnd { cost, stopped } = pump.finish(Some(redactor), &mut sink);
    let (exit_code, transport_error) = (exec.exit_code, exec.transport_error);
    // Bank it here, not at the caller's `?`: the agent can bill real tokens and still exit
    // non-zero below, and a turn that spent money is never reported free.
    spent.raise(cost.total());
    if let Some(reason) = stopped {
        return Err(reason.into());
    }

    // Replay the agent's stderr (provisioning notes / errors) through the sink as raw lines.
    for line in exec.stderr_lines {
        let t = line.trim();
        if !t.is_empty() {
            let ev = AgentEvent::Raw {
                text: t.to_string(),
                stream: RawStream::Stderr,
            };
            let ev = redactor.event(&ev);
            let line = redactor.text(&line);
            sink(&line, RawStream::Stderr, Some(&ev));
        }
    }
    // The wrapper `cd`s, sources the env script, then redirects the prompt into the agent. Any of
    // those failing exits non-zero having written nothing to stdout, which is indistinguishable
    // from a turn that ran and produced no verdict unless the status is checked.
    if let Some(code) = exit_code
        && code != 0
    {
        return Err(OpenshellCliError::AgentExit { code }.into());
    }
    if let Some((code, message)) = transport_error {
        return Err(OpenshellCliError::ExecStreamBroke { code, message }.into());
    }
    Ok(cost)
}

pub(crate) fn spawn_vertex_refresher(
    auth: AuthProvider,
    gw: &Gateway,
    redactor: &Redactor,
) -> Option<tokio::task::JoinHandle<()>> {
    // A deep self-check turn outlives the ~1h Vertex token (the agent waits on many
    // multi-minute GPU jobs), so re-mint into the provider slot while claude runs, its
    // google-auth re-queries the metadata emulator as the cached token nears expiry. Codex has
    // no mid-turn refresher: API keys do not expire during a turn, and the OAuth access token
    // is fixed in the seeded auth file; refreshing it here could not update the sandbox.
    match auth {
        AuthProvider::Vertex => Some(tokio::spawn({
            let gw = gw.clone();
            let redactor = redactor.clone();
            async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(25 * 60)).await;
                    match provider::mint_vertex_token().await {
                        Ok(t) => {
                            redactor.add(&t);
                            if let Err(e) = gw
                                .update_provider(
                                    provider::PROVIDER_NAME.as_str(),
                                    provider::CRED_KEY,
                                    &t,
                                )
                                .await
                            {
                                tracing::warn!("mid-turn Vertex token refresh failed: {e:#}");
                            }
                        }
                        Err(e) => tracing::warn!("mid-turn Vertex token mint failed: {e:#}"),
                    }
                }
            }
        })),
        AuthProvider::Codex | AuthProvider::AnthropicKey | AuthProvider::ApiKey => None,
    }
}

pub(crate) fn stream_pump(
    turn: &SandboxTurn<'_>,
    backend: &dyn crate::agent::harness::Backend,
    meters: Option<&crucible_harness::otel::LiveMeters>,
) -> crate::agent::turn::StreamPump {
    let full = crate::agent::turn::tool_io_full(turn.agent.env);
    crate::agent::turn::StreamPump::new(
        backend.decoder(&turn.agent, meters, full),
        (!full).then(|| backend.decoder(&turn.agent, None, true)),
        crate::agent::tool_chain::ToolChain::declared(turn.tool_plugins),
        turn.pricing,
    )
}

pub(crate) struct AgentExec<'a, 't> {
    pub(crate) turn: &'a SandboxTurn<'t>,
    pub(crate) session: Option<&'a crate::agent::agent_session::SessionTurn>,
    pub(crate) state: &'a std::path::Path,
    pub(crate) gw: &'a Gateway,
    pub(crate) name: &'a str,
    pub(crate) basename: &'a str,
    pub(crate) mcp_seeded: bool,
    pub(crate) opts: ExecOpts<'a>,
    pub(crate) spent: &'a CostMeter,
    pub(crate) redactor: &'a Redactor,
}

pub(crate) async fn run_agent(
    exec: &AgentExec<'_, '_>,
    pump: crate::agent::turn::StreamPump,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<Result<crate::agent::turn::TurnCost>> {
    if let Some(interactive) = exec.turn.interactive {
        return run_interactive(exec, interactive, pump, sink).await;
    }
    let AgentExec {
        turn,
        session,
        state: _,
        gw,
        name,
        basename,
        mcp_seeded,
        ref opts,
        spent,
        redactor,
    } = *exec;
    let backend = backend(turn.agent.harness);
    stage(redactor, sink, "sandbox ready — starting the agent");
    let argv = match session {
        Some(session) => backend
            .sandbox_session_argv(&turn.agent, mcp_seeded, session)
            .context("building continuing sandbox harness argv")?,
        None => backend.sandbox_argv(&turn.agent, mcp_seeded),
    };
    let wrapper = crate::agent::harness::exec_wrapper(basename, &argv);
    Ok(exec_and_stream(gw, name, &wrapper, pump, opts, spent, redactor, sink).await)
}

async fn run_interactive(
    exec: &AgentExec<'_, '_>,
    interactive: &crate::openshell::interactive::InteractiveCfg,
    pump: crate::agent::turn::StreamPump,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<Result<crate::agent::turn::TurnCost>> {
    let AgentExec {
        turn,
        session,
        state,
        gw,
        name,
        basename,
        mcp_seeded,
        opts: ref exec_opts,
        spent,
        redactor,
    } = *exec;
    let cancel = exec_opts.cancel;
    let harness = turn.agent.harness;
    let backend = backend(harness);
    let active_session =
        session
            .cloned()
            .unwrap_or_else(|| crate::agent::agent_session::SessionTurn {
                logical_name: interactive.task_name.clone(),
                provider_id: uuid::Uuid::now_v7().to_string(),
                completed_turns: 0,
            });
    let interactive_argv = backend
        .sandbox_interactive_argv(&turn.agent, mcp_seeded, &active_session)
        .context("building interactive sandbox harness argv")?;
    let workdir = crate::agent::harness::SandboxLayout::workdir(basename);
    let remote_script = crate::openshell::interactive::render_remote_script(
        crate::openshell::interactive::RemoteScriptPaths {
            workdir: &workdir,
            env_script: crate::agent::harness::SandboxLayout::ENV_SCRIPT,
            prompt: crate::agent::harness::SandboxLayout::PROMPT,
        },
        &interactive.task_name,
        name,
        harness.as_str(),
        &interactive_argv,
        !interactive.should_keep_open(&interactive.task_name),
    );
    let script_tmp = write_temp(state, "interactive", &remote_script).await?;
    run_os(
        &sandbox::file_upload_args(
            name,
            &script_tmp.path().to_string_lossy(),
            crate::openshell::interactive::REMOTE_SCRIPT,
        ),
        "interactive launcher upload",
        cancel,
    )
    .await?;
    stage(
        redactor,
        sink,
        "sandbox ready — attaching interactive agent",
    );
    Ok(
        match crate::openshell::interactive::run_interactive_session(name, interactive, cancel)
            .await
        {
            Err(e) => Err(e),
            Ok(()) => {
                let result_path =
                    format!("{}/PLAN_TASK_RESULT.json", SandboxLayout::workdir(basename));
                let has_result = gw
                    .exec(
                        name,
                        &["test".to_string(), "-f".to_string(), result_path],
                        cancel,
                        |_| {},
                    )
                    .await
                    .is_ok_and(|out| out.exit_code == Some(0));
                if has_result {
                    Ok(crate::agent::turn::TurnCost::new(turn.pricing))
                } else {
                    let has_transcript = match harness.spec().transcript {
                        TranscriptLocator::NewestJsonl { sandbox_root, glob } => {
                            newest_transcript_path(gw, name, sandbox_root, glob, cancel)
                                .await
                                .is_some()
                        }
                        TranscriptLocator::File { .. } => true,
                    };
                    let handoff_argv = if has_transcript {
                        stage(
                            redactor,
                            sink,
                            "operator ceded control — resuming agent headlessly",
                        );
                        let handoff_tmp = write_temp(
                            state,
                            "handoff-prompt",
                            crate::openshell::interactive::HANDOFF_PROMPT,
                        )
                        .await?;
                        run_os(
                            &sandbox::file_upload_args(
                                name,
                                &handoff_tmp.path().to_string_lossy(),
                                SandboxLayout::PROMPT,
                            ),
                            "handoff prompt upload",
                            cancel,
                        )
                        .await?;
                        let resumed = crate::agent::agent_session::SessionTurn {
                            logical_name: active_session.logical_name,
                            provider_id: active_session.provider_id,
                            completed_turns: active_session.completed_turns.saturating_add(1),
                        };
                        backend
                            .sandbox_session_argv(&turn.agent, mcp_seeded, &resumed)
                            .context("building headless handoff argv")?
                    } else {
                        stage(
                            redactor,
                            sink,
                            "interactive session ended before first turn — running agent headlessly",
                        );
                        backend.sandbox_argv(&turn.agent, mcp_seeded)
                    };
                    let wrapper = crate::agent::harness::exec_wrapper(basename, &handoff_argv);
                    exec_and_stream(gw, name, &wrapper, pump, exec_opts, spent, redactor, sink)
                        .await
                }
            }
        },
    )
}

pub(crate) fn observe_otel_summary(
    collector: Option<&OtelCollector>,
    cost: &mut crate::agent::turn::TurnCost,
    spent: &CostMeter,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    if let Some(c) = collector
        && let Some(summary) = c.summary()
    {
        let summary = summary.to_event();
        cost.observe(&summary);
        spent.raise(cost.total());
        let ev = redactor.event(&summary);
        sink("", RawStream::Stdout, Some(&ev));
    }
}
