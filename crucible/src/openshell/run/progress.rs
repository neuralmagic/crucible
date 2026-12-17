use crate::agent::event::{AgentEvent, RawStream};
use crucible_harness::redact::Redactor;

/// The turn's cost as it becomes known, readable after a later step's error has unwound the flow.
/// The agent can exit having billed real tokens and the workspace download can still fail; without
/// this the turn would report $0.
#[derive(Default)]
pub(crate) struct CostMeter(std::cell::Cell<f64>);

impl CostMeter {
    pub(crate) fn raise(&self, cost: f64) {
        self.0.set(self.0.get().max(cost));
    }

    pub(crate) fn get(&self) -> f64 {
        self.0.get()
    }
}

/// Announce one orchestration stage through the sink as a `Log { level: "stage" }` event. The
/// slow steps below (`run_os` is silent on success) were invisible otherwise, most painfully the
/// sandbox create, whose in-pod podman pull of the sandbox image can run 15+ minutes with zero
/// output. The console renders it as a detail line; the scope activity feed relays it to pod stdout.
pub(crate) fn stage(
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
    msg: &str,
) {
    // A parallel tracing event on the turn's span (exported over OTLP when enabled); NOT a second
    // copy on the human channel, the sink line below is the console/session narration.
    tracing::info!(stage = msg, "openshell stage");
    let log = AgentEvent::Log {
        level: "stage".to_string(),
        label: "openshell".to_string(),
        value: Some(msg.to_string()),
    };
    let ev = redactor.event(&log);
    let line = redactor.text(msg);
    sink(&line, RawStream::Stderr, Some(&ev));
}
