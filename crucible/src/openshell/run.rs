//! One openshell-sandboxed agent turn, driven over the gateway's gRPC API
//! ([`crate::openshell::grpc`]); the `openshell` CLI is used only for file upload/download.
//!
//! Per turn: ensure the gateway is up → mint a Vertex token and create/update the provider →
//! create the sandbox (attaching that provider) → apply the egress policy → upload the
//! workspace → targeted-upload each relayed cred to its sandbox path → upload the env script
//! and the prompt → optionally restore a private agent session → exec claude (prompt over stdin), streaming its `stream-json` into the shared
//! [`crate::agent::turn::StreamPump`] → sweep the sandbox log for egress denials
//! (blocked-connection attempts are turn telemetry) → download the workspace and private session back → delete
//! the sandbox (per-turn-fresh, so a discarded iteration leaves no residue).
//!
//! The sandbox name is derived per (process, workspace), so parallel wide-round candidates and parallel
//! crucible processes sharing one gateway never collide on a fixed name.

use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::harness::{SandboxLayout, backend};
use crate::agent::tool_chain::StopReason;
use crate::agent::turn::{TurnFailure, TurnOutcome};
use crate::args::{Paths, SandboxTurn};
use crate::openshell::grpc::Gateway;
use crate::openshell::{gateway, grpc};
use anyhow::{Context, Result};
use crucible_contract::TransportCause;
use crucible_harness::redact::Redactor;
use std::time::Instant;

mod agent;
mod credentials;
mod provision;
mod transcript;
mod transfer;

use crate::openshell::run::agent::{
    AgentExec, ExecOpts, LogReplay, observe_otel_summary, replay_sandbox_log, run_agent,
    spawn_vertex_refresher, stream_pump,
};
use crate::openshell::run::credentials::{
    InferenceKey, StaticProvider, ensure_sandbox_s3_provider, ensure_static_provider,
    issued_key_placeholder, load_inference, sandbox_auth,
};
use crate::openshell::run::provision::{
    bind_sandbox, create_sandbox, credential_bindings, egress_endpoints, grant_mcp_tokens,
    load_agent_servers, mask_relayed_secrets, mcp_servers, open_gateway, sandbox_env,
    sandbox_providers, start_agent_servers, start_collector, upload_env_and_prompt,
    upload_mcp_skills, upload_relays, upload_seeds, upload_workspace,
};
use crate::openshell::run::transcript::{
    graft_turn_telemetry, persist_private_session, restore_private_session,
};
use crate::openshell::run::transfer::retrieve_workspace;

/// Which step of the turn an orchestration error came from, read off the typed errors in its
/// chain. The gateway is checked first: a sandbox call that failed because the gateway was down
/// carries both, and the gateway is the thing to fix.
pub(crate) fn transport_cause(e: &anyhow::Error) -> TransportCause {
    if e.chain()
        .any(|c| c.downcast_ref::<gateway::GatewayError>().is_some())
    {
        return TransportCause::Gateway;
    }
    if e.chain()
        .any(|c| c.downcast_ref::<grpc::GrpcError>().is_some())
    {
        return TransportCause::Sandbox;
    }
    match e
        .chain()
        .find_map(|c| c.downcast_ref::<OpenshellCliError>())
    {
        Some(OpenshellCliError::AgentExit { .. } | OpenshellCliError::ExecStreamBroke { .. }) => {
            TransportCause::Agent
        }
        _ => TransportCause::Other,
    }
}

