use crate::App;
use crate::draft_timeline::{Graph, Station};
use crate::draft_versions::short_commit;
use crate::ui::desk::heading;
use crate::ui::{Paint, Tone, banner, flag};
use crux::dto::DraftHistoryEntry;
use rune::{Color, El, Shape, canvas, col, el, row, text};
use rune_kit::diff::DiffView;
use rune_kit::{Button, ButtonVariant, Loader};

pub(crate) fn view(app: &App, p: &Paint) -> El {
    let timeline = &app.remote.library.timeline;
    let mut body = col()
        .w_full()
        .gap(12.0)
        .pt(10.0)
        .key("draft-timeline")
        .child(
            row()
                .w_full()
                .center_y()
                .child(heading("Git timeline", p).grow(1.0))
                .children(
                    timeline
                        .history
                        .as_ref()
                        .and_then(|history| history.as_ref().ok())
                        .and_then(|graph| graph.branches.iter().find(|branch| branch.is_default))
                        .map(|branch| {
                            let target = branch.commit_oid.clone();
                            let name = branch.name.clone();
                            Button::new("Latest")
                                .variant(ButtonVariant::Ghost)
                                .on_press_tx(move |app: &mut App, tx: &mut rune::Tx| {
                                    app.remote.library.timeline.branch = name.clone();
                                    if app.remote.library.timeline.selected.as_deref()
                                        != Some(&target)
                                    {
                                        app.pick_timeline_commit(&target);
                                    }
                                    tx.scroll_into_view_in(
                                        "timeline-map",
                                        format!("timeline-commit-{target}"),
                                    );
                                })
                                .build(p.k)
                                .key("timeline-latest")
                        }),
                )
                .child(
                    Button::new("Refresh")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|app: &mut App| app.refresh_timeline())
                        .build(p.k)
                        .key("timeline-refresh"),
                ),
        );
    let graph = match &timeline.history {
        None => return body.child(loading("Loading commits…", p)),
        Some(Err(error)) => return body.child(banner(error, p)),
        Some(Ok(graph)) if graph.commits.is_empty() => {
            return body.child(note("No commits yet", p));
        }
        Some(Ok(graph)) => graph,
    };
    let stations = match graph.stations() {
        Ok(stations) => stations,
        Err(error) => return body.child(banner(&error, p)),
    };
    body = body.child(subway(graph, &stations, timeline.selected.as_deref(), p));
    if stations.iter().any(|station| {
        station.entry.parent_oids.iter().flatten().any(|parent| {
            !stations
                .iter()
                .any(|candidate| candidate.entry.commit_oid.as_ref() == Some(parent))
        })
    }) {
        body = body.child(note("Earlier commits omitted", p));
    }
    if let Some(entry) = graph.commits.iter().find(|entry| {
        entry.commit_oid.as_deref() == timeline.selected.as_deref() && timeline.selected.is_some()
    }) {
        body = body.child(commit_detail(entry, app, p));
    } else {
        body = body.child(note("Select a commit to see changes", p));
    }
    body
}

fn point(station: &Station<'_>) -> [f32; 2] {
    [
        38.0 + f32::from(station.column) * 148.0,
        38.0 + f32::from(station.lane) * 64.0,
    ]
}

fn lane_color(lane: u16, p: &Paint) -> Color {
    match lane % 5 {
        0 => p.accent,
        1 => rune::oklch(0.73, 0.15, 160.0),
        2 => rune::oklch(0.74, 0.14, 300.0),
        3 => rune::oklch(0.78, 0.14, 75.0),
        _ => rune::oklch(0.76, 0.13, 220.0),
    }
}

fn route(from: [f32; 2], to: [f32; 2], lane: u16) -> Vec<[f32; 2]> {
    let [px, py] = from;
    let [x, y] = to;
    let rise = y - py;
    if rise.abs() < f32::EPSILON {
        return vec![from, to];
    }
    let inset = 16.0 + f32::from(lane % 5) * 6.0;
    let diagonal = rise.abs().min((x - px - inset - 20.0).max(0.0));
    let start = if rise > 0.0 {
        px + inset
    } else {
        x - 20.0 - diagonal
    };
    let half = diagonal * 0.5;
    let direction = rise.signum();
    vec![
        from,
        [start, py],
        [start + half, py + direction * half],
        [start + half, y - direction * half],
        [start + diagonal, y],
        to,
    ]
}

