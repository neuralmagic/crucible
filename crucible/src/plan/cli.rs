//! The `crucible plan` CLI: `show` compiles and prints a plan; `run` executes one.

use crate::args::AgentOverride;
use crate::knobs::Harness;
use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result};

use crate::plan::exec::Prior;
use crate::plan::exec::{Substrate, required_tasks_held, runnable_set};
use crate::plan::history::SeriesHistory;
use crate::plan::ir::{Plan, Stage, TaskKind, TaskName, ValidPlan};
use crate::plan::record::declared_output;
use crate::plan::rerun::ParentRef;
use crate::plan::resume::RunStart;
use crucible::crucible::Direction;
use crucible_contract::session::TaskStatus;
use xai_grok_mermaid::{MermaidTheme, RenderLimits, RenderParams, default_engine, render_checked};

#[derive(Debug, thiserror::Error)]
#[error("mermaid render failed: {detail}")]
struct MermaidRenderFailed {
    detail: String,
}

#[derive(Debug, thiserror::Error)]
#[error("plan did not reach a valid verdict ({exit})")]
pub(crate) struct NoValidVerdict {
    exit: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{} has {count} pending migration(s); rerun with --write to apply", .path.display())]
struct PendingMigrations {
    path: std::path::PathBuf,
    count: usize,
}

const MERMAID_COMMAND_PREVIEW_CHARS: usize = 72;

/// Compile scope-time workflow authoring syntax. JSON on stdout is stable enough for a
/// checked-in golden; `--manifest` additionally materializes the runtime TOML authority. A
/// source that declares params materializes as a file reference instead of frozen tasks, since
/// its graph is a function of arguments no materialization has.
pub fn compile_workflow(
    file: &Path,
    manifest: Option<&Path>,
    params: &BTreeMap<String, String>,
) -> Result<()> {
    let compiled = match manifest {
        Some(manifest) => crate::plan::starlark::materialize_manifest(file, manifest, params)?,
        None => crate::plan::starlark::compile_file_with(
            file,
            crate::plan::starlark::parent_or_cwd(file),
            params,
        )?,
    };
    for prompt_file in &compiled.prompt_files {
        eprintln!("embedded prompt: {}", prompt_file.display());
    }
    for schema_file in &compiled.schema_files {
        eprintln!("embedded schema: {}", schema_file.display());
    }
    print!("{}", compiled.canonical_json);
    Ok(())
}

pub fn migrate_workflow(file: &Path, write: bool, check: bool, skip_verify: bool) -> Result<()> {
    let source = std::fs::read_to_string(file)
        .with_context(|| format!("reading workflow {}", file.display()))?;
    let migration = if skip_verify {
        crate::plan::starlark::migrate::migrate_source(&source, file)?
    } else {
        crate::plan::starlark::migrate::migrate_and_verify(
            &source,
            file,
            crate::plan::starlark::parent_or_cwd(file),
        )?
    };
    for change in &migration.changes {
        eprintln!("migrated: {change}");
    }
    if check {
        if migration.changed() {
            return Err(PendingMigrations {
                path: file.to_path_buf(),
                count: migration.changes.len(),
            }
            .into());
        }
        return Ok(());
    }
    if write {
        if migration.changed() {
            std::fs::write(file, &migration.source)
                .with_context(|| format!("writing migrated workflow {}", file.display()))?;
        }
        return Ok(());
    }
    print!("{}", migration.source);
    Ok(())
}

/// Read TOML (`.toml`) or JSON (anything else: the `PLAN.json` sentinel shape),
/// validate, and return the frozen plan.
pub fn load(path: &Path) -> Result<ValidPlan> {
    let src = std::fs::read_to_string(path)
        .with_context(|| format!("reading plan {}", path.display()))?;
    let plan = if path.extension().is_some_and(|e| e == "toml") {
        Plan::from_toml_str(&src)?
    } else {
        Plan::from_json_str(&src)?
    };
    plan.validate()
        .with_context(|| format!("validating plan {}", path.display()))
}

/// Render the compiled plan: tasks in dependency-first order, plus the truncation verdict
/// for the given substrate caps (fail-closed preview of what `execute` would refuse).
pub fn render(plan: &ValidPlan, caps: &BTreeSet<String>) -> String {
    let p = plan.plan();
    let mut out = format!(
        "plan v{} — {} tasks, budget ${}\n",
        p.version,
        p.tasks.len(),
        p.budget.usd
    );
    if let Some(reason) = &p.reason {
        out.push_str(&format!("reason: {reason}\n"));
    }
    let runnable = runnable_set(plan, &Substrate { caps: caps.clone() });
    for t in plan.tasks_topo() {
        let ok = runnable.contains(&t.name);
        let deps = if t.depends_on.is_empty() {
            "-".to_string()
        } else {
            t.depends_on
                .iter()
                .map(|d| d.0.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut detail = match &t.task {
            TaskKind::Agent { model, harness, .. } => format!(
                "agent[{}/{}]",
                harness.map_or("default", Harness::as_str),
                model.as_deref().unwrap_or("default")
            ),
            TaskKind::Command { command } => format!("command[{command}]"),
            TaskKind::Evaluate {
                command,
                threshold,
                direction,
            } => format!(
                "evaluate[{command}]{}",
                threshold
                    .zip(*direction)
                    .map(|(value, direction)| format!(" {direction:?} {value}"))
                    .unwrap_or_default()
            ),
            TaskKind::TopK { k, .. } => format!("top_k[k={k}]"),
            TaskKind::Route { questions, decider } => format!(
                "route[{}; {}]",
                questions
                    .keys()
                    .map(|q| q.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                match decider {
                    crate::plan::ir::Decider::Model { min_confidence, .. } =>
                        format!("model >= {min_confidence}"),
                    crate::plan::ir::Decider::Output { task } => format!("from {task}"),
                    crate::plan::ir::Decider::Human { .. } => "human".to_string(),
                }
            ),
            TaskKind::Report { .. } => "report".to_string(),
            TaskKind::Call { alias, target, .. } => format!("call[{alias} {target}]"),
            TaskKind::Engine { .. } => t.task.label().to_string(),
        };
        if let Some(session) = &t.session {
            detail.push_str(&format!(" session={session}"));
        }
        if let Some(when) = &t.when {
            detail.push_str(&format!(" when={when}"));
        }
        if let Some(timeout) = &t.timeout {
            detail.push_str(&format!(" timeout={timeout}"));
        }
        out.push_str(&format!(
            "  {:<20} {:<28} needs={:<8} {} deps: {}{}\n",
            t.name.0,
            detail,
            t.needs,
            if t.required { "required" } else { "advisory" },
            deps,
            if ok { "" } else { "  [UNRUNNABLE]" },
        ));
    }
    match plan
        .tasks_topo()
        .find(|t| t.required && !runnable.contains(&t.name))
    {
        Some(t) => out.push_str(&format!(
            "verdict: TRUNCATED — required task {} unrunnable with caps [{}]; execute would \
             refuse fail-closed\n",
            t.name,
            caps.iter().cloned().collect::<Vec<_>>().join(", ")
        )),
        None => out.push_str("verdict: runnable\n"),
    }
    out
}

/// Fill and text color per task kind, shared by both styling forms.
const CLASS_STYLES: [(&str, &str); 6] = [
    ("agent", "fill:#458588,color:#fbf1c7"),
    ("command", "fill:#98971a,color:#282828"),
    (
        "evaluate",
        "fill:#076678,color:#fbf1c7,stroke:#83a598,stroke-width:2px",
    ),
    (
        "grade",
        "fill:#d65d0e,color:#fbf1c7,stroke:#fe8019,stroke-width:3px",
    ),
    ("reduce", "fill:#d79921,color:#282828"),
    ("engine", "fill:#b16286,color:#fbf1c7"),
];

/// How node styling is spelled in the emitted source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Styling {
    /// Idiomatic mermaid, and what GitHub and any UI graph view expect.
    ClassDef,
    /// A `style <id>` line per node. The vendored engine parses neither `classDef` nor the
    /// `:::` suffix, and drops the label of any node carrying one.
    PerNode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Metadata {
    /// Omit task commands from pasteable Mermaid.
    Public,
    /// Include bounded command summaries in previews.
    Preview,
}

/// Render the compiled plan as mermaid flowchart source: pipeable into a terminal mermaid
/// renderer, pasteable into GitHub markdown, and the same source a UI graph view consumes.
pub fn render_mermaid(plan: &ValidPlan, caps: &BTreeSet<String>) -> String {
    render_mermaid_styled(plan, caps, Styling::ClassDef, Metadata::Public)
}

fn render_mermaid_styled(
    plan: &ValidPlan,
    caps: &BTreeSet<String>,
    styling: Styling,
    metadata: Metadata,
) -> String {
    let runnable = runnable_set(plan, &Substrate { caps: caps.clone() });
    let mut out = String::from("flowchart TD\n");
    let mut styles = String::new();
    let ids: BTreeMap<_, _> = plan
        .tasks_topo()
        .enumerate()
        .map(|(i, t)| (t.name.clone(), format!("t{i}")))
        .collect();
    let over: BTreeMap<_, _> = plan
        .tasks_topo()
        .map(|t| (t.name.clone(), t.over.as_ref()))
        .collect();
    let mut regular_nodes = Vec::new();
    let mut measurement_nodes = Vec::new();
    let mut edges = Vec::new();
    for t in plan.tasks_topo() {
        let ok = runnable.contains(&t.name);
        let (shape_open, shape_close, (class, props)) = match &t.task {
            TaskKind::Agent { .. } => ("([", "])", CLASS_STYLES[0]),
            TaskKind::Command { .. } => ("[", "]", CLASS_STYLES[1]),
            TaskKind::Evaluate { .. } => ("([", "])", CLASS_STYLES[2]),
            TaskKind::Engine {
                op: crate::plan::ir::EngineOp::Grade,
                ..
            } => ("{{", "}}", CLASS_STYLES[3]),
            TaskKind::TopK { .. } => ("{{", "}}", CLASS_STYLES[4]),
            TaskKind::Route { .. } => ("{", "}", CLASS_STYLES[4]),
            TaskKind::Report { .. } => ("[[", "]]", CLASS_STYLES[3]),
            TaskKind::Call { .. } | TaskKind::Engine { .. } => ("[[", "]]", CLASS_STYLES[5]),
        };
        let mut detail = match &t.task {
            TaskKind::Agent { harness, model, .. } => format!(
                "<br/>{}/{}",
                mermaid_label(harness.map_or("default", Harness::as_str)),
                mermaid_label(model.as_deref().unwrap_or("default"))
            ),
            TaskKind::Command { command } if metadata == Metadata::Preview => {
                format!("<br/>run: {}", mermaid_command_preview(command))
            }
            TaskKind::Evaluate {
                command,
                threshold,
                direction,
            } if metadata == Metadata::Preview => {
                let mut detail = format!("<br/>run: {}", mermaid_command_preview(command));
                if let (Some(threshold), Some(direction)) = (threshold, direction) {
                    let comparison = match direction {
                        Direction::Lower => "&lt;=",
                        Direction::Higher => "&gt;=",
                    };
                    detail.push_str(&format!("<br/>pass: score {comparison} {threshold}"));
                }
                detail
            }
            TaskKind::Command { .. }
            | TaskKind::Evaluate { .. }
            | TaskKind::Report { .. }
            | TaskKind::Engine { .. } => String::new(),
            TaskKind::TopK { k, .. } => format!("<br/>k={k}"),
            TaskKind::Call { alias, target, .. } => {
                format!("<br/>call {} ({target})", mermaid_label(alias.as_str()))
            }
            TaskKind::Route { questions, .. } => questions
                .keys()
                .map(|q| format!("<br/>{}?", mermaid_label(q.as_str())))
                .collect(),
        };
        if let Some(session) = &t.session {
            detail.push_str(&format!("<br/>session: {}", mermaid_label(session)));
        }
        let marks = format!(
            "{}{}",
            if t.required { "" } else { " (advisory)" },
            if ok { "" } else { " ⛔" }
        );
        let id = &ids[&t.name];
        let class_suffix = match styling {
            Styling::ClassDef => format!(":::{class}"),
            Styling::PerNode => String::new(),
        };
        let node = format!(
            "    {id}{shape_open}\"{name}{detail}{marks}\"{shape_close}{class_suffix}\n",
            name = mermaid_label(&t.name.0),
        );
        if styling == Styling::PerNode {
            styles.push_str(&format!("    style {id} {props}\n"));
        }
        if matches!(
            t.task,
            TaskKind::Evaluate { .. }
                | TaskKind::Engine {
                    op: crate::plan::ir::EngineOp::Grade,
                    ..
                }
        ) {
            measurement_nodes.push(node);
        } else {
            regular_nodes.push(node);
        }
        for d in &t.depends_on {
            let aligned = t.over.is_some() && over.get(d).copied().flatten() == t.over.as_ref();
            let arrow = if aligned { "==>" } else { "-->" };
            let mut labels = Vec::new();
            if let Some(when) = t.when.as_ref().filter(|when| &when.task == d) {
                let answers: Vec<&str> = when
                    .any_option
                    .then_some("any option")
                    .into_iter()
                    .chain(when.is.iter().map(|l| l.as_str()))
                    .collect();
                labels.push(format!(
                    "{}: {}",
                    mermaid_label(when.question.as_str()),
                    mermaid_label(&answers.join(" / "))
                ));
            }
            for keyed in t.keyed.iter().filter(|keyed| &keyed.task == d) {
                labels.push(format!("{}[item]", mermaid_label(&keyed.field.0)));
            }
            let (from, to) = (&ids[d], &ids[&t.name]);
            edges.push(if labels.is_empty() {
                format!("    {from} {arrow} {to}\n")
            } else {
                format!("    {from} {arrow}|\"{}\"| {to}\n", labels.join(" · "))
            });
        }
    }
    for node in regular_nodes {
        out.push_str(&node);
    }
    if !measurement_nodes.is_empty() {
        out.push_str("    subgraph measurement[\"Measurement\"]\n        direction TD\n");
        for node in measurement_nodes {
            out.push_str("    ");
            out.push_str(&node);
        }
        out.push_str("    end\n");
    }
    for edge in edges {
        out.push_str(&edge);
    }
    match styling {
        Styling::ClassDef => {
            for (name, props) in CLASS_STYLES {
                out.push_str(&format!("    classDef {name} {props}\n"));
            }
        }
        Styling::PerNode => out.push_str(&styles),
    }
    out
}

/// Serialize an admitted plan for the event stream.
/// The `Shutdown.outcome` token a finished plan reports, in the vocabulary
/// [`crate::control::recovery::ShutdownOutcome`] parses. Only a plan that ran its whole graph is
/// `finished`.
fn shutdown_outcome(out: &crate::plan::exec::PlanOutcome) -> &'static str {
    use crate::plan::exec::PlanExit;
    match out.exit {
        PlanExit::Completed if !out.valid => "error",
        ref exit => exit.shutdown_token(),
    }
}

fn mermaid_label(name: &str) -> String {
    name.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace(['\r', '\n'], " ")
}

fn mermaid_command_preview(command: &str) -> String {
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let mut preview: String = chars.by_ref().take(MERMAID_COMMAND_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    mermaid_label(&preview)
}

pub fn show(path: &Path, caps: &BTreeSet<String>, mermaid: bool, render_img: bool) -> Result<()> {
    let plan = load(path)?;
    if render_img {
        return show_rendered(path, &plan, caps);
    }
    if mermaid {
        print!("{}", render_mermaid(&plan, caps));
    } else {
        print!("{}", render(&plan, caps));
    }
    Ok(())
}

/// Label size the preview layout asks for, in SVG px; the render scale derives from it.
const PREVIEW_FONT_PX: f32 = 12.0;

/// Roughly how much of a cell's height a terminal glyph occupies.
const GLYPH_FRACTION_OF_CELL: f32 = 0.8;

/// Render the plan's mermaid to PNG (offline, vendored engine) and display it inline when
/// the terminal speaks an image protocol; otherwise write `<plan>.png` next to the file.
fn show_rendered(path: &Path, plan: &ValidPlan, caps: &BTreeSet<String>) -> Result<()> {
    const THEME: MermaidTheme = MermaidTheme::Dark;
    let inline = crate::plan::term_img::detect().zip(crate::plan::term_img::geometry());

    // Match diagram text to terminal glyphs; let deep graphs scroll.
    let params = match inline {
        Some((_, geo)) => RenderParams {
            theme: THEME,
            target_width_px: 0,
            scale: (geo.cell_height_px * GLYPH_FRACTION_OF_CELL / PREVIEW_FONT_PX).clamp(1.0, 4.0),
            max_height_px: 0,
            ..RenderParams::default()
        },
        None => RenderParams::for_os_viewer(THEME, 1600, 0),
    };
    let diagram = render_png(plan, caps, &params)?;

    match inline {
        Some((proto, geo)) => {
            let fit_cols = (diagram.width_px > geo.width_px).then_some(geo.cols);
            print!(
                "{}",
                crate::plan::term_img::emit(proto, &diagram.png, fit_cols)
            );
        }
        None => {
            let out = path.with_extension("png");
            std::fs::write(&out, &diagram.png)
                .with_context(|| format!("writing {}", out.display()))?;
            println!(
                "terminal has no inline-image protocol; wrote {} ({}x{})",
                out.display(),
                diagram.width_px,
                diagram.height_px
            );
        }
    }
    Ok(())
}

/// Rasterize with per-node styles supported by the vendored engine.
fn render_png(
    plan: &ValidPlan,
    caps: &BTreeSet<String>,
    params: &RenderParams,
) -> Result<xai_grok_mermaid::RenderedDiagram> {
    // Compact layout used only for raster previews; the font size must stay the one the
    // render scale is derived from.
    let src = format!(
        "---
config:
  fontSize: {PREVIEW_FONT_PX}
  flowchart:
    nodeSpacing: 30
    rankSpacing: 30
    padding: 8
    wrappingWidth: 180
---
{}",
        render_mermaid_styled(plan, caps, Styling::PerNode, Metadata::Preview)
    );
    render_checked(
        default_engine().as_ref(),
        &src,
        params,
        &RenderLimits::default(),
    )
    .map_err(|e| {
        MermaidRenderFailed {
            detail: e.to_string(),
        }
        .into()
    })
}

#[cfg(any(feature = "autoresearch", test))]
/// Render a validated graph to PNG.
pub fn render_png_to(
    plan: &ValidPlan,
    caps: &BTreeSet<String>,
    output: &Path,
) -> Result<(u32, u32)> {
    let params = RenderParams::for_os_viewer(MermaidTheme::Dark, 1600, 0);
    let diagram = render_png(plan, caps, &params)?;
    std::fs::write(output, &diagram.png)
        .with_context(|| format!("writing workflow graph {}", output.display()))?;
    Ok((diagram.width_px, diagram.height_px))
}

#[derive(Clone, Copy)]
struct GraphViewport {
    max_cols: u16,
    max_rows: u16,
}

impl GraphViewport {
    fn fit_cols(self, width_px: u32, height_px: u32, header_rows: usize) -> u16 {
        let avail_rows = usize::from(self.max_rows)
            .saturating_sub(header_rows)
            .max(8);
        let max_cols = u32::from(self.max_cols);
        let by_height = if height_px > 0 {
            let rows_u32 = u32::try_from(avail_rows).unwrap_or(u32::MAX);
            rows_u32
                .saturating_mul(2)
                .saturating_mul(width_px)
                .checked_div(height_px)
                .unwrap_or(max_cols)
        } else {
            max_cols
        };
        u16::try_from(max_cols.min(by_height).max(16)).unwrap_or(self.max_cols)
    }
}

fn render_live_graph_frame(
    plan: &ValidPlan,
    caps: &BTreeSet<String>,
    statuses: &BTreeMap<TaskName, TaskStatus>,
    mux: crate::openshell::interactive::MultiplexerKind,
    proto: Option<crate::plan::term_img::ImageProtocol>,
    viewport: GraphViewport,
) -> String {
    let mut out = String::new();
    if mux == crate::openshell::interactive::MultiplexerKind::Rex {
        let total = plan.tasks_topo().count();
        let settled = plan
            .tasks_topo()
            .filter(|t| statuses.contains_key(&t.name))
            .count();
        let any_failed = plan.tasks_topo().any(|t| {
            matches!(
                statuses.get(&t.name),
                Some(TaskStatus::Fail | TaskStatus::Transport)
            )
        });
        let osc = if total > 0 && settled >= total {
            crate::openshell::interactive::osc7501(
                if any_failed { "error" } else { "done" },
                Some("playbook"),
                None,
                None,
            )
        } else {
            let pct = u8::try_from((settled * 100) / total.max(1)).unwrap_or(100);
            crate::openshell::interactive::osc7501("working", Some("playbook"), None, Some(pct))
        };
        out.push_str(&osc);
    }
    out.push_str("Tasks:\n");
    let mut header_rows: usize = 3;
    for t in plan.tasks_topo() {
        header_rows += 1;
        let child_passed = statuses
            .iter()
            .filter(|(name, status)| {
                name.instance_of()
                    .is_some_and(|(parent, _)| parent == t.name.as_str())
                    && **status == TaskStatus::Pass
            })
            .count();
        let child_total = statuses
            .iter()
            .filter(|(name, _)| {
                name.instance_of()
                    .is_some_and(|(parent, _)| parent == t.name.as_str())
            })
            .count();
        let marker = match statuses.get(&t.name) {
            Some(TaskStatus::Pass) => "✓ pass".to_string(),
            Some(TaskStatus::Fail | TaskStatus::Transport) => "✗ fail".to_string(),
            Some(TaskStatus::Blocked) => "⊘ blocked".to_string(),
            Some(TaskStatus::NotTaken | TaskStatus::Skipped) => "· skipped".to_string(),
            Some(TaskStatus::Truncated) => "⊘ truncated".to_string(),
            None if child_total > 0 => format!("● active ({child_passed}/{child_total} ✓)"),
            None if t
                .depends_on
                .iter()
                .all(|d| statuses.get(d) == Some(&TaskStatus::Pass)) =>
            {
                "● active".to_string()
            }
            None => "○ pending".to_string(),
        };
        out.push_str(&format!("  {:<18} {marker}\n", t.name.0));
    }
    out.push('\n');
    if let Some(proto) = proto {
        let mut overrides: BTreeMap<String, &'static str> = BTreeMap::new();
        for (i, t) in plan.tasks_topo().enumerate() {
            let style = match statuses.get(&t.name) {
                Some(TaskStatus::Pass) => {
                    Some("fill:#2d6a4f,color:#f8f9fa,stroke:#52b788,stroke-width:3px")
                }
                Some(TaskStatus::Fail | TaskStatus::Transport) => {
                    Some("fill:#9d0208,color:#f8f9fa,stroke:#ff4d6d,stroke-width:3px")
                }
                Some(
                    TaskStatus::Blocked
                    | TaskStatus::NotTaken
                    | TaskStatus::Skipped
                    | TaskStatus::Truncated,
                ) => Some("fill:#3c3836,color:#a89984,stroke:#665c54,stroke-width:1px"),
                None if t
                    .depends_on
                    .iter()
                    .all(|d| statuses.get(d) == Some(&TaskStatus::Pass)) =>
                {
                    Some("fill:#b57614,color:#fbf1c7,stroke:#fabd2f,stroke-width:3px")
                }
                None => None,
            };
            if let Some(style) = style {
                overrides.insert(format!("t{i}"), style);
            }
        }
        let styled_body: String =
            render_mermaid_styled(plan, caps, Styling::PerNode, Metadata::Preview)
                .lines()
                .map(|line| {
                    if let Some(rest) = line.trim_start().strip_prefix("style ")
                        && let Some((id, _)) = rest.split_once(' ')
                        && let Some(new_style) = overrides.get(id)
                    {
                        format!("    style {id} {new_style}")
                    } else {
                        line.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        let src = format!(
            "---\nconfig:\n  fontSize: {PREVIEW_FONT_PX}\n  flowchart:\n    nodeSpacing: 26\n    rankSpacing: 26\n    padding: 8\n    wrappingWidth: 160\n---\n{styled_body}\n"
        );
        let params = RenderParams {
            theme: MermaidTheme::Dark,
            target_width_px: 0,
            scale: 1.5,
            max_height_px: 0,
            ..RenderParams::default()
        };
        if let Ok(diagram) = render_checked(
            default_engine().as_ref(),
            &src,
            &params,
            &RenderLimits::default(),
        ) {
            let fit_cols = viewport.fit_cols(diagram.width_px, diagram.height_px, header_rows);
            match mux {
                crate::openshell::interactive::MultiplexerKind::Tmux => {
                    let img_row = header_rows + 1;
                    let clear = crate::plan::term_img::clear_inline(proto);
                    if !clear.is_empty() {
                        out.push_str(&crate::plan::term_img::wrap_tmux_passthrough(clear));
                    }
                    out.push_str(&crate::plan::term_img::emit_tmux_at(
                        proto,
                        &diagram.png,
                        Some(fit_cols),
                        img_row,
                        1,
                    ));
                }
                crate::openshell::interactive::MultiplexerKind::Rex => {
                    out.push_str(crate::plan::term_img::clear_inline(proto));
                    out.push_str(&crate::plan::term_img::emit(
                        proto,
                        &diagram.png,
                        Some(fit_cols),
                    ));
                }
            }
        }
    }
    out
}

/// Compile and execute a plan: real subprocesses, real outputs, the executor's real
/// semantics. With `--manifest`, agent tasks run through the real harness path; otherwise
/// the shell runner handles everything (`--agent-cmd` as the agent stand-in). Exits nonzero
/// when the plan is not valid.
/// What the launcher supplies. A playbook's source may not declare either, so a pack cannot
/// raise a limit its operator set; the engine refuses to dispatch one that arrives without both.
#[derive(Debug, Clone, Default)]
pub struct Ceilings {
    pub usd: Option<f64>,
    pub wall_clock: Option<std::time::Duration>,
    /// What the operator typed, so a rejection can quote it back rather than say "invalid".
    pub wall_clock_raw: Option<String>,
}

/// What a launch supplies beyond the graph and its parameters.
#[derive(Debug, Clone, Default)]
pub struct RunOpts {
    pub ceilings: Ceilings,
    pub compute_driver: crate::openshell::gateway::ComputeDriver,
    pub agent: AgentOverride,
    /// Continue the playbook run the manifest's state dir holds instead of starting one.
    pub resume: bool,
    /// The manifest variant the run reads.
    pub variant: Option<crate::manifest::variant::VariantName>,
    /// Rerun a finished playbook run from some of its tasks instead of starting afresh.
    pub rerun: Option<Rerun>,
    /// The engine runtime the run's sandboxed turns run on.
    pub engine: Option<tokio::runtime::Handle>,
    pub interactive: Option<InteractiveOpts>,
}

/// Interactive multiplexer options from the CLI.
#[derive(Debug, Clone)]
pub struct InteractiveOpts {
    pub mux: crate::openshell::interactive::MultiplexerKind,
    pub session: Option<String>,
    pub keep_open: bool,
    pub keep_open_tasks: Vec<String>,
    pub tasks: Vec<String>,
    pub rex_port: Option<u16>,
}

/// A rerun's parent and the tasks it dispatches again.
#[derive(Debug, Clone)]
pub struct Rerun {
    /// The finished run: its state directory, or its evidence on the controller.
    pub parent: ParentRef,
    pub from: Vec<TaskName>,
}

#[derive(Debug, thiserror::Error)]
#[error("--rerun-of reruns a playbook run; {manifest} does not declare a playbook")]
struct RerunNeedsPlaybook {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error("--rerun-of {} is this run's own state directory; copy the parent's state elsewhere first", .0.display())]
struct RerunIntoParent(std::path::PathBuf);

#[derive(Debug, thiserror::Error)]
#[error("--resume continues a playbook run; {manifest} does not declare a playbook")]
struct ResumeNeedsPlaybook {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error("--interactive runs playbook agent tasks; {manifest} does not declare a playbook")]
struct InteractiveNeedsPlaybook {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "a playbook needs {missing} from whoever launches it. Its source may not declare a limit its \
     operator set, so the engine will not dispatch a task without one."
)]
struct MissingCeiling {
    missing: String,
}

#[derive(Debug, thiserror::Error)]
#[error("--max-time {raw:?} is not a duration (try `90s`, `30m`, `2h`)")]
struct BadDuration {
    raw: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{manifest} declares no [workflow]; pass --file, or give the manifest a graph to compile")]
struct NoGraph {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error("--param {got:?} is not name=value")]
struct BadParam {
    got: String,
}

/// Split `name=value` pairs. The value may contain `=`; the name may not, so the first one wins.
pub fn parse_params(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    pairs
        .iter()
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
            _ => Err(BadParam { got: pair.clone() }.into()),
        })
        .collect()
}

/// Keep the run's task commits beside its other evidence, so a rerun can replay them.
fn record_git_memory(paths: &crate::args::Paths) -> Result<()> {
    let start = RunStart::read(&paths.state)?;
    let commits = crucible_vcs::git_memory::task_commits(&paths.workspace, &start.base)?;
    let fetched = crate::cli::workspace::fetched_blobs(&paths.workspace)?;
    crate::plan::rerun::write_git_memory(&paths.state, &start, &commits, &fetched)?;
    Ok(())
}

/// Where a rerun fetches a parent named by URL, inside its own state directory.
const FETCHED_PARENT_DIR: &str = "rerun-parent";

/// Seed a rerun: rebuild the workspace from the parent's base, the blobs its partial clone held
/// and the reused tasks' commits, restore their captured files, and record where this run started.
fn start_rerun(
    manifest: &Path,
    loaded: &crate::manifest::Manifest,
    paths: &crate::args::Paths,
    run: &str,
    plan: &ValidPlan,
    rerun: &Rerun,
) -> Result<Prior> {
    let dir = match &rerun.parent {
        ParentRef::Dir(dir) => {
            let same =
                |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => false,
                };
            if same(dir, &paths.state) {
                return Err(RerunIntoParent(dir.clone()).into());
            }
            dir.clone()
        }
        ParentRef::Url(url) => {
            let dir = paths.state.join(FETCHED_PARENT_DIR);
            crate::report::evidence_client::fetch_parent(url, &dir)?;
            dir
        }
    };
    let parent = crate::plan::rerun::ParentDir::read(&dir)?;
    let seeded = crate::plan::rerun::plan(plan, &parent.parent, &rerun.from)?;
    let commits = seeded.evidence(plan, &parent)?;
    let fetched = crate::plan::rerun::read_fetched_blobs(&parent.dir)?;
    let base =
        crate::cli::setup::restore_for_rerun(manifest, loaded, &parent.start, &commits, &fetched)?;
    seeded
        .restore_captured(&parent, &paths.state)
        .context("restoring the parent's captured files")?;
    let tree = crucible_vcs::git_memory::tree_of(&paths.workspace, &base)?.unwrap_or_default();
    RunStart::begin(run, base, tree, plan, loaded.variant.clone()).write(&paths.state)?;
    Ok(seeded.prior)
}

pub fn run(
    path: Option<&Path>,
    params: &BTreeMap<String, String>,
    caps: &BTreeSet<String>,
    agent_cmd: Option<String>,
    manifest: Option<&Path>,
    opts: RunOpts,
) -> Result<()> {
    use crate::plan::exec::{ExecCfg, PlanExit, execute};
    use crate::plan::runner::ShellRunner;
    use crate::plan::task_runner::TaskRunner;
    let RunOpts {
        ceilings,
        compute_driver,
        agent,
        resume,
        variant,
        rerun,
        engine,
        interactive,
    } = opts;

    if let (None, Some(raw)) = (ceilings.wall_clock, ceilings.wall_clock_raw.as_ref()) {
        return Err(BadDuration { raw: raw.clone() }.into());
    }
    let history = SeriesHistory::from_env()?;
    let run_name = std::env::var(crucible_contract::ENV_RUN_NAME).ok();
    let run = run_name.as_deref().unwrap_or("local");

    // Either the plan was handed to us, or the manifest names the graph and we compile it.
    let mut evidence: Option<crate::args::Paths> = None;
    // A playbook run records an entry for its launch series: under the record task its workflow
    // names, or an empty one for a precompiled plan, which names none.
    let mut series_entry: Option<Option<TaskName>> = None;
    let mut playbook = false;
    let mut prior: Option<Prior> = None;
    let mut resuming = false;
    // The run's agent knobs; None for a precompiled plan, which has no manifest.
    let mut agent_args: Option<crate::args::Args> = None;
    let (plan, mut runner, events): (ValidPlan, Box<dyn TaskRunner>, Option<std::fs::File>) =
        match (path, manifest) {
            (_, Some(m)) => {
                let state = crate::cli::setup::state_dir(m);
                let resumed = resume.then(|| RunStart::read(&state)).transpose()?;
                let start = if resume || rerun.is_some() {
                    crate::cli::setup::Start::Continues
                } else {
                    crate::cli::setup::Start::Fresh
                };
                let (mut prepared, loaded) = crate::cli::setup::prep_plan_runner_with_params(
                    m,
                    variant.as_ref(),
                    params,
                    compute_driver,
                    agent,
                    engine,
                    start,
                )?;
                let session_log = prepared.paths.session_log.clone();
                agent_args = Some(prepared.args.clone());
                evidence = Some(prepared.paths.clone());
                playbook = loaded.workflow.as_ref().is_some_and(|w| {
                    w.workflow_type == crate::plan::workflow::WorkflowType::Playbook
                });
                if resume && !playbook {
                    return Err(ResumeNeedsPlaybook {
                        manifest: m.display().to_string(),
                    }
                    .into());
                }
                if rerun.is_some() && !playbook {
                    return Err(RerunNeedsPlaybook {
                        manifest: m.display().to_string(),
                    }
                    .into());
                }
                if let Some(interactive) = interactive {
                    if !playbook {
                        return Err(InteractiveNeedsPlaybook {
                            manifest: m.display().to_string(),
                        }
                        .into());
                    }
                    let session = interactive.session.unwrap_or_else(|| {
                        crate::openshell::interactive::default_session_name(run)
                    });
                    let cfg = crate::openshell::interactive::InteractiveCfg {
                        mux: interactive.mux,
                        session,
                        task_name: String::new(),
                        keep_open: interactive.keep_open,
                        keep_open_tasks: interactive.keep_open_tasks,
                        tasks: interactive.tasks,
                        rex_port: interactive.rex_port,
                        state: crate::openshell::interactive::InteractiveState::default(),
                    };
                    crate::openshell::interactive::install_tracing(
                        cfg.state.clone(),
                        &prepared.paths.state.join("interactive.log"),
                    );
                    prepared.args.interactive = Some(cfg);
                    agent_args = Some(prepared.args.clone());
                }
                if playbook {
                    series_entry = Some(None);
                    let missing = match (ceilings.usd, ceilings.wall_clock) {
                        (None, None) => Some("--max-cost and --max-time"),
                        (None, Some(_)) => Some("--max-cost"),
                        (Some(_), None) => Some("--max-time"),
                        (Some(_), Some(_)) => None,
                    };
                    if let Some(missing) = missing {
                        return Err(MissingCeiling {
                            missing: missing.to_string(),
                        }
                        .into());
                    }
                }
                let mut plan = match path {
                    Some(p) => load(p)?,
                    None => {
                        let workflow = loaded.workflow.as_ref().ok_or_else(|| NoGraph {
                            manifest: m.display().to_string(),
                        })?;
                        if workflow.workflow_type == crate::plan::workflow::WorkflowType::Playbook {
                            series_entry = Some(workflow.history_record.clone());
                            workflow.playbook_plan()?
                        } else {
                            let caps = crate::plan::workflow::WorkflowCaps::for_lane(
                                workflow.workflow_type,
                            )
                            .with_persistent_sessions();
                            crate::plan::template::iteration_template(Some(workflow), &caps)?
                        }
                    }
                };
                if let Some(usd) = ceilings.usd {
                    plan = plan.with_budget(usd)?;
                }
                if let Some(ref mut cfg) = prepared.args.interactive {
                    let plan_interactive = plan.plan().interactive_task_names();
                    if cfg.tasks.is_empty() && !plan_interactive.is_empty() {
                        cfg.tasks = plan_interactive;
                    }
                    for name in plan.plan().keep_open_task_names() {
                        if !cfg.keep_open_tasks.contains(&name) {
                            cfg.keep_open_tasks.push(name);
                        }
                    }
                    agent_args = Some(prepared.args.clone());
                }
                match (resumed, &rerun) {
                    (Some(resumed), _) => {
                        resumed.continues(run, &plan, variant.as_ref())?;
                        crate::cli::setup::restore_pristine(m, &loaded, &resumed.base)?;
                        prior = Some(crate::plan::resume::fold_log(
                            &session_log,
                            &plan,
                            resumed.elapsed(jiff::Timestamp::now()),
                        )?);
                        resuming = true;
                        prepared.take_over();
                    }
                    (None, Some(rerun)) => {
                        prior = Some(start_rerun(m, &loaded, &prepared.paths, run, &plan, rerun)?);
                        prepared.take_over();
                    }
                    (None, None) if playbook => {
                        let workspace = &prepared.paths.workspace;
                        let base = crucible_vcs::vcs::head_sha(workspace)
                            .context("reading the workspace's starting commit")?;
                        let tree = crucible_vcs::git_memory::tree_of(workspace, &base)?
                            .unwrap_or_default();
                        RunStart::begin(run, base, tree, &plan, variant.clone()).write(&state)?;
                    }
                    (None, None) => {}
                }
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&session_log)
                    .with_context(|| format!("opening {}", session_log.display()))?;
                (plan, Box::new(prepared), Some(f))
            }
            (Some(p), None) => {
                let mut plan = load(p)?;
                if let Some(usd) = ceilings.usd {
                    plan = plan.with_budget(usd)?;
                }
                (
                    plan,
                    Box::new(ShellRunner {
                        workdir: std::env::current_dir()
                            .context("resolving the working directory")?,
                        agent_cmd,
                        env: crucible::host_env::HostEnv::inherited(),
                        buildit_socket: None,
                        task_servers: Vec::new(),
                        github: false,
                    }),
                    None,
                )
            }
            (None, None) => unreachable!("clap requires --file without --manifest"),
        };
    if let Some(ceiling) = ceilings.wall_clock {
        plan.check_timeouts(ceiling)?;
    }
    // A task under a deadline runs in a process group of its own, where the terminal's SIGINT
    // does not reach it.
    let _ = ctrlc::set_handler(|| {
        crucible::deadline::terminate_live_children();
        crate::process::flush_all_before_exit();
        std::process::exit(130);
    });
    // Manifest runs append plan wire events to the run's session log so tailers (and the
    // controller's ingest) see the graph and its live progress; shell runs have no state dir.
    let append = |f: &std::fs::File, ev: &crate::report::session::SessionEvent| {
        use std::io::Write;
        let mut w = f;
        let _ = writeln!(w, "{}", crate::report::session::encode(ev));
    };
    // A log that already ends in a shutdown is closed: the run finished, and nothing may follow
    // its last line.
    let events = events.filter(|_| !prior.as_ref().is_some_and(|p| p.shut_down));
    // A run with an ingest surface can open decision requests, which is the `human` capability.
    let desk = crate::plan::desk::HttpDesk::from_env(events.as_ref());
    let calls = crucible::plan::call_run::Controller::from_env();
    let mut caps = caps.clone();
    if desk.is_some() {
        caps.insert(crucible::plan::ir::NEEDS_HUMAN.to_owned());
    }
    let substrate = Substrate::detecting(caps, &crucible::inference::from_process_env()?);
    if let Some(f) = &events {
        if let Some(prior) = prior.as_ref().filter(|_| resuming) {
            append(
                f,
                &crate::report::session::SessionEvent::Recovery {
                    class: crucible_contract::session::RecoveryClass::DiedInPlanTask,
                    iter: 0,
                    detail: format!(
                        "{} of {} tasks settled, ${:.4} spent over {} before the interruption",
                        plan.tasks_topo()
                            .filter(|t| prior.results.contains_key(&t.name))
                            .count(),
                        plan.tasks_topo().count(),
                        prior.spent_usd(),
                        crucible::duration::Shown(prior.elapsed),
                    ),
                },
            );
        }
        if !prior.as_ref().is_some_and(|p| p.admitted) {
            append(
                f,
                &crate::plan::events::plan_admitted_event(
                    &plan,
                    series_entry.as_ref().and_then(Option::as_ref),
                ),
            );
            if let Some(prior) = &prior {
                for (task, result) in prior.rows(&plan) {
                    if let Some(from) = prior.reused.get(&task.name) {
                        append(
                            f,
                            &crate::plan::events::reused_result_event(
                                plan.plan().version,
                                &task,
                                result,
                                from,
                            ),
                        );
                    }
                }
            }
        }
    }
    let selected_results: std::collections::BTreeSet<_> = plan
        .tasks_topo()
        .filter_map(|task| match &task.task {
            TaskKind::Report {
                result: Some(result),
                ..
            } => Some(result.0.clone()),
            _ => None,
        })
        .collect();
    let mut report = crucible_contract::RunReport {
        run: std::env::var(crucible_contract::ENV_RUN_DISPLAY_NAME)
            .unwrap_or_else(|_| run.to_string()),
        run_url: match (
            std::env::var(crucible_contract::ENV_UI_BASE_URL).ok(),
            &run_name,
        ) {
            (Some(base), Some(run)) => Some(format!("{}/runs/{run}", base.trim_end_matches('/'))),
            _ => None,
        },
        tasks: Vec::new(),
        verdict: crucible_contract::RunVerdict::Pending,
        results: selected_results
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    crucible_contract::ReportResult {
                        status: "pending".to_string(),
                        output: None,
                    },
                )
            })
            .collect(),
    };
    let report_path = forge::storage_root().join(crucible_contract::REPORT_FILE);
    let write_report = |report: &crucible_contract::RunReport| {
        if let Some(parent) = report_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(report) {
            let _ = std::fs::write(&report_path, bytes);
        }
    };
    write_report(&report);
    let mut statuses: BTreeMap<TaskName, TaskStatus> = BTreeMap::new();
    let mut completed_early = false;
    let graph_mux = agent_args
        .as_ref()
        .and_then(|a| a.interactive.as_ref())
        .map(|i| i.mux)
        .unwrap_or_default();
    let graph_proto = match graph_mux {
        crate::openshell::interactive::MultiplexerKind::Rex => {
            Some(crate::plan::term_img::ImageProtocol::Kitty)
        }
        crate::openshell::interactive::MultiplexerKind::Tmux => crate::plan::term_img::detect(),
    };
    let graph_width_pct = match graph_mux {
        crate::openshell::interactive::MultiplexerKind::Rex => 32,
        crate::openshell::interactive::MultiplexerKind::Tmux => 34,
    };
    let graph_viewport = crate::plan::term_img::geometry()
        .map(|g| GraphViewport {
            max_cols: u16::try_from(((u32::from(g.cols) * graph_width_pct) / 100).clamp(20, 80))
                .unwrap_or(64),
            max_rows: u16::try_from(((u32::from(g.rows) * 70) / 100).clamp(20, 56)).unwrap_or(40),
        })
        .unwrap_or(GraphViewport {
            max_cols: 80,
            max_rows: 48,
        });
    let graph_pane = match (
        agent_args.as_ref().and_then(|a| a.interactive.as_ref()),
        evidence.as_ref(),
    ) {
        (Some(interactive), Some(paths)) => {
            let initial = render_live_graph_frame(
                &plan,
                &substrate.caps,
                &statuses,
                graph_mux,
                graph_proto,
                graph_viewport,
            );
            match crate::openshell::interactive::GraphPane::start(
                interactive.mux,
                &interactive.session,
                &paths.state,
                interactive.state.clone(),
                &initial,
                interactive.rex_port,
            ) {
                Ok(pane) => Some(pane),
                Err(e) => {
                    tracing::warn!(error = %e, "live task-graph pane unavailable");
                    None
                }
            }
        }
        _ => None,
    };
    let mut observe = |task: &crate::plan::ir::Task, result: &crate::plan::exec::TaskResult| {
        report.tasks.push(crucible_contract::TaskReport {
            name: task.name.0.clone(),
            status: result.status,
            cost_usd: result.cost_usd,
            blocked: result
                .blocked
                .as_ref()
                .map(crate::plan::machine::BlockedReason::wire),
            transport: result.transport,
        });
        if let Some(selected) = report.results.get_mut(&task.name.0) {
            selected.status = result.status.as_str().to_string();
            selected.output = declared_output(task, result);
        }
        statuses.insert(task.name.clone(), result.status);
        completed_early |= playbook
            && task.stage == Stage::Iteration
            && crate::plan::exec::declared_completion(task, result).is_some();
        if completed_early
            || plan
                .tasks_topo()
                .filter(|t| t.stage == Stage::Iteration)
                .all(|t| statuses.contains_key(&t.name))
        {
            report.verdict = crucible_contract::RunVerdict::of(required_tasks_held(
                &plan,
                |name| match statuses.get(name) {
                    Some(status) => Some(*status),
                    None => completed_early.then_some(TaskStatus::NotTaken),
                },
            ));
        }
        write_report(&report);
        if let Some(pane) = &graph_pane {
            let frame = render_live_graph_frame(
                &plan,
                &substrate.caps,
                &statuses,
                graph_mux,
                graph_proto,
                graph_viewport,
            );
            pane.update(&frame);
        }
    };
    if let Some(prior) = &prior {
        for (task, result) in prior.rows(&plan) {
            observe(&task, result);
        }
    }
    let files = evidence
        .as_ref()
        .map(|p| crate::plan::files::CapturedFiles::new(&p.state));
    let run_started = std::time::Instant::now();
    let clock = crate::plan::admission::TaskClock::default();
    let mut took = BTreeMap::new();
    let out = execute(
        &plan,
        &substrate,
        ExecCfg {
            wall_clock: ceilings.wall_clock,
            history: Some(&history),
            early_completion: playbook,
            prior: prior.as_ref(),
            journal: events.as_ref(),
            clock: Some(&clock),
            files: files.as_ref(),
            decisions: desk
                .as_ref()
                .map(|d| d as &dyn crucible::plan::decide::DecisionDesk),
            calls: calls.as_ref(),
            ..ExecCfg::default()
        },
        runner.as_mut(),
        |task, result| {
            observe(task, result);
            let started = clock.ran(&task.name);
            if let Some(secs) = started {
                took.insert(task.name.clone(), secs);
            }
            let secs = started.unwrap_or(0.0);
            if let Some(f) = &events {
                append(
                    f,
                    &crate::plan::events::task_result_event(
                        plan.plan().version,
                        0,
                        task,
                        result,
                        agent_args.as_ref(),
                        secs,
                    ),
                );
            }
        },
    )?;
    report.verdict = crucible_contract::RunVerdict::of(out.valid);
    write_report(&report);
    if let Some(pane) = graph_pane {
        pane.close();
    }
    print!(
        "{}",
        format_run_summary(&plan, &out.results, &took, std::io::stdout().is_terminal(),)
    );
    let exit = match &out.exit {
        PlanExit::Completed => "completed".to_string(),
        PlanExit::Truncated { task } => format!("truncated at {task}"),
        PlanExit::ShortCircuit { task } => format!("short-circuited at {task}"),
        PlanExit::BudgetExceeded => "budget exceeded".to_string(),
        PlanExit::TimeExceeded => "wall-clock ceiling reached".to_string(),
        PlanExit::CompletedEarly { task, reason } => match reason {
            Some(reason) => format!("completed early by {task}: {reason}"),
            None => format!("completed early by {task}"),
        },
    };
    if let Some(p) = evidence.as_ref().filter(|_| playbook)
        && let Err(error) = record_git_memory(p)
    {
        eprintln!("git memory could not be kept for a rerun: {error:#}");
    }
    if let (Some(f), Some(record)) = (&events, &series_entry)
        && !prior.as_ref().is_some_and(|p| p.recorded_history)
    {
        append(
            f,
            &crate::report::session::SessionEvent::HistoryEntry {
                entry: crate::plan::record::run_entry(&plan, record.as_ref(), &out.results),
            },
        );
    }
    if let Some(f) = &events {
        append(
            f,
            &crate::report::session::SessionEvent::Shutdown {
                outcome: shutdown_outcome(&out).to_string(),
                reason: exit.clone(),
            },
        );
    }
    if let Some(p) = &evidence {
        crate::report::evidence_client::deliver_run_evidence(p);
    }
    println!(
        "plan v{}: {} — spent ${:.4} of ${} in {}",
        plan.plan().version,
        exit,
        out.spent_usd,
        plan.plan().budget.usd,
        elapsed(run_started.elapsed().as_secs_f64()),
    );
    if !out.valid {
        return Err(NoValidVerdict {
            exit: exit.to_string(),
        }
        .into());
    }
    println!("verdict: valid");
    Ok(())
}

