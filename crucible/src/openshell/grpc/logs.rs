use crate::openshell::grpc::Gateway;
use crate::openshell::workspace::scoped;
use openshell_core::proto::{GetSandboxLogsRequest, SandboxLogLine};

impl Gateway {
    /// Fetch the sandbox's recent supervisor logs (`GetSandboxLogs`), best-effort. Returns an
    /// empty vec on any failure, denial telemetry must never fail the turn. Fetched at `INFO`
    /// (not `WARN`): the proxy's `CONNECT denied` events are OCSF-level, which the gateway ranks
    /// as INFO, so a WARN floor would drop them.
    #[tracing::instrument(skip_all, fields(rpc = "get_sandbox_logs", sandbox = name))]
    pub async fn sandbox_logs(&self, name: &str) -> Vec<SandboxLogLine> {
        let mut client = self.client();
        client
            .get_sandbox_logs(scoped(GetSandboxLogsRequest {
                sandbox: name.to_string(),
                lines: 1000,
                sources: vec!["sandbox".to_string()],
                min_level: "INFO".to_string(),
                ..Default::default()
            }))
            .await
            .map(|r| r.into_inner().logs)
            .unwrap_or_default()
    }
}

/// How a supervisor log line was identified as a policy denial. Callers that only need a yes/no
/// answer can use [`is_denial`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialClassification {
    StructuredAction,
    StructuredStage,
    MessageFallback,
}

/// Classify a supervisor log line that reports a policy denial. The precise signals are the OCSF
/// network/HTTP `DENIED` action token (the proxy emits `CONNECT denied …` as an OCSF event,
/// which carries no structured fields, so its message is the marker) and any structured
/// `action`/`denial_stage` field a non-OCSF denial line might carry. A conservative message
/// substring stays as the backstop across denial stages (connect/forward/ssrf/l7/bypass).
pub fn classify_denial(line: &SandboxLogLine) -> Option<DenialClassification> {
    if line.fields.get("action").is_some_and(|a| is_deny_action(a)) {
        return Some(DenialClassification::StructuredAction);
    }
    if line.fields.contains_key("denial_stage") {
        return Some(DenialClassification::StructuredStage);
    }
    let m = line.message.to_ascii_lowercase();
    (m.contains("denied") || m.contains("denial") || m.contains("deny"))
        .then_some(DenialClassification::MessageFallback)
}

/// Whether a supervisor log line reports a policy denial.
pub fn is_denial(line: &SandboxLogLine) -> bool {
    classify_denial(line).is_some()
}

/// A log line's event time as Unix epoch milliseconds, `0` when the gateway sent none or an
/// out-of-range one.
pub fn event_time_ms(line: &SandboxLogLine) -> i64 {
    line.event_time
        .as_ref()
        .and_then(|t| openshell_core::time::timestamp_to_millis(t).ok())
        .unwrap_or(0)
}

/// Whether a structured `action` field value names a denial.
fn is_deny_action(action: &str) -> bool {
    let a = action.to_ascii_lowercase();
    a.contains("deny") || a.contains("denied") || a.contains("block")
}

#[cfg(test)]
mod tests {
    use crate::openshell::grpc::logs::*;

    fn log_line(level: &str, message: &str, fields: &[(&str, &str)]) -> SandboxLogLine {
        SandboxLogLine {
            sandbox_id: "s".into(),
            event_time: None,
            level: level.into(),
            target: "proxy".into(),
            message: message.into(),
            source: "sandbox".into(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn a_log_line_event_time_reads_as_epoch_millis() {
        let mut line = log_line("INFO", "x", &[]);
        assert_eq!(event_time_ms(&line), 0, "no event time reads as zero");
        line.event_time = Some(prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 123_456_789,
        });
        assert_eq!(event_time_ms(&line), 1_700_000_000_123);
        line.event_time = Some(prost_types::Timestamp {
            seconds: 1,
            nanos: -1,
        });
        assert_eq!(
            event_time_ms(&line),
            0,
            "a non-canonical timestamp reads as zero"
        );
    }

    #[test]
    fn is_denial_matches_ocsf_denied_action_token() {
        // The proxy's CONNECT-denied telemetry is an OCSF line with an empty fields map; the
        // DENIED action lives in the shorthand message.
        assert!(is_denial(&log_line(
            "OCSF",
            "NET:OPEN [MED] DENIED claude(42) -> evil.example.com:443 [policy:- engine:opa]",
            &[],
        )));
    }

    #[test]
    fn is_denial_matches_structured_fields() {
        assert_eq!(
            classify_denial(&log_line(
                "WARN",
                "connection blocked",
                &[("action", "deny")]
            )),
            Some(DenialClassification::StructuredAction)
        );
        assert_eq!(
            classify_denial(&log_line("WARN", "blocked", &[("denial_stage", "bypass")])),
            Some(DenialClassification::StructuredStage)
        );
    }

    #[test]
    fn is_denial_matches_message_substring_fallback() {
        assert_eq!(
            classify_denial(&log_line("WARN", "CONNECT denied host:443", &[])),
            Some(DenialClassification::MessageFallback)
        );
        assert!(is_denial(&log_line(
            "INFO",
            "ssrf_denied: internal address",
            &[]
        )));
    }

    #[test]
    fn is_denial_passes_clean_lines() {
        assert!(!is_denial(&log_line(
            "INFO",
            "uploaded workspace in 1.2s",
            &[]
        )));
        assert!(!is_denial(&log_line(
            "OCSF",
            "NET:OPEN [INF] ALLOWED claude(42) -> api.anthropic.com:443",
            &[]
        )));
    }
}
