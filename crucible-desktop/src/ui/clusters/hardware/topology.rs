use std::collections::{BTreeMap, BTreeSet};

use rune::{Beat, El, Sequence, col, el, row, text};

use crate::App;
use crate::gfx;
use crate::kueue::{GpuNode, Snapshot};
use crate::ui::clusters::hardware::{
    amount, details, disclosure, host, model, muted, node_events, node_key, rdma, status,
};
use crate::ui::{Paint, fx, motion};

const TRACE: &[Beat] = &[
    Beat::new(0.0).opacity(0.0).translate(-9.0, 0.0),
    Beat::new(0.08).opacity(1.0).translate(-7.0, 0.0),
    Beat::new(0.38).opacity(1.0).translate(8.0, 0.0),
    Beat::new(0.48).opacity(0.0).translate(9.0, 0.0),
];

fn connector(lit: bool, revision: u64, delay: f64, p: &Paint) -> El {
    el().w(24.0)
        .h(16.0)
        .center()
        .motion(motion::HIGHLIGHT)
        .child(
            el().w_full()
                .h(if lit { 2.0 } else { p.hair })
                .fill(if lit { p.accent } else { p.c.border_strong })
                .children(lit.then(|| fx(gfx::HALO, gfx::data(p.accent, 0.3), 4.0))),
        )
        .children(lit.then(|| {
            el().key(format!("path-trace-{revision}"))
                .absolute(10.0, 6.0)
                .size(4.0, 4.0)
                .radius(2.0)
                .fill(p.accent)
                .a11y_hidden()
                .sequence(Sequence::new(TRACE).delay(delay))
                .child(fx(gfx::HALO, gfx::data(p.accent, 0.7), 6.0))
        }))
}

fn endpoint(context: &str, node: &GpuNode, active: Option<&GpuNode>, app: &App, p: &Paint) -> El {
    let key = node_key(context, node);
    let selected = app.kueue_toggled.contains(&key);
    let lit = active.is_some_and(|active| active.name == node.name);
    let (_, color) = status(node, p);
    let anchor = format!("map-{key}");
    let line = row()
        .key(anchor.clone())
        .role("button")
        .label(format!("{} network details", node.name))
        .expanded(selected)
        .focusable(true)
        .w_full()
        .gap(8.0)
        .px(8.0)
        .py(6.0)
        .center_y()
        .motion(motion::HIGHLIGHT)
        .border(
            1.0,
            if lit || selected {
                p.accent
            } else {
                p.c.border_muted
            },
        )
        .radius(p.k.radius.sm)
        .fill(if lit || selected {
            p.c.hover
        } else {
            p.c.layer_01
        })
        .hover(p.c.hover)
        .children(lit.then(|| fx(gfx::HALO, gfx::data(p.accent, 0.24), 6.0)))
        .child(motion::chevron(selected, 10.0, p))
        .child(el().size(6.0, 6.0).radius(3.0).fill(color))
        .child(
            text(node.name.clone())
                .font(p.mono(12.0, 520.0))
                .color(p.c.text_base)
                .w(80.0),
        )
        .child(
            muted(
                format!(
                    "{} · {} GPUs",
                    model(node),
                    amount(Some(node.allocatable), node.capacity)
                ),
                p,
            )
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
        )
        .child(muted(rdma(node), p));
    node_events(line, context, node, anchor)
}

