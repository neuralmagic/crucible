use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::harness::{TurnArtifacts, backend};
use crate::args::Paths;
use crate::knobs::Harness;
use crate::openshell::grpc::Gateway;
use crate::openshell::run::error::OpenshellCliError;
use crate::openshell::run::transfer::run_os;
use crate::openshell::sandbox;
use anyhow::{Context, Result};
use crucible::harness::TranscriptLocator;
use crucible_harness::redact::Redactor;
use tokio::fs;
use tokio_util::sync::CancellationToken;

/// Pull the agent's transcript back once, graft tool spans + (opt-in) content logs onto the turn
/// span, and (for a backfill harness) fold the transcript's events + cost onto the turn.
/// Best-effort for claude (telemetry must never wedge the turn); loud for a backfill harness,
/// whose transcript is the turn's ONLY source of result + cost: a fetch failure emits
/// [`AgentEvent::Error`] rather than letting the turn pass as a silent $0 success. Returns the
/// turn's (possibly raised) cost. Spans and content logs carry nothing `redactor` holds.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn graft_turn_telemetry(
    harness: Harness,
    gen_ai_system: &'static str,
    gw: &Gateway,
    name: &str,
    cancel: &CancellationToken,
    redactor: &Redactor,
    cost: &mut crate::agent::turn::TurnCost,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    let fetched = tokio::time::timeout(
        harness.spec().transcript_fetch_timeout,
        fetch_transcript(harness, gw, name, cancel),
    )
    .await;
    let Ok(Some(bytes)) = fetched else {
        if harness.spec().backfill_required {
            let ev = AgentEvent::Error {
                error_type: "transcript".into(),
                message: "transcript fetch failed — the turn's result and cost are unavailable"
                    .into(),
            };
            let ev = redactor.event(&ev);
            sink("", RawStream::Stderr, Some(&ev));
        }
        return;
    };

    let export = crate::agent::engine::TurnExport::resolve();
    // One infallible parse over the in-memory transcript feeds span export and (backfill
    // harnesses) the turn's result; skip it when nothing consumes it.
    let artifacts = if export.spans() || harness.spec().backfill_required {
        backend(harness).parse_transcript(&bytes)
    } else {
        TurnArtifacts::default()
    };
    if export.emits_anything() {
        let span = tracing::Span::current();
        let mask = |s: &str| redactor.text(s).into_owned();
        if export.spans() {
            let tool_calls: Vec<_> = artifacts
                .tool_calls
                .iter()
                .cloned()
                .map(|call| call.masked(mask))
                .collect();
            crate::agent::engine::synthesize_tool_spans(
                &span,
                &tool_calls,
                std::time::SystemTime::now(),
            );
        }
        if export.content() {
            // Content logs come from the harness's own transcript reader (claude maps its jsonl;
            // hermes: Phase B), off the same in-memory bytes, no re-read.
            let records: Vec<_> = backend(harness)
                .content_records(&bytes)
                .into_iter()
                .map(|record| record.masked(mask))
                .collect();
            crate::agent::engine::emit_conversation_logs(&span, &records, gen_ai_system);
        }
    }

    if harness.spec().backfill_required {
        for ev in &artifacts.events {
            cost.observe(ev);
            let ev = redactor.event(ev);
            sink("", RawStream::Stdout, Some(&ev));
        }
        if let Some(c) = artifacts.cost_usd {
            cost.report(c);
        }
    }
}

const PRIVATE_SESSION_DIR: &str = "agent-session-private";

fn private_session_paths(
    p: &Paths,
    session: &crate::agent::agent_session::SessionTurn,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = p.state.join(PRIVATE_SESSION_DIR).join(&session.provider_id);
    (root.join("locator"), root.join("transcript.jsonl"))
}

fn valid_private_remote(
    harness: Harness,
    remote: &str,
    session: &crate::agent::agent_session::SessionTurn,
) -> bool {
    let path = std::path::Path::new(remote);
    harness
        .spec()
        .transcript
        .jsonl_tree()
        .is_some_and(|(root, _)| remote.starts_with(&format!("{root}/")))
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                crate::agent::harness::backend(harness).is_session_transcript(name, session)
            })
        && !remote.contains("..")
        && path.is_absolute()
}

