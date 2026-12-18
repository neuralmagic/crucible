//! The sidebar: the brand, the pages, search and filters, and the playbooks or packs.

use crate::history::Place;
use crate::ui::navigation::ViewLink;

use crate::filter::{Filters, LandedFilter, OriginFilter, OwnerFilter};
use crate::ignition::Spark;
use crate::live::{LaunchStatus, LiveDraft, LivePlaybook, LiveView, Row};
use crate::model::{PackView, Verdict};
use crate::net::Down;
use crate::ui::account::account;
use crate::ui::skin::Brand;
use crate::ui::skin::evangelion::art;
use crate::ui::{Paint, TITLE_BAND, Tone, fx, live_mark, note, rule};
use crate::{App, Backend, Selection, gfx};
use rune::{Color, El, Icon, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::RowStatus;
use rune_kit::{
    Button, ButtonVariant, IconButton, IconButtonVariant, Loader, SegmentedControl, SidebarRow,
    TextInput,
};
use rune_theme_opencode::icons as oc;

const SIDEBAR_PAD: f32 = 12.0;
const ROW: f32 = 40.0;
/// The width of a sidebar filter's label beside its control.
const FILTER_LABEL: f32 = 40.0;
const FILTER_TOGGLE: f32 = 28.0;

const BRAND: TextStyle = TextStyle::new(15.0, 640.0).lh(20.0);

/// The crucible, molten. A click sloshes it, and so does moving the window.
fn logo(app: &App, p: &Paint) -> El {
    if cfg!(feature = "hot") {
        return el()
            .size(18.0, 18.0)
            .radius(5.0)
            .fill(p.c.bg_accent)
            .center()
            .child(icon(&oc::BRANCH, 12.0).color(Color::WHITE));
    }
    el().key("logo")
        .size(38.0, 38.0)
        .role("button")
        .label("Crucible")
        .focusable(true)
        .on_press(|app: &mut App| {
            let candidates = match app.backend {
                Backend::Controller => app
                    .visible_playbooks()
                    .iter()
                    .map(|book| (book.id.clone(), book.verdict() == Verdict::Running))
                    .collect::<Vec<_>>(),
                Backend::Local => app
                    .visible_packs()
                    .map(|pack| (pack.name.clone(), pack.verdict == Verdict::Running))
                    .collect(),
            };
            app.logo.click(&candidates);
        })
        .on_drawn_layout(|app: &mut App, [x, y, w, h]| {
            app.logo.source = [x + w * 0.72, y + h * 0.35]
        })
        .on_hover_change(|app: &mut App, on, _| {
            if on {
                app.logo.react(crate::logo::Reaction::Hover);
            }
        })
        .on_screen_layout(|app: &mut App, [x, y, _, _]| app.logo_screen = [x, y])
        .child(
            rune::effect(gfx::MOLTEN)
                .effect_data([
                    f32::from(app.logo.signal.revision),
                    if live_work(app) { 1.0 } else { 0.0 },
                    app.logo_screen[0],
                    app.logo_screen[1],
                ])
                .absolute(0.0, 0.0)
                .w_full()
                .h_full(),
        )
}

/// A CRT tube over its parent, when the setting is on.
pub(crate) fn tube(app: &App) -> Option<El> {
    app.settings.crt.then(|| {
        fx(
            gfx::CRT,
            [if live_work(app) { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0],
            0.0,
        )
        .effect_backdrop(true)
    })
}

/// Whether any listed run is still going, which keeps the brand tile moving.
fn live_work(app: &App) -> bool {
    match app.backend {
        Backend::Local => app
            .packs
            .iter()
            .any(|pack| pack.verdict == Verdict::Running),
        Backend::Controller => app
            .visible_playbooks()
            .iter()
            .any(|playbook| playbook.verdict() == Verdict::Running),
    }
}

pub(crate) fn sidebar(app: &App, p: &Paint, layer: &mut Vec<El>) -> El {
    let source = match app.backend {
        Backend::Controller => match &*app.remote.live {
            LiveView::Ready { endpoint, .. } => {
                format!("{} \u{b7} {endpoint}", app.remote.target.name)
            }
            LiveView::Loading => app.remote.target.name.clone(),
            LiveView::Unavailable(_) => format!("{} \u{b7} not connected", app.remote.target.name),
        },
        Backend::Local => app.repo.clone(),
    };

    let brand = row()
        .key("brand")
        .center_y()
        .gap(6.0)
        .child(logo(app, p))
        .children(match p.skin.brand {
            Brand::Plain => vec![
                text("Playbooks")
                    .font(p.display(BRAND))
                    .color(p.c.text_base),
            ],
            Brand::Shout => vec![
                text("Playbooks!")
                    .font(p.display(BRAND.italic()))
                    .color(p.fail),
            ],
            Brand::Nerv => art::kanji("坩堝", 16.0, p.fail, p)
                .into_iter()
                .chain([text("PLAYBOOKS").font(p.display(BRAND)).color(p.accent)])
                .collect(),
        });

    let band = row()
        .key("title-band")
        .w_full()
        .h(TITLE_BAND)
        .pl(if p.inset > 0.0 {
            p.inset + 10.0
        } else {
            SIDEBAR_PAD
        })
        .center_y()
        .window_drag()
        .child(brand);
    let mut head = col()
        .key("sidebar-head")
        .w_full()
        .px(SIDEBAR_PAD)
        .pb(10.0)
        .gap(8.0)
        .child(search(app, p));
    if let (
        Backend::Controller,
        LiveView::Ready {
            stale: Some(error), ..
        },
    ) = (app.backend, &*app.remote.live)
    {
        head = head.child(
            text(error.clone())
                .font(p.k.ty.caption())
                .color(p.c.warning.fg)
                .max_lines(2)
                .wrap(),
        );
    }
    if let Some(why) = &app.drop_failed {
        head = head.child(
            row()
                .key("drop-failed")
                .w_full()
                .gap(6.0)
                .child(
                    text(why.clone())
                        .font(p.k.ty.caption())
                        .color(p.fail)
                        .max_lines(3)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    IconButton::new(&rune_kit::glyphs::CLOSE)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Dismiss")
                        .on_press(|app: &mut App| app.drop_failed = None)
                        .build(p.k)
                        .key("drop-failed-dismiss"),
                ),
        );
    }
    if app.backend == Backend::Controller {
        head = head.children(active_filters(app, p));
        if app.filters_open {
            head = head.child(filters(app, p));
        }
    }

    col()
        .key("sidebar")
        .on_drawn_layout(|app: &mut App, [x, y, _, _]| app.logo.origin = [x, y])
        .w(p.tune.sidebar)
        .h_full()
        .min_h(0.0)
        .fill(p.c.page)
        .child(band)
        .children((app.backend == Backend::Controller).then(|| {
            SidebarRow::new("Playbook library")
                .icon(&oc::GRID_PLUS)
                .selected(app.page == crate::Page::Playbooks)
                .on_select(|app: &mut App, tx: &mut Tx| {
                    tx.motion(crate::ui::motion::NAVIGATE);
                    app.cluster_spotlight.clear_transient();
                    app.toggle_page(crate::Page::Playbooks);
                })
                .build(p.k)
                .key("nav-playbooks")
                .view_link(Place::page(crate::Page::Playbooks))
                .children(crate::ui::motion::navigation_mark(
                    app.page == crate::Page::Playbooks,
                    p,
                ))
                .mx(8.0)
                .mb(12.0)
        }))
        .child(head)
        .child(match p.skin.brand {
            Brand::Plain | Brand::Shout => rule("sidebar-head-rule", false, p),
            Brand::Nerv => art::band("sidebar-head-rule", 8.0),
        })
        .child(pack_list(app, p))
        .children((app.backend == Backend::Controller).then(|| pages_nav(app, p)))
        .child(rule("sidebar-foot-rule", false, p))
        .children(app.act_as_refused.as_ref().map(|why| {
            text(why.clone())
                .key("act-as-refused")
                .role("status")
                .font(p.k.ty.small)
                .color(p.fail)
                .wrap()
                .px(12.0)
                .pt(8.0)
        }))
        .children(crate::ui::about::update_notice(app, p))
        .child(account(app, source, p, layer))
        .children(
            app.logo
                .spill()
                .filter(|_| !p.reduced_motion)
                .map(|flight| spill(&flight, app.logo.origin)),
        )
}

/// The controller's pages, under the playbooks. Setup pages are behind the gear.
fn pages_nav(app: &App, p: &Paint) -> El {
    let row_ = |key: &str, title: &str, glyph: &'static Icon, on: bool, badge: usize| {
        let mut entry = SidebarRow::new(title)
            .icon(glyph)
            .height(28.0 * p.k.text_scale())
            .selected(on);
        if badge > 0 {
            entry = entry.badge(badge.to_string());
        }
        (entry, format!("nav-{key}"))
    };
    let group = |group: crate::Group, glyph: &'static Icon, badge: usize| {
        let on = app.page.group() == Some(group);
        let destination =
            if group == crate::Group::Inbox && app.waiting() == 0 && app.approvals_waiting() > 0 {
                crate::Page::Approvals
            } else {
                app.tabs(group)
                    .first()
                    .copied()
                    .unwrap_or(crate::Page::Runs)
            };
        let (entry, key) = row_(group.id(), group.title(), glyph, on, badge);
        entry
            .on_select(move |app: &mut App, tx: &mut Tx| {
                tx.motion(crate::ui::motion::NAVIGATE);
                app.cluster_spotlight.clear_transient();
                app.toggle_group(group);
            })
            .build(p.k)
            .key(key)
            .view_link(Place::page(destination))
            .children(crate::ui::motion::navigation_mark(on, p))
    };
    let page = |page: crate::Page, glyph: &'static Icon| {
        let (entry, key) = row_(page.id(), page.title(), glyph, app.page == page, 0);
        entry
            .on_select(move |app: &mut App, tx: &mut Tx| {
                tx.motion(crate::ui::motion::NAVIGATE);
                app.cluster_spotlight.clear_transient();
                app.toggle_page(page);
            })
            .build(p.k)
            .key(key)
            .view_link(Place::page(page))
            .children(crate::ui::motion::navigation_mark(app.page == page, p))
    };
    col()
        .key("pages-nav")
        .w_full()
        .px(8.0)
        .pb(6.0)
        .gap(2.0)
        .child(rule("pages-nav-rule", false, p).mb(6.0))
        .child(group(
            crate::Group::Inbox,
            &oc::CIRCLE_CHECK,
            app.waiting() + app.approvals_waiting(),
        ))
        .child(page(crate::Page::Triggers, &oc::STATUS))
        .child(page(crate::Page::Blueprints, &oc::GRID_PLUS))
        .child(page(crate::Page::Clusters, &oc::DOT_GRID))
        .child(group(crate::Group::Activity, &oc::CHECKLIST, 0))
}

