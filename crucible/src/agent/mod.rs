//! Running one agent turn, shared by every front-end.
//!
//! The loop consumes a stream of [`AgentEvent`]s and does not care where they came
//! from. [`run_turn`] picks an [`AgentSource`] (resolved once from [`Args`]), hands
//! each line + decoded event to a `sink`, and returns a [`TurnOutcome`]: the turn's cost (the max
//! authoritative cost the agent reported, so the loop can budget on it) plus the transport failure
//! that stopped it, if any, so a turn that never ran is not mistaken for one that answered badly.
//!
//! Sources today, more by design:
//!
//! - [`AgentSource::LocalClaude`]: spawn `claude` here on this machine and parse its
//!   `--output-format stream-json` directly. Default for the `local`
//!   backend; see [`crate::stream_json`].
//! - [`AgentSource::OpenshellDriver`]: drive the OpenShell gateway over its gRPC API
//!   (the CLI remains only for file transfer) and parse Claude's `stream-json` from
//!   inside the sandbox.
//! - [`AgentSource::Command`]: run a deterministic shell command in the workspace for
//!   examples/tests; native `AgentEvent` JSON lines are decoded, everything else is raw.

#[cfg(feature = "autoresearch")]
pub(crate) mod activity;
pub(crate) mod agent_session;
pub(crate) mod engine;
pub(crate) mod event;
pub(crate) mod harness;
pub(crate) mod inference;
pub(crate) mod relay;
pub(crate) mod sandbox_env;
pub(crate) mod tool_chain;
pub(crate) mod turn;

use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::harness::backend;
use crate::args::{Args, Paths};
#[cfg(feature = "autoresearch")]
use crate::manifest::AgentBackend;
use crucible::deadline::{Deadline, Supervised};
use crucible_harness::otel::OtelCollector;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::thread;

use crate::agent::tool_chain::ToolChain;
use crate::agent::turn::{
    PumpEnd, StreamPump, TurnCost, TurnFailure, TurnOutcome, ended_turn, otel_enabled,
    otel_forward, report_chain, stop_event, tool_io_full,
};

/// Where a turn's events come from. Resolved once from [`Args`] (see
/// [`Args::agent_source`]); each variant knows how to launch its transport and expose
/// a stdout line stream plus an optional stderr stream.
///
/// Everything downstream (cost, sink, reporters) only ever sees [`AgentEvent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSource {
    /// Spawn `claude` directly and parse its `stream-json` (the `local` backend).
    LocalClaude,
    /// Drive the OpenShell gateway over its gRPC API for a sandboxed turn (the `openshell`
    /// backend; the CLI is used only for file transfer). Has its own multi-step flow, so
    /// [`run_turn`] delegates to [`crate::openshell::run::turn`] rather than the generic
    /// spawn/stream path.
    OpenshellDriver,
    /// The `command` backend: run a fixed shell command in the workspace as the proposal
    /// (deterministic, no LLM). Its stdout flows through the same sink; cost is 0.
    Command(String),
}

#[cfg(feature = "autoresearch")]
pub(crate) fn supports_persistent_sessions(args: &Args) -> bool {
    backend_supports_persistent_sessions(args.agent_backend, args.harness())
}

#[cfg(feature = "autoresearch")]
/// Capability predicate used by runtime admission and scope preview.
pub(crate) fn backend_supports_persistent_sessions(
    backend: AgentBackend,
    harness: crate::knobs::Harness,
) -> bool {
    backend == AgentBackend::Command || harness.spec().persistent_sessions
}

/// A spawned transport: a child process plus the streams a turn reads from it.
struct Spawned {
    child: Supervised,
    stdout: Option<Box<dyn Read + Send>>,
    stderr: Option<Box<dyn Read + Send>>,
}

