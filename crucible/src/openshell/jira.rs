//! The run's `crucible-jira` native sidecar. The loop never holds the run's Jira credential: it
//! waits for the sidecar to listen, and its grant, egress, `.mcp.json` entry, and SEP-2640 skill
//! hydration are any agent server's ([`crate::openshell::agent_servers`]).

use anyhow::Result;
use std::time::{Duration, Instant};

const BOOT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
#[error("crucible-jira did not start listening on {probe} within {seconds}s")]
struct BootTimeout {
    probe: String,
    seconds: u64,
}

pub struct Jira {
    pub port: u16,
}

impl Jira {
    pub fn wait_ready(&self) -> Result<()> {
        let probe = format!("127.0.0.1:{}", self.port);
        let deadline = Instant::now() + BOOT_TIMEOUT;
        while Instant::now() < deadline {
            if crate::control::broker::port_open(&probe) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(BootTimeout {
            probe,
            seconds: BOOT_TIMEOUT.as_secs(),
        }
        .into())
    }
}
