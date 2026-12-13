//! Captured HTML runs in an opaque iframe with no network or native bridge.

pub const ELEMENT: &str = "captured-html-preview";
pub const OBSCURED: &str = "captured-html-obscured";
pub const SUPPORTED: bool = cfg!(all(target_os = "macos", not(feature = "hot")));

#[cfg(all(target_os = "macos", not(feature = "hot")))]
mod macos;

#[cfg(all(target_os = "macos", not(feature = "hot")))]
pub use macos::install;

#[cfg(not(any(target_os = "macos", target_arch = "wasm32", feature = "hot")))]
pub fn install(
    app: rune::App<crate::App>,
    on_window: impl FnMut(&rune::WindowHandle) + 'static,
) -> rune::App<crate::App> {
    app.on_window(on_window)
}

#[cfg(any(all(target_os = "macos", not(feature = "hot")), test))]
fn document(source: &str, dark: bool) -> String {
    let source = themed(source, dark);
    let escaped = source
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; \
         font-src data:; frame-src about:; connect-src 'none'; form-action 'none'; base-uri 'none'\">\
         <style>html,body,iframe{{margin:0;width:100%;height:100%;border:0;display:block;overflow:hidden}}</style>\
         </head><body><iframe title=\"Captured report\" sandbox=\"allow-scripts\" srcdoc=\"{escaped}\"></iframe></body></html>"
    )
}

#[cfg(any(all(target_os = "macos", not(feature = "hot")), test))]
fn themed(source: &str, dark: bool) -> String {
    let Some(head) = source.to_ascii_lowercase().find("</head>") else {
        return source.to_string();
    };
    let (scheme, bg, surface, ink, muted, line, accent) = if dark {
        (
            "dark", "#141414", "#1c1c1c", "#eeeeee", "#a0a0a0", "#383838", "#83afe8",
        )
    } else {
        (
            "light", "#f5f5f5", "#ffffff", "#202020", "#666666", "#dddddd", "#1a4785",
        )
    };
    let style = format!(
        "<style>html:root{{color-scheme:{scheme};--flow-bg:{bg};--flow-surface:{surface};--flow-ink:{ink};--flow-ink-2:{muted};--flow-muted:{muted};--flow-hairline:{line};--flow-line:{line};--flow-accent:{accent}}}</style>"
    );
    format!("{}{}{}", &source[..head], style, &source[head..])
}

#[cfg(test)]
mod tests {
    use crate::html_preview::{document, themed};

    #[test]
    fn the_theme_bridge_preserves_report_markup_and_tracks_appearance() {
        let source = "<html><HEAD><title>Report</title></HEAD><body>Evidence</body></html>";
        assert!(themed(source, true).contains("color-scheme:dark"));
        assert!(themed(source, false).contains("color-scheme:light"));
        assert!(themed(source, true).contains("<body>Evidence</body>"));
        assert_eq!(themed("<h1>Fragment</h1>", true), "<h1>Fragment</h1>");
    }

    #[test]
    fn a_report_cannot_escape_its_opaque_frame_or_enable_network_access() {
        let source = r#"\"><script>fetch('https://example.com')</script><iframe src=\"file:///etc/passwd\">&"#;
        let page = document(source, false);
        assert_eq!(page.matches("<iframe").count(), 1);
        assert!(!page.contains("<script>"));
        assert!(page.contains("sandbox=\"allow-scripts\""));
        assert!(!page.contains("allow-same-origin"));
        assert!(page.contains("connect-src 'none'"));
        assert!(page.contains("default-src 'none'"));
        assert!(page.contains("frame-src about:"));
        assert!(page.contains("&lt;script&gt;"));
        assert!(page.contains("&amp;"));
    }
}
