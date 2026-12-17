//! The runs page: every launch of one playbook stacked over a time axis, on a calendar, and as a
//! list, in UTC. Picking one opens its run.

use crate::history::Place;
use crate::ui::navigation::ViewLink;

use std::collections::HashSet;

use rune::{Color, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Button, ControlSize, TextInput};
use rune_theme_opencode::icons as oc;

use crate::live::{LivePlaybook, LiveView};
use crate::model::Verdict;
use crate::runs::{
    DAY, Day, Range, Summary, bins, calendar, date, day_label, day_spans, levels, month_labels,
    ticks, weeks_shown,
};
use crate::ui::Flight;
use crate::ui::desk;
use crate::ui::detail::{runs_note, stat};
use crate::ui::sidebar::{age, verdict_color, verdict_icon};
use crate::ui::skin::evangelion::art;
use crate::ui::skin::{Flair, History};
use crate::ui::theme::{bevel, hex};
use crate::ui::{Paint, SECTION, TITLE, live_mark, meter};
use crate::{App, RangeEdit, RunsTab, Selection};

const TRACK: f32 = 96.0;
const MARK: f32 = 10.0;
const MARK_GAP: f32 = 2.0;
const STEPS: usize = 64;
const SCALE: f32 = 22.0;
const HEAD: f32 = 22.0;
const DAYS: usize = 14;
const DAY_FIELD: f32 = 96.0;
const TOOLS: f32 = 30.0;
const FRESH: i64 = 3_600;
const DAY_LABEL: f32 = 0.07;
const CELL: f32 = 14.0;
const CELL_GAP: f32 = 3.0;
const WEEKS: (usize, usize) = (5, 12);
/// How far along the axis a mark can sit and still have room for its label.
const LAST_LABEL: f32 = 0.9;

pub(crate) fn runs_page(
    launch: Option<El>,
    shares: Option<El>,
    playbook: &str,
    launches: &[&LivePlaybook],
    app: &App,
    view: Option<(RunsTab, Option<El>)>,
    p: &Paint,
) -> El {
    let (live, unfolded) = (&*app.remote.live, &app.runs_unfolded);
    let now = match live {
        LiveView::Ready { now, .. } => *now,
        _ => 0,
    };
    let summary = Summary::of(
        &launches
            .iter()
            .map(|launch| (launch.verdict(), launch.cost))
            .collect::<Vec<_>>(),
    );
    let newest = launches
        .iter()
        .map(|launch| launch.landed)
        .max()
        .unwrap_or(now);
    let description = launches
        .iter()
        .find_map(|launch| launch.description.clone())
        .unwrap_or_default();
    let range = app.settings.runs_range(playbook);
    let shown = shown(launches, range, now);

    col()
        .key("runs-page")
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .px(28.0)
        .pb(20.0)
        .gap(16.0)
        .child(
            col()
                .w_full()
                .child(
                    row()
                        .w_full()
                        .h(52.0)
                        .gap(10.0)
                        .center_y()
                        .window_drag()
                        .child(crate::ui::navigation::controls(app, p))
                        .child(
                            text(playbook.to_string())
                                .font(p.display(TITLE))
                                .color(p.c.text_base)
                                .matched(crate::ui::title_flight(playbook)),
                        )
                        .child(el().grow(1.0))
                        .children(launch),
                )
                .children((!description.is_empty()).then(|| {
                    text(description)
                        .font(p.k.ty.ui)
                        .color(p.c.text_muted)
                        .max_lines(2)
                        .wrap()
                })),
        )
        .children(view.as_ref().map(|(tab, _)| tabs(*tab, p)))
        .children(match view {
            Some((RunsTab::Report, Some(drawn))) => vec![
                col()
                    .key("runs-report")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .child(drawn),
            ],
            _ => vec![
                stats(&summary, newest, now, p),
                card(
                    "Timeline",
                    Some(range_picker(playbook, range, &shown, app, p)),
                    timeline(launches, range, now, p),
                    p,
                ),
                row()
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .gap(16.0)
                    .child(
                        col()
                            .gap(16.0)
                            .h_full()
                            .min_h(0.0)
                            .child(card("Calendar", None, heatmap(launches, now, p), p))
                            .children(shares.map(|shares| card("Shares", None, shares, p))),
                    )
                    .child(
                        card("All runs", None, list(launches, live, unfolded, now, p), p)
                            .grow(1.0)
                            .min_w(0.0)
                            .min_h(0.0),
                    ),
            ],
        })
        .children((p.skin.flair == Flair::Homepage).then(|| visitors(launches, p)))
}

