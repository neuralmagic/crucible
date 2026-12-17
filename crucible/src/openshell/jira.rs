//! The run's `crucible-jira` native sidecar. The loop never holds the run's Jira credential: it
//! waits for the sidecar to listen, and its grant, egress, `.mcp.json` entry, and SEP-2640 skill
//! hydration are any agent server's ([`crate::openshell::agent_servers`]).

use anyhow::Result;
use crucible::openshell::sidecar::Sidecar;
use std::time::Duration;

const SIDECAR: Sidecar = Sidecar {
    name: "crucible-jira",
    boot_timeout: Duration::from_secs(30),
    poll: Duration::from_millis(200),
};

pub struct Jira {
    pub port: u16,
}

impl Jira {
    pub fn wait_ready(&self) -> Result<()> {
        let probe = format!("127.0.0.1:{}", self.port);
        Ok(SIDECAR.wait_listening(&probe, || crucible::openshell::port_open(&probe))?)
    }
}
