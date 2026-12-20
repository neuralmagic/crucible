//! The run's `crucible-git`, which the controller runs as a sidecar of the loop pod when it granted
//! the run the `git` server. The loop never holds the run's GitHub credential: it waits for the
//! sidecar to listen, and hands it the run's output bounds through the directory they share.
//! Its grant, egress and `.mcp.json` entry are any agent server's
//! ([`crate::openshell::agent_servers`]).

use anyhow::{Context, Result};
use crucible::openshell::sidecar::Sidecar;
use crucible_contract::git::{BOUNDS_FILE, Bounds, SHARED_DIR, TLS_BIND};
use std::time::Duration;

const SIDECAR: Sidecar = Sidecar {
    name: "crucible-git",
    boot_timeout: Duration::from_secs(30),
    poll: Duration::from_millis(200),
};

/// The sidecar on `port` for sandboxes and at [`TLS_BIND`] as GitHub for tasks.
pub struct Git {
    pub port: u16,
}

impl Git {
    fn listening(&self) -> bool {
        crucible::openshell::port_open(&format!("127.0.0.1:{}", self.port))
            && crucible::openshell::port_open(TLS_BIND)
    }

    /// Wait until both of the sidecar's listeners accept connections.
    pub fn wait_ready(&self) -> Result<()> {
        let probe = format!("127.0.0.1:{} and {TLS_BIND}", self.port);
        Ok(SIDECAR.wait_listening(&probe, || self.listening())?)
    }
}

/// Hand the sidecar the run's resolved output bounds. A pod without the shared directory runs no
/// sidecar, so there is nothing to write.
pub fn write_bounds(bounds: &crate::outputs::RunBounds) -> Result<()> {
    if !std::path::Path::new(SHARED_DIR).is_dir() {
        return Ok(());
    }
    let doc = Bounds {
        outputs: bounds.resolved().clone(),
        params: bounds.params().clone(),
    };
    let json = serde_json::to_vec(&doc).context("serializing the run's bounds for crucible-git")?;
    let tmp = std::path::Path::new(SHARED_DIR).join(".bounds.json.tmp");
    std::fs::write(&tmp, json).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, BOUNDS_FILE).with_context(|| format!("publishing {BOUNDS_FILE}"))
}
