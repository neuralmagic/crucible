//! A pod's evidence over HTTP, the engine side (RFC-0004:C-RUN-EVIDENCE): a run pod uploads its
//! session log, captured files, git memory, and otel log to the controller as the run's own
//! evidence, a scope turn's pod uploads its pack and transcript, and a rerun downloads its
//! parent's evidence into a directory laid out like a state directory.
//!
//! Uploads are best-effort and never fail the pod: a failed upload is logged, a run whose session
//! did not upload leaves [`crucible_contract::RUN_SESSION_UNDELIVERED`] so its wrapper prints the
//! session for the controller to scrape from the pod log, and a turn's manifest marks the artifact
//! undelivered.

use crate::controller::{RunEndpoint, non_empty_env};
use crate::paths::Paths;
use crate::plan::rerun::GIT_MEMORY_DIR;
use crucible_contract::ArtifactKind;
use crucible_contract::artifact::{gzip, tar_gz_dir, untar_gz};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The waits between attempts at an upload that failed transiently: a connection error, a timeout,
/// 408, 429, or a 5xx. About three minutes in all, so a router or controller restart does not
/// lose a finished run's evidence.
const RETRY_WAITS: [Duration; 8] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(32),
    Duration::from_secs(60),
    Duration::from_secs(60),
];

/// Per-request timeout. A session log is up to 128 MiB, so this is generous.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// The human credential a person's `crucible plan run --rerun-of <url>` presents when it holds no
/// run token.
const HUMAN_TOKEN_ENV: &str = "CONTROLLER_API_TOKEN";

/// What a pod uploads evidence for.
enum Target {
    Run(String),
}

/// Where a pod uploads its evidence: the controller, what the evidence belongs to, and the pod's
/// token.
pub struct Upload {
    base: String,
    target: Target,
    token: String,
    waits: &'static [Duration],
}

impl Upload {
    /// A run pod's upload, present only when the controller injected its URL, the pod token, and
    /// the run's id. Anything less is a pod with nowhere to upload to.
    fn run_from_env() -> Option<Self> {
        let ep = RunEndpoint::from_env()?;
        Some(Upload {
            base: ep.base().to_string(),
            target: Target::Run(ep.run().to_string()),
            token: ep.token().to_string(),
            waits: &RETRY_WAITS,
        })
    }

    fn url(&self, kind: ArtifactKind) -> String {
        let (collection, id) = match &self.target {
            Target::Run(run) => ("runs", run),
        };
        format!(
            "{}/api/evidence/{collection}/{}/{}",
            self.base,
            crucible_contract::artifact::path_segment(id),
            kind.as_str()
        )
    }
}

/// Upload the finished run's evidence when the pod carries a controller and a run token: the
/// captured files, the git memory, and the otel log when the run produced them, and the session
/// log last, since the controller completes the run off it. A pod that carries the controller
/// and not the rest uploads nothing and marks its session undelivered.
pub fn deliver_run_evidence(p: &Paths) {
    let delivered = match Upload::run_from_env() {
        Some(upload) => {
            deliver_dir(&upload, ArtifactKind::RunFiles, &p.state.join("files"));
            deliver_dir(
                &upload,
                ArtifactKind::RunCommits,
                &p.state.join(GIT_MEMORY_DIR),
            );
            let otel = p.state.join("otel.jsonl");
            if otel.exists() {
                deliver_file(&upload, ArtifactKind::OtelLog, &otel);
            }
            deliver_file(&upload, ArtifactKind::RunSession, &p.session_log)
        }
        None if non_empty_env(crucible_contract::ENV_CONTROLLER_URL).is_some() => {
            eprintln!(
                "[crucible] the pod names a controller and carries no run token or run name; \
                 the run's evidence is not uploaded"
            );
            false
        }
        None => return,
    };
    if let Err(e) = mark_session(&p.state, delivered) {
        eprintln!(
            "[crucible] marking the session in {} failed: {e}",
            p.state.display()
        );
    }
}

