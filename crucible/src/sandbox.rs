//! Substrate-neutral sandbox capabilities, lifecycle disposition, and fail-closed policy admission.
//!
//! Each sandbox substrate advertises the enforcement guarantees it actually provides. Before a
//! turn runs, [`admit_policy`] compares what the pack's sandbox policy demands against the chosen
//! substrate's capabilities and refuses rather than silently degrading an enforcement boundary.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::manifest::{AgentBackend, OpenshellCfg, RelayFile};

/// An enforcement or lifecycle guarantee a sandbox substrate may provide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxCapability {
    /// Host/port deny-by-default egress allowlist and deny overrides.
    EgressAllowlist,
    /// Per-executable egress restrictions (`binaries` / `deny_binaries`).
    PerBinaryEgress,
    /// Filesystem confinement outside the workspace (`read_only_paths`).
    FsConfinement,
    /// Post-turn sweep of blocked egress attempts into session telemetry.
    DenialTelemetry,
    /// Per-sandbox or per-actor identity attestation bound at the controller.
    WorkloadAttestation,
    /// Out-of-band file relay for credentials without persisting raw secrets in snapshots.
    CredentialRelay,
    /// Suspending and restoring sandbox RAM and filesystem state across turns.
    Checkpointing,
}

impl SandboxCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            SandboxCapability::EgressAllowlist => "egress_allowlist",
            SandboxCapability::PerBinaryEgress => "per_binary_egress",
            SandboxCapability::FsConfinement => "fs_confinement",
            SandboxCapability::DenialTelemetry => "denial_telemetry",
            SandboxCapability::WorkloadAttestation => "workload_attestation",
            SandboxCapability::CredentialRelay => "credential_relay",
            SandboxCapability::Checkpointing => "checkpointing",
        }
    }
}

impl fmt::Display for SandboxCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The set of guarantees advertised by one sandbox substrate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    caps: BTreeSet<SandboxCapability>,
}

impl FromIterator<SandboxCapability> for SandboxCapabilities {
    fn from_iter<T: IntoIterator<Item = SandboxCapability>>(iter: T) -> Self {
        Self {
            caps: iter.into_iter().collect(),
        }
    }
}

impl SandboxCapabilities {
    pub fn has(&self, cap: SandboxCapability) -> bool {
        self.caps.contains(&cap)
    }

    pub fn iter(&self) -> impl Iterator<Item = SandboxCapability> + '_ {
        self.caps.iter().copied()
    }

    /// Guarantees enforced by the OpenShell gateway backend.
    pub fn openshell() -> Self {
        Self::from_iter([
            SandboxCapability::EgressAllowlist,
            SandboxCapability::PerBinaryEgress,
            SandboxCapability::FsConfinement,
            SandboxCapability::DenialTelemetry,
            SandboxCapability::WorkloadAttestation,
            SandboxCapability::CredentialRelay,
        ])
    }

    /// Guarantees enforced by an Agent Substrate backend (`atenet` L7 egress, per-actor
    /// attestation, and `atelet` Zstd checkpoint/restore).
    ///
    /// Raw file relays are intentionally withheld: Substrate checkpoints actor disk and RAM to
    /// object storage, so credentials must stay behind external brokers rather than inside the
    /// actor filesystem.
    pub fn substrate() -> Self {
        Self::from_iter([
            SandboxCapability::EgressAllowlist,
            SandboxCapability::WorkloadAttestation,
            SandboxCapability::Checkpointing,
        ])
    }

    /// Guarantees enforced by `backend`, or `None` for non-sandboxed backends (`local`, `command`).
    pub fn for_backend(backend: AgentBackend) -> Option<Self> {
        match backend {
            AgentBackend::Openshell => Some(Self::openshell()),
            AgentBackend::Substrate => Some(Self::substrate()),
            AgentBackend::Local | AgentBackend::Command => None,
        }
    }
}

/// What a turn asks the substrate to do with the sandbox handle once the turn ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Tear the sandbox down permanently.
    Destroy,
    /// Checkpoint and suspend the sandbox so a subsequent turn can resume it.
    Hibernate,
}

/// Opaque identifier of a substrate checkpoint for rollback or mid-run resume.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SnapshotId(String);

impl SnapshotId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One enforcement requirement a pack's sandbox configuration places on its substrate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyRequirement {
    pub capability: SandboxCapability,
    pub reason: &'static str,
}

/// Enforcement requirements derived from a turn's manifest policy and relays.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyRequirements {
    items: Vec<PolicyRequirement>,
}

