use crate::history::Place;
use crate::ui::navigation::ViewLink;
use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, TextInput};
use rune_theme_opencode::icons as oc;

use crate::library::{Entry, Filter, Kind, Sort};
use crate::ui::desk::{frame, none, reading, scrolled, surface};
use crate::ui::{Paint, banner, tag};
use crate::{App, Selection};

pub(crate) fn page(app: &App, p: &Paint) -> El {
    let catalog = &app.remote.catalog;
    let library = &app.remote.library;
    let count = catalog.entries().count();
    let refresh = Button::new("Refresh")
        .variant(ButtonVariant::Ghost)
        .on_press(|app: &mut App| app.remote.live_client.refresh_catalog())
        .build(p.k)
        .key("library-refresh");
    let mut page = frame(
        "library",
        "Playbooks",
        format!("{count} accessible"),
        Some(refresh),
        app,
        p,
    );
    let mut messages = col().w_full().gap(8.0);
    for (name, loaded) in [
        ("registered playbooks", &catalog.registered),
        ("drafts", &catalog.drafts),
    ] {
        match loaded {
            None => messages = messages.child(reading(name, p)),
            Some(Err(error)) => {
                messages = messages.child(banner(
                    &format!("Could not load {name}: {error}. Refresh to try again."),
                    p,
                ))
            }
            Some(Ok(_)) => {}
        }
    }
    page = page.child(messages);
    if let Some(entry) = library
        .selected
        .as_ref()
        .and_then(|key| catalog.entries().find(|entry| &entry.key() == key))
    {
        return crate::ui::playbook_overview::page(entry, app, p);
    }
    if library.selected.is_some() {
        let message = if catalog.registered.is_none() || catalog.drafts.is_none() {
            reading("playbook", p)
        } else {
            banner(
                "This playbook is unavailable or you no longer have access to it.",
                p,
            )
        };
        return page.child(message).child(
            Button::new("Back to library")
                .on_press(|app: &mut App| {
                    app.remote.library.selected = None;
                    app.remote.library.pending_open = None;
                })
                .build(p.k)
                .view_link(Place::page(crate::Page::Playbooks)),
        );
    }
    let favorites = app.favorite_keys();
    let favorite_count = catalog
        .entries()
        .filter(|entry| favorites.is_some_and(|saved| saved.contains(&entry.key())))
        .count();
    let entries = catalog.filtered(library, favorites);
    let search = TextInput::new(&library.query)
        .placeholder("Search names, descriptions, owners, tags…")
        .leading_icon(&oc::MAGNIFYING_GLASS)
        .clear_button()
        .on_edit(|app: &mut App| &mut app.remote.library.query)
        .build(p.k)
        .key("library-search")
        .grow(1.0)
        .min_w(180.0);
    let mut controls = row().w_full().center_y().gap(8.0).flex_wrap().child(search);
    for (sort, label) in [
        (Sort::Name, "Name A–Z"),
        (Sort::Updated, "Recently updated"),
    ] {
        controls = controls.child(
            Button::new(label)
                .variant(if library.sort == sort {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::Ghost
                })
                .on_press(move |app: &mut App| app.remote.library.sort = sort)
                .build(p.k)
                .key(format!("library-sort-{sort:?}")),
        );
    }
    let mut filters = row().w_full().gap(8.0).center_y().flex_wrap();
    for (filter, label) in [
        (Filter::All, "All"),
        (Filter::Registered, "Registered"),
        (Filter::Drafts, "Drafts"),
    ] {
        let count = catalog
            .entries()
            .filter(|entry| filter == Filter::All || filter == entry.kind.filter())
            .count();
        filters = filters.child(
            Button::new(format!("{label}  {count}"))
                .variant(if library.filter == filter {
                    ButtonVariant::Submit
                } else {
                    ButtonVariant::Outline
                })
                .on_press(move |app: &mut App| app.remote.library.filter = filter)
                .build(p.k)
                .key(format!("library-filter-{filter:?}")),
        );
    }
    filters = filters.child(
        Button::new(format!("Favorites  {favorite_count}"))
            .icon(&STAR)
            .pressed(library.favorites_only)
            .variant(if library.favorites_only {
                ButtonVariant::Submit
            } else {
                ButtonVariant::Outline
            })
            .on_press(|app: &mut App| {
                app.remote.library.favorites_only = !app.remote.library.favorites_only
            })
            .build(p.k)
            .key("library-filter-favorites"),
    );
    if let Some(owner) = &library.owner {
        filters = filters.child(
            Button::new(owner.clone())
                .icon(&oc::XMARK_SMALL)
                .variant(ButtonVariant::Outline)
                .on_press(|app: &mut App| app.remote.library.owner = None)
                .build(p.k)
                .key("library-clear-owner"),
        );
    }
    if let Some(label) = &library.tag {
        filters = filters.child(
            Button::new(format!("Tag: {label}"))
                .icon(&oc::XMARK_SMALL)
                .variant(ButtonVariant::Outline)
                .on_press(|app: &mut App| app.remote.library.tag = None)
                .build(p.k)
                .key("library-clear-tag"),
        );
    }
    let mut result = row().w_full().center_y().gap(8.0).child(
        text(format!("{} of {count} playbooks and drafts", entries.len()))
            .font(p.k.ty.small)
            .color(p.c.text_muted)
            .grow(1.0),
    );
    if !library.query.text.is_empty()
        || library.filter != Filter::All
        || library.owner.is_some()
        || library.tag.is_some()
        || library.favorites_only
    {
        result = result.child(
            Button::new("Clear filters")
                .variant(ButtonVariant::Ghost)
                .on_press(|app: &mut App| {
                    app.remote.library.query = Default::default();
                    app.remote.library.filter = Filter::All;
                    app.remote.library.owner = None;
                    app.remote.library.tag = None;
                    app.remote.library.favorites_only = false;
                })
                .build(p.k)
                .key("library-clear"),
        );
    }
    page = page
        .child(
            text("Discover a playbook to run, or explore a draft shared with you.")
                .font(p.k.ty.ui)
                .color(p.c.text_muted),
        )
        .child(controls)
        .child(filters)
        .child(result);
    if entries.is_empty() {
        let complete =
            matches!(catalog.registered, Some(Ok(_))) && matches!(catalog.drafts, Some(Ok(_)));
        return if complete {
            page.child(none(
                "library-empty",
                if count == 0 {
                    "No playbooks or drafts are available to this account."
                } else if library.favorites_only && favorite_count == 0 {
                    "No favorites yet. Use Favorite on any playbook or draft to keep it here."
                } else {
                    "No matches. Try a different search or clear your filters."
                },
                p,
            ))
        } else {
            page
        };
    }
    let grid = el()
        .key("library-grid")
        .w_full()
        .auto_fill_columns(300.0 * p.k.text_scale())
        .gap(16.0)
        .children(
            entries
                .into_iter()
                .map(|entry| entry_card(entry, false, app, p)),
        );
    page.child(scrolled("library-scroll", grid, p))
}

