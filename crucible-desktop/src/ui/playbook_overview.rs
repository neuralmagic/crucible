use crate::history::{Detail, Place};
use crate::ui::navigation::ViewLink;
use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, TextInput};

use crate::library::overview::Overview;
use crate::library::{Entry, Kind};
use crate::ui::desk::{frame, heading, reading, scrolled, surface};
use crate::ui::{Paint, banner, tag};
use crate::{App, Page, Selection};

pub(crate) fn page(entry: &Entry, app: &App, p: &Paint) -> El {
    let key = entry.key();
    let refresh_key = key.clone();
    let refresh = Button::new("Refresh")
        .variant(ButtonVariant::Ghost)
        .disabled(
            app.remote
                .library
                .tag_editor
                .as_ref()
                .is_some_and(|e| e.pending),
        )
        .on_press(move |app: &mut App| {
            app.remote.live_client.refresh_catalog();
            app.open_playbook_overview(&refresh_key);
        })
        .build(p.k)
        .key("overview-refresh");
    let back = Button::new("Back to library")
        .variant(ButtonVariant::Ghost)
        .on_press(|app: &mut App| {
            app.remote.library.selected = None;
            app.remote.library.tag_editor = None;
        })
        .build(p.k)
        .key("library-back")
        .view_link(Place::page(Page::Playbooks));
    let header = frame(
        "overview",
        "Playbook overview",
        String::new(),
        Some(refresh),
        app,
        p,
    )
    .child(row().child(back));
    let overview = app
        .remote
        .library
        .overview
        .as_deref()
        .filter(|o| o.target == entry.target());
    let mut actions = row().gap(8.0).flex_wrap();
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
    if overview.is_some_and(|o| o.runs.as_ref().is_ok_and(|runs| !runs.is_empty())) {
        let id = entry.id.clone();
        actions = actions.child(
            Button::new("View runs")
                .variant(ButtonVariant::Outline)
                .on_press(move |app: &mut App| {
                    app.select(Selection::Live {
                        playbook: id.clone(),
                        launch: None,
                    })
                })
                .build(p.k)
                .key("overview-runs")
                .view_link(Place::selection(Selection::playbook(&entry.id))),
        );
    }
    actions = actions.child(crate::ui::library::favorite_button(entry, app, p));
    let hero = surface(p)
        .w_full()
        .padding(20.0)
        .gap(12.0)
        .child(
            row()
                .gap(6.0)
                .flex_wrap()
                .child(tag(entry.kind.label(), p))
                .children(entry.blueprint.then(|| tag("Blueprint", p)))
                .children((!entry.editable).then(|| tag("Read only", p))),
        )
        .child(
            text(entry.id.clone())
                .font(p.sized(rune::TextStyle::new(26.0, 600.0).lh(32.0)))
                .color(p.c.text_base)
                .wrap(),
        )
        .child(body(
            if entry.description.is_empty() {
                "No description yet."
            } else {
                &entry.description
            },
            p,
        ))
        .child(actions)
        .child(tags(entry, app, p));
    let mut content = col().w_full().gap(16.0).child(hero);
    if matches!(entry.kind, Kind::Draft { .. })
        && let Some(overview) = overview
    {
        content = content.child(crate::ui::draft_versions::section(entry, overview, app, p));
    }
    if let Some(dispatch) = &entry.dispatch
        && !dispatch.dispatchable
    {
        content = content.child(banner(
            dispatch
                .refusal
                .as_deref()
                .unwrap_or("This controller cannot currently dispatch this playbook."),
            p,
        ));
    }
    let mut grid = el()
        .w_full()
        .auto_fill_columns(400.0 * p.k.text_scale())
        .gap(16.0);
    grid = grid.child(source(entry, p)).child(access(entry, p));
    match overview {
        None => content = content.child(reading("playbook overview", p)),
        Some(overview) => {
            grid = grid
                .child(runs(overview, p))
                .child(schedules(overview, p))
                .child(inputs(overview, p))
                .child(secrets(overview, p));
        }
    }
    grid = grid.child(related(entry, app, p));
    content = content.child(grid);
    header.child(scrolled("overview-scroll", content, p))
}

