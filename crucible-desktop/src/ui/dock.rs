//! The run workspace on screen: `crate::workspace`'s split tree in a [`Dock`], each group a tab
//! bar over its active pane. Tabs drag to another group's middle to join it, to one of its
//! edges to split it, or to the workspace's border to take a whole side of it.

use std::cell::RefCell;
use std::collections::HashMap;

use rune::{Color, El, Icon, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dock, DockDropPreview, DockDropTarget, IconButton,
    IconButtonVariant, Menu, MenuItem, Placement,
};
use rune_theme_opencode::icons as oc;

use crate::keymap::Command;
use crate::ui::detail::empty_run;
use crate::ui::sidebar::tube;
use crate::ui::{
    Paint, Pane, agent, compare, data, files, fx, graph, launch, log, pack, report, revisions,
    tasks, terminal, timeline, transcript,
};
use crate::workspace::{self, Group, GroupId, PaneKind};
use crate::{App, gfx};

const TAB_BAR: f32 = 36.0;
const GUTTER: f32 = 8.0;
const MIN_PANE: f32 = 120.0;

pub(crate) fn workspace(pane: &Pane, app: &App, p: &Paint, layer: &mut Vec<El>) -> El {
    let ws = app.workspace();
    let closable = ws.closed().count() + 1 < PaneKind::ALL.len();
    let solo: HashMap<PaneKind, GroupId> = ws
        .groups()
        .filter_map(|group| match group.tabs.as_slice() {
            [only] => Some((*only, group.id)),
            _ => None,
        })
        .collect();
    let layer = RefCell::new(layer);
    let zones = workspace::zones();
    let (c, radius, glow, bleed) = (p.c, p.k.radius.md, p.tune.glow, p.tune.glow_bleed);
    Dock::new(&ws.layout, |id| match ws.group(*id) {
        Some(group) => {
            let filling = ws.maximized() == Some(group.id);
            group_view(
                group,
                closable,
                filling,
                pane,
                app,
                p,
                &mut layer.borrow_mut(),
            )
        }
        None => el(),
    })
    .key("workspace")
    .pane_key(|id| id.key())
    .zones(zones)
    .min_pane_size(MIN_PANE)
    .divider_width(GUTTER)
    .handle_size(GUTTER)
    .divider_color(Color::TRANSPARENT)
    .active_divider_color(c.bg_accent.alpha(0.35))
    .preview_with(move |target: &DockDropTarget<GroupId>, k| {
        DockDropPreview::new(target.edge())
            .key("drop-preview")
            .fraction(zones.split_ratio_for(target))
            .fill(c.bg_accent.alpha(0.12))
            .border_color(c.bg_accent.alpha(0.7))
            .border_width(1.5)
            .radius(radius)
            .build(k)
            .child(fx(gfx::GLOW, gfx::data(c.bg_accent, glow), bleed).radius(radius))
    })
    .on_ratio_change(|app: &mut App, path, ratio| {
        app.arrange(|layout| layout.resize(&path, ratio));
        app.save_layout();
    })
    .on_divider_double_press(|app: &mut App, path| {
        app.arrange(|layout| layout.even(&path));
        app.save_layout();
    })
    .on_drop_with_source(
        move |kind: &PaneKind| solo.get(kind).copied(),
        |app: &mut App, kind: &PaneKind, target, _: &mut Tx| {
            app.arrange(|layout| layout.dock(*kind, &target));
            app.save_layout();
        },
    )
    .build(p.k)
}

/// Every pane in one menu: a pick shows it, opening it if it was closed. The checked ones are
/// on screen now.
pub(crate) fn tools(app: &App, p: &Paint, layer: &mut Vec<El>) -> El {
    let ws = app.workspace();
    let trigger = Button::new("Panes")
        .icon(&oc::DOT_GRID)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .on_press(|app: &mut App| app.panes_menu = !app.panes_menu)
        .build(p.k)
        .key("panes-menu-button");
    let mut menu = Menu::new("panes-menu")
        .trigger(trigger)
        .placement(Placement::BottomEnd)
        .min_width(200.0);
    for kind in PaneKind::ALL
        .into_iter()
        .filter(|kind| *kind != PaneKind::Agent || app.agent_available())
        .filter(|kind| *kind != PaneKind::Report || app.views_on())
    {
        let mut item = MenuItem::new(kind.label())
            .icon(glyph(kind))
            .checked(ws.showing(kind));
        if let Some(keys) = app.keymap.keys(Command::Show(kind)).first() {
            item = item.shortcut(keys.keycaps().join(""));
        }
        menu = menu.item(item.on_select(move |app: &mut App| {
            app.panes_menu = false;
            app.show_pane(kind);
        }));
    }
    menu.separator()
        .item(
            MenuItem::new("Reset layout")
                .disabled(app.layout.is_none())
                .on_select(|app: &mut App| {
                    app.panes_menu = false;
                    app.reset_layout();
                }),
        )
        .open(app.panes_menu)
        .on_close(|app: &mut App| app.panes_menu = false)
        .build(p.k, layer)
}

