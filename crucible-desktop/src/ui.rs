//! The window: live playbooks and local packs on the left, the selected run on the right.

mod about;
mod account;
mod activity;
mod admin;
mod agent;
mod approvals;
mod artifacts;
mod blueprints;
mod clusters;
mod compare;
mod data;
mod decisions;
mod desk;
mod detail;
mod dock;
mod draft_remote;
mod draft_timeline;
mod draft_versions;
mod files;
mod finder;
mod graph;
mod graph_call;
mod graph_find;
mod graph_fx;
mod graph_source;
mod history_find;
mod issues;
mod keys;
mod launch;
mod launcher;
mod library;
mod log;
mod motion;
#[cfg(target_arch = "wasm32")]
pub(crate) use motion::NAVIGATE;
mod navigation;
mod pack;
mod palette;
mod playbook_overview;
mod policy;
mod profiles;
mod providers;
mod rail;
mod report;
mod revisions;
mod runs;
mod schedules;
mod secrets;
mod settings;
mod shares;
mod sidebar;
mod skin;
mod tasks;
mod teams;
mod terminal;
mod theme;
mod timeline;
mod transcript;
mod triggers;
mod webhook_form;

use rune::{Color, Cx, El, Family, Icon, TextStyle, Tx, el, icon, row, text};

use rune_kit::{CopyButton, Kit, Loader, Palette, StateColors};
use rune_theme_opencode::icons as oc;

use crate::logline::LogLine;
use crate::model::Verdict;
use crate::pack::PackFiles;
use crate::session::TaskView;
use crate::settings::LogFont;
use crate::ui::detail::detail;
use crate::ui::sidebar::sidebar;
use crate::ui::skin::evangelion::art;
use crate::ui::skin::{Alert, Corners, Dividers, Flair, Links, Meter, Skin};
use crate::{App, gfx};

/// The band across the top that holds the window buttons and drags the window.
const TITLE_BAND: f32 = 52.0;
#[cfg(not(target_arch = "wasm32"))]
/// The close button's top-left, centring the buttons in the title band.
#[cfg(not(feature = "hot"))]
pub const TRAFFIC_LIGHTS: (f32, f32) = (18.0, 19.0);
const TITLE: TextStyle = TextStyle::new(20.0, 640.0).lh(26.0).tracking(-0.2);
const SECTION: TextStyle = TextStyle::new(13.0, 560.0).lh(16.0);
/// The hairlines between things: clear in a theme that hides its dividers.
#[derive(Clone, Copy)]
struct Lines {
    rule: Color,
    seam: Color,
    panel: Color,
}

impl Lines {
    fn of(dividers: Dividers, c: &Palette) -> Lines {
        match dividers {
            Dividers::Drawn => Lines {
                rule: c.border_base,
                seam: c.border_muted,
                panel: c.border_muted,
            },
            Dividers::Hidden => Lines {
                rule: Color::TRANSPARENT,
                seam: Color::TRANSPARENT,
                panel: Color::TRANSPARENT,
            },
        }
    }
}

struct Paint {
    k: &'static Kit,
    display: &'static str,
    c: &'static Palette,
    dark: bool,
    reduced_motion: bool,
    accent: Color,
    pass: Color,
    fail: Color,
    live: Color,
    skin: &'static Skin,
    lines: Lines,
    hair: f32,
    /// Points the window buttons take at the leading edge; 0 in full screen.
    inset: f32,
    tune: crate::tune::Tune,
    copied: std::collections::HashSet<String>,
}

impl Paint {
    fn pill(&self) -> f32 {
        match self.skin.corners {
            Corners::Round => 999.0,
            Corners::Square => 0.0,
        }
    }

    fn link(&self, label: String, style: TextStyle, ink: Color) -> El {
        if self.skin.links == Links::Plain {
            return text(label).font(style).color(ink);
        }
        let span = rune::Span {
            end: label.len() as u32,
            underline: Some(self.c.text_accent),
            ..rune::Span::default()
        };
        text(label)
            .font(style)
            .color(self.c.text_accent)
            .spans(vec![span])
    }

    /// `style` at the text size the user picked.
    fn sized(&self, style: TextStyle) -> TextStyle {
        self.k.text(style)
    }

    fn display(&self, style: TextStyle) -> TextStyle {
        self.sized(style.family(Family::Named(self.display)))
    }

    /// A monospaced style at `size` points, scaled to the picked text size.
    fn mono(&self, size: f32, weight: f32) -> TextStyle {
        self.sized(TextStyle::new(size, weight).mono())
    }
}

/// A status role with its own fill, ink and border: passing, needing attention, or failing.
#[derive(Clone, Copy)]
enum Tone {
    Success,
    Warning,
    Danger,
}

impl Paint {
    fn tone(&self, tone: Tone) -> &StateColors {
        match tone {
            Tone::Success => &self.c.success,
            Tone::Warning => &self.c.warning,
            Tone::Danger => &self.c.danger,
        }
    }
}

