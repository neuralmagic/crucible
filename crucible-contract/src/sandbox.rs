//! A run pod's claim on the OpenShell sandboxes it creates. The engine binds each new sandbox to
//! its run at the controller, which issues agent tokens only to bound sandboxes.

use serde::{Deserialize, Serialize};

/// Body of `POST /api/sandbox-bindings/runs/{run_id}` ([`binding_path`]), authenticated by the run's
/// pod token.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxBinding {
    /// The gateway-assigned sandbox id, the last segment of the sandbox supervisor's SPIFFE ID.
    pub sandbox_id: String,
    /// The absolute path the workspace is uploaded to inside the sandbox; the `workdir` claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substrate_atespace: Option<String>,
}

pub fn substrate_sandbox_id(atespace: &str, actor: &str) -> String {
    format!("{atespace}.{actor}")
}

/// The controller's agent token endpoint, which sandbox supervisors exchange their JWT-SVIDs at
/// for tokens to the run's MCP servers.
pub const ENV_AGENT_TOKEN_ENDPOINT: &str = "CRUCIBLE_AGENT_TOKEN_ENDPOINT";

/// The audience supervisors request their JWT-SVIDs for: the controller's issuer identifier.
pub const ENV_AGENT_SVID_AUDIENCE: &str = "CRUCIBLE_AGENT_SVID_AUDIENCE";

/// The bind endpoint for run `run_id`, relative to the controller's URL. The run's pod token
/// authenticates it.
pub fn binding_path(run_id: &str) -> String {
    format!(
        "/api/sandbox-bindings/runs/{}",
        crate::artifact::path_segment(run_id)
    )
}
