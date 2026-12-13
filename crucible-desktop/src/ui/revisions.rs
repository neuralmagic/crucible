//! The History pane: a draft's saves down a rail, and the diff of any two of them beside it.

use std::rc::Rc;

use crux::dto::{DraftChangedFile, DraftHistoryEntry, FileChange};
use rune::{Color, El, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::diff::{DiffMode, DiffView};
use rune_kit::{
    Button, ButtonVariant, ControlSize, FindBar, IconButton, IconButtonVariant, Loader,
    SegmentedControl,
};
use rune_theme_opencode::icons as oc;

use crate::live::LiveView;
use crate::revisions::{self, Fire, Landed, Placement, Range, Read};
use crate::ui::graph_find;
use crate::ui::history_find::{self, Hit};
use crate::ui::sidebar::age;
use crate::ui::{Paint, Tone, desk, flag, rail};
use crate::workspace::PaneKind;
use crate::{App, Selection};

const GUTTER: f32 = 20.0;
const LISTED: usize = 6;

pub(crate) fn history_view(app: &App, p: &Paint) -> El {
    let Some((draft, template)) = app.draft_target() else {
        return desk::note(
            "history-note",
            "No draft",
            "Draft this playbook from the Pack pane.",
            p,
        );
    };
    let read = app
        .remote
        .revisions
        .as_ref()
        .filter(|read| read.wanted.draft == draft);
    let loading = app.remote.revisions_sent.as_ref() != read.map(|read| &read.wanted);
    let read = match read.map(|read| &read.result) {
        None => {
            return col()
                .key("history-reading")
                .w_full()
                .grow(1.0)
                .center()
                .child(Loader::new().size(16.0).build(p.k));
        }
        Some(Err(_)) if template.is_some() => {
            return desk::note(
                "history-note",
                "No draft",
                "Draft this playbook from the Pack pane.",
                p,
            );
        }
        Some(Err(error)) => {
            return desk::note("history-note", "Could not read the draft", error, p);
        }
        Some(Ok(read)) => read,
    };
    let ran = app
        .remote
        .revisions_sent
        .as_ref()
        .and_then(|wanted| wanted.ran);
    let now = match &*app.remote.live {
        LiveView::Ready { now, .. } => Some(*now),
        LiveView::Loading | LiveView::Unavailable(_) => None,
    };

    col()
        .key("history")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .child(toolbar(read, loading, app, p))
        .child(
            row()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(saves(read, ran, now, app, p))
                .child(rail::handle(PaneKind::History, app, p))
                .child(diff(read, app, p)),
        )
}

fn toolbar(read: &Read, loading: bool, app: &App, p: &Paint) -> El {
    let (added, removed) = revisions::totals(&read.diff);
    let (older, newer) = revisions::neighbours(&read.history, read.range);
    let step = |glyph, says: &'static str, to: Option<Range>, key: &'static str| {
        IconButton::new(glyph)
            .variant(IconButtonVariant::GhostMuted)
            .label(says)
            .help(says)
            .disabled(to.is_none())
            .on_press(move |app: &mut App| {
                if let Some(to) = to {
                    app.pick_range(to);
                }
            })
            .build(p.k)
            .key(key)
    };
    let split = app.remote.revisions_diff.mode() == DiffMode::Split;
    let range = row()
        .h(28.0)
        .gap(8.0)
        .center_y()
        .child(
            text(read.range.label())
                .font(p.mono(13.0, 600.0))
                .color(p.c.text_base)
                .key("history-range"),
        )
        .child(
            text(format!("+{added}"))
                .font(p.mono(11.0, 500.0))
                .color(p.pass),
        )
        .child(
            text(format!("\u{2212}{removed}"))
                .font(p.mono(11.0, 500.0))
                .color(p.fail),
        )
        .children(loading.then(|| Loader::new().size(13.0).build(p.k)));
    let controls = row()
        .h(28.0)
        .gap(8.0)
        .center_y()
        .children(halves(read, p))
        .child(step(&oc::ARROW_LEFT, "Older save", older, "history-older"))
        .child(step(&oc::ARROW_RIGHT, "Newer save", newer, "history-newer"))
        .child(
            SegmentedControl::new(&["Unified", "Split"], Some(usize::from(split)))
                .label("Diff layout")
                .fit()
                .on_pick(|app: &mut App, i: usize, _: &mut Tx| {
                    app.remote.revisions_diff.set_mode(if i == 1 {
                        DiffMode::Split
                    } else {
                        DiffMode::Unified
                    });
                })
                .build(p.k)
                .key("history-mode"),
        )
        .child(
            IconButton::new(&oc::REFRESH)
                .variant(IconButtonVariant::GhostMuted)
                .label("Reload")
                .help("Reload")
                .on_press(|app: &mut App| app.reread_history())
                .build(p.k)
                .key("history-reread"),
        );
    row()
        .key("history-bar")
        .w_full()
        .gap(8.0)
        .flex_wrap()
        .justify_between()
        .child(range)
        .child(controls)
}

/// The two halves of a range that covers more than one save. When the middle save was
/// test-fired, the half its verdict rules out is the muted one.
fn halves(read: &Read, p: &Paint) -> Option<El> {
    let (older, newer) = revisions::halves(&read.history, read.range)?;
    let middle = older.to;
    let passed = revisions::verdict(&read.fires, middle);
    let half = |range: Range, ruled_out: bool, key: &'static str| {
        let says = match (passed, ruled_out) {
            (Some(true), true) => format!("v{middle} passed, so the change is after it"),
            (Some(false), true) => format!("v{middle} failed, so the change is before it"),
            _ => format!("Narrow to {}", range.label()),
        };
        Button::new(range.label())
            .variant(if ruled_out {
                ButtonVariant::GhostMuted
            } else {
                ButtonVariant::Neutral
            })
            .control_size(ControlSize::Small)
            .help(says)
            .on_press(move |app: &mut App| app.pick_range(range))
            .build(p.k)
            .key(key)
    };
    Some(
        row()
            .key("history-bisect")
            .gap(4.0)
            .center_y()
            .child(icon(&oc::FORK, 13.0).color(p.c.icon_faint).help("Bisect"))
            .child(half(older, passed == Some(true), "history-older-half"))
            .child(half(newer, passed == Some(false), "history-newer-half")),
    )
}