fn subway(graph: &Graph, stations: &[Station<'_>], selected: Option<&str>, p: &Paint) -> El {
    let width = stations
        .iter()
        .map(|station| point(station)[0])
        .fold(0.0_f32, f32::max)
        + 230.0;
    let height = stations
        .iter()
        .map(|station| point(station)[1])
        .fold(0.0_f32, f32::max)
        + 54.0;
    let mut shape = Shape::new();
    for station in stations {
        let [x, y] = point(station);
        for parent in station.entry.parent_oids.iter().flatten() {
            let Some(previous) = stations
                .iter()
                .find(|node| node.entry.commit_oid.as_ref() == Some(parent))
            else {
                continue;
            };
            let [px, py] = point(previous);
            let color = lane_color(
                if previous.lane == station.lane {
                    station.lane
                } else {
                    previous.lane.max(station.lane)
                },
                p,
            );
            shape = shape.stroke(
                route([px, py], [x, y], previous.lane.max(station.lane)),
                3.0,
                color,
            );
        }
    }
    let mut drawing = el()
        .size(width, height)
        .child(canvas(shape).size(width, height).absolute(0.0, 0.0));
    for station in stations {
        let Some(oid) = &station.entry.commit_oid else {
            continue;
        };
        let [x, y] = point(station);
        let color = lane_color(station.lane, p);
        let active = selected == Some(oid.as_str());
        let title = station
            .entry
            .message
            .as_deref()
            .unwrap_or("Untitled commit")
            .lines()
            .next()
            .unwrap_or("Untitled commit");
        let commit = oid.clone();
        let node = el()
            .absolute(x - 14.0, y - 14.0)
            .size(28.0, 28.0)
            .radius(14.0)
            .fill(if active {
                color.alpha(0.2)
            } else {
                Color::TRANSPARENT
            })
            .hover(color.alpha(0.25))
            .focusable(true)
            .role("button")
            .label(format!("Inspect commit {}: {title}", short_commit(oid)))
            .help(format!("{title} · {}", short_commit(oid)))
            .key(format!("timeline-commit-{oid}"))
            .on_press(move |app: &mut App| app.pick_timeline_commit(&commit))
            .child(
                el().absolute(7.0, 7.0)
                    .size(14.0, 14.0)
                    .radius(7.0)
                    .border(3.0, color)
                    .fill(if station.entry.schema_digest.is_none() {
                        p.fail
                    } else if active {
                        color
                    } else {
                        p.c.layer_01
                    }),
            );
        drawing = drawing.child(node).child(
            text(short_commit(oid))
                .font(p.mono(10.0, 400.0))
                .color(if active { color } else { p.c.text_muted })
                .absolute(x - 26.0, y - 26.0),
        );
        let mut labels = row().gap(4.0).absolute(x - 26.0, y + 15.0);
        for branch in graph
            .branches
            .iter()
            .filter(|branch| &branch.commit_oid == oid)
        {
            let name = branch.name.clone();
            let target = oid.clone();
            labels = labels.child(
                el().px(8.0)
                    .py(4.0)
                    .radius(5.0)
                    .fill(color.alpha(0.12))
                    .border(1.0, color.alpha(0.4))
                    .focusable(true)
                    .role("button")
                    .label(format!("Inspect branch {name}"))
                    .key(format!("timeline-branch-{name}"))
                    .on_press_tx(move |app: &mut App, tx: &mut rune::Tx| {
                        app.remote.library.timeline.branch = name.clone();
                        if app.remote.library.timeline.selected.as_deref() != Some(&target) {
                            app.pick_timeline_commit(&target);
                        }
                        tx.scroll_into_view_in("timeline-map", format!("timeline-commit-{target}"));
                    })
                    .child(text(branch.name.clone()).font(p.k.ty.small).color(color)),
            );
        }
        drawing = drawing.child(labels);
    }
    el().w_full()
        .h(height.min(380.0))
        .min_w(0.0)
        .scroll_xy()
        .key("timeline-map")
        .radius(p.k.radius.md)
        .fill(p.c.layer_01)
        .border(p.hair, p.c.border_muted)
        .child(drawing)
}

fn commit_detail(entry: &DraftHistoryEntry, app: &App, p: &Paint) -> El {
    let timeline = &app.remote.library.timeline;
    let mut detail = col().grow(1.0).min_w(0.0).pb(12.0).gap(8.0).key(format!(
        "timeline-detail-{}",
        entry.commit_oid.as_deref().unwrap_or_default()
    ));
    detail = detail.child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                text(
                    entry
                        .message
                        .as_deref()
                        .unwrap_or("Untitled commit")
                        .lines()
                        .next()
                        .unwrap_or("Untitled commit")
                        .to_string(),
                )
                .font(p.k.ty.ui_medium)
                .color(p.c.text_base)
                .grow(1.0),
            )
            .child(flag(
                if entry.schema_digest.is_some() {
                    "Compiles"
                } else {
                    "Needs fixes"
                },
                if entry.schema_digest.is_some() {
                    Tone::Success
                } else {
                    Tone::Warning
                },
                None,
                p,
            )),
    );
    detail = detail.child(note(
        format!(
            "{} · {}",
            entry.created_by.as_deref().unwrap_or("Unknown author"),
            timestamp(&entry.created_at)
        ),
        p,
    ));
    if let Some(message) = &entry.message {
        let body = message.lines().skip(1).collect::<Vec<_>>().join("\n");
        if !body.trim().is_empty() {
            detail = detail.child(note(body, p));
        }
    }
    let diff = match &timeline.changes {
        None => return detail.child(loading("Loading changes…", p)),
        Some(Err(error)) => return detail.child(banner(error, p)),
        Some(Ok(diff)) => diff,
    };
    let comparison = diff
        .parent_oid
        .as_deref()
        .map(|parent| {
            format!(
                "{} → {}",
                short_commit(parent),
                short_commit(&diff.commit_oid)
            )
        })
        .unwrap_or_else(|| format!("Initial commit · {}", short_commit(&diff.commit_oid)));
    let added: u64 = diff.files.iter().map(|file| file.additions).sum();
    let removed: u64 = diff.files.iter().map(|file| file.deletions).sum();
    detail = detail.child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(note(comparison, p))
            .child(text(format!("+{added}")).font(p.k.ty.small).color(p.pass))
            .child(text(format!("−{removed}")).font(p.k.ty.small).color(p.fail)),
    );
    if diff.files.is_empty() {
        return detail.child(note("No file changes", p));
    }
    let height = diff
        .files
        .iter()
        .map(|file| {
            48.0 + file
                .unified
                .as_deref()
                .unwrap_or_default()
                .lines()
                .filter(|line| {
                    !line.starts_with("---") && !line.starts_with("+++") && !line.starts_with("@@")
                })
                .fold(0.0_f32, |height, _| (height + 20.0).min(300.0))
        })
        .fold(0.0_f32, |height, file| (height + file).min(300.0))
        .clamp(120.0, 300.0);
    detail.child(
        col()
            .w_full()
            .h(height)
            .min_h(0.0)
            .radius(p.k.radius.md)
            .fill(p.c.layer_01)
            .border(p.hair, p.c.border_muted)
            .clip_rounded(p.k.radius.md)
            .child(
                DiffView::new(
                    |app: &App| &app.remote.library.timeline.diff,
                    |app: &mut App| &mut app.remote.library.timeline.diff,
                )
                .key("timeline-diff")
                .build(app, p.k),
            ),
    )
}

