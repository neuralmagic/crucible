//! The app's kits: OpenCode's tokens, type, radii and elevation, recoloured and dressed by
//! the theme's [`Skin`].

use std::sync::{Mutex, OnceLock};

use rune::{Color, Shadow, TextStyle};
use rune_kit::{Kit, PaletteSeed};

use crate::settings::{TextSize, Theme};
use crate::ui::skin::Skin;

pub(crate) fn bevel() -> [Shadow; 3] {
    let edge = |x: f32, y: f32, color: &str| Shadow {
        x,
        y,
        color: hex(color),
        inset: true,
        ..Shadow::default()
    };
    [
        edge(1.5, 1.5, "#ffffff"),
        edge(-1.5, -1.5, "#808080"),
        Shadow {
            spread: 1.0,
            color: hex("#000000"),
            ..Shadow::default()
        },
    ]
}

pub(crate) fn sans(ty: &mut rune_kit::Type) -> [&mut TextStyle; 11] {
    [
        &mut ty.ui,
        &mut ty.ui_medium,
        &mut ty.ui_compact,
        &mut ty.small,
        &mut ty.small_medium,
        &mut ty.body,
        &mut ty.body_medium,
        &mut ty.text_small,
        &mut ty.text_small_medium,
        &mut ty.text_xsmall,
        &mut ty.text_xsmall_medium,
    ]
}

pub(crate) fn hex(code: &str) -> Color {
    rune::color::hex(code).unwrap_or(Color::BLACK)
}

pub(crate) fn kit(theme: Theme, dark: bool, size: TextSize, accent: Color) -> &'static Kit {
    if theme == Theme::System {
        return system_kit(dark, size, accent);
    }
    static KITS: [[[OnceLock<Kit>; 4]; 2]; Theme::ALL.len()] =
        [const { [const { [const { OnceLock::new() }; 4] }; 2] }; Theme::ALL.len()];
    let skin = Skin::of(theme);
    let dark = skin.mode.dark(dark);
    let slot = Theme::ALL.iter().position(|t| *t == theme).unwrap_or(0);
    let sized = TextSize::ALL.iter().position(|s| *s == size).unwrap_or(1);
    KITS[slot][dark as usize][sized].get_or_init(|| {
        let mut kit = rune_theme_opencode::kit(dark).clone();
        if let Some(seeds) = skin.seeds {
            let (bg, fg, accent) = seeds[usize::from(!dark)];
            kit.c = Kit::from_palette(PaletteSeed {
                bg: hex(bg),
                fg: hex(fg),
                accent: hex(accent),
            })
            .c;
        }
        (skin.dress)(&mut kit);
        kit.with_text_scale(size.factor())
    })
}

/// The System theme's kits, one per accent the system has reported, appearance and text size.
type SystemKits = Vec<((String, bool, TextSize), &'static Kit)>;

fn system_kit(dark: bool, size: TextSize, accent: Color) -> &'static Kit {
    static KITS: Mutex<SystemKits> = Mutex::new(Vec::new());
    let key = (accent.hex(), dark, size);
    let mut kits = KITS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, kit)) = kits.iter().find(|(at, _)| *at == key) {
        return kit;
    }
    let mut kit = rune_theme_opencode::kit(dark).clone();
    kit.c = Kit::from_palette(PaletteSeed {
        bg: kit.c.bg_base,
        fg: kit.c.text_base,
        accent,
    })
    .c;
    let kit: &'static Kit = Box::leak(Box::new(kit.with_text_scale(size.factor())));
    kits.push((key, kit));
    kit
}

#[cfg(test)]
mod tests {
    use crate::settings::{TextSize, Theme};
    use crate::ui::theme::kit;

    #[test]
    fn the_system_theme_follows_the_accent_it_is_given_and_keeps_one_kit_per_accent() {
        let pink = crate::ui::theme::hex("#e6339a");
        let teal = crate::ui::theme::hex("#1fb3b3");
        let first = kit(Theme::System, true, TextSize::Default, pink);
        assert!(std::ptr::eq(
            first,
            kit(Theme::System, true, TextSize::Default, pink)
        ));
        let other = kit(Theme::System, true, TextSize::Default, teal);
        assert!(!std::ptr::eq(first, other));
        assert_ne!(
            first.c.bg_accent, other.c.bg_accent,
            "the accent recolours it"
        );
        assert_eq!(first.c.bg_base, other.c.bg_base, "on Graphite's ground");
        let graphite = kit(Theme::Graphite, true, TextSize::Default, pink);
        assert_eq!(
            graphite.c.bg_accent,
            kit(Theme::Graphite, true, TextSize::Default, teal)
                .c
                .bg_accent,
            "other themes keep their own accent"
        );
    }
}
