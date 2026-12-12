//! Times as the app writes them out, in UTC to the second: [`utc`] gives `2026-11-06T18:00:05Z`
//! for an RFC 3339 stamp in any offset, and [`day_and_time`] its two halves, `2026-11-06` and
//! `18:00:05Z`. Neither reads a stamp that does not parse.

use jiff::Timestamp;

pub fn utc(stamp: &str) -> Option<String> {
    let at = stamp.parse::<Timestamp>().ok()?;
    Some(at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

pub fn day_and_time(stamp: &str) -> Option<(String, String)> {
    let at = stamp.parse::<Timestamp>().ok()?;
    Some((
        at.strftime("%Y-%m-%d").to_string(),
        at.strftime("%H:%M:%SZ").to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use crate::stamp::{day_and_time, utc};

    #[test]
    fn stamps_read_in_utc_to_the_second_whatever_offset_they_came_in() {
        assert_eq!(
            utc("2026-11-06T18:00:05Z").as_deref(),
            Some("2026-11-06T18:00:05Z")
        );
        assert_eq!(
            utc("2026-11-07T03:00:05.987654+09:00").as_deref(),
            Some("2026-11-06T18:00:05Z")
        );
        assert_eq!(
            utc("2026-11-06T23:30:00-05:00").as_deref(),
            Some("2026-11-07T04:30:00Z")
        );
        assert_eq!(utc("not a stamp"), None);
        assert_eq!(utc(""), None);
    }

    #[test]
    fn a_stamp_splits_into_its_utc_day_and_time() {
        assert_eq!(
            day_and_time("2026-11-06T23:30:00-05:00"),
            Some(("2026-11-07".to_string(), "04:30:00Z".to_string()))
        );
        assert_eq!(day_and_time("soon"), None);
    }
}
