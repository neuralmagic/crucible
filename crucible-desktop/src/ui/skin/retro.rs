//! The old web themes: always light, square and flat, in a system face.

use rune::Family;
use rune_kit::{Elevation, Kit, PaletteSeed, Radius};

use crate::ui::skin::{Brand, Corners, Flair, Heading, Links, Mode, PLAIN, Skin};
use crate::ui::theme::{bevel, hex, sans};

const SILVER: &str = "#c0c0c0";

/// The page, ink and link colours, the band a press shows, the pale fill under the pointer, the
/// face text is set in, and whether the controls are bevelled.
struct Paper {
    page: &'static str,
    ink: &'static str,
    link: &'static str,
    band: &'static str,
    hover: &'static str,
    family: &'static str,
    bevelled: bool,
}

const NEWSPRINT: Paper = Paper {
    page: "#ffffff",
    ink: "#000000",
    link: "#0000ee",
    band: "#ffffcc",
    hover: "#ffffcc",
    family: "Times New Roman, Times, Liberation Serif, DejaVu Serif",
    bevelled: true,
};

const MAIL_ORDER: Paper = Paper {
    page: "#ffffff",
    ink: "#1a1a1a",
    link: "#1f5aa8",
    band: "#f7d117",
    hover: "#fdf3c0",
    family: "Helvetica Neue, Helvetica, Arial, Liberation Sans",
    bevelled: false,
};

pub(crate) const PORTAL: Skin = Skin {
    mode: Mode::Light,
    face: Some(NEWSPRINT.family),
    corners: Corners::Square,
    links: Links::Underlined,
    heading: Some(Heading {
        band: NEWSPRINT.band,
        ink: "#cc0000",
    }),
    brand: Brand::Shout,
    flair: Flair::Homepage,
    dress: |kit| dress(&NEWSPRINT, kit),
    ..PLAIN
};

pub(crate) const CATALOG: Skin = Skin {
    mode: Mode::Light,
    face: Some(MAIL_ORDER.family),
    corners: Corners::Square,
    heading: Some(Heading {
        band: MAIL_ORDER.band,
        ink: MAIL_ORDER.ink,
    }),
    dress: |kit| dress(&MAIL_ORDER, kit),
    ..PLAIN
};

fn dress(paper: &Paper, kit: &mut Kit) {
    kit.dark = false;
    kit.c = Kit::from_palette(PaletteSeed {
        bg: hex(paper.page),
        fg: hex(paper.ink),
        accent: hex(paper.link),
    })
    .c;
    let c = &mut kit.c;
    (c.page, c.bg_base, c.layer_01) = (hex(paper.page), hex(paper.page), hex(paper.page));
    (c.bg_deep, c.layer_02) = (hex("#eeeeee"), hex("#eeeeee"));
    (c.layer_03, c.layer_04) = (hex("#dddddd"), hex("#cccccc"));
    (c.text_base, c.text_muted, c.text_faint) = (hex(paper.ink), hex("#333333"), hex("#666666"));
    (c.text_accent, c.icon_accent) = (hex(paper.link), hex(paper.link));
    (c.border_muted, c.border_base, c.border_strong) =
        (hex("#cccccc"), hex("#999999"), hex("#666666"));
    (c.hover, c.pressed) = (hex(paper.hover), hex(paper.band));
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
    if paper.bevelled {
        let c = &mut kit.c;
        (c.bg_button_neutral, c.bg_icon_button_contrast) = (hex(SILVER), hex(SILVER));
        (c.bg_contrast, c.bg_inverse) = (hex(SILVER), hex(SILVER));
        (c.submit_fg, c.submit_icon, c.text_contrast) =
            (hex(paper.ink), hex(paper.ink), hex("#ffffff"));
        (c.layer_02, c.bg_deep) = (hex(SILVER), hex(SILVER));
        kit.elevation.button_neutral = bevel().to_vec();
        kit.elevation.button_contrast = bevel().to_vec();
        kit.elevation.elements = bevel().to_vec();
    }
    let face = Family::Named(paper.family);
    for style in sans(&mut kit.ty) {
        *style = style.family(face);
    }
}

#[cfg(test)]
mod tests {
    use crate::settings::{TextSize, Theme};
    use crate::ui::skin::Skin;
    use crate::ui::skin::retro::{MAIL_ORDER, NEWSPRINT};
    use crate::ui::theme::{hex, kit};

    #[test]
    fn the_old_web_themes_are_light_square_and_flat_whatever_the_appearance() {
        for (theme, paper) in [(Theme::Portal, NEWSPRINT), (Theme::Catalog, MAIL_ORDER)] {
            let dark = kit(theme, true, TextSize::Default, hex("#e6339a"));
            let light = kit(theme, false, TextSize::Default, hex("#e6339a"));
            assert!(!dark.dark && !light.dark);
            assert_eq!(dark.c.bg_base, hex(paper.page));
            assert_eq!(dark.c.bg_base, light.c.bg_base);
            assert_eq!(dark.c.text_accent, hex(paper.link));
            assert_eq!(dark.c.hover, hex(paper.hover));
            assert_eq!((dark.radius.xs, dark.radius.xl), (0.0, 0.0));
            assert!(dark.elevation.raised.is_empty() && dark.elevation.overlay.is_empty());
            assert_eq!(dark.ty.ui.family, rune::Family::Named(paper.family));
            assert_ne!(dark.ty.mono.family, rune::Family::Named(paper.family));
        }
        assert_ne!(
            Skin::of(Theme::Portal).heading,
            Skin::of(Theme::Catalog).heading
        );
        assert_eq!(Skin::of(Theme::Graphite).heading, None);
    }
}
