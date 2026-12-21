//! The launch sheet: a registered playbook's params schema as a form, its ceilings, and the
//! button that starts it.

use std::collections::BTreeSet;

use rune::{El, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, Combobox, ComboboxEvent, ComboboxOption, ComboboxState, ControlSize,
    DescriptionList, Dialog, Field, Loader, SegmentedControl, Select, Switch, TextArea, TextInput,
};
use rune_theme_opencode::icons as oc;

use crate::form::{Answer, Confirmation, Kind, Scale, duration, minutes};
use crate::live::Target;
use crate::ui::desk::{field, pills};
use crate::ui::{Paint, Tone};
use crate::{App, Launcher, Stage};

/// The sheet's width, its side padding, and the width its fields fill.
const SHEET: f32 = 520.0;
const PAD: f32 = 20.0;
const INNER: f32 = SHEET - 2.0 * PAD;
/// How far a gated field sits in from the switch that enables it: its rule and the gap after.
const RULE: f32 = 2.0;
const INDENT: f32 = RULE + 10.0;
/// The tallest the form gets before it scrolls, and how much it gives up while a refusal shows
/// under it: the sheet does not scroll, so anything taller than the window is cut off.
const BODY: f32 = 520.0;
const REFUSAL: f32 = 72.0;

/// Which of the form's text fields an edit goes to.
#[derive(Clone, Copy)]
enum Slot {
    Answer(usize),
    Cost,
    Time,
    Queue,
    Model,
}

/// The form's edit for `slot`, or a scratch edit once the form has closed.
fn edit(app: &mut App, slot: Slot) -> &mut TextEdit {
    if let Some(launcher) = app.remote.launcher.as_mut() {
        let found = match slot {
            Slot::Answer(i) => match launcher.answers.get_mut(i) {
                Some(Answer::Text(edit)) => Some(edit.as_mut()),
                _ => None,
            },
            Slot::Cost => Some(&mut launcher.cost),
            Slot::Time => Some(&mut launcher.time),
            Slot::Queue => Some(&mut launcher.queue),
            Slot::Model => Some(&mut launcher.runs_on.model),
        };
        if let Some(edit) = found {
            return edit;
        }
    }
    &mut app.scratch
}

/// The Launch button for `playbook`, when it is registered or the shown run is its draft's.
pub(crate) fn launch_button(app: &App, playbook: &str, p: &Paint) -> Option<El> {
    let target = app.launch_target(playbook)?;
    Some(
        Button::new("Launch")
            .variant(ButtonVariant::Submit)
            .on_press(move |app: &mut App| app.open_launcher(target.clone()))
            .build(p.k)
            .key("open-launcher"),
    )
}

/// Writes the shown failed run up for a coding agent and copies it.
pub(crate) fn fix_button(app: &App, p: &Paint) -> Option<El> {
    let launch = app.selected_live()?;
    let detail = app.selected_detail()?;
    if launch.status.is_running() || detail.verdict == crate::model::Verdict::Valid {
        return None;
    }
    app.draft_target()?;
    Some(
        Button::new("Fix with agent")
            .variant(ButtonVariant::Neutral)
            .on_press_tx(|app: &mut App, tx: &mut rune::Tx| {
                if let Some(brief) = app.hand_off(None) {
                    tx.copy(brief);
                }
            })
            .build(p.k)
            .help("Copy a brief for a coding agent to fix the pack and rerun")
            .key("fix-with-agent"),
    )
}

/// The Rerun button for a finished run that did not pass.
pub(crate) fn rerun_button(app: &App, p: &Paint) -> Option<El> {
    app.rerunnable()?;
    if app.selected_detail()?.verdict == crate::model::Verdict::Valid {
        return None;
    }
    Some(
        Button::new("Rerun")
            .variant(ButtonVariant::Neutral)
            .on_press(|app: &mut App| app.open_rerun(Vec::new()))
            .build(p.k)
            .help("Run what did not pass again, reusing what did")
            .key("open-rerun"),
    )
}