fn visitors(launches: &[&LivePlaybook], p: &Paint) -> El {
    let first = launches.iter().map(|l| l.landed).min().unwrap_or(0);
    let last = launches
        .iter()
        .max_by_key(|l| l.landed)
        .map(|l| l.landed_at.clone())
        .unwrap_or_default();
    let note = |words: String| text(words).font(p.k.ty.small).color(p.c.text_base);
    let count = format!("{:06}", launches.len());
    let digits = count.chars().map(|digit| {
        row()
            .size(13.0, 18.0)
            .center()
            .fill(Color::BLACK)
            .border(1.0, hex("#808080"))
            .child(
                text(digit.to_string())
                    .font(p.mono(12.0, 700.0))
                    .color(hex("#00ff00")),
            )
    });
    let badge = |top: &str, bottom: &str, fill: Color, ink: Color| {
        let mut badge = col()
            .size(88.0, 31.0)
            .center()
            .fill(fill)
            .child(text(top.to_string()).font(p.mono(8.0, 700.0)).color(ink))
            .child(text(bottom.to_string()).font(p.mono(9.5, 700.0)).color(ink));
        for edge in bevel() {
            badge = badge.box_shadow(edge);
        }
        badge
    };
    let ring = ["\u{ab} Prev", "Random", "Next \u{bb}", "Sign my guestbook!"];
    col()
        .key("runs-visitors")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(rainbow())
        .child(
            row()
                .center_y()
                .gap(6.0)
                .child(note("You are visitor No.".to_string()))
                .child(row().children(digits))
                .child(note(format!("since {}", date(first.div_euclid(DAY))))),
        )
        .child(
            row()
                .center_y()
                .gap(6.0)
                .child(note("[".to_string()))
                .children(ring.iter().enumerate().flat_map(|(n, label)| {
                    [
                        (n > 0).then(|| note("|".to_string())),
                        Some(p.link(label.to_string(), p.k.ty.small, p.c.text_base)),
                    ]
                    .into_iter()
                    .flatten()
                }))
                .child(note("]".to_string())),
        )
        .child(
            row()
                .center_y()
                .gap(10.0)
                .child(badge(
                    "BEST VIEWED",
                    "800\u{d7}600",
                    hex("#c0c0c0"),
                    Color::BLACK,
                ))
                .child(badge(
                    "MADE WITH",
                    "NOTEPAD",
                    hex("#000080"),
                    hex("#ffff00"),
                ))
                .child(badge(
                    "256 COLORS",
                    "OR BETTER",
                    hex("#008080"),
                    Color::WHITE,
                ))
                .child(badge("UNDER", "CONSTRUCTION", hex("#ffcc00"), Color::BLACK)),
        )
        .child(note(format!("Last updated {last}")))
}

fn rainbow() -> El {
    const BANDS: [&str; 6] = [
        "#ff0000", "#ff9900", "#ffff00", "#00cc00", "#0000ff", "#9900cc",
    ];
    col().w_full().children(
        BANDS
            .iter()
            .map(|band| el().w_full().h(1.5).fill(hex(band))),
    )
}

/// The runs page's tabs: the launches, and the pack's view of them.
fn tabs(shown: RunsTab, p: &Paint) -> El {
    let options = [("runs", "Runs"), ("report", "Report")]
        .map(|(value, label)| (value.to_string(), label.to_string()));
    let picked = match shown {
        RunsTab::Runs => "runs",
        RunsTab::Report => "report",
    };
    desk::pills(
        "runs-tabs",
        &options,
        Some(picked),
        |app: &mut App, value: &str| {
            app.runs_tab = match value {
                "report" => RunsTab::Report,
                _ => RunsTab::Runs,
            };
        },
        p,
    )
}

fn stats(summary: &Summary, newest: i64, now: i64, p: &Paint) -> El {
    let rate = summary.pass_rate();
    row()
        .key("runs-stats")
        .w_full()
        .gap(10.0)
        .child(stat(
            "runs",
            "Runs",
            &summary.runs.to_string(),
            p.c.text_base,
            None,
            "",
            p,
        ))
        .child(stat(
            "pass-rate",
            "Pass rate",
            &rate.map_or("—".to_string(), |r| format!("{:.0}%", r * 100.0)),
            match rate {
                Some(r) if r < 0.5 => p.fail,
                Some(_) => p.pass,
                None => p.c.text_muted,
            },
            Some(meter(
                "pass-track",
                &[
                    (rate.unwrap_or(0.0), p.pass),
                    (rate.map_or(0.0, |r| 1.0 - r), p.fail),
                ],
                p,
            )),
            &if summary.failed > 0 {
                format!("{} failed", summary.failed)
            } else {
                String::new()
            },
            p,
        ))
        .child(stat(
            "spent",
            "Spend",
            &summary
                .spent
                .map_or("\u{2014}".to_string(), |spent| format!("${spent:.2}")),
            if summary.spent.is_some() {
                p.c.text_base
            } else {
                p.c.text_muted
            },
            None,
            "",
            p,
        ))
        .child(stat(
            "last",
            "Last run",
            &age(newest, now),
            if summary.running > 0 {
                p.live
            } else {
                p.c.text_base
            },
            None,
            &if summary.running > 0 {
                format!("{} running", summary.running)
            } else {
                String::new()
            },
            p,
        ))
}