fn search(app: &App, p: &Paint) -> El {
    let placeholder = match app.backend {
        Backend::Controller => "Filter playbooks",
        Backend::Local => "Filter packs",
    };
    let filterable = app.backend == Backend::Controller;
    let toggle = if filterable { FILTER_TOGGLE + 6.0 } else { 0.0 };
    let mut input = TextInput::new(&app.playbook_search)
        .placeholder(placeholder)
        .leading_icon(&oc::MAGNIFYING_GLASS)
        .width(Some(p.tune.sidebar - 2.0 * SIDEBAR_PAD - toggle))
        .on_edit(|app: &mut App| &mut app.playbook_search);
    if !app.playbook_search.text.is_empty() {
        input = input.clear_button();
    }
    row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(input.build(p.k).key("playbook-search"))
        .children(filterable.then(|| {
            let set = app.filters();
            let active = set.owner != OwnerFilter::All
                || set.origin != OriginFilter::All
                || set.landed != LandedFilter::Any;
            IconButton::new(&oc::SLIDERS)
                .variant(if app.filters_open || active {
                    IconButtonVariant::Neutral
                } else {
                    IconButtonVariant::GhostMuted
                })
                .label("Filters")
                .help("Filters")
                .on_press(|app: &mut App| app.filters_open = !app.filters_open)
                .build(p.k)
                .key("filters-toggle")
        }))
}

