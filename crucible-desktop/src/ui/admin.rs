//! The Admin page: the controller's settings and their overrides, and who has access.

use crux::dto::Knob;
use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, TextInput};

use crate::App;
use crate::admin::Action;
use crate::overrides::{parse, shown, with, without};
use crate::ui::desk::{card, fact, field, frame, heading, landed, pills, scrolled, stacked};
use crate::ui::{Paint, tag};

pub(crate) fn page(app: &App, p: &Paint) -> El {
    let on_policy = app.remote.desk.policy_tab;
    let tabs = pills(
        "admin-tab",
        &[
            ("controller".to_string(), "Controller".to_string()),
            ("policy".to_string(), "Policy".to_string()),
        ],
        Some(if on_policy { "policy" } else { "controller" }),
        |app: &mut App, picked: &str| {
            app.remote.desk.armed = None;
            app.remote.desk.policy_tab = picked == "policy";
        },
        p,
    );
    let page = frame("admin", "Admin", String::new(), Some(tabs), app, p);
    if on_policy {
        return page.child(crate::ui::policy::tab(app, p));
    }
    let admin = &app.remote.admin;
    let reason = card(
        "admin-why-card",
        field(
            "Reason for a change",
            TextInput::new(&app.remote.desk.why)
                .width(Some(480.0))
                .on_edit(|app: &mut App| &mut app.remote.desk.why)
                .build(p.k)
                .key("admin-why"),
            p,
        ),
        p,
    );
    let section = |key: &str, title: &str, body: El| {
        card(
            key,
            col().w_full().gap(6.0).child(heading(title, p)).child(body),
            p,
        )
    };
    let settings = match landed(&admin.config, "the settings", p) {
        Ok(config) => stacked(
            "admin-knobs",
            config
                .knobs
                .iter()
                .map(|knob| knob_row(knob, &config.knobs, app, p))
                .collect(),
            p,
        ),
        Err(standin) => *standin,
    };
    let access = match landed(&admin.access, "the access lists", p) {
        Ok(access) => {
            let listed = |names: &[String]| {
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            };
            col()
                .w_full()
                .gap(10.0)
                .child(fact("Admins", "admin-admins", listed(&access.admins), p))
                .child(fact(
                    "Operators",
                    "admin-operators",
                    listed(&access.operators),
                    p,
                ))
        }
        Err(standin) => *standin,
    };
    page.child(scrolled(
        "admin-scroll",
        col()
            .key("admin-body")
            .w_full()
            .gap(16.0)
            .child(reason)
            .child(section("admin-settings-card", "Settings", settings))
            .child(section("admin-access-card", "Access", access)),
        p,
    ))
}

fn why(app: &App) -> String {
    app.remote.desk.why.text.trim().to_string()
}

fn knob_row(knob: &Knob, knobs: &[Knob], app: &App, p: &Paint) -> El {
    let editing = app
        .remote
        .desk
        .knob
        .as_ref()
        .filter(|(name, _)| name == &knob.name);
    let overridden = knob.source == "override";
    let mut line = row()
        .key(format!("knob-{}", knob.name))
        .w_full()
        .py(8.0)
        .gap(10.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(
                    row()
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(knob.name.clone())
                                .font(p.mono(12.0, 520.0))
                                .color(p.c.text_base),
                        )
                        .child(tag(&knob.source, p)),
                )
                .child(
                    text(knob.description.clone())
                        .font(p.k.ty.small)
                        .color(p.c.text_muted)
                        .truncate()
                        .help(knob.description.clone()),
                ),
        );
    let Some((_, typed)) = editing else {
        line = line.child(
            text(shown(&knob.value))
                .font(p.mono(12.0, 480.0))
                .color(p.c.text_base),
        );
        if !knob.overridable {
            return line;
        }
        let (name, value) = (knob.name.clone(), shown(&knob.value));
        line = line.child(
            Button::new("Override")
                .variant(ButtonVariant::Ghost)
                .disabled(app.remote.desk.busy())
                .on_press(move |app: &mut App| {
                    app.remote.desk.knob = Some((name.clone(), rune::TextEdit::new(&value)));
                })
                .build(p.k)
                .key(format!("knob-edit-{}", knob.name)),
        );
        if overridden {
            let (rest, why) = (without(knobs, &knob.name), why(app));
            line = line.child(
                Button::new("Reset")
                    .variant(ButtonVariant::Ghost)
                    .disabled(why.is_empty() || app.remote.desk.busy())
                    .on_press(move |app: &mut App| {
                        app.act(Action::SetOverrides {
                            overrides: rest.clone(),
                            justification: why.clone(),
                        })
                    })
                    .build(p.k)
                    .key(format!("knob-reset-{}", knob.name)),
            );
        }
        return line;
    };
    let read = parse(&knob.value, &typed.text);
    let next = with(knobs, &knob.name, &typed.text);
    let why = why(app);
    let ready = next.is_ok() && !why.is_empty() && !app.remote.desk.busy();
    line.child(
        TextInput::new(typed)
            .width(Some(180.0))
            .invalid(read.is_err())
            .on_edit(|app: &mut App| match &mut app.remote.desk.knob {
                Some((_, typed)) => typed,
                None => &mut app.scratch,
            })
            .build(p.k)
            .key(format!("knob-value-{}", knob.name))
            .help(read.err().unwrap_or_default()),
    )
    .child(
        Button::new("Save")
            .variant(ButtonVariant::Submit)
            .disabled(!ready)
            .on_press(move |app: &mut App| {
                if let Ok(overrides) = &next {
                    app.act(Action::SetOverrides {
                        overrides: overrides.clone(),
                        justification: why.clone(),
                    });
                }
            })
            .build(p.k)
            .key(format!("knob-save-{}", knob.name)),
    )
    .child(
        Button::new("Cancel")
            .variant(ButtonVariant::Ghost)
            .on_press(|app: &mut App| app.remote.desk.knob = None)
            .build(p.k)
            .key(format!("knob-cancel-{}", knob.name)),
    )
}