fn saves(read: &Read, ran: Option<i64>, now: Option<i64>, app: &App, p: &Paint) -> El {
    let mut list = col()
        .key("history-saves")
        .w(rail::width(PaneKind::History, app))
        .h_full()
        .min_h(0.0)
        .padding(6.0)
        .radius(p.k.radius.lg)
        .fill(p.c.layer_01)
        .border(p.hair, p.c.border_muted)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(8.0);
    let last = read.history.len().saturating_sub(1);
    for (i, entry) in read.history.iter().enumerate() {
        let landed = read.landed.get(i).cloned().unwrap_or_default();
        list = list.child(save_row(
            entry,
            &landed,
            read,
            Ends {
                first: i == 0,
                last: i == last,
            },
            ran == Some(entry.version),
            now,
            p,
        ));
    }
    list
}

#[derive(Clone, Copy)]
struct Ends {
    first: bool,
    last: bool,
}

fn save_row(
    entry: &DraftHistoryEntry,
    landed: &Landed,
    read: &Read,
    ends: Ends,
    ran: bool,
    now: Option<i64>,
    p: &Paint,
) -> El {
    let version = entry.version;
    let range = read.range;
    let place = revisions::placement(range, version);
    let picked = matches!(place, Placement::From | Placement::To);
    let show = revisions::single(&read.history, version);
    let who = entry.created_by.as_deref().unwrap_or("unknown");
    let when = match (landed.at, now) {
        (Some(at), Some(now)) => age(at, now),
        _ => String::new(),
    };

    let mut head = row().w_full().gap(6.0).center_y().h(20.0).child(
        text(format!("v{version}")).font(p.mono(12.0, 600.0)).color(
            if place == Placement::Outside {
                p.c.text_muted
            } else {
                p.c.text_base
            },
        ),
    );
    if let Some(oid) = entry.commit_oid.as_deref() {
        let short = &oid[..oid.len().min(7)];
        head = head.child(
            text(short.to_string())
                .font(p.mono(10.5, 400.0))
                .color(p.c.text_faint)
                .help(oid.to_string()),
        );
    }
    if let Some(fire) = read.fires.iter().find(|fire| fire.version == version) {
        head = head.children(fired(fire, &read.fires, p));
    }
    if entry.schema_digest.is_none() {
        head = head.child(
            flag("broken", Tone::Danger, None, p).help(match entry.diagnostics {
                1 => "1 diagnostic".to_string(),
                n => format!("{n} diagnostics"),
            }),
        );
    }
    if ran {
        head = head.child(
            text("this run".to_string())
                .font(p.mono(9.5, 500.0))
                .color(p.accent)
                .min_w(0.0)
                .truncate(),
        );
    }
    head = head
        .child(el().grow(1.0))
        .child(end(
            "from",
            place == Placement::From,
            Range {
                from: Some(version),
                to: range.to,
            },
            version,
            p,
        ))
        .child(end(
            "to",
            place == Placement::To,
            match range.from {
                Some(from) => Range {
                    from: Some(from),
                    to: version,
                },
                None => show,
            },
            version,
            p,
        ));

    let body = col()
        .grow(1.0)
        .min_w(0.0)
        .pb(8.0)
        .gap(2.0)
        .child(head)
        .children(
            entry
                .message
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .map(|msg| {
                    text(msg.to_string())
                        .font(p.k.ty.small)
                        .color(p.c.text_muted)
                        .truncate()
                }),
        )
        .child(
            text(if when.is_empty() {
                who.to_string()
            } else {
                format!("{who} \u{b7} {when}")
            })
            .font(p.k.ty.small)
            .color(p.c.text_faint)
            .truncate()
            .help(landed.label.clone()),
        )
        .child(changes(entry.changes.as_deref(), p));

    row()
        .key(format!("history-save-{version}"))
        .role("button")
        .label(format!("v{version}"))
        .w_full()
        .pr(6.0)
        .items_stretch()
        .radius(p.k.radius.md)
        .fill(if picked {
            p.c.pressed
        } else {
            Color::TRANSPARENT
        })
        .hover(p.c.hover)
        .hover_group()
        .focusable(true)
        .on_press(move |app: &mut App| app.pick_range(show))
        .child(gutter(range, version, place, ends, p))
        .child(body)
}

