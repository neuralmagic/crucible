//! The run's tasks as cards: what each one is, what it ran on, what it did and what it left.

mod expanded;
mod rounds;

use crucible_contract::session::{BlockedReasonKind, TaskStatus, TransportCause};
use rune::{Color, El, ScrollSpec, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize};
use rune_theme_opencode::icons as oc;
use serde_json::Value;

use crate::App;
use crate::live::calls::{self, Jump, LiveCall};
use crate::logline::{Activity, LogLine, activity};
use crate::session::{InstanceCounts, LinkView, Outcome, TaskState, TaskView};
use crate::ui::tasks::expanded::expanded;
use crate::ui::tasks::rounds::{round_of, round_spend, round_strip};
use crate::ui::{Paint, Tone, flag, meter, tag, working};

const LINK_CHIPS: usize = 4;

pub(crate) fn status_color(status: TaskStatus, p: &Paint) -> Color {
    match status {
        TaskStatus::Pass => p.pass,
        TaskStatus::Skipped | TaskStatus::NotTaken => p.c.text_muted,
        TaskStatus::Blocked => p.fail.mix(p.c.text_muted, 0.5),
        TaskStatus::Fail | TaskStatus::Transport | TaskStatus::Truncated => p.fail,
    }
}

/// The run's tasks as cards. Before a live run's session arrives (a run on a spoke cluster
/// streams only its log until it ends), each task its log names gets a card of its own.
pub(crate) fn task_list(
    app: &App,
    tasks: &[TaskView],
    calls: &[LiveCall],
    log: &[LogLine],
    live: bool,
    empty: El,
    p: &Paint,
) -> El {
    let mut list = col()
        .key("tasks")
        .role("list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .pr(4.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_anchor()
        .scroll_edge_fade(10.0);
    if tasks.is_empty() {
        let named = streamed_tasks(log);
        if !live || named.is_empty() {
            return list.child(empty);
        }
        return list.children(named.into_iter().map(|name| streamed_card(name, p)));
    }
    let rerunnable = app.rerunnable().is_some();
    let editable = app.shown_preview().is_some_and(|p| p.source.is_some());
    for task in ordered_tasks(tasks) {
        if tasks.iter().any(|parent| {
            parent.is_block()
                && parent.name != task.name
                && crate::session::within(&task.name, &parent.name)
                && app.run.folded.contains(&parent.name)
        }) {
            continue;
        }
        let open = app.run.expanded.as_deref() == Some(task.name.as_str());
        let rerun = rerunnable && !task.state().is_running();
        let link = open
            .then(|| app.link_here(Some(&task.name)))
            .flatten()
            .map(|link| link.url());
        let shown = Shown {
            open,
            rerun,
            editable,
            link,
            target: open.then(|| calls::target(task, calls)).flatten(),
        };
        list = list.child(card(task, tasks, &activity(log, &task.name), shown, p));
    }
    list
}

pub(crate) fn execution_table(task: &TaskView, p: &Paint) -> El {
    let mut table = col()
        .w_full()
        .gap(4.0)
        .key(format!("executions-{}", task.name));
    if task.executions.is_empty() {
        return table;
    }
    table = table.child(
        text("Executions · status · time · spend · output")
            .font(p.k.ty.small)
            .color(p.c.text_muted),
    );
    for execution in &task.executions {
        let path = execution.key.clone();
        let ancestors: Vec<_> = task
            .name
            .match_indices('/')
            .map(|(at, _)| &task.name[..at])
            .collect();
        let blocks = crucible_contract::path::Blocks::of(ancestors);
        let scope = if task.is_block() {
            path.clone()
        } else {
            blocks
                .parse(&path)
                .ok()
                .and_then(|path| path.parent())
                .map_or_else(|| path.clone(), |parent| parent.to_string())
        };
        let selected = task.name.clone();
        let result = execution.result.as_ref();
        let timing = result.map_or_else(
            || "—".to_owned(),
            |r| format!("{:.2}s · ${:.4}", r.secs, r.cost_usd),
        );
        let output = result
            .and_then(|r| r.output.as_ref())
            .map(output_preview)
            .unwrap_or_default();
        let reason = task
            .loop_stops
            .get(&execution.key)
            .map_or("", |reason| reason.label());
        table = table.child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(button(&path.clone(), p, move |app: &mut App| {
                    app.select_execution(Some(scope.clone()));
                    app.run.expanded = Some(selected.clone());
                }))
                .child(
                    text(format!("{} · {timing} {reason}", execution.state().label()))
                        .font(p.k.ty.small)
                        .color(p.c.text_muted),
                )
                .child(
                    text(output)
                        .font(p.mono(10.5, 400.0))
                        .color(p.c.text_base)
                        .grow(1.0)
                        .truncate()
                        .selectable(true),
                ),
        );
    }
    table
}

