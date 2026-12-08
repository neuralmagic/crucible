//! The app's kits: OpenCode's tokens, type, radii and elevation, recoloured per theme.

use std::sync::{Mutex, OnceLock};

use rune::Color;
use rune_kit::{Kit, PaletteSeed};

use crate::settings::{TextSize, Theme};

/// Background, ink and accent a theme derives its palette from, dark then light.
type Seed = (&'static str, &'static str, &'static str);

fn seeds(theme: Theme) -> Option<[Seed; 2]> {
    match theme {
        Theme::Graphite | Theme::System => None,
        Theme::Midnight => Some([
            ("#0b0e17", "#e6e9f2", "#6e8bff"),
            ("#f6f7fb", "#141824", "#3d5bdb"),
        ]),
        Theme::Ember => Some([
            ("#120d0b", "#f2ebe6", "#ff7a3d"),
            ("#fbf7f4", "#1d1512", "#e2551b"),
        ]),
        Theme::Moss => Some([
            ("#0b110e", "#e4eee8", "#3ecf8e"),
            ("#f5f9f6", "#13201a", "#12a26a"),
        ]),
    }
}

fn hex(code: &str) -> Color {
    rune::color::hex(code).unwrap_or(Color::BLACK)
}

pub(crate) fn kit(theme: Theme, dark: bool, size: TextSize, accent: Color) -> &'static Kit {
    if theme == Theme::System {
        return system_kit(dark, size, accent);
    }
    static KITS: [[[OnceLock<Kit>; 4]; 2]; 5] =
        [const { [const { [const { OnceLock::new() }; 4] }; 2] }; 5];
    let slot = Theme::ALL.iter().position(|t| *t == theme).unwrap_or(0);
    let sized = TextSize::ALL.iter().position(|s| *s == size).unwrap_or(1);
    KITS[slot][dark as usize][sized].get_or_init(|| {
        let mut kit = rune_theme_opencode::kit(dark).clone();
        if let Some(seeds) = seeds(theme) {
            let (bg, fg, accent) = seeds[usize::from(!dark)];
            kit.c = Kit::from_palette(PaletteSeed {
                bg: hex(bg),
                fg: hex(fg),
                accent: hex(accent),
            })
            .c;
        }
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
