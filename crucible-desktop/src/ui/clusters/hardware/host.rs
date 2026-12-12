use std::collections::BTreeMap;

use rune::{El, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize};
use rune_theme_opencode::icons as oc;

use crate::App;
use crate::kueue::GpuNode;
use crate::kueue::network::{Interface, InterfaceKind, LinkState, Report};
use crate::ui::Paint;
use crate::ui::clusters::hardware::{amount, model, muted, node_key, status, toggle, warning};
use crate::ui::desk::now;
use crate::ui::sidebar::age;

fn speed(mbps: Option<u64>) -> String {
    match mbps {
        Some(mbps) if mbps.is_multiple_of(1000) => format!("{} Gb/s", mbps / 1000),
        Some(mbps) => format!("{mbps} Mb/s"),
        None => "—".to_string(),
    }
}

fn kind(kind: InterfaceKind) -> &'static str {
    match kind {
        InterfaceKind::Ethernet => "Ethernet",
        InterfaceKind::InfiniBand => "InfiniBand",
    }
}

fn freshness(report: &Report, p: &Paint) -> El {
    let stale = report.at == 0 || now().saturating_sub(report.at) > 86400;
    let label = if report.at > 0 {
        format!(
            "{}{} ago",
            if stale { "Stale · " } else { "Updated " },
            age(report.at, now())
        )
    } else {
        "Report time unknown".to_string()
    };
    let stamp = jiff::Timestamp::from_second(report.at)
        .map_or_else(|_| "Unknown report time".to_string(), |at| at.to_string());
    muted(label, p)
        .color(if stale { warning(p) } else { p.c.text_muted })
        .help(format!("NMState interface report · {stamp}"))
}

pub(crate) fn map(context: &str, nodes: &[&GpuNode], app: &App, p: &Paint) -> El {
    let mut map = col().w_full().gap(4.0).child(
        muted(
            "Switch topology unavailable · select a node to inspect its interfaces",
            p,
        )
        .wrap(),
    );
    for node in nodes {
        let key = node_key(context, node);
        let selected = app.kueue_toggled.contains(&key);
        let (node_status, color) = status(node, p);
        let mut summary = row().gap(12.0).center_y();
        if let Ok(Some(report)) = &node.network.host {
            let mut groups = BTreeMap::new();
            for interface in &report.interfaces {
                let counts = groups.entry(interface.kind).or_insert((0usize, 0usize));
                counts.0 += 1;
                counts.1 += usize::from(interface.state == LinkState::Up);
            }
            for (interface_kind, (total, up)) in groups {
                summary = summary.child(muted(
                    match interface_kind {
                        InterfaceKind::Ethernet => format!("{total} Ethernet · {up} active"),
                        InterfaceKind::InfiniBand => format!("{total} InfiniBand"),
                    },
                    p,
                ));
            }
            summary = summary.child(el().grow(1.0)).child(freshness(report, p));
        } else {
            summary = summary.child(muted("Interface report unavailable", p));
        }
        map = map.child(
            row()
                .key(format!("map-{key}"))
                .role("button")
                .label(format!("{} network details", node.name))
                .focusable(true)
                .w_full()
                .gap(12.0)
                .px(8.0)
                .py(8.0)
                .center_y()
                .fill(if selected { p.c.hover } else { p.c.layer_01 })
                .hover(p.c.hover)
                .radius(p.k.radius.sm)
                .on_press(move |app: &mut App| toggle(app, &key))
                .child(
                    icon(
                        if selected {
                            &oc::CHEVRON_DOWN
                        } else {
                            &oc::CHEVRON_RIGHT
                        },
                        10.0,
                    )
                    .color(p.c.text_faint),
                )
                .child(
                    col()
                        .w(250.0)
                        .gap(3.0)
                        .child(
                            text(node.name.clone())
                                .font(p.mono(12.0, 520.0))
                                .color(p.c.text_base)
                                .truncate()
                                .help(node.name.clone()),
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
                            .truncate(),
                        ),
                )
                .child(text(node_status).font(p.k.ty.small).color(color).w(64.0))
                .child(summary.grow(1.0).min_w(0.0)),
        );
        if selected {
            map = map.child(
                crate::ui::clusters::hardware::details(context, node, app, p)
                    .key(format!("details-{}", node_key(context, node))),
            );
        }
    }
    map
}