/// The sheet, mounted as an overlay while a form is open.
pub(crate) fn sheet(app: &App, p: &Paint, layer: &mut Vec<El>) {
    let Some(launcher) = &app.remote.launcher else {
        return;
    };
    let body = match &launcher.stage {
        Stage::Reading => row()
            .gap(8.0)
            .center_y()
            .py(12.0)
            .child(Loader::new().size(14.0).build(p.k))
            .child(
                text("Reading the params schema\u{2026}")
                    .font(p.k.ty.ui)
                    .color(p.c.text_muted),
            ),
        Stage::Failed(error) => problem(error, p),
        Stage::Ready | Stage::Sending
            if launcher.target.branch().is_some() && launcher.digest.is_none() =>
        {
            el()
        }
        Stage::Ready | Stage::Sending => form(app, p, layer),
    };
    let blocked = launcher.rerun.as_ref().and_then(|r| r.blocked()).is_some()
        || (launcher.target.branch().is_some() && launcher.digest.is_none());
    let (verb, going) = if launcher.rerun.is_some() {
        ("Rerun", "Rerunning\u{2026}")
    } else if launcher.schedule.is_some() {
        ("Save schedule", "Saving\u{2026}")
    } else {
        ("Launch", "Launching\u{2026}")
    };
    let sending = launcher.stage == Stage::Sending;
    let ready = matches!(launcher.stage, Stage::Ready | Stage::Sending);
    let launch = if sending {
        Button::new(going)
            .variant(ButtonVariant::Loading)
            .disabled(true)
    } else {
        Button::new(verb)
            .variant(ButtonVariant::Submit)
            .disabled(!ready || blocked)
            .on_press(|app: &mut App| app.submit_launch())
    };
    let refresh = (launcher.rerun.is_none()
        && launcher.schedule.is_none()
        && crate::form::refreshable(&launcher.fields))
    .then(|| {
        Button::new("Refresh options")
            .variant(ButtonVariant::Neutral)
            .disabled(!ready || sending)
            .on_press(|app: &mut App| app.submit_refresh())
            .build(p.k)
            .key("launcher-refresh")
    });
    let editing = launcher
        .schedule
        .as_ref()
        .is_some_and(|s| s.stored.is_some());
    let title = match (&launcher.target, &launcher.rerun) {
        (target, Some(_)) => format!("Rerun {}", target.id()),
        (target, None) if editing => format!("Edit schedule of {}", target.id()),
        (Target::Draft(id) | Target::DraftBranch { id, .. }, None) => format!("Launch draft {id}"),
        (Target::Playbook(id), None) => format!("Launch {id}"),
    };
    let body = col()
        .key("launcher-body")
        .w_full()
        .max_h(if launcher.refusal.is_some() {
            BODY - REFUSAL
        } else {
            BODY
        })
        .px(PAD)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(8.0)
        .children(draft_version(app, p, layer))
        .child(body);
    let overlay_start = layer.len();
    Dialog::new("launcher", title)
        .open(true)
        .fit()
        .width(SHEET)
        .on_close(|app: &mut App| app.remote.launcher = None)
        .child(p.k.scroll_bar(body).w_full())
        .child(
            col()
                .w_full()
                .children(launcher.refusal.as_ref().map(|why| {
                    row()
                        .key("launcher-refusal")
                        .w_full()
                        .px(PAD)
                        .pt(8.0)
                        .child(problem(why, p))
                })),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .px(PAD)
                .pt(8.0)
                .pb(16.0)
                .children(refresh)
                .child(el().grow(1.0))
                .child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|app: &mut App| app.remote.launcher = None)
                        .build(p.k)
                        .key("launcher-cancel"),
                )
                .child(launch.build(p.k).key("launcher-send")),
        )
        .build(p.k, layer);
    let motion = rune::SpringPair::new(rune::Spring::new(0.18, 0.0), rune::Spring::new(0.14, 0.0));
    for (index, overlay) in layer[overlay_start..].iter_mut().enumerate() {
        let fade = rune::Transition::opacity();
        let transition = if index == 0 {
            fade
        } else {
            fade.combined(rune::Transition::scale(0.98))
        };
        *overlay = std::mem::replace(overlay, el()).transition(transition.springs(motion));
    }
}

