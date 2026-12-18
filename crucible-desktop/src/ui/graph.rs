//! The Graph pane: the run's tasks as a mermaid flowchart, shaped and labelled like the web
//! graph, where a node selects its task and an edge selects what flows along it. The wheel or a
//! drag moves the flowchart, a pinch or Cmd with the wheel zooms it, and a double-click fits it.

use std::collections::HashMap;

use rune::{Color, Drag, El, Tx, col, el, icon, row, text};
use rune_kit::zoom_pan::CanvasBounds;
use rune_kit::{
    Button, ButtonVariant, Canvas, ControlSize, FindBar, IconButton, IconButtonVariant,
    SegmentedControl,
};
use rune_theme_opencode::icons as oc;

use crate::preview::Problem;
use crate::session::TaskView;
use crate::ui::detail::empty_run;
use crate::ui::graph_call::{self, Targets};
use crate::ui::graph_find::{self, Found};
use crate::ui::graph_source::{Edit, Ink, Shown, edits, graph_frame, graph_node, mermaid_source};
use crate::ui::skin::Graph;
use crate::ui::skin::evangelion::synapse;
use crate::ui::{Paint, Pane};
use crate::{App, GraphSource};

pub(crate) fn graph_view(pane: &Pane, app: &App, p: &Paint) -> El {
    let head = preview_head(pane, app, p);
    if pane.tasks.is_empty() {
        return col()
            .key("graph-empty")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .children(head)
            .child(empty_run(pane, p));
    }
    let mut marks = if pane.previewing && !pane.run_tasks.is_empty() {
        edits(pane.run_tasks, pane.tasks)
    } else {
        HashMap::new()
    };
    if pane.previewing
        && let Some(preview) = &pane.preview
    {
        marks.extend(
            preview
                .broken
                .iter()
                .map(|name| (name.clone(), Edit::Broken)),
        );
    }
    let targets = Targets::new(pane.calls, pane.pack.as_ref().ok().copied());
    let shown = Shown {
        open: app.run.expanded.as_deref(),
        folded: &app.run.folded,
        marks: &marks,
        targets: &targets,
        call_folds: &app.run.call_folds,
        picked: app
            .run
            .call_node
            .as_ref()
            .map(|node| (node.frame.as_str(), node.ask.node.as_str())),
    };
    let source = mermaid_source(pane.tasks, &shown, &Ink::of(p));
    let mut style = crate::ui::graph_source::diagram_style(p.dark);
    style.font = p.mono(11.5, 400.0);
    style.max_width = f32::MAX;
    if compact(app) {
        style.node_pad = [14.0, 6.0];
        style.flow_gaps = [14.0, 20.0, 8.0];
    } else {
        style.node_pad = [18.0, 10.0];
    }
    style.surface = Color::TRANSPARENT;
    style.surface_border = Color::TRANSPARENT;
    style.node_fill = p.c.layer_02;
    style.node_border = p.c.border_base;
    style.line = p.c.border_strong;
    style.text = p.c.text_base;
    if p.skin.graph == Graph::Synapse {
        style.font.weight = 600.0;
        style.node_fill = Color::TRANSPARENT;
        style.node_border = Color::TRANSPARENT;
        style.text = synapse::label();
    }
    style.muted = p.c.text_muted;
    let spot_for = |target: &rune_mermaid::Target, spot: El| {
        let pointer = |spot: El, help: String| spot.cursor(rune::Cursor::Pointer).help(help);
        match target {
            rune_mermaid::Target::Node(id) => match graph_node(pane.tasks, id) {
                Some((task, Some(key))) => instance_spot(spot, task, key),
                Some((task, None)) => {
                    let name = task.name.clone();
                    let help = pane
                        .preview
                        .as_ref()
                        .filter(|_| pane.previewing)
                        .and_then(|preview| preview.task_errors.get(&name))
                        .filter(|errors| !errors.is_empty())
                        .map(|errors| format!("{name}: {}", errors.join(" | ")))
                        .unwrap_or_else(|| name.clone());
                    let error_at = pane
                        .preview
                        .as_ref()
                        .filter(|_| pane.previewing)
                        .and_then(|preview| preview.error_location(&name));
                    pointer(spot, help).on_press_tx(move |app: &mut App, tx: &mut Tx| {
                        app.hold_graph_view(tx);
                        if let Some((path, line)) = error_at.clone() {
                            app.open_path_in_editor(&path, line as usize);
                        }
                        app.select_graph_task(&name, None);
                    })
                }
                None => graph_call::target_spot(spot, pane, &targets, app, id),
            },
            rune_mermaid::Target::Edge { from, to } => {
                let (Some((from, _)), Some((task, key))) =
                    (graph_node(pane.tasks, from), graph_node(pane.tasks, to))
                else {
                    return spot;
                };
                if from.name == task.name {
                    return spot;
                }
                if let Some(key) = key {
                    return instance_spot(spot, task, key);
                }
                let (name, by) = (task.name.clone(), from.name.clone());
                if task.depends_on.contains(&from.name) {
                    pointer(spot, format!("What {by} hands {name}")).on_press_tx(
                        move |app: &mut App, tx: &mut Tx| {
                            app.hold_graph_view(tx);
                            app.select_graph_task(&name, Some(&by));
                        },
                    )
                } else if from.revise.contains(&task.name) {
                    pointer(spot, format!("{name}'s rounds, each sent back by {by}")).on_press_tx(
                        move |app: &mut App, tx: &mut Tx| {
                            app.hold_graph_view(tx);
                            app.select_graph_task(&name, None);
                        },
                    )
                } else {
                    spot
                }
            }
            rune_mermaid::Target::Frame(id) => match graph_frame(pane.tasks, id) {
                Some((_, task)) if task.is_block() => {
                    let name = task.name.clone();
                    spot.on_press_tx(move |app: &mut App, tx: &mut Tx| {
                        app.hold_graph_view(tx);
                        app.select_graph_task(&name, None);
                    })
                    .child(fold_handle(
                        task,
                        app.run.folded.contains(&task.name),
                        p,
                    ))
                }
                Some((at, task)) if at.instance.is_some() || task.instances.is_empty() => {
                    graph_call::frame_spot(spot, at, task, &targets, app, p)
                }
                Some((_, task)) => {
                    spot.child(fold_handle(task, app.run.folded.contains(&task.name), p))
                }
                None => spot,
            },
        }
    };
    let decorate = |target: &rune_mermaid::Target, spot: El| {
        spot_for(target, spot)
            .on_drag(|app: &mut App, d: &mut Drag, tx: &mut Tx| app.run.camera.handle_drag(d, tx))
    };
    let model = rune_mermaid::prepare_drawing(
        &source,
        &style,
        rune_mermaid::Hover::Edges,
        p.c.text_base.alpha(0.9),
    );
    let body = match model {
        Some(model) => {
            let query = app.run.graph_find.text.trim();
            let found = graph_find::found(model.labels(), model.places(), query);
            let at = app.run.graph_found;
            let marks = |key: &str| {
                found
                    .iter()
                    .enumerate()
                    .filter(|(_, label)| label.key == key)
                    .flat_map(|(n, label)| {
                        label
                            .ranges
                            .iter()
                            .map(move |range| p.k.find_highlight(range.clone(), at == Some(n)))
                    })
                    .collect()
            };
            let mut drawing = model.draw_with(marks, &decorate);
            if p.skin.graph == Graph::Synapse {
                let [w, h] = drawing.size;
                let under =
                    synapse::under(pane.tasks, model.places(), style.node_pad, drawing.size, p);
                drawing.el = el().size(w, h).child(under).child(drawing.el);
            }
            canvas(drawing, &found, pane.tasks, app, p)
        }
        None => col().key("graph-fallback").w_full().padding(24.0).child(
            text("This run's graph did not read as a flowchart.".to_string())
                .font(p.k.ty.ui)
                .color(p.c.text_muted),
        ),
    };
    col()
        .key("graph-pane")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .children(head)
        .child(body)
}