fn timestamp(value: &str) -> String {
    value
        .parse::<jiff::Timestamp>()
        .map(|stamp| {
            stamp
                .to_zoned(jiff::tz::TimeZone::system())
                .strftime("%b %d, %Y %H:%M %Z")
                .to_string()
        })
        .unwrap_or_else(|_| value.to_string())
}

fn loading(message: &str, p: &Paint) -> El {
    row()
        .gap(8.0)
        .center_y()
        .child(Loader::new().size(14.0).build(p.k))
        .child(note(message, p))
}

fn note(value: impl Into<String>, p: &Paint) -> El {
    text(value.into())
        .font(p.k.ty.small)
        .color(p.c.text_muted)
        .wrap()
}

#[cfg(test)]
mod tests {
    use crate::ui::draft_timeline::route;

    #[test]
    fn branch_routes_use_only_horizontal_vertical_and_forty_five_degree_segments() {
        for target in [[148.0, 0.0], [148.0, 64.0], [148.0, 192.0], [148.0, -192.0]] {
            let points = route([0.0, 0.0], target, 3);
            assert_eq!(points.first(), Some(&[0.0, 0.0]));
            assert_eq!(points.last(), Some(&target));
            for pair in points.windows(2) {
                let dx = pair[1][0] - pair[0][0];
                let dy = pair[1][1] - pair[0][1];
                assert!(dx >= 0.0);
                assert!(
                    dx.abs() < f32::EPSILON
                        || dy.abs() < f32::EPSILON
                        || (dx.abs() - dy.abs()).abs() < f32::EPSILON
                );
            }
        }
    }
}
