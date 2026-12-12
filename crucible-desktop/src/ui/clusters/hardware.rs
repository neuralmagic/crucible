mod host;

use std::collections::{BTreeMap, BTreeSet};

use rune::{Color, El, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize};
use rune_theme_opencode::icons as oc;

use crate::App;
use crate::kueue::{GpuNode, Readiness, ResourceCapacity, Snapshot};
use crate::ui::Paint;
use crate::ui::desk::heading;
use crate::ui::theme::hex;

fn muted(value: impl Into<String>, p: &Paint) -> El {
    text(value.into()).font(p.k.ty.small).color(p.c.text_muted)
}

fn warning(p: &Paint) -> Color {
    hex(if p.dark { "#e6a23c" } else { "#946200" })
}

fn amount(allocatable: Option<u64>, capacity: Option<u64>) -> String {
    let value = |n: Option<u64>| n.map_or_else(|| "?".to_string(), |n| n.to_string());
    format!("{} / {}", value(allocatable), value(capacity))
}

fn rdma(node: &GpuNode) -> String {
    let rdma: Vec<_> = node
        .network
        .resources
        .iter()
        .filter(|resource| resource.name.starts_with("rdma/"))
        .collect();
    if !rdma.is_empty() {
        let allocatable = rdma.iter().try_fold(0u64, |sum, resource| {
            sum.checked_add(resource.capacity.allocatable?)
        });
        let capacity = rdma.iter().try_fold(0u64, |sum, resource| {
            sum.checked_add(resource.capacity.capacity?)
        });
        let label = if rdma.len() == 1 && rdma[0].name == "rdma/ib" {
            "IB"
        } else {
            "RDMA"
        };
        return format!("{label} {}", amount(allocatable, capacity));
    }
    let roce: Vec<_> = node
        .network
        .resources
        .iter()
        .filter(|resource| resource.name.starts_with("roce/"))
        .collect();
    if roce.is_empty() {
        return "—".to_string();
    }
    let allocatable = roce.iter().try_fold(0u64, |sum, resource| {
        sum.checked_add(resource.capacity.allocatable?)
    });
    let capacity = roce.iter().try_fold(0u64, |sum, resource| {
        sum.checked_add(resource.capacity.capacity?)
    });
    format!("RoCE {}", amount(allocatable, capacity))
}

fn reduced(resource: &ResourceCapacity) -> bool {
    matches!((resource.allocatable, resource.capacity), (Some(a), Some(c)) if a < c)
}

fn status(node: &GpuNode, p: &Paint) -> (&'static str, Color) {
    match (node.readiness, node.cordoned) {
        (Readiness::Ready, false) => ("Ready", p.pass),
        (Readiness::Ready, true) => ("Cordoned", warning(p)),
        (Readiness::NotReady, _) => ("Not ready", p.fail),
        (Readiness::Unknown, _) => ("Unknown", p.c.text_faint),
    }
}

fn model(node: &GpuNode) -> &str {
    let value = node.model.as_deref().unwrap_or("Not reported");
    value.strip_prefix("NVIDIA-").unwrap_or(value)
}

fn node_key(context: &str, node: &GpuNode) -> String {
    format!("hardware\u{1f}{context}\u{1f}{}", node.name)
}

fn toggle(app: &mut App, key: &str) {
    if !app.kueue_toggled.remove(key) {
        app.kueue_toggled.insert(key.to_string());
    }
}

pub(crate) fn disclosure(key: String, label: String, open: bool, p: &Paint) -> El {
    row()
        .key(key.clone())
        .role("button")
        .label(label.clone())
        .focusable(true)
        .w_full()
        .h(30.0)
        .gap(6.0)
        .center_y()
        .hover(p.c.hover)
        .on_press(move |app: &mut App| toggle(app, &key))
        .child(
            icon(
                if open {
                    &oc::CHEVRON_DOWN
                } else {
                    &oc::CHEVRON_RIGHT
                },
                10.0,
            )
            .color(p.c.text_faint),
        )
        .child(text(label).font(p.k.ty.small).color(p.c.text_base))
}

