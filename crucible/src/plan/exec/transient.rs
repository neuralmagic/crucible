//! The clock a transient attempt's execution waits on before it runs again.

use std::time::{Duration, Instant};

/// Where a wait reads the time and sleeps.
pub trait Pause: Sync {
    fn now(&self) -> Instant;
    fn until(&self, at: Instant);
}

/// Real time.
pub struct Sleep;

impl Pause for Sleep {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn until(&self, at: Instant) {
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
    }
}

const FIRST_WAIT: Duration = Duration::from_secs(30);
const LONGEST_WAIT: Duration = Duration::from_secs(600);

pub(crate) fn backoff(rerun: u32) -> Duration {
    let doublings = rerun.saturating_sub(1).min(16);
    FIRST_WAIT.saturating_mul(1 << doublings).min(LONGEST_WAIT)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::plan::exec::transient::{Pause, Sleep, backoff};

    #[test]
    fn the_wait_doubles_from_thirty_seconds_and_stops_at_ten_minutes() {
        let waits: Vec<u64> = (1..=8).map(|k| backoff(k).as_secs()).collect();
        assert_eq!(waits, vec![30, 60, 120, 240, 480, 600, 600, 600]);
        assert_eq!(backoff(0), Duration::from_secs(30));
        assert_eq!(backoff(u32::MAX), Duration::from_secs(600));
    }

    #[test]
    fn sleep_waits_until_the_instant_and_not_past_one_gone() {
        let start = Sleep.now();
        Sleep.until(start + Duration::from_millis(20));
        assert!(start.elapsed() >= Duration::from_millis(20));
        let before = Sleep.now();
        Sleep.until(start);
        assert!(before.elapsed() < Duration::from_millis(20));
    }
}