/// Whether the run on screen draws compact: as it was switched, else as the setting says.
fn compact(app: &App) -> bool {
    app.run.compact_graph.unwrap_or(app.settings.compact_graph)
}

const CANVAS: &str = "graph-canvas";

const STEP: f32 = 1.25;

fn canvas(
    drawing: rune_mermaid::Drawing,
    found: &[Found],
    tasks: &[TaskView],
    app: &App,
    p: &Paint,
) -> El {
    let pane = rune::memo::layout_size(CANVAS).unwrap_or([1.0, 1.0]);
    let matches = found.iter().map(|label| label.middle).collect();
    let canvas = Canvas::new(
        |app: &mut App| &mut app.run.camera,
        drawing.size,
        drawing.el,
    )
    .key("graph-zoom-pan")
    .label("Graph")
    .padding(16.0)
    .min_scale(0.2)
    .max_scale(4.0)
    .grows(true)
    .bounds(CanvasBounds::Unbounded)
    .build(&app.run.camera, pane);
    col()
        .key(CANVAS)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .clip_soft(0.0)
        .child(canvas)
        .children(app.run.graph_finding.then(|| find_bar(app, matches, p)))
        .child(controls(tasks, app, p))
        .children(
            app.run
                .expanded
                .as_deref()
                .and_then(|name| tasks.iter().find(|t| t.name == name))
                .map(|task| selection_card(task, app, p)),
        )
}