const SUMMARY_INLINE_SCALAR_MAX_CHARS: usize = 28;
const SUMMARY_LEAF_MAX_CHARS: usize = 108;

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn status_glyph(status: TaskStatus, color: bool) -> String {
    let (glyph, code) = match status {
        TaskStatus::Pass => ("✓", "32"),
        TaskStatus::Fail => ("✗", "31"),
        TaskStatus::Transport => ("!", "31"),
        TaskStatus::Blocked => ("⊘", "31"),
        TaskStatus::Truncated => ("⊘", "33"),
        TaskStatus::Skipped => ("–", "2"),
        TaskStatus::NotTaken => ("○", "2"),
    };
    if color {
        format!("\x1b[{code}m{glyph}\x1b[0m")
    } else {
        glyph.to_string()
    }
}

fn paint(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

#[derive(Default)]
struct OutputSummary {
    inline: Vec<(String, String)>,
    leaves: Vec<(String, String)>,
}

fn split_output_fields(value: &serde_json::Value) -> OutputSummary {
    let Some(map) = value.as_object() else {
        let flat = truncate_chars(
            &value
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            SUMMARY_LEAF_MAX_CHARS,
        );
        return OutputSummary {
            inline: Vec::new(),
            leaves: vec![("out".to_string(), flat)],
        };
    };
    let mut summary = OutputSummary::default();
    for (key, val) in map {
        match val {
            serde_json::Value::Null => summary.inline.push((key.clone(), "null".to_string())),
            serde_json::Value::Bool(b) => summary.inline.push((key.clone(), b.to_string())),
            serde_json::Value::Number(n) => summary.inline.push((key.clone(), n.to_string())),
            serde_json::Value::String(s) => {
                let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
                if flat.chars().count() <= SUMMARY_INLINE_SCALAR_MAX_CHARS {
                    summary.inline.push((key.clone(), flat));
                } else {
                    summary
                        .leaves
                        .push((key.clone(), truncate_chars(&flat, SUMMARY_LEAF_MAX_CHARS)));
                }
            }
            serde_json::Value::Array(items) if items.is_empty() => {
                summary.inline.push((key.clone(), "[]".to_string()));
            }
            serde_json::Value::Array(items) => {
                summary
                    .leaves
                    .push((key.clone(), format!("[{} items]", items.len())));
            }
            serde_json::Value::Object(obj) => {
                summary
                    .leaves
                    .push((key.clone(), format!("{{{} keys}}", obj.len())));
            }
        }
    }
    summary
}

fn format_run_summary(
    plan: &ValidPlan,
    results: &BTreeMap<TaskName, crucible::plan::exec::TaskResult>,
    took: &BTreeMap<TaskName, f64>,
    color: bool,
) -> String {
    let rows: Vec<_> = plan
        .tasks_topo()
        .filter_map(|t| results.get(&t.name).map(|r| (t, r)))
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    let name_w = rows
        .iter()
        .map(|(t, _)| t.name.0.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::from("\n");
    for (t, r) in rows {
        let OutputSummary { inline, mut leaves } = r
            .output
            .as_ref()
            .map(split_output_fields)
            .unwrap_or_default();
        if let Some(note) = &r.note {
            leaves.push((
                "note".to_string(),
                truncate_chars(note, SUMMARY_LEAF_MAX_CHARS),
            ));
        }
        let glyph = status_glyph(r.status, color);
        let name = format!("{:<width$}", t.name.0, width = name_w);
        let name_styled = if r.status == TaskStatus::Skipped || r.status == TaskStatus::NotTaken {
            paint(&name, "2", color)
        } else {
            paint(&name, "1", color)
        };
        let time_col = took
            .get(&t.name)
            .map(|secs| format!("{:>6}", elapsed(*secs)))
            .unwrap_or_else(|| "      ".to_string());
        let mut line = format!("  {glyph} {name_styled}  {}", paint(&time_col, "2", color));
        if r.attempts > 1 {
            let label = format!("({} attempts)", r.attempts);
            line.push(' ');
            line.push_str(&paint(&label, "33", color));
        }
        if r.cost_usd > 0.0 {
            let cost = format!("${:.4}", r.cost_usd);
            line.push(' ');
            line.push_str(&paint(&cost, "2", color));
        }
        for (k, v) in &inline {
            line.push_str("  ");
            line.push_str(&paint(&format!("{k}="), "2", color));
            line.push_str(v);
        }
        out.push_str(&line);
        out.push('\n');
        let last_idx = leaves.len().saturating_sub(1);
        for (idx, (k, v)) in leaves.iter().enumerate() {
            let branch = if idx == last_idx { "└─" } else { "├─" };
            out.push_str(&format!(
                "    {} {} {}\n",
                paint(branch, "2", color),
                paint(&format!("{k}:"), "2", color),
                v
            ));
        }
    }
    out.push('\n');
    out
}

/// `secs` as the run summary prints a task's wall time: `4.2s`, `12m03s`, `1h05m09s`.
fn elapsed(secs: f64) -> String {
    if secs < 60.0 {
        return format!("{secs:.1}s");
    }
    let whole = std::time::Duration::try_from_secs_f64(secs)
        .unwrap_or_default()
        .as_secs();
    let (h, m, s) = (whole / 3600, whole / 60 % 60, whole % 60);
    match h {
        0 => format!("{m}m{s:02}s"),
        _ => format!("{h}h{m:02}m{s:02}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::variant::VariantName;

    #[test]
    fn a_tasks_wall_time_reads_in_the_largest_unit_it_reaches() {
        assert_eq!(elapsed(4.24), "4.2s");
        assert_eq!(elapsed(723.9), "12m03s");
        assert_eq!(elapsed(3909.0), "1h05m09s");
    }

    #[test]
    fn split_output_fields_puts_short_scalars_inline_and_long_fields_as_leaves() {
        let v = serde_json::json!({
            "notes": "Architecture and async topology are sound, and the refined strategy fixes most prior gaps.",
            "verdict": "needs_attention",
            "score": 7,
            "issues": [],
            "open_questions": ["q1", "q2", "q3"]
        });
        let OutputSummary { inline, leaves } = split_output_fields(&v);
        assert!(inline.contains(&("verdict".to_string(), "needs_attention".to_string())));
        assert!(inline.contains(&("score".to_string(), "7".to_string())));
        assert!(inline.contains(&("issues".to_string(), "[]".to_string())));
        assert!(leaves.contains(&("open_questions".to_string(), "[3 items]".to_string())));
        assert!(leaves.iter().any(|(k, _)| k == "notes"));
    }

    const SRC: &str = r#"
        version = 1
        [budget]
        usd = 2.0
        [[task]]
        name = "propose"
        kind = "agent"
        prompt = "go"
        [[task]]
        name = "measure"
        kind = "command"
        command = "bench.sh"
        depends_on = ["propose"]
        needs = "gpu"
    "#;

    /// A plan file carries its own tasks, so its harness and effort are checked as it loads.
    #[test]
    fn a_plan_file_naming_a_harness_no_turn_can_read_is_refused() {
        let dir = crate::testing::tempdir("plan-file-knobs");
        let file = dir.join("plan.toml");
        std::fs::write(
            &file,
            SRC.replace("prompt = \"go\"", "prompt = \"go\"\nharness = \"gpt\""),
        )
        .unwrap();
        let err = load(&file).map(|_| ()).expect_err("refused");
        assert!(
            format!("{err:#}").contains("harness \"gpt\" is not claude, codex, opencode or pi"),
            "{err:#}"
        );
        std::fs::write(&file, SRC).unwrap();
        load(&file).expect("a plan with no knobs set loads");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How a pack spells its graph is not a launcher's business. An undeclared `--param` is a
    /// mistake against the inline spelling exactly as it is against the file-backed one, and
    /// neither run reaches a task.
    #[test]
    fn an_undeclared_parameter_refuses_both_spellings_of_the_same_pack() {
        let _guard = crucible::test_support::env_lock();
        let dir =
            std::env::temp_dir().join(format!("crucible-param-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel = dir.join("dispatched");
        let head = format!(
            "[repo]\npath = \".\"\n[agent]\nbackend = \"command\"\nagent_cmd = \"true\"\ngoal = \"g\"\n[workspace]\ndir = \"{}\"\n",
            dir.join("workspace").display()
        );
        let run_with_undeclared = |manifest: &Path| {
            run(
                None,
                &BTreeMap::from([("nope".to_string(), "1".to_string())]),
                &BTreeSet::new(),
                None,
                Some(manifest),
                RunOpts {
                    ceilings: Ceilings {
                        usd: Some(1.0),
                        wall_clock: Some(std::time::Duration::from_secs(60)),
                        wall_clock_raw: Some("60s".to_string()),
                    },
                    ..Default::default()
                },
            )
            .expect_err("an undeclared parameter is a mistake either way")
        };

        let inline = dir.join("inline.toml");
        std::fs::write(
            &inline,
            format!(
                "{head}[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"touch {}\"\n",
                sentinel.display()
            ),
        )
        .unwrap();
        let inline_error = format!("{:#}", run_with_undeclared(&inline));

        std::fs::write(
            dir.join("workflow.star"),
            format!(
                "workflow(type = \"playbook\", tasks = [command(name = \"a\", run = \"touch {}\")])\n",
                sentinel.display()
            ),
        )
        .unwrap();
        let backed = dir.join("backed.toml");
        std::fs::write(
            &backed,
            format!("{head}[workflow]\ntype = \"playbook\"\nfile = \"workflow.star\"\n"),
        )
        .unwrap();
        let backed_error = format!("{:#}", run_with_undeclared(&backed));

        assert!(inline_error.contains("nope"), "{inline_error}");
        assert!(backed_error.contains("nope"), "{backed_error}");
        assert!(!sentinel.exists(), "neither run may dispatch a task");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A variant's tables replace the base's whole for the run that selects it, and a resume
    /// of that run must select it again.
    #[test]
    fn a_variant_run_reads_its_own_graph_and_resumes_only_as_itself() {
        let _guard = crucible::test_support::env_lock();
        let dir = crate::testing::tempdir("plan-run-variant");
        let base_ran = dir.join("base-ran");
        let offline_ran = dir.join("offline-ran");
        for (file, sentinel) in [("base.star", &base_ran), ("offline.star", &offline_ran)] {
            std::fs::write(
                dir.join(file),
                format!(
                    "workflow(type = \"playbook\", tasks = [command(name = \"a\", run = \"touch {} && echo '{{}}'\")])\n",
                    sentinel.display()
                ),
            )
            .expect("workflow");
        }
        let manifest = dir.join("crucible.toml");
        std::fs::write(
            &manifest,
            r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "g"
            [workflow]
            type = "playbook"
            file = "base.star"
            [variant.offline.workflow]
            type = "playbook"
            file = "offline.star"
            "#,
        )
        .expect("manifest");
        let launch = |variant: Option<&str>, resume: bool| {
            run(
                None,
                &BTreeMap::new(),
                &BTreeSet::new(),
                None,
                Some(&manifest),
                RunOpts {
                    ceilings: Ceilings {
                        usd: Some(1.0),
                        wall_clock: Some(std::time::Duration::from_secs(60)),
                        wall_clock_raw: Some("60s".to_string()),
                    },
                    variant: variant.map(|v| VariantName::parse(v).expect("variant name")),
                    resume,
                    ..Default::default()
                },
            )
        };

        launch(Some("offline"), false).expect("the offline variant runs");
        assert!(offline_ran.exists(), "the variant's graph ran");
        assert!(!base_ran.exists(), "the base [workflow] was replaced whole");

        let error = launch(None, true).expect_err("a resume under the base is another run");
        assert!(
            format!("{error:#}").contains(
                "reads the base manifest, but the interrupted run read [variant.offline]"
            ),
            "{error:#}"
        );
        launch(Some("missing"), false).expect_err("an undeclared variant is refused");
        launch(Some("offline"), true).expect("a resume under the same variant continues");
        assert!(!base_ran.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--file` is a compiled plan, which binds nothing; only a `--manifest` run compiles a
    /// graph. Refusing at parse time keeps a supplied value from being dropped downstream.
    #[test]
    fn a_precompiled_plan_takes_no_parameters() {
        use clap::Parser;
        let parse = |args: &[&str]| <crate::cli::Cli>::try_parse_from(args).is_ok();
        assert!(
            !parse(&[
                "crucible", "plan", "run", "--file", "p.toml", "--param", "a=b"
            ]),
            "a compiled plan cannot bind parameters"
        );
        assert!(
            parse(&[
                "crucible",
                "plan",
                "run",
                "--manifest",
                "m.toml",
                "--param",
                "a=b"
            ]),
            "a manifest run compiles its graph"
        );
        assert!(
            parse(&[
                "crucible",
                "plan",
                "compile-workflow",
                "--file",
                "s.star",
                "--param",
                "a=b",
            ]),
            "compile-workflow's file is the source, not a plan"
        );
    }

    #[test]
    fn render_flags_truncation_without_caps() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let out = render(&plan, &BTreeSet::new());
        assert!(out.contains("[UNRUNNABLE]"));
        assert!(out.contains("verdict: TRUNCATED"));
    }

    #[test]
    fn render_states_each_tasks_own_time_limit() {
        let mut plan = Plan::from_toml_str(SRC).unwrap();
        plan.tasks[0].timeout = Some("90m".parse().unwrap());
        let out = render(&plan.validate().unwrap(), &BTreeSet::new());
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[1].contains(" timeout=90m"), "{out}");
        assert!(!lines[2].contains("timeout="), "{out}");
    }

    #[test]
    fn render_runnable_with_caps() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let caps: BTreeSet<String> = ["gpu".to_string()].into();
        let out = render(&plan, &caps);
        assert!(!out.contains("UNRUNNABLE"));
        assert!(out.contains("verdict: runnable"));
    }

    #[test]
    fn mermaid_render_has_nodes_edges_and_truncation_marks() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let out = render_mermaid(&plan, &BTreeSet::new());
        assert!(out.starts_with("flowchart TD\n"));
        assert!(out.contains(r#"t0(["propose"#), "agent node shape: {out}");
        assert!(out.contains("t0 --> t1"), "edge: {out}");
        assert!(
            out.contains('⛔'),
            "gpu-gated task marked unrunnable: {out}"
        );
        let with_caps = render_mermaid(&plan, &["gpu".to_string()].into());
        assert!(!with_caps.contains('⛔'));
    }

    const PER_ELEMENT: &str = r#"
        version = 1
        [budget]
        usd = 1.0
        [[task]]
        name = "scan"
        kind = "command"
        command = "true"
        emits = ["items", "notes"]
        [[task]]
        name = "classify"
        kind = "command"
        command = "true"
        depends_on = ["scan"]
        emits = ["area"]
        [[task]]
        name = "gate"
        kind = "route"
        depends_on = ["classify"]
        decider = { kind = "output", task = "classify" }
        [task.questions.area]
        instructions = "Which component?"
        type = "choice"
        drop = ["frontend", "uncertain"]
        options = [{ label = "scheduler" }, { label = "frontend" }]
        [[task]]
        name = "fix"
        kind = "command"
        command = "true"
        depends_on = ["scan", "gate"]
        over = { task = "scan", field = "items" }
        max_fanout = 4
        keyed = [{ task = "scan", field = "notes" }]
        when = { task = "gate", question = "area", is = ["scheduler"] }
        [[task]]
        name = "check"
        kind = "command"
        command = "true"
        depends_on = ["scan", "fix"]
        over = { task = "scan", field = "items" }
        max_fanout = 4
        [[task]]
        name = "roll"
        kind = "command"
        command = "true"
        depends_on = ["check"]
    "#;

    fn mermaid_edge<'a>(out: &'a str, ids: &BTreeMap<&str, &str>, from: &str, to: &str) -> &'a str {
        let (from, to) = (ids[from], ids[to]);
        out.lines()
            .find(|line| {
                let line = line.trim();
                line.starts_with(&format!("{from} ")) && line.ends_with(&format!(" {to}"))
            })
            .unwrap_or_else(|| panic!("an edge {from} -> {to}: {out}"))
            .trim()
    }

    #[test]
    fn mermaid_draws_aligned_edges_thick_and_labels_when_and_keyed_edges() {
        let plan = Plan::from_toml_str(PER_ELEMENT)
            .unwrap()
            .validate()
            .unwrap();
        let out = render_mermaid(&plan, &BTreeSet::new());
        let ids: BTreeMap<&str, &str> = [
            ("scan", "t0"),
            ("classify", "t1"),
            ("gate", "t2"),
            ("fix", "t3"),
            ("check", "t4"),
            ("roll", "t5"),
        ]
        .into();
        assert!(
            out.contains(r#"t2{"gate<br/>area?"}"#),
            "route shape: {out}"
        );
        assert_eq!(mermaid_edge(&out, &ids, "fix", "check"), "t3 ==> t4");
        assert_eq!(
            mermaid_edge(&out, &ids, "gate", "fix"),
            r#"t2 -->|"area: scheduler"| t3"#,
            "an unmapped route's when edge reads the node"
        );
        assert_eq!(
            mermaid_edge(&out, &ids, "scan", "fix"),
            r#"t0 -->|"notes[item]"| t3"#
        );
        assert_eq!(
            mermaid_edge(&out, &ids, "scan", "check"),
            "t0 --> t4",
            "the producer of the list is not aligned with what maps over it"
        );
        assert_eq!(mermaid_edge(&out, &ids, "check", "roll"), "t4 --> t5");
    }

    #[test]
    fn mermaid_draws_a_per_element_when_on_a_mapped_route_as_a_thick_labelled_edge() {
        let src = r#"
            version = 1
            [budget]
            usd = 1.0
            [[task]]
            name = "scan"
            kind = "command"
            command = "true"
            emits = ["items"]
            [[task]]
            name = "gate"
            kind = "route"
            depends_on = ["scan"]
            needs = "decision"
            over = { task = "scan", field = "items" }
            max_fanout = 4
            decider = { kind = "model", min_confidence = 0.8 }
            [task.questions.area]
            instructions = "Which component?"
            type = "choice"
            drop = ["frontend", "uncertain"]
            options = [{ label = "scheduler" }, { label = "frontend" }]
            [[task]]
            name = "fix"
            kind = "command"
            command = "true"
            depends_on = ["scan", "gate"]
            over = { task = "scan", field = "items" }
            max_fanout = 4
            when = { task = "gate", question = "area", is = ["scheduler"] }
        "#;
        let plan = Plan::from_toml_str(src).unwrap().validate().unwrap();
        let out = render_mermaid(&plan, &BTreeSet::new());
        let ids: BTreeMap<&str, &str> = [("scan", "t0"), ("gate", "t1"), ("fix", "t2")].into();
        assert_eq!(
            mermaid_edge(&out, &ids, "gate", "fix"),
            r#"t1 ==>|"area: scheduler"| t2"#
        );
    }

    #[test]
    fn mermaid_uses_distinct_internal_ids_for_similar_task_names() {
        let src = r#"
            version = 1
            [budget]
            usd = 1.0
            [[task]]
            name = "review.a"
            kind = "command"
            command = "true"
            [[task]]
            name = "review-a"
            kind = "command"
            command = "true"
        "#;
        let plan = Plan::from_toml_str(src).unwrap().validate().unwrap();
        let out = render_mermaid(&plan, &BTreeSet::new());
        assert!(out.contains("t0[\"review.a\"]"));
        assert!(out.contains("t1[\"review-a\"]"));
        assert!(!out.contains("run:"), "public source omits commands: {out}");
    }

    #[test]
    fn classdef_styling_is_the_pasteable_default() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let out = render_mermaid(&plan, &BTreeSet::new());
        assert!(out.contains(":::agent"), "class suffix: {out}");
        assert!(
            out.contains("classDef agent fill:#458588,color:#fbf1c7"),
            "classDef trailer: {out}"
        );
        assert!(!out.contains("style t0"), "no per-node styles: {out}");
    }

    #[test]
    fn per_node_styling_drops_the_suffix_the_preview_engine_cannot_parse() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let out =
            render_mermaid_styled(&plan, &BTreeSet::new(), Styling::PerNode, Metadata::Preview);
        assert!(!out.contains(":::"), "no class suffix: {out}");
        assert!(!out.contains("classDef"), "no classDef trailer: {out}");
        assert!(out.contains(r#"t0(["propose"#), "label survives: {out}");
        assert!(
            out.contains("style t0 fill:#458588,color:#fbf1c7"),
            "per-node style: {out}"
        );
    }

    #[test]
    fn both_styling_forms_agree_on_nodes_and_edges() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let strip = |s: String| {
            s.lines()
                .filter(|l| {
                    let l = l.trim();
                    !l.starts_with("classDef ") && !l.starts_with("style ")
                })
                .map(|l| l.split(":::").next().unwrap_or(l).to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(
            strip(render_mermaid(&plan, &BTreeSet::new())),
            strip(render_mermaid_styled(
                &plan,
                &BTreeSet::new(),
                Styling::PerNode,
                Metadata::Public,
            ))
        );
    }

    #[test]
    fn measurement_fanout_is_grouped_and_renders_to_png() {
        let src = r#"
            version = 1
            [budget]
            usd = 1.0
            [[task]]
            name = "apply"
            kind = "engine"
            op = "apply"
            [[task]]
            name = "correctness"
            kind = "evaluate"
            command = "./correctness.sh"
            depends_on = ["apply"]
            [[task]]
            name = "latency"
            kind = "evaluate"
            command = "./latency.sh"
            threshold = 12.5
            direction = "lower"
            depends_on = ["correctness"]
            isolation = "worktree"
            [[task]]
            name = "racecheck"
            kind = "evaluate"
            command = "./racecheck.sh"
            depends_on = ["correctness"]
            isolation = "worktree"
            required = false
            [[task]]
            name = "grade"
            kind = "engine"
            op = "grade"
            source = "latency"
            depends_on = ["latency", "racecheck"]
            join = "passed"
        "#;
        let plan = Plan::from_toml_str(src).unwrap().validate().unwrap();
        let mermaid = render_mermaid(&plan, &BTreeSet::new());
        assert!(mermaid.contains("subgraph measurement[\"Measurement\"]"));
        assert!(mermaid.contains(":::evaluate"), "{mermaid}");
        assert!(mermaid.contains(":::grade"), "{mermaid}");
        assert!(
            mermaid.contains("classDef evaluate fill:#076678"),
            "{mermaid}"
        );
        assert!(
            !mermaid.contains("run:"),
            "public source omits commands: {mermaid}"
        );
        assert!(mermaid.contains("t1 --> t2"), "rung edge: {mermaid}");
        assert!(mermaid.contains("t1 --> t3"), "parallel fanout: {mermaid}");

        let raster =
            render_mermaid_styled(&plan, &BTreeSet::new(), Styling::PerNode, Metadata::Preview);
        assert!(!raster.contains(":::"), "{raster}");
        assert!(raster.contains("style t1 fill:#076678"), "{raster}");
        assert!(raster.contains("style t4 fill:#d65d0e"), "{raster}");
        assert!(raster.contains("correctness<br/>run: ./correctness.sh"));
        assert!(raster.contains("latency<br/>run: ./latency.sh<br/>pass: score &lt;= 12.5"));

        let output = std::env::temp_dir().join(format!(
            "crucible-measurement-render-{}.png",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&output);
        let (width, height) = render_png_to(&plan, &BTreeSet::new(), &output).unwrap();
        let png = std::fs::read(&output).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(width > 0 && height > 0);
        let _ = std::fs::remove_file(output);
    }

    #[test]
    fn mermaid_command_metadata_is_compact_escaped_and_truncated() {
        let command = format!("printf   '<unsafe> & ready'\n{}", "x".repeat(100));
        let preview = mermaid_command_preview(&command);

        assert!(!preview.contains('\n'));
        assert!(preview.contains("&lt;unsafe&gt; &amp; ready"));
        assert!(preview.ends_with('…'));
        assert_eq!(preview.matches("  ").count(), 0);
    }

    #[test]
    fn wire_events_round_trip_through_the_contract_codec() {
        let plan = Plan::from_toml_str(SRC).unwrap().validate().unwrap();
        let admitted = crate::plan::events::plan_admitted_event(&plan, None);
        let back =
            crate::report::session::decode(&crate::report::session::encode(&admitted)).unwrap();
        match back {
            crate::report::session::SessionEvent::PlanAdmitted {
                plan_version,
                tasks,
                ..
            } => {
                assert_eq!(plan_version, 1);
                assert_eq!(tasks.len(), 2);
                assert_eq!(tasks[0].kind, "agent");
                assert_eq!(tasks[1].depends_on, vec!["propose".to_string()]);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let t = plan.get(&"measure".into()).unwrap();
        let r = crate::plan::exec::TaskResult {
            status: crucible_contract::session::TaskStatus::Pass,
            attempts: 1,
            cost_usd: 0.25,
            output: Some(serde_json::json!({"score": 3})),
            note: None,
            fanout: None,
            blocked: None,
            transport: None,
            repairs: Vec::new(),
        };
        let back = crate::report::session::decode(&crate::report::session::encode(
            &crate::plan::events::task_result_event(1, 0, t, &r, None, 0.0),
        ))
        .unwrap();
        match back {
            crate::report::session::SessionEvent::TaskResult {
                task,
                status,
                task_kind,
                cost_usd,
                output,
                ..
            } => {
                assert_eq!(task, "measure");
                assert_eq!(status, crucible_contract::session::TaskStatus::Pass);
                assert_eq!(task_kind, "command");
                assert_eq!(cost_usd, 0.25);
                assert_eq!(output.unwrap()["score"], 3);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn load_rejects_invalid_plan_files() {
        let dir = std::env::temp_dir().join("crucible-test-plan-cli");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("bad.toml");
        std::fs::write(&path, "version = 1\n[budget]\nusd = 1.0\n").unwrap();
        let err = load(&path).unwrap_err();
        assert!(format!("{err:#}").contains("no tasks"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Process-global env vars, removed on drop so a panicking assertion cannot leak the controller
    /// URL into every later test in this process. Pair with [`crate::test_env_lock`].
    struct ScopedEnv(Vec<&'static str>);

    impl ScopedEnv {
        fn set(vars: &[(&'static str, String)]) -> Self {
            for (k, v) in vars {
                unsafe { std::env::set_var(k, v) };
            }
            Self(vars.iter().map(|(k, _)| *k).collect())
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for k in &self.0 {
                unsafe { std::env::remove_var(k) };
            }
        }
    }

    /// Read one HTTP POST off `s`, answer 200, and return `(path, body)`. The evidence client is
    /// real `reqwest`, so the receiver has to be a real socket.
    fn read_one_post(s: &mut std::net::TcpStream) -> (String, Vec<u8>) {
        let (line, _, body) = crate::testing::read_one_request(s);
        let path = line
            .split_whitespace()
            .nth(1)
            .expect("a request path")
            .to_string();
        (path, body)
    }

    /// The evidence contract a pod-dispatched playbook rides (RFC-0004:C-RUN-EVIDENCE): a
    /// manifest `plan run` uploads its git memory and then its session to its own run under its
    /// run token, on the failing path too.
    #[test]
    fn manifest_plan_run_uploads_its_evidence_to_its_run() {
        let _guard = crucible::test_support::env_lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let receiver = std::thread::spawn(move || {
            let mut got = Vec::new();
            for s in listener.incoming() {
                let request = crate::testing::read_one_request(&mut s.expect("accept"));
                if request.0.starts_with("GET /done ") {
                    break;
                }
                got.push(request);
            }
            got
        });

        let dir = std::env::temp_dir().join(format!("crucible-evidence-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let manifest_for = |name: &str, script: &str| {
            let pack = dir.join(name);
            std::fs::create_dir_all(&pack).expect("mkdir pack");
            let probe = pack.join("probe.sh");
            std::fs::write(&probe, script).expect("probe");
            std::fs::write(
                pack.join("workflow.star"),
                format!(
                    "workflow(type = \"playbook\", tasks = [command(name = \"probe\", run = \"sh {}\")])\n",
                    probe.display()
                ),
            )
            .expect("workflow");
            std::fs::write(
                pack.join("crucible.toml"),
                r#"
                [repo]
                path = "."
                [workspace]
                dir = "workspace"
                setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
                [agent]
                backend = "command"
                agent_cmd = "true"
                goal = "deliver the session"
                [workflow]
                type = "playbook"
                file = "workflow.star"
                "#,
            )
            .expect("manifest");
            pack.join("crucible.toml")
        };

        let passing = manifest_for("pass", "echo '{\"ok\": true}'\n");
        let failing = manifest_for("fail", "echo '{\"ok\": false}'\nexit 1\n");

        let _ingest = ScopedEnv::set(&[
            (
                crucible_contract::ENV_CONTROLLER_URL,
                format!("http://127.0.0.1:{port}/"),
            ),
            (crucible_contract::ENV_POD_TOKEN, "crr_id_secret".into()),
            (crucible_contract::ENV_RUN_NAME, "acme_x_7-1700".into()),
        ]);

        let ceilings = || Ceilings {
            usd: Some(1.0),
            wall_clock: Some(std::time::Duration::from_secs(60)),
            wall_clock_raw: Some("60s".to_string()),
        };
        run(
            None,
            &BTreeMap::new(),
            &BTreeSet::new(),
            None,
            Some(&passing),
            RunOpts {
                ceilings: ceilings(),
                ..Default::default()
            },
        )
        .expect("the passing playbook reaches a verdict");
        run(
            None,
            &BTreeMap::new(),
            &BTreeSet::new(),
            None,
            Some(&failing),
            RunOpts {
                ceilings: ceilings(),
                ..Default::default()
            },
        )
        .expect_err("the failing playbook has no valid verdict");

        drop(_ingest);
        reqwest::blocking::get(format!("http://127.0.0.1:{port}/done")).expect("stop");

        let requests = receiver.join().expect("receiver");
        let lines: Vec<&str> = requests.iter().map(|(l, _, _)| l.as_str()).collect();
        let commits = "PUT /api/evidence/runs/acme_x_7-1700/run-commits HTTP/1.1";
        let session = "PUT /api/evidence/runs/acme_x_7-1700/run-session HTTP/1.1";
        assert_eq!(
            lines,
            [commits, session, commits, session],
            "each run uploads its git memory, then its session last"
        );
        for (_, headers, body) in &requests {
            assert!(
                headers.contains("authorization: bearer crr_id_secret"),
                "{headers}"
            );
            assert_eq!(&body[..2], b"\x1f\x8b", "the body is gzip");
        }
        let sessions = requests
            .iter()
            .filter(|(l, _, _)| l.as_str() == session)
            .map(|(_, _, body)| body);
        for (body, outcome) in sessions.zip(["finished", "error"]) {
            let mut text = String::new();
            std::io::Read::read_to_string(
                &mut flate2::read::GzDecoder::new(body.as_slice()),
                &mut text,
            )
            .expect("gunzip");
            assert!(text.contains("probe"), "the session's tasks: {text}");
            let last = text.lines().last().expect("a delivered session");
            let ev = crate::report::session::decode(last).expect("the last line decodes");
            match ev {
                crate::report::session::SessionEvent::Shutdown { outcome: got, .. } => {
                    assert_eq!(got, outcome, "{text}")
                }
                other => panic!("the session must end in a shutdown, got {other:?}: {text}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run whose required tasks held reports `pass`, though a branch was not taken and advisory
    /// tasks failed and skipped. The report reads the engine's verdict, not a status count.
    #[test]
    fn a_report_carries_the_engines_verdict_past_untaken_and_advisory_tasks() {
        let _guard = crucible::test_support::env_lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let receiver = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            read_one_post(&mut s)
        });

        let dir = std::env::temp_dir().join(format!("crucible-verdict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("reports")).expect("mkdir");
        std::fs::write(
            dir.join("reports/card.j2"),
            "template verdict {{ verdict }}",
        )
        .expect("template");
        std::fs::write(
            dir.join("workflow.star"),
            r#"
pick = command(name = "pick", run = "echo '{\"lane\": \"a\"}'", emits = ["lane"])
gate = route(
    name = "gate",
    depends_on = [pick],
    source = pick,
    questions = {"lane": choice(ask = "Which lane?", options = ["a", "b"])},
)
a = command(name = "a", run = "echo '{}'", depends_on = [gate], when = gate.lane, answers = "a")
b = command(name = "b", run = "echo '{}'", depends_on = [gate], when = gate.lane, otherwise = True)
lint = command(name = "lint", run = "exit 1", required = False)
optional = command(name = "optional", run = "echo '{\"status\": \"skipped\"}'", required = False)
publish = report(name = "publish", destination = {"kind": "slack"}, template = "reports/card.j2")
workflow(type = "playbook", tasks = [pick, gate, a, b, lint, optional, publish])
"#,
        )
        .expect("workflow");
        std::fs::write(
            dir.join("crucible.toml"),
            r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "report the verdict"
            [workflow]
            type = "playbook"
            file = "workflow.star"
            "#,
        )
        .expect("manifest");

        let storage = dir.join("storage");
        let _env = ScopedEnv::set(&[
            ("FORGE_STORAGE_ROOT", storage.display().to_string()),
            ("SLACK_WEBHOOK_URL", format!("http://127.0.0.1:{port}/hook")),
        ]);
        run(
            None,
            &BTreeMap::new(),
            &BTreeSet::new(),
            None,
            Some(&dir.join("crucible.toml")),
            RunOpts {
                ceilings: Ceilings {
                    usd: Some(1.0),
                    wall_clock: Some(std::time::Duration::from_secs(60)),
                    wall_clock_raw: Some("60s".to_string()),
                },
                ..Default::default()
            },
        )
        .expect("the required tasks held");
        drop(_env);

        let (_, body) = receiver.join().expect("receiver");
        let card = String::from_utf8(body).expect("utf-8");
        assert!(card.contains("template verdict pass"), "{card}");
        assert!(card.contains("*Verdict* pass"), "{card}");

        let report: crucible_contract::RunReport = serde_json::from_slice(
            &std::fs::read(storage.join(crucible_contract::REPORT_FILE)).expect("report"),
        )
        .expect("decode");
        assert_eq!(report.verdict, crucible_contract::RunVerdict::Pass);
        let status = |name: &str| {
            report
                .tasks
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.status)
        };
        use crucible_contract::session::TaskStatus;
        assert_eq!(status("b"), Some(TaskStatus::NotTaken));
        assert_eq!(status("lint"), Some(TaskStatus::Fail));
        assert_eq!(status("optional"), Some(TaskStatus::Skipped));
        assert_eq!(status("publish"), Some(TaskStatus::Pass));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_mcp_server_that_fails_to_start_ends_the_run_with_its_stderr() {
        let _env = crucible::test_support::env_lock();
        let dir = crate::testing::tempdir("mcp-start-fails");
        std::fs::write(dir.join("tool.py"), "print('ok')\n").unwrap();
        std::fs::write(
            dir.join("workflow.star"),
            "t = command(name = \"t\", run = \"python3 tool.py\")\nworkflow(type = \"playbook\", tasks = [t])\n",
        )
        .unwrap();
        let manifest = dir.join("crucible.toml");
        std::fs::write(
            &manifest,
            r#"
            [workspace]
            inject = ["tool.py"]
            [agent]
            backend = "openshell"
            goal = "g"
            mcp = ["buildit"]
            [mcp.buildit]
            bin = "sh"
            args = ["-c", "echo 'buildit: KUBECONFIG names no cluster' >&2; exit 3"]
            [workflow]
            type = "playbook"
            file = "workflow.star"
            "#,
        )
        .unwrap();

        let error = run(
            None,
            &BTreeMap::new(),
            &BTreeSet::new(),
            None,
            Some(&manifest),
            RunOpts {
                ceilings: Ceilings {
                    usd: Some(1.0),
                    wall_clock: Some(std::time::Duration::from_secs(60)),
                    wall_clock_raw: Some("60s".to_string()),
                },
                ..Default::default()
            },
        )
        .expect_err("the run cannot start its server");

        assert!(error.is::<crate::cli::setup::EndedAtSetup>(), "{error:#}");
        let log = std::fs::read_to_string(dir.join("state/session.jsonl")).unwrap();
        let last = log.lines().last().and_then(crate::report::session::decode);
        let Some(crate::report::session::SessionEvent::Shutdown { outcome, reason }) = last else {
            panic!("the session log does not end in a shutdown: {log}");
        };
        assert_eq!(outcome, "error");
        assert!(
            reason.contains("[mcp.buildit] (`sh`) exited")
                && reason.ends_with("buildit: KUBECONFIG names no cluster"),
            "{reason}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
