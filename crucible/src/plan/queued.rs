//! The run's queued time, as the controller that dispatched it last saw it. The controller watches
//! the run's workloads; the engine only polls the figure.

use std::time::Duration;

use crucible_contract::queue::RunQueue;

use crate::controller::RunClient;
use crate::deadline::QueuedTime;

const POLL: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll the controller for the run's queued time in the background. `None` unless the controller
/// handed the run its URL, its name and its pod token.
pub fn watch_from_env() -> Option<QueuedTime> {
    let client = RunClient::from_env(REQUEST_TIMEOUT)?;
    let url = client.endpoint().run_url("/queue");
    let queued = QueuedTime::default();
    let reported = queued.clone();
    std::thread::Builder::new()
        .name("queued-time".into())
        .spawn(move || {
            let mut failing = false;
            loop {
                match RunClient::json::<RunQueue>(client.get(&url).send(), "the queued time") {
                    Ok(queue) => {
                        failing = false;
                        reported.report(
                            Duration::try_from_secs_f64(queue.queued_secs).unwrap_or_default(),
                            queue.waiting,
                        );
                    }
                    Err(error) if !failing => {
                        failing = true;
                        tracing::warn!(%error, "reading the run's queued time from the controller failed");
                    }
                    Err(_) => {}
                }
                std::thread::sleep(POLL);
            }
        })
        .ok()?;
    Some(queued)
}