/// Failures of the `openshell` CLI shell-outs and the private-transcript path checks. The
/// surrounding turn plumbing stays `anyhow`; these are the checks this module owns.
#[derive(Debug, thiserror::Error)]
pub enum OpenshellCliError {
    #[error("openshell {label} cancelled (interrupt)")]
    Cancelled { label: String },
    #[error("openshell {label} failed: {stderr}")]
    Failed { label: String, stderr: String },
    #[error(
        "the agent exited {code} without producing a verdict; its stderr is replayed above (the \
         sandbox wrapper cds, sources the env script, then redirects the prompt, so a non-zero \
         exit can mean any of those failed before the agent ran)"
    )]
    AgentExit { code: i32 },
    #[error(
        "the sandbox exec stream broke before the agent reported an exit ({code:?}: {message}); \
         whatever the turn had already done is neither complete nor reportable"
    )]
    ExecStreamBroke { code: tonic::Code, message: String },
    #[error(
        "private session locator {locator:?} is not a {harness} transcript of session {session}"
    )]
    LocatorOutsideConfigDir {
        harness: &'static str,
        locator: String,
        session: String,
    },
    #[error(
        "{harness} transcript {transcript:?} does not belong to the admitted session {session}"
    )]
    TranscriptSessionMismatch {
        harness: &'static str,
        transcript: String,
        session: String,
    },
    #[error(
        "workspace retrieval failed after bounded retry; sandbox '{sandbox}' was preserved for operator recovery: {detail}"
    )]
    WorkspaceRecovery { sandbox: String, detail: String },
    #[error(
        "the {harness} harness authenticates with a direct API key, and neither OPENAI_API_KEY \
         nor ANTHROPIC_API_KEY is set"
    )]
    NoApiKey { harness: &'static str },
}

/// Why a turn's model API key cannot be bound to its endpoint. The egress proxy injects the key,
/// so the endpoint has to be an allowlisted rule whose TLS the proxy terminates.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum InferenceKeyError {
    #[error(
        "the inference endpoint {endpoint} is not in the sandbox egress allowlist; its API key is \
         injected only on an allowlisted endpoint (add {endpoint} to [agent.openshell].endpoints)"
    )]
    NotAllowlisted { endpoint: String },
    #[error(
        "the inference endpoint {endpoint} is in [agent.openshell].tls_skip_endpoints; the egress \
         proxy injects its API key, which needs the TLS it skips (remove {endpoint} from the list)"
    )]
    TlsSkipped { endpoint: String },
}
use crucible_harness::otel::OtelCollector;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

/// Run one openshell turn. Mirrors `agent::run_turn`'s contract: drives `sink` per output
/// line/event and returns the turn's [`TurnOutcome`]. Any orchestration failure surfaces as an
/// [`AgentEvent::Error`] through the sink and lands in the outcome's
/// [`TurnFailure::Orchestration`], carrying whatever the turn had already spent. Every secret the
/// turn hands the sandbox is masked out of what reaches `sink` and the outcome.
pub fn turn(
    turn: &SandboxTurn<'_>,
    p: &Paths,
    prompt: &str,
    json: bool,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    deadline: Option<crucible::deadline::Deadline>,
    mut sink: impl FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    // The pump scrubs the stream and renders console lines from scrubbed events; every other
    // site below scrubs what it hands the sink.
    let redactor = Redactor::with_rules(turn.secret_rules.clone());
    // The whole turn is async; the engine runtime drives it. The one `block_on` in the openshell
    // path. A missing runtime surfaces like any orchestration failure (through the sink, a $0
    // no-op turn).
    let handle = match turn.engine {
        Some(h) => h,
        None => {
            let message = "the engine runtime is not initialized (EngineCtx::new was not called \
                           before an async call site) — this is an engine wiring bug"
                .to_string();
            let error = AgentEvent::Error {
                error_type: "openshell".into(),
                message: message.clone(),
            };
            let ev = redactor.event(&error);
            sink("", RawStream::Stderr, Some(&ev));
            return TurnOutcome::failed(
                0.0,
                TurnFailure::Orchestration {
                    cause: TransportCause::Other,
                    message,
                },
            );
        }
    };
    let spent = CostMeter::default();
    let outcome = handle.block_on(try_turn(
        turn,
        p,
        prompt,
        json,
        session,
        deadline.clone(),
        &spent,
        &redactor,
        &mut sink,
    ));
    if outcome.is_err()
        && let Some(deadline) = deadline
        && Instant::now() >= deadline.at()
    {
        return TurnOutcome::failed(spent.get(), TurnFailure::DeadlineExceeded(deadline));
    }
    match outcome {
        Ok(cost) => TurnOutcome::completed(cost),
        Err(e) => {
            let failure = masked(failure_of(e), &redactor);
            if let TurnFailure::Orchestration { message, .. } = &failure {
                let error = AgentEvent::Error {
                    error_type: "openshell".into(),
                    message: message.clone(),
                };
                let ev = redactor.event(&error);
                sink("", RawStream::Stderr, Some(&ev));
            }
            TurnOutcome::failed(spent.get(), failure)
        }
    }
}