fn selection_card(task: &TaskView, app: &App, p: &Paint) -> El {
    let name = task.name.clone();
    let from = app.run.inspect.from.clone();
    let pick = app.run.inspect.pick.clone();
    let selected = match &pick {
        Some(crate::inspect::Pick::Instance(key)) => format!("{name}[{key}]"),
        _ => task.execution_path.clone().unwrap_or_else(|| name.clone()),
    };
    let log = selected.clone();
    row()
        .key("graph-selection")
        .pin(
            Some(8.0),
            Some(if app.run.graph_finding { 52.0 } else { 8.0 }),
            None,
            None,
        )
        .gap(8.0)
        .padding(8.0)
        .center_y()
        .radius(8.0)
        .fill(p.c.layer_02)
        .border(0.5, p.c.border_base)
        .child(
            text(format!(
                "{selected} · {}",
                task.phase.unwrap_or(task.state().label())
            ))
            .font(p.k.ty.small)
            .color(p.c.text_base)
            .truncate(),
        )
        .child(
            Button::new("Open details")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut App| match &pick {
                    Some(crate::inspect::Pick::Instance(key)) => app.pick_instance(&name, key),
                    _ => app.pick_task(&name, from.as_deref()),
                })
                .build(p.k),
        )
        .child(
            Button::new("Logs")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut App| {
                    app.filter_log(Some(&log));
                    app.show_pane(crate::workspace::PaneKind::Log);
                })
                .build(p.k),
        )
        .child(
            IconButton::new(&rune_kit::glyphs::CLOSE)
                .variant(IconButtonVariant::GhostMuted)
                .label("Clear graph selection")
                .on_press(|app: &mut App| app.run.expanded = None)
                .build(p.k),
        )
}

const FIND: f32 = 300.0;
const NOTES_MAX: f32 = 150.0;

const FIND_FIELD: &str = "graph-find";

/// Puts the find field away and its text with it.
fn close_find(app: &mut App) {
    app.run.graph_finding = false;
    app.run.graph_find = rune::TextEdit::default();
    app.run.graph_found = None;
}

fn find_bar(app: &App, matches: Vec<[f32; 2]>, p: &Paint) -> El {
    let total = matches.len();
    let active = app.run.graph_found.filter(|at| *at < total);
    el().key("graph-find-bar")
        .pin(Some(8.0), Some(8.0), None, None)
        .child(
            FindBar::new(&app.run.graph_find)
                .width(Some(FIND))
                .placeholder("Find")
                .input_key(FIND_FIELD)
                .matches(active, total)
                .on_edit(|app: &mut App| &mut app.run.graph_find)
                .on_change(|app: &mut App, _: &mut Tx| app.run.graph_found = None)
                .on_step(move |app: &mut App, forward, tx: &mut Tx| {
                    app.run.graph_found = graph_find::step(app.run.graph_found, total, forward);
                    if let Some(shown) = app.run.graph_found.and_then(|at| matches.get(at)) {
                        let camera = &mut app.run.camera;
                        let [w, h] = camera.geom().viewport;
                        let [x, y] = camera.to_viewport(*shown);
                        camera.pan_by([w / 2.0 - x, h / 2.0 - y], tx);
                    }
                })
                .on_close(|app: &mut App, _: &mut Tx| close_find(app))
                .build(p.k),
        )
}

