//! The Clusters page: Kueue on the kube contexts the user watches. Each ClusterQueue with GPU
//! quota is one bar, split by the namespaces holding its GPUs, with those holders listed
//! under it and the cluster's waiting GPU workloads last.

use rune::{Color, El, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize};
use rune_theme_opencode::icons as oc;

use crate::App;
use crate::kueue::watch::Reading;
use crate::kueue::{Holder, Queue, Snapshot, Workload, short};
use crate::ui::desk::{card, frame, heading, none, now, scrolled, stacked};
use crate::ui::sidebar::age;
use crate::ui::theme::hex;
use crate::ui::{Paint, SECTION, tag, working};

const SERIES: [&str; 8] = [
    "#4c8dff", "#e6a23c", "#3fb68b", "#c678dd", "#e06c75", "#56b6c2", "#d19a66", "#98c379",
];
const ROW: f32 = 30.0;
const INDENT: f32 = 12.0;
const METER: f32 = 220.0;
const GPUS: f32 = 76.0;
const AGE: f32 = 44.0;

fn series(at: usize) -> Color {
    hex(SERIES[at % SERIES.len()])
}

pub(crate) fn page(app: &App, p: &Paint) -> El {
    let watched = &app.settings.kube_contexts;
    let tools = row()
        .gap(6.0)
        .child(
            Button::new("Refresh")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|app: &mut App| app.refresh_kueue())
                .build(p.k)
                .key("clusters-refresh"),
        )
        .child(
            Button::new("Contexts")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|app: &mut App| app.kueue_picking = !app.kueue_picking)
                .build(p.k)
                .key("clusters-pick"),
        );
    let page = frame("clusters", "Clusters", String::new(), Some(tools), app, p);
    let now = now();
    let mut body = col().key("clusters-body").w_full().gap(16.0);
    if app.kueue_picking || watched.is_empty() {
        body = body.child(picker(app, p));
    }
    for context in watched {
        let reading = app
            .kueue
            .readings
            .iter()
            .find(|reading| reading.context == *context);
        body = body.child(cluster(context, reading, app, now, p));
    }
    page.child(scrolled("clusters-scroll", body, p))
}