/// Restore one harness transcript into a new sandbox at the exact private path where the
/// previous sandbox wrote it. The locator is validated against the pinned config root and opaque
/// session UUID before it is used as an upload target.
pub(crate) async fn restore_private_session(
    p: &Paths,
    harness: Harness,
    session: &crate::agent::agent_session::SessionTurn,
    gw: &Gateway,
    name: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let (locator_path, transcript_path) = private_session_paths(p, session);
    let remote = fs::read_to_string(&locator_path)
        .await
        .with_context(|| format!("reading private session locator {}", locator_path.display()))?;
    let remote = remote.trim();
    if !valid_private_remote(harness, remote, session) {
        return Err(OpenshellCliError::LocatorOutsideConfigDir {
            harness: harness.spec().name,
            locator: remote.to_string(),
            session: session.provider_id.clone(),
        }
        .into());
    }
    let parent = std::path::Path::new(remote)
        .parent()
        .context("private session locator has no parent")?
        .to_string_lossy()
        .to_string();
    gw.exec(
        name,
        &["mkdir".to_string(), "-p".to_string(), parent],
        cancel,
        |_| {},
    )
    .await
    .context("creating the private session directory")?;
    run_os(
        &sandbox::file_upload_args(name, &transcript_path.to_string_lossy(), remote),
        "private session restore",
        cancel,
    )
    .await
}

/// What a saved transcript holds where the sandbox printed a reserved credential marker.
const CREDENTIAL_MARKER_REDACTED: &str = "[credential placeholder]";

/// `transcript` with the gateway's reserved credential markers taken out. The egress proxy
/// refuses a request body that carries one it cannot resolve, and the next turn's sandbox is
/// issued different ones.
fn without_credential_markers(transcript: Vec<u8>) -> Vec<u8> {
    match String::from_utf8(transcript) {
        Ok(text) => text
            .replace(
                openshell_core::secrets::PLACEHOLDER_PREFIX_PUBLIC,
                CREDENTIAL_MARKER_REDACTED,
            )
            .replace(
                openshell_core::secrets::PROVIDER_ALIAS_MARKER_PUBLIC,
                CREDENTIAL_MARKER_REDACTED,
            )
            .into_bytes(),
        Err(not_text) => not_text.into_bytes(),
    }
}

/// Persist the updated harness transcript outside the disposable sandbox. This is deliberately a
/// private engine file, mode 0600, and is never part of the public session-event/publish contract.
pub(crate) async fn persist_private_session(
    p: &Paths,
    harness: Harness,
    session: &crate::agent::agent_session::SessionTurn,
    gw: &Gateway,
    name: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let (root, glob) = harness
        .spec()
        .transcript
        .jsonl_tree()
        .context("the harness keeps no jsonl transcript tree to resume from")?;
    let remote = newest_transcript_path(gw, name, root, glob, cancel)
        .await
        .context("the turn produced no resumable private transcript")?;
    if !valid_private_remote(harness, &remote, session) {
        return Err(OpenshellCliError::TranscriptSessionMismatch {
            harness: harness.spec().name,
            transcript: remote,
            session: session.provider_id.clone(),
        }
        .into());
    }

    let scratch = tempfile::tempdir().context("creating private session download scratch")?;
    run_os(
        &sandbox::download_args(name, &remote, &scratch.path().to_string_lossy()),
        "private session save",
        cancel,
    )
    .await?;
    let downloaded = newest_jsonl(scratch.path())
        .await
        .context("private session download contained no transcript")?;
    let bytes = without_credential_markers(
        fs::read(&downloaded)
            .await
            .context("reading downloaded private session transcript")?,
    );

    let (locator_path, transcript_path) = private_session_paths(p, session);
    let root = locator_path
        .parent()
        .context("private session destination has no parent")?;
    fs::create_dir_all(root)
        .await
        .with_context(|| format!("creating private session directory {}", root.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).await?;
    }
    let locator_tmp = root.join(".locator.tmp");
    let transcript_tmp = root.join(".transcript.tmp");
    fs::write(&locator_tmp, remote.as_bytes()).await?;
    fs::write(&transcript_tmp, bytes).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locator_tmp, std::fs::Permissions::from_mode(0o600)).await?;
        fs::set_permissions(&transcript_tmp, std::fs::Permissions::from_mode(0o600)).await?;
    }
    fs::rename(&locator_tmp, &locator_path).await?;
    fs::rename(&transcript_tmp, &transcript_path).await?;
    Ok(())
}