impl AgentSource {
    /// Launch the transport for one turn. On failure returns the error so the caller
    /// can surface it through the sink exactly as before. `extra_env` carries harness-injected
    /// vars (the OTLP collector's `OTEL_*` matrix) that override the manifest `[agent].env`.
    fn spawn(
        &self,
        args: &Args,
        p: &Paths,
        prompt: &str,
        extra_env: &[(String, String)],
        session: Option<&crate::agent::agent_session::SessionTurn>,
        deadline: Option<Deadline>,
    ) -> std::io::Result<Spawned> {
        let mut cmd = match self {
            AgentSource::LocalClaude => local_command(args, p, prompt, extra_env, session)?,
            AgentSource::Command(cmd) => command_backend(cmd, args, p, prompt, extra_env, session),
            // The openshell driver runs a multi-step flow, not a single child; `run_turn`
            // intercepts it before `spawn`, so this is never reached.
            AgentSource::OpenshellDriver => {
                return Err(std::io::Error::other(
                    "OpenshellDriver is driven by openshell::run::turn, not spawn",
                ));
            }
        };
        let mut child = Supervised::spawn(&mut cmd, deadline)?;
        let stdout = child
            .child()
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>);
        let stderr = child
            .child()
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>);
        Ok(Spawned {
            child,
            stdout,
            stderr,
        })
    }
}

