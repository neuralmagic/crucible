//! The run's queued time, as the controller that dispatched it last saw it. The controller watches
//! the run's workloads; the engine only polls the figure.

use std::time::Duration;

use crucible_contract::queue::RunQueue;

use crate::deadline::QueuedTime;

const POLL: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll the controller for the run's queued time in the background. `None` unless the controller
/// handed the run its URL, its name and its pod token.
pub fn watch_from_env() -> Option<QueuedTime> {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let controller = env(crucible_contract::ENV_CONTROLLER_URL)?;
    let run = env(crucible_contract::ENV_RUN_NAME)?;
    let token = env(crucible_contract::ENV_POD_TOKEN)?;
    let url = format!(
        "{}/api/runs/{}/queue",
        controller.trim_end_matches('/'),
        crucible_contract::artifact::path_segment(&run)
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .ok()?;
    let queued = QueuedTime::default();
    let reported = queued.clone();
    std::thread::Builder::new()
        .name("queued-time".into())
        .spawn(move || {
            let mut failing = false;
            loop {
                match fetch(&client, &url, &token) {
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

fn fetch(client: &reqwest::blocking::Client, url: &str, token: &str) -> Result<RunQueue, String> {
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    resp.json()
        .map_err(|e| format!("decoding the queued time: {e}"))
}