fn body(value: impl Into<String>, p: &Paint) -> El {
    text(value.into())
        .font(p.k.ty.ui)
        .color(p.c.text_muted)
        .wrap()
}

fn section(title: &str, p: &Paint) -> El {
    surface(p)
        .w_full()
        .min_w(0.0)
        .padding(18.0)
        .gap(12.0)
        .child(heading(title, p))
}

fn fact(label: &str, value: impl Into<String>, p: &Paint) -> El {
    col()
        .w_full()
        .gap(3.0)
        .child(
            text(label.to_string())
                .font(p.k.ty.small)
                .color(p.c.text_faint),
        )
        .child(body(value, p))
}

fn source(entry: &Entry, p: &Paint) -> El {
    let mut card = section("Source & version", p);
    match entry.kind {
        Kind::Registered => {
            card = card.child(fact("Source", &entry.source, p)).child(fact(
                "Pinned revision",
                &entry.revision,
                p,
            ))
        }
        Kind::Draft {
            version,
            compiles,
            diagnostics,
            ..
        } => {
            card = card.child(fact(
                "Latest version",
                format!(
                    "v{version} · {} · {diagnostics} diagnostics",
                    if compiles {
                        "Compiles"
                    } else {
                        "Needs attention"
                    }
                ),
                p,
            ));
            if !entry.source.is_empty() {
                card = card.child(fact("Origin", &entry.source, p));
            }
        }
    }
    if let Some(variant) = &entry.variant {
        card = card.child(fact("Variant", variant, p));
    }
    if !entry.created.is_empty() {
        card = card.child(fact("Created", &entry.created, p));
    }
    card.child(fact("Last updated", &entry.updated, p))
}

fn access(entry: &Entry, p: &Paint) -> El {
    section("Ownership & access", p)
        .child(fact(
            "Owner",
            if entry.owner.is_empty() {
                "Unavailable"
            } else {
                &entry.owner
            },
            p,
        ))
        .child(fact(
            "Your access",
            match (entry.launchable, entry.editable) {
                (true, true) => "Read, edit and launch",
                (true, false) => "Read and launch",
                (false, true) => "Read and edit",
                (false, false) => "Read only",
            },
            p,
        ))
        .child(body(
            if entry.public {
                "Public blueprint · readable by every user"
            } else {
                "Visible to your account under the controller's access policy"
            },
            p,
        ))
}

fn inputs(overview: &Overview, p: &Paint) -> El {
    let mut card = section("Inputs", p);
    let schema = match &overview.schema {
        Ok(schema) => schema,
        Err(error) => return card.child(banner(error, p)),
    };
    let fields = crate::form::fields(schema);
    if fields.is_empty() {
        return card.child(body("This playbook takes no inputs.", p));
    }
    for field in fields {
        let kind = match field.kind {
            crate::form::Kind::Text | crate::form::Kind::Multiline => "Text",
            crate::form::Kind::Integer => "Integer",
            crate::form::Kind::Number => "Number",
            crate::form::Kind::Bool => "Yes / no",
            crate::form::Kind::Choice(_) => "Choice",
            crate::form::Kind::MultiChoice(_) => "Multiple choices",
            crate::form::Kind::Json(_) => "JSON",
            crate::form::Kind::File(_) => "File",
        };
        card = card.child(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    row()
                        .gap(6.0)
                        .flex_wrap()
                        .child(heading(&field.name, p))
                        .child(tag(kind, p))
                        .child(tag(
                            if field.required {
                                "Required"
                            } else {
                                "Optional"
                            },
                            p,
                        )),
                )
                .children((!field.description.is_empty()).then(|| body(field.description, p))),
        );
    }
    card
}

