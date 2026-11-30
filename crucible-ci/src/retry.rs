//! The wait a rate-limited or overloaded server asks for in `Retry-After`.

use std::time::Duration;

use reqwest::StatusCode;

/// The delta-seconds `Retry-After` of a 429 or 503 answer, at least one second.
pub(crate) fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    if !matches!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return None;
    }
    let secs: u64 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs.max(1)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::retry::retry_after;

    fn answer(status: u16, retry: Option<&str>) -> reqwest::Response {
        let mut builder = http::Response::builder().status(status);
        if let Some(value) = retry {
            builder = builder.header("retry-after", value);
        }
        reqwest::Response::from(builder.body("slow down").unwrap())
    }

    #[test]
    fn a_throttled_answer_names_its_wait_in_seconds() {
        assert_eq!(
            retry_after(&answer(429, Some("45"))),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            retry_after(&answer(503, Some(" 7 "))),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            retry_after(&answer(429, Some("0"))),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn a_wait_is_read_only_from_a_throttled_answer_that_states_seconds() {
        for (status, retry) in [
            (429, None),
            (429, Some("")),
            (429, Some("soon")),
            (429, Some("-5")),
            (429, Some("1.5")),
            (429, Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            (500, Some("45")),
            (403, Some("45")),
            (404, Some("45")),
            (200, Some("45")),
        ] {
            assert_eq!(
                retry_after(&answer(status, retry)),
                None,
                "{status} {retry:?}"
            );
        }
    }
}