fn slug(kind: PaneKind) -> String {
    kind.label().to_ascii_lowercase()
}

pub(crate) fn glyph(kind: PaneKind) -> &'static Icon {
    match kind {
        PaneKind::Tasks => &oc::CHECKLIST,
        PaneKind::Timeline => &oc::STATUS,
        PaneKind::Graph => &oc::FILE_TREE,
        PaneKind::Data => &oc::CODE_LINES,
        PaneKind::Files => &oc::OUTLINE_WORKTREE,
        PaneKind::Transcript => &oc::BRAIN,
        PaneKind::Compare => &oc::OUTLINE_COPY,
        PaneKind::Pack => &oc::FOLDER,
        PaneKind::Launch => &oc::GLOBE,
        PaneKind::Log => &oc::CONSOLE,
        PaneKind::Agent => &oc::SPEECH_BUBBLE,
        PaneKind::History => &oc::OUTLINE_LIST_CHANGELOG,
        PaneKind::Report => &oc::FILE_DOCUMENT,
        PaneKind::Terminal => &oc::CONSOLE,
    }
}

fn group_view(
    group: &Group,
    closable: bool,
    filling: bool,
    pane: &Pane,
    app: &App,
    p: &Paint,
    layer: &mut Vec<El>,
) -> El {
    let id = group.id;
    let tab_bar = TAB_BAR * p.k.text_scale();
    let mut bar = row()
        .key("tabs")
        .w_full()
        .h(tab_bar)
        .px(5.0)
        .gap(2.0)
        .center_y()
        .fill(p.c.layer_01);
    let crowded = app.group_rects.get(&id).is_some_and(|rect| {
        let labelled: f32 = group
            .tabs
            .iter()
            .map(|kind| tab_width(*kind, closable, p))
            .sum();
        labelled + 2.0 * group.tabs.len() as f32 + 38.0 > rect[2]
    });
    for kind in &group.tabs {
        let active = *kind == group.active;
        bar = bar.child(tab(*kind, active, closable, crowded && !active, p));
    }
    let shown = group.active;
    bar = bar.child(el().grow(1.0)).child(
        IconButton::new(if filling { &oc::COLLAPSE } else { &oc::EXPAND })
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label(if filling {
                "Show every pane"
            } else {
                "Fill the workspace"
            })
            .on_press(move |app: &mut App| {
                app.arrange(|layout| layout.toggle_maximized(shown));
                app.save_layout();
            })
            .build(p.k)
            .key("maximize"),
    );

    col()
        .key("group")
        .w_full()
        .h_full()
        .min_h(0.0)
        .radius(p.k.radius.lg)
        .fill(p.c.bg_base)
        .border(
            p.hair,
            if app.pane_focus.is_some() && app.focused_pane() == group.active {
                p.c.text_accent
            } else {
                p.c.border_muted
            },
        )
        .clip_rounded(p.k.radius.lg)
        .on_layout_tx(move |app: &mut App, rect, tx: &mut Tx| {
            app.group_rects.insert(id, rect);
            tx.live_only();
        })
        .child(bar)
        .child(el().h(p.hair).w_full().fill(p.c.border_muted))
        .child(
            col()
                .key(format!("pane-{}", slug(group.active)))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .padding(10.0)
                .child(content(group.active, pane, app, p, layer)),
        )
}

