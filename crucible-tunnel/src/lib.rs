//! The SPIRE mTLS tunnel between a run and its exposed Kueue workloads.
//!
//! A workload's tunnel sidecar terminates mTLS on [`DEFAULT_TUNNEL_PORT`], reads a 2-byte
//! big-endian port, answers one status byte and then forwards to that local port. A client
//! reaches it through the [`proxy`]: the loop pod runs one for its tasks and sandboxed agents,
//! and a workload that reaches its run's other workloads runs one as a sidecar.

pub mod proxy;

use crucible_crypto::spiffe_mtls::{SpiffeId, SpiffeMtlsError};

pub const DEFAULT_TUNNEL_PORT: u16 = 8443;
pub const DEFAULT_PROXY_PORT: u16 = 8854;
pub const ENV_TUNNEL_PROXY: &str = "CRUCIBLE_KUEUE_TUNNEL_PROXY";
pub const STATUS_OK: u8 = 0;
pub const STATUS_FORBIDDEN: u8 = 1;
pub const STATUS_BAD_GATEWAY: u8 = 2;

/// Workload-side tunnel sidecar implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
pub enum TunnelBackend {
    #[default]
    Crucible,
    Ghostunnel,
}

impl TunnelBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crucible => "crucible",
            Self::Ghostunnel => "ghostunnel",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "crucible" => Some(Self::Crucible),
            "ghostunnel" => Some(Self::Ghostunnel),
            _ => None,
        }
    }
}

/// The SPIFFE ID SPIRE issues a workload `crucible-kueue` admitted for a run.
pub fn workload_spiffe_id(
    trust_domain: &str,
    namespace: &str,
    run_id: &str,
    workload: &str,
) -> Result<SpiffeId, SpiffeMtlsError> {
    SpiffeId::parse(&format!(
        "spiffe://{trust_domain}/crucible/kueue/{namespace}/{run_id}/{workload}"
    ))
}

/// Every workload of a run in a namespace, as a peer a tunnel sidecar admits.
pub fn run_workloads_spiffe_id(
    trust_domain: &str,
    namespace: &str,
    run_id: &str,
) -> Result<SpiffeId, SpiffeMtlsError> {
    SpiffeId::parse(&format!(
        "spiffe://{trust_domain}/crucible/kueue/{namespace}/{run_id}/"
    ))
}
