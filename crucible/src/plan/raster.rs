//! PNG previews of a plan's mermaid graph, drawn offline by the vendored engine when the
//! `graph-png` feature is on.

use anyhow::Result;

pub const FONT_PX: f32 = 12.0;

pub struct Diagram {
    pub png: Vec<u8>,
    pub width_px: u32,
    pub height_px: u32,
}

#[cfg_attr(not(feature = "graph-png"), expect(dead_code))]
#[derive(Clone, Copy)]
pub enum Scale {
    Viewer,
    Factor(f32),
}

/// Node and rank spacing, and the width labels wrap at, in SVG px.
#[cfg_attr(not(feature = "graph-png"), expect(dead_code))]
#[derive(Clone, Copy)]
pub struct Layout {
    pub spacing: u32,
    pub wrap_px: u32,
}

#[cfg(feature = "graph-png")]
#[derive(Debug, thiserror::Error)]
#[error("mermaid render failed: {detail}")]
struct MermaidRenderFailed {
    detail: String,
}

#[cfg(feature = "graph-png")]
pub fn render(body: &str, layout: Layout, scale: Scale) -> Result<Diagram> {
    use xai_grok_mermaid::{
        MermaidTheme, RenderLimits, RenderParams, default_engine, render_checked,
    };
    const THEME: MermaidTheme = MermaidTheme::Dark;

    let Layout { spacing, wrap_px } = layout;
    let src = format!(
        "---
config:
  fontSize: {FONT_PX}
  flowchart:
    nodeSpacing: {spacing}
    rankSpacing: {spacing}
    padding: 8
    wrappingWidth: {wrap_px}
---
{body}"
    );
    let params = match scale {
        Scale::Viewer => RenderParams::for_os_viewer(THEME, 1600, 0),
        Scale::Factor(scale) => RenderParams {
            theme: THEME,
            target_width_px: 0,
            scale,
            max_height_px: 0,
            ..RenderParams::default()
        },
    };
    let diagram = render_checked(
        default_engine().as_ref(),
        &src,
        &params,
        &RenderLimits::default(),
    )
    .map_err(|e| MermaidRenderFailed {
        detail: e.to_string(),
    })?;
    Ok(Diagram {
        png: diagram.png,
        width_px: diagram.width_px,
        height_px: diagram.height_px,
    })
}

#[cfg(not(feature = "graph-png"))]
#[derive(Debug, thiserror::Error)]
#[error("this crucible was built without the graph-png feature")]
struct GraphPngNotBuilt;

#[cfg(not(feature = "graph-png"))]
pub fn render(_body: &str, _layout: Layout, _scale: Scale) -> Result<Diagram> {
    Err(GraphPngNotBuilt.into())
}