fn controls(tasks: &[TaskView], app: &App, p: &Paint) -> El {
    let button = |icon: &'static rune::Icon, says: &str| {
        IconButton::new(icon)
            .variant(IconButtonVariant::GhostMuted)
            .label(says)
            .help(says)
    };
    let fanouts: Vec<String> = tasks
        .iter()
        .filter(|task| task.is_block() || !task.instances.is_empty())
        .map(|task| task.name.clone())
        .collect();
    let all_folded = fanouts.iter().all(|name| app.run.folded.contains(name));
    let density = if compact(app) {
        "Roomy graph"
    } else {
        "Compact graph"
    };
    let fold = (!fanouts.is_empty()).then(|| {
        let (icon, says) = if all_folded {
            (&oc::EXPAND, "Unfold every block and fan-out")
        } else {
            (&oc::COLLAPSE, "Fold every block and fan-out")
        };
        button(icon, says)
            .on_press_tx(move |app: &mut App, tx: &mut Tx| {
                app.hold_graph_view(tx);
                for name in &fanouts {
                    if all_folded {
                        app.run.folded.remove(name);
                    } else {
                        app.run.folded.insert(name.clone());
                    }
                }
            })
            .build(p.k)
            .key("graph-fold-all")
    });
    row()
        .key("graph-controls")
        .pin(None, Some(8.0), Some(8.0), None)
        .padding(2.0)
        .center_y()
        .radius(8.0)
        .fill(p.c.layer_02)
        .border(0.5, p.c.border_base)
        .child(
            button(&oc::MAGNIFYING_GLASS, "Find")
                .on_press_tx(|app: &mut App, tx: &mut Tx| {
                    if app.run.graph_finding {
                        close_find(app);
                    } else {
                        app.run.graph_finding = true;
                        tx.focus_when_shown(FIND_FIELD, false);
                    }
                })
                .build(p.k)
                .key("graph-find-toggle"),
        )
        .child(
            button(&oc::OUTLINE_MAGNIFIER_MINUS, "Zoom out")
                .on_press_tx(|app: &mut App, tx: &mut Tx| app.run.camera.zoom_by(1.0 / STEP, tx))
                .build(p.k)
                .key("graph-zoom-out"),
        )
        .child(
            button(&oc::OUTLINE_MAGNIFIER_PLUS, "Zoom in")
                .on_press_tx(|app: &mut App, tx: &mut Tx| app.run.camera.zoom_by(STEP, tx))
                .build(p.k)
                .key("graph-zoom-in"),
        )
        .child(
            button(&oc::RESET, "Reset view")
                .on_press_tx(|app: &mut App, tx: &mut Tx| app.run.camera.fit(tx))
                .build(p.k)
                .key("graph-reset"),
        )
        .children(fold)
        .child(
            button(&oc::DOT_GRID, density)
                .on_press(|app: &mut App| app.run.compact_graph = Some(!compact(app)))
                .build(p.k)
                .key("graph-density"),
        )
}

pub(crate) const HANDLE: f32 = 16.0;

/// The corner of a fan-out's frame: a press folds its instances away or shows them.
fn fold_handle(task: &TaskView, folded: bool, p: &Paint) -> El {
    let name = task.name.clone();
    let (glyph, help) = if folded {
        (&oc::CHEVRON_RIGHT, format!("Show {name}'s instances"))
    } else {
        (&oc::CHEVRON_DOWN, format!("Fold {name}'s instances"))
    };
    el().key(format!("graph-fold-{name}"))
        .absolute(0.0, 0.0)
        .size(HANDLE, HANDLE)
        .center()
        .cursor(rune::Cursor::Pointer)
        .help(help)
        .on_press_tx(move |app: &mut App, tx: &mut Tx| {
            app.hold_graph_view(tx);
            app.toggle_folded(&name);
        })
        .child(icon(glyph, 10.0).color(p.c.icon_faint))
}

/// A spot that opens instance `key` of `task`.
fn instance_spot(spot: El, task: &TaskView, key: &str) -> El {
    let (name, key) = (task.name.clone(), key.to_string());
    spot.cursor(rune::Cursor::Pointer)
        .help(format!("{name}[{key}]"))
        .on_press_tx(move |app: &mut App, tx: &mut Tx| {
            app.hold_graph_view(tx);
            app.select_graph_task(&name, None);
            app.run.inspect.pick = Some(crate::inspect::Pick::Instance(key.clone()));
        })
}