/// The `command` backend's proposal: `sh -c <cmd>` in the workspace. Deterministic; its output
/// is echoed through the sink like any other turn.
fn command_backend(
    cmd: &str,
    args: &Args,
    p: &Paths,
    prompt: &str,
    extra_env: &[(String, String)],
    session: Option<&crate::agent::agent_session::SessionTurn>,
) -> Command {
    let mut c = Command::new("sh");
    crucible::inference::withhold_from_task(&mut c);
    c.arg("-c")
        .arg(cmd)
        .current_dir(&p.workspace)
        // The turn's prompt, so a deterministic stand-in can play more than one role
        // (a plan's coder vs its reviewer) by branching on it — the same env contract
        // as the shell runner's `--agent-cmd` stand-in.
        .env("CRUCIBLE_PROMPT", prompt)
        // The manifest's `[agent].env` and the harness's own vars, in the same precedence the
        // local backend uses. Without these a `command` pack's declared env silently vanished.
        .envs(args.env.iter().map(|(k, v)| (k, v)))
        .envs(extra_env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if args
        .env
        .iter()
        .any(|(name, _)| name == crucible::plan::input_delivery::ENV)
    {
        c.env_remove(crucible::plan::INPUTS_ENV)
            .env_remove(crucible::plan::INPUTS_FILE_ENV);
    }
    if let Some(session) = session {
        c.env("CRUCIBLE_AGENT_SESSION", &session.logical_name)
            .env("CRUCIBLE_AGENT_SESSION_ID", &session.provider_id)
            .env(
                "CRUCIBLE_AGENT_SESSION_ACTION",
                if session.is_resume() {
                    "resume"
                } else {
                    "start"
                },
            );
    }
    // Same rule as `spawn_claude`: this child inherits the engine's process env, which under a
    // controller-dispatched run/scope/rank carries the engine's OWN trace parent. Whatever the
    // command shells out to (often `claude`) must not graft its spans onto our trace.
    c.env_remove("TRACEPARENT").env_remove("TRACESTATE");
    c
}

/// The harness CLI, run directly in the workspace for a local turn. The manifest's
/// `[agent].env` already carries the Vertex/API-key cred config; we add a few harness
/// defaults (manifest env still wins).
fn local_command(
    args: &Args,
    p: &Paths,
    prompt: &str,
    extra_env: &[(String, String)],
    session: Option<&crate::agent::agent_session::SessionTurn>,
) -> std::io::Result<Command> {
    let argv = match session {
        Some(session) => {
            backend(args.harness()).local_session_argv(&args.turn_agent(), prompt, session)?
        }
        None => backend(args.harness()).local_argv(&args.turn_agent(), prompt),
    };
    let Some((program, rest)) = argv.split_first() else {
        return Err(std::io::Error::other("harness produced an empty argv"));
    };
    let mut cmd = Command::new(program);
    crucible::inference::withhold_from_task(&mut cmd);
    cmd.args(rest)
        .current_dir(&p.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // This local child inherits the engine's process env wholesale (Command's default), which under
    // a controller-dispatched run carries the engine's own TRACEPARENT/TRACESTATE. That is the
    // engine's run-trace parent, not the agent's, never hand it to the agent, or its OTLP would
    // silently graft onto our run trace. Strip it (the sandbox path already can't leak it: its
    // env_script is built from the manifest env, not the process env).
    cmd.env_remove("TRACEPARENT").env_remove("TRACESTATE");
    // Harness defaults first, so a manifest `[agent].env` override takes precedence.
    for (k, v) in backend(args.harness()).local_env() {
        cmd.env(k, v);
    }
    for (k, v) in &args.env {
        cmd.env(k, v);
    }
    // Harness-injected env (the OTLP collector's OTEL_* matrix) wins over the manifest env.
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if args
        .env
        .iter()
        .any(|(name, _)| name == crucible::plan::input_delivery::ENV)
    {
        cmd.env_remove(crucible::plan::INPUTS_ENV)
            .env_remove(crucible::plan::INPUTS_FILE_ENV);
    }
    Ok(cmd)
}

#[cfg(feature = "autoresearch")]
/// Run one agent turn against the source resolved from `args`. `sink(raw_line, stream,
/// event)` is called per output line; returns the turn's [`TurnOutcome`]: the highest cost the
/// agent reported (0 if none) plus the transport failure that stopped it, if any.
pub fn run_turn(
    args: &Args,
    p: &Paths,
    prompt: &str,
    json: bool,
    sink: impl FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    run_turn_with_session(args, p, prompt, json, None, None, sink)
}

/// Run a turn using a prepared session; the caller commits successful transport afterward. A turn
/// still running at `deadline` is killed and fails with [`TurnFailure::DeadlineExceeded`].
pub(crate) fn run_turn_with_session(
    args: &Args,
    p: &Paths,
    prompt: &str,
    json: bool,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    deadline: Option<Deadline>,
    sink: impl FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    let source = args.agent_source();
    // The openshell driver owns a multi-step turn (gateway/provider/sandbox/exec/download),
    // not a single streamed child, delegate to its module rather than the generic path. It
    // reaches the engine runtime handle itself (see `crate::agent::engine::handle`).
    if source == AgentSource::OpenshellDriver {
        return crate::openshell::run::turn(
            &args.sandbox_turn(),
            p,
            prompt,
            json,
            session,
            deadline,
            sink,
        );
    }
    run_turn_with(&source, args, p, prompt, json, session, deadline, sink)
}

/// Inner driver, generic over the source. Split out so the source is explicit and
/// testable; [`run_turn`] is the convenience that resolves it from `args`.
#[allow(clippy::too_many_arguments)]
fn run_turn_with(
    source: &AgentSource,
    args: &Args,
    p: &Paths,
    prompt: &str,
    json: bool,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    deadline: Option<Deadline>,
    mut sink: impl FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    // The pump scrubs the stream and renders console lines from scrubbed events; every other
    // site below scrubs what it hands the sink.
    let redactor = crucible_harness::redact::Redactor::with_rules(args.secret_rules.clone());
    // Start the in-process OTLP collector for a local claude turn when telemetry is opted in
    // . A bind failure degrades to telemetry-off: no collector, no otel_summary, the
    // pricing-table estimate stays the cost fallback. The `otel.jsonl` lands next to the session
    // log, the `otel-log` Tier 2 artifact.
    let collector = if matches!(source, AgentSource::LocalClaude)
        && args.harness().spec().otel_capable
        && otel_enabled(&args.env)
    {
        match OtelCollector::start(
            p.state.join("otel.jsonl"),
            "127.0.0.1",
            0,
            otel_forward(&args.env),
            redactor.clone(),
        ) {
            Ok(c) => Some(c),
            Err(e) => {
                let raw = AgentEvent::Raw {
                    text: format!("otel collector unavailable (cost falls back to estimate): {e}"),
                    stream: RawStream::Stderr,
                };
                let ev = redactor.event(&raw);
                sink("", RawStream::Stderr, Some(&ev));
                None
            }
        }
    } else {
        None
    };
    let extra_env = collector
        .as_ref()
        .map(|c| crucible_harness::otel::otel_env(&c.local_endpoint()))
        .unwrap_or_default();
    let meters = collector.as_ref().map(OtelCollector::meters);

    let spawned = match source.spawn(args, p, prompt, &extra_env, session, deadline) {
        Ok(s) => s,
        Err(e) => {
            let message = format!("failed to launch agent source: {e}");
            let error = AgentEvent::Error {
                error_type: "spawn".into(),
                message: message.clone(),
            };
            let ev = redactor.event(&error);
            sink("", RawStream::Stderr, Some(&ev));
            return TurnOutcome::failed(0.0, TurnFailure::Spawn(message));
        }
    };
    let Spawned {
        mut child,
        stdout,
        stderr,
    } = spawned;

    // Drain stderr into a buffer on a thread (keeps the sink single-threaded);
    // replay it through the sink after the process exits.
    let stderr_handle = thread::spawn(move || {
        let mut lines = Vec::new();
        if let Some(err) = stderr {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                lines.push(line);
            }
        }
        lines
    });

    let mut cost = TurnCost::new(args.pricing());
    let mut stopped = None;
    if let Some(out) = stdout {
        if matches!(source, AgentSource::LocalClaude) {
            // Local agent: decode via the harness's stream decoder (shared with the openshell
            // exec path).
            let harness = backend(args.harness());
            let agent = args.turn_agent();
            let full = tool_io_full(&args.env);
            let pump = StreamPump::new(
                harness.decoder(&agent, meters.as_ref(), full),
                (!full).then(|| harness.decoder(&agent, None, true)),
                ToolChain::declared(args.tool_plugins.as_deref()),
                args.pricing(),
            );
            let end = pump_stream(out, json, Some(&redactor), pump, &mut sink);
            cost = end.cost;
            stopped = end.stopped;
            if stopped.is_some() {
                child.kill();
            }
        } else {
            let mut chain = ToolChain::declared(args.tool_plugins.as_deref());
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let ev = line_event(&line, RawStream::Stdout);
                if let Some(e) = ev.as_ref() {
                    cost.observe(e);
                }
                let scrubbed = ev.as_ref().map(|e| redactor.event(e));
                let line = redactor.text(&line);
                sink(&line, RawStream::Stdout, scrubbed.as_deref());
                if let Some(reason) = ev.as_ref().and_then(|e| chain.observe(e)) {
                    let stop = stop_event(reason);
                    let ev = redactor.event(&stop);
                    sink("", RawStream::Stderr, Some(&ev));
                    child.kill();
                    break;
                }
            }
            report_chain(Some(&redactor), &chain, &mut sink);
            stopped = chain.into_stopped();
        }
    }

    let killed_at = child.wait().ok().and_then(|reaped| reaped.killed_at);

    if let Ok(errlines) = stderr_handle.join() {
        for line in errlines {
            let ev = line_event(&line, RawStream::Stderr);
            if let Some(e) = ev.as_ref() {
                cost.observe(e);
            }
            let ev = ev.as_ref().map(|e| redactor.event(e));
            let line = redactor.text(&line);
            sink(&line, RawStream::Stderr, ev.as_deref());
        }
    }

    // A backfill harness has no machine-readable event stream: its result events + cost arrive
    // post-hoc from the local session store. Dead for claude (`backfill_required` is false).
    if matches!(source, AgentSource::LocalClaude)
        && args.harness().spec().backfill_required
        && let Some(artifacts) = backend(args.harness()).local_backfill(p)
    {
        for ev in &artifacts.events {
            cost.observe(ev);
            let ev = redactor.event(ev);
            sink("", RawStream::Stdout, Some(&ev));
        }
        if let Some(c) = artifacts.cost_usd {
            cost.report(c);
        }
    }

    // The agent has fully exited, so its last OTLP export has landed: roll the capture up into the
    // `otel_summary` event (authoritative cost, per-model usage, API latency, active time).
    if let Some(collector) = collector {
        if let Some(summary) = collector.summary() {
            let summary = summary.to_event();
            cost.observe(&summary);
            let ev = redactor.event(&summary);
            sink("", RawStream::Stdout, Some(&ev));
        }
        collector.stop();
    }

    let cost = cost.total();
    match killed_at {
        Some(deadline) => TurnOutcome::failed(cost, TurnFailure::DeadlineExceeded(deadline)),
        None => ended_turn(cost, stopped),
    }
}