fn output_preview(value: &Value) -> String {
    let brief = |value: &Value| match value {
        Value::String(value) => value.chars().take(64).collect(),
        Value::Array(items) => format!("[{} items]", items.len()),
        Value::Object(fields) => format!("{{{} fields}}", fields.len()),
        _ => value.to_string(),
    };
    match value.as_object() {
        Some(fields) => fields
            .iter()
            .take(6)
            .map(|(key, value)| format!("{key}: {}", brief(value)))
            .collect::<Vec<_>>()
            .join(" · "),
        None => brief(value),
    }
}

/// How a card shows: open or not, and what its open panel offers.
struct Shown {
    open: bool,
    /// The run can be rerun from this task.
    rerun: bool,
    /// The task's definition can be opened in the editor.
    editable: bool,
    link: Option<String>,
    target: Option<(&'static str, Jump)>,
}

fn card(task: &TaskView, tasks: &[TaskView], activity: &Activity, shown: Shown, p: &Paint) -> El {
    let Shown {
        open,
        rerun,
        editable,
        link,
        target,
    } = shown;
    let state = task.state();
    let name = task.name.clone();

    let mut title = row().w_full().gap(8.0).center_y().child(
        text(task.short_name().to_string())
            .font(p.mono(12.5, 500.0))
            .color(p.c.text_base)
            .shrink()
            .truncate(),
    );
    if let Some(phase) = task.phase {
        title = title.child(tag(phase, p));
    }
    if task.loop_stops.len() == 1
        && let Some(reason) = task.loop_stops.values().next()
    {
        title = title.child(tag(reason.label(), p));
    }
    if task.section == "catch" {
        title = title.child(flag("catch", Tone::Warning, None, p));
    } else if task.section == "ensure" {
        title = title.child(tag("ensure", p));
    }
    if task.is_block() {
        let block = task.name.clone();
        title = title.child(
            Button::new("Fold / unfold")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .on_press_tx(move |app: &mut App, tx: &mut rune::Tx| {
                    app.hold_graph_view(tx);
                    app.toggle_folded(&block);
                })
                .build(p.k),
        );
        title = title.child(tag("block", p));
        if let Some(loop_label) = task.loop_label(task.rounds.last().map(|r| r.n)) {
            title = title.child(tag(&format!("loop {loop_label}"), p));
        }
        if task.is_fanout() {
            let total = if !task.instances.is_empty() {
                task.instances.len()
            } else if !task.over_items.is_empty() {
                task.over_items.len()
            } else {
                task.repeat.map_or(0, |r| usize::try_from(r).unwrap_or(0))
            };
            title = title.child(tag(
                &if total > 0 {
                    format!("\u{d7}{total}")
                } else {
                    "fan-out".to_string()
                },
                p,
            ));
        }
    } else if task.is_fanout() {
        let total = task.instances.len();
        title = title.child(tag(
            &if total > 0 {
                format!("fan-out \u{d7}{total}")
            } else {
                "fan-out".to_string()
            },
            p,
        ));
    }
    if let Some(revised) = &task.revised {
        title = title.child(tag(&round_of(task, revised.max_rounds), p));
    }
    if !task.required {
        title = title.child(flag("advisory", Tone::Warning, None, p));
    }
    if let TaskState::Running(attempt) = state
        && attempt > 1
    {
        title = title.child(el().grow(1.0)).child(
            text(format!("try {attempt}"))
                .font(p.k.ty.small_medium)
                .color(p.live),
        );
    }

    let mut body = col().w_full().gap(6.0).child(title);
    if let Some((first, more)) = task.command_brief().filter(|_| !open) {
        let more = match more {
            0 => String::new(),
            n => format!("  +{n}"),
        };
        body = body.child(
            text(format!("$ {first}{more}"))
                .font(p.mono(10.5, 400.0))
                .color(p.c.text_muted)
                .truncate(),
        );
    }
    let facts = facts(task, activity);
    if !facts.is_empty() {
        body = body.child(
            text(facts.join("  \u{b7}  "))
                .font(p.k.ty.caption())
                .color(p.c.text_muted)
                .truncate(),
        );
    }
    if !task.instances.is_empty() {
        body = body.child(fanout_bar(task.instance_counts(), &task.name, p));
    }
    if let Some(revised) = &task.revised {
        body = body.child(round_strip(task, revised.max_rounds, p));
    }
    if let Some(line) = headline(task, state, activity, p) {
        body = body.child(line);
    }
    let links = task.links();
    if !links.is_empty() {
        body = body.child(link_chips(&links, p));
    }
    if open {
        body = body.child(expanded(task, tasks, rerun, editable, link, target, p));
    }

    let card = row()
        .key(format!("task-{}", task.name))
        .role("listitem")
        .label(format!("{} \u{2014} {}", task.name, state_label(state)))
        .w_full()
        .gap(10.0)
        .px(12.0)
        .py(10.0)
        .radius(p.k.radius.lg)
        .fill(if open { p.c.layer_02 } else { p.c.layer_01 })
        .border(
            p.hair,
            if open {
                p.c.border_base
            } else {
                p.c.border_muted
            },
        )
        .hover(p.c.hover)
        .press(p.c.pressed)
        .focusable(true)
        .on_press(move |app: &mut App| app.toggle_task(&name))
        .child(row().size(16.0, 18.0).center().child(state_mark(state, p)))
        .child(body.grow(1.0).min_w(0.0));
    let depth = task.depth();
    if depth == 0 {
        return card;
    }
    let indent = f32::from(u16::try_from(depth).unwrap_or(u16::MAX)) * 16.0;
    row()
        .key(format!("nested-{}", task.name))
        .w_full()
        .pl(indent)
        .gap(8.0)
        .child(el().w(2.0).h_full().radius(1.0).fill(p.c.border_base))
        .child(card.grow(1.0).min_w(0.0))
}

fn ordered_tasks(tasks: &[TaskView]) -> Vec<&TaskView> {
    let mut out = Vec::with_capacity(tasks.len());
    let mut visited = vec![false; tasks.len()];
    for (i, task) in tasks.iter().enumerate() {
        if task.parent.is_empty() || !tasks.iter().any(|t| t.name == task.parent) {
            push_tree(tasks, i, &mut visited, &mut out);
        }
    }
    for (i, task) in tasks.iter().enumerate() {
        if !visited[i] {
            out.push(task);
        }
    }
    out
}

fn push_tree<'a>(
    tasks: &'a [TaskView],
    i: usize,
    visited: &mut [bool],
    out: &mut Vec<&'a TaskView>,
) {
    if visited[i] {
        return;
    }
    visited[i] = true;
    let task = &tasks[i];
    out.push(task);
    if !task.is_block() {
        return;
    }
    for section in ["", "task", "catch", "ensure"] {
        for (c, child) in tasks.iter().enumerate() {
            if child.parent == task.name && child.section == section {
                push_tree(tasks, c, visited, out);
            }
        }
    }
}

