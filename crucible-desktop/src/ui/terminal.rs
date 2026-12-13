//! Live terminal pane powered by `libghostty-vt` (`crate::terminal`), attached to the active
//! controller run's `/api/runs/{run_id}/attach` WebSocket.

use rune::{Color, Drag, El, Family, Phase, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant};
use rune_theme_opencode::icons as oc;

use crate::App;
use crate::terminal::{
    CellSelection, MouseButton, MouseGeometry, MousePhase, TerminalRow, TerminalStatus, VtTheme,
    is_copy_shortcut,
};
use crate::ui::{Paint, Pane, SECTION, TITLE_BAND};

const CELL_W: f32 = 7.2;
const CELL_H: f32 = 16.0;

pub(crate) fn terminal_fullscreen(pane: &Pane, app: &App, p: &Paint) -> El {
    let active_run = app.active_run_id();
    let attached = app.terminal.as_ref();
    let (status_label, status_color) = status_badge(attached, p);

    let mut bar = row()
        .key("terminal-fullscreen-bar")
        .w_full()
        .h(TITLE_BAND)
        .px(20.0)
        .gap(10.0)
        .center_y()
        .window_drag()
        .child(crate::ui::navigation::controls(app, p))
        .fill(p.c.layer_01)
        .child(icon(&oc::CONSOLE, 14.0).color(status_color))
        .child(
            text(pane.title.clone())
                .font(p.display(SECTION))
                .color(p.c.text_base),
        )
        .child(text(status_label).font(p.k.ty.ui).color(status_color));

    if let Some(run_id) = attached
        .map(|t| t.run_id().to_string())
        .or_else(|| active_run.clone())
    {
        bar = bar.child(
            text(run_id)
                .font(p.mono(11.0, 400.0))
                .color(p.c.text_muted)
                .grow(1.0),
        );
    } else {
        bar = bar.child(el().grow(1.0));
    }

    if app.rex_available && (attached.is_some() || active_run.is_some()) {
        bar = bar.child(
            IconButton::new(&oc::ARROW_UP_RIGHT)
                .variant(IconButtonVariant::GhostMuted)
                .label("Open in Rex")
                .help("Open in Rex")
                .on_press(|app: &mut App| app.open_active_run_in_rex())
                .build(p.k)
                .key("terminal-open-rex"),
        );
    }

    bar = bar
        .child(
            IconButton::new(&oc::COLLAPSE)
                .variant(IconButtonVariant::GhostMuted)
                .label("Shrink to panes")
                .help("Shrink to panes")
                .on_press(|app: &mut App| app.set_terminal_expanded(false))
                .build(p.k)
                .key("terminal-shrink"),
        )
        .child(
            IconButton::new(&rune_kit::glyphs::CLOSE)
                .variant(IconButtonVariant::GhostMuted)
                .label("Detach")
                .help("Detach")
                .on_press(|app: &mut App| app.detach_terminal())
                .build(p.k)
                .key("terminal-detach"),
        );

    let body = match attached {
        Some(session) => viewport(
            session.frame(),
            session.selection(),
            pane.log_font.family(),
            false,
            p,
        ),
        None => empty_state(active_run.as_deref(), app.terminal_error.as_deref(), p),
    };

    col()
        .key("detail")
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .child(bar)
        .child(body)
}

fn status_badge(
    attached: Option<&crate::terminal::TerminalSession>,
    p: &Paint,
) -> (&'static str, Color) {
    match attached.map(|t| t.status()) {
        Some(TerminalStatus::Connected) => ("Connected", p.pass),
        Some(TerminalStatus::Connecting) => ("Connecting…", p.live),
        Some(TerminalStatus::Closed(_)) => ("Detached", p.c.text_muted),
        None => ("Not attached", p.c.text_muted),
    }
}