pub(crate) fn view(context: &str, snapshot: &Snapshot, app: &App, p: &Paint) -> El {
    let active = app.cluster_spotlight.node(context, &snapshot.hardware);
    let revision = app.cluster_spotlight.revision;
    let mut groups = BTreeMap::new();
    for node in &snapshot.hardware {
        groups
            .entry((
                node.network.fabric.as_deref(),
                node.network.leaf_group.as_deref(),
            ))
            .or_insert_with(Vec::new)
            .push(node);
    }
    let mut map = col().w_full().gap(12.0);
    if groups
        .keys()
        .any(|(fabric, group)| fabric.is_some() || group.is_some())
    {
        map = map.child(muted("Reported connections · hover or focus a node to trace its path; select to inspect.", p).wrap());
    }
    for ((fabric, group), nodes) in groups {
        if fabric.is_none() && group.is_none() {
            map = map.child(host::map(context, &nodes, app, p));
            continue;
        }
        let active_group = active.filter(|node| {
            node.network.fabric.as_deref() == fabric && node.network.leaf_group.as_deref() == group
        });
        let lit = active_group.is_some();
        let switches: BTreeSet<_> = nodes
            .iter()
            .flat_map(|node| node.network.links.iter().map(|link| link.switch.as_str()))
            .collect();
        let key = format!("fabric\u{1f}{context}\u{1f}{fabric:?}\u{1f}{group:?}");
        let open = !app.kueue_toggled.contains(&key);
        let mut switches_view = el().w_full().auto_fill_columns(70.0).gap(4.0);
        if switches.is_empty() {
            switches_view = switches_view.child(muted("Switches not reported", p));
        }
        for switch in switches {
            let connected = active_group
                .is_some_and(|node| node.network.links.iter().any(|link| link.switch == switch));
            switches_view = switches_view.child(
                muted(switch, p)
                    .key(format!("switch-{switch}"))
                    .color(if connected { p.accent } else { p.c.text_muted })
                    .motion(motion::HIGHLIGHT)
                    .wrap(),
            );
        }
        let header = row()
            .w_full()
            .center_y()
            .child(
                col().w(160.0).gap(4.0).child(muted("Fabric", p)).child(
                    text(fabric.unwrap_or("Fabric not reported").to_string())
                        .font(p.k.ty.ui_medium)
                        .color(if lit && fabric.is_some() {
                            p.accent
                        } else {
                            p.c.text_base
                        })
                        .motion(motion::HIGHLIGHT)
                        .wrap(),
                ),
            )
            .child(connector(lit && fabric.is_some(), revision, 0.0, p))
            .child(
                col()
                    .w(170.0)
                    .gap(4.0)
                    .child(disclosure(
                        key.clone(),
                        group.map_or_else(
                            || "Group not reported".to_string(),
                            |value| format!("Leaf group {value}"),
                        ),
                        open,
                        p,
                    ))
                    .child(motion::fold(
                        &format!("switches-{key}"),
                        open.then_some(switches_view),
                    )),
            )
            .child(connector(lit && open, revision, 0.12, p))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(motion::fold(
                        &format!("nodes-{key}"),
                        open.then(|| {
                            col()
                                .w_full()
                                .gap(5.0)
                                .child(
                                    el().absolute(0.0, 0.0)
                                        .w(p.hair)
                                        .h_full()
                                        .fill(p.c.border_strong)
                                        .a11y_hidden(),
                                )
                                .children(nodes.iter().map(|node| {
                                    row()
                                        .key(format!("endpoint-{}", node.name))
                                        .w_full()
                                        .center_y()
                                        .child(connector(
                                            active.is_some_and(|active| active.name == node.name),
                                            revision,
                                            0.24,
                                            p,
                                        ))
                                        .child(
                                            endpoint(context, node, active, app, p)
                                                .grow(1.0)
                                                .min_w(0.0),
                                        )
                                }))
                        }),
                    ))
                    .children((!open).then(|| muted(format!("{} GPU nodes", nodes.len()), p))),
            );
        let panes = open.then(|| {
            col().w_full().gap(6.0).children(nodes.iter().map(|node| {
                let node_key = node_key(context, node);
                motion::fold(
                    &node_key,
                    app.kueue_toggled
                        .contains(&node_key)
                        .then(|| details(context, node, app, p)),
                )
            }))
        });
        map = map.child(
            col()
                .key(format!("branch-{key}"))
                .w_full()
                .gap(6.0)
                .motion(motion::HIGHLIGHT)
                .child(header)
                .child(motion::fold(&format!("details-{key}"), panes)),
        );
    }
    map
}

#[cfg(test)]
mod tests {
    use rune::{Color, Cx, El, Env, Runtime, Sequence, el};

    use crate::ui::clusters::hardware::topology::TRACE;

    fn view(_: &(), _: &mut Cx<()>) -> El {
        el().size(100.0, 30.0).child(
            el().key("trace")
                .size(4.0, 4.0)
                .fill(Color::WHITE)
                .sequence(Sequence::new(TRACE)),
        )
    }

    #[test]
    fn the_connection_trace_travels_once_and_stops_drawing() {
        let mut rt = Runtime::new((), view, (100.0, 30.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let mut xs = Vec::new();
        for _ in 0..25 {
            rt.frame(1.0 / 60.0);
            let trace = rt
                .elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some("trace"))
                .unwrap();
            if trace.opacity > 0.5 {
                xs.push(trace.rect[0]);
            }
        }
        assert!(xs.len() > 10);
        assert!(xs.last().unwrap() - xs.first().unwrap() > 10.0);
        for _ in 0..90 {
            rt.frame(1.0 / 60.0);
        }
        let trace = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("trace"))
            .unwrap();
        assert!(trace.opacity < 0.01);
        assert!(!rt.frame(0.1));
    }

    #[test]
    fn reduced_motion_suppresses_the_traveling_trace() {
        let mut rt = Runtime::new((), view, (100.0, 30.0), Env::new(true, 1.0));
        rt.set_system_reduced_motion(true);
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
            let trace = rt
                .elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some("trace"))
                .unwrap();
            assert!(trace.opacity < 0.01);
        }
        assert!(!rt.frame(0.1));
    }
}