/// The task's state as an icon: a ring while pending, a turning arc while running, then a check, a
/// cross or a ban sign.
pub(crate) fn state_mark(state: TaskState, p: &Paint) -> El {
    let glyph = |g, ink| icon(g, 16.0).color(ink);
    match state {
        TaskState::Pending => el()
            .size(12.0, 12.0)
            .radius(6.0)
            .border(1.0, p.c.text_faint),
        TaskState::Running(_) => working(p, 14.0),
        TaskState::Settled(status) => match status {
            TaskStatus::Pass => glyph(&oc::CIRCLE_CHECK, p.pass),
            TaskStatus::Skipped | TaskStatus::NotTaken => {
                glyph(&oc::CIRCLE_BAN_SIGN, p.c.icon_faint)
            }
            TaskStatus::Blocked => glyph(&oc::CIRCLE_BAN_SIGN, status_color(status, p)),
            TaskStatus::Fail | TaskStatus::Transport | TaskStatus::Truncated => {
                glyph(&oc::CIRCLE_X, p.fail)
            }
        },
    }
}

/// The tasks a log names, in the order they first spoke.
pub(crate) fn streamed_tasks(log: &[LogLine]) -> Vec<&str> {
    let mut seen: Vec<&str> = Vec::new();
    for name in log.iter().filter_map(|line| line.task.as_deref()) {
        if !seen.contains(&name) {
            seen.push(name);
        }
    }
    seen
}

