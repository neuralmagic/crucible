//! Agent Substrate (`agent-substrate/substrate`) sandbox backend stub.
//!
//! Models the actor-multiplexed, checkpoint/restore execution boundary (`ateapi` gRPC endpoint,
//! `ActorTemplate`, `WorkerPool`, `atenet` egress, and `atelet` snapshots). Fails closed until the
//! live `ateapi` client transport is wired.

use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::sandbox::{SandboxBackend, SandboxTurnRequest};
use crate::agent::turn::{TurnFailure, TurnOutcome};
use crucible::manifest::AgentBackend;
use crucible::sandbox::{Disposition, SandboxCapabilities};
use crucible_contract::TransportCause;
use crucible_harness::redact::Redactor;

pub(crate) const ENV_ENDPOINT: &str = "CRUCIBLE_SUBSTRATE_ENDPOINT";
pub(crate) const ENV_ACTOR_TEMPLATE: &str = "CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE";
pub(crate) const ENV_WORKER_POOL: &str = "CRUCIBLE_SUBSTRATE_WORKER_POOL";

/// Connection and placement configuration for an Agent Substrate control plane (`ateapi`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubstrateConfig {
    pub endpoint: String,
    pub actor_template: String,
    pub worker_pool: Option<String>,
}

/// Why a Substrate turn could not be dispatched.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SubstrateError {
    #[error(
        "substrate backend requires {var} to be set (point it at the Agent Substrate ateapi \
         endpoint or ActorTemplate)"
    )]
    MissingConfig { var: &'static str },
    #[error(
        "substrate backend spike is wired through capability admission for {endpoint} \
         (actor_template={actor_template}, disposition={disposition:?}), but the ateapi gRPC \
         client is not implemented yet"
    )]
    NotImplemented {
        endpoint: String,
        actor_template: String,
        disposition: Disposition,
    },
}

impl SubstrateConfig {
    pub(crate) fn from_lookup(
        mut lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, SubstrateError> {
        let endpoint = lookup(ENV_ENDPOINT)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or(SubstrateError::MissingConfig { var: ENV_ENDPOINT })?;
        let actor_template = lookup(ENV_ACTOR_TEMPLATE)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or(SubstrateError::MissingConfig {
                var: ENV_ACTOR_TEMPLATE,
            })?;
        let worker_pool = lookup(ENV_WORKER_POOL)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        Ok(Self {
            endpoint,
            actor_template,
            worker_pool,
        })
    }

    pub(crate) fn from_env() -> Result<Self, SubstrateError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }
}

/// Sandbox backend targeting Google's Agent Substrate (`ateapi`).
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
        let redactor = Redactor::with_rules(req.turn.secret_rules.clone());
        let err = match SubstrateConfig::from_env() {
            Ok(cfg) => SubstrateError::NotImplemented {
                endpoint: cfg.endpoint,
                actor_template: cfg.actor_template,
                disposition: req.disposition,
            },
            Err(err) => err,
        };
        let message = redactor.text(&err.to_string()).into_owned();
        let error = AgentEvent::Error {
            error_type: "substrate".into(),
            message: message.clone(),
        };
        let ev = redactor.event(&error);
        sink("", RawStream::Stderr, Some(&ev));
        TurnOutcome::failed(
            0.0,
            TurnFailure::Orchestration {
                cause: TransportCause::Gateway,
                message,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::substrate::{
        ENV_ACTOR_TEMPLATE, ENV_ENDPOINT, ENV_WORKER_POOL, SubstrateConfig, SubstrateError,
    };

    #[test]
    fn substrate_config_requires_endpoint_and_actor_template() {
        let missing_endpoint = SubstrateConfig::from_lookup(|_| None).expect_err("missing");
        assert_eq!(
            missing_endpoint,
            SubstrateError::MissingConfig { var: ENV_ENDPOINT }
        );

        let missing_template = SubstrateConfig::from_lookup(|k| match k {
            ENV_ENDPOINT => Some("https://ateapi.substrate.svc:443".into()),
            _ => None,
        })
        .expect_err("missing template");
        assert_eq!(
            missing_template,
            SubstrateError::MissingConfig {
                var: ENV_ACTOR_TEMPLATE
            }
        );

        let ok = SubstrateConfig::from_lookup(|k| match k {
            ENV_ENDPOINT => Some("https://ateapi.substrate.svc:443".into()),
            ENV_ACTOR_TEMPLATE => Some("crucible-agent-v1".into()),
            ENV_WORKER_POOL => Some("warm-pool-a".into()),
            _ => None,
        })
        .expect("configured");
        assert_eq!(ok.endpoint, "https://ateapi.substrate.svc:443");
        assert_eq!(ok.actor_template, "crucible-agent-v1");
        assert_eq!(ok.worker_pool.as_deref(), Some("warm-pool-a"));
    }
}