/// Decode a command-backend line. Native `AgentEvent` JSON is preserved; all other
/// non-empty output is raw so the UI/session log do not lose it.
fn line_event(line: &str, stream: RawStream) -> Option<AgentEvent> {
    if stream == RawStream::Stdout
        && let Some(ev) = AgentEvent::from_json_line(line)
    {
        return Some(ev);
    }
    let text = line.trim();
    (!text.is_empty()).then(|| AgentEvent::Raw {
        text: text.to_string(),
        stream,
    })
}

/// Stream agent stdout from `reader` through `pump`, driving `sink`, until the stream ends or the
/// pump's tool chain ends the turn. The local-child wrapper around [`StreamPump`]: it loops
/// `BufReader` lines into the pump. Used by the local path ([`run_turn_with`]); the openshell
/// `sandbox exec` path drives a [`StreamPump`] directly off its gRPC stream.
pub(crate) fn pump_stream(
    reader: impl Read,
    json: bool,
    redactor: Option<&crucible_harness::redact::Redactor>,
    mut pump: StreamPump,
    sink: &mut impl FnMut(&str, RawStream, Option<&AgentEvent>),
) -> PumpEnd {
    for line in BufReader::new(reader).lines().map_while(Result::ok) {
        pump.push(&line, json, redactor, sink);
        if pump.stopped().is_some() {
            break;
        }
    }
    pump.finish(redactor, sink)
}