fn streamed_card(name: &str, p: &Paint) -> El {
    row()
        .key(format!("streamed-{name}"))
        .role("listitem")
        .label(format!("{name} \u{2014} running"))
        .w_full()
        .gap(10.0)
        .px(12.0)
        .py(10.0)
        .radius(p.k.radius.lg)
        .fill(p.c.layer_01)
        .border(p.hair, p.c.border_muted)
        .child(
            row()
                .size(16.0, 18.0)
                .center()
                .child(state_mark(TaskState::Running(1), p)),
        )
        .child(
            text(name.to_string())
                .font(p.mono(12.5, 500.0))
                .color(p.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
}

/// Only states that need attention get a colour; the rest read as plain text.
pub(crate) fn label_ink(state: TaskState, p: &Paint) -> Color {
    match state {
        TaskState::Running(_) => p.live,
        TaskState::Settled(
            TaskStatus::Fail | TaskStatus::Transport | TaskStatus::Truncated | TaskStatus::Blocked,
        ) => p.fail,
        _ => p.c.text_faint,
    }
}

pub(crate) fn state_label(state: TaskState) -> String {
    match state {
        TaskState::Running(attempt) if attempt > 1 => format!("running \u{b7} try {attempt}"),
        state => state.label().replace('_', " "),
    }
}

/// The one-line summary under the title: agent, timing, spend, retries, activity.
fn facts(task: &TaskView, activity: &Activity) -> Vec<String> {
    let mut facts = Vec::new();
    if let Some(agent) = task.agent() {
        let parts: Vec<&str> = [
            agent.harness.as_str(),
            agent.model.as_str(),
            agent.effort.as_str(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
        if !parts.is_empty() {
            facts.push(parts.join(" \u{b7} "));
        }
    }
    if let Some(result) = &task.result {
        if result.secs > 0.0 {
            facts.push(duration(result.secs));
        }
        if result.cost_usd > 0.0 {
            facts.push(format!("${:.4}", result.cost_usd));
        }
    } else if let Some(spent) = Some(round_spend(task)).filter(|spent| *spent > 0.0) {
        facts.push(format!("${spent:.4}"));
    } else if let Some(attempt) = task.attempt.filter(|a| a.estimate_usd > 0.0) {
        facts.push(format!("est ${:.2}/try", attempt.estimate_usd));
    }
    let retries = task.retries();
    if retries > 0 {
        facts.push(format!(
            "{retries} {}",
            if retries == 1 { "retry" } else { "retries" }
        ));
    }
    if activity.tools > 0 {
        let failed = if activity.failed_tools > 0 {
            format!(" ({} failed)", activity.failed_tools)
        } else {
            String::new()
        };
        facts.push(format!("{} tool calls{failed}", activity.tools));
    }
    if activity.tokens > 0 {
        facts.push(format!("{} tokens", count(activity.tokens)));
    }
    facts
}

/// What the reader most needs next: what a live task is doing, why a task stopped, or what it
/// produced.
fn headline(task: &TaskView, state: TaskState, activity: &Activity, p: &Paint) -> Option<El> {
    let settled = task
        .result
        .as_ref()
        .or_else(|| task.rounds.last().and_then(|round| round.result.as_ref()));
    let (line, ink) = match (state, settled) {
        (TaskState::Running(_), _) => (
            activity
                .last
                .clone()
                .unwrap_or_else(|| "starting".to_string()),
            p.live,
        ),
        (_, Some(result)) => {
            if let Some(why) = stopped_why(result) {
                (why, status_color(result.status, p))
            } else if !result.note.is_empty() {
                (result.note.clone(), p.c.text_muted)
            } else {
                let output = result.output.as_ref().and_then(output_headline)?;
                (output, p.c.text_base)
            }
        }
        _ if !task.when.is_empty() => (format!("when {}", task.when), p.c.text_muted),
        _ => return None,
    };
    Some(
        text(line)
            .font(p.mono(11.5, 400.0))
            .color(ink)
            .w_full()
            .max_lines(2)
            .wrap(),
    )
}

fn stopped_why(result: &Outcome) -> Option<String> {
    if let Some(blocked) = &result.blocked {
        let reason = match blocked.reason {
            BlockedReasonKind::RequiredTaskFailed => "a required task failed",
            BlockedReasonKind::BudgetCeiling => "the budget ran out",
            BlockedReasonKind::WallClockCeiling => "the time cap ran out",
            BlockedReasonKind::DispatchCeiling => "the dispatch cap ran out",
            BlockedReasonKind::DependencyDidNotPass => "a dependency did not pass",
            BlockedReasonKind::StagingRefused => "staging was refused",
            BlockedReasonKind::Unknown => "a reason this build does not know",
        };
        return Some(match &blocked.task {
            Some(task) => format!("blocked: {reason} ({task})"),
            None => format!("blocked: {reason}"),
        });
    }
    let transport = result.transport?;
    let cause = match transport {
        TransportCause::Gateway => "the openshell gateway",
        TransportCause::Sandbox => "the sandbox",
        TransportCause::Agent => "the agent process",
        TransportCause::Provider => "the model provider",
        TransportCause::Workspace => "preparing the workspace",
        TransportCause::Command => "spawning the command",
        TransportCause::Orchestrator => "the orchestrator",
        TransportCause::Other => "the transport",
    };
    Some(if result.note.is_empty() {
        format!("lost to {cause}")
    } else {
        format!("lost to {cause}: {}", result.note)
    })
}

/// A route's pick, or a compact rendering of what the task emitted. A fan-out's aggregate is
/// left to its bar.
fn output_headline(output: &Value) -> Option<String> {
    let object = output.as_object()?;
    if object.contains_key("instances") && object.contains_key("passed") {
        return None;
    }
    let pick = |value: &Value| {
        let label = value.get("label")?.as_str()?;
        Some(match value.get("confidence").and_then(Value::as_f64) {
            Some(confidence) => format!("{label} ({confidence:.2})"),
            None => label.to_string(),
        })
    };
    if let Some(found) = pick(output) {
        return Some(found);
    }
    if object.len() == 1
        && let Some(found) = object.values().next().and_then(pick)
    {
        return Some(found);
    }
    Some(
        object
            .iter()
            .map(|(key, value)| format!("{key}={}", brief(value)))
            .collect::<Vec<_>>()
            .join("  "),
    )
}

fn brief(value: &Value) -> String {
    match value {
        Value::Array(items) => format!("[{}]", items.len()),
        Value::Object(map) => format!("{{{}}}", map.len()),
        Value::String(text) if text.chars().count() > 40 => {
            format!("\"{}\u{2026}\"", text.chars().take(39).collect::<String>())
        }
        other => other.to_string(),
    }
}

fn fanout_bar(counts: InstanceCounts, name: &str, p: &Paint) -> El {
    let total = counts.total().max(1) as f32;
    let bar = meter(
        &format!("fanout-{name}"),
        &[
            (counts.passed as f32 / total, p.pass),
            (counts.failed as f32 / total, p.fail),
            (counts.running as f32 / total, p.live),
            (counts.skipped as f32 / total, p.c.text_faint),
        ],
        p,
    );
    let mut parts = vec![format!("{}/{} passed", counts.passed, counts.total())];
    if counts.running > 0 {
        parts.push(format!("{} running", counts.running));
    }
    if counts.failed > 0 {
        parts.push(format!("{} failed", counts.failed));
    }
    if counts.skipped > 0 {
        parts.push(format!("{} not taken", counts.skipped));
    }
    row().w_full().gap(8.0).center_y().child(bar).child(
        text(parts.join(" \u{b7} "))
            .font(p.k.ty.caption())
            .color(p.c.text_muted),
    )
}

fn link_chips(links: &[&LinkView], p: &Paint) -> El {
    let mut chips = row().w_full().flex_wrap().gap(4.0);
    for link in links.iter().take(LINK_CHIPS) {
        chips = chips.child(link_chip(link, p));
    }
    if links.len() > LINK_CHIPS {
        chips = chips.child(
            text(format!("+{} more", links.len() - LINK_CHIPS))
                .font(p.mono(10.0, 400.0))
                .color(p.c.text_muted),
        );
    }
    chips
}

fn link_chip(link: &LinkView, p: &Paint) -> El {
    let url = link.url.clone();
    row()
        .role("link")
        .label(format!("Open {}", link.url))
        .h(20.0 * p.k.text_scale())
        .px(8.0)
        .gap(5.0)
        .center_y()
        .radius(999.0)
        .fill(p.c.layer_02)
        .border(p.hair, p.c.border_base)
        .hover(p.c.hover)
        .focusable(true)
        .on_press_tx(move |_: &mut App, tx| {
            let _ = tx.open_url(&url);
        })
        .child(
            text(provider_mark(link.provider))
                .font(p.k.ty.small_medium)
                .color(p.c.text_faint),
        )
        .child(
            text(link.label.clone())
                .font(p.mono(11.0, 500.0))
                .color(p.c.text_accent),
        )
}

fn provider_mark(provider: &str) -> String {
    match provider {
        "github" => "GH".to_string(),
        "gitlab" => "GL".to_string(),
        "jira" => "JIRA".to_string(),
        other => other.to_uppercase(),
    }
}

pub(crate) fn section(label: &str, p: &Paint) -> El {
    text(label.to_string())
        .font(p.k.ty.small_medium)
        .color(p.c.text_muted)
}

pub(crate) fn button(label: &str, p: &Paint, on_press: impl Fn(&mut App) + 'static) -> El {
    Button::new(label)
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .on_press(on_press)
        .build(p.k)
}

pub(crate) fn duration(secs: f64) -> String {
    let total = secs.round() as u64;
    match total {
        0 => format!("{secs:.1}s"),
        t if t < 60 => format!("{t}s"),
        t if t < 3_600 => format!("{}m {:02}s", t / 60, t % 60),
        t => format!("{}h {:02}m", t / 3_600, t % 3_600 / 60),
    }
}

pub(crate) fn count(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crate::logline::LogLine;
    use crate::session::RunFold;
    use crate::ui::tasks::{count, duration, ordered_tasks, output_headline, streamed_tasks};
    use serde_json::json;

    #[test]
    fn a_route_pick_reads_as_its_label_and_confidence() {
        assert_eq!(
            output_headline(&json!({"kind": {"label": "go_stdlib", "confidence": 0.734}}))
                .as_deref(),
            Some("go_stdlib (0.73)")
        );
        assert_eq!(
            output_headline(&json!({"label": "yes"})).as_deref(),
            Some("yes")
        );
    }

    #[test]
    fn a_fanout_aggregate_leaves_the_headline_to_its_bar() {
        assert_eq!(
            output_headline(&json!({"instances": 4, "passed": 4, "failed": 0, "outputs": {}})),
            None
        );
    }

    #[test]
    fn other_outputs_list_their_fields_briefly() {
        assert_eq!(
            output_headline(&json!({"kernels": ["a", "b"], "seconds": 474, "flaws": {"x": 1}}))
                .as_deref(),
            Some("flaws={1}  kernels=[2]  seconds=474")
        );
        assert_eq!(output_headline(&json!([1, 2])), None);
    }

    #[test]
    fn a_streaming_log_names_its_tasks_in_the_order_they_spoke() {
        let mut lines: Vec<LogLine> = ["scan", "", "triage[12]", "scan", "triage[7]"]
            .iter()
            .map(|task| {
                let mut line = LogLine::parse("x");
                line.task = (!task.is_empty()).then(|| task.to_string());
                line
            })
            .collect();
        assert_eq!(streamed_tasks(&lines), ["scan", "triage[12]", "triage[7]"]);
        lines.clear();
        assert!(streamed_tasks(&lines).is_empty());
    }

    #[test]
    fn numbers_read_short() {
        assert_eq!(count(999), "999");
        assert_eq!(count(31_009), "31.0k");
        assert_eq!(count(2_400_000), "2.4M");
        assert_eq!(duration(0.4), "0.4s");
        assert_eq!(duration(42.0), "42s");
        assert_eq!(duration(245.0), "4m 05s");
        assert_eq!(duration(7_380.0), "2h 03m");
    }

    #[test]
    fn nested_tasks_order_under_their_parent_block_by_section() {
        let mut fold = RunFold::default();
        for line in include_str!("../../../crucible/tests/fixtures/blocks-session.jsonl").lines() {
            fold.apply_line(line);
        }
        let names: Vec<&str> = ordered_tasks(&fold.tasks)
            .into_iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "setup",
                "search",
                "search/step",
                "trials",
                "trials/build",
                "trials/score",
                "pick",
                "ship",
                "ship/submit",
                "ship/wait",
                "ship/diagnose",
                "ship/cleanup",
            ]
        );
    }
}