/// The switches that narrow the list, each a button that turns it off.
fn active_filters(app: &App, p: &Paint) -> Option<El> {
    let set = app.filters();
    let chip = |label: &'static str, cleared: Filters| {
        Button::new(label)
            .variant(ButtonVariant::Outline)
            .icon(&oc::XMARK_SMALL)
            .on_press(move |app: &mut App| app.set_filters(cleared))
            .build(p.k)
            .radius(p.pill())
            .key(format!("filter-on-{}", slug(label)))
    };
    let stored = app.settings.filters;
    let chips: Vec<El> = [
        (set.owner != OwnerFilter::All).then(|| {
            chip(
                set.owner.label(),
                Filters {
                    owner: OwnerFilter::All,
                    ..stored
                },
            )
        }),
        (set.origin != OriginFilter::All).then(|| {
            chip(
                set.origin.label(),
                Filters {
                    origin: OriginFilter::All,
                    ..stored
                },
            )
        }),
        (set.landed != LandedFilter::Any).then(|| {
            chip(
                set.landed.label(),
                Filters {
                    landed: LandedFilter::Any,
                    ..stored
                },
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!chips.is_empty()).then(|| {
        row()
            .key("filters-on")
            .w_full()
            .gap(6.0)
            .flex_wrap()
            .children(chips)
    })
}

fn filters(app: &App, p: &Paint) -> El {
    let stored = app.settings.filters;
    col()
        .key("filters")
        .w_full()
        .gap(6.0)
        .children(app.user().is_some().then(|| {
            filter_row(
                "Owner",
                &OwnerFilter::ALL.map(|choice| choice.label()),
                OwnerFilter::ALL
                    .iter()
                    .position(|choice| *choice == stored.owner),
                move |app: &mut App, i: usize, _: &mut Tx| {
                    app.set_filters(Filters {
                        owner: OwnerFilter::ALL[i],
                        ..stored
                    })
                },
                p,
            )
        }))
        .child(filter_row(
            "Origin",
            &OriginFilter::ALL.map(|choice| choice.label()),
            OriginFilter::ALL
                .iter()
                .position(|choice| *choice == stored.origin),
            move |app: &mut App, i: usize, _: &mut Tx| {
                app.set_filters(Filters {
                    origin: OriginFilter::ALL[i],
                    ..stored
                })
            },
            p,
        ))
        .child(filter_row(
            "Landed",
            &LandedFilter::ALL.map(|choice| choice.label()),
            LandedFilter::ALL
                .iter()
                .position(|choice| *choice == stored.landed),
            move |app: &mut App, i: usize, _: &mut Tx| {
                app.set_filters(Filters {
                    landed: LandedFilter::ALL[i],
                    ..stored
                })
            },
            p,
        ))
}

fn filter_row(
    label: &str,
    choices: &[&str],
    selected: Option<usize>,
    pick: impl Fn(&mut App, usize, &mut Tx) + Clone + 'static,
    p: &Paint,
) -> El {
    let label_w = FILTER_LABEL * p.k.text_scale();
    row()
        .key(format!("filter-{}", slug(label)))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text(label)
                .font(p.k.ty.small)
                .color(p.c.text_faint)
                .w(label_w),
        )
        .child(
            SegmentedControl::new(choices, selected)
                .label(label)
                .width(Some(
                    (p.tune.sidebar - 2.0 * SIDEBAR_PAD - label_w - 8.0).max(120.0),
                ))
                .on_pick(pick)
                .build(p.k),
        )
}

fn slug(label: &str) -> String {
    label.to_ascii_lowercase().replace(' ', "-")
}

fn pack_list(app: &App, p: &Paint) -> El {
    let mut list = col()
        .key("packs")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(1.0)
        .px(8.0)
        .py(8.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(10.0);

    match app.backend {
        Backend::Controller => match &*app.remote.live {
            LiveView::Ready { now, .. } => {
                let playbooks = app.visible_rows();
                if playbooks.is_empty() {
                    list = list.child(note(
                        if app.filtering() {
                            "No playbooks match."
                        } else {
                            "No playbooks registered."
                        },
                        p,
                    ));
                } else {
                    list = list.children(live_rows(app, &playbooks, *now, p));
                }
            }
            LiveView::Loading => {
                list = list.child(
                    row()
                        .gap(8.0)
                        .px(8.0)
                        .py(8.0)
                        .center_y()
                        .child(Loader::new().size(12.0).build(p.k))
                        .child(
                            text("Contacting the controller\u{2026}")
                                .font(p.k.ty.ui)
                                .color(p.c.text_muted),
                        ),
                )
            }
            LiveView::Unavailable(error) => list = list.child(unavailable(error, app, p)),
        },
        Backend::Local => {
            let packs: Vec<&PackView> = app.visible_packs().collect();
            if packs.is_empty() {
                list = list.child(note(
                    if app.filtering() {
                        "No packs match."
                    } else {
                        "No packs read."
                    },
                    p,
                ));
            }
            for pack in packs {
                list = list.child(pack_row(app, pack, p));
            }
        }
    }
    p.k.scroll_bar(list)
        .key("packs-pane")
        .on_drawn_layout(|app: &mut App, rect| app.logo.viewport = rect)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
}

fn unavailable(error: &Down, app: &App, p: &Paint) -> El {
    if let crate::profile::Readiness::Starting(what) = app.remote.target.readiness() {
        return row()
            .key("live-starting")
            .w_full()
            .gap(8.0)
            .padding(10.0)
            .center_y()
            .child(Loader::new().size(14.0).build(p.k))
            .child(
                text(format!("{what}\u{2026}"))
                    .font(p.k.ty.ui)
                    .color(p.c.text_muted)
                    .wrap(),
            );
    }
    let s = p.tone(Tone::Danger);
    let refused = matches!(error, Down::Refused(_));
    let action = if app.remote.signing_in {
        row()
            .gap(8.0)
            .center_y()
            .child(Loader::new().size(14.0).build(p.k))
            .child(
                text("Waiting for the browser\u{2026}")
                    .font(p.k.ty.ui)
                    .color(p.c.text_muted),
            )
            .child(el().grow(1.0))
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Ghost)
                    .control_size(rune_kit::ControlSize::Small)
                    .on_press(|app: &mut App| app.cancel_sign_in())
                    .build(p.k)
                    .key("sign-in-cancel"),
            )
    } else {
        row().child(
            Button::new("Sign in with browser")
                .variant(ButtonVariant::Submit)
                .on_press(|app: &mut App| app.sign_in())
                .build(p.k)
                .key("sign-in"),
        )
    };
    col()
        .key("live-error")
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .radius(p.k.radius.lg)
        .fill(s.bg)
        .border(p.hair, s.border)
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(icon(&oc::WARNING, 14.0).color(s.icon))
                .child(text("Not connected").font(p.k.ty.ui_medium).color(s.fg)),
        )
        .child(
            text(error.why().to_string())
                .font(p.mono(11.0, 400.0))
                .color(s.fg)
                .max_lines(4)
                .wrap(),
        )
        .child(
            text(format!(
                "{} \u{b7} {}",
                app.remote.target.name,
                app.remote.target.url()
            ))
            .font(p.mono(11.0, 400.0))
            .color(p.c.text_muted)
            .truncate(),
        )
        .children(refused.then_some(action))
        .children((!refused).then(|| {
            row().child(
                Button::new("Retry")
                    .variant(ButtonVariant::Neutral)
                    .control_size(rune_kit::ControlSize::Small)
                    .on_press(|app: &mut App| {
                        app.remote.live_client.reconnect();
                        app.remote.admin_client.reconnect();
                    })
                    .build(p.k)
                    .key("live-retry"),
            )
        }))
        .children(refused.then(|| {
            TextInput::new(&app.remote.key_paste)
                .placeholder("or paste a crk_ key")
                .secure()
                .width(Some(p.tune.sidebar - 2.0 * SIDEBAR_PAD - 20.0))
                .on_edit(|app: &mut App| &mut app.remote.key_paste)
                .on_submit(|app: &mut App, _: &mut Tx| app.save_pasted_key())
                .build(p.k)
                .key("sign-in-key")
        }))
        .children(
            app.remote
                .sign_in_error
                .as_ref()
                .map(|why| text(why.clone()).font(p.k.ty.small).color(s.fg).wrap()),
        )
}

