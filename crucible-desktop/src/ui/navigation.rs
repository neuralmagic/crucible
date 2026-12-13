use crate::App;
use crate::history::Place;
use crate::keymap::Command;
use crate::ui::{Paint, motion};
use rune::{El, row};
use rune_kit::{IconButton, IconButtonVariant};
use rune_theme_opencode::icons as oc;

pub(crate) fn controls(app: &App, p: &Paint) -> El {
    let button = |command: Command, glyph: &'static rune::Icon, enabled: bool, direction: i32| {
        let label = command.title();
        let mut button = IconButton::new(glyph)
            .variant(IconButtonVariant::GhostMuted)
            .label(label.clone())
            .help(label)
            .disabled(!enabled)
            .on_press_tx(move |app: &mut App, tx| {
                tx.motion(motion::NAVIGATE);
                app.go(direction);
            });
        if let Some(keys) = app.keymap.keys(command).first() {
            button = button.shortcut(keys.keycaps().join(""));
        }
        button.build(p.k).key(if direction < 0 {
            "navigation-back"
        } else {
            "navigation-forward"
        })
    };
    let controls = row()
        .key("navigation-controls")
        .center_y()
        .gap(2.0)
        .child(button(
            Command::Back,
            &oc::ARROW_LEFT,
            app.history.can_back(),
            -1,
        ))
        .child(button(
            Command::Forward,
            &oc::ARROW_RIGHT,
            app.history.can_forward(),
            1,
        ));
    #[cfg(target_arch = "wasm32")]
    let controls = controls.children(
        app.browser_navigation
            .as_ref()
            .and_then(|browser| browser.error.as_ref())
            .map(|error| {
                rune::text("!")
                    .color(p.fail)
                    .help(error.clone())
                    .role("status")
                    .label(error.clone())
            }),
    );
    controls
}

pub(crate) trait ViewLink {
    fn view_link(self, place: Place) -> Self;
}

impl ViewLink for El {
    fn view_link(self, place: Place) -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            self.href(place.address())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = place;
            self
        }
    }
}