fn range_chip(key: &str, label: &str, on: bool, p: &Paint) -> El {
    row()
        .key(format!("runs-range-{key}"))
        .role("button")
        .label(label.to_string())
        .checked(on)
        .h(22.0 * p.k.text_scale())
        .px(9.0)
        .center_y()
        .radius(p.pill())
        .fill(if on { p.c.bg_accent } else { p.c.layer_02 })
        .border(p.hair, p.c.border_muted)
        .hover(p.c.hover)
        .focusable(true)
        .child(
            text(label.to_string())
                .font(p.mono(10.5, 500.0))
                .color(if on {
                    p.c.text_contrast
                } else {
                    p.c.text_muted
                }),
        )
}

fn apply_range(app: &mut App) {
    let Some(edit) = &app.runs_range_edit else {
        return;
    };
    if let Some(range) = Range::days(&edit.from.text, &edit.to.text) {
        let playbook = edit.playbook.clone();
        app.settings.set_runs_range(&playbook, range);
    }
}

fn range_picker(playbook: &str, range: Range, shown: &(i64, i64), app: &App, p: &Paint) -> El {
    let edit = app
        .runs_range_edit
        .as_ref()
        .filter(|edit| edit.playbook == playbook);
    let custom = edit.is_some() || matches!(range, Range::Days { .. });
    let mut picker = row().key("runs-range").gap(6.0).center_y();
    if let Some(edit) = edit {
        let day = |key: &'static str, field: &TextEdit, to: bool| {
            TextInput::new(field)
                .width(Some(DAY_FIELD))
                .on_edit(move |app: &mut App| {
                    let edit = app.runs_range_edit.get_or_insert_with(|| RangeEdit {
                        playbook: String::new(),
                        from: TextEdit::new(""),
                        to: TextEdit::new(""),
                    });
                    if to { &mut edit.to } else { &mut edit.from }
                })
                .on_submit(|app: &mut App, _: &mut Tx| apply_range(app))
                .build(p.k)
                .key(key)
        };
        let valid = Range::days(&edit.from.text, &edit.to.text).is_some();
        picker = picker
            .child(day("runs-range-from", &edit.from, false))
            .child(text("\u{2013}").font(p.k.ty.small).color(p.c.text_faint))
            .child(day("runs-range-to", &edit.to, true))
            .child(
                Button::new("Apply")
                    .control_size(ControlSize::Small)
                    .disabled(!valid)
                    .on_press(apply_range)
                    .build(p.k)
                    .key("runs-range-apply"),
            )
            .child(el().w(4.0));
    }
    for preset in Range::PRESETS {
        let label = match preset {
            Range::All => "All".to_string(),
            preset => preset.to_string(),
        };
        let id = playbook.to_string();
        picker = picker.child(
            range_chip(&preset.to_string(), &label, !custom && preset == range, p).on_press(
                move |app: &mut App| {
                    app.runs_range_edit = None;
                    app.settings.set_runs_range(&id, preset);
                },
            ),
        );
    }
    let id = playbook.to_string();
    let (from, to) = match range {
        Range::Days { from, to } => (from, to),
        _ => (shown.0.div_euclid(DAY), shown.1.div_euclid(DAY)),
    };
    picker.child(
        range_chip("custom", "Custom", custom, p).on_press(move |app: &mut App| {
            app.runs_range_edit = Some(RangeEdit {
                playbook: id.clone(),
                from: TextEdit::new(date(from).to_string()),
                to: TextEdit::new(date(to).to_string()),
            });
        }),
    )
}

fn card(title: &str, tools: Option<El>, body: El, p: &Paint) -> El {
    col()
        .key(format!(
            "runs-{}",
            title.to_ascii_lowercase().replace(' ', "-")
        ))
        .gap(10.0)
        .padding(14.0)
        .radius(p.k.radius.lg)
        .fill(p.c.layer_01)
        .border(p.hair, p.lines.panel)
        .child(
            row()
                .w_full()
                .min_h(if tools.is_some() { TOOLS } else { 0.0 })
                .center_y()
                .px(if p.skin.heading.is_some() { 8.0 } else { 0.0 })
                .fill(
                    p.skin
                        .heading
                        .map_or(Color::TRANSPARENT, |heading| hex(heading.band)),
                )
                .child(
                    text(title.to_string()).font(p.display(SECTION)).color(
                        p.skin
                            .heading
                            .map_or(p.c.text_base, |heading| hex(heading.ink)),
                    ),
                )
                .child(el().grow(1.0))
                .children(tools),
        )
        .child(body)
}

