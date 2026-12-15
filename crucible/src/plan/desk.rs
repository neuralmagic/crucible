//! The run's decision desk: the controller that dispatched the run, reached at
//! `/api/runs/{run}/decisions` with the pod token it handed the run.

use std::time::Duration;

use crate::report::session::SessionEvent;
use crucible::controller::{DEFAULT_TIMEOUT, RunClient, non_empty_env};
use crucible::plan::decide::DecisionDesk;
use crucible_contract::decision_request::{OpenRequest, RequestState, RequestStatus};

/// Overrides [`DEFAULT_POLL`].
pub const POLL_ENV: &str = "CRUCIBLE_DECISION_POLL_SECS";
const DEFAULT_POLL: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct HttpDesk<'a> {
    client: RunClient,
    /// `{controller}/api/runs/{run}/decisions`.
    base: String,
    interval: Duration,
    /// The session log `decision_wait` lines go to.
    log: Option<&'a std::fs::File>,
}

impl<'a> HttpDesk<'a> {
    /// `None` unless the controller handed the run its URL, the run's id and its pod token.
    pub fn from_env(log: Option<&'a std::fs::File>) -> Option<Self> {
        let client = RunClient::from_env(DEFAULT_TIMEOUT)?;
        let base = client.endpoint().run_url("/decisions");
        let interval = non_empty_env(POLL_ENV)
            .and_then(|v| v.parse().ok())
            .map_or(DEFAULT_POLL, Duration::from_secs);
        Some(HttpDesk {
            client,
            base,
            interval,
            log,
        })
    }
}

impl DecisionDesk for HttpDesk<'_> {
    fn open(&self, request: &OpenRequest) -> Result<RequestState, String> {
        let state: RequestState = RunClient::json(
            self.client.post(&self.base).json(request).send(),
            "the request state",
        )?;
        if let (Some(log), RequestStatus::Open) = (self.log, &state.status) {
            use std::io::Write;
            let mut w = log;
            let _ = writeln!(
                w,
                "{}",
                crate::report::session::encode(&SessionEvent::DecisionWait {
                    task: request.task.clone(),
                    request: state.id.clone(),
                    evidence_digest: state.evidence_digest.clone(),
                    expires_at: state.expires_at.clone(),
                })
            );
        }
        Ok(state)
    }

    fn poll(&self, id: &str) -> Result<RequestState, String> {
        RunClient::json(
            self.client.get(format!("{}/{id}", self.base)).send(),
            "the request state",
        )
    }

    fn interval(&self) -> Duration {
        self.interval
    }
}