/// Above the graph while there is a compiled pack: which to show, what the edit changed, and
/// why it does not compile.
fn preview_head(pane: &Pane, app: &App, p: &Paint) -> Option<El> {
    let preview = pane.preview.as_ref()?;
    let has_run =
        pane.previewing && !pane.run_tasks.is_empty() || !pane.previewing && !pane.tasks.is_empty();
    let mut head = col().key("preview-head").w_full().gap(6.0);
    let mut bar = row().w_full().gap(10.0).center_y();
    if has_run {
        const SOURCES: [GraphSource; 2] = [GraphSource::Run, GraphSource::Preview];
        bar = bar.child(
            SegmentedControl::new(&["Run", "Working copy"], Some(usize::from(pane.previewing)))
                .label("Graph source")
                .width(Some(250.0))
                .on_pick(|app: &mut App, i: usize, _: &mut Tx| {
                    app.remote.graph_source = Some(SOURCES[i])
                })
                .build(p.k)
                .key("graph-source"),
        );
    }
    if pane.previewing && !pane.run_tasks.is_empty() {
        let marks = edits(pane.run_tasks, pane.tasks);
        let added = marks.values().filter(|e| **e == Edit::Added).count();
        let changed = marks.len() - added;
        let removed: Vec<&str> = pane
            .run_tasks
            .iter()
            .filter(|r| !pane.tasks.iter().any(|t| t.name == r.name))
            .map(|r| r.name.as_str())
            .collect();
        let mut said = vec![format!("+{added} new"), format!("~{changed} changed")];
        if !removed.is_empty() {
            said.push(format!(
                "\u{2212}{} removed: {}",
                removed.len(),
                removed.join(", ")
            ));
        }
        bar = bar.child(
            text(said.join(" \u{b7} "))
                .font(p.mono(10.5, 400.0))
                .color(p.c.text_muted)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    }
    head = head.child(bar);
    let notes: Vec<(&Problem, Color)> = preview
        .problems
        .iter()
        .map(|problem| (problem, p.fail))
        .chain(preview.warnings.iter().map(|w| (w, p.c.warning.icon)))
        .collect();
    if notes.is_empty() {
        return Some(head);
    }
    let open = app
        .remote
        .notes_open
        .unwrap_or(!preview.problems.is_empty());
    let mut said = Vec::new();
    for (count, one, many) in [
        (preview.problems.len(), "problem", "problems"),
        (preview.warnings.len(), "warning", "warnings"),
    ] {
        if count > 0 {
            said.push(format!("{count} {}", if count == 1 { one } else { many }));
        }
    }
    head = head.child(
        row()
            .key("preview-notes-toggle")
            .role("button")
            .label(if open { "Hide notes" } else { "Show notes" })
            .expanded(open)
            .focusable(true)
            .w_full()
            .gap(6.0)
            .py(2.0)
            .center_y()
            .cursor(rune::Cursor::Pointer)
            .on_press(move |app: &mut App| app.remote.notes_open = Some(!open))
            .child(
                icon(
                    if open {
                        &oc::CHEVRON_DOWN
                    } else {
                        &oc::CHEVRON_RIGHT
                    },
                    12.0,
                )
                .color(p.c.icon_muted),
            )
            .child(text(said.join(" \u{b7} ")).font(p.k.ty.small_medium).color(
                if preview.problems.is_empty() {
                    p.c.warning.icon
                } else {
                    p.fail
                },
            )),
    );
    if !open {
        return Some(head);
    }
    let mut list = col()
        .key("preview-notes")
        .w_full()
        .max_h(NOTES_MAX * p.k.text_scale())
        .gap(4.0)
        .pr(6.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(8.0);
    for (i, (note, color)) in notes.into_iter().enumerate() {
        let mut line = row()
            .key(format!("preview-note-{i}"))
            .w_full()
            .gap(8.0)
            .child(
                text(note.short.clone())
                    .font(p.mono(10.5, 400.0))
                    .color(color)
                    .grow(1.0)
                    .min_w(0.0)
                    .max_lines(3)
                    .wrap()
                    .selectable(true),
            );
        if let Some((path, at)) = note.at.clone() {
            line = line.child(
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |app: &mut App| app.open_path_in_editor(&path, at as usize))
                    .build(p.k)
                    .key(format!("preview-note-open-{i}")),
            );
        }
        list = list.child(line);
    }
    head = head.child(list);
    Some(head)
}