/// Opens `launch`, its run view flying out of `from`, the matched id of what was clicked.
fn open(launch: &LivePlaybook, from: Flight) -> impl Fn(&mut App) + 'static {
    let pin = Selection::launch(launch);
    let id = from.id(&launch.key);
    move |app: &mut App| {
        app.flight = Some(id.clone());
        app.select(pin.clone())
    }
}

fn mark(launch: &LivePlaybook, height: f32, p: &Paint) -> El {
    let ink = verdict_color(launch.verdict(), p);
    let mark = el()
        .w_full()
        .h(height)
        .radius((height / 2.0).min(2.0))
        .fill(ink)
        .hover(ink.mix(p.c.text_base, 0.45));
    pressed(mark, launch)
}

fn pressed(mark: El, launch: &LivePlaybook) -> El {
    let says = format!("{} \u{b7} {}", launch.landed_at, launch.status);
    mark.key(format!("mark-{}", launch.key))
        .role("button")
        .label(says.clone())
        .focusable(true)
        .help(says)
        .matched(Flight::Mark.id(&launch.key))
        .on_press(open(launch, Flight::Mark))
        .view_link(Place::selection(Selection::launch(launch)))
}

fn band(verdict: Verdict) -> u8 {
    match verdict {
        Verdict::Running => 0,
        Verdict::Valid => 1,
        Verdict::Cancelled | Verdict::Unfinished | Verdict::NotRun => 2,
        Verdict::Invalid | Verdict::Error => 3,
    }
}

fn shown(launches: &[&LivePlaybook], range: Range, now: i64) -> (i64, i64) {
    let landed: Vec<i64> = launches.iter().map(|l| l.landed).collect();
    let running = launches.iter().any(|l| l.status.is_running());
    range.axis(&landed, running, now)
}

fn time_axis(start: i64, end: i64, by_day: bool, p: &Paint) -> El {
    let along = |at: i64| ((at - start) as f32 / (end - start) as f32).clamp(0.0, 1.0);
    let mut axis = el().key("runs-axis").w_full().h(16.0);
    for tick in ticks(start, end) {
        let x = along(tick.at);
        if x >= LAST_LABEL || (by_day && tick.at.rem_euclid(DAY) == 0) {
            continue;
        }
        axis = axis.child(
            row()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .center_y()
                .child(el().w_frac(x))
                .child(el().w(1.0).h(6.0).fill(p.c.border_strong))
                .child(
                    text(tick.label)
                        .font(p.k.ty.small)
                        .color(p.c.text_faint)
                        .pl(4.0),
                ),
        );
    }
    axis.child(
        row()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center_y()
            .child(el().grow(1.0))
            .child(text("UTC").font(p.k.ty.small).color(p.c.text_faint)),
    )
}