fn problem(message: &str, p: &Paint) -> El {
    let s = p.tone(Tone::Danger);
    row()
        .w_full()
        .gap(8.0)
        .px(10.0)
        .py(8.0)
        .radius(p.k.radius.md)
        .fill(s.bg)
        .border(p.hair, s.border)
        .child(icon(&oc::WARNING, 14.0).color(s.icon))
        .child(
            text(message.to_string())
                .font(p.k.ty.ui)
                .color(s.fg)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
}

fn label(name: &str, about: &str, required: bool, p: &Paint) -> El {
    let mut row_ = row().gap(4.0).center_y().child(
        text(name.to_string())
            .font(p.k.ty.ui_medium)
            .color(p.c.text_base),
    );
    if required {
        row_ = row_.child(el().size(5.0, 5.0).radius(2.5).fill(p.c.bg_accent));
    }
    col()
        .w_full()
        .gap(2.0)
        .child(row_)
        .children((!about.is_empty()).then(|| {
            text(about.to_string())
                .font(p.k.ty.small)
                .color(p.c.text_muted)
                .w_full()
                .wrap()
        }))
}

/// What a rerun reuses and dispatches again, or why it cannot go yet.
fn rerun_summary(rerun: &crate::studio::Rerun, p: &Paint) -> El {
    let from = if rerun.from.is_empty() {
        "what did not pass".to_string()
    } else {
        rerun.from.join(", ")
    };
    let mut summary = col().w_full().gap(10.0).key("rerun-summary").child(
        facts("rerun-what", "Rerun", p)
            .item("Run", rerun.run.clone())
            .item("From", from)
            .build(p.k),
    );
    match &rerun.preview {
        None => {
            summary = summary.child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(Loader::new().size(14.0).build(p.k))
                    .child(
                        text("Reading what the rerun reuses\u{2026}")
                            .font(p.k.ty.ui)
                            .color(p.c.text_muted),
                    ),
            );
        }
        Some(Err(error)) => summary = summary.child(problem(error, p)),
        Some(Ok(preview)) => {
            let reused = preview
                .reused
                .iter()
                .map(|task| task.task.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            summary = summary.child(
                facts("rerun-plan", "What the rerun does", p)
                    .item(
                        "Reuses",
                        if reused.is_empty() {
                            "nothing".to_string()
                        } else {
                            format!("{reused} (${:.2})", preview.reused_usd)
                        },
                    )
                    .item("Runs", preview.rerun.join(", "))
                    .build(p.k),
            );
            if !preview.changed.is_empty() {
                summary = summary
                    .child(problem(
                        &format!(
                            "Changed since the run, so they cannot be reused: {}",
                            preview.changed.join(", ")
                        ),
                        p,
                    ))
                    .child(
                        row().child(
                            Button::new("Rerun those too")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|app: &mut App| app.widen_rerun())
                                .build(p.k)
                                .key("rerun-widen"),
                        ),
                    );
            }
        }
    }
    summary
}

fn facts(key: &str, label: &str, p: &Paint) -> DescriptionList {
    DescriptionList::new()
        .key(key)
        .label(label)
        .control_size(ControlSize::Regular)
        .label_width(p.k.text_size(70.0))
}

/// The form's answer to field `i`.
fn answer_at(app: &mut App, i: usize) -> Option<&mut Answer> {
    app.remote.launcher.as_mut()?.answers.get_mut(i)
}

/// The choice that switches an open list to a typed value; never sent.
const OTHER: &str = "Other\u{2026}";