/// A save's stretch of the line through the saves: solid where it runs inside the range.
fn gutter(range: Range, version: i64, place: Placement, ends: Ends, p: &Paint) -> El {
    let (low, high) = match range.from {
        Some(from) => (from.min(range.to), from.max(range.to)),
        None => (range.to, range.to),
    };
    let segment = |inside: bool, hidden: bool| {
        el().w(if inside { 2.0 } else { 1.0 }).fill(if hidden {
            Color::TRANSPARENT
        } else if inside {
            p.accent
        } else {
            p.c.border_base
        })
    };
    let node = match place {
        Placement::To => el()
            .size(11.0, 11.0)
            .radius(5.5)
            .fill(p.accent)
            .border(2.0, p.c.layer_01),
        Placement::From => el()
            .size(11.0, 11.0)
            .radius(5.5)
            .fill(p.c.layer_01)
            .border(2.0, p.accent),
        Placement::Inside => el().size(7.0, 7.0).radius(3.5).fill(p.accent),
        Placement::Outside => el()
            .size(7.0, 7.0)
            .radius(3.5)
            .fill(p.c.layer_01)
            .border(1.0, p.c.text_faint),
    };
    col()
        .w(GUTTER)
        .items_center()
        .child(segment(version >= low && version < high, ends.first).h(5.0))
        .child(col().h(11.0).center().child(node))
        .child(segment(version > low && version <= high, ends.last).grow(1.0))
}

fn fired(fire: &Fire, fires: &[Fire], p: &Paint) -> Option<El> {
    let passed = revisions::verdict(fires, fire.version)?;
    let says = if passed {
        "Open the test-fire that passed"
    } else {
        "Open the test-fire that failed"
    };
    let key = fire.key.clone();
    Some(
        row()
            .key(format!("history-fire-{}", fire.version))
            .role("button")
            .label(says)
            .help(says)
            .size(18.0, 18.0)
            .center()
            .radius(9.0)
            .hover(p.c.hover)
            .on_press(move |app: &mut App| {
                if let Some(launch) = app.remote.live.launch(&key).cloned() {
                    app.select(Selection::launch(&launch));
                }
            })
            .child(
                icon(
                    if passed {
                        &oc::CIRCLE_CHECK
                    } else {
                        &oc::CIRCLE_X
                    },
                    14.0,
                )
                .color(if passed { p.pass } else { p.fail }),
            ),
    )
}

