use serde::{Deserialize, Serialize};

/// Which way is better. `lower` (latency, failures) or `higher` (throughput, score).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Lower,
    Higher,
}

impl Direction {
    /// Strictly-better test for the keep rule (and the gate self-test's discrimination check).
    pub fn better(self, score: f64, best: f64) -> bool {
        match self {
            Direction::Lower => score < best,
            Direction::Higher => score > best,
        }
    }
}