fn form(app: &App, p: &Paint, layer: &mut Vec<El>) -> El {
    let Some(launcher) = &app.remote.launcher else {
        return el();
    };
    if let Some(rerun) = &launcher.rerun {
        return col()
            .w_full()
            .gap(16.0)
            .pt(4.0)
            .child(rerun_summary(rerun, p))
            .child(el().h(p.hair).w_full().fill(p.lines.seam))
            .child(runs_on(app, p, layer))
            .child(ceilings(app, p));
    }
    let answers = &launcher.answers;
    let mut fields = col().w_full().gap(14.0);
    for (i, field) in launcher.fields.iter().enumerate() {
        if !field.shown(&launcher.fields, answers) {
            continue;
        }
        let enabled = field.enabled(&launcher.fields, answers);
        let held = answers.get(i);
        let answer = held.map_or("", Answer::text);
        let buffer = match held {
            Some(Answer::Text(edit)) => edit.as_ref(),
            _ => &app.scratch,
        };
        let issue = launcher
            .problems
            .iter()
            .find(|(at, _)| *at == i && enabled)
            .map(|(_, why)| why.clone());
        let gated = field.offer.gate.is_some();
        let width = if gated { INNER - INDENT } else { INNER };
        let typed = |id: String| {
            TextInput::new(buffer)
                .placeholder(field.placeholder(&launcher.fields, answers))
                .width(Some(width))
                .invalid(issue.is_some())
                .on_edit(move |app: &mut App| edit(app, Slot::Answer(i)))
                .build(p.k)
                .key(id)
        };
        let offered = field.offered(&launcher.fields, answers);
        let control = match (&field.kind, offered) {
            (Kind::File(_), _) => file_pick(app, i, &field.name, issue.is_some(), width, p),
            (Kind::Multiline | Kind::Json(_), _) => TextArea::new(buffer)
                .placeholder(field.placeholder(&launcher.fields, answers))
                .rows(8)
                .width(Some(width))
                .invalid(issue.is_some())
                .on_edit(move |app: &mut App| edit(app, Slot::Answer(i)))
                .build(p.k)
                .key(format!("launch-param-{}", field.name)),
            (Kind::Bool, _) => Switch::new(matches!(held, Some(Answer::Flag(true))))
                .label(field.name.clone())
                .hide_label()
                .on_toggle(move |app: &mut App| {
                    if let Some(Answer::Flag(on)) = answer_at(app, i) {
                        *on = !*on;
                    }
                })
                .build(p.k),
            (Kind::MultiChoice(values), _) => {
                let none = BTreeSet::new();
                let picks = match held {
                    Some(Answer::MultiChoice(picks)) => picks,
                    _ => &none,
                };
                if values.len() <= MOST_BUTTONS {
                    toggles(i, &field.name, values, picks, p)
                } else {
                    dropdown(launcher, i, &field.name, values, picks, width, p, layer)
                }
            }
            (Kind::Choice(values), _) if values.len() <= 4 && !field.offer.allow_other => {
                let mut picks: Vec<String> = Vec::new();
                let mut labels: Vec<String> = Vec::new();
                if field.picks_default() {
                    picks.push(String::new());
                    labels.push(field.default_label(&launcher.fields, answers));
                }
                picks.extend(values.iter().cloned());
                labels.extend(values.iter().cloned());
                let width = 110.0 * labels.len() as f32;
                SegmentedControl::new(&labels, picks.iter().position(|v| v == answer))
                    .label(field.name.clone())
                    .width(Some(width))
                    .on_pick(move |app: &mut App, pick: usize, _: &mut Tx| {
                        if let Some(value) = picks.get(pick) {
                            *edit(app, Slot::Answer(i)) = TextEdit::new(value);
                        }
                    })
                    .build(p.k)
            }
            (_, Some(mut values)) => {
                let listed = values.iter().any(|v| v == answer);
                let other = field.offer.allow_other
                    && (launcher.typing.contains(&i) || (!answer.is_empty() && !listed));
                if field.offer.allow_other {
                    values.push(OTHER.to_string());
                }
                let defaulted = field.picks_default();
                if defaulted {
                    values.insert(0, field.default_label(&launcher.fields, answers));
                }
                let current = if other {
                    Some(OTHER.to_string())
                } else if defaulted && answer.is_empty() {
                    values.first().cloned()
                } else {
                    listed.then(|| answer.to_string())
                };
                let mut pick = row()
                    .key(format!("launch-choices-{}", field.name))
                    .w_full()
                    .gap(6.0)
                    .flex_wrap();
                for (n, value) in values.into_iter().enumerate() {
                    let chosen = current.as_deref() == Some(value.as_str());
                    pick = pick.child(
                        Button::new(value.clone())
                            .variant(if chosen {
                                ButtonVariant::Submit
                            } else {
                                ButtonVariant::Outline
                            })
                            .on_press(move |app: &mut App| {
                                let Some(launcher) = app.remote.launcher.as_mut() else {
                                    return;
                                };
                                let typing = value == OTHER;
                                if typing {
                                    launcher.typing.insert(i);
                                } else {
                                    launcher.typing.remove(&i);
                                }
                                let blank = typing || (defaulted && n == 0);
                                if let Some(slot) = launcher.answers.get_mut(i) {
                                    *slot = Answer::typed(if blank { "" } else { value.as_str() });
                                }
                            })
                            .build(p.k)
                            .key(format!("launch-choice-{}-{n}", field.name)),
                    );
                }
                col()
                    .w_full()
                    .gap(6.0)
                    .child(pick)
                    .children(other.then(|| typed(format!("launch-other-{}", field.name))))
            }
            _ => typed(format!("launch-param-{}", field.name)),
        };
        let about = match field.confirmation(&launcher.fields, answers) {
            Some(Confirmation::Needed(message)) => message,
            _ => match field.needs_one(&launcher.fields, answers) {
                Some(key) => format!(
                    "Applies when {key} has exactly one pick. {}",
                    field.description
                ),
                None => field.description.clone(),
            },
        };
        let mut block = col()
            .key(format!("field-{}", field.name))
            .w_full()
            .gap(6.0)
            .child(label(&field.name, &about, field.required, p))
            .child(Field::new().control(control).error_opt(issue).build(p.k));
        if !enabled {
            block = p.k.disabled_dim(block, true).inert();
        }
        if gated {
            block = row()
                .key(format!("gated-{}", field.name))
                .w_full()
                .gap(INDENT - RULE)
                .child(el().w(RULE).h_full().fill(p.lines.seam))
                .child(block.grow(1.0).min_w(0.0));
        }
        fields = fields.child(block);
    }
    if launcher.fields.is_empty() {
        fields = fields.child(
            text("This playbook takes no params.")
                .font(p.k.ty.ui)
                .color(p.c.text_muted),
        );
    }
    let editing = launcher
        .schedule
        .as_ref()
        .is_some_and(|s| s.stored.is_some());
    col()
        .w_full()
        .gap(16.0)
        .pt(4.0)
        .children((!editing).then(|| when(app, p)))
        .child(fields)
        .child(el().h(p.hair).w_full().fill(p.lines.seam))
        .child(runs_on(app, p, layer))
        .child(ceilings(app, p))
        .children(
            launcher
                .schedule
                .as_ref()
                .map(|s| schedule_fields(s, app, p)),
        )
}

