//! The Activity page: the status transitions the controller recorded, newest first, by day.

use crux::dto::Event;
use rune::{El, col, row, text};
use rune_kit::TextInput;
use rune_theme_opencode::icons as oc;

use crate::activity::{by_day, playbook_of};
use crate::ui::desk::{card, frame, heading, landed, none, scrolled, stacked};
use crate::ui::{Paint, tag};
use crate::{App, link::Link};

pub(crate) fn page(app: &App, p: &Paint) -> El {
    let note = match &app.remote.admin.events {
        Some(Ok(events)) => format!("newest {}", events.len()),
        _ => String::new(),
    };
    let page = frame("activity", "Activity", note, None, app, p);
    let events = match landed(&app.remote.admin.events, "the activity", p) {
        Err(standin) => return page.child(*standin),
        Ok(events) => events,
    };
    if events.is_empty() {
        return page.child(none("activity-none", "Nothing yet", p));
    }
    let query = &app.remote.desk.activity_query.text;
    let filtered: Vec<_> = events
        .iter()
        .filter(|event| crate::activity::matches(event, query))
        .cloned()
        .collect();
    let page = page
        .child(
            TextInput::new(&app.remote.desk.activity_query)
                .placeholder("Search playbooks, launch IDs, status, reasons, people…")
                .leading_icon(&oc::MAGNIFYING_GLASS)
                .clear_button()
                .on_edit(|app: &mut App| &mut app.remote.desk.activity_query)
                .build(p.k)
                .key("activity-search")
                .w_full(),
        )
        .child(none(
            "activity-count",
            &format!(
                "{} matching events in the latest {}",
                filtered.len(),
                events.len()
            ),
            p,
        ));
    if filtered.is_empty() {
        return page.child(none(
            "activity-no-matches",
            "No matches. Try another search or clear the search field.",
            p,
        ));
    }
    let days = by_day(&filtered).into_iter().enumerate().fold(
        col().key("activity-days").w_full().gap(16.0),
        |column, (at, (day, rows))| {
            let lines = rows
                .into_iter()
                .enumerate()
                .map(|(n, (event, time))| line(at, n, event, time, p))
                .collect();
            column.child(card(
                &format!("activity-day-{at}"),
                col()
                    .w_full()
                    .gap(6.0)
                    .child(heading(&day, p))
                    .child(stacked(&format!("activity-rows-{at}"), lines, p)),
                p,
            ))
        },
    );
    page.child(scrolled("activity-scroll", days, p))
}

fn line(day: usize, n: usize, event: &Event, time: String, p: &Paint) -> El {
    let key = text(playbook_of(&event.key).unwrap_or(&event.key).to_string())
        .help(event.key.clone())
        .font(p.mono(12.0, 480.0))
        .color(p.c.text_base)
        .w(360.0)
        .truncate();
    let key = match playbook_of(&event.key) {
        Some(playbook) => {
            let link = Link::Launch {
                playbook: playbook.to_string(),
                key: event.key.clone(),
                task: None,
            };
            key.role("link")
                .focusable(true)
                .hover(p.c.hover)
                .on_press(move |app: &mut App| app.follow(&link))
        }
        None => key,
    };
    let moved = if event.from == event.to {
        event.to.clone()
    } else {
        format!("{} \u{2192} {}", event.from, event.to)
    };
    let reason = event
        .reason
        .as_ref()
        .map(|reason| reason.text.clone())
        .unwrap_or_default();
    let mut line = row()
        .key(format!("activity-{day}-{n}"))
        .w_full()
        .py(6.0)
        .gap(12.0)
        .center_y()
        .child(
            text(time)
                .font(p.mono(12.0, 420.0))
                .color(p.c.text_muted)
                .w(72.0),
        )
        .child(key)
        .child(tag(&moved, p))
        .child(
            text(reason.clone())
                .font(p.k.ty.small)
                .color(p.c.text_muted)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .help(reason),
        );
    if let Some(actor) = &event.actor {
        line = line.child(
            text(actor.clone())
                .font(p.mono(12.0, 420.0))
                .color(p.c.text_faint),
        );
    }
    line
}