/// What a turn that unwound with `e` failed as: a tool plugin stop, or the orchestration step the
/// error came from.
fn failure_of(e: anyhow::Error) -> TurnFailure {
    match e.downcast::<StopReason>() {
        Ok(reason) => TurnFailure::Stopped(reason),
        Err(e) => TurnFailure::Orchestration {
            cause: transport_cause(&e),
            message: format!("{e:#}"),
        },
    }
}

/// `failure` with every secret `redactor` holds masked out of its text.
fn masked(failure: TurnFailure, redactor: &Redactor) -> TurnFailure {
    match failure {
        TurnFailure::Orchestration { cause, message } => TurnFailure::Orchestration {
            cause,
            message: redactor.text(&message).into_owned(),
        },
        TurnFailure::Stopped(StopReason::Wedged(wedged)) => {
            TurnFailure::Stopped(StopReason::Wedged(crate::agent::tool_chain::Wedged {
                calls: wedged
                    .calls
                    .iter()
                    .map(|call| redactor.text(call).into_owned())
                    .collect(),
                repeats: wedged.repeats,
            }))
        }
        TurnFailure::Spawn(message) => TurnFailure::Spawn(redactor.text(&message).into_owned()),
        deadline @ TurnFailure::DeadlineExceeded(_) => deadline,
    }
}

/// The turn's cost as it becomes known, readable after a later step's error has unwound the flow.
/// The agent can exit having billed real tokens and the workspace download can still fail; without
/// this the turn would report $0.
#[derive(Default)]
struct CostMeter(std::cell::Cell<f64>);

impl CostMeter {
    fn raise(&self, cost: f64) {
        self.0.set(self.0.get().max(cost));
    }

    fn get(&self) -> f64 {
        self.0.get()
    }
}