/// One end of the range. An end the range is not at shows only under the pointer.
fn end(label: &'static str, on: bool, range: Range, version: i64, p: &Paint) -> El {
    let chip = row()
        .key(format!("history-{label}-{version}"))
        .role("button")
        .label(format!("Compare {label} v{version}"))
        .h(18.0 * p.k.text_scale())
        .px(7.0)
        .center_y()
        .radius(999.0)
        .fill(if on {
            p.c.bg_accent
        } else {
            Color::TRANSPARENT
        })
        .border(p.hair, if on { p.accent } else { p.c.border_muted })
        .hover(p.c.hover)
        .on_press(move |app: &mut App| app.pick_range(range))
        .child(
            text(label.to_string())
                .font(p.mono(9.5, 500.0))
                .color(if on {
                    p.c.text_contrast
                } else {
                    p.c.text_faint
                }),
        );
    if on {
        chip
    } else {
        chip.group_opacity(0.0, 1.0)
    }
}

fn changes(changes: Option<&[DraftChangedFile]>, p: &Paint) -> El {
    let faint = |says: &str| {
        text(says.to_string())
            .font(p.mono(10.5, 400.0))
            .color(p.c.text_faint)
    };
    let Some(changes) = changes else {
        return faint("changes unknown");
    };
    if changes.is_empty() {
        return faint("no file changes");
    }
    let mut list = col().w_full().gap(1.0).pt(2.0);
    for file in changes.iter().take(LISTED) {
        let (letter, ink) = match file.change {
            FileChange::Added => ("A", p.pass),
            FileChange::Removed => ("D", p.fail),
            FileChange::Modified => ("M", p.live),
        };
        list = list.child(
            row()
                .w_full()
                .gap(6.0)
                .child(
                    text(letter.to_string())
                        .font(p.mono(10.5, 600.0))
                        .color(ink)
                        .w(9.0),
                )
                .child(
                    text(file.path.clone())
                        .font(p.mono(10.5, 400.0))
                        .color(p.c.text_muted)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate_head()
                        .help_when_truncated(file.path.clone()),
                ),
        );
    }
    if changes.len() > LISTED {
        list = list.child(faint(&format!("+{} more", changes.len() - LISTED)));
    }
    list
}

fn diff(read: &Read, app: &App, p: &Paint) -> El {
    if read.diff.files.is_empty() {
        return col().grow(1.0).min_w(0.0).child(desk::note(
            "history-note",
            "No file changes",
            "",
            p,
        ));
    }
    let found = Rc::new(history_find::hits(
        &app.remote.revisions_diff,
        app.remote.history_find.text.trim(),
    ));
    let active = app.remote.history_found.filter(|at| *at < found.len());
    let shown = Rc::clone(&found);
    col()
        .key("history-diff-frame")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .radius(p.k.radius.lg)
        .fill(p.c.layer_01)
        .border(p.hair, p.c.border_muted)
        .clip_rounded(p.k.radius.lg)
        .child(find_bar(&found, app, p))
        .child(
            DiffView::new(
                |app: &App| &app.remote.revisions_diff,
                |app: &mut App| &mut app.remote.revisions_diff,
            )
            .key("history-diff")
            .marks(move |_: &App, file, at| history_find::marks(&shown, active, file, at))
            .build(app, p.k),
        )
}

fn find_bar(found: &Rc<Vec<Hit>>, app: &App, p: &Paint) -> El {
    let total = found.len();
    let found = Rc::clone(found);
    row().key("history-find-row").w_full().padding(6.0).child(
        FindBar::new(&app.remote.history_find)
            .width(Some(p.k.text_size(300.0)))
            .placeholder("Find in changes")
            .input_key("history-find")
            .matches(app.remote.history_found.filter(|at| *at < total), total)
            .on_edit(|app: &mut App| &mut app.remote.history_find)
            .on_change(|app: &mut App, _: &mut Tx| app.remote.history_found = None)
            .on_step(move |app: &mut App, forward, tx: &mut Tx| {
                let at = graph_find::step(app.remote.history_found, total, forward);
                app.remote.history_found = at;
                if let Some(hit) = at.and_then(|at| found.get(at)) {
                    app.remote
                        .revisions_diff
                        .scroll_to_line(hit.file, hit.at, tx);
                }
            })
            .on_close(|app: &mut App, _: &mut Tx| {
                app.remote.history_find = rune::TextEdit::default();
                app.remote.history_found = None;
            })
            .build(p.k),
    )
}