fn entry_card(entry: &Entry, expanded: bool, app: &App, p: &Paint) -> El {
    let mut badges = row().gap(6.0).flex_wrap().child(tag(entry.kind.label(), p));
    if entry.blueprint {
        badges = badges.child(tag("Blueprint", p));
    }
    if !entry.editable {
        badges = badges.child(tag("Read only", p));
    }
    for label in entry.tags.iter().flatten() {
        let label = label.clone();
        badges = badges.child(
            Button::new(label.clone())
                .variant(ButtonVariant::Outline)
                .on_press(move |app: &mut App| app.remote.library.tag = Some(label.clone()))
                .build(p.k),
        );
    }
    let key = entry.key();
    let open = key.clone();
    let title = text(entry.id.clone())
        .font(p.sized(rune::TextStyle::new(17.0, 600.0).lh(23.0)))
        .color(p.c.text_base)
        .wrap()
        .max_lines(if expanded { 8 } else { 2 });
    let description = if entry.description.is_empty() {
        "No description yet."
    } else {
        &entry.description
    };
    let mut description = text(description.to_string())
        .font(p.k.ty.ui)
        .color(p.c.text_muted)
        .wrap();
    if !expanded {
        description = description.max_lines(4);
    }
    let owner = entry.owner.clone();
    let mut metadata = col().gap(6.0).w_full().child(
        Button::new(if entry.owner.is_empty() {
            "Owner unavailable".to_string()
        } else {
            entry.owner.clone()
        })
        .variant(ButtonVariant::Ghost)
        .disabled(entry.owner.is_empty())
        .on_press(move |app: &mut App| {
            app.remote.library.owner = Some(owner.clone());
            app.remote.library.selected = None;
        })
        .build(p.k)
        .key(format!("library-owner-{key}")),
    );
    let source = match entry.kind {
        Kind::Registered => entry.source.clone(),
        Kind::Draft {
            version,
            compiles,
            diagnostics,
            ..
        } => {
            format!(
                "Version {version} · {}",
                if compiles {
                    "Compiles".to_string()
                } else {
                    format!("{diagnostics} diagnostics")
                }
            )
        }
    };
    metadata = metadata.child(
        text(source)
            .font(p.k.ty.small)
            .color(p.c.text_muted)
            .truncate(),
    );
    if !entry.updated.is_empty() {
        metadata = metadata.child(
            text(format!(
                "Updated {}",
                crate::admin::relative(&entry.updated, crate::ui::desk::now())
            ))
            .font(p.k.ty.small)
            .color(p.c.text_muted),
        );
    }
    let mut actions = row().w_full().gap(8.0).flex_wrap();
    if !expanded {
        actions = actions.child(
            Button::new("Details")
                .variant(ButtonVariant::Outline)
                .on_press(move |app: &mut App| app.open_playbook_overview(&open))
                .build(p.k)
                .key(format!("library-details-{key}"))
                .view_link(Place::detail(crate::history::Detail::Overview(key.clone()))),
        );
    }
    if app.remote.live.launches_of(&entry.id).next().is_some() {
        let id = entry.id.clone();
        actions = actions.child(
            Button::new("View runs")
                .variant(ButtonVariant::Ghost)
                .on_press(move |app: &mut App| {
                    app.select(Selection::Live {
                        playbook: id.clone(),
                        launch: None,
                    })
                })
                .build(p.k)
                .key(format!("library-runs-{key}"))
                .view_link(Place::selection(Selection::playbook(&entry.id))),
        );
    }
    if entry.launchable {
        let target = entry.target();
        actions = actions.child(
            Button::new("Launch")
                .variant(ButtonVariant::Submit)
                .on_press(move |app: &mut App| app.open_launcher(target.clone()))
                .build(p.k)
                .key(format!("library-launch-{key}")),
        );
    }
    surface(p)
        .key(format!("library-card-{key}"))
        .min_w(0.0)
        .padding(18.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(badges.grow(1.0).min_w(0.0))
                .child(favorite_button(entry, app, p)),
        )
        .child(title)
        .child(description)
        .child(el().grow(1.0))
        .child(metadata)
        .child(actions)
}

