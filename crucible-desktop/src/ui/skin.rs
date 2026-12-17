//! What each theme changes about the app, as one value per theme. A view asks its skin how to
//! draw a thing and never which theme is on, so a new theme is a new [`Skin`], and only a new
//! way of drawing something touches a view.

pub(crate) mod evangelion;
mod retro;

use rune_kit::Kit;

use crate::settings::Theme;

/// Background, ink and accent a theme derives its palette from.
pub(crate) type Seed = (&'static str, &'static str, &'static str);

/// Whether a theme follows the light or dark setting or has only one look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Either,
    Light,
    Dark,
}

impl Mode {
    pub(crate) fn dark(self, asked: bool) -> bool {
        match self {
            Mode::Either => asked,
            Mode::Light => false,
            Mode::Dark => true,
        }
    }
}

/// The shape of chips and tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Corners {
    Round,
    Square,
}

/// Whether hairlines divide rows, panels and cards, or their fills alone do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dividers {
    Drawn,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Links {
    Plain,
    Underlined,
}

/// The app's name at the head of the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Brand {
    Plain,
    Shout,
    Nerv,
}

/// The figures across the top of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Readout {
    Plain,
    Console,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Meter {
    Smooth,
    Blocks,
}

/// A failed run's reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alert {
    Note,
    Emergency,
}

/// The task graph's nodes and what lies under them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Graph {
    Cards,
    Synapse,
}

/// A playbook's runs over time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum History {
    Stacks,
    Hexes,
}

/// A pane with nothing to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Empty {
    Note,
    Monitor,
}

/// What is laid over the whole window, and the knick-knacks around its edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flair {
    Plain,
    Homepage,
}

/// The band behind a card's heading, and the heading's ink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Heading {
    pub(crate) band: &'static str,
    pub(crate) ink: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) struct Skin {
    pub(crate) seeds: Option<[Seed; 2]>,
    pub(crate) mode: Mode,
    pub(crate) face: Option<&'static str>,
    pub(crate) corners: Corners,
    pub(crate) dividers: Dividers,
    pub(crate) links: Links,
    pub(crate) heading: Option<Heading>,
    pub(crate) brand: Brand,
    pub(crate) readout: Readout,
    pub(crate) meter: Meter,
    pub(crate) alert: Alert,
    pub(crate) graph: Graph,
    pub(crate) history: History,
    pub(crate) empty: Empty,
    pub(crate) flair: Flair,
    pub(crate) dress: fn(&mut Kit),
}

const PLAIN: Skin = Skin {
    seeds: None,
    mode: Mode::Either,
    face: None,
    corners: Corners::Round,
    dividers: Dividers::Drawn,
    links: Links::Plain,
    heading: None,
    brand: Brand::Plain,
    readout: Readout::Plain,
    meter: Meter::Smooth,
    alert: Alert::Note,
    graph: Graph::Cards,
    history: History::Stacks,
    empty: Empty::Note,
    flair: Flair::Plain,
    dress: |_| {},
};

const MIDNIGHT: Skin = Skin {
    seeds: Some([
        ("#0b0e17", "#e6e9f2", "#6e8bff"),
        ("#f6f7fb", "#141824", "#3d5bdb"),
    ]),
    ..PLAIN
};

const EMBER: Skin = Skin {
    seeds: Some([
        ("#120d0b", "#f2ebe6", "#ff7a3d"),
        ("#fbf7f4", "#1d1512", "#e2551b"),
    ]),
    ..PLAIN
};

const MOSS: Skin = Skin {
    seeds: Some([
        ("#0b110e", "#e4eee8", "#3ecf8e"),
        ("#f5f9f6", "#13201a", "#12a26a"),
    ]),
    ..PLAIN
};

impl Skin {
    pub(crate) fn of(theme: Theme) -> &'static Skin {
        match theme {
            Theme::Graphite | Theme::System => &PLAIN,
            Theme::Midnight => &MIDNIGHT,
            Theme::Ember => &EMBER,
            Theme::Moss => &MOSS,
            Theme::Portal => &retro::PORTAL,
            Theme::Catalog => &retro::CATALOG,
            Theme::Evangelion => &evangelion::EVANGELION,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::settings::{TextSize, Theme};
    use crate::ui::skin::{Mode, Skin};
    use crate::ui::theme::{hex, kit};

    #[test]
    fn a_theme_with_one_look_keeps_it_whatever_the_appearance() {
        for theme in Theme::ALL {
            let kit = |dark| kit(theme, dark, TextSize::Default, hex("#e6339a"));
            let looks = [kit(true).dark, kit(false).dark];
            assert_eq!(
                looks,
                match Skin::of(theme).mode {
                    Mode::Either => [true, false],
                    Mode::Light => [false, false],
                    Mode::Dark => [true, true],
                },
                "{theme:?}"
            );
        }
    }

    #[test]
    fn every_colour_a_skin_names_is_one() {
        for theme in Theme::ALL {
            let skin = Skin::of(theme);
            let seeds = skin.seeds.iter().flatten().flat_map(|(a, b, c)| [a, b, c]);
            let heading = skin.heading.iter().flat_map(|h| [&h.band, &h.ink]);
            for code in seeds.chain(heading) {
                assert!(rune::color::hex(code).is_some(), "{theme:?}: {code}");
            }
        }
    }
}