fn timeline(launches: &[&LivePlaybook], range: Range, now: i64, p: &Paint) -> El {
    let landed: Vec<i64> = launches.iter().map(|l| l.landed).collect();
    let (start, end) = shown(launches, range, now);
    let steps = bins(&landed, start, end, STEPS);
    if p.skin.history == History::Hexes {
        let span = (steps.end() - steps.start) as f32;
        let runs = steps
            .held
            .iter()
            .flatten()
            .map(|at| {
                let launch = launches[*at];
                art::Run {
                    at: ((launch.landed - steps.start) as f32 / span).clamp(0.0, 1.0),
                    verdict: launch.verdict(),
                    press: Box::new(|cell| pressed(cell, launch)),
                }
            })
            .collect();
        return col().w_full().gap(6.0).child(art::history(runs, p)).child(
            row()
                .w_full()
                .px(art::RULER)
                .child(time_axis(steps.start, steps.end(), false, p)),
        );
    }
    let busiest = steps.held.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let pitch = (TRACK / busiest as f32).min(MARK + MARK_GAP);
    let gap = if pitch >= 2.0 * MARK_GAP + 1.0 {
        MARK_GAP
    } else {
        0.0
    };

    let mut marks = row()
        .key("runs-track")
        .absolute(0.0, 0.0)
        .w_full()
        .h(TRACK)
        .gap(MARK_GAP);
    for (i, held) in steps.held.iter().enumerate() {
        let mut held: Vec<&LivePlaybook> = held.iter().map(|at| launches[*at]).collect();
        held.sort_by_key(|l| (band(l.verdict()), std::cmp::Reverse(l.landed)));
        marks = marks.child(
            col()
                .key(format!("runs-step-{i}"))
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .gap(gap)
                .child(el().grow(1.0))
                .children(held.into_iter().map(|l| mark(l, pitch - gap, p))),
        );
    }

    let span = (steps.end() - steps.start) as f32;
    let along = |at: i64| ((at - steps.start) as f32 / span).clamp(0.0, 1.0);
    let upright = |at: i64, ink: Color| {
        row()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(el().w_frac(along(at)))
            .child(el().w(p.hair).h_full().fill(ink))
    };
    let marked = ticks(steps.start, steps.end());
    let days = day_spans(steps.start, steps.end());
    let by_day = steps.step < DAY && days.len() <= DAYS;

    let counts = levels((TRACK / pitch) as usize);
    let level = |n: usize| TRACK - n as f32 * pitch + gap / 2.0;
    let mut plot = el().key("runs-plot").w_full().h(TRACK);
    for tick in marked.iter().filter(|tick| tick.at > steps.start) {
        let ink = if tick.at.rem_euclid(DAY) == 0 {
            p.c.border_base
        } else {
            p.c.border_muted
        };
        plot = plot.child(upright(tick.at, ink));
    }
    for n in &counts {
        plot = plot.child(
            el().absolute(0.0, level(*n))
                .w_full()
                .h(p.hair)
                .fill(p.c.border_muted),
        );
    }
    plot = plot.child(marks);

    let mut scale = el().key("runs-scale").w(SCALE).h(TRACK);
    for n in &counts {
        scale = scale.child(
            row()
                .absolute(0.0, level(*n) - 7.0)
                .w_full()
                .h(14.0)
                .pr(6.0)
                .center_y()
                .justify_end()
                .child(
                    text(n.to_string())
                        .font(p.mono(10.0, 400.0).features("'tnum' 1"))
                        .color(p.c.text_faint),
                ),
        );
    }

    let heads = by_day.then(|| {
        let mut heads = row().key("runs-days").w_full().h(HEAD);
        for day in &days {
            let runs = landed
                .iter()
                .filter(|at| (day.from..day.to).contains(*at))
                .count();
            let share = (day.to - day.from) as f32 / span;
            heads = heads.child(
                row()
                    .w_frac(share)
                    .min_w(0.0)
                    .h_full()
                    .pl(6.0)
                    .gap(6.0)
                    .center_y()
                    .children((share >= DAY_LABEL).then(|| {
                        text(day_label(day.day))
                            .font(p.k.ty.small)
                            .color(p.c.text_muted)
                    }))
                    .children((share >= DAY_LABEL && runs > 0).then(|| {
                        text(runs.to_string())
                            .font(p.mono(10.0, 400.0).features("'tnum' 1"))
                            .color(p.c.text_faint)
                    })),
            );
        }
        let mut strip = el().w_full().h(HEAD).child(heads);
        for day in days.iter().skip(1) {
            strip = strip.child(upright(day.from, p.c.border_base));
        }
        row().w_full().child(el().w(SCALE)).child(strip.grow(1.0))
    });

    col()
        .w_full()
        .gap(6.0)
        .child(
            col()
                .w_full()
                .radius(p.k.radius.md)
                .fill(p.c.bg_base)
                .px(12.0)
                .pt(if heads.is_some() { 2.0 } else { 10.0 })
                .children(heads)
                .child(row().w_full().child(scale).child(plot.grow(1.0).min_w(0.0)))
                .child(
                    row()
                        .w_full()
                        .child(el().w(SCALE))
                        .child(el().grow(1.0).h(p.hair).fill(p.c.border_strong)),
                ),
        )
        .child(row().w_full().pl(12.0 + SCALE).pr(12.0).child(time_axis(
            steps.start,
            steps.end(),
            by_day,
            p,
        )))
}

