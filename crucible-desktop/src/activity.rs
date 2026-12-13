//! The Activity page's grouping: transitions by the UTC day they happened on, and the launch
//! a transition's key names.

use crux::dto::Event;

use crate::stamp::day_and_time;

/// `events` in the order given, split where the UTC day changes. One whose time does not read
/// goes under an empty day.
pub fn by_day(events: &[Event]) -> Vec<(String, Vec<(&Event, String)>)> {
    let mut days: Vec<(String, Vec<(&Event, String)>)> = Vec::new();
    for event in events {
        let (day, time) = day_and_time(&event.ts).unwrap_or_default();
        match days.last_mut() {
            Some((last, rows)) if *last == day => rows.push((event, time)),
            _ => days.push((day, vec![(event, time)])),
        }
    }
    days
}

/// The playbook of a launch key, `playbook:<id>:<launch>`.
pub fn playbook_of(key: &str) -> Option<&str> {
    let mut parts = key.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("playbook"), Some(id), Some(launch)) if !id.is_empty() && !launch.is_empty() => {
            Some(id)
        }
        _ => None,
    }
}

pub fn matches(event: &Event, query: &str) -> bool {
    let fields = [
        event.key.as_str(),
        event.from.as_str(),
        event.to.as_str(),
        event
            .reason
            .as_ref()
            .map_or("", |reason| reason.text.as_str()),
        event.actor.as_deref().unwrap_or_default(),
    ]
    .map(str::to_lowercase);
    query.split_whitespace().all(|word| {
        let word = word.to_lowercase();
        fields.iter().any(|field| field.contains(&word))
    })
}

#[cfg(test)]
mod tests {
    use crux::dto::Event;

    use crate::activity::{by_day, matches, playbook_of};

    fn event(ts: &str, key: &str) -> Event {
        Event {
            ts: ts.into(),
            key: key.into(),
            from: "running".into(),
            to: "done".into(),
            reason: None,
            actor: None,
        }
    }

    #[test]
    fn transitions_group_by_the_utc_day() {
        let events = [
            event("2026-11-10T18:01:39Z", "a"),
            event("2026-11-10T00:30:00Z", "b"),
            event("2026-11-09T18:59:07-05:00", "c"),
            event("not a time", "d"),
        ];
        let days = by_day(&events);
        let shape: Vec<(&str, Vec<(&str, &str)>)> = days
            .iter()
            .map(|(day, rows)| {
                (
                    day.as_str(),
                    rows.iter()
                        .map(|(event, time)| (event.key.as_str(), time.as_str()))
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("2026-11-10", vec![("a", "18:01:39Z"), ("b", "00:30:00Z")]),
                ("2026-11-09", vec![("c", "23:59:07Z")]),
                ("", vec![("d", "")]),
            ]
        );
    }

    #[test]
    fn a_launch_key_names_its_playbook() {
        assert_eq!(
            playbook_of("playbook:cve-triage:01a1c69d-e932"),
            Some("cve-triage")
        );
        assert_eq!(playbook_of("playbook:odd:id:with:colons"), Some("odd"));
        assert_eq!(playbook_of("NM-1234"), None);
        assert_eq!(playbook_of("playbook::x"), None);
        assert_eq!(playbook_of("playbook:only"), None);
    }

    #[test]
    fn activity_search_combines_words_across_fields_without_case_sensitivity() {
        let mut transition = event("2026-12-12T18:01:39Z", "playbook:backport:launch-id");
        transition.to = "error".into();
        transition.actor = Some("user:weaton".into());
        transition.reason = Some(crux::dto::LongText {
            text: "Branch not found".into(),
            truncated: false,
        });
        assert!(matches(&transition, "BACKPORT error weaton branch"));
        assert!(matches(&transition, " launch-id  running "));
        assert!(matches(&transition, "   "));
        assert!(!matches(&transition, "backport done"));
        assert!(!matches(&event("", "unrelated"), "branch"));
    }
}