fn palette(app: &App, cx: &Cx<App>) -> Paint {
    let skin = Skin::of(app.settings.theme);
    let dark = skin
        .mode
        .dark(app.settings.appearance.dark(cx.system_dark()));
    let k = theme::kit(
        app.settings.theme,
        dark,
        app.settings.text_size,
        cx.accent(),
    );
    let c = &k.c;
    Paint {
        k,
        c,
        dark,
        reduced_motion: cx.is_reduced_motion(),
        accent: c.text_accent,
        pass: c.success.fg,
        fail: c.danger.fg,
        live: c.warning.fg,
        skin,
        lines: Lines::of(skin.dividers, c),
        hair: 1.0 / cx.env().scale,
        inset: cx.titlebar_inset(),
        display: skin.face.unwrap_or(app.settings.display_font.family()),
        tune: crate::tune::Tune::read(&app.knobs),
        copied: app
            .copied
            .iter()
            .filter(|(_, state)| state.is_copied())
            .map(|(key, _)| key.clone())
            .collect(),
    }
}

fn copy(value: String, key: &str, p: &Paint) -> CopyButton {
    let key = key.to_string();
    CopyButton::new(value)
        .copied(p.copied.contains(&key))
        .on_copy(move |app: &mut App, tx: &mut Tx| {
            app.copied
                .entry(key.clone())
                .or_default()
                .trigger_tx(CopyButton::DEFAULT_DURATION, tx);
        })
}

/// An effect slot covering its parent, painted by `crate::gfx` as effect `kind`.
fn fx(kind: u32, data: [f32; 4], bleed: f32) -> El {
    rune::effect(kind)
        .effect_data(data)
        .effect_bleed(bleed)
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
}

fn working(p: &Paint, size: f32) -> El {
    Loader::new()
        .size(size)
        .color(p.live)
        .period(1.6)
        .build(p.k)
}

fn live_mark(p: &Paint, size: f32) -> El {
    let core = size * 0.4;
    el().size(size, size)
        .radius(size / 2.0)
        .border(1.5, p.live)
        .center()
        .child(el().size(core, core).radius(core / 2.0).fill(p.live))
}

/// A vertical or horizontal hairline in the border colour.
fn rule(key: &str, vertical: bool, p: &Paint) -> El {
    let line = el().key(key.to_string()).fill(p.lines.rule);
    if vertical {
        line.w(p.hair).h_full()
    } else {
        line.h(p.hair).w_full()
    }
}

/// What a run view flies out of on the runs page: the matched id each one carries.
#[derive(Clone, Copy)]
pub(crate) enum Flight {
    Row,
    Mark,
    Cell,
}

impl Flight {
    pub(crate) fn id(self, key: &str) -> String {
        let from = match self {
            Flight::Row => "row",
            Flight::Mark => "mark",
            Flight::Cell => "cell",
        };
        format!("run-{key}-{from}")
    }
}

/// The matched id a playbook's name carries wherever it is a heading or a way back to it.
pub(crate) fn title_flight(playbook: &str) -> String {
    format!("playbook-{playbook}")
}

/// A neutral tag: a task's kind, a pane's source.
fn tag(label: &str, p: &Paint) -> El {
    row()
        .role("status")
        .label(label.to_string())
        .h(18.0 * p.k.text_scale())
        .px(7.0)
        .center_y()
        .radius(p.pill())
        .fill(p.c.layer_02)
        .border(p.hair, p.c.border_muted)
        .child(
            text(label.to_string())
                .font(p.k.ty.small_medium)
                .color(p.c.text_muted),
        )
}

/// A tag in a status role's colours, with an optional leading icon.
fn flag(label: &str, tone: Tone, glyph: Option<&'static Icon>, p: &Paint) -> El {
    let s = p.tone(tone);
    row()
        .role("status")
        .label(label.to_string())
        .h(20.0 * p.k.text_scale())
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(p.pill())
        .fill(s.bg)
        .border(p.hair, s.border)
        .children(glyph.map(|g| icon(g, 12.0).color(s.icon)))
        .child(
            text(label.to_string())
                .font(p.k.ty.small_medium)
                .color(s.fg),
        )
}

/// A thin bar split into coloured parts; each part is (fraction, colour).
fn meter(key: &str, parts: &[(f32, Color)], p: &Paint) -> El {
    if p.skin.meter == Meter::Blocks {
        return art::level_bars(key, parts, p);
    }
    let mut bar = row()
        .key(key.to_string())
        .grow(1.0)
        .h(4.0)
        .radius(2.0)
        .fill(p.c.layer_03)
        .clip_rounded(2.0);
    for (fraction, ink) in parts {
        if *fraction > 0.0 {
            bar = bar.child(el().w_frac(fraction.min(1.0)).h(4.0).fill(*ink));
        }
    }
    bar
}

pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    cx.zoom(app.settings.zoom);
    let p = palette(app, cx);
    let mut layer = Vec::new();
    let window = row()
        .key("window")
        .on_window_focus(|app: &mut App, focused, _| app.window_focused = focused)
        .w_full()
        .h_full()
        .fill(p.c.bg_base)
        .child(sidebar(app, &p, &mut layer))
        .child(rule("sidebar-edge", true, &p));
    let window = window
        .child(detail(app, &p, &mut layer))
        .children(
            (p.tune.grain > 0.0)
                .then(|| fx(gfx::GRAIN, gfx::data(Color::WHITE, p.tune.grain), 0.0)),
        )
        .children(
            (p.skin.flair == Flair::Homepage)
                .then(|| fx(gfx::WEBSAFE, [0.0; 4], 0.0).effect_backdrop(true)),
        );
    let window = if let Some(document) = &app.artifacts.expanded {
        artifacts::expanded(document, app, &p)
    } else {
        window
    };
    let window = rune_knobs::side(
        window,
        &app.knobs,
        crate::tune::GROUPS,
        if p.dark {
            rune_knobs::Style::dark()
        } else {
            rune_knobs::Style::light()
        },
        |app: &mut App| &mut app.knobs,
    );
    launcher::sheet(app, &p, &mut layer);
    palette::palette(app, &p, &mut layer);
    finder::finder(app, &p, &mut layer);
    let window = window.children(
        (!layer.is_empty()).then(|| el().key(crate::html_preview::OBSCURED).w(0.0).h(0.0)),
    );
    rune_kit::root(window, layer)
}

/// One run, from whichever source, in the shape the detail pane draws.
struct Pane<'a> {
    title: String,
    subtitle: String,
    path: String,
    verdict: Verdict,
    spent: f64,
    cap: f64,
    tasks: &'a [TaskView],
    time: String,
    time_note: Option<String>,
    meta: Option<String>,
    /// Why a failed run failed: the engine's stderr, an error or its shutdown reason.
    problem: Option<String>,
    /// Its session is streaming in as the engine writes it.
    streaming: bool,
    log: &'a [LogLine],
    /// The agents' session transcript; empty for a run whose engine did not record one.
    transcript: &'a [LogLine],
    /// The same, event by event, for reading a turn.
    agent_events: &'a [crate::session::AgentStep],
    /// Why there is no task list, when there is none.
    empty: (&'static str, String),
    pack: Result<&'a PackFiles, String>,
    /// The launch record, for the Launch tab; local packs have none.
    launch: Option<&'a crux::dto::PlaybookLaunch>,
    /// The run shown, and the files its tasks captured; `None` until listed.
    run_id: Option<String>,
    files: Option<Result<&'a [crate::captured::Captured], String>>,
    log_font: LogFont,
    launchable: bool,
    /// The pack as it compiles now: a local pack's, or the run's draft working copy's.
    preview: Option<&'a crate::preview::Preview>,
    /// `tasks` are the preview's, not the run's.
    previewing: bool,
    /// The run's tasks while the preview's are shown, for marking what the edit changed.
    run_tasks: &'a [TaskView],
    calls: &'a [crate::live::calls::LiveCall],
    node_log: Option<&'a crate::live::calls::NodeLog>,
}

impl<'a> Pane<'a> {
    /// Show the compiled pack's tasks when they are picked, or when there is no run to show.
    fn previewed(mut self, source: Option<crate::GraphSource>) -> Pane<'a> {
        let Some(compiled) = self.preview.map(|p| p.fold.tasks.as_slice()) else {
            return self;
        };
        if crate::GraphSource::previews(source, !self.tasks.is_empty(), !compiled.is_empty()) {
            self.run_tasks = std::mem::replace(&mut self.tasks, compiled);
            self.previewing = true;
        }
        self
    }

    /// What the agents did: the session transcript when the engine recorded one, otherwise the
    /// console's sampled progress lines.
    fn agent_lines(&self) -> &'a [LogLine] {
        if self.transcript.is_empty() {
            self.log
        } else {
            self.transcript
        }
    }
}

pub(crate) fn ansi_palette(dark: bool) -> [u32; 16] {
    if dark {
        log::ink::DARK
    } else {
        log::ink::LIGHT
    }
}

fn note(label: &str, p: &Paint) -> El {
    text(label.to_string())
        .font(p.k.ty.ui)
        .color(p.c.text_muted)
        .px(8.0)
        .py(8.0)
}

fn banner(message: &str, p: &Paint) -> El {
    let s = p.tone(Tone::Danger);
    let line = text(message.to_string())
        .font(p.k.ty.ui)
        .color(s.fg)
        .grow(1.0)
        .min_w(0.0)
        .shrink()
        .wrap_anywhere()
        .max_lines(4)
        .help(message.to_string());
    let copy = copy(message.to_string(), "banner-copy", p)
        .label("Copy")
        .build(p.k)
        .key("banner-copy");
    if p.skin.alert == Alert::Emergency {
        return art::alarm(
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(line)
                .child(copy),
        );
    }
    row()
        .key("banner")
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .radius(p.k.radius.lg)
        .fill(s.bg)
        .border(p.hair, s.border)
        .child(icon(&oc::WARNING, 14.0).color(s.icon))
        .child(line)
        .child(copy)
}