/// The weeks back to the first launch, Monday at the top, each day coloured by how its launches
/// ended.
fn heatmap(launches: &[&LivePlaybook], now: i64, p: &Paint) -> El {
    let landed: Vec<(i64, &LivePlaybook)> = launches.iter().map(|l| (l.landed, *l)).collect();
    let first = landed.iter().map(|(at, _)| *at).min().unwrap_or(now);
    let days = calendar(
        &landed
            .iter()
            .map(|(at, l)| (*at, l.verdict()))
            .collect::<Vec<_>>(),
        now,
        weeks_shown(first, now, WEEKS.0, WEEKS.1),
    );
    let busiest = days.iter().map(|d| d.runs).max().unwrap_or(1).max(1);
    let today = now.div_euclid(DAY);

    let mut grid = row().key("calendar").gap(CELL_GAP);
    let labels = col().gap(CELL_GAP).pr(4.0).pt(16.0 + CELL_GAP).children(
        ["Mon", "", "Wed", "", "Fri", "", ""]
            .map(|day| text(day).font(p.k.ty.small).color(p.c.text_faint).h(CELL)),
    );
    grid = grid.child(labels);
    let labelled = month_labels(&days, 2);
    for (week, labelled) in days.chunks(7).zip(labelled) {
        let month = labelled.then(|| date(week[6].day).strftime("%b").to_string());
        let mut column = col().gap(CELL_GAP).child(
            text(month.unwrap_or_default())
                .font(p.k.ty.small)
                .color(p.c.text_faint)
                .h(16.0)
                .w(CELL),
        );
        for d in week {
            column = column.child(cell(d, busiest, today, &landed, p));
        }
        grid = grid.child(column);
    }
    grid
}

fn cell(d: &Day, busiest: usize, today: i64, landed: &[(i64, &LivePlaybook)], p: &Paint) -> El {
    let future = d.day > today;
    let fill = if d.runs == 0 {
        if future {
            Color::TRANSPARENT
        } else {
            p.c.layer_03
        }
    } else {
        let base = match d.fail_rate() {
            Some(failed) => p.pass.mix(p.fail, failed),
            None if d.running > 0 => p.live,
            None => p.c.text_faint,
        };
        base.alpha(0.35 + 0.65 * d.runs as f32 / busiest as f32)
    };
    let mut c = el()
        .key(format!("day-{}", d.day))
        .size(CELL, CELL)
        .radius(3.0)
        .fill(fill);
    if d.day == today {
        c = c.border(1.0, p.c.text_base.alpha(0.6));
    }
    if d.runs == 0 {
        return c;
    }
    let newest = landed
        .iter()
        .filter(|(at, _)| at.div_euclid(DAY) == d.day)
        .max_by_key(|(at, _)| *at)
        .map(|(_, launch)| *launch);
    let mut summary = format!("{} \u{b7} {}", day_label(d.day), runs_note(d.runs as i64));
    if d.failed > 0 {
        summary.push_str(&format!(" \u{b7} {} failed", d.failed));
    }
    match newest {
        Some(launch) => c
            .role("button")
            .label(summary.clone())
            .help(summary)
            .hover(p.c.hover)
            .focusable(true)
            .matched(Flight::Cell.id(&launch.key))
            .on_press(open(launch, Flight::Cell))
            .view_link(Place::selection(Selection::launch(launch))),
        None => c,
    }
}

/// One row of the runs list: a launch, how deep under the launch whose call dispatched it, how
/// many launches its own calls dispatched, and whether those show.
#[derive(Clone, Copy)]
struct Nested<'a> {
    launch: &'a LivePlaybook,
    depth: usize,
    calls: usize,
    open: bool,
}

fn nested<'a>(
    launches: &[&'a LivePlaybook],
    live: &'a LiveView,
    unfolded: &HashSet<String>,
) -> Vec<Nested<'a>> {
    let listed: HashSet<&str> = launches.iter().map(|l| l.key.as_str()).collect();
    let mut tops: Vec<&'a LivePlaybook> = launches
        .iter()
        .copied()
        .filter(|l| {
            l.called_by
                .as_ref()
                .is_none_or(|by| !listed.contains(by.launch.as_str()))
        })
        .collect();
    tops.sort_by_key(|l| std::cmp::Reverse(l.landed));
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<(&'a LivePlaybook, usize)> =
        tops.into_iter().rev().map(|launch| (launch, 0)).collect();
    while let Some((launch, depth)) = stack.pop() {
        if !seen.insert(launch.key.as_str()) {
            continue;
        }
        let called = live.called_from(&launch.key);
        let open = unfolded.contains(&launch.key) && depth < MAX_DEPTH;
        rows.push(Nested {
            launch,
            depth,
            calls: called.len(),
            open,
        });
        if open {
            stack.extend(called.into_iter().rev().map(|child| (child, depth + 1)));
        }
    }
    rows
}

const MAX_DEPTH: usize = crucible_contract::calls::MAX_CALL_DEPTH as usize;

