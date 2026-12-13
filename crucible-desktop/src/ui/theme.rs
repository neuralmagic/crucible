//! The app's kits: OpenCode's tokens, type, radii and elevation, recoloured per theme. The old
//! web themes ([`Retro`]) are always light, square and flat, in a system face.

use std::sync::{Mutex, OnceLock};

use rune::{Color, Family, Shadow};
use rune_kit::{Elevation, Kit, PaletteSeed, Radius};

use crate::settings::{TextSize, Theme};

/// Background, ink and accent a theme derives its palette from, dark then light.
type Seed = (&'static str, &'static str, &'static str);

/// What an old web theme is drawn from: its page, ink, link and heading band colours, the pale
/// fill under the pointer, and the system faces its text is set in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Retro {
    pub(crate) page: &'static str,
    pub(crate) ink: &'static str,
    pub(crate) link: &'static str,
    pub(crate) band: &'static str,
    pub(crate) band_ink: &'static str,
    pub(crate) hover: &'static str,
    pub(crate) family: &'static str,
    pub(crate) kitsch: bool,
}

impl Retro {
    pub(crate) fn of(theme: Theme) -> Option<Retro> {
        match theme {
            Theme::Portal => Some(Retro {
                page: "#ffffff",
                ink: "#000000",
                link: "#0000ee",
                band: "#ffffcc",
                band_ink: "#cc0000",
                hover: "#ffffcc",
                family: "Times New Roman, Times, Liberation Serif, DejaVu Serif",
                kitsch: true,
            }),
            Theme::Catalog => Some(Retro {
                page: "#ffffff",
                ink: "#1a1a1a",
                link: "#1f5aa8",
                band: "#f7d117",
                band_ink: "#1a1a1a",
                hover: "#fdf3c0",
                family: "Helvetica Neue, Helvetica, Arial, Liberation Sans",
                kitsch: false,
            }),
            _ => None,
        }
    }

    pub(crate) fn band(&self) -> Color {
        hex(self.band)
    }

    pub(crate) fn band_ink(&self) -> Color {
        hex(self.band_ink)
    }

    fn dress(&self, kit: &mut Kit) {
        kit.dark = false;
        kit.c = Kit::from_palette(PaletteSeed {
            bg: hex(self.page),
            fg: hex(self.ink),
            accent: hex(self.link),
        })
        .c;
        let c = &mut kit.c;
        (c.page, c.bg_base, c.layer_01) = (hex(self.page), hex(self.page), hex(self.page));
        (c.bg_deep, c.layer_02) = (hex("#eeeeee"), hex("#eeeeee"));
        (c.layer_03, c.layer_04) = (hex("#dddddd"), hex("#cccccc"));
        (c.text_base, c.text_muted, c.text_faint) = (hex(self.ink), hex("#333333"), hex("#666666"));
        (c.text_accent, c.icon_accent) = (hex(self.link), hex(self.link));
        (c.border_muted, c.border_base, c.border_strong) =
            (hex("#cccccc"), hex("#999999"), hex("#666666"));
        (c.hover, c.pressed) = (hex(self.hover), hex(self.band));
        (c.success.fg, c.success.icon) = (hex("#008000"), hex("#008000"));
        (c.danger.fg, c.danger.icon) = (hex("#cc0000"), hex("#cc0000"));
        (c.warning.fg, c.warning.icon) = (hex("#cc6600"), hex("#cc6600"));
        kit.radius = Radius {
            xs: 0.0,
            sm: 0.0,
            md: 0.0,
            lg: 0.0,
            xl: 0.0,
        };
        kit.elevation = Elevation::default();
        if self.kitsch {
            let c = &mut kit.c;
            (c.bg_button_neutral, c.bg_icon_button_contrast) = (hex(SILVER), hex(SILVER));
            (c.bg_contrast, c.bg_inverse) = (hex(SILVER), hex(SILVER));
            (c.submit_fg, c.submit_icon, c.text_contrast) =
                (hex(self.ink), hex(self.ink), hex("#ffffff"));
            (c.layer_02, c.bg_deep) = (hex(SILVER), hex(SILVER));
            kit.elevation.button_neutral = bevel().to_vec();
            kit.elevation.button_contrast = bevel().to_vec();
            kit.elevation.elements = bevel().to_vec();
        }
        let face = Family::Named(self.family);
        let ty = &mut kit.ty;
        for style in [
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
        ] {
            *style = style.family(face);
        }
    }
}

const SILVER: &str = "#c0c0c0";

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

fn seeds(theme: Theme) -> Option<[Seed; 2]> {
    match theme {
        Theme::Graphite | Theme::System | Theme::Portal | Theme::Catalog => None,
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

pub(crate) fn hex(code: &str) -> Color {
    rune::color::hex(code).unwrap_or(Color::BLACK)
}

pub(crate) fn kit(theme: Theme, dark: bool, size: TextSize, accent: Color) -> &'static Kit {
    if theme == Theme::System {
        return system_kit(dark, size, accent);
    }
    static KITS: [[[OnceLock<Kit>; 4]; 2]; Theme::ALL.len()] =
        [const { [const { [const { OnceLock::new() }; 4] }; 2] }; Theme::ALL.len()];
    let retro = Retro::of(theme);
    let dark = dark && retro.is_none();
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
        if let Some(retro) = retro {
            retro.dress(&mut kit);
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
    use crate::ui::theme::{Retro, hex, kit};

    #[test]
    fn the_old_web_themes_are_light_square_and_flat_whatever_the_appearance() {
        for theme in [Theme::Portal, Theme::Catalog] {
            let retro = Retro::of(theme).unwrap();
            let dark = kit(theme, true, TextSize::Default, hex("#e6339a"));
            let light = kit(theme, false, TextSize::Default, hex("#e6339a"));
            assert!(!dark.dark && !light.dark);
            assert_eq!(dark.c.bg_base, hex(retro.page));
            assert_eq!(dark.c.bg_base, light.c.bg_base);
            assert_eq!(dark.c.text_accent, hex(retro.link));
            assert_eq!(dark.c.hover, hex(retro.hover));
            assert_eq!((dark.radius.xs, dark.radius.xl), (0.0, 0.0));
            assert!(dark.elevation.raised.is_empty() && dark.elevation.overlay.is_empty());
            assert_eq!(dark.ty.ui.family, rune::Family::Named(retro.family));
            assert_ne!(dark.ty.mono.family, rune::Family::Named(retro.family));
        }
        assert_ne!(
            Retro::of(Theme::Portal).unwrap().band(),
            Retro::of(Theme::Catalog).unwrap().band()
        );
        assert_eq!(Retro::of(Theme::Graphite), None);
        assert_eq!(Retro::of(Theme::System), None);
    }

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
