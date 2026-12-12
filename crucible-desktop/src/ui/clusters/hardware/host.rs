use std::collections::BTreeMap;

use rune::{El, col, el, row, text};

use crate::App;
use crate::kueue::GpuNode;
use crate::kueue::network::{LinkState, Report};
use crate::ui::Paint;
use crate::ui::clusters::hardware::{
    amount, connector, endpoint, model, muted, node_key, status, toggle, warning,
};
use crate::ui::desk::now;
use crate::ui::sidebar::age;

fn speed(mbps: Option<u64>) -> String {
    match mbps {
        Some(mbps) if mbps.is_multiple_of(1000) => format!("{} Gb/s", mbps / 1000),
        Some(mbps) => format!("{mbps} Mb/s"),
        None => "speed unknown".to_string(),
    }
}

fn state(state: LinkState) -> &'static str {
    match state {
        LinkState::Up => "Up",
        LinkState::Down => "Down",
        LinkState::Unknown => "Unknown",
    }
}

fn freshness(report: &Report, p: &Paint) -> El {
    let label = if report.at > 0 {
        format!("NMState report: {} ago", age(report.at, now()))
    } else {
        "NMState report time unknown".to_string()
    };
    let stamp = jiff::Timestamp::from_second(report.at)
        .map_or_else(|_| "Unknown report time".to_string(), |at| at.to_string());
    muted(label, p)
        .color(
            if report.at == 0 || now().saturating_sub(report.at) > 86400 {
                warning(p)
            } else {
                p.c.text_muted
            },
        )
        .help(stamp)
}

pub(crate) fn map(context: &str, nodes: &[&GpuNode], app: &App, p: &Paint) -> El {
    let mut map = col().w_full().gap(10.0).child(
        muted(
            "Fabric and switch topology not reported. Showing node interfaces where available.",
            p,
        )
        .wrap(),
    );
    for node in nodes {
        let Ok(Some(report)) = &node.network.host else {
            map = map.child(endpoint(context, node, app, p));
            continue;
        };
        let key = node_key(context, node);
        let selected = app.kueue_toggled.contains(&key);
        let (node_status, color) = status(node, p);
        let mut groups = BTreeMap::new();
        for interface in &report.interfaces {
            *groups
                .entry((interface.state, interface.speed_mbps))
                .or_insert(0usize) += 1;
        }
        map = map.child(
            row()
                .w_full()
                .center_y()
                .child(
                    col()
                        .key(format!("map-{key}"))
                        .role("button")
                        .label(format!("{} network details", node.name))
                        .focusable(true)
                        .w(280.0)
                        .gap(4.0)
                        .padding(8.0)
                        .border(p.hair, if selected { p.accent } else { p.c.border_muted })
                        .radius(p.k.radius.sm)
                        .hover(p.c.hover)
                        .on_press(move |app: &mut App| toggle(app, &key))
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
                        )
                        .child(text(node_status).font(p.k.ty.small).color(color)),
                )
                .child(connector(p))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .child(freshness(report, p))
                        .children(groups.into_iter().map(|((link, mbps), count)| {
                            muted(format!("{count} × {} · {}", speed(mbps), state(link)), p)
                        })),
                ),
        );
    }
    map
}

pub(crate) fn details(node: &GpuNode, p: &Paint) -> El {
    let mut body = col().w_full().gap(6.0);
    if !node.network.resources.is_empty() {
        body = body
            .child(muted(
                "Network resources · allocatable / reported capacity",
                p,
            ))
            .child(el().w_full().auto_fill_columns(250.0).gap(4.0).children(
                node.network.resources.iter().map(|resource| {
                    muted(
                        format!(
                            "{}  {}",
                            resource.name,
                            amount(resource.capacity.allocatable, resource.capacity.capacity)
                        ),
                        p,
                    )
                }),
            ));
    }
    match &node.network.host {
        Ok(Some(report)) => {
            body = body.child(freshness(report, p));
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
                        "Reported LLDP listeners are disabled; switch neighbors are unknown.",
                        p,
                    )
                    .wrap(),
                );
            }
            body = body.child(el().w_full().auto_fill_columns(250.0).gap(4.0).children(
                report.interfaces.iter().map(|interface| {
                    muted(
                        format!(
                            "{} · {} · {}",
                            interface.name,
                            speed(interface.speed_mbps),
                            state(interface.state)
                        ),
                        p,
                    )
                    .help(format!(
                        "PCI: {}",
                        interface.pci.as_deref().unwrap_or("not reported")
                    ))
                }),
            ));
        }
        Ok(None) if node.network.links.is_empty() => {
            body = body.child(muted("No NMState interface report for this node", p))
        }
        Err(issue) => body = body.child(muted(issue.clone(), p).wrap()),
        _ => {}
    }
    body
}