fn picker(app: &App, p: &Paint) -> El {
    let rows = match &app.kueue.contexts {
        Err(why) => vec![text(why.clone()).font(p.k.ty.small).color(p.fail)],
        Ok(contexts) if contexts.is_empty() => {
            vec![none("clusters-no-contexts", "No kube contexts", p)]
        }
        Ok(contexts) => contexts
            .iter()
            .map(|context| {
                let on = app.settings.kube_contexts.contains(context);
                let name = context.clone();
                row()
                    .key(format!("clusters-context-{context}"))
                    .role("checkbox")
                    .label(context.clone())
                    .checked(on)
                    .w_full()
                    .py(6.0)
                    .px(4.0)
                    .gap(10.0)
                    .center_y()
                    .hover(p.c.hover)
                    .focusable(true)
                    .on_press(move |app: &mut App| app.settings.toggle_kube_context(&name))
                    .child(
                        el().size(10.0, 10.0)
                            .radius(p.k.radius.xs)
                            .border(1.0, p.c.border_strong)
                            .fill(if on { p.accent } else { Color::TRANSPARENT }),
                    )
                    .child(
                        text(short(context).to_string())
                            .font(p.k.ty.ui)
                            .color(p.c.text_base),
                    )
                    .child(
                        text(context.clone())
                            .font(p.mono(11.0, 420.0))
                            .color(p.c.text_faint)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
            })
            .collect(),
    };
    card(
        "clusters-picker",
        col()
            .w_full()
            .gap(6.0)
            .child(heading("Kube contexts", p))
            .child(stacked("clusters-contexts", rows, p)),
        p,
    )
}

fn cluster(context: &str, reading: Option<&Reading>, app: &App, now: i64, p: &Paint) -> El {
    let head = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(
            text(short(context).to_string())
                .font(p.display(SECTION))
                .color(p.c.text_base)
                .help(context.to_string()),
        )
        .child(el().grow(1.0))
        .children(
            reading
                .and_then(|reading| reading.snapshot.as_ref().ok())
                .filter(|snapshot| snapshot.capacity > 0)
                .map(|snapshot| {
                    let held: u64 = snapshot
                        .queues
                        .iter()
                        .map(|queue| queue.used)
                        .chain(snapshot.untracked.iter().map(|pod| pod.gpus))
                        .sum();
                    text(format!("{held} / {}", gpus(snapshot.capacity)))
                        .font(p.mono(12.0, 520.0).features("'tnum' 1"))
                        .color(p.c.text_muted)
                }),
        )
        .children(reading.map(|reading| {
            text(age(reading.at, now))
                .font(p.mono(11.0, 420.0))
                .color(p.c.text_faint)
        }));
    let body = match reading.map(|reading| &reading.snapshot) {
        None => row()
            .gap(8.0)
            .center_y()
            .child(working(p, 12.0))
            .child(text("Reading").font(p.k.ty.small).color(p.c.text_muted)),
        Some(Err(why)) => text(why.clone())
            .font(p.k.ty.small)
            .color(p.fail)
            .wrap()
            .max_lines(4),
        Some(Ok(snapshot)) if snapshot.queues.is_empty() && snapshot.capacity == 0 => {
            none(&format!("clusters-none-{context}"), "No GPUs", p)
        }
        Some(Ok(snapshot)) => queues(context, snapshot, app, now, p),
    };
    card(
        &format!("cluster-{context}"),
        col().w_full().gap(14.0).child(head).child(body),
        p,
    )
}

fn gpus(n: u64) -> String {
    match n {
        1 => "1 GPU".to_string(),
        n => format!("{n} GPUs"),
    }
}

/// One line of the tree: how deep it is, whether it folds, and what it reads.
struct Node {
    key: String,
    depth: usize,
    open: Option<bool>,
    swatch: Option<Color>,
    label: String,
    mono: bool,
    note: String,
    tags: Vec<String>,
    meter: Option<El>,
    amount: String,
    since: Option<i64>,
}

fn node(node: Node, now: i64, p: &Paint) -> El {
    let guide = |n: usize| {
        row()
            .key(format!("guide-{n}"))
            .w(INDENT)
            .h_full()
            .center()
            .child(el().w(p.hair).h_full().fill(p.c.border_muted))
    };
    let fold = match node.open {
        Some(open) => icon(
            if open {
                &oc::CHEVRON_DOWN
            } else {
                &oc::CHEVRON_RIGHT
            },
            12.0,
        )
        .color(p.c.text_faint),
        None => el().size(12.0, 12.0),
    };
    let label = text(node.label.clone())
        .font(if node.mono {
            p.mono(12.0, 480.0)
        } else if node.depth == 0 {
            p.sized(p.k.ty.ui_medium)
        } else {
            p.k.ty.ui
        })
        .color(p.c.text_base)
        .max_w(380.0)
        .truncate()
        .help(node.label.clone());
    let mut line = row()
        .key(node.key.clone())
        .w_full()
        .h(ROW)
        .gap(8.0)
        .center_y()
        .children((0..node.depth).map(guide))
        .child(row().size(12.0, 12.0).center().child(fold))
        .children(
            node.swatch
                .map(|color| el().size(10.0, 10.0).radius(p.k.radius.xs).fill(color)),
        )
        .child(label)
        .child(
            text(node.note.clone())
                .font(p.k.ty.small)
                .color(p.c.text_muted)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .help(node.note),
        )
        .children(node.tags.iter().map(|label| tag(label, p)))
        .child(row().w(METER).children(node.meter))
        .child(
            row().w(GPUS).justify_end().child(
                text(node.amount)
                    .font(p.mono(12.0, 520.0).features("'tnum' 1"))
                    .color(p.c.text_base),
            ),
        )
        .child(row().w(AGE).justify_end().children(node.since.map(|since| {
            text(age(since, now))
                .font(p.mono(11.0, 420.0))
                .color(p.c.text_faint)
        })));
    if node.open.is_some() {
        let key = node.key;
        line = line
            .role("button")
            .focusable(true)
            .hover(p.c.hover)
            .radius(p.k.radius.sm)
            .on_press(move |app: &mut App| {
                if !app.kueue_toggled.remove(&key) {
                    app.kueue_toggled.insert(key.clone());
                }
            });
    }
    line
}

fn meter(parts: &[(f32, Color)], p: &Paint) -> El {
    row()
        .w_full()
        .h(8.0)
        .fill(p.c.layer_02)
        .clip_rounded(p.k.radius.xs)
        .children(
            parts
                .iter()
                .map(|(share, color)| el().h_full().w_frac(*share).fill(*color)),
        )
}

fn queues(context: &str, snapshot: &Snapshot, app: &App, now: i64, p: &Paint) -> El {
    let mut lines: Vec<El> = Vec::new();
    for queue in &snapshot.queues {
        branch(
            context,
            queue,
            &snapshot.holders(&queue.name),
            app,
            now,
            p,
            &mut lines,
        );
    }
    let untracked = snapshot.untracked();
    if !untracked.is_empty() {
        let held = untracked.iter().map(|holder| holder.gpus).sum();
        let pods = Queue {
            name: "Untracked".to_string(),
            quota: snapshot.capacity.max(held),
            used: held,
            ..Queue::default()
        };
        branch(context, &pods, &untracked, app, now, p, &mut lines);
    }
    let waiting = snapshot.waiting();
    if !waiting.is_empty() {
        let key = format!("tree-{context}-waiting");
        let open = !app.kueue_toggled.contains(&key);
        lines.push(node(
            Node {
                key: key.clone(),
                depth: 0,
                open: Some(open),
                swatch: None,
                label: "Waiting".to_string(),
                mono: false,
                note: String::new(),
                tags: Vec::new(),
                meter: None,
                amount: gpus(waiting.iter().map(|workload| workload.gpus).sum()),
                since: None,
            },
            now,
            p,
        ));
        if open {
            lines.extend(
                waiting
                    .iter()
                    .enumerate()
                    .map(|(n, workload)| leaf(&format!("{key}-{n}"), 1, workload, true, now, p)),
            );
        }
    }
    col().w_full().children(lines)
}

fn branch(
    context: &str,
    queue: &Queue,
    holders: &[Holder<'_>],
    app: &App,
    now: i64,
    p: &Paint,
    lines: &mut Vec<El>,
) {
    let key = format!("tree-{context}-{}", queue.name);
    let span = queue.quota.max(queue.used).max(1) as f32;
    let open = !app.kueue_toggled.contains(&key);
    let mut parts: Vec<(f32, Color)> = holders
        .iter()
        .enumerate()
        .map(|(at, holder)| (holder.gpus as f32 / span, series(at)))
        .collect();
    let held: u64 = holders.iter().map(|holder| holder.gpus).sum();
    if queue.used > held {
        parts.push(((queue.used - held) as f32 / span, p.c.text_faint));
    }
    let mut tags: Vec<String> = queue.cohort.iter().cloned().collect();
    if queue.borrowed > 0 {
        tags.push(format!("{} borrowed", queue.borrowed));
    }
    if queue.pending > 0 {
        tags.push(format!("{} waiting", queue.pending));
    }
    lines.push(node(
        Node {
            key: key.clone(),
            depth: 0,
            open: (!holders.is_empty()).then_some(open),
            swatch: None,
            label: queue.name.clone(),
            mono: false,
            note: String::new(),
            tags,
            meter: Some(meter(&parts, p)),
            amount: format!("{} / {}", queue.used, queue.quota),
            since: None,
        },
        now,
        p,
    ));
    if !open {
        return;
    }
    for (at, holder) in holders.iter().enumerate() {
        let key = format!("{key}-{}", holder.namespace);
        let open = app.kueue_toggled.contains(&key);
        lines.push(node(
            Node {
                key: key.clone(),
                depth: 1,
                open: Some(open),
                swatch: Some(series(at)),
                label: holder.namespace.to_string(),
                mono: true,
                note: holder.summary(),
                tags: Vec::new(),
                meter: Some(meter(&[(holder.gpus as f32 / span, series(at))], p)),
                amount: gpus(holder.gpus),
                since: Some(holder.since),
            },
            now,
            p,
        ));
        if open {
            lines.extend(
                holder
                    .workloads
                    .iter()
                    .enumerate()
                    .map(|(n, workload)| leaf(&format!("{key}-{n}"), 2, workload, false, now, p)),
            );
        }
    }
}

fn leaf(key: &str, depth: usize, workload: &Workload, placed: bool, now: i64, p: &Paint) -> El {
    let mut tags: Vec<String> = workload.flavor.iter().cloned().collect();
    if placed && !workload.queue.is_empty() {
        tags.push(workload.queue.clone());
    }
    node(
        Node {
            key: key.to_string(),
            depth,
            open: None,
            swatch: None,
            label: workload.label().to_string(),
            mono: true,
            note: if placed {
                workload.namespace.clone()
            } else {
                workload.kind.clone()
            },
            tags,
            meter: None,
            amount: gpus(workload.gpus),
            since: Some(workload.since),
        },
        now,
        p,
    )
}