/// Locate the harness's transcript IN the sandbox, download just that one file (not a whole
/// directory, whose size is unbounded), and read it into memory ONCE (async, a long session's
/// jsonl runs to a few MB, a backfill db likewise). Returns the raw bytes; `None` on any failure.
/// The bytes are harness-neutral: claude's UTF-8 jsonl and hermes's binary `state.db` both ride
/// back as bytes, each harness's parse decoding its own format.
async fn fetch_transcript(
    harness: Harness,
    gw: &Gateway,
    name: &str,
    cancel: &CancellationToken,
) -> Option<Vec<u8>> {
    let locator = harness.spec().transcript;
    let remote = match &locator {
        TranscriptLocator::NewestJsonl { sandbox_root, glob } => {
            newest_transcript_path(gw, name, sandbox_root, glob, cancel).await?
        }
        TranscriptLocator::File { sandbox_path } => (*sandbox_path).to_string(),
    };
    let scratch = tempfile::tempdir().ok()?;
    run_os(
        &sandbox::download_args(name, &remote, &scratch.path().to_string_lossy()),
        "transcript download",
        cancel,
    )
    .await
    .ok()?;
    // The CLI may land the file at the local path itself or inside it as a dir entry; find it
    // either way.
    let local = match &locator {
        TranscriptLocator::NewestJsonl { .. } => newest_jsonl(scratch.path()).await?,
        TranscriptLocator::File { .. } => {
            let base = std::path::Path::new(&remote).file_name()?;
            let candidate = scratch.path().join(base);
            candidate.exists().then_some(candidate)?
        }
    };
    fs::read(&local).await.ok()
}

/// The sandbox-side path of the newest session transcript (claude writes one per session under
/// `projects/<slug>/`, codex one per session under `sessions/YYYY/MM/DD/`), or `None` when there
/// is none. `glob` is the harness's path shape below `sandbox_root` (see [`TranscriptLocator`]).
/// The returned path is sanity-checked to sit under the pinned config dir before anything
/// downloads it.
pub(crate) async fn newest_transcript_path(
    gw: &Gateway,
    name: &str,
    sandbox_root: &str,
    glob: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    let script = newest_jsonl_script(sandbox_root, glob);
    let command = vec!["bash".to_string(), "-lc".to_string(), script];
    let mut found: Option<String> = None;
    gw.exec(name, &command, cancel, |line| {
        let t = line.trim();
        if found.is_none() && !t.is_empty() {
            found = Some(t.to_string());
        }
    })
    .await
    .ok()?;
    found.filter(|p| p.starts_with(sandbox_root) && p.ends_with(".jsonl") && !p.contains(".."))
}

/// The in-sandbox shell that names the newest transcript, newest-mtime first.
fn newest_jsonl_script(sandbox_root: &str, glob: &str) -> String {
    format!("ls -1t {sandbox_root}/{glob} 2>/dev/null | head -n 1")
}

/// The `*.jsonl` under `root` (recursively) with the newest mtime, the transcript of the session
/// that just ran. A fresh sandbox per turn means one file, but newest-wins is robust to residue;
/// `max_by_key` keeps the last on an mtime tie, so stale copies never shadow a fresh one.
async fn newest_jsonl(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut dated: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    for path in jsonl_files_under(root).await {
        dated.push((mtime_or_epoch(&path).await, path));
    }
    // Last-on-tie: a stale copy never shadows a fresh one written in the same mtime granularity.
    dated.into_iter().max_by_key(|(t, _)| *t).map(|(_, p)| p)
}

/// Every `*.jsonl` under `root`, depth-first; a dir that can't be read is skipped, not fatal. The
/// stack (not recursion) keeps this a flat async fn, no boxed futures for the self-call.
async fn jsonl_files_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(mut entries) = fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            match entry.file_type().await {
                Ok(ft) if ft.is_dir() => stack.push(path),
                Ok(_) if path.extension().is_some_and(|e| e == "jsonl") => files.push(path),
                _ => {}
            }
        }
    }
    files
}