pub(crate) fn terminal_pane(pane: &Pane, app: &App, p: &Paint) -> El {
    let active_run = app.active_run_id();
    let attached = app.terminal.as_ref();
    let attached_same = attached
        .zip(active_run.as_deref())
        .is_some_and(|(term, run_id)| term.run_id() == run_id);

    let (status_label, status_color) = status_badge(attached, p);

    let mut bar = row()
        .key("terminal-bar")
        .w_full()
        .h(34.0 * p.k.text_scale())
        .px(10.0)
        .gap(8.0)
        .center_y()
        .fill(p.c.layer_01)
        .child(icon(&oc::CONSOLE, 13.0).color(status_color))
        .child(text(status_label).font(p.k.ty.ui).color(status_color));

    if let Some(run_id) = attached
        .map(|t| t.run_id().to_string())
        .or_else(|| active_run.clone())
    {
        bar = bar.child(
            text(run_id)
                .font(p.mono(11.0, 400.0))
                .color(p.c.text_muted)
                .grow(1.0),
        );
    } else {
        bar = bar.child(el().grow(1.0));
    }

    if app.rex_available && (attached.is_some() || active_run.is_some()) {
        bar = bar.child(
            IconButton::new(&oc::ARROW_UP_RIGHT)
                .variant(IconButtonVariant::GhostMuted)
                .label("Open in Rex")
                .help("Open in Rex")
                .on_press(|app: &mut App| app.open_active_run_in_rex())
                .build(p.k)
                .key("terminal-open-rex"),
        );
    }

    if attached.is_some() {
        bar = bar
            .child(
                IconButton::new(&oc::EXPAND)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Expand")
                    .help("Expand")
                    .on_press(|app: &mut App| app.set_terminal_expanded(true))
                    .build(p.k)
                    .key("terminal-expand"),
            )
            .child(
                IconButton::new(&rune_kit::glyphs::CLOSE)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Detach")
                    .help("Detach")
                    .on_press(|app: &mut App| app.detach_terminal())
                    .build(p.k)
                    .key("terminal-detach"),
            );
    }
    if active_run.is_some() && !attached_same {
        bar = bar.child(
            Button::new("Attach")
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Small)
                .on_press(|app: &mut App| app.attach_active_run())
                .build(p.k)
                .key("terminal-attach"),
        );
    }

    let body = match attached {
        Some(session) => viewport(
            session.frame(),
            session.selection(),
            pane.log_font.family(),
            true,
            p,
        ),
        None => empty_state(active_run.as_deref(), app.terminal_error.as_deref(), p),
    };

    col()
        .key("terminal-pane")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(bar)
        .child(body)
}

fn empty_state(active_run: Option<&str>, error: Option<&str>, p: &Paint) -> El {
    let mut box_el = col()
        .key("terminal-empty")
        .w_full()
        .grow(1.0)
        .center()
        .gap(8.0)
        .child(icon(&oc::CONSOLE, 24.0).color(p.c.icon_faint));

    if let Some(err) = error {
        box_el = box_el.child(text(err).font(p.k.ty.ui).color(p.fail));
    } else if let Some(run_id) = active_run {
        box_el = box_el
            .child(
                text(format!("Ready to attach to {run_id}"))
                    .font(p.k.ty.ui)
                    .color(p.c.text_muted),
            )
            .child(
                Button::new("Attach live terminal")
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Small)
                    .on_press(|app: &mut App| app.attach_active_run())
                    .build(p.k)
                    .key("terminal-attach-empty"),
            );
    } else {
        box_el = box_el.child(
            text("Select a running controller run to attach via libghostty-vt.")
                .font(p.k.ty.ui)
                .color(p.c.text_muted),
        );
    }
    box_el
}