/// Leave [`crucible_contract::RUN_SESSION_UNDELIVERED`] in `state` when the session did not
/// upload, and clear one an earlier start left when it did.
fn mark_session(state: &Path, delivered: bool) -> std::io::Result<()> {
    let marker = state.join(crucible_contract::RUN_SESSION_UNDELIVERED);
    if !delivered {
        return std::fs::write(&marker, b"");
    }
    match std::fs::remove_file(&marker) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Upload a state directory as one gzipped tar. A run that produced none uploads nothing.
fn deliver_dir(upload: &Upload, kind: ArtifactKind, dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    match tar_gz_dir(dir) {
        Ok(gz) => {
            send(upload, kind, &gz);
        }
        Err(e) => eprintln!("[crucible] packing {} as {kind} failed: {e}", dir.display()),
    }
}

/// Upload one file gzipped. Whether the controller stored it.
fn deliver_file(upload: &Upload, kind: ArtifactKind, path: &Path) -> bool {
    match std::fs::read(path).and_then(|raw| gzip(&raw)) {
        Ok(gz) => send(upload, kind, &gz),
        Err(e) => {
            eprintln!(
                "[crucible] reading {} as {kind} failed: {e}",
                path.display()
            );
            false
        }
    }
}

fn transient(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// PUT one artifact, retrying transient failures over the upload's waits. Returns whether it was
/// stored.
fn send(upload: &Upload, kind: ArtifactKind, gz: &[u8]) -> bool {
    let waits = upload.waits;
    let client = match reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[crucible] building the evidence client failed: {e}");
            return false;
        }
    };
    let url = upload.url(kind);
    let bytes = gz.len();
    let attempts = waits.len() + 1;
    for attempt in 1..=attempts {
        let resp = client
            .put(&url)
            .bearer_auth(&upload.token)
            .header(reqwest::header::CONTENT_TYPE, "application/gzip")
            .body(gz.to_vec())
            .send();
        match resp {
            Ok(r) if r.status().is_success() => {
                eprintln!("[crucible] uploaded {kind} ({bytes} gzipped bytes)");
                return true;
            }
            Ok(r) if r.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE => {
                eprintln!(
                    "[crucible] the controller refused {kind} as oversize: {}",
                    first_line(&r.text().unwrap_or_default())
                );
                return false;
            }
            Ok(r) if !transient(r.status()) => {
                eprintln!(
                    "[crucible] the controller refused {kind}: HTTP {}: {}",
                    r.status(),
                    first_line(&r.text().unwrap_or_default())
                );
                return false;
            }
            Ok(r) => eprintln!(
                "[crucible] uploading {kind}, attempt {attempt}/{attempts}: HTTP {}: {}",
                r.status(),
                first_line(&r.text().unwrap_or_default())
            ),
            Err(e) => eprintln!("[crucible] uploading {kind}, attempt {attempt}/{attempts}: {e}"),
        }
        if let Some(wait) = waits.get(attempt - 1) {
            std::thread::sleep(*wait);
        }
    }
    eprintln!("[crucible] gave up uploading {kind} after {attempts} attempts");
    false
}

/// The first non-blank line of an error body, at most 200 characters: a router's HTML error page
/// is not worth a pod log screenful.
fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("building the evidence client: {0}")]
    Client(reqwest::Error),
    #[error("fetching {url}: {source}")]
    Request { url: String, source: reqwest::Error },
    #[error("fetching {url}: HTTP {status}: {body}")]
    Status {
        url: String,
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("writing the parent's {what} under {}: {source}", .dir.display())]
    Write {
        what: &'static str,
        dir: PathBuf,
        source: std::io::Error,
    },
}

/// Download the evidence of the run at `parent` (`<controller>/api/evidence/runs/<id>`) into `dest`, laid
/// out like that run's state directory: `session.jsonl`, `files/`, and `git-memory/`. Evidence
/// the controller does not hold is left absent, for the rerun's own read of the parent to name.
/// The bearer is the run token when this process holds one, else a person's controller token.
pub fn fetch_parent(parent: &url::Url, dest: &Path) -> Result<(), FetchError> {
    let token =
        non_empty_env(crucible_contract::ENV_POD_TOKEN).or_else(|| non_empty_env(HUMAN_TOKEN_ENV));
    let client = reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(FetchError::Client)?;
    let write = |what: &'static str| {
        move |source| FetchError::Write {
            what,
            dir: dest.to_path_buf(),
            source,
        }
    };
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(write("evidence"))?;
    }
    std::fs::create_dir_all(dest).map_err(write("evidence"))?;
    let base = parent.as_str().trim_end_matches('/');
    for kind in [
        ArtifactKind::RunSession,
        ArtifactKind::RunFiles,
        ArtifactKind::RunCommits,
    ] {
        let url = format!("{base}/{}", kind.as_str());
        let mut req = client.get(&url);
        if let Some(token) = &token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().map_err(|source| FetchError::Request {
            url: url.clone(),
            source,
        })?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            continue;
        }
        if !resp.status().is_success() {
            return Err(FetchError::Status {
                url,
                status: resp.status(),
                body: resp.text().unwrap_or_default().trim().to_string(),
            });
        }
        let gz = resp
            .bytes()
            .map_err(|source| FetchError::Request { url, source })?;
        match kind {
            ArtifactKind::RunSession => {
                crucible_contract::artifact::gunzip(&gz)
                    .and_then(|raw| std::fs::write(dest.join("session.jsonl"), raw))
                    .map_err(write("session log"))?;
            }
            ArtifactKind::RunFiles => {
                untar_gz(&gz, &dest.join("files")).map_err(write("captured files"))?
            }
            _ => untar_gz(&gz, &dest.join(GIT_MEMORY_DIR)).map_err(write("git memory"))?,
        }
    }
    Ok(())
}
