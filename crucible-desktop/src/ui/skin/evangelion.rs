//! The Evangelion theme, after Evangelion UI (MIT, <https://www.ff.bio/ui/evangelion>): amber and
//! vermilion on black, condensed type, square corners and no dividers. Always dark.

pub(crate) mod art;
pub(crate) mod synapse;

use rune::theme::for_blend;
use rune::{Family, TextStyle};
use rune_kit::{Kit, Palette, PaletteFocus, PaletteSeed, Radius, StateColors};

use crate::ui::skin::{
    Alert, Brand, Corners, Dividers, Empty, Graph, History, Meter, Mode, PLAIN, Readout, Skin,
};
use crate::ui::theme::{hex, sans};

pub(crate) const CONDENSED: &str = "Barlow Condensed, Avenir Next Condensed, Roboto Condensed";

pub(crate) const EVANGELION: Skin = Skin {
    mode: Mode::Dark,
    face: Some(CONDENSED),
    corners: Corners::Square,
    dividers: Dividers::Hidden,
    brand: Brand::Nerv,
    readout: Readout::Console,
    meter: Meter::Blocks,
    alert: Alert::Emergency,
    graph: Graph::Synapse,
    history: History::Hexes,
    empty: Empty::Monitor,
    dress,
    ..PLAIN
};

fn dress(kit: &mut Kit) {
    let void = hex("#060405");
    let amber = hex("#f08724");
    kit.c = Kit::from_palette_focus(
        PaletteSeed {
            bg: void,
            fg: hex("#f4e8dc"),
            accent: amber,
        },
        PaletteFocus::Accent,
    )
    .c;
    let line = |alpha: f32| for_blend(amber.alpha(alpha), void);
    let state = |ink: &str, bg: &str| StateColors {
        bg: hex(bg),
        fg: hex(ink),
        border: hex(ink),
        icon: hex(ink),
    };
    kit.c = Palette {
        bg_icon_button_contrast: amber,
        layer_01: hex("#120a09"),
        layer_02: hex("#1e100c"),
        layer_03: hex("#2d170e"),
        layer_04: hex("#3a1c0f"),
        border_muted: line(0.32),
        border_base: line(0.5),
        border_strong: line(0.8),
        hover: line(0.12),
        pressed: line(0.22),
        success: state("#5ee39b", "#06170f"),
        warning: state("#f08724", "#1d0e04"),
        danger: state("#ff3b30", "#2a0603"),
        info: state("#4c96ff", "#06101f"),
        ..kit.c
    };
    kit.radius = Radius {
        xs: 0.0,
        sm: 0.0,
        md: 0.0,
        lg: 0.0,
        xl: 0.0,
    };
    for style in sans(&mut kit.ty) {
        *style = condensed(*style);
    }
}

fn condensed(style: TextStyle) -> TextStyle {
    let mut style = style.family(Family::Named(CONDENSED));
    style.size *= 1.1;
    style.tracking += 0.3;
    style
}