fn content(kind: PaneKind, pane: &Pane, app: &App, p: &Paint, layer: &mut Vec<El>) -> El {
    match kind {
        PaneKind::Tasks => tasks::task_list(
            app,
            pane.tasks,
            pane.calls,
            pane.agent_lines(),
            pane.verdict == crate::model::Verdict::Running,
            empty_run(pane, p),
            p,
        ),
        PaneKind::Timeline => col()
            .key("crt-timeline")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(timeline::timeline_view(pane, p))
            .children(tube(app)),
        PaneKind::Graph => col()
            .key("crt-graph")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(graph::graph_view(pane, app, p))
            .children(tube(app)),
        PaneKind::Data => data::data_view(pane, app, p),
        PaneKind::Files => files::files_view(pane, app, p),
        PaneKind::Transcript => transcript::transcript_view(pane, app, p),
        PaneKind::Compare => compare::compare_view(pane, app, p),
        PaneKind::Pack => pack::pack_view(
            pane.pack.as_deref().map_err(String::as_str),
            pane.log_font,
            app,
            p,
        ),
        PaneKind::Launch if pane.launchable => col()
            .key("launch-local")
            .w_full()
            .grow(1.0)
            .center()
            .gap(6.0)
            .child(icon(&oc::GLOBE, 22.0).color(p.c.icon_faint))
            .child(
                text("Local packs have no launch record.")
                    .font(p.k.ty.ui)
                    .color(p.c.text_muted),
            ),
        PaneKind::Launch => launch::launch_view(pane.launch, p),
        PaneKind::Log => log::log_pane(pane, app, p),
        PaneKind::Agent => agent::panel(pane.log_font, app, p),
        PaneKind::History => revisions::history_view(app, p),
        PaneKind::Report => report::report_view(app, p, layer),
        PaneKind::Terminal => terminal::terminal_pane(pane, app, p),
    }
}

/// What a tab takes with its label and close button, near enough to tell when a bar overflows.
fn tab_width(kind: PaneKind, closable: bool, p: &Paint) -> f32 {
    let label = kind.label().len() as f32 * 7.6 * p.k.text_scale();
    9.0 + 14.0 + 6.0 + label + if closable { 6.0 + 18.0 + 3.0 } else { 9.0 }
}

/// A tab; `folded` draws it as its icon alone, for a bar too narrow for every label.
fn tab(kind: PaneKind, active: bool, closable: bool, folded: bool, p: &Paint) -> El {
    let mut t = row()
        .key(format!("tab-{}", slug(kind)))
        .role("tab")
        .label(kind.label())
        .checked(active)
        .h(26.0 * p.k.text_scale())
        .pl(9.0)
        .pr(if closable && !folded { 3.0 } else { 9.0 })
        .gap(6.0)
        .center_y()
        .radius(p.k.radius.md)
        .fill(if active {
            p.c.layer_03
        } else {
            Color::TRANSPARENT
        })
        .hover(p.c.hover)
        .hover_group()
        .cursor(rune::Cursor::Pointer)
        .on_press(move |app: &mut App| app.show_pane(kind))
        .on_double_press(move |app: &mut App| {
            app.arrange(|layout| layout.toggle_maximized(kind));
            app.save_layout();
        })
        .drag_payload(kind)
        .drag_preview(ghost(kind, p))
        .child(icon(glyph(kind), 14.0).color(if active {
            p.c.icon_base
        } else {
            p.c.icon_muted
        }));
    if folded {
        return t.help(kind.label());
    }
    t = t.child(text(kind.label()).font(p.k.ty.ui_medium).color(if active {
        p.c.text_base
    } else {
        p.c.text_muted
    }));
    if closable {
        let close = row()
            .key("close")
            .role("button")
            .label(format!("Close {}", kind.label()))
            .size(18.0, 18.0)
            .center()
            .radius(p.k.radius.sm)
            .hover(p.c.hover)
            .on_press(move |app: &mut App| {
                app.arrange(|layout| layout.close(kind));
                app.save_layout();
            })
            .child(icon(&oc::XMARK_SMALL, 14.0).color(p.c.icon_faint));
        t = t.child(if active {
            close
        } else {
            close.group_opacity(0.0, 1.0)
        });
    }
    t
}

fn ghost(kind: PaneKind, p: &Paint) -> impl Fn(&App) -> El + 'static {
    let chip = row()
        .key("tab-ghost")
        .h(28.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .radius(p.k.radius.md)
        .fill(p.c.layer_03)
        .border(p.hair, p.c.border_base)
        .child(icon(glyph(kind), 14.0).color(p.c.icon_base))
        .child(
            text(kind.label())
                .font(p.k.ty.ui_medium)
                .color(p.c.text_base),
        );
    let chip = p.k.elevate(chip, &p.k.elevation.floating);
    move |_| chip.clone()
}