/// A path's mtime, or the epoch when it can't be read (an unreadable file sorts oldest).
async fn mtime_or_epoch(path: &std::path::Path) -> std::time::SystemTime {
    fs::metadata(path)
        .await
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use crate::openshell::run::transcript::*;

    /// The locator's glob reaches each harness's transcript at its real depth: claude one segment
    /// below the projects root, codex three below the sessions root.
    #[test]
    fn the_newest_jsonl_script_matches_each_harness_tree() {
        for harness in [Harness::Claude, Harness::Codex] {
            let (sandbox_root, glob) = harness
                .spec()
                .transcript
                .jsonl_tree()
                .unwrap_or_else(|| panic!("{harness:?} reads a jsonl tree"));
            let script = newest_jsonl_script(sandbox_root, glob);
            assert!(script.starts_with("ls -1t "), "{script}");
            assert!(script.ends_with(" 2>/dev/null | head -n 1"), "{script}");
            let pattern = script
                .trim_start_matches("ls -1t ")
                .trim_end_matches(" 2>/dev/null | head -n 1");
            assert_eq!(pattern, format!("{sandbox_root}/{glob}"));
        }
        assert_eq!(
            newest_jsonl_script("/sandbox/.claude/projects", "*/*.jsonl"),
            "ls -1t /sandbox/.claude/projects/*/*.jsonl 2>/dev/null | head -n 1"
        );
        assert_eq!(
            newest_jsonl_script("/sandbox/.codex/sessions", "*/*/*/rollout-*.jsonl"),
            "ls -1t /sandbox/.codex/sessions/*/*/*/rollout-*.jsonl 2>/dev/null | head -n 1"
        );
    }

    #[test]
    fn private_session_locator_is_pinned_to_claude_and_the_opaque_id() {
        let session = crate::agent::agent_session::SessionTurn {
            logical_name: "solver".into(),
            provider_id: "018f47a0-0000-7000-8000-000000000000".into(),
            completed_turns: 1,
        };
        assert!(valid_private_remote(
            Harness::Claude,
            "/sandbox/.claude/projects/-sandbox-work/018f47a0-0000-7000-8000-000000000000.jsonl",
            &session
        ));
        assert!(!valid_private_remote(
            Harness::Claude,
            "/sandbox/.claude/projects/-sandbox-work/other.jsonl",
            &session
        ));
        assert!(!valid_private_remote(
            Harness::Claude,
            "/sandbox/.claude/projects/../../etc/018f47a0-0000-7000-8000-000000000000.jsonl",
            &session
        ));
        assert!(!valid_private_remote(
            Harness::Claude,
            "/tmp/018f47a0-0000-7000-8000-000000000000.jsonl",
            &session
        ));
        assert!(!valid_private_remote(
            Harness::Claude,
            "/sandbox/.claude/projects-evil/018f47a0-0000-7000-8000-000000000000.jsonl",
            &session
        ));
    }

    #[test]
    fn a_saved_session_carries_no_reserved_credential_marker() {
        use openshell_core::secrets::{
            PROVIDER_ALIAS_MARKER_PUBLIC, contains_reserved_credential_marker_bytes,
            placeholder_for_env_key_for_revision,
        };
        let placeholder = placeholder_for_env_key_for_revision("ANTHROPIC_API_KEY", 7);
        let line = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({ "role": "toolResult", "content": text })
            )
        };
        let printed = [
            line("PI_MODEL=m"),
            line(&format!("ANTHROPIC_API_KEY={placeholder}\nPI_OFFLINE=1")),
            line(&format!(
                "alias {PROVIDER_ALIAS_MARKER_PUBLIC}abc and {placeholder}"
            )),
        ]
        .concat();
        assert!(contains_reserved_credential_marker_bytes(
            printed.as_bytes()
        ));

        let saved = without_credential_markers(printed.clone().into_bytes());
        assert!(!contains_reserved_credential_marker_bytes(&saved));
        let saved = String::from_utf8(saved).unwrap();
        let lines: Vec<serde_json::Value> = saved
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["content"], "PI_MODEL=m");
        let env = lines[1]["content"].as_str().unwrap();
        assert!(
            env.starts_with("ANTHROPIC_API_KEY=[credential placeholder]"),
            "{env}"
        );
        assert!(env.ends_with("\nPI_OFFLINE=1"), "{env}");

        let clean = line("nothing reserved here").into_bytes();
        assert_eq!(without_credential_markers(clean.clone()), clean);
        let binary = vec![0xff, 0xfe, 0x00, 0x41];
        assert_eq!(without_credential_markers(binary.clone()), binary);
    }

    #[test]
    fn private_session_locator_is_pinned_to_the_turns_harness() {
        let session = crate::agent::agent_session::SessionTurn {
            logical_name: "solver".into(),
            provider_id: "018f47a0-0000-7000-8000-000000000000".into(),
            completed_turns: 1,
        };
        let pi = "/sandbox/.pi/agent/sessions/--sandbox-work--/\
                  2026-11-18T03-30-47-424Z_018f47a0-0000-7000-8000-000000000000.jsonl";
        let claude =
            "/sandbox/.claude/projects/-sandbox-work/018f47a0-0000-7000-8000-000000000000.jsonl";
        assert!(valid_private_remote(Harness::Pi, pi, &session));
        assert!(!valid_private_remote(Harness::Pi, claude, &session));
        assert!(!valid_private_remote(Harness::Claude, pi, &session));
        assert!(!valid_private_remote(
            Harness::Pi,
            "/sandbox/.pi/agent/sessions/--sandbox-work--/2026-11-18T03-30-47-424Z_other.jsonl",
            &session
        ));
        assert!(!valid_private_remote(
            Harness::Pi,
            "/sandbox/.pi/agent/sessions/../../../etc/\
             2026-11-18T03-30-47-424Z_018f47a0-0000-7000-8000-000000000000.jsonl",
            &session
        ));
        for harness in [Harness::Codex, Harness::OpenCode] {
            assert!(!valid_private_remote(harness, pi, &session), "{harness:?}");
            assert!(
                !valid_private_remote(harness, claude, &session),
                "{harness:?}"
            );
        }
    }
}