/// The most choices of a pick-several field shown as buttons; a longer list is a dropdown.
const MOST_BUTTONS: usize = 5;

fn toggle(app: &mut App, i: usize, n: usize) {
    if let Some(Answer::MultiChoice(picks)) = answer_at(app, i)
        && !picks.remove(&n)
    {
        picks.insert(n);
    }
}

/// Every choice as a button that stays pressed while it is picked.
fn toggles(i: usize, name: &str, values: &[String], picks: &BTreeSet<usize>, p: &Paint) -> El {
    let buttons = values.iter().enumerate().map(|(n, value)| {
        let picked = picks.contains(&n);
        Button::new(value.clone())
            .variant(if picked {
                ButtonVariant::Submit
            } else {
                ButtonVariant::Outline
            })
            .pressed(picked)
            .on_press(move |app: &mut App| toggle(app, i, n))
            .build(p.k)
            .key(format!("launch-pick-{name}-{n}"))
    });
    row()
        .key(format!("launch-picks-{name}"))
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .children(buttons)
}

/// The choices as a filterable list that stays open while they are ticked, over a button per
/// pick that removes it.
#[allow(clippy::too_many_arguments)]
fn dropdown(
    launcher: &Launcher,
    i: usize,
    name: &str,
    values: &[String],
    picks: &BTreeSet<usize>,
    width: f32,
    p: &Paint,
    layer: &mut Vec<El>,
) -> El {
    let options: Vec<ComboboxOption> = values
        .iter()
        .enumerate()
        .map(|(n, value)| ComboboxOption::new(n.to_string(), value.clone()))
        .collect();
    let closed = ComboboxState::default();
    let ticked: BTreeSet<String> = picks.iter().map(usize::to_string).collect();
    let (ink, hairline) = (p.c.text_base, p.k.c.std_border);
    let list = Combobox::new(
        format!("launch-picks-{name}"),
        launcher.searches.get(&i).unwrap_or(&closed),
        &options,
        move |app: &mut App| match app.remote.launcher.as_mut() {
            Some(launcher) => launcher.searches.entry(i).or_default(),
            None => &mut app.provider_scratch,
        },
    )
    .label(name)
    .placeholder(match picks.len() {
        0 => "None picked".to_string(),
        n => format!("{n} picked"),
    })
    .search_placeholder("Filter")
    .width(width)
    .max_height(240.0)
    .show_check(false)
    .option_leading(move |option| {
        let on = ticked.contains(&option.id);
        Some(
            el().size(16.0, 16.0)
                .center()
                .radius(4.0)
                .border(1.0, if on { ink } else { hairline })
                .child(
                    icon(&oc::CHECK, 12.0)
                        .color(ink)
                        .opacity(if on { 1.0 } else { 0.0 }),
                ),
        )
    })
    .on_choose(move |app: &mut App, id: &str, _: &mut Tx| {
        if let Ok(n) = id.parse() {
            toggle(app, i, n);
        }
        // A choice closes the list; picking several needs it open.
        if let Some(launcher) = app.remote.launcher.as_mut() {
            launcher
                .searches
                .entry(i)
                .or_default()
                .step(ComboboxEvent::Toggle { current: Some(id) });
        }
    })
    .build(p.k, layer);
    let picked = picks.iter().filter_map(|n| {
        let (n, value) = (*n, values.get(*n)?);
        Some(
            Button::new(format!("{value}  ×"))
                .variant(ButtonVariant::Neutral)
                .on_press(move |app: &mut App| toggle(app, i, n))
                .build(p.k)
                .label(format!("Remove {value}"))
                .key(format!("launch-picked-{name}-{n}")),
        )
    });
    col()
        .w_full()
        .gap(8.0)
        .child(list)
        .children((!picks.is_empty()).then(|| row().w_full().gap(6.0).flex_wrap().children(picked)))
}

const CHOOSE: f32 = 84.0;