fn disclosure(key: String, label: String, open: bool, p: &Paint) -> El {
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

fn interface_row(interface: &Interface, p: &Paint) -> El {
    let (state, color) = match interface.state {
        LinkState::Up => ("Active", p.pass),
        LinkState::Down => ("Inactive", p.c.text_muted),
        LinkState::Unknown => ("Unknown", warning(p)),
    };
    row()
        .key(interface.name.clone())
        .w_full()
        .h(25.0)
        .gap(12.0)
        .px(8.0)
        .center_y()
        .hover(p.c.hover)
        .child(
            text(interface.name.clone())
                .font(p.mono(12.0, 480.0))
                .color(p.c.text_base)
                .w(280.0)
                .truncate()
                .help(interface.name.clone()),
        )
        .child(
            row()
                .w(90.0)
                .gap(6.0)
                .center_y()
                .child(el().size(5.0, 5.0).radius(2.5).fill(color))
                .child(text(state).font(p.k.ty.small).color(color)),
        )
        .child(
            text(speed(interface.speed_mbps))
                .font(p.mono(12.0, 480.0))
                .color(p.c.text_base)
                .w(100.0),
        )
        .child(
            text(interface.pci.as_deref().unwrap_or("—").to_string())
                .font(p.mono(12.0, 480.0))
                .color(p.c.text_muted)
                .w(148.0),
        )
}

fn interfaces(context: &str, node: &GpuNode, report: &Report, app: &App, p: &Paint) -> El {
    let mut body = col().w_full().gap(2.0);
    for interface_kind in [InterfaceKind::Ethernet, InterfaceKind::InfiniBand] {
        let mut interfaces: Vec<_> = report
            .interfaces
            .iter()
            .filter(|interface| interface.kind == interface_kind)
            .collect();
        if interfaces.is_empty() {
            continue;
        }
        interfaces.sort_by_key(|interface| {
            (
                interface.state,
                std::cmp::Reverse(interface.speed_mbps),
                &interface.name,
            )
        });
        let up = interfaces
            .iter()
            .filter(|interface| interface.state == LinkState::Up)
            .count();
        let inactive = interfaces.len() - up;
        let key = format!(
            "interfaces-{}-{}",
            node_key(context, node),
            kind(interface_kind)
        );
        let open = app.kueue_toggled.contains(&key) != (interface_kind == InterfaceKind::Ethernet);
        let summary = format!(
            "{} · {} interfaces · {up} active",
            kind(interface_kind),
            interfaces.len()
        );
        body = body.child(disclosure(key.clone(), summary, open, p));
        if !open {
            continue;
        }
        let inactive_key = format!("{key}-inactive");
        let show_inactive = up == 0 || app.kueue_toggled.contains(&inactive_key);
        let mut table = col()
            .key(format!("{key}-table"))
            .w_full()
            .gap(1.0)
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .px(8.0)
                    .py(5.0)
                    .child(muted("Interface", p).w(280.0))
                    .child(muted("Host state", p).w(90.0))
                    .child(muted("Speed", p).w(100.0))
                    .child(muted("PCI address", p).w(148.0)),
            )
            .child(el().w_full().h(p.hair).fill(p.c.border_muted));
        for interface in interfaces {
            if show_inactive || interface.state == LinkState::Up {
                table = table.child(interface_row(interface, p));
            }
        }
        if inactive > 0 && up > 0 {
            table = table.child(
                Button::new(format!(
                    "{} {inactive} inactive / unknown",
                    if show_inactive { "Hide" } else { "Show" }
                ))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut App| toggle(app, &inactive_key))
                .build(p.k)
                .key(format!("{key}-inactive-toggle")),
            );
        }
        if interface_kind == InterfaceKind::InfiniBand {
            table = table.child(muted("IP-over-InfiniBand host state · physical RDMA link health and speed are not reported", p).wrap());
        }
        body = body.child(table);
    }
    body
}

pub(crate) fn details(context: &str, node: &GpuNode, app: &App, p: &Paint) -> El {
    let mut body = col().w_full().gap(4.0);
    match &node.network.host {
        Ok(Some(report)) => {
            body = body.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .center_y()
                    .child(
                        text("Interfaces")
                            .font(p.k.ty.ui_medium)
                            .color(p.c.text_base),
                    )
                    .child(el().grow(1.0))
                    .child(freshness(report, p)),
            );
            body = body.child(interfaces(context, node, report, app, p));
            if report
                .interfaces
                .iter()
                .any(|interface| interface.lldp == Some(false))
                && !report
                    .interfaces
                    .iter()
                    .any(|interface| interface.lldp == Some(true))
            {
                body = body.child(
                    muted(
                        "Switch neighbors unavailable · reported LLDP listeners are disabled",
                        p,
                    )
                    .wrap(),
                );
            }
        }
        Ok(None) if node.network.links.is_empty() => {
            body = body.child(muted("No NMState interface report for this node", p))
        }
        Err(issue) => body = body.child(muted(issue.clone(), p).wrap()),
        _ => {}
    }
    if !node.network.resources.is_empty() {
        let key = format!("network-resources-{}", node_key(context, node));
        let open = app.kueue_toggled.contains(&key);
        body = body.child(disclosure(
            key,
            format!(
                "Kubernetes network resources · {}",
                node.network.resources.len()
            ),
            open,
            p,
        ));
        if open {
            let mut table = col().w_full().gap(2.0).child(
                row()
                    .w_full()
                    .gap(12.0)
                    .px(8.0)
                    .child(muted("Resource", p).grow(1.0).min_w(0.0))
                    .child(muted("Allocatable / capacity", p).w(150.0)),
            );
            for resource in &node.network.resources {
                table = table.child(
                    row()
                        .key(resource.name.clone())
                        .w_full()
                        .h(24.0)
                        .gap(12.0)
                        .px(8.0)
                        .center_y()
                        .child(
                            text(resource.name.clone())
                                .font(p.mono(12.0, 480.0))
                                .color(p.c.text_base)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .help(resource.name.clone()),
                        )
                        .child(
                            muted(
                                amount(resource.capacity.allocatable, resource.capacity.capacity),
                                p,
                            )
                            .w(150.0),
                        ),
                );
            }
            body = body.child(table);
        }
    }
    body
}
