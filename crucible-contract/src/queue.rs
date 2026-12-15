//! How long a run has waited for a scheduler to admit its workloads: what the controller answers
//! at `/api/runs/{run}/queue`, and what the engine's wall-clock ceiling does not count.

use serde::{Deserialize, Serialize};

/// The run's queued time as of the controller's last look at its workloads.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RunQueue {
    /// Wall time during which at least one of the run's workloads waited for admission.
    pub queued_secs: f64,
    /// At least one workload was still waiting when the controller last looked.
    pub waiting: bool,
}
