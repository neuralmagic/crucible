//! Generates `$OUT_DIR/python-sdk-api.md` from `crucible-kueue-py/python/crucible_kueue/__init__.py`
//! so the SEP-2640 Python SDK reference stays in sync with the shipped Python bindings.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

fn main() {
    let rev = source_rev();
    println!(
        "cargo:rustc-env=CRUCIBLE_GIT_SHA={}",
        rev.chars().take(12).collect::<String>()
    );
    println!("cargo:rerun-if-env-changed=CRUCIBLE_GIT_SHA");
    println!("cargo:rerun-if-changed=../.git/HEAD");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let src_path = manifest_dir.join("../crucible-kueue-py/python/crucible_kueue/__init__.py");
    println!("cargo:rerun-if-changed={}", src_path.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    let out_path = out_dir.join("python-sdk-api.md");

    let source = match fs::read_to_string(&src_path) {
        Ok(s) => s,
        Err(_) => {
            let _ = fs::write(&out_path, "");
            return;
        }
    };

    let environments = env::var_os("CARGO_FEATURE_ENVIRONMENTS").is_some();
    let generated = render_reference(&source, environments);
    if let Err(err) = fs::write(&out_path, generated) {
        panic!("writing {}: {err}", out_path.display());
    }
}

fn source_rev() -> String {
    if let Ok(sha) = env::var("CRUCIBLE_GIT_SHA") {
        let sha = sha.trim();
        if !sha.is_empty() {
            return sha.to_string();
        }
    }
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|sha| sha.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn render_reference(source: &str, environments: bool) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = String::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if let Some(rest) = line.strip_prefix("class ") {
            let class_name = rest
                .split(['(', ':'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let header = rest.trim_end_matches(':').trim().to_string();
            let is_tools = class_name == "_Tools";
            let is_public = !class_name.starts_with('_');
            i += 1;

            let mut class_doc = String::new();
            if i < lines.len() {
                let (doc, next_i) = parse_docstring(&lines, i, 4);
                class_doc = doc;
                i = next_i;
            }

            let mut methods: Vec<(String, String)> = Vec::new();
            while i < lines.len() {
                let cur = lines[i];
                if !cur.is_empty() && !cur.starts_with(' ') {
                    break;
                }
                let trimmed = cur.trim_start();
                let indent = cur.len() - trimmed.len();
                if indent == 4 && (trimmed.starts_with("def ") || trimmed.starts_with("async def "))
                {
                    let (sig, after_sig) = parse_signature(&lines, i);
                    i = after_sig;
                    let method_name = sig
                        .trim_start_matches("async ")
                        .trim_start_matches("def ")
                        .split('(')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let (doc, after_doc) = parse_docstring(&lines, i, 8);
                    i = after_doc;
                    let public = !method_name.starts_with('_') || method_name == "__init__";
                    if public && (environments || !method_name.starts_with("environment_")) {
                        methods.push((sig, doc));
                    }
                } else {
                    i += 1;
                }
            }

            if is_public || is_tools {
                let title = if is_tools {
                    "Shared MCP tool methods (`AsyncClient` and `Client`)".to_string()
                } else {
                    format!("`class {header}`")
                };
                let _ = writeln!(out, "### {title}\n");
                if !class_doc.is_empty() {
                    let _ = writeln!(out, "{class_doc}\n");
                }
                for (sig, doc) in methods {
                    let _ = writeln!(out, "- `{sig}`");
                    if !doc.is_empty() {
                        let first_para = doc.split("\n\n").next().unwrap_or(&doc);
                        let compact = first_para
                            .lines()
                            .map(str::trim)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let _ = writeln!(out, "  {compact}");
                    }
                }
                let _ = writeln!(out);
            }
        } else {
            i += 1;
        }
    }

    out
}

fn parse_signature(lines: &[&str], start: usize) -> (String, usize) {
    let mut parts = Vec::new();
    let mut i = start;
    while i < lines.len() {
        let part = lines[i].trim();
        parts.push(part);
        i += 1;
        if part.ends_with(':') {
            break;
        }
    }
    let joined = parts
        .join(" ")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(", )", ")")
        .trim_end_matches(':')
        .to_string();
    (joined, i)
}

fn parse_docstring(lines: &[&str], start: usize, expected_indent: usize) -> (String, usize) {
    if start >= lines.len() {
        return (String::new(), start);
    }
    let line = lines[start];
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if indent < expected_indent || !trimmed.starts_with("\"\"\"") {
        return (String::new(), start);
    }
    let after_open = &trimmed[3..];
    if let Some(end) = after_open.find("\"\"\"") {
        return (after_open[..end].trim().to_string(), start + 1);
    }
    let mut doc_lines = Vec::new();
    if !after_open.trim().is_empty() {
        doc_lines.push(after_open.trim().to_string());
    }
    let mut i = start + 1;
    while i < lines.len() {
        let cur = lines[i];
        if let Some(pos) = cur.find("\"\"\"") {
            let before = cur[..pos].trim();
            if !before.is_empty() {
                doc_lines.push(before.to_string());
            }
            return (doc_lines.join("\n"), i + 1);
        }
        doc_lines.push(cur.trim().to_string());
        i += 1;
    }
    (doc_lines.join("\n"), i)
}