/// Every launch, newest first, under its column heads.
fn list(
    launches: &[&LivePlaybook],
    live: &LiveView,
    unfolded: &HashSet<String>,
    now: i64,
    p: &Paint,
) -> El {
    let columns =
        rune::memo::layout_with("runs-list", |rect| Columns::fit(rect[2])).unwrap_or(Columns::All);
    let mut rows = col()
        .key("runs-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(8.0);
    for (i, row) in nested(launches, live, unfolded).into_iter().enumerate() {
        if i > 0 && row.depth == 0 {
            rows = rows.child(el().h(p.hair).w_full().fill(p.lines.seam));
        }
        rows = rows.child(list_row(row, now, columns, p));
    }
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(heads(columns, p))
        .child(el().h(p.hair).w_full().fill(p.lines.seam))
        .child(p.k.scroll_bar(rows).w_full().grow(1.0).min_h(0.0))
}

/// Which of a run row's columns fit the list's width; origin goes first, then the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Columns {
    Fewest,
    NoOrigin,
    All,
}

impl Columns {
    fn fit(width: f32) -> Columns {
        match width {
            w if w >= 490.0 => Columns::All,
            w if w >= 410.0 => Columns::NoOrigin,
            _ => Columns::Fewest,
        }
    }
}

const LANDED: f32 = 160.0;
const ORIGIN: f32 = 84.0;
const COST: f32 = 64.0;
const AGE: f32 = 36.0;

fn heads(columns: Columns, p: &Paint) -> El {
    let head = |label: &'static str| text(label).font(p.k.ty.small).color(p.c.text_faint);
    row()
        .key("runs-heads")
        .w_full()
        .h(24.0)
        .px(6.0)
        .gap(10.0)
        .center_y()
        .child(el().w(16.0))
        .child(head("Landed").w(LANDED))
        .child(
            head(if columns >= Columns::NoOrigin {
                "Result"
            } else {
                ""
            })
            .grow(1.0)
            .min_w(0.0),
        )
        .children((columns == Columns::All).then(|| head("Origin").w(ORIGIN)))
        .child(head("Cost").w(COST))
        .child(head("Age").w(AGE))
}

/// What the Result column says: why a launch failed when the controller gave a reason, else its
/// status.
fn result(launch: &LivePlaybook) -> String {
    launch
        .why
        .clone()
        .unwrap_or_else(|| launch.status.to_string())
}

const INDENT: f32 = 16.0;

fn calls_badge(launch: &LivePlaybook, calls: usize, open: bool, p: &Paint) -> El {
    let key = launch.key.clone();
    row()
        .key(format!("run-calls-{}", launch.key))
        .role("button")
        .label(if open { "Fold calls" } else { "Show calls" })
        .checked(open)
        .h(20.0)
        .px(5.0)
        .gap(2.0)
        .center_y()
        .radius(p.k.radius.sm)
        .fill(p.c.layer_03)
        .hover(p.c.hover)
        .on_press(move |app: &mut App| {
            if !app.runs_unfolded.remove(&key) {
                app.runs_unfolded.insert(key.clone());
            }
        })
        .child(
            icon(
                if open {
                    &oc::CHEVRON_DOWN
                } else {
                    &oc::CHEVRON_RIGHT
                },
                10.0,
            )
            .color(p.c.icon_muted),
        )
        .child(
            text(calls.to_string())
                .font(p.mono(10.5, 500.0).features("'tnum' 1"))
                .color(p.c.text_muted),
        )
}

