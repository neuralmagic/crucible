//! Sandbox turn boundary shared by every isolated agent substrate.
//!
//! Each substrate implements [`SandboxBackend`] and advertises its enforced [`SandboxCapabilities`].
//! [`dispatch_sandbox_turn`] enforces capability admission fail-closed before delegating to the
//! selected substrate, so a pack requiring an unsupported guard refuses rather than degrading.

use crate::agent::agent_session::SessionTurn;
use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::turn::{TurnFailure, TurnOutcome};
use crate::args::{Paths, SandboxTurn};
use crucible::deadline::Deadline;
use crucible::manifest::AgentBackend;
use crucible::sandbox::{Disposition, PolicyRequirements, SandboxCapabilities, admit_policy};
use crucible_contract::TransportCause;
use crucible_harness::redact::Redactor;

/// Borrowed inputs for one sandboxed agent turn.
pub(crate) struct SandboxTurnRequest<'a> {
    pub turn: &'a SandboxTurn<'a>,
    pub paths: &'a Paths,
    pub prompt: &'a str,
    pub json: bool,
    pub session: Option<&'a SessionTurn>,
    pub deadline: Option<Deadline>,
    pub disposition: Disposition,
}

/// An isolated execution substrate capable of running one agent turn.
pub(crate) trait SandboxBackend {
    fn kind(&self) -> AgentBackend;
    fn capabilities(&self) -> SandboxCapabilities;
    fn run_turn(
        &self,
        req: SandboxTurnRequest<'_>,
        sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
    ) -> TurnOutcome;
}

/// OpenShell gateway adapter implementing [`SandboxBackend`].
pub(crate) struct OpenshellSandboxBackend;

impl SandboxBackend for OpenshellSandboxBackend {
    fn kind(&self) -> AgentBackend {
        AgentBackend::Openshell
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities::openshell()
    }

    fn run_turn(
        &self,
        req: SandboxTurnRequest<'_>,
        sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
    ) -> TurnOutcome {
        crate::openshell::run::turn(
            req.turn,
            req.paths,
            req.prompt,
            req.json,
            req.session,
            req.deadline,
            sink,
        )
    }
}

pub(crate) struct SubstrateSandboxBackend;

impl SandboxBackend for SubstrateSandboxBackend {
    fn kind(&self) -> AgentBackend {
        AgentBackend::Substrate
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities::substrate()
    }

    fn run_turn(
        &self,
        req: SandboxTurnRequest<'_>,
        sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
    ) -> TurnOutcome {
        crate::substrate::run_turn(
            crate::substrate::TurnInput {
                turn: req.turn,
                paths: req.paths,
                prompt: req.prompt,
                json: req.json,
                session: req.session,
                deadline: req.deadline,
                disposition: req.disposition,
            },
            sink,
        )
    }
}

pub(crate) fn resolve_backend(backend: AgentBackend) -> Option<Box<dyn SandboxBackend>> {
    match backend {
        AgentBackend::Openshell => Some(Box::new(OpenshellSandboxBackend)),
        AgentBackend::Substrate => Some(Box::new(SubstrateSandboxBackend)),
        AgentBackend::Local | AgentBackend::Command => None,
    }
}

pub(crate) fn dispatch_sandbox_turn(
    backend: &dyn SandboxBackend,
    req: SandboxTurnRequest<'_>,
    mut sink: impl FnMut(&str, RawStream, Option<&AgentEvent>),
) -> TurnOutcome {
    let caps = backend.capabilities();
    let reqs = PolicyRequirements::from_turn_policy(req.turn.openshell, req.turn.relay);
    if let Err(refusal) = admit_policy(backend.kind(), &caps, &reqs) {
        let redactor = Redactor::with_rules(req.turn.secret_rules.clone());
        let message = redactor.text(&refusal.to_string()).into_owned();
        let error = AgentEvent::Error {
            error_type: backend.kind().as_str().into(),
            message: message.clone(),
        };
        let ev = redactor.event(&error);
        sink("", RawStream::Stderr, Some(&ev));
        return TurnOutcome::failed(
            0.0,
            TurnFailure::Orchestration {
                cause: TransportCause::Sandbox,
                message,
            },
        );
    }
    backend.run_turn(req, &mut sink)
}

#[cfg(test)]
mod tests {
    use crate::agent::event::AgentEvent;
    use crate::agent::sandbox::{SandboxTurnRequest, dispatch_sandbox_turn, resolve_backend};
    use crate::agent::turn::TurnFailure;
    use crate::args::{Args, Paths};
    use clap::Parser;
    use crucible::manifest::AgentBackend;
    use crucible::sandbox::{Disposition, SandboxCapability};
    use crucible_contract::TransportCause;
    use std::path::PathBuf;

    fn test_args(extra: &[&str]) -> Args {
        let mut argv = vec!["crucible"];
        argv.extend_from_slice(extra);
        let mut args = crate::cli::Cli::parse_from(argv).run;
        args.secret_rules = crate::testing::secret_rules();
        args
    }

    fn test_paths() -> Paths {
        Paths::for_worktree(
            PathBuf::from("/tmp/crucible-sandbox-test"),
            PathBuf::from("/tmp/crucible-sandbox-test/state"),
            None,
        )
    }

    #[test]
    fn resolve_backend_returns_implementations_only_for_sandboxed_backends() {
        assert!(resolve_backend(AgentBackend::Local).is_none());
        assert!(resolve_backend(AgentBackend::Command).is_none());
        let os = resolve_backend(AgentBackend::Openshell).expect("openshell");
        assert_eq!(os.kind(), AgentBackend::Openshell);
        assert!(os.capabilities().has(SandboxCapability::PerBinaryEgress));
        let sub = resolve_backend(AgentBackend::Substrate).expect("substrate");
        assert_eq!(sub.kind(), AgentBackend::Substrate);
        assert!(sub.capabilities().has(SandboxCapability::Checkpointing));
    }

    #[test]
    fn dispatch_sandbox_turn_refuses_unsupported_policy_before_calling_substrate() {
        let mut args = test_args(&["--agent-backend", "substrate"]);
        args.openshell.binaries = vec!["/usr/local/bin/claude".into()];
        let sandbox_turn = args.sandbox_turn();
        let paths = test_paths();
        let backend = resolve_backend(AgentBackend::Substrate).expect("substrate");
        let mut events = Vec::new();

        let outcome = dispatch_sandbox_turn(
            backend.as_ref(),
            SandboxTurnRequest {
                turn: &sandbox_turn,
                paths: &paths,
                prompt: "hello",
                json: false,
                session: None,
                deadline: None,
                disposition: Disposition::Destroy,
            },
            |_, _, ev| {
                if let Some(ev) = ev {
                    events.push(ev.clone());
                }
            },
        );

        assert_eq!(outcome.cost_usd, 0.0);
        match outcome.failure() {
            Some(TurnFailure::Orchestration { cause, message }) => {
                assert_eq!(*cause, TransportCause::Sandbox);
                assert!(message.contains("per_binary_egress"), "{message}");
            }
            other => panic!("expected sandbox capability refusal, got {other:?}"),
        }
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::Error { error_type, .. }] if error_type == "substrate"
        ));
    }
}
