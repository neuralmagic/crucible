//! Live embedded terminal attached to a running controller run's `/api/runs/{run_id}/attach`
//! WebSocket: backed by `libghostty-vt` (`ghostty-vt`) on native desktop and pure-Rust `vt100`
//! on `wasm32`.

use crate::net::Handle;
use rune::{Key, KeyEvent};
use tokio::sync::mpsc;

const DEFAULT_COLS: u16 = 100;
const DEFAULT_ROWS: u16 = 30;
const MIN_COLS: u16 = 20;
const MIN_ROWS: u16 = 5;
#[cfg(not(target_arch = "wasm32"))]
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalStatus {
    Connecting,
    Connected,
    Closed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MousePhase {
    Down,
    Move,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseButton {
    Left,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CellSelection {
    pub(crate) anchor: (u16, u16),
    pub(crate) focus: (u16, u16),
}

impl CellSelection {
    pub(crate) fn normalized(self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.focus.1, self.focus.0) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub(crate) fn row_bounds(self, row: u16) -> Option<(u16, u16)> {
        let ((sc, sr), (ec, er)) = self.normalized();
        if row < sr || row > er {
            return None;
        }
        let start = if row == sr { sc } else { 0 };
        let end = if row == er { ec } else { u16::MAX };
        Some((start, end))
    }

    pub(crate) fn extract_text(self, frame: &TerminalFrame) -> String {
        let ((sc, sr), (ec, er)) = self.normalized();
        let mut out = Vec::new();
        for (idx, line) in frame.lines.iter().enumerate() {
            let Ok(row) = u16::try_from(idx) else {
                break;
            };
            if row < sr || row > er {
                continue;
            }
            let start = usize::from(if row == sr { sc } else { 0 });
            let end = if row == er {
                usize::from(ec)
            } else {
                usize::MAX
            };
            let mut row_text = String::new();
            let mut col = 0usize;
            for span in &line.spans {
                for ch in span.text.chars() {
                    if col >= start && col <= end {
                        row_text.push(ch);
                    }
                    col += 1;
                }
            }
            out.push(row_text.trim_end_matches(' ').to_string());
        }
        out.join("\n")
    }
}

pub(crate) fn encode_paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return normalized.into_bytes();
    }
    let sanitized = normalized.replace("\x1b[200~", "").replace("\x1b[201~", "");
    let mut out = Vec::with_capacity(sanitized.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

pub(crate) fn is_copy_shortcut(ev: &KeyEvent) -> bool {
    let copy_key = match &ev.key {
        Key::Command('c' | 'C') => true,
        Key::Text(t) => t.eq_ignore_ascii_case("c"),
        _ => false,
    };
    copy_key
        && ((ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt)
            || (ev.mods.ctrl && ev.mods.shift && !ev.mods.alt && !ev.mods.cmd))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MouseGeometry {
    pub(crate) x: f32,
    pub(crate) y: f32,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) w: f32,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) h: f32,
    pub(crate) cell_w: f32,
    pub(crate) cell_h: f32,
    pub(crate) pad_x: f32,
    pub(crate) pad_y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VtTheme {
    pub(crate) dark: bool,
    pub(crate) fg: [u8; 3],
    pub(crate) bg: [u8; 3],
}

impl Default for VtTheme {
    fn default() -> Self {
        Self {
            dark: true,
            fg: [0xe6, 0xe9, 0xef],
            bg: [0x13, 0x15, 0x1a],
        }
    }
}

fn theme_ansi16(dark: bool) -> [[u8; 3]; 16] {
    crate::ui::ansi_palette(dark).map(|hex| {
        [
            ((hex >> 16) & 0xff) as u8,
            ((hex >> 8) & 0xff) as u8,
            (hex & 0xff) as u8,
        ]
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TerminalSpan {
    pub(crate) text: String,
    pub(crate) fg: Option<[u8; 3]>,
    pub(crate) bg: Option<[u8; 3]>,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) inverse: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TerminalRow {
    pub(crate) spans: Vec<TerminalSpan>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TerminalFrame {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) lines: Vec<TerminalRow>,
    pub(crate) cursor: Option<(u16, u16)>,
}

#[derive(Debug)]
enum Outbound {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

#[derive(Debug)]
enum Inbound {
    Connected,
    Output(Vec<u8>),
    Closed(String),
}

#[cfg(not(target_arch = "wasm32"))]
struct VtBackend {
    vt: ghostty_vt::Terminal,
    render_state: ghostty_vt::RenderState,
    row_iter: ghostty_vt::render::RowIterator,
    cell_iter: ghostty_vt::render::CellIterator,
    mouse_encoder: ghostty_vt::mouse::Encoder,
    mouse_event: ghostty_vt::mouse::Event,
}

#[cfg(not(target_arch = "wasm32"))]
impl VtBackend {
    fn new(cols: u16, rows: u16) -> Result<Self, String> {
        let vt = ghostty_vt::Terminal::new(ghostty_vt::TerminalOptions {
            cols,
            rows,
            max_scrollback: 100_000,
        })
        .map_err(|e| format!("initializing ghostty-vt terminal: {e}"))?;
        let render_state = ghostty_vt::RenderState::new()
            .map_err(|e| format!("initializing ghostty-vt render state: {e}"))?;
        let row_iter = ghostty_vt::render::RowIterator::new()
            .map_err(|e| format!("initializing ghostty-vt row iterator: {e}"))?;
        let cell_iter = ghostty_vt::render::CellIterator::new()
            .map_err(|e| format!("initializing ghostty-vt cell iterator: {e}"))?;
        let mouse_encoder = ghostty_vt::mouse::Encoder::new()
            .map_err(|e| format!("initializing ghostty-vt mouse encoder: {e}"))?;
        let mouse_event = ghostty_vt::mouse::Event::new()
            .map_err(|e| format!("initializing ghostty-vt mouse event: {e}"))?;
        Ok(Self {
            vt,
            render_state,
            row_iter,
            cell_iter,
            mouse_encoder,
            mouse_event,
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.vt.vt_write(bytes);
        let mut replies = Vec::new();
        for ev in self.vt.events() {
            if let ghostty_vt::Event::PtyWrite(reply) = ev {
                replies.push(reply);
            }
        }
        replies
    }

    fn resize(&mut self, cols: u16, rows: u16) -> bool {
        self.vt.resize(cols, rows, 8, 16).is_ok()
    }

    fn scroll_delta(&mut self, delta: isize) {
        self.vt
            .scroll_viewport(ghostty_vt::terminal::ScrollViewport::Delta(delta));
    }

    fn scroll_top(&mut self) {
        self.vt
            .scroll_viewport(ghostty_vt::terminal::ScrollViewport::Top);
    }

    fn scroll_bottom(&mut self) {
        self.vt
            .scroll_viewport(ghostty_vt::terminal::ScrollViewport::Bottom);
    }

    fn is_mouse_tracking(&self) -> bool {
        self.vt.is_mouse_tracking().unwrap_or(false)
    }

    fn bracketed_paste(&self) -> bool {
        self.vt
            .mode(ghostty_vt::terminal::Mode::BRACKETED_PASTE)
            .unwrap_or(false)
    }

    fn encode_mouse(
        &mut self,
        phase: MousePhase,
        button: MouseButton,
        geom: MouseGeometry,
    ) -> Option<Vec<u8>> {
        if !self.is_mouse_tracking() {
            return None;
        }
        const SCALE: f32 = 10.0;
        let to_u32 = |v: f32| (v.max(0.0) * SCALE).round() as u32;
        self.mouse_encoder
            .set_options_from_terminal(&self.vt)
            .set_size(ghostty_vt::mouse::EncoderSize {
                screen_width: to_u32(geom.w).max(1),
                screen_height: to_u32(geom.h).max(1),
                cell_width: to_u32(geom.cell_w).max(1),
                cell_height: to_u32(geom.cell_h).max(1),
                padding_top: to_u32(geom.pad_y),
                padding_bottom: to_u32(geom.pad_y),
                padding_right: to_u32(geom.pad_x),
                padding_left: to_u32(geom.pad_x),
            })
            .set_any_button_pressed(matches!(phase, MousePhase::Down | MousePhase::Move));
        let action = match phase {
            MousePhase::Down => ghostty_vt::mouse::Action::Press,
            MousePhase::Move => ghostty_vt::mouse::Action::Motion,
            MousePhase::Up => ghostty_vt::mouse::Action::Release,
        };
        let btn = match button {
            MouseButton::Left => ghostty_vt::mouse::Button::Left,
            MouseButton::Right => ghostty_vt::mouse::Button::Right,
            MouseButton::WheelUp => ghostty_vt::mouse::Button::Four,
            MouseButton::WheelDown => ghostty_vt::mouse::Button::Five,
        };
        self.mouse_event
            .set_action(action)
            .set_button(Some(btn))
            .set_position(ghostty_vt::mouse::Position {
                x: geom.x.max(0.0) * SCALE,
                y: geom.y.max(0.0) * SCALE,
            });
        let mut encoded = Vec::with_capacity(32);
        self.mouse_encoder
            .encode_to_vec(&self.mouse_event, &mut encoded)
            .ok()?;
        (!encoded.is_empty()).then_some(encoded)
    }

    fn apply_theme(&mut self, theme: VtTheme) {
        if let Ok(mut pal) = self.vt.default_color_palette() {
            let ansi = theme_ansi16(theme.dark);
            for (slot, rgb) in pal.0.iter_mut().take(16).zip(ansi) {
                *slot = ghostty_vt::style::RgbColor {
                    r: rgb[0],
                    g: rgb[1],
                    b: rgb[2],
                };
            }
            let _ = self.vt.set_default_color_palette(Some(pal));
        }
        let _ = self
            .vt
            .set_default_fg_color(Some(ghostty_vt::style::RgbColor {
                r: theme.fg[0],
                g: theme.fg[1],
                b: theme.fg[2],
            }));
        let _ = self
            .vt
            .set_default_bg_color(Some(ghostty_vt::style::RgbColor {
                r: theme.bg[0],
                g: theme.bg[1],
                b: theme.bg[2],
            }));
        self.vt.set_color_scheme(Some(if theme.dark {
            ghostty_vt::terminal::ColorScheme::Dark
        } else {
            ghostty_vt::terminal::ColorScheme::Light
        }));
    }

    fn snapshot(&mut self, fallback_cols: u16, fallback_rows: u16) -> Option<TerminalFrame> {
        let snapshot = self.render_state.update(&self.vt).ok()?;
        let cols = snapshot.cols().unwrap_or(fallback_cols);
        let rows = snapshot.rows().unwrap_or(fallback_rows);
        let cursor = if snapshot.cursor_visible().unwrap_or(false) {
            snapshot
                .cursor_viewport()
                .ok()
                .flatten()
                .map(|c| (c.x, c.y))
        } else {
            None
        };

        let mut lines = Vec::with_capacity(usize::from(rows));
        if let Ok(mut row_iter) = self.row_iter.update(&snapshot) {
            let mut grapheme_buf = String::with_capacity(16);
            while let Some(row) = row_iter.next() {
                let mut spans: Vec<TerminalSpan> = Vec::new();
                if let Ok(mut cell_iter) = self.cell_iter.update(row) {
                    while let Some(cell) = cell_iter.next() {
                        grapheme_buf.clear();
                        let _ = cell.graphemes_utf8(&mut grapheme_buf);
                        let ch = if grapheme_buf.is_empty() {
                            " "
                        } else {
                            grapheme_buf.as_str()
                        };
                        let fg = cell.fg_color().ok().flatten().map(|c| [c.r, c.g, c.b]);
                        let bg = cell.bg_color().ok().flatten().map(|c| [c.r, c.g, c.b]);
                        let style = cell.style().ok();
                        let bold = style.as_ref().is_some_and(|s| s.bold);
                        let italic = style.as_ref().is_some_and(|s| s.italic);
                        let underline = style
                            .as_ref()
                            .is_some_and(|s| s.underline != ghostty_vt::style::Underline::None);
                        let inverse = style.as_ref().is_some_and(|s| s.inverse);

                        push_cell(&mut spans, ch, fg, bg, bold, italic, underline, inverse);
                    }
                }
                lines.push(TerminalRow { spans });
            }
        }
        let _ = snapshot.clean();
        Some(TerminalFrame {
            cols,
            rows,
            lines,
            cursor,
        })
    }
}

#[cfg(target_arch = "wasm32")]
struct VtBackend {
    parser: vt100::Parser,
    scrollback: usize,
    dark: bool,
}

#[cfg(target_arch = "wasm32")]
impl VtBackend {
    fn new(cols: u16, rows: u16) -> Result<Self, String> {
        Ok(Self {
            parser: vt100::Parser::new(rows, cols, 1000),
            scrollback: 0,
            dark: true,
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.parser.process(bytes);
        Vec::new()
    }

    fn resize(&mut self, cols: u16, rows: u16) -> bool {
        self.parser.set_size(rows, cols);
        true
    }

    fn scroll_delta(&mut self, delta: isize) {
        if delta < 0 {
            self.scrollback = self.scrollback.saturating_add(delta.unsigned_abs());
        } else {
            self.scrollback = self.scrollback.saturating_sub(delta as usize);
        }
        self.parser.set_scrollback(self.scrollback);
        self.scrollback = self.parser.screen().scrollback();
    }

    fn scroll_top(&mut self) {
        self.parser.set_scrollback(usize::MAX);
        self.scrollback = self.parser.screen().scrollback();
    }

    fn scroll_bottom(&mut self) {
        self.scrollback = 0;
        self.parser.set_scrollback(0);
    }

    fn is_mouse_tracking(&self) -> bool {
        !matches!(
            self.parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::None
        )
    }

    fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    fn encode_mouse(
        &mut self,
        phase: MousePhase,
        button: MouseButton,
        geom: MouseGeometry,
    ) -> Option<Vec<u8>> {
        if !self.is_mouse_tracking() {
            return None;
        }
        let col = (((geom.x - geom.pad_x).max(0.0) / geom.cell_w.max(1.0)).floor() as u16) + 1;
        let row = (((geom.y - geom.pad_y).max(0.0) / geom.cell_h.max(1.0)).floor() as u16) + 1;
        let base = match button {
            MouseButton::Left => 0u8,
            MouseButton::Right => 2,
            MouseButton::WheelUp => 64,
            MouseButton::WheelDown => 65,
        };
        let code = match phase {
            MousePhase::Move => base + 32,
            MousePhase::Down | MousePhase::Up => base,
        };
        let suffix = match phase {
            MousePhase::Up => 'm',
            MousePhase::Down | MousePhase::Move => 'M',
        };
        Some(format!("\x1b[<{code};{col};{row}{suffix}").into_bytes())
    }

    fn apply_theme(&mut self, theme: VtTheme) {
        self.dark = theme.dark;
    }

    fn snapshot(&mut self, _fallback_cols: u16, _fallback_rows: u16) -> Option<TerminalFrame> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let cursor = if screen.hide_cursor() {
            None
        } else {
            let (y, x) = screen.cursor_position();
            Some((x, y))
        };
        let mut lines = Vec::with_capacity(usize::from(rows));
        for r in 0..rows {
            let mut spans = Vec::new();
            for c in 0..cols {
                if let Some(cell) = screen.cell(r, c) {
                    let text = cell.contents();
                    let ch = if text.is_empty() { " " } else { text.as_str() };
                    let fg = vt100_color(cell.fgcolor(), self.dark);
                    let bg = vt100_color(cell.bgcolor(), self.dark);
                    push_cell(
                        &mut spans,
                        ch,
                        fg,
                        bg,
                        cell.bold(),
                        cell.italic(),
                        cell.underline(),
                        cell.inverse(),
                    );
                }
            }
            lines.push(TerminalRow { spans });
        }
        Some(TerminalFrame {
            cols,
            rows,
            lines,
            cursor,
        })
    }
}

#[cfg(target_arch = "wasm32")]
fn vt100_color(color: vt100::Color, dark: bool) -> Option<[u8; 3]> {
    match color {
        vt100::Color::Default => None,
        vt100::Color::Rgb(r, g, b) => Some([r, g, b]),
        vt100::Color::Idx(idx) => Some(ansi_256_rgb(idx, dark)),
    }
}

#[cfg(target_arch = "wasm32")]
fn ansi_256_rgb(idx: u8, dark: bool) -> [u8; 3] {
    let ansi16 = theme_ansi16(dark);
    if idx < 16 {
        return ansi16[usize::from(idx)];
    }
    if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let ch = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        return [ch(r), ch(g), ch(b)];
    }
    let gray = 8 + (idx - 232) * 10;
    [gray, gray, gray]
}

#[allow(clippy::too_many_arguments)]
fn push_cell(
    spans: &mut Vec<TerminalSpan>,
    ch: &str,
    fg: Option<[u8; 3]>,
    bg: Option<[u8; 3]>,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
) {
    if let Some(last) = spans.last_mut()
        && last.fg == fg
        && last.bg == bg
        && last.bold == bold
        && last.italic == italic
        && last.underline == underline
        && last.inverse == inverse
    {
        last.text.push_str(ch);
    } else {
        spans.push(TerminalSpan {
            text: ch.to_string(),
            fg,
            bg,
            bold,
            italic,
            underline,
            inverse,
        });
    }
}

pub(crate) struct TerminalSession {
    run_id: String,
    status: TerminalStatus,
    backend: VtBackend,
    frame: TerminalFrame,
    cols: u16,
    rows: u16,
    wheel_accum: f32,
    theme: Option<VtTheme>,
    selection: Option<CellSelection>,
    out_tx: Option<mpsc::UnboundedSender<Outbound>>,
    in_rx: Option<mpsc::UnboundedReceiver<Inbound>>,
}

impl TerminalSession {
    pub(crate) fn new_offline(run_id: String, cols: u16, rows: u16) -> Result<Self, String> {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        let backend = VtBackend::new(cols, rows)?;
        let mut session = Self {
            run_id,
            status: TerminalStatus::Connecting,
            backend,
            frame: TerminalFrame {
                cols,
                rows,
                lines: Vec::new(),
                cursor: Some((0, 0)),
            },
            cols,
            rows,
            wheel_accum: 0.0,
            theme: None,
            selection: None,
            out_tx: None,
            in_rx: None,
        };
        session.refresh_frame();
        Ok(session)
    }

    pub(crate) fn attach(
        handle: &Handle,
        base_url: &str,
        headers: Vec<(&'static str, String)>,
        run_id: String,
        cols: u16,
        rows: u16,
    ) -> Result<Self, String> {
        let ws_url = attach_ws_url(base_url, &run_id)?;
        let mut session = Self::new_offline(run_id, cols, rows)?;
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let _ = out_tx.send(Outbound::Resize {
            cols: session.cols,
            rows: session.rows,
        });
        spawn_ws(handle, ws_url, headers, out_rx, in_tx);
        session.out_tx = Some(out_tx);
        session.in_rx = Some(in_rx);
        Ok(session)
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }

    pub(crate) fn status(&self) -> &TerminalStatus {
        &self.status
    }

    pub(crate) fn frame(&self) -> &TerminalFrame {
        &self.frame
    }

    fn feed_raw(&mut self, bytes: &[u8]) {
        let replies = self.backend.feed(bytes);
        if let Some(tx) = &self.out_tx {
            for reply in replies {
                let _ = tx.send(Outbound::Input(reply));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.feed_raw(bytes);
        self.refresh_frame();
    }

    pub(crate) fn poll(&mut self) -> bool {
        let mut drained = Vec::new();
        if let Some(rx) = &mut self.in_rx {
            while let Ok(msg) = rx.try_recv() {
                drained.push(msg);
            }
        }
        if drained.is_empty() {
            return false;
        }
        let mut dirty = false;
        for msg in drained {
            match msg {
                Inbound::Connected => {
                    self.status = TerminalStatus::Connected;
                    dirty = true;
                }
                Inbound::Output(bytes) => {
                    self.feed_raw(&bytes);
                    dirty = true;
                }
                Inbound::Closed(reason) => {
                    self.status = TerminalStatus::Closed(reason);
                    self.out_tx = None;
                    dirty = true;
                }
            }
        }
        if dirty {
            self.refresh_frame();
        }
        dirty
    }

    pub(crate) fn set_theme(&mut self, theme: VtTheme) -> bool {
        if self.theme == Some(theme) {
            return false;
        }
        self.theme = Some(theme);
        self.backend.apply_theme(theme);
        self.refresh_frame();
        true
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        if cols == self.cols && rows == self.rows {
            return false;
        }
        if self.backend.resize(cols, rows) {
            self.cols = cols;
            self.rows = rows;
            if let Some(tx) = &self.out_tx {
                let _ = tx.send(Outbound::Resize { cols, rows });
            }
            self.refresh_frame();
            return true;
        }
        false
    }

    pub(crate) fn is_mouse_tracking(&self) -> bool {
        self.backend.is_mouse_tracking()
    }

    pub(crate) fn selection(&self) -> Option<CellSelection> {
        self.selection
    }

    pub(crate) fn set_selection(&mut self, sel: Option<CellSelection>) {
        self.selection = sel;
    }

    pub(crate) fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let text = sel.extract_text(&self.frame);
        (!text.is_empty()).then_some(text)
    }

    pub(crate) fn send_paste(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let bytes = encode_paste_bytes(text, self.backend.bracketed_paste());
        if let Some(tx) = &self.out_tx {
            self.backend.scroll_bottom();
            let _ = tx.send(Outbound::Input(bytes));
            return true;
        }
        false
    }

    pub(crate) fn send_mouse(
        &mut self,
        phase: MousePhase,
        button: MouseButton,
        geom: MouseGeometry,
    ) -> bool {
        let Some(bytes) = self.backend.encode_mouse(phase, button, geom) else {
            return false;
        };
        if let Some(tx) = &self.out_tx {
            let _ = tx.send(Outbound::Input(bytes));
            return true;
        }
        false
    }

    pub(crate) fn scroll_wheel(&mut self, dy: f32, geom: MouseGeometry) -> bool {
        if geom.cell_h <= 0.0 || !dy.is_finite() {
            return false;
        }
        self.wheel_accum += dy;
        let steps = (self.wheel_accum / geom.cell_h).trunc() as isize;
        if steps == 0 {
            return true;
        }
        self.wheel_accum -= (steps as f32) * geom.cell_h;
        if self.backend.is_mouse_tracking() {
            let button = if steps > 0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            for _ in 0..steps.unsigned_abs().min(10) {
                let _ = self.send_mouse(MousePhase::Down, button, geom);
            }
            return true;
        }
        self.backend.scroll_delta(-steps);
        self.refresh_frame();
        true
    }

    pub(crate) fn send_key(&mut self, ev: &KeyEvent) -> bool {
        if ev.mods.shift && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.cmd {
            let half = isize::try_from((self.rows / 2).max(1)).unwrap_or(1);
            match ev.key {
                Key::PageUp => {
                    self.backend.scroll_delta(-half);
                    self.refresh_frame();
                    return true;
                }
                Key::PageDown => {
                    self.backend.scroll_delta(half);
                    self.refresh_frame();
                    return true;
                }
                Key::Home => {
                    self.backend.scroll_top();
                    self.refresh_frame();
                    return true;
                }
                Key::End => {
                    self.backend.scroll_bottom();
                    self.refresh_frame();
                    return true;
                }
                _ => {}
            }
        }
        let Some(bytes) = encode_key_event(ev) else {
            return false;
        };
        if let Some(tx) = &self.out_tx {
            self.backend.scroll_bottom();
            let _ = tx.send(Outbound::Input(bytes));
            return true;
        }
        false
    }

    pub(crate) fn detach(&mut self) {
        self.out_tx = None;
        self.in_rx = None;
        self.status = TerminalStatus::Closed("detached".to_string());
    }

    fn refresh_frame(&mut self) {
        if let Some(frame) = self.backend.snapshot(self.cols, self.rows) {
            self.frame = frame;
        }
    }
}

pub(crate) fn attach_ws_url(base_url: &str, run_id: &str) -> Result<String, String> {
    let trimmed = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(format!(
            "controller url {base_url:?} must start with http:// or https://"
        ));
    };
    Ok(format!("{ws_base}/api/runs/{run_id}/attach"))
}

fn resize_json(cols: u16, rows: u16) -> String {
    serde_json::json!({
        "type": "resize",
        "cols": cols,
        "rows": rows,
    })
    .to_string()
}

pub(crate) fn encode_key_event(ev: &KeyEvent) -> Option<Vec<u8>> {
    if ev.mods.cmd {
        return None;
    }
    if ev.mods.ctrl {
        let ch = match &ev.key {
            Key::Command(c) => Some(*c),
            Key::Text(t) if t.len() == 1 => t.chars().next(),
            _ => None,
        };
        if let Some(c) = ch {
            let lower = c.to_ascii_lowercase();
            if lower.is_ascii_lowercase() {
                return Some(vec![(lower as u8) - b'a' + 1]);
            }
            if lower == '[' {
                return Some(vec![0x1b]);
            }
            if lower == ']' {
                return Some(vec![0x1d]);
            }
        }
    }
    let bytes = match &ev.key {
        Key::Text(t) => {
            if ev.mods.alt {
                let mut out = Vec::with_capacity(t.len() + 1);
                out.push(0x1b);
                out.extend_from_slice(t.as_bytes());
                out
            } else {
                t.as_bytes().to_vec()
            }
        }
        Key::Enter => b"\r".to_vec(),
        Key::Backspace => vec![0x7f],
        Key::Delete => b"\x1b[3~".to_vec(),
        Key::Tab => b"\t".to_vec(),
        Key::Escape => vec![0x1b],
        Key::Up => b"\x1b[A".to_vec(),
        Key::Down => b"\x1b[B".to_vec(),
        Key::Right => b"\x1b[C".to_vec(),
        Key::Left => b"\x1b[D".to_vec(),
        Key::Home => b"\x1b[H".to_vec(),
        Key::End => b"\x1b[F".to_vec(),
        Key::PageUp => b"\x1b[5~".to_vec(),
        Key::PageDown => b"\x1b[6~".to_vec(),
        _ => return None,
    };
    Some(bytes)
}

pub(crate) fn default_dims() -> (u16, u16) {
    (DEFAULT_COLS, DEFAULT_ROWS)
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_ws(
    handle: &Handle,
    ws_url: String,
    headers: Vec<(&'static str, String)>,
    mut out_rx: mpsc::UnboundedReceiver<Outbound>,
    in_tx: mpsc::UnboundedSender<Inbound>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};

    handle.spawn(async move {
        let mut req = match ws_url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                let _ = in_tx.send(Inbound::Closed(format!("invalid websocket url: {e}")));
                return;
            }
        };
        for (name, value) in &headers {
            if let Ok(val) = HeaderValue::from_str(value) {
                req.headers_mut().insert(HeaderName::from_static(name), val);
            }
        }
        let (ws, _) = match tokio_tungstenite::connect_async(req).await {
            Ok(pair) => pair,
            Err(e) => {
                let _ = in_tx.send(Inbound::Closed(format!("connect failed: {e}")));
                return;
            }
        };
        let _ = in_tx.send(Inbound::Connected);
        let (mut ws_tx, mut ws_rx) = ws.split();

        let to_ws = async {
            let mut ping = tokio::time::interval(WS_PING_INTERVAL);
            ping.tick().await;
            loop {
                tokio::select! {
                    _ = ping.tick() => {
                        if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                            break;
                        }
                    }
                    msg = out_rx.recv() => match msg {
                        None => {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            break;
                        }
                        Some(Outbound::Input(data)) => {
                            if ws_tx.send(Message::Binary(data.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(Outbound::Resize { cols, rows }) => {
                            if ws_tx.send(Message::Text(resize_json(cols, rows).into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        };

        let from_ws = async {
            while let Some(frame) = ws_rx.next().await {
                match frame {
                    Ok(Message::Binary(data)) => {
                        if in_tx.send(Inbound::Output(data.to_vec())).is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(e) => {
                        let _ = in_tx.send(Inbound::Closed(format!("stream error: {e}")));
                        return;
                    }
                }
            }
            let _ = in_tx.send(Inbound::Closed("session ended".to_string()));
        };

        tokio::select! {
            () = to_ws => {}
            () = from_ws => {}
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn spawn_ws(
    handle: &Handle,
    ws_url: String,
    _headers: Vec<(&'static str, String)>,
    mut out_rx: mpsc::UnboundedReceiver<Outbound>,
    in_tx: mpsc::UnboundedSender<Inbound>,
) {
    use wasm_bindgen::JsCast;
    use wasm_bindgen::closure::Closure;

    let ws = match web_sys::WebSocket::new(&ws_url) {
        Ok(ws) => ws,
        Err(e) => {
            let _ = in_tx.send(Inbound::Closed(format!("websocket error: {e:?}")));
            return;
        }
    };
    ws.set_binary_type(web_sys::BinaryType::Arraybuffer);

    let tx_open = in_tx.clone();
    let on_open = Closure::<dyn FnMut()>::new(move || {
        let _ = tx_open.send(Inbound::Connected);
    });
    ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();

    let tx_msg = in_tx.clone();
    let on_msg =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
            if let Ok(buf) = e.data().dyn_into::<js_sys::ArrayBuffer>() {
                let array = js_sys::Uint8Array::new(&buf);
                let _ = tx_msg.send(Inbound::Output(array.to_vec()));
            }
        });
    ws.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
    on_msg.forget();

    let tx_close = in_tx.clone();
    let on_close = Closure::<dyn FnMut(web_sys::CloseEvent)>::new(move |_| {
        let _ = tx_close.send(Inbound::Closed("session ended".to_string()));
    });
    ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    on_close.forget();

    let tx_err = in_tx;
    let on_err = Closure::<dyn FnMut(web_sys::ErrorEvent)>::new(move |_| {
        let _ = tx_err.send(Inbound::Closed("websocket error".to_string()));
    });
    ws.set_onerror(Some(on_err.as_ref().unchecked_ref()));
    on_err.forget();

    handle.spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            match msg {
                Outbound::Input(data) => {
                    let _ = ws.send_with_u8_array(&data);
                }
                Outbound::Resize { cols, rows } => {
                    let _ = ws.send_with_str(&resize_json(cols, rows));
                }
            }
        }
        let _ = ws.close();
    });
}

#[derive(Clone, Debug)]
pub(crate) struct LogPagerState {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) scroll_offset: usize,
    pub(crate) follow: bool,
    pub(crate) selection: Option<CellSelection>,
    wheel_accum: f32,
}

impl Default for LogPagerState {
    fn default() -> Self {
        Self {
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
            scroll_offset: 0,
            follow: true,
            selection: None,
            wheel_accum: 0.0,
        }
    }
}

impl LogPagerState {
    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        self.cols = cols.max(MIN_COLS);
        self.rows = rows.max(MIN_ROWS);
    }

    pub(crate) fn scroll_wheel(&mut self, dy: f32, line_height: f32, total_lines: usize) -> bool {
        if line_height <= 0.0 || !dy.is_finite() {
            return false;
        }
        self.wheel_accum += dy;
        let steps = (self.wheel_accum / line_height).trunc() as isize;
        if steps == 0 {
            return true;
        }
        self.wheel_accum -= (steps as f32) * line_height;
        let visible = usize::from(self.rows.max(1));
        let max_offset = total_lines.saturating_sub(visible);
        if self.follow {
            self.scroll_offset = 0;
        } else {
            self.scroll_offset = self.scroll_offset.min(max_offset);
        }
        if steps > 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(steps as usize)
                .min(max_offset);
            if self.scroll_offset > 0 {
                self.follow = false;
            }
        } else {
            self.scroll_offset = self.scroll_offset.saturating_sub(steps.unsigned_abs());
            if self.scroll_offset == 0 {
                self.follow = true;
            }
        }
        true
    }

    pub(crate) fn toggle_follow(&mut self) {
        self.follow = !self.follow;
        if self.follow {
            self.scroll_offset = 0;
        }
    }

    pub(crate) fn handle_key(&mut self, ev: &KeyEvent, total_lines: usize) -> bool {
        if ev.mods.cmd || ev.mods.alt {
            return false;
        }
        let visible = usize::from(self.rows.max(1));
        let max_offset = total_lines.saturating_sub(visible);
        let half = (visible / 2).max(1);
        if self.follow {
            self.scroll_offset = 0;
        } else {
            self.scroll_offset = self.scroll_offset.min(max_offset);
        }

        match &ev.key {
            Key::Up => {
                self.follow = false;
                self.scroll_offset = (self.scroll_offset + 1).min(max_offset);
                true
            }
            Key::Down => {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
                if self.scroll_offset == 0 {
                    self.follow = true;
                }
                true
            }
            Key::PageUp => {
                self.follow = false;
                self.scroll_offset = (self.scroll_offset + half).min(max_offset);
                true
            }
            Key::PageDown => {
                self.scroll_offset = self.scroll_offset.saturating_sub(half);
                if self.scroll_offset == 0 {
                    self.follow = true;
                }
                true
            }
            Key::Home => {
                self.follow = false;
                self.scroll_offset = max_offset;
                true
            }
            Key::End => {
                self.scroll_offset = 0;
                self.follow = true;
                true
            }
            Key::Text(t) if !ev.mods.ctrl => match t.as_str() {
                "k" => {
                    self.follow = false;
                    self.scroll_offset = (self.scroll_offset + 1).min(max_offset);
                    true
                }
                "j" => {
                    self.scroll_offset = self.scroll_offset.saturating_sub(1);
                    if self.scroll_offset == 0 {
                        self.follow = true;
                    }
                    true
                }
                "u" => {
                    self.follow = false;
                    self.scroll_offset = (self.scroll_offset + half).min(max_offset);
                    true
                }
                "d" | " " => {
                    self.scroll_offset = self.scroll_offset.saturating_sub(half);
                    if self.scroll_offset == 0 {
                        self.follow = true;
                    }
                    true
                }
                "g" => {
                    self.follow = false;
                    self.scroll_offset = max_offset;
                    true
                }
                "G" => {
                    self.scroll_offset = 0;
                    self.follow = true;
                    true
                }
                "f" => {
                    self.toggle_follow();
                    true
                }
                _ => false,
            },
            Key::Text(t) if ev.mods.ctrl => match t.as_str() {
                "u" => {
                    self.follow = false;
                    self.scroll_offset = (self.scroll_offset + half).min(max_offset);
                    true
                }
                "d" => {
                    self.scroll_offset = self.scroll_offset.saturating_sub(half);
                    if self.scroll_offset == 0 {
                        self.follow = true;
                    }
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    pub(crate) fn window(&self, total: usize) -> (usize, usize) {
        let rows = self.rows.max(MIN_ROWS);
        let visible = usize::from(rows);
        let max_offset = total.saturating_sub(visible);
        let offset = if self.follow {
            0
        } else {
            self.scroll_offset.min(max_offset)
        };
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(visible);
        (start, end)
    }

    pub(crate) fn render_window<S: AsRef<str>>(
        &self,
        visible_lines: &[S],
        theme: VtTheme,
    ) -> TerminalFrame {
        let cols = self.cols.max(MIN_COLS);
        let rows = self.rows.max(MIN_ROWS);
        let empty = || TerminalFrame {
            cols,
            rows,
            lines: Vec::new(),
            cursor: None,
        };
        let Ok(mut backend) = VtBackend::new(cols, rows) else {
            return empty();
        };
        backend.apply_theme(theme);
        for (i, line) in visible_lines.iter().enumerate() {
            if i > 0 {
                backend.feed(b"\r\n");
            }
            let text = line.as_ref();
            if text.contains('\n') {
                for (j, part) in text.split('\n').enumerate() {
                    if j > 0 {
                        backend.feed(b"\r\n");
                    }
                    backend.feed(part.trim_end_matches('\r').as_bytes());
                }
            } else {
                backend.feed(text.as_bytes());
            }
        }
        backend.snapshot(cols, rows).unwrap_or_else(empty)
    }

    #[cfg(test)]
    pub(crate) fn render_lines(
        &self,
        lines: &[&str],
        theme: VtTheme,
    ) -> (TerminalFrame, usize, usize) {
        let (start, end) = self.window(lines.len());
        let frame = self.render_window(&lines[start..end], theme);
        (frame, start, end)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn rex_bin() -> Option<std::path::PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("rex");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(home) = home {
        #[cfg(target_os = "macos")]
        candidates.push(home.join(
            "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex",
        ));
        candidates.push(home.join(".local/bin/rex"));
    }
    candidates.push(std::path::PathBuf::from("/opt/homebrew/bin/rex"));
    candidates.push(std::path::PathBuf::from("/usr/local/bin/rex"));
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn rex_bin() -> Option<std::path::PathBuf> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_in_rex(controller_url: String, run_id: String) -> Result<(), String> {
    let bin = rex_bin().ok_or_else(|| "rex CLI was not found on this machine".to_string())?;
    std::thread::spawn(move || {
        let _ = std::process::Command::new(&bin)
            .args([
                "run",
                "--",
                "crux",
                "--url",
                controller_url.as_str(),
                "attach",
                run_id.as_str(),
            ])
            .status();
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open")
                .args(["-a", "Rex"])
                .status();
        }
    });
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn open_in_rex(_controller_url: String, _run_id: String) -> Result<(), String> {
    Err("opening Rex is only supported in the desktop app".to_string())
}

#[cfg(test)]
mod tests {
    use crate::terminal::*;
    use rune::Mods;

    #[test]
    fn ghostty_vt_renders_ansi_colors_and_unicode_box_drawing() {
        let mut session = TerminalSession::new_offline("r1".into(), 40, 6).expect("vt init");
        session.feed(b"\x1b[1;32m[done]\x1b[0m gather \xe2\x94\x82 live\r\n");

        let frame = session.frame();
        assert_eq!(frame.cols, 40);
        assert_eq!(frame.rows, 6);
        let first_line: String = frame.lines[0]
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert!(
            first_line.starts_with("[done] gather │ live"),
            "{first_line:?}"
        );
        assert!(frame.lines[0].spans[0].bold);
        assert!(frame.lines[0].spans[0].fg.is_some());
    }

    #[test]
    fn ghostty_vt_resize_updates_dimensions() {
        let mut session = TerminalSession::new_offline("r1".into(), 80, 24).expect("vt init");
        session.resize(120, 36);
        assert_eq!(session.frame().cols, 120);
        assert_eq!(session.frame().rows, 36);
    }

    #[test]
    fn encode_key_event_maps_ctrl_arrows_and_text() {
        let ctrl_b = KeyEvent {
            key: Key::Text("b".into()),
            mods: Mods {
                ctrl: true,
                ..Mods::default()
            },
        };
        assert_eq!(encode_key_event(&ctrl_b), Some(vec![0x02]));

        let up = KeyEvent {
            key: Key::Up,
            mods: Mods::default(),
        };
        assert_eq!(encode_key_event(&up), Some(b"\x1b[A".to_vec()));

        let cmd_k = KeyEvent {
            key: Key::Command('k'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        };
        assert_eq!(encode_key_event(&cmd_k), None);
    }

    #[test]
    fn attach_ws_url_maps_http_and_https() {
        assert_eq!(
            attach_ws_url("http://127.0.0.1:8870/", "run-1").expect("http"),
            "ws://127.0.0.1:8870/api/runs/run-1/attach"
        );
        assert_eq!(
            attach_ws_url("https://crucible.example.com", "run-2").expect("https"),
            "wss://crucible.example.com/api/runs/run-2/attach"
        );
        assert!(attach_ws_url("ftp://bad", "r").is_err());
    }

    #[test]
    fn log_pager_renders_ansi_window_and_scrolls_with_pager_keys() {
        let mut pager = LogPagerState::default();
        pager.resize(40, 5);
        let lines = [
            "\x1b[32mline-1\x1b[0m",
            "line-2",
            "line-3",
            "line-4",
            "line-5",
            "line-6",
            "line-7",
            "\x1b[1;33mline-8\x1b[0m",
        ];

        let theme = VtTheme::default();
        let (frame, start, end) = pager.render_lines(&lines, theme);
        assert_eq!((start, end), (3, 8));
        let row0: String = frame.lines[0]
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert!(row0.starts_with("line-4"), "{row0:?}");

        let key_k = KeyEvent {
            key: Key::Text("k".into()),
            mods: Mods::default(),
        };
        assert!(pager.handle_key(&key_k, lines.len()));
        assert!(!pager.follow);
        let (_, start, end) = pager.render_lines(&lines, theme);
        assert_eq!((start, end), (2, 7));

        let key_g = KeyEvent {
            key: Key::Text("g".into()),
            mods: Mods::default(),
        };
        assert!(pager.handle_key(&key_g, lines.len()));
        let (frame, start, end) = pager.render_lines(&lines, theme);
        assert_eq!((start, end), (0, 5));
        assert!(frame.lines[0].spans[0].fg.is_some());

        let key_cap_g = KeyEvent {
            key: Key::Text("G".into()),
            mods: Mods::default(),
        };
        assert!(pager.handle_key(&key_cap_g, lines.len()));
        assert!(pager.follow);
        let (_, start, end) = pager.render_lines(&lines, theme);
        assert_eq!((start, end), (3, 8));

        assert!(pager.scroll_wheel(32.0, 16.0, lines.len()));
        assert!(!pager.follow);
        let (_, start, end) = pager.render_lines(&lines, theme);
        assert_eq!((start, end), (1, 6));

        assert!(pager.scroll_wheel(-32.0, 16.0, lines.len()));
        assert!(pager.follow);
        let (_, start, end) = pager.render_lines(&lines, theme);
        assert_eq!((start, end), (3, 8));
    }

    #[test]
    fn ghostty_vt_scroll_wheel_navigates_scrollback() {
        let mut session = TerminalSession::new_offline("r1".into(), 40, 5).expect("vt init");
        for i in 1..=12 {
            session.feed(format!("row-{i}\r\n").as_bytes());
        }
        let bottom_first: String = session.frame().lines[0]
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert!(bottom_first.starts_with("row-9"), "{bottom_first:?}");

        assert!(session.scroll_wheel(
            64.0,
            MouseGeometry {
                x: 0.0,
                y: 0.0,
                w: 320.0,
                h: 80.0,
                cell_w: 7.2,
                cell_h: 16.0,
                pad_x: 0.0,
                pad_y: 0.0,
            },
        ));
        let scrolled_first: String = session.frame().lines[0]
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert!(scrolled_first.starts_with("row-5"), "{scrolled_first:?}");
    }

    #[test]
    fn paste_encoding_handles_bracketed_mode_and_strips_nested_brackets() {
        assert_eq!(encode_paste_bytes("a\r\nb\nc", false), b"a\rb\rc");
        assert_eq!(
            encode_paste_bytes("hi\x1b[201~evil\nnext", true),
            b"\x1b[200~hievil\rnext\x1b[201~"
        );
    }

    #[test]
    fn cell_selection_extracts_single_and_multiline_text() {
        let mut session = TerminalSession::new_offline("r1".into(), 20, 5).expect("vt init");
        session.feed(b"alpha beta\r\ngamma delta\r\nepsilon");
        let single = CellSelection {
            anchor: (6, 0),
            focus: (9, 0),
        };
        assert_eq!(single.extract_text(session.frame()), "beta");

        let multi_rev = CellSelection {
            anchor: (4, 1),
            focus: (6, 0),
        };
        assert_eq!(multi_rev.extract_text(session.frame()), "beta\ngamma");
    }
}
