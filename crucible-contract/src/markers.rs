//! The shared stdout marker literals, the `managed-by` label, and the ingest env-var names.
//! `crucible` and `crucible-controller` both use these single definitions, so the two sides
//! cannot drift.

/// The fragment identifying the loop-run wrapper's session delimiter line
/// (`=== SESSION (rc=$rc) ===`): everything after the LAST such line in the pod's logs is the
/// `cat` of the run's `state/session.jsonl`.
pub const RUN_SESSION_DELIMITER: &str = "SESSION (rc=";

/// The prefix the loop-run wrapper puts on each `state/session.jsonl` line it echoes into the pod
/// log while the run is live: `CRUCIBLE_SESSION_LINE <n> <line>`, where `n` is the line's 1-based
/// index in the file, the same seq the post-delimiter dump and the control bridge give it.
pub const RUN_SESSION_ECHO_MARKER: &str = "CRUCIBLE_SESSION_LINE ";

/// The longest session line the wrapper echoes live, in bytes: room for a large plan's
/// `plan_admitted`, which a viewer needs to show any task. A longer line keeps its index and
/// reaches the viewer with the stored session instead.
pub const RUN_SESSION_ECHO_MAX: usize = 1024 * 1024;

/// A [`RUN_SESSION_ECHO_MARKER`] line's index and session line.
pub fn parse_session_echo(line: &str) -> Option<(u64, &str)> {
    let rest = line.strip_prefix(RUN_SESSION_ECHO_MARKER)?;
    let (seq, session) = rest.split_once(' ').unwrap_or((rest, ""));
    let seq: u64 = seq.parse().ok().filter(|seq| *seq > 0)?;
    Some((seq, session))
}

/// The file under a run's state directory that marks its session log as not uploaded, so the
/// loop-run wrapper prints the log after the session delimiter for the controller to scrape.
pub const RUN_SESSION_UNDELIVERED: &str = "session.undelivered";

/// The `managed-by` label key every rendered loop/turn pod carries, so `crucible ps` and the
/// controller's pod-completion watch can select the pods this system owns.
pub const MANAGED_BY_KEY: &str = "app.kubernetes.io/managed-by";

/// The `managed-by` label value.
pub const MANAGED_BY_VALUE: &str = "crucible";

/// The `key=value` label selector form of the `managed-by` label, for kube list/watch calls.
pub const MANAGED_BY_SELECTOR: &str = "app.kubernetes.io/managed-by=crucible";

/// Env var naming the run a pod belongs to. A controller-dispatched run carries the controller's
/// run id, which is what the UI's `/runs/{id}` page and every report link key on.
pub const ENV_RUN_NAME: &str = "CRUCIBLE_RUN_NAME";

/// Env var carrying the name a person reads a run by (`benevolent-monkey`). Report text and pages
/// show it; links keep [`ENV_RUN_NAME`], the id.
pub const ENV_RUN_DISPLAY_NAME: &str = "CRUCIBLE_RUN_DISPLAY_NAME";

/// Env var carrying the controller UI's base URL as a person reaches it. A run's report links the
/// run's page under `<url>/runs/{run}`; absent means the report carries no link.
pub const ENV_UI_BASE_URL: &str = "CRUCIBLE_UI_BASE_URL";

/// Env var carrying the controller's base URL as a pod reaches it. A run pod uploads its evidence
/// under `<url>/api/evidence/runs/{run}/{kind}` and a rerun fetches its parent's from there.
/// Absent means the pod has no controller to deliver to.
pub const ENV_CONTROLLER_URL: &str = "CRUCIBLE_CONTROLLER_URL";

/// Env var carrying the pod token (RFC-0004:C-RUN-EVIDENCE), projected from the pod's Secret: a
/// run pod's bearer for its run's evidence and its parent's, a turn pod's for its pack and
/// transcript.
pub const ENV_POD_TOKEN: &str = "CRUCIBLE_POD_TOKEN";

/// Env var carrying the turn pod's own name (downward API `metadata.name`), the `{pod}` path
/// segment its pack and transcript upload under.
pub const ENV_POD_NAME: &str = "CRUCIBLE_POD_NAME";

pub const ENV_PRIVATE_PATHS: &str = "CRUCIBLE_PRIVATE_PATHS";

#[cfg(test)]
mod tests {
    use crate::markers::{RUN_SESSION_ECHO_MARKER, parse_session_echo};

    #[test]
    fn an_echoed_session_line_reads_back_as_its_index_and_line() {
        let line = format!("{RUN_SESSION_ECHO_MARKER}12 {{\"v\":1,\"kind\":\"task_started\"}}");
        assert_eq!(
            parse_session_echo(&line),
            Some((12, r#"{"v":1,"kind":"task_started"}"#))
        );
        assert_eq!(
            parse_session_echo(&format!("{RUN_SESSION_ECHO_MARKER}3 ")),
            Some((3, ""))
        );
        assert_eq!(
            parse_session_echo(&format!("{RUN_SESSION_ECHO_MARKER}3")),
            Some((3, ""))
        );
        for other in [
            "plan v1: completed",
            "CRUCIBLE_SESSION_LINE x {}",
            "CRUCIBLE_SESSION_LINE 0 {}",
            " CRUCIBLE_SESSION_LINE 1 {}",
        ] {
            assert_eq!(parse_session_echo(other), None, "{other}");
        }
    }
}