fn row_meta(playbook: &LivePlaybook) -> String {
    let origin = if playbook.origin.is_empty() {
        "launch"
    } else {
        playbook.origin.as_str()
    };
    match playbook.status {
        LaunchStatus::Done => origin.to_string(),
        _ => format!("{} \u{b7} {origin}", playbook.status),
    }
}

pub(crate) fn age(landed: i64, now: i64) -> String {
    let secs = now.saturating_sub(landed);
    match secs {
        s if s < 60 => "now".to_string(),
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

/// The status slot of a sidebar row: a ringed dot while running, a filled dot for a verdict, an
/// empty ring for a pack that never ran.
fn verdict_status(verdict: Verdict, p: &Paint) -> RowStatus {
    match verdict {
        Verdict::Running => RowStatus::Other(live_mark(p, 9.0)),
        Verdict::NotRun | Verdict::Unfinished => {
            RowStatus::Other(el().size(7.0, 7.0).radius(3.5).border(1.0, p.c.text_faint))
        }
        verdict => RowStatus::Other(
            el().size(7.0, 7.0)
                .radius(3.5)
                .fill(verdict_color(verdict, p)),
        ),
    }
}

/// The flare around a run a launch just started: an ember ring and glow that spring out from its
/// status mark and fade.
fn ignited(mark: El, spark: Spark, ember: Color) -> El {
    let spent = spark == Spark::Spent;
    let burn = rune::Spring::new(crate::ignition::BURN as f32, 0.0);
    let flare = |key: &str, grown: f32, lit: f32| {
        let side = if spent { IGNITION * grown } else { IGNITION };
        let at = (IGNITION - side) / 2.0;
        el().key(key)
            .absolute(at, at)
            .size(side, side)
            .radius(side / 2.0)
            .opacity(if spent { 0.0 } else { lit })
            .motion(burn)
            .opacity_motion(burn)
            .motion_intent(rune::MotionIntent::PULSE)
            .a11y_hidden()
    };
    row()
        .size(IGNITION, IGNITION)
        .center()
        .child(flare("ignition-glow", 2.2, 0.45).fill(ember))
        .child(flare("ignition-ring", 3.4, 0.9).border(1.5, ember))
        .child(mark)
}

/// The side of the status slot the flare starts from.
const IGNITION: f32 = 12.0;

fn live_rows(app: &App, rows: &[Row], now: i64, p: &Paint) -> Vec<El> {
    let current = app.selected_playbook();
    rows.iter()
        .map(|row| {
            let playbook = match row {
                Row::Launch(playbook) => playbook,
                Row::Draft(draft) => return draft_row(draft, current, now, p),
            };
            let id = playbook.id.clone();
            let status = match (
                verdict_status(playbook.verdict(), p),
                app.ignition.spark(&playbook.id),
            ) {
                (RowStatus::Other(mark), Some(spark)) => {
                    RowStatus::Other(ignited(mark, spark, p.live))
                }
                (status, _) => status,
            };
            let mut item = SidebarRow::new(playbook.id.clone())
                .subtitle(row_meta(playbook))
                .height(ROW * p.k.text_scale())
                .status(lava_status(status, &playbook.id, app, p))
                .selected(current == Some(playbook.id.as_str()))
                .on_select(move |app: &mut App, _: &mut Tx| app.select(Selection::playbook(&id)));
            if playbook.landed > 0 {
                item = item.detail(age(playbook.landed, now));
            }
            let tip = format!(
                "{}\n{} \u{b7} {}",
                playbook.key,
                crate::ui::detail::runs_note(playbook.runs),
                playbook.landed_at
            );
            item.build(p.k)
                .help(tip)
                .key(format!("live-{}", playbook.id))
                .view_link(Place::selection(Selection::playbook(&playbook.id)))
        })
        .collect()
}

pub(crate) fn draft_meta(draft: &LiveDraft) -> String {
    if draft.compiles {
        format!("draft \u{b7} v{}", draft.version)
    } else {
        format!("draft \u{b7} v{} \u{b7} does not compile", draft.version)
    }
}

fn draft_row(draft: &LiveDraft, current: Option<&str>, now: i64, p: &Paint) -> El {
    let id = draft.id.clone();
    let mut item = SidebarRow::new(draft.id.clone())
        .subtitle(draft_meta(draft))
        .height(ROW * p.k.text_scale())
        .status(verdict_status(Verdict::NotRun, p))
        .selected(current == Some(draft.id.as_str()))
        .on_select(move |app: &mut App, _: &mut Tx| app.select(Selection::playbook(&id)));
    if draft.saved > 0 {
        item = item.detail(age(draft.saved, now));
    }
    item.build(p.k)
        .key(format!("draft-{}", draft.id))
        .view_link(Place::selection(Selection::playbook(&draft.id)))
}

fn pack_row(app: &App, pack: &PackView, p: &Paint) -> El {
    let selected = app.selection == Some(Selection::Local(pack.name.clone()));
    let name = pack.name.clone();
    let subtitle = match pack.tasks.len() {
        0 => pack.verdict.label().to_string(),
        1 => format!("{} · 1 task", pack.verdict.label()),
        n => format!("{} · {n} tasks", pack.verdict.label()),
    };
    SidebarRow::new(pack.name.clone())
        .subtitle(subtitle)
        .height(ROW * p.k.text_scale())
        .status(lava_status(
            verdict_status(pack.verdict, p),
            &pack.name,
            app,
            p,
        ))
        .selected(selected)
        .on_select(move |app: &mut App, _: &mut Tx| app.select(Selection::Local(name.clone())))
        .build(p.k)
        .key(format!("pack-{}", pack.name))
        .view_link(Place::selection(Selection::Local(pack.name.clone())))
}

fn lava_status(status: RowStatus, key: &str, app: &App, p: &Paint) -> RowStatus {
    let RowStatus::Other(mark) = status else {
        return status;
    };
    let target = key.to_string();
    RowStatus::Other(
        row()
            .size(IGNITION, IGNITION)
            .center()
            .on_drawn_layout(move |app: &mut App, rect| {
                app.logo.icons.insert(target.clone(), rect);
            })
            .child(mark)
            .children(
                app.logo
                    .fire(key)
                    .map(|fire| burning_icon(&fire, p.reduced_motion)),
            ),
    )
}

fn spill(flight: &crate::logo::Spill, origin: [f32; 2]) -> El {
    el().key("lava-spill")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .clip_soft(0.0)
        .a11y_hidden()
        .children((0u16..flight.kind.drops()).filter_map(|i| {
            let [x, y] = flight.drop(f32::from(i) * 0.035)?;
            let side = if i == 0 { 9.0 } else { 5.0 } * flight.kind.strength();
            Some(
                el().key(format!("lava-drop-{i}"))
                    .absolute(x - origin[0] - side / 2.0, y - origin[1] - side / 2.0)
                    .size(side, side)
                    .fill(crate::ui::theme::hex("#F46A18"))
                    .child(
                        el().absolute(1.0, 1.0)
                            .size(side - 2.0, side - 2.0)
                            .fill(crate::ui::theme::hex("#FFE680")),
                    ),
            )
        }))
}

fn burning_icon(fire: &crate::logo::Fire, reduced: bool) -> El {
    let age = fire.age;
    let strength = fire.kind.strength();
    let fade = ((fire.kind.duration() - fire.kind.flight() - age) / 1.1).clamp(0.0, 1.0);
    let heat = crate::ui::theme::hex("#FF791F");
    let mut fire = el()
        .key("lava-icon-fire")
        .absolute(0.0, 0.0)
        .size(IGNITION, IGNITION)
        .opacity(fade)
        .a11y_hidden()
        .child(
            el().absolute(-10.0, -10.0)
                .size(32.0, 32.0)
                .radius(16.0)
                .fill(heat)
                .opacity(0.22),
        )
        .child(
            el().absolute(-1.0, -1.0)
                .size(14.0, 14.0)
                .radius(7.0)
                .border(2.0, heat),
        );
    if reduced {
        return fire;
    }
    let flare = (1.0 - age / 0.3).max(0.0);
    fire = fire.child(
        el().absolute(-8.0 - age.min(0.3) * 30.0, -8.0 - age.min(0.3) * 30.0)
            .size(28.0 + age.min(0.3) * 60.0, 28.0 + age.min(0.3) * 60.0)
            .radius(30.0)
            .border(2.0, crate::ui::theme::hex("#FFF3B0"))
            .opacity(flare),
    );
    fire.children((0u16..7).map(|i| {
        let phase = age * 11.0 + f32::from(i) * 2.3;
        let height = (10.0 + (phase.sin() + 1.0) * 4.0 + if i == 3 { 8.0 } else { 0.0 }) * strength;
        let x = f32::from(i) * 3.0 - 4.0;
        el().key(format!("icon-flame-{i}"))
            .absolute(x, 9.0 - height)
            .size(3.0, height)
            .fill(heat)
            .child(
                el().absolute(0.0, height * 0.45)
                    .size(3.0, height * 0.55)
                    .fill(crate::ui::theme::hex("#FFD85A")),
            )
    }))
    .child(
        el().absolute(2.0, 3.0)
            .size(8.0, 7.0)
            .fill(crate::ui::theme::hex("#FFF3B0")),
    )
}

pub(crate) fn verdict_color(verdict: Verdict, p: &Paint) -> Color {
    match verdict {
        Verdict::Valid => p.pass,
        Verdict::Invalid | Verdict::Error => p.fail,
        Verdict::Running => p.live,
        Verdict::Cancelled => p.c.text_muted,
        Verdict::Unfinished | Verdict::NotRun => p.c.text_faint,
    }
}

pub(crate) fn verdict_icon(verdict: Verdict) -> Option<&'static Icon> {
    match verdict {
        Verdict::Valid => Some(&oc::CIRCLE_CHECK),
        Verdict::Invalid | Verdict::Error => Some(&oc::CIRCLE_X),
        Verdict::Cancelled => Some(&oc::CIRCLE_BAN_SIGN),
        Verdict::Running => Some(&oc::STATUS),
        Verdict::Unfinished | Verdict::NotRun => None,
    }
}

#[cfg(test)]
mod tests {
    use rune::{Color, Cx, El, Env, Runtime, el};
    use rune_kit::shell::{RowStatus, SidebarRow};

    use crate::ignition::Spark;
    use crate::ui::sidebar::{IGNITION, ignited};

    fn row(spark: &Spark, _: &mut Cx<Spark>) -> El {
        let mark = el().size(7.0, 7.0).radius(3.5).fill(Color::WHITE);
        SidebarRow::new("triage")
            .status(RowStatus::Other(ignited(mark, *spark, Color::WHITE)))
            .build(&rune_kit::Kit::neutral(true))
            .key("row")
    }

    #[test]
    fn a_spent_flare_spreads_past_its_status_mark_and_fades() {
        let mut rt = Runtime::new(Spark::Lit, row, (320.0, 80.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let find = |rt: &Runtime<Spark>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("no {key}"))
        };
        let lit = find(&rt, "ignition-ring");
        assert_eq!(lit.rect[2], IGNITION);
        assert!(lit.opacity > 0.8);

        rt.state = Spark::Spent;
        rt.invalidate();
        for _ in 0..240 {
            rt.frame(1.0 / 60.0);
        }
        let spent = find(&rt, "ignition-ring");
        assert!(spent.rect[2] > IGNITION * 3.0, "grown: {:?}", spent.rect);
        assert!(
            spent.visible[2] > IGNITION * 2.0,
            "not clipped to the slot: {:?}",
            spent.visible
        );
        assert!(spent.opacity < 0.05, "faded: {}", spent.opacity);
    }
}