pub(crate) fn view(context: &str, snapshot: &Snapshot, app: &App, p: &Paint) -> El {
    if snapshot.hardware.is_empty() {
        return el();
    }
    let section = format!("hardware-section\u{1f}{context}");
    let open = !app.kueue_toggled.contains(&section);
    let mode = format!("topology\u{1f}{context}");
    let mapped = app.kueue_toggled.contains(&mode);
    let mut controls = row().gap(4.0);
    for (label, on) in [("Inventory", false), ("Topology", true)] {
        let key = mode.clone();
        controls = controls.child(
            Button::new(label)
                .variant(if mapped == on {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::Ghost
                })
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut App| {
                    if on {
                        app.kueue_toggled.insert(key.clone());
                    } else {
                        app.kueue_toggled.remove(&key);
                    }
                })
                .build(p.k)
                .key(format!("clusters-{label}-{context}")),
        );
    }
    let header = row()
        .key("hardware-header")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            disclosure(
                section,
                format!("Hardware & network · {} GPU nodes", snapshot.hardware.len()),
                open,
                p,
            )
            .grow(1.0),
        )
        .children(open.then_some(controls));
    let mut section = col().key("hardware").w_full().gap(6.0).child(header);
    if open {
        let body = if mapped {
            topology(context, snapshot, app, p)
        } else {
            inventory(context, snapshot, app, p)
        };
        section = section
            .child(body.key(if mapped { "hardware-map" } else { "hardware-inventory" }))
            .children(snapshot.hardware.iter().filter(|node| !mapped && app.kueue_toggled.contains(&node_key(context, node)))
                .map(|node| details(context, node, app, p).key(format!("details-{}", node_key(context, node)))))
            .child(muted("Node details update on Refresh. GPU and RDMA columns show allocatable / reported capacity.", p).wrap().key("hardware-footnote"));
    }
    section
}

fn inventory(context: &str, snapshot: &Snapshot, app: &App, p: &Paint) -> El {
    let mut table = col().w_full().gap(2.0).child(
        row()
            .w_full()
            .gap(8.0)
            .py(4.0)
            .child(muted("Node", p).w(120.0))
            .child(muted("GPU / instance", p).grow(1.0).min_w(0.0))
            .child(muted("VRAM / GPU", p).w(88.0))
            .child(muted("GPUs", p).w(68.0))
            .child(muted("RDMA / RoCE", p).w(108.0))
            .child(muted("Status", p).w(82.0)),
    );
    for node in &snapshot.hardware {
        let key = node_key(context, node);
        let open = app.kueue_toggled.contains(&key);
        let (state, color) = status(node, p);
        let gpu_color = if node
            .capacity
            .is_some_and(|capacity| node.allocatable < capacity)
        {
            warning(p)
        } else {
            p.c.text_base
        };
        let rdma_color = if node.network.rdma.as_ref().is_some_and(reduced) {
            warning(p)
        } else {
            p.c.text_base
        };
        let memory = node.memory_mib.map_or_else(
            || "—".to_string(),
            |mib| format!("{}.{} GiB", mib / 1024, (mib % 1024) * 10 / 1024),
        );
        let gpu = node.instance.as_ref().map_or_else(
            || model(node).to_string(),
            |instance| format!("{} · {instance}", model(node)),
        );
        table = table.child(row().key(key.clone()).role("button").label(format!("{} network details", node.name))
            .focusable(true).w_full().h(28.0).gap(8.0).center_y().hover(p.c.hover)
            .on_press(move |app: &mut App| toggle(app, &key))
            .child(row().w(120.0).gap(5.0).center_y()
                .child(icon(if open { &oc::CHEVRON_DOWN } else { &oc::CHEVRON_RIGHT }, 10.0).color(p.c.text_faint))
                .child(text(node.name.clone()).font(p.mono(12.0,480.0)).color(p.c.text_base).truncate().help(node.name.clone())))
            .child(muted(gpu.clone(), p).grow(1.0).min_w(0.0).truncate().help(gpu))
            .child(muted(memory, p).w(88.0).help(node.memory_mib.map_or_else(|| "GPU memory is not reported".to_string(), |mib| format!("{mib} MiB per GPU"))))
            .child(text(amount(Some(node.allocatable), node.capacity)).font(p.mono(12.0,520.0)).color(gpu_color).w(68.0))
            .child(text(rdma(node)).font(p.mono(12.0,520.0)).color(rdma_color).w(108.0).help("Network resources reported by Kubernetes; not physical port counts or measured throughput"))
            .child(text(state).font(p.k.ty.small).color(color).w(82.0)));
    }
    table
}

fn endpoint(context: &str, node: &GpuNode, app: &App, p: &Paint) -> El {
    let key = node_key(context, node);
    let selected = app.kueue_toggled.contains(&key);
    let (_, color) = status(node, p);
    row()
        .key(format!("map-{key}"))
        .role("button")
        .label(format!("{} network details", node.name))
        .focusable(true)
        .w_full()
        .gap(8.0)
        .px(8.0)
        .py(6.0)
        .center_y()
        .border(p.hair, if selected { p.accent } else { p.c.border_muted })
        .radius(p.k.radius.sm)
        .fill(if selected { p.c.hover } else { p.c.layer_01 })
        .hover(p.c.hover)
        .on_press(move |app: &mut App| toggle(app, &key))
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
        .child(muted(rdma(node), p))
}

fn connector(p: &Paint) -> El {
    el().w(22.0).h(p.hair).fill(p.c.border_strong)
}

