//! Extraction and budgeting of files from a finished Job's `results` directory via Podman's
//! `/libpod/containers/{id}/archive` tar endpoint, producing the exact `workload_results` JSON
//! shape expected by `crucible-kueue-client`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Component, Path};

pub const MAX_RESULTS_FILES: usize = 4096;

/// Extracted archive outcome before applying caller selection (`paths` / `all` / `max_bytes`).
#[derive(Debug)]
pub enum ExtractedResults {
    Collected {
        files: Vec<(String, Vec<u8>)>,
    },
    Withheld {
        files: Vec<(String, u64)>,
        note: String,
    },
    Failed {
        error: String,
    },
}

pub fn extract_tar_results(
    tar_bytes: &[u8],
    results_dir: &str,
    max_total_bytes: u64,
) -> ExtractedResults {
    let strip_prefix = Path::new(results_dir)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let mut archive = tar::Archive::new(tar_bytes);
    let entries = match archive.entries() {
        Ok(e) => e,
        Err(e) => {
            return ExtractedResults::Failed {
                error: format!("invalid results archive: {e}"),
            };
        }
    };

    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut withheld_list: Vec<(String, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut withheld_reason: Option<String> = None;

    for entry_res in entries {
        let mut entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                return ExtractedResults::Failed {
                    error: format!("reading archive entry: {e}"),
                };
            }
        };
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let Ok(raw_path) = entry.path() else {
            continue;
        };
        let Some(clean) = normalize_entry_path(&raw_path, strip_prefix) else {
            continue;
        };
        let size = entry.header().size().unwrap_or(0);
        total_bytes = total_bytes.saturating_add(size);

        if withheld_reason.is_none() {
            if files.len() >= MAX_RESULTS_FILES {
                withheld_reason = Some(format!(
                    "results directory holds more than {MAX_RESULTS_FILES} files"
                ));
                withheld_list = files
                    .drain(..)
                    .map(|(p, b)| (p, u64::try_from(b.len()).unwrap_or(0)))
                    .collect();
            } else if total_bytes > max_total_bytes {
                withheld_reason = Some(format!(
                    "results files total {total_bytes} bytes, exceeding limit {max_total_bytes}"
                ));
                withheld_list = files
                    .drain(..)
                    .map(|(p, b)| (p, u64::try_from(b.len()).unwrap_or(0)))
                    .collect();
            }
        }

        if withheld_reason.is_some() {
            if withheld_list.len() < MAX_RESULTS_FILES {
                withheld_list.push((clean, size));
            }
            continue;
        }

        let mut buf = Vec::with_capacity(usize::try_from(size).unwrap_or(0).min(1024 * 1024));
        if let Err(e) = entry.read_to_end(&mut buf) {
            return ExtractedResults::Failed {
                error: format!("reading file {clean}: {e}"),
            };
        }
        files.push((clean, buf));
    }

    match withheld_reason {
        Some(note) => {
            withheld_list.sort_by(|a, b| a.0.cmp(&b.0));
            ExtractedResults::Withheld {
                files: withheld_list,
                note,
            }
        }
        None => {
            files.sort_by(|a, b| a.0.cmp(&b.0));
            ExtractedResults::Collected { files }
        }
    }
}

fn normalize_entry_path(raw: &Path, strip_prefix: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in raw.components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if !strip_prefix.is_empty() && parts.first().map(String::as_str) == Some(strip_prefix) {
        parts.remove(0);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

pub fn format_collected(
    pod_name: &str,
    files: &[(String, Vec<u8>)],
    wanted: Option<&[String]>,
    include_all: bool,
    max_bytes: u64,
) -> Value {
    let file_index: Vec<Value> = files
        .iter()
        .map(|(path, data)| json!({"path": path, "bytes": data.len()}))
        .collect();

    if !include_all && wanted.is_none_or(<[String]>::is_empty) {
        return json!({
            "pod": pod_name,
            "state": "collected",
            "files": file_index,
            "unread": [],
            "truncated": false,
        });
    }

    let mut contents = Vec::new();
    let mut omitted = Vec::new();
    let mut missing = Vec::new();
    let mut used: u64 = 0;

    let selected: Vec<&(String, Vec<u8>)> = if include_all {
        files.iter().collect()
    } else {
        let mut list = Vec::new();
        for w in wanted.unwrap_or(&[]) {
            match files.iter().find(|(p, _)| p == w) {
                Some(entry) => list.push(entry),
                None => missing.push(w.clone()),
            }
        }
        list
    };

    for (path, data) in selected {
        let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if used.saturating_add(len) > max_bytes {
            omitted.push(path.clone());
            continue;
        }
        used = used.saturating_add(len);
        let item = match std::str::from_utf8(data) {
            Ok(text) => json!({"path": path, "bytes": data.len(), "text": text}),
            Err(_) => json!({"path": path, "bytes": data.len(), "base64": STANDARD.encode(data)}),
        };
        contents.push(item);
    }

    let mut body = json!({
        "pod": pod_name,
        "state": "collected",
        "files": file_index,
        "contents": contents,
        "unread": [],
        "truncated": !omitted.is_empty(),
    });
    if !omitted.is_empty() {
        body["omitted"] = json!(omitted);
    }
    if !missing.is_empty() {
        body["missing"] = json!(missing);
    }
    body
}

#[cfg(test)]
mod tests {
    use crate::results::*;

    fn make_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, *path, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn tar_results_strip_root_prefix_and_encode_utf8_and_binary() {
        let tar = make_tar(&[
            ("results/metrics.json", br#"{"loss":0.1}"#),
            ("results/sub/bin.dat", &[0xff, 0x00, 0xfe]),
        ]);
        let ExtractedResults::Collected { files } = extract_tar_results(&tar, "/results", 1024)
        else {
            panic!("expected collected");
        };
        let reply = format_collected("p1", &files, None, true, 1024);
        assert_eq!(reply["state"], "collected");
        assert_eq!(reply["truncated"], false);
        assert_eq!(reply["contents"][0]["path"], "metrics.json");
        assert_eq!(reply["contents"][0]["text"], r#"{"loss":0.1}"#);
        assert_eq!(reply["contents"][1]["path"], "sub/bin.dat");
        assert!(reply["contents"][1]["base64"].is_string());
    }

    #[test]
    fn oversized_results_archive_is_withheld_rather_than_collected() {
        let tar = make_tar(&[("results/big.txt", b"0123456789abcdef")]);
        let res = extract_tar_results(&tar, "/results", 8);
        assert!(matches!(res, ExtractedResults::Withheld { .. }));
    }
}
