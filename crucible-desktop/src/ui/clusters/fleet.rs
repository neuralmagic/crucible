use crate::history::Place;
use crate::ui::navigation::ViewLink;
use std::collections::BTreeSet;

use rune::{El, col, row, text};

use crate::App;
use crate::kueue::short;
use crate::ui::desk::none;
use crate::ui::{Paint, motion};

pub(crate) fn view(app: &App, p: &Paint) -> El {
    let label = |value: String| text(value).font(p.k.ty.small).color(p.c.text_muted);
    let reading = |context: &str| {
        app.kueue
            .readings
            .iter()
            .find(|reading| reading.context == context)
    };
    let connected = app
        .settings
        .kube_contexts
        .iter()
        .filter(|context| reading(context).is_some_and(|reading| reading.snapshot.is_ok()))
        .count();
    let mut table = col().key("clusters-fleet").w_full().gap(6.0)
        .child(label(format!("{} watched clusters · {connected} connected · select a cluster to inspect hardware, networks, queues, and workloads", app.settings.kube_contexts.len())).wrap())
        .child(row().w_full().gap(10.0).py(6.0)
            .child(label("Cluster".to_string()).w(240.0))
            .child(label("Connection".to_string()).w(100.0))
            .child(label("GPUs requested / alloc".to_string()).w(140.0))
            .child(label("Waiting".to_string()).w(60.0))
            .child(label("Hardware".to_string()).grow(1.0).min_w(0.0)));
    let mut matched = 0;
    let query = app.kueue_search.text.trim().to_lowercase();
    for context in &app.settings.kube_contexts {
        let snapshot = reading(context).map(|reading| &reading.snapshot);
        let context_matches = query
            .split_whitespace()
            .all(|word| context.to_lowercase().contains(word));
        if !context_matches {
            let has_match = snapshot
                .and_then(|snapshot| snapshot.as_ref().ok())
                .is_some_and(|snapshot| {
                    let shown = snapshot.filtered(&query);
                    !shown.queues.is_empty()
                        || !shown.untracked.is_empty()
                        || !shown.waiting().is_empty()
                });
            if !has_match {
                continue;
            }
        }
        matched += 1;
        let (connection, color, gpus, waiting, hardware) = match snapshot {
            Some(Ok(snapshot)) => {
                let requested: u64 = snapshot
                    .queues
                    .iter()
                    .map(|queue| queue.used)
                    .chain(snapshot.untracked.iter().map(|pod| pod.gpus))
                    .sum();
                let waiting: u64 = snapshot
                    .waiting()
                    .iter()
                    .map(|workload| workload.gpus)
                    .sum();
                let models: BTreeSet<_> = snapshot
                    .hardware
                    .iter()
                    .filter_map(|node| node.model.as_deref())
                    .collect();
                let models = models.into_iter().collect::<Vec<_>>().join(" · ");
                (
                    "Connected",
                    p.pass,
                    format!("{requested} / {}", snapshot.capacity),
                    waiting.to_string(),
                    format!("{} nodes · {models}", snapshot.hardware.len()),
                )
            }
            Some(Err(why)) => (
                if why.contains("Unauthorized") || why.contains("401") {
                    "Sign in"
                } else {
                    "Unavailable"
                },
                p.fail,
                "—".to_string(),
                "—".to_string(),
                "Open for connection details".to_string(),
            ),
            None => (
                "Connecting",
                p.c.text_faint,
                "—".to_string(),
                "—".to_string(),
                String::new(),
            ),
        };
        let name = context.clone();
        table = table.child(
            row()
                .key(format!("clusters-open-{context}"))
                .role("button")
                .label(format!("Inspect {}", short(context)))
                .focusable(true)
                .w_full()
                .gap(10.0)
                .py(10.0)
                .hover(p.c.hover)
                .radius(p.k.radius.sm)
                .on_press_tx(move |app: &mut App, tx| {
                    tx.motion(motion::NAVIGATE);
                    app.cluster_spotlight.clear_transient();
                    tx.focus(format!("cluster-fold\u{1f}{name}"), true);
                    app.kueue_focus = Some(name.clone());
                    if context_matches && !app.kueue_search.text.trim().is_empty() {
                        app.kueue_search = rune::TextEdit::new("");
                    }
                })
                .view_link(Place::detail(crate::history::Detail::Cluster(
                    context.clone(),
                )))
                .child(
                    text(short(context).to_string())
                        .font(p.k.ty.ui_medium)
                        .color(p.c.text_base)
                        .w(240.0)
                        .truncate()
                        .help(context.clone()),
                )
                .child(text(connection).font(p.k.ty.small).color(color).w(100.0))
                .child(
                    text(gpus)
                        .font(p.mono(12.0, 520.0))
                        .color(p.c.text_base)
                        .w(140.0),
                )
                .child(
                    text(waiting)
                        .font(p.mono(12.0, 520.0))
                        .color(p.c.text_base)
                        .w(60.0),
                )
                .child(
                    label(hardware.clone())
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .help(hardware),
                ),
        );
    }
    if matched == 0 {
        table = table.child(none(
            "clusters-fleet-no-matches",
            "No matching clusters, queues, or workloads.",
            p,
        ));
    }
    table
}