fn list_row(nest: Nested, now: i64, columns: Columns, p: &Paint) -> El {
    let launch = nest.launch;
    let verdict = launch.verdict();
    let glyph = match verdict_icon(verdict) {
        _ if verdict == Verdict::Running => live_mark(p, 11.0),
        Some(glyph) => icon(glyph, 14.0).color(verdict_color(verdict, p)),
        None => el()
            .size(10.0, 10.0)
            .radius(5.0)
            .border(1.0, p.c.text_faint),
    };
    let result = result(launch);
    let landed = match nest.depth {
        0 => launch.landed_at.clone(),
        _ => format!("\u{21b3} {}", launch.id),
    };
    let badge = (nest.calls > 0).then(|| calls_badge(launch, nest.calls, nest.open, p));
    row()
        .key(format!("run-{}", launch.key))
        .role("button")
        .label(format!("{} \u{2014} {}", launch.landed_at, launch.status))
        .w_full()
        .h(36.0)
        .px(6.0)
        .pl(6.0 + INDENT * nest.depth as f32)
        .gap(10.0)
        .center_y()
        .radius(p.k.radius.md)
        .hover(p.c.hover)
        .press(p.c.pressed)
        .focusable(true)
        .matched(Flight::Row.id(&launch.key))
        .on_press(open(launch, Flight::Row))
        .view_link(Place::selection(Selection::launch(launch)))
        .child(row().size(16.0, 16.0).center().child(glyph))
        .child(
            row()
                .w(LANDED)
                .gap(4.0)
                .center_y()
                .child(
                    p.link(
                        landed,
                        p.mono(12.0, 480.0).features("'tnum' 1"),
                        p.c.text_base,
                    )
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
                )
                .children(badge),
        )
        .children(
            (p.skin.flair == Flair::Homepage && now - launch.landed < FRESH).then(|| {
                text("NEW!")
                    .font(p.sized(p.k.ty.small_medium))
                    .color(p.fail)
            }),
        )
        .child(
            text(if columns >= Columns::NoOrigin {
                result.clone()
            } else {
                String::new()
            })
            .font(p.k.ty.ui)
            .color(p.c.text_muted)
            .grow(1.0)
            .min_w(0.0)
            .truncate()
            .help_when_truncated(result),
        )
        .children((columns == Columns::All).then(|| {
            text(if launch.origin.is_empty() {
                "launch".to_string()
            } else {
                launch.origin.clone()
            })
            .font(p.k.ty.ui)
            .color(p.c.text_muted)
            .w(ORIGIN)
            .truncate()
        }))
        .child(
            text(
                launch
                    .cost
                    .map_or("\u{2014}".to_string(), |c| format!("${c:.2}")),
            )
            .font(p.mono(12.0, 400.0).features("'tnum' 1"))
            .color(p.c.text_muted)
            .w(COST),
        )
        .child(
            text(age(launch.landed, now))
                .font(p.k.ty.small)
                .color(p.c.text_faint)
                .w(AGE),
        )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::live::{LaunchStatus, LivePlaybook, LiveView};
    use crate::ui::runs::{Columns, nested, result};

    fn launch(key: &str, landed: i64, by: Option<&str>) -> LivePlaybook {
        LivePlaybook {
            key: key.into(),
            landed,
            called_by: by.map(|launch| crux::dto::CalledBy {
                run: format!("run-{launch}"),
                launch: launch.into(),
                task: "call".into(),
                instance: None,
            }),
            ..LivePlaybook::default()
        }
    }

    fn ready(launches: Vec<LivePlaybook>) -> LiveView {
        LiveView::Ready {
            endpoint: String::new(),
            identity: Default::default(),
            now: 0,
            launches,
            drafts: Vec::new(),
            stale: None,
        }
    }

    #[test]
    fn a_dispatched_run_nests_folded_under_its_caller_with_a_count() {
        let live = ready(vec![
            launch("p:2", 20, None),
            launch("c:1", 12, Some("p:1")),
            launch("c:2", 11, Some("p:1")),
            launch("g:1", 13, Some("c:1")),
            launch("p:1", 10, None),
            launch("orphan", 5, Some("gone")),
        ]);
        let listed: Vec<&LivePlaybook> = live.launches().iter().collect();
        let rows = |open: &[&str]| -> Vec<(String, usize, usize, bool)> {
            let open: HashSet<String> = open.iter().map(ToString::to_string).collect();
            nested(&listed, &live, &open)
                .into_iter()
                .map(|row| (row.launch.key.clone(), row.depth, row.calls, row.open))
                .collect()
        };
        assert_eq!(
            rows(&[]),
            [
                ("p:2".into(), 0, 0, false),
                ("p:1".into(), 0, 2, false),
                ("orphan".into(), 0, 0, false),
            ]
        );
        assert_eq!(
            rows(&["p:1", "c:1"]),
            [
                ("p:2".into(), 0, 0, false),
                ("p:1".into(), 0, 2, true),
                ("c:2".into(), 1, 0, false),
                ("c:1".into(), 1, 1, true),
                ("g:1".into(), 2, 0, false),
                ("orphan".into(), 0, 0, false),
            ]
        );
        let alone: Vec<&LivePlaybook> = listed.iter().copied().filter(|l| l.key == "c:1").collect();
        let open = HashSet::new();
        let shown: Vec<String> = nested(&alone, &live, &open)
            .into_iter()
            .map(|row| row.launch.key.clone())
            .collect();
        assert_eq!(shown, ["c:1"], "a caller off the list leaves it on top");
    }

    #[test]
    fn a_narrow_list_drops_origin_then_the_result() {
        assert_eq!(Columns::fit(600.0), Columns::All);
        assert_eq!(Columns::fit(490.0), Columns::All);
        assert_eq!(Columns::fit(450.0), Columns::NoOrigin);
        assert_eq!(Columns::fit(300.0), Columns::Fewest);
    }

    #[test]
    fn the_result_is_why_a_launch_failed_when_that_is_known() {
        let mut launch = LivePlaybook {
            status: LaunchStatus::Error,
            ..LivePlaybook::default()
        };
        assert_eq!(result(&launch), "error");
        launch.why = Some("no such secret".into());
        assert_eq!(result(&launch), "no such secret");
    }
}