fn secrets(overview: &Overview, p: &Paint) -> El {
    let mut card = section("Required secrets", p);
    let secrets = match &overview.secrets {
        Ok(secrets) => secrets,
        Err(error) => return card.child(banner(error, p)),
    };
    if secrets.is_empty() {
        return card.child(body("This pack declares no secrets.", p));
    }
    for secret in secrets {
        let projection = secret.env.as_deref().or(secret.path.as_deref());
        card = card.child(fact(
            &secret.name,
            format!(
                "{}{}",
                secret.kind.as_deref().unwrap_or("opaque"),
                projection.map(|p| format!(" · {p}")).unwrap_or_default()
            ),
            p,
        ));
    }
    card.child(body(
        "The controller checks access to these secrets when you launch.",
        p,
    ))
}

fn runs(overview: &Overview, p: &Paint) -> El {
    let mut card = section("Recent runs", p);
    let runs = match &overview.runs {
        Ok(runs) => runs,
        Err(error) => return card.child(banner(error, p)),
    };
    if runs.is_empty() {
        return card.child(body(
            "No runs yet. Launch this playbook to see its results here.",
            p,
        ));
    }
    let mut runs: Vec<_> = runs.iter().collect();
    runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let done = runs.iter().filter(|r| r.status == "done").count();
    let failed = runs
        .iter()
        .filter(|r| matches!(r.status.as_str(), "error" | "parked"))
        .count();
    card = card.child(body(
        format!(
            "{} launches · {done} completed · {failed} stopped or failed",
            runs.len()
        ),
        p,
    ));
    for run in runs.into_iter().take(5) {
        let link = crate::link::Link::Launch {
            playbook: overview.target.id().to_string(),
            key: run.key.clone(),
            task: None,
        };
        let label = format!(
            "{} · {}",
            run.status,
            crate::stamp::utc(&run.created_at).unwrap_or_else(|| run.created_at.clone())
        );
        card = card.child(
            col()
                .w_full()
                .gap(3.0)
                .child(
                    row().child(
                        Button::new(label)
                            .variant(ButtonVariant::Ghost)
                            .on_press(move |app: &mut App| app.follow(&link))
                            .build(p.k)
                            .key(format!("overview-run-{}", run.key))
                            .view_link(Place::selection(Selection::Live {
                                playbook: overview.target.id().to_string(),
                                launch: Some(run.key.clone()),
                            })),
                    ),
                )
                .child(body(
                    run.description
                        .as_deref()
                        .filter(|d| !d.is_empty())
                        .unwrap_or(&run.key),
                    p,
                )),
        );
    }
    card
}

fn schedules(overview: &Overview, p: &Paint) -> El {
    let mut card = section("Schedules", p);
    let schedules = match &overview.schedules {
        Ok(schedules) => schedules,
        Err(error) => return card.child(banner(error, p)),
    };
    if schedules.is_empty() {
        card = card.child(body("No schedules visible for this playbook.", p));
    }
    for schedule in schedules {
        card = card
            .child(fact(
                &schedule.id,
                format!(
                    "{} · {} · {}",
                    schedule.cron_expr,
                    schedule.tz,
                    if schedule.enabled {
                        "Enabled"
                    } else {
                        "Paused"
                    }
                ),
                p,
            ))
            .children(
                schedule
                    .next_due_at
                    .as_ref()
                    .filter(|_| schedule.enabled)
                    .map(|next| body(format!("Next: {next}"), p)),
            );
    }
    card.child(
        row().child(
            Button::new("Open triggers")
                .variant(ButtonVariant::Ghost)
                .on_press(|app: &mut App| app.page = Page::Triggers)
                .build(p.k)
                .key("overview-triggers")
                .view_link(Place::page(Page::Triggers)),
        ),
    )
}