const STAR: rune::Icon = rune::Icon {
    name: "favorite",
    view: 20.0,
    body: r#"<path d="M10 2 12.5 7.1 18 7.9 14 11.8 15 17.4 10 14.7 5 17.4 6 11.8 2 7.9 7.5 7.1Z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>"#,
};

const STAR_FILLED: rune::Icon = rune::Icon {
    name: "favorite-filled",
    view: 20.0,
    body: r#"<path d="M10 2 12.5 7.1 18 7.9 14 11.8 15 17.4 10 14.7 5 17.4 6 11.8 2 7.9 7.5 7.1Z" fill="currentColor" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>"#,
};

pub(crate) fn favorite_button(entry: &Entry, app: &App, p: &Paint) -> El {
    let key = entry.key();
    let saved = app
        .favorite_keys()
        .is_some_and(|saved| saved.contains(&key));
    let target = key.clone();
    Button::new(if saved { "Unfavorite" } else { "Favorite" })
        .pressed(saved)
        .icon(if saved { &STAR_FILLED } else { &STAR })
        .variant(if saved {
            ButtonVariant::Outline
        } else {
            ButtonVariant::Ghost
        })
        .disabled(!app.can_favorite())
        .on_press(move |app: &mut App| app.toggle_playbook_favorite(&target))
        .build(p.k)
        .key(format!("library-favorite-{key}"))
}
