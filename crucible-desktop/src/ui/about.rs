//! Settings' About rows: the app's version, the controller's beside it, and the newest release.

use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, IconButton, IconButtonVariant, Switch};

use crate::ui::settings::setting_row;
use crate::ui::{Paint, rule, tag};
use crate::{App, Backend, version};

fn value(key: &str, shown: String, note: Option<&str>, action: Option<El>, p: &Paint) -> El {
    row()
        .key(key.to_string())
        .gap(10.0)
        .center_y()
        .child(
            text(shown)
                .font(p.mono(12.0, 480.0))
                .color(p.c.text_base)
                .selectable(true),
        )
        .children(note.map(|note| tag(note, p)))
        .children(action)
}

pub(crate) fn rows(app: &App, p: &Paint) -> Vec<El> {
    let mut rows = vec![setting_row(
        "Crucible Playbooks",
        value("about-app", version::APP.to_string(), None, None, p),
        p,
    )];
    if app.backend == Backend::Controller {
        let (shown, note) = match &app.remote.admin.version {
            Some(Ok(controller)) => (
                [controller.version.as_str(), controller.git_sha.as_str()]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" \u{b7} "),
                version::controller_note(version::APP, &controller.version),
            ),
            Some(Err(why)) => (why.clone(), None),
            None => ("\u{2026}".to_string(), None),
        };
        rows.push(rule("about-controller-sep", false, p));
        rows.push(setting_row(
            "Controller",
            value("about-controller", shown, note, None, p),
            p,
        ));
    }
    if cfg!(target_arch = "wasm32") {
        return rows;
    }
    let (shown, newer) = app.release().line(version::APP);
    let notes = newer.map(|tag| {
        let url = crate::update::notes(tag);
        Button::new("Release notes")
            .variant(ButtonVariant::Neutral)
            .on_press(move |app: &mut App| {
                app.editor_error = crate::editor::open_url(&url).err();
            })
            .build(p.k)
            .key("about-release-notes")
    });
    rows.push(rule("about-release-sep", false, p));
    rows.push(setting_row(
        "Latest release",
        value("about-release", shown, None, notes, p),
        p,
    ));
    rows.push(rule("about-check-sep", false, p));
    rows.push(setting_row(
        "Check for updates",
        Switch::new(app.settings.updates)
            .label("Check for updates")
            .hide_label()
            .on_toggle(|app: &mut App| {
                let on = !app.settings.updates;
                app.settings.set_updates(on);
                if on {
                    app.check_release();
                }
            })
            .build(p.k)
            .key("updates-switch"),
        p,
    ));
    rows
}

pub(crate) fn update_notice(app: &App, p: &Paint) -> Option<El> {
    let controller = app.controller_update()?;
    if app
        .settings
        .controller_update_dismissed(&app.remote.target.name, controller)
    {
        return None;
    }
    let dismissed = controller.to_string();
    let color = &p.c.warning;
    Some(
        col()
            .key("controller-update-notice")
            .role("status")
            .mx(10.0)
            .my(8.0)
            .padding(12.0)
            .gap(6.0)
            .radius(p.k.radius.md)
            .fill(color.bg)
            .border(p.hair, color.border)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .gap(6.0)
                    .child(
                        text("Update recommended")
                            .font(p.k.ty.ui_medium)
                            .color(color.fg)
                            .grow(1.0),
                    )
                    .child(
                        IconButton::new(&rune_kit::glyphs::CLOSE)
                            .variant(IconButtonVariant::GhostMuted)
                            .label("Dismiss this update")
                            .on_press(move |app: &mut App| {
                                app.settings
                                    .dismiss_controller_update(&app.remote.target.name, &dismissed);
                            })
                            .build(p.k)
                            .key("controller-update-dismiss"),
                    ),
            )
            .child(
                text(format!(
                    "Your app: {}\nController: {controller}",
                    version::APP
                ))
                .font(p.k.ty.small)
                .color(color.fg)
                .wrap(),
            )
            .child(
                Button::new("View downloads")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|app: &mut App| {
                        app.editor_error = crate::editor::open_url(
                            "https://github.com/neuralmagic/crucible/releases",
                        )
                        .err();
                    })
                    .build(p.k)
                    .key("controller-update-download"),
            ),
    )
}
