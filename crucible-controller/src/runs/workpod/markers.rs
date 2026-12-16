use std::time::Duration;

/// The label key every controller-owned work pod carries (`crucible.io/work-kind`), value the
/// [`WorkKind::label_value`] — the selector a sweep reconciles `work_pods` rows against, and the
/// same key `crucible deploy render-turn` stamps on a turn pod. A loop-run pod (`deploy render`,
/// which knows nothing of work kinds) gets it stamped on by [`stamp_run_pod`].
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