fn topology(context: &str, snapshot: &Snapshot, app: &App, p: &Paint) -> El {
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
        map = map.child(muted("Reported fabric → leaf group / switches → GPU nodes. Select a node for interfaces and addresses.", p).wrap());
    }
    for ((fabric, group), nodes) in groups {
        if fabric.is_none() && group.is_none() {
            map = map.child(host::map(context, &nodes, app, p));
            continue;
        }
        let switches: BTreeSet<_> = nodes
            .iter()
            .flat_map(|node| node.network.links.iter().map(|link| link.switch.as_str()))
            .collect();
        let switches = switches.into_iter().collect::<Vec<_>>().join(" · ");
        let fabric_label = fabric.unwrap_or("Fabric not reported");
        let group_label = group.map_or_else(
            || "Group not reported".to_string(),
            |group| format!("Leaf group {group}"),
        );
        let key = format!("fabric\u{1f}{context}\u{1f}{fabric:?}\u{1f}{group:?}");
        let open = !app.kueue_toggled.contains(&key);
        let mut branch = col().key(format!("branch-{key}")).w_full().gap(6.0).child(
            row()
                .w_full()
                .center_y()
                .child(
                    col().w(170.0).gap(4.0).child(muted("Fabric", p)).child(
                        text(fabric_label.to_string())
                            .font(p.k.ty.ui_medium)
                            .color(p.c.text_base)
                            .wrap(),
                    ),
                )
                .child(connector(p))
                .child(
                    col()
                        .w(160.0)
                        .gap(4.0)
                        .child(disclosure(key, group_label, open, p))
                        .children(open.then(|| {
                            muted(
                                if switches.is_empty() {
                                    "Switches not reported".to_string()
                                } else {
                                    switches
                                },
                                p,
                            )
                            .wrap()
                        })),
                )
                .child(connector(p))
                .child(if open {
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(5.0)
                        .children(nodes.iter().map(|node| endpoint(context, node, app, p)))
                } else {
                    muted(format!("{} GPU nodes", nodes.len()), p)
                }),
        );
        if open {
            branch = branch.children(
                nodes
                    .iter()
                    .filter(|node| app.kueue_toggled.contains(&node_key(context, node)))
                    .map(|node| {
                        details(context, node, app, p)
                            .key(format!("details-{}", node_key(context, node)))
                    }),
            );
        }
        map = map.child(branch);
    }
    map
}

fn details(context: &str, node: &GpuNode, app: &App, p: &Paint) -> El {
    let network = &node.network;
    let value =
        |value: &Option<String>| value.clone().unwrap_or_else(|| "Not reported".to_string());
    let addresses = if network.internal_ips.is_empty() {
        "Not reported".to_string()
    } else {
        network.internal_ips.join(", ")
    };
    let mut fields = vec![("Internal IP", addresses)];
    if network.region.is_some() || network.zone.is_some() {
        fields.push((
            "Region / zone",
            format!("{} / {}", value(&network.region), value(&network.zone)),
        ));
    }
    for (label, reported) in [
        ("Fabric", &network.fabric),
        ("Rack", &network.rack),
        ("Reported IB speed", &network.speed),
        ("GPU driver", &node.driver),
    ] {
        if let Some(reported) = reported {
            fields.push((label, reported.clone()));
        }
    }
    let mut pane =
        col()
            .w_full()
            .px(12.0)
            .py(8.0)
            .gap(8.0)
            .fill(p.c.layer_02)
            .radius(p.k.radius.sm)
            .child(heading(&format!("{} · network details", node.name), p))
            .child(el().w_full().auto_fill_columns(240.0).gap(6.0).children(
                fields.into_iter().map(|(label, value)| {
                    row().gap(6.0).child(muted(label, p)).child(
                        text(value.clone())
                            .font(p.mono(11.0, 480.0))
                            .color(p.c.text_base)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .help(value),
                    )
                }),
            ));
    if network.links.is_empty() && !matches!(network.host, Ok(Some(_))) {
        pane = pane.child(muted("Switch connections not reported", p));
    } else {
        pane = pane.child(el().w_full().auto_fill_columns(220.0).gap(4.0).children(
            network.links.iter().map(|link| {
                muted(
                    format!(
                        "{} → {} · port {}",
                        link.interface,
                        link.switch,
                        link.port.as_deref().unwrap_or("?")
                    ),
                    p,
                )
            }),
        ));
    }
    pane.child(host::details(context, node, app, p))
}

#[cfg(test)]
mod tests {
    use crate::kueue::{Served, Snapshot};
    use crate::ui::clusters::hardware::rdma;

    #[test]
    fn a_zero_legacy_ib_resource_does_not_hide_the_shared_rdma_pool() {
        let served = Served {
            nodes: vec![serde_json::json!({
                "metadata": {"name": "a100-01"},
                "status": {
                    "capacity": {"nvidia.com/gpu": "8", "rdma/ib": "0", "rdma/rdma_shared_device_ib": "63"},
                    "allocatable": {"nvidia.com/gpu": "8", "rdma/ib": "0", "rdma/rdma_shared_device_ib": "63"}
                }
            })],
            ..Served::default()
        };
        let snapshot = Snapshot::of(&served);
        assert_eq!(rdma(&snapshot.hardware[0]), "RDMA 63 / 63");
    }
}