fn file_pick(app: &App, i: usize, name: &str, invalid: bool, width: f32, p: &Paint) -> El {
    let answer = app
        .remote
        .launcher
        .as_ref()
        .and_then(|launcher| match launcher.answers.get(i) {
            Some(Answer::Text(edit)) => Some(edit.as_ref()),
            _ => None,
        })
        .unwrap_or(&app.scratch);
    let title = name.to_string();
    row()
        .key(format!("launch-file-{name}"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            TextInput::new(answer)
                .width(Some(width - CHOOSE - 8.0))
                .invalid(invalid)
                .on_edit(move |app: &mut App| edit(app, Slot::Answer(i)))
                .build(p.k)
                .key(format!("launch-param-{name}")),
        )
        .child(
            Button::new("Choose")
                .variant(ButtonVariant::Neutral)
                .on_press_tx(move |_: &mut App, tx: &mut Tx| {
                    let options = rune::FileDialogOptions {
                        title: title.clone(),
                        ..Default::default()
                    };
                    tx.open_file(options, move |app: &mut App, result, _| match result {
                        Ok(Some(path)) => app.pick_param_file(i, &path),
                        Ok(None) => {}
                        Err(error) => {
                            if let Some(launcher) = app.remote.launcher.as_mut() {
                                launcher.refusal = Some(error.to_string());
                            }
                        }
                    });
                })
                .build(p.k)
                .w(CHOOSE)
                .key(format!("launch-choose-{name}")),
        )
}

/// Launch now, or save a schedule that launches on a cron.
fn when(app: &App, p: &Paint) -> El {
    if app.remote.launcher.as_ref().is_some_and(|launcher| {
        launcher
            .target
            .branch()
            .is_some_and(|branch| branch != "main")
    }) {
        return text("Run now · To schedule this draft, choose main.")
            .font(p.k.ty.small)
            .color(p.c.text_muted)
            .wrap();
    }
    let scheduled = app
        .remote
        .launcher
        .as_ref()
        .is_some_and(|l| l.schedule.is_some());
    SegmentedControl::new(&["Run now", "On a schedule"], Some(scheduled as usize))
        .label("When")
        .width(Some(INNER))
        .on_pick(|app: &mut App, i: usize, _: &mut Tx| {
            let owner = app.owners().into_iter().next().unwrap_or_default();
            if let Some(launcher) = &mut app.remote.launcher {
                launcher.schedule =
                    (i == 1).then(|| crate::admin::forms::ScheduleForm::new(&owner));
                launcher.refusal = None;
            }
        })
        .build(p.k)
        .key("launch-when")
}

/// The cron, its zone and the owner of a schedule.
fn schedule_fields(form: &crate::admin::forms::ScheduleForm, app: &App, p: &Paint) -> El {
    let mut owners = app.owners();
    if !form.owner.is_empty() && !owners.contains(&form.owner) {
        owners.insert(0, form.owner.clone());
    }
    let owners: Vec<(String, String)> = owners.into_iter().map(|o| (o.clone(), o)).collect();
    col()
        .key("schedule-fields")
        .w_full()
        .gap(12.0)
        .child(
            row()
                .w_full()
                .gap(12.0)
                .child(field(
                    "Cron",
                    TextInput::new(&form.cron)
                        .placeholder("0 9 * * MON-FRI")
                        .width(Some((INNER - 12.0) / 2.0))
                        .on_edit(|app: &mut App| {
                            match app
                                .remote
                                .launcher
                                .as_mut()
                                .and_then(|l| l.schedule.as_mut())
                            {
                                Some(form) => &mut form.cron,
                                None => &mut app.scratch,
                            }
                        })
                        .build(p.k)
                        .key("schedule-cron"),
                    p,
                ))
                .child(field(
                    "Time zone",
                    TextInput::new(&form.tz)
                        .placeholder("UTC")
                        .width(Some((INNER - 12.0) / 2.0))
                        .on_edit(|app: &mut App| {
                            match app
                                .remote
                                .launcher
                                .as_mut()
                                .and_then(|l| l.schedule.as_mut())
                            {
                                Some(form) => &mut form.tz,
                                None => &mut app.scratch,
                            }
                        })
                        .build(p.k)
                        .key("schedule-tz"),
                    p,
                )),
        )
        .child(field(
            "Owner",
            pills(
                "schedule-owner",
                &owners,
                Some(&form.owner),
                |app: &mut App, owner: &str| {
                    if let Some(form) = app
                        .remote
                        .launcher
                        .as_mut()
                        .and_then(|l| l.schedule.as_mut())
                    {
                        form.owner = owner.to_string();
                    }
                },
                p,
            ),
            p,
        ))
}

/// Where the launch runs: one line naming the target, provider and model, or, opened, the
/// pickers for each.
fn runs_on(app: &App, p: &Paint, layer: &mut Vec<El>) -> El {
    let Some(launcher) = &app.remote.launcher else {
        return el();
    };
    let form = &launcher.runs_on;
    let header = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(text("Runs on").font(p.k.ty.ui_medium).color(p.c.text_base))
        .child(
            text(form.summary())
                .font(p.k.ty.ui)
                .color(p.c.text_muted)
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            Button::new(if form.open { "Done" } else { "Change" })
                .variant(ButtonVariant::Neutral)
                .on_press(|app: &mut App| {
                    if let Some(launcher) = app.remote.launcher.as_mut() {
                        launcher.runs_on.open = !launcher.runs_on.open;
                    }
                })
                .build(p.k)
                .key("runs-on-toggle"),
        );
    let mut out = col().key("runs-on").w_full().gap(12.0).child(header);
    if !form.open {
        return out;
    }
    if !form.targets.is_empty() {
        let mut pills = row().key("launch-target").gap(6.0).flex_wrap();
        for choice in &form.targets {
            let on = form.target.as_deref() == Some(choice.value.as_str());
            let value = choice.value.clone();
            pills = pills.child(
                Button::new(choice.label.clone())
                    .variant(if on {
                        ButtonVariant::Submit
                    } else {
                        ButtonVariant::Outline
                    })
                    .on_press(move |app: &mut App| {
                        if let Some(launcher) = app.remote.launcher.as_mut() {
                            launcher.runs_on.target = Some(value.clone());
                        }
                    })
                    .build(p.k)
                    .help(choice.detail.clone())
                    .key(format!("launch-target-{}", choice.value)),
            );
        }
        out = out.child(field("Target", pills, p));
    }
    let options: Vec<rune_kit::ComboboxOption> = form
        .providers
        .iter()
        .map(|c| rune_kit::ComboboxOption {
            id: c.value.clone(),
            label: c.label.clone(),
            detail: c.detail.clone(),
            disabled: false,
        })
        .collect();
    let picker = rune_kit::Combobox::new(
        "launch-provider",
        &form.search,
        &options,
        |app: &mut App| match app.remote.launcher.as_mut() {
            Some(launcher) => &mut launcher.runs_on.search,
            None => &mut app.provider_scratch,
        },
    )
    .label("Agent")
    .current(Some(form.provider.as_str()))
    .search_placeholder("Filter providers")
    .width(INNER)
    .max_height(240.0)
    .on_choose(|app: &mut App, id: &str, _: &mut Tx| {
        if let Some(launcher) = app.remote.launcher.as_mut() {
            launcher.runs_on.provider = id.to_string();
            launcher.runs_on.search.close();
        }
    })
    .build(p.k, layer);
    let default_model = form.default_model();
    out.child(field("Agent", picker, p)).child(field(
        "Model",
        TextInput::new(&form.model)
            .placeholder(if default_model.is_empty() {
                "the provider's default"
            } else {
                default_model
            })
            .width(Some(INNER))
            .on_edit(|app: &mut App| edit(app, Slot::Model))
            .build(p.k)
            .key("launch-model"),
        p,
    ))
}

fn ceilings(app: &App, p: &Paint) -> El {
    let Some(launcher) = &app.remote.launcher else {
        return el();
    };
    let (cap_cost, cap_time) = &launcher.caps;
    let queue = col()
        .w_full()
        .gap(6.0)
        .child(label(
            "Max queue",
            "How long it may wait for cluster capacity before it fails. Waiting does not count against max time.",
            false,
            p,
        ))
        .child(
            TextInput::new(&launcher.queue)
                .placeholder("no limit")
                .width(Some((INNER - 12.0) / 2.0))
                .on_edit(|app: &mut App| edit(app, Slot::Queue))
                .build(p.k)
                .key("launch-queue"),
        );
    let ceilings = row()
        .w_full()
        .gap(12.0)
        .child(
            col()
                .grow(1.0)
                .gap(6.0)
                .child(label(
                    "Max cost",
                    &format!("At most ${cap_cost:.2}"),
                    true,
                    p,
                ))
                .child(
                    TextInput::new(&launcher.cost)
                        .placeholder("5.00")
                        .width(Some((INNER - 12.0) / 2.0))
                        .on_edit(|app: &mut App| edit(app, Slot::Cost))
                        .build(p.k),
                )
                .children((*cap_cost > 0.0).then(|| {
                    let scale = Scale::dollars(*cap_cost);
                    let asked = launcher
                        .cost
                        .text
                        .trim()
                        .trim_start_matches('$')
                        .parse()
                        .unwrap_or(0.0);
                    capped(
                        slider(
                            "launch-cost-slider",
                            "Max cost",
                            scale.frac(asked),
                            scale.steps(),
                            set_cost,
                            p,
                        ),
                        format!("${cap_cost:.2}"),
                        p,
                    )
                })),
        )
        .child(
            col()
                .grow(1.0)
                .gap(6.0)
                .child(label("Max time", &format!("At most {cap_time}"), true, p))
                .child(
                    TextInput::new(&launcher.time)
                        .placeholder("30m")
                        .width(Some((INNER - 12.0) / 2.0))
                        .on_edit(|app: &mut App| edit(app, Slot::Time))
                        .build(p.k),
                )
                .children(minutes(cap_time).map(|cap| {
                    let scale = Scale::minutes(cap);
                    let asked = minutes(&launcher.time.text).unwrap_or(0) as f64;
                    capped(
                        slider(
                            "launch-time-slider",
                            "Max time",
                            scale.frac(asked),
                            scale.steps(),
                            set_time,
                            p,
                        ),
                        cap_time.clone(),
                        p,
                    )
                })),
        );
    col().w_full().gap(12.0).child(ceilings).child(queue)
}

/// A slider with the cap it stops at beside its end.
fn capped(slider: El, cap: String, p: &Paint) -> El {
    row()
        .w((INNER - 12.0) / 2.0)
        .gap(8.0)
        .center_y()
        .child(row().grow(1.0).min_w(0.0).child(slider))
        .child(text(cap).font(p.k.ty.small).color(p.c.text_faint))
}

fn slider(key: &str, label: &str, frac: f32, steps: u32, set: fn(&mut App, f32), p: &Paint) -> El {
    rune_kit::Slider::new(key, frac.clamp(0.0, 1.0))
        .step(1.0 / steps.max(1) as f32)
        .label(label)
        .hide_label()
        .fill()
        .on_change(move |app: &mut App, frac, _| set(app, frac))
        .build(p.k)
}

fn set_cost(app: &mut App, frac: f32) {
    if let Some(launcher) = app.remote.launcher.as_mut() {
        let cost = Scale::dollars(launcher.caps.0).at(frac);
        launcher.cost = TextEdit::new(format!("{cost:.2}"));
    }
}

fn set_time(app: &mut App, frac: f32) {
    if let Some(launcher) = app.remote.launcher.as_mut()
        && let Some(cap) = minutes(&launcher.caps.1)
    {
        let time = Scale::minutes(cap).at(frac).round() as u64;
        launcher.time = TextEdit::new(duration(time));
    }
}

fn draft_version(app: &App, p: &Paint, layer: &mut Vec<El>) -> Option<El> {
    let launcher = app.remote.launcher.as_ref()?;
    let draft = launcher.draft.as_ref()?;
    let branch = launcher.target.branch()?;
    let mut section = col().w_full().gap(8.0).py(12.0);
    if !draft.remote.branches.is_empty() && launcher.rerun.is_none() && launcher.schedule.is_none()
    {
        let labels: Vec<&str> = draft
            .remote
            .branches
            .iter()
            .map(|branch| branch.name.as_str())
            .collect();
        section = section.child(text("Branch").font(p.k.ty.small).color(p.c.text_muted));
        section = section.child(
            Select::new("launch-branch", &labels)
                .label("Branch")
                .appearance(rune_kit::SelectAppearance::Field)
                .current(Some(branch))
                .width(INNER)
                .open(launcher.choosing_branch)
                .on_toggle(|app: &mut App| {
                    if let Some(launcher) = &mut app.remote.launcher
                        && launcher.stage != Stage::Sending
                    {
                        launcher.choosing_branch = !launcher.choosing_branch;
                    }
                })
                .on_close(|app: &mut App| {
                    if let Some(launcher) = &mut app.remote.launcher {
                        launcher.choosing_branch = false;
                    }
                })
                .on_choose(|app: &mut App, branch: &str, _: &mut Tx| {
                    app.choose_launch_branch(branch)
                })
                .build(p.k, layer),
        );
    }
    if launcher.rerun.is_some() || launcher.schedule.is_some() {
        section = section.child(
            text(format!("Branch: {branch}"))
                .font(p.k.ty.small)
                .color(p.c.text_muted),
        );
    }
    if launcher.stage != Stage::Reading
        && let Some(commit) = &draft.commit
    {
        section = section.child(
            text(format!(
                "Controller revision {}",
                crate::draft_versions::short_commit(commit)
            ))
            .font(p.k.ty.small)
            .color(p.c.text_muted),
        );
    }
    if !draft.remote.branches.is_empty() && launcher.rerun.is_none() && launcher.schedule.is_none()
    {
        let branch = branch.to_string();
        section = section.child(
            Button::new("Refresh revision")
                .variant(ButtonVariant::Ghost)
                .disabled(matches!(launcher.stage, Stage::Reading | Stage::Sending))
                .on_press(move |app: &mut App| app.choose_launch_branch(&branch))
                .build(p.k)
                .key("launch-refresh-revision"),
        );
    }
    if launcher.digest.is_none() && launcher.stage != Stage::Reading {
        section = section.child(problem(
            &format!("Cannot launch: {}", draft.diagnostics.join("; ")),
            p,
        ));
    }
    Some(section.key("launch-draft-version"))
}
