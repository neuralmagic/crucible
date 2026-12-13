use rune::{El, SurfaceFit, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Loader, SegmentedControl};

use crate::App;
use crate::artifacts::Document;
use crate::captured::Kind;
use crate::ui::{Paint, desk};

pub(crate) fn expanded(document: &Document, app: &App, p: &Paint) -> El {
    col()
        .key("artifact-expanded")
        .role("region")
        .label("Artifact viewer")
        .w_full()
        .h_full()
        .min_h(0.0)
        .padding(20.0)
        .gap(12.0)
        .fill(p.c.bg_base)
        .child(
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(crate::ui::navigation::controls(app, p))
                .child(
                    Button::new("Back")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|app: &mut App| app.artifacts.expanded = None)
                        .build(p.k)
                        .key("artifact-close"),
                )
                .child(
                    text("Artifact viewer")
                        .font(p.display(rune::TextStyle::new(22.0, 640.0)))
                        .color(p.c.text_base),
                )
                .child(el().grow(1.0))
                .child(
                    text("Esc to close")
                        .font(p.k.ty.small)
                        .color(p.c.text_muted),
                ),
        )
        .child(viewer(document, app, p, true))
}

pub(crate) fn viewer(document: &Document, app: &App, p: &Paint, expanded: bool) -> El {
    let save = document.clone();
    let enlarge = document.clone();
    let mut tools = row().w_full().gap(8.0).center_y().flex_wrap();
    if !document.is_image && matches!(document.kind, Kind::Html | Kind::Markdown) {
        let html = document.kind == Kind::Html;
        let source = if html {
            app.files_html_source
        } else {
            app.files_md_source
        };
        if !html || crate::html_preview::SUPPORTED {
            tools = tools.child(
                SegmentedControl::new(&["Preview", "Source"], Some(usize::from(source)))
                    .label("Artifact display")
                    .fit()
                    .on_pick(move |app: &mut App, i, _| {
                        if html {
                            app.files_html_source = i == 1;
                        } else {
                            app.files_md_source = i == 1;
                        }
                    })
                    .build(p.k)
                    .key("artifact-mode"),
            );
        }
    }
    if document.is_image {
        tools = tools.child(
            SegmentedControl::new(
                &["Fit", "Actual size"],
                Some(usize::from(app.artifacts.actual_size)),
            )
            .label("Image size")
            .fit()
            .on_pick(|app: &mut App, i, _| app.artifacts.actual_size = i == 1)
            .build(p.k)
            .key("artifact-image-size"),
        );
    }
    tools = tools
        .child(el().grow(1.0))
        .children(
            (!expanded
                && app
                    .remote
                    .opened_file
                    .as_ref()
                    .is_some_and(|file| file.disk.is_some()))
            .then(|| {
                Button::new("Edit")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|app: &mut App| app.open_captured())
                    .build(p.k)
                    .key("artifact-edit")
            }),
        )
        .children((!expanded).then(|| {
            Button::new("Expand")
                .variant(ButtonVariant::Neutral)
                .on_press(move |app: &mut App| {
                    app.artifacts.expand(enlarge.clone());
                })
                .build(p.k)
                .key("artifact-expand")
        }))
        .child(
            Button::new(if app.artifacts.saving() {
                "Saving…"
            } else {
                "Save as…"
            })
            .variant(ButtonVariant::Neutral)
            .disabled(app.artifacts.saving() || cfg!(target_arch = "wasm32"))
            .on_press_tx(move |app: &mut App, tx| app.save_artifact(save.clone(), tx))
            .build(p.k)
            .key("artifact-save"),
        );
    let metadata = format!(
        "{} · {} · {}",
        document.label(),
        crate::captured::size_label(u64::try_from(document.bytes.len()).unwrap_or(u64::MAX)),
        document.origin
    );
    col()
        .key("artifact-viewer")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .gap(10.0)
        .child(
            text(document.name.clone())
                .font(p.k.ty.ui_medium)
                .color(p.c.text_base)
                .truncate()
                .help(document.name.clone()),
        )
        .child(
            text(metadata)
                .font(p.k.ty.small)
                .color(p.c.text_muted)
                .truncate(),
        )
        .child(tools)
        .children(app.artifacts.saved.as_ref().map(|result| {
            let (message, color) = match result {
                Ok(message) => (message, p.pass),
                Err(message) => (message, p.fail),
            };
            text(message.clone()).font(p.k.ty.small).color(color).wrap()
        }))
        .children(p.dark.then(|| el().key("artifact-dark").w(0.0).h(0.0)))
        .child(body(document, app, p))
}

fn body(document: &Document, app: &App, p: &Paint) -> El {
    if document.is_image {
        let Some(image) = &document.image else {
            return desk::note(
                "artifact-image-unavailable",
                "Image preview is unavailable",
                "Save the original to open it locally.",
                p,
            );
        };
        if let Some(error) = image.error() {
            return desk::note(
                "artifact-image-error",
                "Could not preview this image",
                &error.to_string(),
                p,
            );
        }
        if !image.is_ready() {
            return col().grow(1.0).center().child(Loader::new().build(p.k));
        }
        if app.artifacts.actual_size {
            let [width, height] = image.intrinsic_size().unwrap_or([1.0, 1.0]);
            return el()
                .key("artifact-image-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .min_w(0.0)
                .fill(p.c.layer_01)
                .scroll_xy()
                .child(
                    el().w(width)
                        .h(height)
                        .pixels(image.pixels())
                        .role("img")
                        .label(document.name.clone()),
                );
        }
        return el()
            .key("artifact-image")
            .role("img")
            .label(document.name.clone())
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .fill(p.c.layer_01)
            .pixels_fit(image.pixels(), SurfaceFit::Fit)
            .surface_unscaled(app.artifacts.actual_size)
            .radius(p.k.radius.lg)
            .border(p.hair, p.c.border_muted);
    }
    match document.text() {
        Ok(body) => crate::ui::files::content(document.kind, &document.name, body, app, p),
        Err(_) => desk::note(
            "artifact-binary",
            "No preview for this file type",
            "Save the original file to open it in another app.",
            p,
        ),
    }
}
