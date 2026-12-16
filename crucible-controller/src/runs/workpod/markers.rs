use std::time::Duration;

pub(crate) const WORK_KIND_LABEL: &str = "crucible.io/work-kind";

/// The fragment identifying the loop-run wrapper's session delimiter line
/// (`=== SESSION (rc=$rc) ===`, `crucible/src/deploy/render.rs`'s `wrapper_script`): everything
/// after that line in the pod's logs is the `cat` of the run's `state/session.jsonl`. Shared
/// literal in `crucible-contract`.
pub use crucible_contract::RUN_SESSION_DELIMITER;

/// A FAILED pod is kept this long after it went terminal so an operator can `kubectl logs` it, then a
/// sweep deletes it. Succeeded pods are deleted immediately on result collection (their verdict is
/// already in the ledger). Retention is also capped by count ([`sweep_failed_pod_overflow`],
/// `failed_pod_keep`): a failure storm sweeps everything past the newest N well before this window.
pub(crate) const FAILED_POD_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