fn srgb_u8(rgb: [u8; 3]) -> Color {
    let to_linear = |v: u8| {
        let s = f32::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    Color {
        r: to_linear(rgb[0]),
        g: to_linear(rgb[1]),
        b: to_linear(rgb[2]),
        a: 1.0,
    }
}

pub(crate) fn color_to_srgb_u8(c: Color) -> [u8; 3] {
    let to_srgb = |v: f32| {
        let clamped = v.clamp(0.0, 1.0);
        let s = if clamped <= 0.003_130_8 {
            clamped * 12.92
        } else {
            1.055 * clamped.powf(1.0 / 2.4) - 0.055
        };
        (s.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    [to_srgb(c.r), to_srgb(c.g), to_srgb(c.b)]
}

fn vt_theme(p: &Paint, bg: Color) -> VtTheme {
    VtTheme {
        dark: p.dark,
        fg: color_to_srgb_u8(p.c.text_base),
        bg: color_to_srgb_u8(bg),
    }
}

fn cell_at(x: f32, y: f32, pad_x: f32, pad_y: f32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    let col = (((x - pad_x).max(0.0) / CELL_W).floor() as u16).min(max_cols.saturating_sub(1));
    let row = (((y - pad_y).max(0.0) / CELL_H).floor() as u16).min(max_rows.saturating_sub(1));
    (col, row)
}

fn viewport(
    frame: &crate::terminal::TerminalFrame,
    selection: Option<CellSelection>,
    font_family: Family,
    rounded: bool,
    p: &Paint,
) -> El {
    let base_style = p.sized(TextStyle::new(12.0, 400.0).lh(CELL_H).family(font_family));
    let bold_style = p.sized(TextStyle::new(12.0, 650.0).lh(CELL_H).family(font_family));
    let bg_default = if rounded { p.c.layer_01 } else { p.c.bg_base };
    let fg_default = p.c.text_base;
    let sel_bg = p.k.selection();
    let theme = vt_theme(p, bg_default);
    let (pad_x, pad_y, radius) = if rounded {
        (8.0, 6.0, p.k.radius.md)
    } else {
        (14.0, 10.0, 0.0)
    };

    let mut screen = col()
        .key("terminal-viewport")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(pad_x)
        .py(pad_y)
        .clip_rounded(radius)
        .fill(bg_default)
        .focusable(true)
        .focus_ring(1.5, 0.0, p.c.border_focus)
        .on_drag(move |app: &mut App, drag: &mut Drag, tx: &mut Tx| {
            if matches!(drag.phase, Phase::Down) {
                tx.focus("terminal-viewport", false);
            }
            let Some(term) = &mut app.terminal else {
                return;
            };
            if term.is_mouse_tracking() {
                let phase = match drag.phase {
                    Phase::Down => MousePhase::Down,
                    Phase::Move => MousePhase::Move,
                    Phase::Up => MousePhase::Up,
                };
                let geom = MouseGeometry {
                    x: drag.x,
                    y: drag.y,
                    w: drag.w,
                    h: drag.h,
                    cell_w: CELL_W,
                    cell_h: CELL_H,
                    pad_x,
                    pad_y,
                };
                term.send_mouse(phase, MouseButton::Left, geom);
                return;
            }
            let f = term.frame();
            let pos = cell_at(drag.x, drag.y, pad_x, pad_y, f.cols, f.rows);
            match drag.phase {
                Phase::Down => term.set_selection(Some(CellSelection {
                    anchor: pos,
                    focus: pos,
                })),
                Phase::Move => {
                    let anchor = term.selection().map_or(pos, |s| s.anchor);
                    term.set_selection(Some(CellSelection { anchor, focus: pos }));
                }
                Phase::Up => {
                    if term.selection().is_some_and(|s| s.anchor == s.focus) {
                        term.set_selection(None);
                    }
                }
            }
        })
        .on_secondary_press_local(move |app: &mut App, ev: rune::PointerEvent, tx: &mut Tx| {
            tx.focus("terminal-viewport", false);
            if let Some(term) = &mut app.terminal {
                let frame = term.frame();
                let geom = MouseGeometry {
                    x: ev.x,
                    y: ev.y,
                    w: f32::from(frame.cols) * CELL_W + pad_x * 2.0,
                    h: f32::from(frame.rows) * CELL_H + pad_y * 2.0,
                    cell_w: CELL_W,
                    cell_h: CELL_H,
                    pad_x,
                    pad_y,
                };
                term.send_mouse(MousePhase::Down, MouseButton::Right, geom);
                term.send_mouse(MousePhase::Up, MouseButton::Right, geom);
            }
        })
        .on_layout_tx(move |app: &mut App, rect, tx: &mut Tx| {
            let cols = ((rect[2] - pad_x * 2.0).max(0.0) / CELL_W).floor() as u16;
            let rows = ((rect[3] - pad_y * 2.0).max(0.0) / CELL_H).floor() as u16;
            let changed = app.terminal.as_mut().is_some_and(|term| {
                let themed = term.set_theme(theme);
                let resized = term.resize(cols, rows);
                themed || resized
            });
            if !changed {
                tx.live_only();
            }
        })
        .on_key(|app: &mut App, ev: &rune::KeyEvent, tx: &mut Tx| {
            let Some(term) = &mut app.terminal else {
                return false;
            };
            if is_copy_shortcut(ev)
                && let Some(text) = term.selected_text()
            {
                tx.copy(text);
                return true;
            }
            term.send_key(ev)
        })
        .on_paste(|app: &mut App, text: &str, _: &mut Tx| {
            if let Some(term) = &mut app.terminal {
                term.send_paste(text);
            }
        })
        .on_wheel(move |app: &mut App, ev: rune::WheelEvent, _: &mut Tx| {
            if let Some(term) = &mut app.terminal {
                let frame = term.frame();
                let geom = MouseGeometry {
                    x: ev.x,
                    y: ev.y,
                    w: f32::from(frame.cols) * CELL_W + pad_x * 2.0,
                    h: f32::from(frame.rows) * CELL_H + pad_y * 2.0,
                    cell_w: CELL_W,
                    cell_h: CELL_H,
                    pad_x,
                    pad_y,
                };
                if term.scroll_wheel(ev.dy, geom) {
                    return true;
                }
            }
            false
        });
    if !rounded {
        screen = screen.autofocus();
    }

    for (idx, line) in frame.lines.iter().enumerate() {
        screen = screen.child(render_row(
            idx, line, selection, base_style, bold_style, fg_default, bg_default, sel_bg,
        ));
    }
    screen
}

pub(crate) fn log_pager_view(
    total: usize,
    start: usize,
    end: usize,
    visible_lines: &[String],
    font_family: Family,
    app: &App,
    p: &Paint,
) -> El {
    let base_style = p.sized(TextStyle::new(12.0, 400.0).lh(CELL_H).family(font_family));
    let bold_style = p.sized(TextStyle::new(12.0, 650.0).lh(CELL_H).family(font_family));
    let bg_default = p.c.layer_01;
    let fg_default = p.c.text_base;
    let sel_bg = p.k.selection();
    let theme = vt_theme(p, bg_default);
    let frame = app.log_pager.render_window(visible_lines, theme);
    let follow = app.log_pager.follow;
    let selection = app.log_pager.selection;
    let selected_copy = selection.and_then(|sel| {
        let text = sel.extract_text(&frame);
        (!text.is_empty()).then_some(text)
    });

    let mut screen = col()
        .key("log-pager-viewport")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(10.0)
        .py(8.0)
        .clip_rounded(0.0)
        .fill(bg_default)
        .focusable(true)
        .focus_ring(1.5, 0.0, p.c.border_focus)
        .on_drag(|app: &mut App, drag: &mut Drag, tx: &mut Tx| {
            if matches!(drag.phase, Phase::Down) {
                tx.focus("log-pager-viewport", false);
            }
            let pos = cell_at(
                drag.x,
                drag.y,
                10.0,
                8.0,
                app.log_pager.cols,
                app.log_pager.rows,
            );
            match drag.phase {
                Phase::Down => {
                    app.log_pager.selection = Some(CellSelection {
                        anchor: pos,
                        focus: pos,
                    });
                }
                Phase::Move => {
                    let anchor = app.log_pager.selection.map_or(pos, |s| s.anchor);
                    app.log_pager.selection = Some(CellSelection { anchor, focus: pos });
                }
                Phase::Up => {
                    if app.log_pager.selection.is_some_and(|s| s.anchor == s.focus) {
                        app.log_pager.selection = None;
                    }
                }
            }
        })
        .on_layout_tx(|app: &mut App, rect, tx: &mut Tx| {
            let cols = ((rect[2] - 20.0).max(0.0) / CELL_W).floor() as u16;
            let rows = ((rect[3] - 16.0).max(0.0) / CELL_H).floor() as u16;
            if cols != app.log_pager.cols || rows != app.log_pager.rows {
                app.log_pager.resize(cols, rows);
            } else {
                tx.live_only();
            }
        })
        .on_key(move |app: &mut App, ev: &rune::KeyEvent, tx: &mut Tx| {
            if is_copy_shortcut(ev)
                && let Some(text) = &selected_copy
            {
                tx.copy(text.clone());
                return true;
            }
            app.log_pager.handle_key(ev, total)
        })
        .on_wheel(move |app: &mut App, ev: rune::WheelEvent, _: &mut Tx| {
            app.log_pager.scroll_wheel(ev.dy, CELL_H, total)
        });

    for (idx, line) in frame.lines.iter().enumerate() {
        screen = screen.child(render_row(
            idx, line, selection, base_style, bold_style, fg_default, bg_default, sel_bg,
        ));
    }

    let range = if total == 0 {
        "0 / 0".to_string()
    } else {
        format!("L {}–{} / {total}", start + 1, end)
    };
    let status = row()
        .key("log-pager-status")
        .w_full()
        .h(26.0 * p.k.text_scale())
        .px(10.0)
        .gap(10.0)
        .center_y()
        .fill(p.c.layer_01)
        .child(
            text(if follow { "FOLLOW" } else { "PAUSED" })
                .font(p.mono(10.5, 600.0))
                .color(if follow { p.pass } else { p.live }),
        )
        .child(text(range).font(p.mono(10.5, 400.0)).color(p.c.text_muted))
        .child(el().grow(1.0))
        .child(
            text("j/k · u/d · g/G · f")
                .font(p.mono(10.5, 400.0))
                .color(p.c.text_faint),
        );

    col()
        .key("log-pager")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .radius(p.k.radius.md)
        .border(p.hair, p.c.border_muted)
        .clip_rounded(p.k.radius.md)
        .child(screen)
        .child(status)
}

#[allow(clippy::too_many_arguments)]
fn render_row(
    idx: usize,
    line: &TerminalRow,
    selection: Option<CellSelection>,
    base_style: TextStyle,
    bold_style: TextStyle,
    fg_default: Color,
    bg_default: Color,
    sel_bg: Color,
) -> El {
    let row_sel = u16::try_from(idx)
        .ok()
        .and_then(|row| selection.and_then(|s| s.row_bounds(row)));
    let mut r = row().key(format!("trow-{idx}")).w_full().h(CELL_H);
    let mut col = 0u16;
    let mut chunk_idx = 0usize;
    for span in &line.spans {
        let mut fg = span.fg.map(srgb_u8).unwrap_or(fg_default);
        let mut bg = span.bg.map(srgb_u8);
        if span.inverse {
            let prev_fg = fg;
            fg = bg.unwrap_or(bg_default);
            bg = Some(prev_fg);
        }
        let style = if span.bold { bold_style } else { base_style };
        if let Some((sel_start, sel_end)) = row_sel {
            let mut run = String::new();
            let mut run_selected: Option<bool> = None;
            for ch in span.text.chars() {
                let in_sel = col >= sel_start && col <= sel_end;
                if run_selected.is_some_and(|prev| prev != in_sel) {
                    let mut chunk = text(std::mem::take(&mut run))
                        .key(format!("tcell-{idx}-{chunk_idx}"))
                        .font(style)
                        .color(fg);
                    if let Some(bg_col) = if run_selected == Some(true) {
                        Some(sel_bg)
                    } else {
                        bg
                    } {
                        chunk = chunk.fill(bg_col);
                    }
                    r = r.child(chunk);
                    chunk_idx += 1;
                }
                run.push(ch);
                run_selected = Some(in_sel);
                col = col.saturating_add(1);
            }
            if !run.is_empty() {
                let mut chunk = text(run)
                    .key(format!("tcell-{idx}-{chunk_idx}"))
                    .font(style)
                    .color(fg);
                if let Some(bg_col) = if run_selected == Some(true) {
                    Some(sel_bg)
                } else {
                    bg
                } {
                    chunk = chunk.fill(bg_col);
                }
                r = r.child(chunk);
                chunk_idx += 1;
            }
        } else {
            let mut chunk = text(span.text.clone())
                .key(format!("tcell-{idx}-{chunk_idx}"))
                .font(style)
                .color(fg);
            if let Some(bg_col) = bg {
                chunk = chunk.fill(bg_col);
            }
            r = r.child(chunk);
            chunk_idx += 1;
            col = col.saturating_add(u16::try_from(span.text.chars().count()).unwrap_or(u16::MAX));
        }
    }
    r
}