/// Aborts the wrapped task on drop. Guards the STOP→cancel bridge so it stops when the turn ends
/// (normally or via `?`), instead of leaking a task that keeps polling `crate::process::STOP`.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Spawn the per-turn Ctrl-C bridge: poll [`crate::process::STOP`] every 50ms and trip `cancel` when it is
/// set, or when the turn's deadline passes, so the exec stream (and the cancellable upload/download
/// children) unwind promptly. STOP stays the single source of truth the loop driver already owns;
/// this only translates it into the token the async I/O `select!`s on. The returned guard aborts
/// the task at turn end.
fn spawn_stop_bridge(
    cancel: CancellationToken,
    deadline: Option<crucible::deadline::Deadline>,
) -> AbortOnDrop {
    AbortOnDrop(tokio::spawn(async move {
        while !crate::process::STOP.load(Ordering::SeqCst)
            && deadline.as_ref().is_none_or(|d| Instant::now() < d.at())
        {
            if cancel.is_cancelled() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        cancel.cancel();
    }))
}

/// Announce one orchestration stage through the sink as a `Log { level: "stage" }` event. The
/// slow steps below (`run_os` is silent on success) were invisible otherwise, most painfully the
/// sandbox create, whose in-pod podman pull of the sandbox image can run 15+ minutes with zero
/// output. The console renders it as a detail line; the scope activity feed relays it to pod stdout.
fn stage(
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
    msg: &str,
) {
    // A parallel tracing event on the turn's span (exported over OTLP when enabled); NOT a second
    // copy on the human channel, the sink line below is the console/session narration.
    tracing::info!(stage = msg, "openshell stage");
    let log = AgentEvent::Log {
        level: "stage".to_string(),
        label: "openshell".to_string(),
        value: Some(msg.to_string()),
    };
    let ev = redactor.event(&log);
    let line = redactor.text(msg);
    sink(&line, RawStream::Stderr, Some(&ev));
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    name = "openshell_turn",
    skip_all,
    fields(
        backend = "openshell",
        workspace = %p.workspace.display(),
        model = %turn.agent.model,
        sandbox = tracing::field::Empty,
        // Queryable without waiting for the run/iteration ancestors to export (long spans only
        // reach the backend when they END): which logical session and turn this is.
        session = session.map(|s| s.logical_name.as_str()).unwrap_or(""),
        turn = session.map(|s| s.completed_turns + 1).unwrap_or(1),
    )
)]
async fn try_turn(
    turn: &SandboxTurn<'_>,
    p: &Paths,
    prompt: &str,
    json: bool,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    deadline: Option<crucible::deadline::Deadline>,
    spent: &CostMeter,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<f64> {
    // Ctrl-C plumbing for the whole turn: STOP → this token, tripped by a bridge task; the exec
    // stream and the upload/download children `select!` it. The guard aborts the bridge at turn
    // end (including any `?` bail below).
    let cancel = CancellationToken::new();
    let _bridge = spawn_stop_bridge(cancel.clone(), deadline);

    // Env values and relay files are provisioned below, so the disclosure gate runs here, before
    // the sandbox exists (RFC-0001:C-CAPABILITY-DISCLOSURE).
    if let Some(covered) = turn.disclosure {
        crate::exposure::refuse_uncovered(covered, turn.agent.env, turn.relay)?;
    }

    // The agent harness for this turn (claude default): argv grammar, env script, seed files,
    // stream decoder, and the post-turn transcript contract all come from here.
    let harness = turn.agent.harness;
    let backend = backend(harness);

    // 1. Gateway up (idempotent, boots on the first turn, no-ops after). `None` = the
    //    default supervisor emulator image; the *agent* image is `--from` on create below.
    let gw = open_gateway(turn, redactor, sink).await?;

    // 2. Resolve this harness's model credential: Vertex's static credential becomes a gateway
    //    provider the metadata emulator serves to claude/hermes, and to opencode/pi when the
    //    env names no key (see `provider` docs); codex gets the auth mode selected by
    //    `[agent.codex]`: an API key from the named env or a host-refreshed ChatGPT OAuth token,
    //    seeded as auth.json (step 7b). An API key, whatever the harness, becomes a static
    //    credential the proxy injects on the inference endpoint alone (step 4): the sandbox only
    //    ever holds the gateway's placeholder for it.
    let inference = load_inference(redactor)?;
    let auth = crate::agent::harness::resolve_auth(harness, &inference);
    let gen_ai_system =
        crate::agent::harness::gen_ai_system(auth, turn.agent.model, &inference, turn.agent.env);
    let sandbox_auth = sandbox_auth(turn, auth, &inference, &gw, redactor).await?;
    let model_key = InferenceKey::resolve(auth, &inference, &sandbox_auth, &turn.agent)?;
    if let Some(key) = &model_key {
        ensure_static_provider(&gw, &StaticProvider::inference(key.var), key.value).await?;
    }

    // 2b. Sandbox S3 reads (the read half of the S3 role split): a gateway-minted `aws-s3`
    //     provider signs sandbox S3 egress at the proxy via the read-only sandbox role, which
    //     the gateway holds through the loop pod's projected web-identity token and assumes
    //     again for each mint. Gated on the rendered env, absent, no provider and no S3 signing.
    let aws_provider = ensure_sandbox_s3_provider(&gw).await?;

    let agent_servers = load_agent_servers(turn)?;
    mask_relayed_secrets(turn, redactor);

    // 2d. The run's MCP servers that take agent tokens: each a token-grant provider whose tokens
    //     the sandbox's supervisor obtains from the controller and injects on traffic to that
    //     server alone. One served in this pod is started first.
    let binaries = start_agent_servers(turn, &agent_servers, &gw).await?;

    // 3. Create the sandbox, attaching the managed provider. Best-effort delete first: a prior
    //    turn killed mid-create, or whose cleanup delete failed, leaves the name behind, and a
    //    bare create then fails "already exists" for the rest of the run. Clearing it makes
    //    create idempotent. Labels make the sandbox discoverable via `list --selector`.
    let providers = sandbox_providers(auth, aws_provider, model_key.as_ref(), &agent_servers);
    let (name, basename, sandbox_id) =
        create_sandbox(turn, p, &gw, &providers, redactor, sink).await?;

    // 3a. Bind the sandbox to this run at the controller, which issues the sandbox's agent tokens
    //     only once it is bound. A failed bind leaves the sandbox without tokens, not the run
    //     without its turn.
    bind_sandbox(&name, &basename, sandbox_id, redactor, sink).await;

    // In-process OTLP collector for the sandboxed turn: binds `0.0.0.0` on the turn pod so the
    // sandbox reaches it over the driver-resolved host (same egress pattern as the broker). The
    // port is fixed because the loop pod's deny-ingress NetworkPolicy names sandbox-reachable
    // ports explicitly; an OS-assigned port would be silently dropped there. Opt-in via
    // `CRUCIBLE_OTEL`; a bind failure degrades to telemetry-off (no `otel_summary`, the
    // pricing-table estimate stays the cost fallback). Its `otel.jsonl` is the `otel-log` Tier 2
    // artifact.
    let collector = start_collector(turn, p, session, redactor, sink);
    let meters = collector.as_ref().map(OtelCollector::meters);

    // Best-effort sandbox teardown from here on, so a mid-turn failure still cleans up.
    let result: Result<f64> = async {
        let egress = egress_endpoints(
            turn,
            collector.as_ref(),
            &inference,
            &agent_servers,
            redactor,
        )?;
        let credential_bindings = credential_bindings(
            auth,
            model_key.as_ref(),
            &egress.endpoints,
            &turn.openshell.tls_skip_endpoints,
        )?;
        gw.update_policy_wait_with_tls_skip(
            &name,
            &binaries,
            &egress.endpoints,
            &credential_bindings,
            &turn.openshell.tls_skip_endpoints,
        )
        .await
        .context("applying the sandbox egress policy")?;

        // 5. Upload the workspace (dotfiles included), landing at /sandbox/<basename>.
        upload_workspace(p, &name, &cancel, redactor, sink).await?;

        // 6. Targeted-upload each relayed cred to its sandbox path (never via the repo).
        upload_relays(turn, p, &name, &cancel, redactor).await?;

        // 7. Upload the env script and the prompt to absolute /tmp paths. The collector's OTEL_*
        //    matrix appends after the manifest env (so a later `export` wins), pointing the agent's
        //    exporter at the driver-resolved host.
        let turn_env = sandbox_env(
            turn,
            collector.as_ref(),
            egress.kueue_tunnel.as_ref(),
            auth,
            &inference,
            model_key.as_ref(),
        );
        upload_env_and_prompt(&name, &turn_env.script(harness.spec()), prompt, &cancel).await?;

        let tokens = grant_mcp_tokens(&egress.mcp, &name, &basename, redactor)?;
        let servers = mcp_servers(&egress.mcp, &tokens, &agent_servers);
        let issued =
            issued_key_placeholder(&gw, &name, &sandbox_auth, model_key.as_ref(), &cancel).await?;
        let seeds = backend.seed_files(
            &turn.agent,
            &servers,
            &sandbox_auth.seeded(issued),
            &inference,
        );
        upload_seeds(&name, &seeds, &cancel).await?;
        upload_mcp_skills(&name, harness, &servers, &cancel, redactor, sink).await?;

        // The sandbox itself is intentionally per-turn-fresh. A continuing solver gets
        // only its private native transcript restored outside the uploaded workspace; world state
        // still comes exclusively from Crucible's retain/restore decision.
        if let Some(session) = session
            && session.is_resume()
        {
            restore_private_session(p, harness, session, &gw, &name, &cancel).await?;
        }

        let refresher = spawn_vertex_refresher(auth, &gw, redactor);
        let pump = stream_pump(turn, backend, meters.as_ref());
        let exec = AgentExec {
            turn,
            session,
            gw: &gw,
            name: &name,
            basename: &basename,
            mcp_seeded: !servers.is_empty(),
            opts: ExecOpts {
                json,
                cancel: &cancel,
            },
            spent,
            redactor,
        };
        let exec_result = run_agent(&exec, pump, sink).await?;
        if let Some(refresher) = &refresher {
            refresher.abort();
        }
        // An exec that failed is exactly when the sandbox's own account of itself matters, and it
        // is about to be deleted. Replay it before unwinding: a turn that exits non-zero having
        // written nothing to stderr is otherwise indistinguishable from one that never started.
        if exec_result.is_err() {
            replay_sandbox_log(&gw, &name, LogReplay::Tail, redactor, sink).await;
        }
        let mut cost = exec_result?;
        spent.raise(cost.total());

        // 8a. Agent exited: roll the captured OTLP jsonl up into the `otel_summary` event
        //     (authoritative cost, per-model usage, API latency).
        observe_otel_summary(collector.as_ref(), &mut cost, spent, redactor, sink);

        // 8b. Sweep the sandbox log for egress denials before teardown. An agent probing
        //     blocked endpoints mid-turn is signal (reward-hacking telemetry), so denials
        //     land in the run log. Best-effort: a logs failure never fails the turn.
        replay_sandbox_log(&gw, &name, LogReplay::DenialsOnly, redactor, sink).await;

        // 9. Download the workspace back (the agent's edits round-trip to the host).
        stage(
            redactor,
            sink,
            "agent turn done — downloading the workspace",
        );
        let sandbox_workdir = SandboxLayout::workdir(&basename);
        retrieve_workspace(&name, &sandbox_workdir, p.workspace.as_path(), &cancel).await?;

        // Save the updated native transcript before telemetry parsing and teardown. It is private
        // 0600 runtime state, never appended to session.jsonl or published with the run record.
        if let Some(session) = session {
            persist_private_session(p, harness, session, &gw, &name, &cancel).await?;
        }

        // The post-turn transcript fetch: pure telemetry garnish for claude (export-gated), but
        // a backfill harness's ONLY source of result events + cost, so for those it runs
        // unconditionally and a failure is loud (see `graft_turn_telemetry`).
        if harness.spec().backfill_required
            || turn.interactive.is_some()
            || crate::agent::engine::TurnExport::resolve().emits_anything()
        {
            graft_turn_telemetry(
                harness,
                gen_ai_system,
                &gw,
                &name,
                &cancel,
                redactor,
                &mut cost,
                sink,
            )
            .await;
            spent.raise(cost.total());
        }
        Ok(cost.total())
    }
    .await;

    // 10. Per-turn-fresh: delete the sandbox unless retrieval failed and it is the recovery copy.
    teardown(turn, &gw, &name, &result).await;
    result
}

async fn teardown(turn: &SandboxTurn<'_>, gw: &Gateway, name: &str, result: &Result<f64>) {
    if !matches!(result, Err(e) if e.downcast_ref::<OpenshellCliError>().is_some_and(|e| matches!(e, OpenshellCliError::WorkspaceRecovery { .. })))
    {
        let _ = gw.delete_sandbox(name).await;
    }
    for server in turn.mcp {
        if let Err(e) = server.tokens.revoke(name) {
            tracing::warn!("revoking {name}'s token on [mcp.{}]: {e:#}", server.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::openshell::run::*;

    #[test]
    fn an_orchestration_error_is_classified_by_the_typed_error_in_its_chain() {
        let gateway = anyhow::Error::from(gateway::GatewayError::HealthTimeout {
            waited: std::time::Duration::from_secs(60),
            last_status: String::new(),
            log_tail: String::new(),
        })
        .context("ensuring the openshell gateway is up");
        assert_eq!(transport_cause(&gateway), TransportCause::Gateway);
        let sandbox = anyhow::Error::from(grpc::GrpcError::SandboxErrorPhase {
            name: "ci-1".into(),
        })
        .context("creating the openshell sandbox");
        assert_eq!(transport_cause(&sandbox), TransportCause::Sandbox);
        let exited = anyhow::Error::from(OpenshellCliError::AgentExit { code: 127 });
        assert_eq!(transport_cause(&exited), TransportCause::Agent);
        let broke = anyhow::Error::from(OpenshellCliError::ExecStreamBroke {
            code: tonic::Code::Unavailable,
            message: "reset".into(),
        });
        assert_eq!(transport_cause(&broke), TransportCause::Agent);
        let cli = anyhow::Error::from(OpenshellCliError::Failed {
            label: "provider register".into(),
            stderr: "denied".into(),
        });
        assert_eq!(transport_cause(&cli), TransportCause::Other);
        assert_eq!(
            transport_cause(&anyhow::Error::from(std::io::Error::other("no runtime"))),
            TransportCause::Other
        );
    }

    /// A non-zero agent exit names the code and says the wrapper may have failed before the agent
    /// ran, rather than being reported as a turn that produced no verdict.
    #[test]
    fn a_non_zero_agent_exit_is_its_own_error() {
        let e = OpenshellCliError::AgentExit { code: 127 };
        let msg = e.to_string();
        assert!(
            msg.contains("127"),
            "the exit code must reach the operator: {msg}"
        );
        assert!(
            msg.contains("without producing a verdict"),
            "must distinguish itself from a parse failure: {msg}"
        );
    }

    /// The meter reports what a turn spent even when the step that would have returned the cost
    /// unwinds instead. This is the shape of the live failure: the agent billed real tokens and
    /// exited non-zero, and the turn reported $0.
    #[test]
    fn a_turn_that_billed_before_it_failed_is_not_reported_free() {
        let spent = CostMeter::default();
        // What `exec_and_stream` does once the pump has finished, before it inspects the exit code.
        spent.raise(0.20629125);
        let outcome = TurnOutcome::failed(
            spent.get(),
            TurnFailure::Orchestration {
                cause: TransportCause::Agent,
                message: OpenshellCliError::AgentExit { code: 1 }.to_string(),
            },
        );
        assert_eq!(outcome.cost_usd, 0.20629125);
        assert!(outcome.failure.is_some());
    }

    /// `raise` is a high-water mark, so banking the cost early and again at the end cannot
    /// double-count it, and a later smaller sample cannot lower it.
    #[test]
    fn the_meter_only_ever_rises() {
        let spent = CostMeter::default();
        spent.raise(0.25);
        spent.raise(0.25);
        assert_eq!(spent.get(), 0.25);
        spent.raise(0.10);
        assert_eq!(spent.get(), 0.25, "a smaller later sample never lowers it");
        spent.raise(0.40);
        assert_eq!(spent.get(), 0.40, "the OTEL rollup can only raise it");
    }

    /// A broken exec stream is not a finished turn. Before this it reported no exit code, and
    /// "no exit code" read as a clean one.
    #[test]
    fn a_plugin_stop_is_a_stopped_turn_through_any_context() {
        let wedged = crate::agent::tool_chain::Wedged {
            calls: vec!["Bash `$ go list -deps ./cmd/server`".into()],
            repeats: 25,
        };
        let reason = StopReason::Wedged(wedged);
        let e = anyhow::Error::from(reason.clone()).context("running the agent in sandbox s-1");
        assert_eq!(failure_of(e), TurnFailure::Stopped(reason));
        let other = anyhow::Error::from(OpenshellCliError::Failed {
            label: "workdir upload".into(),
            stderr: "connection reset".into(),
        })
        .context("uploading the workspace");
        assert!(matches!(
            failure_of(other),
            TurnFailure::Orchestration { message, .. } if message.contains("connection reset")
        ));
    }

    #[test]
    fn a_broken_exec_stream_is_its_own_error() {
        let e = OpenshellCliError::ExecStreamBroke {
            code: tonic::Code::Unavailable,
            message: "broken pipe".to_string(),
        };
        let msg = e.to_string();
        assert!(
            msg.contains("Unavailable"),
            "the code is the classifiable part: {msg}"
        );
        assert!(msg.contains("broken pipe"), "{msg}");
        assert!(msg.contains("before the agent reported an exit"), "{msg}");
    }
}