impl PolicyRequirements {
    /// Derive the capabilities required to enforce `policy` and deliver `relays` without silent
    /// degradation.
    pub fn from_turn_policy(policy: &OpenshellCfg, relays: &[RelayFile]) -> Self {
        let mut items = Vec::new();
        if !policy.inherit_defaults
            || !policy.endpoints.is_empty()
            || !policy.deny_endpoints.is_empty()
            || !policy.tls_skip_endpoints.is_empty()
        {
            items.push(PolicyRequirement {
                capability: SandboxCapability::EgressAllowlist,
                reason: "egress endpoint policy (endpoints/deny_endpoints/inherit_defaults=false)",
            });
        }
        if !policy.binaries.is_empty() || !policy.deny_binaries.is_empty() {
            items.push(PolicyRequirement {
                capability: SandboxCapability::PerBinaryEgress,
                reason: "per-binary egress rules (binaries/deny_binaries)",
            });
        }
        if !policy.read_only_paths.is_empty() {
            items.push(PolicyRequirement {
                capability: SandboxCapability::FsConfinement,
                reason: "filesystem confinement (read_only_paths)",
            });
        }
        if !relays.is_empty() {
            items.push(PolicyRequirement {
                capability: SandboxCapability::CredentialRelay,
                reason: "relayed credential files ([agent.relay])",
            });
        }
        Self { items }
    }

    pub fn items(&self) -> &[PolicyRequirement] {
        &self.items
    }
}

/// Why a substrate refused to run a turn whose policy exceeds its enforced guarantees.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "sandbox backend {backend} cannot enforce {missing}; remove those manifest declarations or \
     select a backend that provides them (such as openshell)"
)]
pub struct CapabilityRefusal {
    pub backend: AgentBackend,
    pub unsupported: Vec<PolicyRequirement>,
    missing: String,
}

/// Verify that `caps` satisfies every requirement in `reqs`. Fails closed on the first missing
/// capability set, naming the backend and every unsatisfied requirement.
pub fn admit_policy(
    backend: AgentBackend,
    caps: &SandboxCapabilities,
    reqs: &PolicyRequirements,
) -> Result<(), CapabilityRefusal> {
    let unsupported: Vec<PolicyRequirement> = reqs
        .items()
        .iter()
        .filter(|req| !caps.has(req.capability))
        .cloned()
        .collect();
    if unsupported.is_empty() {
        return Ok(());
    }
    let missing = unsupported
        .iter()
        .map(|req| format!("{} ({})", req.capability, req.reason))
        .collect::<Vec<_>>()
        .join(", ");
    Err(CapabilityRefusal {
        backend,
        unsupported,
        missing,
    })
}

#[cfg(test)]
mod tests {
    use crate::manifest::{AgentBackend, OpenshellCfg, RelayFile};
    use crate::sandbox::{
        PolicyRequirements, SandboxCapabilities, SandboxCapability, admit_policy,
    };

    #[test]
    fn openshell_admits_every_openshell_policy_feature_and_relay() {
        let policy = OpenshellCfg {
            endpoints: vec!["api.anthropic.com:443:read-write".into()],
            binaries: vec!["/usr/local/bin/claude".into()],
            read_only_paths: vec!["/opt/tools".into()],
            inherit_defaults: false,
            ..OpenshellCfg::default()
        };
        let relays = vec![RelayFile {
            dest: ".kube/config".into(),
            from_file: Some("/run/secrets/kubeconfig".into()),
            ..RelayFile::default()
        }];
        let reqs = PolicyRequirements::from_turn_policy(&policy, &relays);
        assert!(
            admit_policy(
                AgentBackend::Openshell,
                &SandboxCapabilities::openshell(),
                &reqs
            )
            .is_ok()
        );
    }

    #[test]
    fn substrate_admits_endpoint_egress_policy_without_per_binary_or_landlock_rules() {
        let policy = OpenshellCfg {
            endpoints: vec!["api.anthropic.com:443:read-write".into()],
            deny_endpoints: vec!["github.com:443:full".into()],
            inherit_defaults: true,
            ..OpenshellCfg::default()
        };
        let reqs = PolicyRequirements::from_turn_policy(&policy, &[]);
        assert!(
            admit_policy(
                AgentBackend::Substrate,
                &SandboxCapabilities::substrate(),
                &reqs
            )
            .is_ok()
        );
    }

    #[test]
    fn substrate_refuses_per_binary_egress_read_only_paths_and_raw_relays_fail_closed() {
        let policy = OpenshellCfg {
            binaries: vec!["/usr/local/bin/claude".into()],
            read_only_paths: vec!["/opt/tools".into()],
            ..OpenshellCfg::default()
        };
        let relays = vec![RelayFile {
            dest: ".kube/config".into(),
            from_file: Some("/run/secrets/kubeconfig".into()),
            ..RelayFile::default()
        }];
        let reqs = PolicyRequirements::from_turn_policy(&policy, &relays);
        let err = admit_policy(
            AgentBackend::Substrate,
            &SandboxCapabilities::substrate(),
            &reqs,
        )
        .expect_err("substrate must refuse unsupported enforcement rules");
        let caps: Vec<SandboxCapability> = err.unsupported.iter().map(|r| r.capability).collect();
        assert_eq!(
            caps,
            vec![
                SandboxCapability::PerBinaryEgress,
                SandboxCapability::FsConfinement,
                SandboxCapability::CredentialRelay,
            ]
        );
        let msg = err.to_string();
        assert!(msg.contains("substrate"), "{msg}");
        assert!(msg.contains("per_binary_egress"), "{msg}");
        assert!(msg.contains("fs_confinement"), "{msg}");
        assert!(msg.contains("credential_relay"), "{msg}");
    }
}
