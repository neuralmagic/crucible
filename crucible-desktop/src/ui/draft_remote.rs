use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant};

use crate::App;
use crate::draft_versions::{RemoteDraft, RemoteSetup, Setup};
use crate::library::Entry;
use crate::ui::{Paint, banner};

pub(crate) fn view(entry: &Entry, remote: &RemoteDraft, app: &App, p: &Paint) -> El {
    let library = &app.remote.library;
    let header = row().w_full().center_y().child(
        Button::new("Remote setup")
            .variant(ButtonVariant::Ghost)
            .on_press(|app: &mut App| {
                app.remote.library.remote_setup_expanded =
                    !app.remote.library.remote_setup_expanded;
                app.remote.library.remote_setup_copied = None;
            })
            .build(p.k)
            .key("draft-remote-toggle"),
    );
    #[cfg(not(target_arch = "wasm32"))]
    let header = if entry.editable
        && app
            .remote
            .working
            .as_ref()
            .is_none_or(|working| working.draft != entry.id)
    {
        header.child(row().grow(1.0)).child(
            Button::new("Clone")
                .variant(ButtonVariant::Outline)
                .disabled(app.remote.draft_busy)
                .on_press(|app: &mut App| app.pull_draft())
                .build(p.k)
                .key("overview-draft-pull"),
        )
    } else {
        header
    };
    let mut body = col()
        .w_full()
        .gap(8.0)
        .key("draft-remote-setup")
        .child(header);
    if !library.remote_setup_expanded {
        return body;
    }
    let branch = remote
        .branches
        .iter()
        .find(|branch| branch.name == library.timeline.branch)
        .or_else(|| remote.branches.iter().find(|branch| branch.is_default))
        .map(|branch| branch.name.as_str())
        .unwrap_or("main");
    let commands = match library.remote_setup.commands(Setup {
        controller: &app.remote.target.url(),
        remote: remote.git_url.as_deref().unwrap_or_default(),
        draft: &entry.id,
        branch,
    }) {
        Ok(commands) => commands,
        Err(error) => return body.child(banner(&error.to_string(), p)),
    };
    let mut controls = row().w_full().center_y().gap(6.0);
    for (mode, label, key) in [
        (RemoteSetup::Existing, "Existing repo", "existing"),
        (RemoteSetup::Clone, "Clone", "clone"),
    ] {
        controls = controls.child(
            Button::new(label)
                .variant(if library.remote_setup == mode {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::Ghost
                })
                .on_press(move |app: &mut App| {
                    app.remote.library.remote_setup = mode;
                    app.remote.library.remote_setup_copied = None;
                })
                .build(p.k)
                .key(format!("draft-remote-{key}")),
        );
    }
    let copied = library.remote_setup_copied.as_ref() == Some(&commands);
    let clipboard = commands.clone();
    controls = controls.child(row().grow(1.0)).child(
        Button::new(if copied { "Copied" } else { "Copy" })
            .variant(ButtonVariant::Outline)
            .on_press_tx(move |app: &mut App, tx: &mut rune::Tx| {
                tx.copy(clipboard.clone());
                app.remote.library.remote_setup_copied = Some(clipboard.clone());
            })
            .build(p.k)
            .key("draft-remote-copy"),
    );
    body = body.child(controls);
    body.child(
        col()
            .w_full()
            .min_w(0.0)
            .padding(12.0)
            .radius(p.k.radius.md)
            .fill(p.c.layer_01)
            .border(p.hair, p.c.border_muted)
            .child(
                row().w_full().scroll_x().child(
                    text(commands)
                        .font(p.mono(12.0, 400.0))
                        .color(p.c.text_base)
                        .selectable(true)
                        .key("draft-remote-commands"),
                ),
            ),
    )
    .child(
        text("Username: crucible · Password: controller API key")
            .font(p.k.ty.small)
            .color(p.c.text_muted)
            .wrap(),
    )
}