fn related(entry: &Entry, app: &App, p: &Paint) -> El {
    let related: Vec<_> = app
        .remote
        .catalog
        .entries()
        .filter(|other| {
            other.key() != entry.key()
                && (entry
                    .relations
                    .source_draft
                    .as_deref()
                    .is_some_and(|id| matches!(other.kind, Kind::Draft { .. }) && other.id == id)
                    || entry
                        .relations
                        .origin_playbook
                        .as_deref()
                        .is_some_and(|id| matches!(other.kind, Kind::Registered) && other.id == id)
                    || entry
                        .relations
                        .published_playbook
                        .as_deref()
                        .is_some_and(|id| matches!(other.kind, Kind::Registered) && other.id == id)
                    || (matches!(entry.kind, Kind::Registered)
                        && (other.relations.origin_playbook.as_deref() == Some(&entry.id)
                            || other.relations.published_playbook.as_deref() == Some(&entry.id)))
                    || (matches!(entry.kind, Kind::Draft { .. })
                        && other.relations.source_draft.as_deref() == Some(&entry.id)))
        })
        .collect();
    let mut card = section("Related playbooks & drafts", p);
    if related.is_empty() {
        return card.child(body(
            "No related playbooks or drafts visible to your account.",
            p,
        ));
    }
    for other in related {
        let key = other.key();
        card = card.child(
            row()
                .gap(8.0)
                .flex_wrap()
                .child(tag(other.kind.label(), p))
                .child(
                    Button::new(other.id.clone())
                        .variant(ButtonVariant::Ghost)
                        .on_press(move |app: &mut App| app.open_playbook_overview(&key))
                        .build(p.k)
                        .view_link(Place::detail(Detail::Overview(other.key()))),
                ),
        );
    }
    card
}

fn tags(entry: &Entry, app: &App, p: &Paint) -> El {
    let mut block = col().w_full().gap(8.0).child(heading("Tags", p));
    let Some(tags) = &entry.tags else {
        return block.child(body(
            "Shared tags will be available after the controller is updated.",
            p,
        ));
    };
    if let Some(editor) = &app.remote.library.tag_editor {
        let input = TextInput::new(&app.remote.library.tag_input)
            .placeholder("gpu, validation, team/platform")
            .on_edit(|app: &mut App| &mut app.remote.library.tag_input)
            .build(p.k)
            .key("overview-tags-input")
            .w_full();
        block = block.child(input).child(body("Separate tags with commas. Up to 20 tags; 40 characters each. Letters, digits, hyphens, underscores and slashes.", p));
        if let Some(error) = &editor.error {
            block = block.child(banner(error, p));
        }
        return block.child(
            row()
                .gap(8.0)
                .child(
                    Button::new(if editor.pending {
                        "Saving…"
                    } else {
                        "Save tags"
                    })
                    .variant(ButtonVariant::Submit)
                    .disabled(editor.pending)
                    .on_press(|app: &mut App| app.save_playbook_tags())
                    .build(p.k)
                    .key("overview-tags-save"),
                )
                .child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Ghost)
                        .disabled(editor.pending)
                        .on_press(|app: &mut App| app.remote.library.tag_editor = None)
                        .build(p.k)
                        .key("overview-tags-cancel"),
                ),
        );
    }
    let mut chips = row().gap(6.0).flex_wrap();
    if tags.is_empty() {
        chips = chips.child(body("No tags yet", p));
    }
    for label in tags {
        let label = label.clone();
        chips = chips.child(
            Button::new(label.clone())
                .variant(ButtonVariant::Outline)
                .on_press(move |app: &mut App| {
                    app.remote.library.tag = Some(label.clone());
                    app.remote.library.selected = None;
                })
                .build(p.k),
        );
    }
    if entry.editable {
        chips = chips.child(
            Button::new("Edit tags")
                .variant(ButtonVariant::Ghost)
                .on_press(|app: &mut App| app.edit_playbook_tags())
                .build(p.k)
                .key("overview-tags-edit"),
        );
    }
    block.child(chips)
}