impl Args {
    /// Resolve where this run's agent events come from. `local` spawns `claude` directly
    /// (parsed as `stream-json`); `openshell` uses the in-Rust OpenShell driver.
    pub(crate) fn agent_source(&self) -> AgentSource {
        if self.agent_backend == crate::manifest::AgentBackend::Command {
            return AgentSource::Command(self.agent_cmd.clone().unwrap_or_default());
        }
        match self.agent_backend {
            crate::manifest::AgentBackend::Openshell => AgentSource::OpenshellDriver,
            // Local (and the Command case handled above) spawn claude directly.
            _ => AgentSource::LocalClaude,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Parse a bare arg list into [`Args`] via the top-level CLI (the loop is the
    /// default subcommand), so we exercise the real clap wiring.
    fn args(extra: &[&str]) -> Args {
        let mut argv = vec!["crucible"];
        argv.extend_from_slice(extra);
        let mut args = crate::cli::Cli::parse_from(argv).run;
        args.secret_rules = crate::testing::secret_rules();
        args
    }

    #[test]
    fn default_backend_spawns_claude_directly() {
        assert_eq!(args(&[]).agent_source(), AgentSource::LocalClaude);
    }

    #[test]
    fn openshell_backend_routes_to_the_in_rust_driver() {
        let src = args(&["--agent-backend", "openshell"]).agent_source();
        assert_eq!(src, AgentSource::OpenshellDriver);
    }

    #[test]
    fn tool_io_defaults_full_and_manifest_env_opts_out_with_compact() {
        let mut a = args(&[]);
        assert!(tool_io_full(&a.env), "full by default");
        for (value, full) in [
            ("full", true),
            ("yes", true),
            ("compact", false),
            (" Compact\n", false),
        ] {
            a.env
                .push(("CRUCIBLE_SESSION_TOOL_IO".to_string(), value.to_string()));
            assert_eq!(tool_io_full(&a.env), full, "{value:?}");
            a.env.pop();
        }
    }

    /// A temp workspace for a real turn (the `command` backend shells out for real).
    fn workspace(name: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!(
            "crucible-agent-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(dir.join("state")).expect("mkdir workspace");
        Paths::for_worktree(dir, None)
    }

    #[test]
    fn a_turn_that_ran_reports_no_failure() {
        let a = args(&[]);
        let p = workspace("ran");
        let src = AgentSource::Command("echo ran".to_string());
        let mut lines = Vec::new();
        let outcome = run_turn_with(
            &src,
            &a,
            &p,
            "prompt",
            false,
            None,
            None,
            |line, _s, _ev| lines.push(line.to_string()),
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert_eq!(outcome.failure(), None, "the command ran to completion");
        assert_eq!(outcome.cost_usd, 0.0, "the command backend is free");
        assert!(lines.iter().any(|l| l == "ran"), "stdout reached the sink");
    }

    /// The stand-in forks a sleeper that holds stdout open, so the turn ends at its deadline only
    /// if the whole process group dies with it.
    #[test]
    fn a_turn_still_running_at_its_deadline_is_killed_and_says_so() {
        let a = args(&[]);
        let p = workspace("deadline");
        let src = AgentSource::Command("echo started; sleep 30 & wait".to_string());
        let deadline = crucible::deadline::Deadline::for_attempt(
            std::time::Instant::now(),
            Some("3s".parse().unwrap()),
            None,
        );
        let started = std::time::Instant::now();
        let mut lines = Vec::new();
        let outcome = run_turn_with(
            &src,
            &a,
            &p,
            "prompt",
            false,
            None,
            deadline.clone(),
            |line, _s, _ev| lines.push(line.to_string()),
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        match (outcome.failure(), deadline) {
            (Some(TurnFailure::DeadlineExceeded(at)), Some(expected)) => {
                assert_eq!(*at, expected);
                assert_eq!(
                    outcome.failure().map(ToString::to_string).as_deref(),
                    Some("timed out: the task ran past its 3s limit")
                );
            }
            other => panic!("expected the deadline to end the turn, got {other:?}"),
        }
        assert!(
            lines.iter().any(|l| l == "started"),
            "output before the kill is kept"
        );
    }

    /// The stand-in agent emits one tool event forever, from a child it forked, so the turn ends
    /// only if the guard trips and the agent dies with its group.
    const LOOPING_AGENT: &str = r#"(while true; do echo '{"v":1,"kind":"tool","name":"Bash","summary":"$ go list -deps ./cmd/server"}'; done) & wait"#;

    fn wedged_turn(a: &Args, name: &str, deadline: Option<Deadline>) -> (TurnOutcome, Vec<String>) {
        let p = workspace(name);
        let src = AgentSource::Command(LOOPING_AGENT.to_string());
        let started = std::time::Instant::now();
        let mut errors = Vec::new();
        let outcome = run_turn_with(
            &src,
            a,
            &p,
            "prompt",
            false,
            None,
            deadline,
            |_l, _s, ev| {
                if let Some(AgentEvent::Error { message, .. }) = ev {
                    errors.push(message.clone());
                }
            },
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the wedged agent was stopped, not waited out"
        );
        (outcome, errors)
    }

    #[test]
    fn an_agent_repeating_one_tool_call_is_killed_and_the_turn_says_it_wedged() {
        let deadline = crucible::deadline::Deadline::for_attempt(
            std::time::Instant::now(),
            Some("60s".parse().unwrap()),
            None,
        );
        let (outcome, errors) = wedged_turn(&args(&[]), "wedged", deadline);
        match outcome.failure() {
            Some(TurnFailure::Stopped(crate::agent::tool_chain::StopReason::Wedged(wedged))) => {
                assert_eq!(wedged.calls, ["Bash `$ go list -deps ./cmd/server`"]);
                assert_eq!(wedged.repeats, 25);
            }
            other => panic!("expected a wedge, got {other:?}"),
        }
        assert_eq!(
            outcome.failure().map(TurnFailure::transport_cause),
            Some(crucible_contract::TransportCause::Agent),
            "a wedge is retried like any agent transport failure"
        );
        assert_eq!(
            errors.len(),
            1,
            "the wedge reached the run log once: {errors:?}"
        );
    }

    #[test]
    fn a_wedged_agent_without_a_deadline_is_still_killed() {
        let (outcome, _) = wedged_turn(&args(&[]), "wedged-nodeadline", None);
        assert!(matches!(outcome.failure(), Some(TurnFailure::Stopped(_))));
    }

    #[test]
    fn the_manifest_chain_sets_the_repeat_limit_for_the_turn() {
        let mut a = args(&[]);
        a.tool_plugins = Some(vec![crate::manifest::ToolPluginSpec::RepeatGuard {
            limit: std::num::NonZeroUsize::new(4).unwrap(),
        }]);
        let (outcome, _) = wedged_turn(&a, "wedged-limit", None);
        match outcome.failure() {
            Some(TurnFailure::Stopped(crate::agent::tool_chain::StopReason::Wedged(wedged))) => {
                assert_eq!(wedged.repeats, 4)
            }
            other => panic!("expected a wedge, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_manifest_chain_lets_the_turn_run_to_its_end() {
        let mut a = args(&[]);
        a.tool_plugins = Some(Vec::new());
        let p = workspace("no-plugins");
        let src = AgentSource::Command(
            r#"for i in $(seq 40); do echo '{"v":1,"kind":"tool","name":"Bash","summary":"$ ls"}'; done"#
                .to_string(),
        );
        let outcome = run_turn_with(&src, &a, &p, "prompt", false, None, None, |_l, _s, _ev| {});
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert_eq!(outcome.failure(), None);
    }

    /// Under a deadline the turn runs in its own, background process group, where a read from
    /// the terminal would stop it until the deadline. Its stdin is /dev/null instead. The probe
    /// reruns in a test process whose own stdin is a pipe, so an inherited stdin cannot pass.
    #[test]
    fn a_turn_reads_stdin_from_dev_null() {
        let exe = std::env::current_exe().expect("the test binary");
        let mut probe = std::process::Command::new(exe)
            .args([
                "--exact",
                "agent::tests::stdin_probe",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the probe");
        let status = probe.wait().expect("the probe ran");
        assert!(status.success(), "the turn saw an inherited stdin");
    }

    #[test]
    #[ignore = "run by a_turn_reads_stdin_from_dev_null with a pipe as stdin"]
    fn stdin_probe() {
        let a = args(&[]);
        let p = workspace("stdin");
        let deadline = crucible::deadline::Deadline::for_attempt(
            std::time::Instant::now(),
            Some("30s".parse().unwrap()),
            None,
        );
        let mut lines = Vec::new();
        let outcome = run_turn_with(
            &AgentSource::Command(
                r#"python3 -c 'import os; print("null" if os.fstat(0).st_rdev == os.stat("/dev/null").st_rdev else "other")'"#
                    .to_string(),
            ),
            &a,
            &p,
            "prompt",
            false,
            None,
            deadline,
            |line, _s, _ev| lines.push(line.to_string()),
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert_eq!(outcome.failure(), None);
        assert!(lines.iter().any(|l| l == "null"), "{lines:?}");
    }

    #[test]
    fn a_turn_that_ends_before_its_deadline_completes() {
        let a = args(&[]);
        let p = workspace("in-time");
        let deadline = crucible::deadline::Deadline::for_attempt(
            std::time::Instant::now(),
            Some("30s".parse().unwrap()),
            None,
        );
        let outcome = run_turn_with(
            &AgentSource::Command("echo done".to_string()),
            &a,
            &p,
            "prompt",
            false,
            None,
            deadline,
            |_line, _s, _ev| {},
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert_eq!(outcome.failure(), None);
    }

    /// A turn whose transport never launches is a failure, not a $0 turn that answered nothing.
    /// `OpenshellDriver` is the one source whose `spawn` always errors (its flow is driven
    /// elsewhere), so it exercises the launch-failure path without a broken fixture binary.
    #[test]
    fn a_turn_that_never_launched_reports_a_spawn_failure() {
        let a = args(&[]);
        let p = workspace("nospawn");
        let mut errors = Vec::new();
        let outcome = run_turn_with(
            &AgentSource::OpenshellDriver,
            &a,
            &p,
            "prompt",
            false,
            None,
            None,
            |_line, _s, ev| {
                if let Some(AgentEvent::Error { message, .. }) = ev {
                    errors.push(message.clone());
                }
            },
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert_eq!(outcome.cost_usd, 0.0);
        match outcome.failure() {
            Some(TurnFailure::Spawn(msg)) => {
                assert!(msg.contains("failed to launch agent source"), "{msg}")
            }
            other => panic!("expected a spawn failure, got {other:?}"),
        }
        assert_eq!(errors.len(), 1, "the sink still sees the error event");
    }

    /// The pump owns the scrubbing for a local turn: with a redactor, both the event and the
    /// console line it renders must come out masked. Pins the line-rendering path against
    /// ever passing the raw line through.
    #[test]
    fn the_pump_masks_the_events_and_the_lines_it_renders() {
        use crucible_harness::redact::{Redactor, SecretRules};
        use crucible_harness::stream_json::StreamJsonParser;
        let rules = SecretRules::default();
        assert!(rules.ready(), "builtin rules compiled");
        let redactor = Redactor::with_rules(rules);
        let secret = "not-a-real-password-0123456789";
        let mut pump = crate::agent::turn::StreamPump::new(
            Box::new(StreamJsonParser::default()),
            None,
            crate::agent::tool_chain::ToolChain::new(&[]),
            crate::agent::event::Pricing::resolve("claude-opus-4-6", None),
        );
        let line = format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"server=db.internal;password={secret};\n"}}}}}}"#
        );
        let mut seen = Vec::new();
        pump.push(&line, false, Some(&redactor), &mut |line, _stream, ev| {
            seen.push((line.to_string(), ev.cloned()));
        });
        let rendered = format!("{seen:?}");
        assert!(
            !rendered.contains(secret),
            "the secret leaked through the pump: {rendered}"
        );
        assert!(
            rendered.contains(crucible_harness::redact::MASK),
            "the mask appears: {rendered}"
        );
    }

    /// A command-backend turn echoes a credential-bearing connection string on stdout and
    /// stderr; every line and every event the sink sees must be masked. Pins the call sites the
    /// pump does not cover (command loop, stderr drain) against passing raw lines. The string
    /// rides the builtin connection-string rule, the one masking path a `run_turn_with` turn
    /// reaches without registered secrets.
    #[test]
    fn a_command_turns_lines_and_events_come_out_masked() {
        let a = args(&["--agent-backend", "command"]);
        let mut a = a;
        a.agent_cmd = Some(
            r#"echo "server=db.internal;password=not-a-real-password-0123456789;"; echo "server=db.internal;password=not-a-real-password-0123456789;" >&2"#
                .to_string(),
        );
        a.secret_rules = crucible_harness::redact::SecretRules::default();
        let p = workspace("redact-command");
        let mut seen: Vec<String> = Vec::new();
        let outcome = run_turn_with(
            &a.agent_source(),
            &a,
            &p,
            "prompt",
            false,
            None,
            None,
            |line, _stream, ev| {
                seen.push(line.to_string());
                if let Some(ev) = ev {
                    seen.push(format!("{ev:?}"));
                }
            },
        );
        let _ = std::fs::remove_dir_all(&p.workspace);
        assert_eq!(outcome.failure(), None);
        assert!(
            !seen
                .iter()
                .any(|s| s.contains("not-a-real-password-0123456789")),
            "the secret leaked: {seen:?}"
        );
    }

    #[test]
    fn command_backend_uses_fixed_command() {
        let mut a = args(&["--agent-backend", "command"]);
        a.agent_cmd = Some("./bump.nu".into());
        assert_eq!(a.agent_source(), AgentSource::Command("./bump.nu".into()));
    }
}
