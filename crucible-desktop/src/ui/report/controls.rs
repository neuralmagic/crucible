//! The row of controls a view declares above its body: selects, switches and ranges.

use crucible_view::{Choice, Control, Param};
use rune::{Cursor, Drag, El, Phase, Tx, col, el, row, text};
use rune_kit::{Select, Spinner, Switch};

use crate::App;
use crate::report::shown::Shown;
use crate::ui::Paint;
use crate::ui::report::Slot;
use crate::ui::report::axis::unit;
use crate::ui::report::figures::stepped;

/// How wide a range's track is drawn.
const TRACK: f32 = 160.0;
/// How wide a select's field is drawn.
const FIELD: f32 = 180.0;

/// The shown report's controls, or `None` when its last view declared none.
pub(crate) fn controls<S: Slot>(shown: &Shown, p: &Paint, layer: &mut Vec<El>) -> Option<El> {
    let declared = shown.controls();
    if declared.is_empty() {
        return None;
    }
    let mut bar = row()
        .key("report-controls")
        .w_full()
        .gap(18.0)
        .flex_wrap()
        .center_y();
    for control in declared {
        let id = control.id();
        let widget = match (control, shown.value(control)) {
            (Control::Select { options, .. }, Param::Select(value)) => {
                select::<S>(id, control.label(), options, &value, shown, p, layer)
            }
            (Control::Toggle { .. }, Param::Toggle(on)) => toggle::<S>(id, control.label(), on, p),
            (Control::Range { min, max, step, .. }, Param::Range(value)) => {
                range::<S>(id, control.label(), [*min, *max], *step, value, p)
            }
            _ => continue,
        };
        bar = bar.child(
            row()
                .key(format!("report-control-{id}"))
                .gap(8.0)
                .center_y()
                .child(
                    text(control.label().to_string())
                        .font(p.k.ty.small_medium)
                        .color(p.c.text_muted),
                )
                .child(widget),
        );
    }
    if shown.pending() {
        bar = bar.child(
            row()
                .key("report-pending")
                .gap(6.0)
                .center_y()
                .child(Spinner::new().size(12.0).color(p.c.text_faint).build(p.k))
                .child(
                    text("Updating\u{2026}")
                        .font(p.k.ty.small)
                        .color(p.c.text_faint),
                ),
        );
    }
    Some(bar)
}

/// Sets the control `id` and builds the report again.
fn set_control<S: Slot>(app: &mut App, id: &str, value: Param) {
    S::shown_mut(app).set(id, value);
    S::ask(app);
}

fn select<S: Slot>(
    id: &str,
    label: &str,
    options: &[Choice],
    value: &str,
    shown: &Shown,
    p: &Paint,
    layer: &mut Vec<El>,
) -> El {
    let labels: Vec<&str> = options.iter().map(|choice| choice.label.as_str()).collect();
    let current = options
        .iter()
        .find(|choice| choice.value == value)
        .map(|choice| choice.label.as_str());
    let (opened, closed, chosen) = (id.to_string(), id.to_string(), id.to_string());
    let choices = options.to_vec();
    Select::new(format!("report-select-{id}"), &labels)
        .label(label.to_string())
        .current(current)
        .width(FIELD)
        .open(shown.choosing.as_deref() == Some(id))
        .on_toggle(move |app: &mut App| {
            let shown = S::shown_mut(app);
            shown.choosing = match shown.choosing.take() {
                Some(open) if open == opened => None,
                _ => Some(opened.clone()),
            };
        })
        .on_close(move |app: &mut App| {
            let shown = S::shown_mut(app);
            if shown.choosing.as_deref() == Some(closed.as_str()) {
                shown.choosing = None;
            }
        })
        .on_choose(move |app: &mut App, picked: &str, _: &mut Tx| {
            if let Some(choice) = choices.iter().find(|choice| choice.label == picked) {
                set_control::<S>(app, &chosen, Param::Select(choice.value.clone()));
            }
        })
        .build(p.k, layer)
}

fn toggle<S: Slot>(id: &str, label: &str, on: bool, p: &Paint) -> El {
    let set = id.to_string();
    Switch::new(on)
        .label(label.to_string())
        .hide_label()
        .on_toggle(move |app: &mut App| set_control::<S>(app, &set, Param::Toggle(!on)))
        .build(p.k)
        .key(format!("report-switch-{id}"))
}

/// A track the reader drags along; the plugin runs again when the drag ends.
fn range<S: Slot>(
    id: &str,
    label: &str,
    [min, max]: [f64; 2],
    step: f64,
    value: f64,
    p: &Paint,
) -> El {
    let span = max - min;
    let frac = unit((value - min) / span, 0.0);
    let set = id.to_string();
    let track = el()
        .key(format!("report-range-{id}"))
        .role("slider")
        .label(label.to_string())
        .w(TRACK)
        .h(20.0)
        .mx(7.0)
        .cursor(Cursor::Pointer)
        .on_drag(move |app: &mut App, drag: &mut Drag, tx: &mut Tx| {
            tx.instant();
            let width = drag.w.max(1.0);
            let along = |x: f32| f64::from((x / width).clamp(0.0, 1.0));
            match drag.phase {
                Phase::Down => {
                    drag.data = drag.x;
                    S::shown_mut(app).slide(&set, min + along(drag.x) * span);
                }
                Phase::Move => {
                    S::shown_mut(app).slide(&set, min + along(drag.data + drag.dx) * span);
                }
                Phase::Up if drag.cancelled() => S::shown_mut(app).cancel_slide(),
                Phase::Up => {
                    S::shown_mut(app).release(&set);
                    S::ask(app);
                }
            }
        })
        .child(
            col()
                .absolute(0.0, 8.0)
                .w(TRACK)
                .h(4.0)
                .radius(2.0)
                .fill(p.c.layer_02)
                .child(
                    el().w(TRACK * frac)
                        .h(4.0)
                        .radius(2.0)
                        .fill(p.c.text_accent),
                ),
        )
        .child(
            el().absolute(TRACK * frac - 7.0, 3.0)
                .size(14.0, 14.0)
                .radius(7.0)
                .fill(p.c.bg_base)
                .border(p.hair.max(1.5), p.c.text_accent),
        );
    row().gap(8.0).center_y().child(track).child(
        text(stepped(value, step))
            .key(format!("report-range-value-{id}"))
            .font(p.mono(11.0, 440.0))
            .color(p.c.text_base),
    )
}
