//! Interactive terminal bridge for OpenShell sandbox turns.
//!
//! Connects a host terminal multiplexer ([`Multiplexer`]) to an already-provisioned OpenShell
//! sandbox over `openshell sandbox ssh-config` + `ssh -t`. The sandbox's egress policy, providers,
//! workspace transfer, and teardown remain owned by [`crate::openshell::run`].

use crate::agent::sandbox_env::sh_quote;
use anyhow::{Context, Result};
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

pub(crate) const REMOTE_SCRIPT: &str = "/tmp/.crucible-interactive.sh";

pub(crate) const HANDOFF_PROMPT: &str = "The operator exited the interactive session and handed \
    control back to you. Continue from where you left off and write PLAN_TASK_RESULT.json in \
    the workspace root when finished.";

#[derive(Debug, thiserror::Error)]
pub(crate) enum InteractiveError {
    #[error("openshell sandbox ssh-config for {sandbox} failed: {stderr}")]
    SshConfigFailed { sandbox: String, stderr: String },
    #[error("openshell sandbox ssh-config for {sandbox} emitted no Host entry")]
    NoSshHost { sandbox: String },
    #[error("{mux} failed: {detail}")]
    MuxFailed { mux: &'static str, detail: String },
    #[error("interactive session cancelled")]
    Cancelled,
}

/// Terminal multiplexer adapter selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum MultiplexerKind {
    #[default]
    Tmux,
    Rex,
}

/// User-facing `--mux` choice; `Auto` picks `Rex` when running inside Rex (or when `--rex-port`
/// is set) and falls back to open-source `Tmux`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum MuxSelection {
    #[default]
    Auto,
    Tmux,
    Rex,
}

impl MuxSelection {
    pub(crate) fn in_rex_env() -> bool {
        std::env::var_os("REX_BLOCK").is_some_and(|v| !v.is_empty())
            || std::env::var_os("REX_SERVER").is_some_and(|v| !v.is_empty())
    }

    pub(crate) fn resolve_with(
        self,
        in_rex: bool,
        rex_port: Option<u16>,
    ) -> Option<MultiplexerKind> {
        match self {
            Self::Auto => {
                if rex_port.is_some() || in_rex {
                    Some(MultiplexerKind::Rex)
                } else {
                    Some(MultiplexerKind::Tmux)
                }
            }
            Self::Rex => Some(MultiplexerKind::Rex),
            Self::Tmux if rex_port.is_some() => None,
            Self::Tmux => Some(MultiplexerKind::Tmux),
        }
    }
}

impl MultiplexerKind {
    pub(crate) fn adapter(self) -> &'static dyn Multiplexer {
        match self {
            MultiplexerKind::Tmux => &Tmux,
            MultiplexerKind::Rex => &Rex,
        }
    }
}

/// Run-scoped synchronization shared across parallel interactive fan-out lanes.
#[derive(Clone, Debug, Default)]
pub(crate) struct InteractiveState {
    mux_lock: Arc<Mutex<()>>,
    attached: Arc<AtomicBool>,
    attach_done: Arc<Notify>,
    has_graph_pane: Arc<AtomicBool>,
    graph_pane_id: Arc<std::sync::Mutex<Option<String>>>,
    log_pane_id: Arc<std::sync::Mutex<Option<String>>>,
    rex_session_id: Arc<std::sync::Mutex<Option<String>>>,
    graph_refresh_channel: Arc<std::sync::Mutex<Option<String>>>,
    agent_panes: Arc<Mutex<Vec<String>>>,
}

impl InteractiveState {
    pub(crate) fn is_attached(&self) -> bool {
        self.attached.load(Ordering::SeqCst)
    }

    fn signal_graph_refresh(&self) {
        let chan = self
            .graph_refresh_channel
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(chan) = chan {
            let _ = std::process::Command::new("tmux")
                .args(["wait-for", "-S", &chan])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    fn attach_in_background(&self, session: &str) {
        if self
            .attached
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let session = session.to_string();
        let state = self.clone();
        let refresh_state = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(350));
            refresh_state.signal_graph_refresh();
        });
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("tmux");
            cmd.args(["attach-session", "-t", &session])
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            if let Ok(mut child) = cmd.spawn() {
                let _ = child.wait();
            }
            state.attached.store(false, Ordering::SeqCst);
            state.attach_done.notify_waiters();
        });
    }
}

/// Pinned live task-graph pane (plus run-logs split below it) held open for the duration of an
/// interactive playbook run.
pub(crate) struct GraphPane {
    mux: MultiplexerKind,
    session: String,
    frame_path: std::path::PathBuf,
    seq_path: std::path::PathBuf,
    alive_path: std::path::PathBuf,
    graph_pane_id: Option<String>,
    log_pane_id: Option<String>,
    refresh_channel: String,
    seq: std::sync::atomic::AtomicU64,
    state: InteractiveState,
    closed: bool,
}

impl GraphPane {
    pub(crate) fn start(
        mux: MultiplexerKind,
        session: &str,
        state_dir: &Path,
        state: InteractiveState,
        initial_frame: &str,
        rex_port: Option<u16>,
    ) -> Result<Self> {
        std::fs::create_dir_all(state_dir)
            .with_context(|| format!("creating state dir {}", state_dir.display()))?;
        let session = sanitize_mux_target(session);
        let frame_path = state_dir.join("graph.frame");
        let seq_path = state_dir.join("graph.seq");
        let alive_path = state_dir.join("graph.alive");
        let refresh_channel = format!("crucible-graph-{}", uuid::Uuid::now_v7().simple());
        std::fs::write(&alive_path, b"1")
            .with_context(|| format!("writing {}", alive_path.display()))?;
        write_frame_atomic(&frame_path, initial_frame)?;
        std::fs::write(&seq_path, b"1")
            .with_context(|| format!("writing {}", seq_path.display()))?;

        let mut graph_pane_id = None;
        let mut log_pane_id = None;
        match mux {
            MultiplexerKind::Tmux => {
                let script =
                    graph_pane_script(&alive_path, &frame_path, &seq_path, &refresh_channel);
                let log_path = state_dir.join("interactive.log");
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path);
                let existed = std::process::Command::new("tmux")
                    .args(["has-session", "-t", &session])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .context("checking tmux session for graph pane")?
                    .success();
                let mut cmd = std::process::Command::new("tmux");
                if existed {
                    cmd.args([
                        "split-window",
                        "-t",
                        &session,
                        "-b",
                        "-h",
                        "-P",
                        "-F",
                        "#{pane_id}",
                        "sh",
                        "-c",
                        &script,
                    ]);
                } else {
                    cmd.args([
                        "new-session",
                        "-d",
                        "-s",
                        &session,
                        "-n",
                        "crucible",
                        "-P",
                        "-F",
                        "#{pane_id}",
                        "sh",
                        "-c",
                        &script,
                    ]);
                }
                let out = cmd.output().context("starting tmux graph pane")?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&alive_path);
                    return Err(InteractiveError::MuxFailed {
                        mux: "tmux",
                        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    }
                    .into());
                }
                let pane_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
                for opt in [
                    vec!["set-option", "-g", "allow-passthrough", "on"],
                    vec!["set-option", "-t", &session, "pane-border-status", "top"],
                    vec![
                        "set-option",
                        "-t",
                        &session,
                        "pane-border-format",
                        " #{pane_title} ",
                    ],
                ] {
                    let _ = std::process::Command::new("tmux")
                        .args(opt)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                if !pane_id.is_empty() {
                    graph_pane_id = Some(pane_id.clone());
                    let _ = std::process::Command::new("tmux")
                        .args([
                            "set-option",
                            "-p",
                            "-t",
                            &pane_id,
                            "allow-passthrough",
                            "on",
                        ])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    let _ = std::process::Command::new("tmux")
                        .args(["select-pane", "-t", &pane_id, "-T", "task-graph"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    let log_cmd =
                        format!("tail -n 30 -f {}", sh_quote(&log_path.to_string_lossy()));
                    if let Ok(log_out) = std::process::Command::new("tmux")
                        .args([
                            "split-window",
                            "-v",
                            "-t",
                            &pane_id,
                            "-l",
                            "30%",
                            "-P",
                            "-F",
                            "#{pane_id}",
                            "sh",
                            "-c",
                            &log_cmd,
                        ])
                        .output()
                        && log_out.status.success()
                    {
                        let lid = String::from_utf8_lossy(&log_out.stdout).trim().to_string();
                        if !lid.is_empty() {
                            let _ = std::process::Command::new("tmux")
                                .args(["select-pane", "-t", &lid, "-T", "run-logs"])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                            log_pane_id = Some(lid);
                        }
                    }
                }
                state.has_graph_pane.store(true, Ordering::SeqCst);
                if let Ok(mut g) = state.graph_refresh_channel.lock() {
                    *g = Some(refresh_channel.clone());
                }
                let can_attach = std::env::var_os("TMUX").is_none()
                    && std::io::stdin().is_terminal()
                    && std::io::stdout().is_terminal();
                if can_attach {
                    state.attach_in_background(&session);
                }
            }
            MultiplexerKind::Rex => {
                let rex = rex_bin();
                if let Some(port) = rex_port {
                    let listen = format!("http://127.0.0.1:{port}");
                    let srv = std::process::Command::new(&rex)
                        .args([
                            "server",
                            "start",
                            "--extra-listen",
                            &listen,
                            "--allow-anonymous",
                        ])
                        .output()
                        .context("starting loopback rex server")?;
                    if !srv.status.success() {
                        let _ = std::fs::remove_file(&alive_path);
                        return Err(InteractiveError::MuxFailed {
                            mux: "rex",
                            detail: String::from_utf8_lossy(&srv.stderr).trim().to_string(),
                        }
                        .into());
                    }
                    tracing::info!(port, session = %session, "loopback rex server ready");
                }
                let script = rex_graph_pane_script(&alive_path, &frame_path, &seq_path);
                let log_path = state_dir.join("interactive.log");
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path);
                let create_new_session =
                    rex_port.is_some() || std::env::var_os("REX_BLOCK").is_none();
                let mut cmd = std::process::Command::new(&rex);
                if create_new_session {
                    cmd.args([
                        "new", &session, "--window", &session, "--json", "--", "sh", "-c", &script,
                    ]);
                } else {
                    cmd.args([
                        "window", "new", &session, "--json", "--", "sh", "-c", &script,
                    ]);
                }
                let out = cmd.output().context("starting rex task-graph window")?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&alive_path);
                    return Err(InteractiveError::MuxFailed {
                        mux: "rex",
                        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    }
                    .into());
                }
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Some(sid) = parse_rex_session_id(&stdout)
                    && let Ok(mut s) = state.rex_session_id.lock()
                {
                    *s = Some(sid);
                }
                let block_id =
                    parse_rex_block_id(&stdout).ok_or_else(|| InteractiveError::MuxFailed {
                        mux: "rex",
                        detail: "rex command returned no initial block id".to_string(),
                    })?;
                let _ = std::process::Command::new(&rex)
                    .args(["block", "rename", &block_id, "task-graph"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                if let Ok(log_out) = std::process::Command::new(&rex)
                    .args([
                        "split",
                        "-b",
                        &block_id,
                        "--split=below",
                        "--ratio",
                        "30",
                        "--label",
                        "run-logs",
                        "--focus=false",
                        "--json",
                        "--",
                        "tail",
                        "-n",
                        "30",
                        "-f",
                        &log_path.to_string_lossy(),
                    ])
                    .output()
                    && log_out.status.success()
                {
                    log_pane_id = parse_rex_block_id(&String::from_utf8_lossy(&log_out.stdout));
                }
                if let Ok(mut g) = state.graph_pane_id.lock() {
                    *g = Some(block_id.clone());
                }
                if let Ok(mut l) = state.log_pane_id.lock() {
                    *l = log_pane_id.clone();
                }
                graph_pane_id = Some(block_id);
                state.has_graph_pane.store(true, Ordering::SeqCst);
            }
        }

        Ok(Self {
            mux,
            session,
            frame_path,
            seq_path,
            alive_path,
            graph_pane_id,
            log_pane_id,
            refresh_channel,
            seq: std::sync::atomic::AtomicU64::new(1),
            state,
            closed: false,
        })
    }

    pub(crate) fn update(&self, frame: &str) {
        if write_frame_atomic(&self.frame_path, frame).is_err() {
            return;
        }
        let next = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = std::fs::write(&self.seq_path, next.to_string());
        match self.mux {
            MultiplexerKind::Tmux => {
                let _ = std::process::Command::new("tmux")
                    .args(["wait-for", "-S", &self.refresh_channel])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            MultiplexerKind::Rex => {}
        }
    }

    pub(crate) fn close(mut self) {
        self.teardown();
    }

    fn teardown(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = std::fs::remove_file(&self.alive_path);
        match self.mux {
            MultiplexerKind::Tmux => {
                let _ = std::process::Command::new("tmux")
                    .args(["wait-for", "-S", &self.refresh_channel])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                for pane_id in [self.log_pane_id.as_deref(), self.graph_pane_id.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let _ = std::process::Command::new("tmux")
                        .args(["kill-pane", "-t", pane_id])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while self.state.is_attached() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                let _ = &self.session;
            }
            MultiplexerKind::Rex => {
                let rex = rex_bin();
                let ids: Vec<&str> = [self.log_pane_id.as_deref(), self.graph_pane_id.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect();
                if !ids.is_empty() {
                    let _ = std::process::Command::new(&rex)
                        .arg("block")
                        .arg("close")
                        .args(&ids)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                if let Some(sid) = self
                    .state
                    .rex_session_id
                    .lock()
                    .ok()
                    .and_then(|mut s| s.take())
                {
                    let _ = std::process::Command::new(&rex)
                        .args(["kill", &sid])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
        self.state.has_graph_pane.store(false, Ordering::SeqCst);
    }
}

impl Drop for GraphPane {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn write_frame_atomic(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension("frame.tmp");
    std::fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming {}", path.display()))?;
    Ok(())
}

fn graph_pane_script(
    alive_path: &Path,
    frame_path: &Path,
    seq_path: &Path,
    channel: &str,
) -> String {
    let safe_channel = sanitize_mux_target(channel);
    format!(
        "trap 'exit 0' INT TERM; \
         last=''; \
         while [ -f {alive} ]; do \
           cur=$(cat {seq} 2>/dev/null || echo ''); \
           if [ \"$cur\" != \"$last\" ]; then \
             last=\"$cur\"; \
             printf '\\033[2J\\033[H'; \
             cat {frame} 2>/dev/null; \
           fi; \
           tmux wait-for {safe_channel} >/dev/null 2>&1 || break; \
           cur=$(cat {seq} 2>/dev/null || echo ''); \
           if [ \"$cur\" = \"$last\" ]; then \
             printf '\\033[2J\\033[H'; \
             cat {frame} 2>/dev/null; \
           fi; \
         done",
        alive = sh_quote(&alive_path.to_string_lossy()),
        frame = sh_quote(&frame_path.to_string_lossy()),
        seq = sh_quote(&seq_path.to_string_lossy()),
    )
}

fn rex_graph_pane_script(alive_path: &Path, frame_path: &Path, seq_path: &Path) -> String {
    format!(
        "trap 'exit 0' INT TERM; \
         last=''; \
         while [ -f {alive} ]; do \
           cur=$(cat {seq} 2>/dev/null || echo ''); \
           if [ \"$cur\" != \"$last\" ]; then \
             last=\"$cur\"; \
             printf '\\033[2J\\033[H'; \
             cat {frame} 2>/dev/null; \
           fi; \
           sleep 0.25; \
         done",
        alive = sh_quote(&alive_path.to_string_lossy()),
        frame = sh_quote(&frame_path.to_string_lossy()),
        seq = sh_quote(&seq_path.to_string_lossy()),
    )
}

fn rex_bin() -> std::path::PathBuf {
    if let Ok(explicit) = std::env::var("REX_BIN")
        && !explicit.trim().is_empty()
    {
        return std::path::PathBuf::from(explicit);
    }
    let bundled = std::path::Path::new(
        "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex",
    );
    if std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join("rex").is_file()))
        .unwrap_or(false)
    {
        return std::path::PathBuf::from("rex");
    }
    if bundled.is_file() {
        return bundled.to_path_buf();
    }
    std::path::PathBuf::from("rex")
}

fn parse_rex_block_id(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if let Some(id) = value
        .get("block_ids")
        .and_then(|ids| ids.as_array())
        .and_then(|ids| ids.first())
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_string());
    }
    if let Some(id) = value
        .get("initial_windows")
        .and_then(|ws| ws.as_array())
        .and_then(|ws| ws.first())
        .and_then(|w| w.get("block_ids"))
        .and_then(|ids| ids.as_array())
        .and_then(|ids| ids.first())
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_string());
    }
    value
        .get("block_id")
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn parse_rex_session_id(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    value
        .get("session_id")
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// `tracing_subscriber` writer that routes diagnostics to a log file while a multiplexer owns the
/// terminal and echoes to stderr when detached.
#[derive(Clone)]
struct InteractiveLogWriter {
    state: InteractiveState,
    file: Option<Arc<std::sync::Mutex<std::fs::File>>>,
}

struct InteractiveLogGuard {
    echo_stderr: bool,
    file: Option<Arc<std::sync::Mutex<std::fs::File>>>,
}

impl Write for InteractiveLogGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(file) = &self.file
            && let Ok(mut guard) = file.lock()
        {
            let _ = guard.write_all(buf);
        }
        if self.echo_stderr {
            let _ = std::io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(file) = &self.file
            && let Ok(mut guard) = file.lock()
        {
            let _ = guard.flush();
        }
        if self.echo_stderr {
            let _ = std::io::stderr().flush();
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for InteractiveLogWriter {
    type Writer = InteractiveLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        InteractiveLogGuard {
            echo_stderr: !self.state.is_attached(),
            file: self.file.clone(),
        }
    }
}

struct InteractiveFormat;

#[derive(Default)]
struct InteractiveVisitor {
    task: Option<String>,
    payload: Option<String>,
    message: Option<String>,
    extras: Vec<(String, String)>,
}

impl InteractiveVisitor {
    fn record_value(&mut self, field: &Field, value: String) {
        match field.name() {
            "task" => self.task = Some(value),
            "line" | "heartbeat" | "progress" => self.payload = Some(value),
            "message" => self.message = Some(value),
            name => self.extras.push((name.to_string(), value)),
        }
    }
}

impl Visit for InteractiveVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_value(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_value(field, format!("{value:?}"));
    }
}

impl<S, N> FormatEvent<S, N> for InteractiveFormat
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let mut visitor = InteractiveVisitor::default();
        event.record(&mut visitor);
        let level = *event.metadata().level();
        if level != tracing::Level::INFO {
            write!(writer, "{level} ")?;
        }
        if let Some(task) = &visitor.task {
            write!(writer, "[{task}] ")?;
        }
        if let Some(body) = visitor.payload.as_deref().or(visitor.message.as_deref()) {
            write!(writer, "{body}")?;
        }
        for (key, value) in &visitor.extras {
            write!(writer, " {key}={value}")?;
        }
        writeln!(writer)
    }
}

pub(crate) fn install_tracing(state: InteractiveState, log_path: &Path) {
    let file = log_path
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .ok()
        .and_then(|_| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
                .ok()
        })
        .map(|f| Arc::new(std::sync::Mutex::new(f)));
    let writer = InteractiveLogWriter { state, file };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("crucible::plan::harness=info,crucible::openshell::interactive=info")
    });
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .event_format(InteractiveFormat);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .try_init();
}

/// Per-turn interactive multiplexer configuration.
#[derive(Clone, Debug)]
pub(crate) struct InteractiveCfg {
    pub mux: MultiplexerKind,
    pub session: String,
    pub task_name: String,
    pub keep_open: bool,
    pub keep_open_tasks: Vec<String>,
    pub tasks: Vec<String>,
    pub rex_port: Option<u16>,
    pub state: InteractiveState,
}

impl InteractiveCfg {
    pub(crate) fn matches_task(&self, task_name: &str) -> bool {
        if self.tasks.is_empty() {
            return true;
        }
        let base = task_name.split_once('[').map_or(task_name, |(p, _)| p);
        self.tasks.iter().any(|t| t == task_name || t == base)
    }

    pub(crate) fn should_keep_open(&self, task_name: &str) -> bool {
        if self.keep_open {
            return true;
        }
        let base = task_name.split_once('[').map_or(task_name, |(p, _)| p);
        self.keep_open_tasks
            .iter()
            .any(|t| t == task_name || t == base)
    }
}

/// Multiplexer-agnostic launch request for one interactive command.
pub(crate) struct MuxLaunch {
    pub session: String,
    pub window: String,
    pub command: Vec<String>,
    pub state: InteractiveState,
}

/// Swappable terminal multiplexer boundary.
pub(crate) trait Multiplexer: Send + Sync {
    fn name(&self) -> &'static str;
    fn attach_hint(&self, session: &str, window: &str) -> String;
    fn run<'a>(
        &'a self,
        launch: &'a MuxLaunch,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

pub(crate) fn default_session_name(run: &str) -> String {
    sanitize_mux_target(&format!("crucible-{run}"))
}

pub(crate) fn sanitize_mux_target(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "crucible".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn parse_ssh_host(config: &str) -> Option<String> {
    for line in config.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("Host ")
            .or_else(|| trimmed.strip_prefix("host "))
        else {
            continue;
        };
        for token in rest.split_whitespace() {
            if !token.is_empty() && !token.contains('*') && !token.contains('?') {
                return Some(token.to_string());
            }
        }
    }
    None
}

pub(crate) fn osc7501(
    state: &str,
    id: Option<&str>,
    kind: Option<&str>,
    progress: Option<u8>,
) -> String {
    let mut params = format!("state={state}:app=crucible");
    if let Some(id) = id {
        let clean: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/') {
                    c
                } else {
                    '-'
                }
            })
            .take(128)
            .collect();
        let trimmed = clean.trim_matches('-');
        if !trimmed.is_empty() {
            params.push_str(":id=");
            params.push_str(trimmed);
        }
    }
    if let Some(kind) = kind {
        params.push_str(":kind=");
        params.push_str(kind);
    }
    if let Some(pct) = progress {
        params.push_str(&format!(":progress={}", pct.min(100)));
    }
    format!("\x1b]7501;{params}\x1b\\")
}

pub(crate) struct RemoteScriptPaths<'a> {
    pub workdir: &'a str,
    pub env_script: &'a str,
    pub prompt: &'a str,
}

pub(crate) fn render_remote_script(
    paths: RemoteScriptPaths<'_>,
    task_name: &str,
    sandbox_name: &str,
    harness_name: &str,
    argv: &[String],
    auto_exit: bool,
) -> String {
    let workdir = paths.workdir;
    let quoted_argv = argv
        .iter()
        .map(|arg| sh_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let guard_leading_dash = argv.last().map(String::as_str) != Some("--");
    let dash_guard = if guard_leading_dash {
        "case \"$prompt\" in\n  -*) prompt=\" $prompt\" ;;\nesac\n"
    } else {
        ""
    };
    let working_osc = osc7501("working", Some(task_name), None, None);
    let pre_launch = if harness_name == "claude" {
        let onboarding = claude_onboarding_json(workdir);
        let settings = claude_stop_hook_settings_json();
        let stop_hook = claude_stop_hook_script(workdir, task_name, auto_exit);
        format!(
            "mkdir -p \"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}\"\n\
             for cfg in \"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/.claude.json\" \"$HOME/.claude.json\"; do\n\
               if [ ! -f \"$cfg\" ]; then\n\
                 printf '%s\\n' {onboarding} > \"$cfg\"\n\
               fi\n\
               if [ -n \"${{ANTHROPIC_API_KEY:-}}\" ] && command -v node >/dev/null 2>&1; then\n\
                 node -e 'const fs=require(\"fs\"),p=process.argv[1],k=(process.env.ANTHROPIC_API_KEY||\"\").slice(-20);if(!k)process.exit(0);const d=JSON.parse(fs.readFileSync(p,\"utf8\"));const c=d.customApiKeyResponses&&typeof d.customApiKeyResponses===\"object\"?d.customApiKeyResponses:{{}};const a=Array.isArray(c.approved)?c.approved:[];if(!a.includes(k))a.push(k);c.approved=a;if(!Array.isArray(c.rejected))c.rejected=[];d.customApiKeyResponses=c;fs.writeFileSync(p,JSON.stringify(d)+\"\\n\");' \"$cfg\" 2>/dev/null || true\n\
               fi\n\
             done\n\
             printf '%s' {stop_hook} > /tmp/.crucible-stop-hook.sh\n\
             chmod +x /tmp/.crucible-stop-hook.sh\n\
             if [ ! -f \"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/settings.json\" ]; then\n\
               printf '%s\\n' {settings} > \"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/settings.json\"\n\
             fi\n",
            onboarding = sh_quote(&onboarding),
            stop_hook = sh_quote(&stop_hook),
            settings = sh_quote(&settings),
        )
    } else if harness_name == "pi" {
        let ext = pi_interactive_extension(workdir, task_name, auto_exit);
        format!(
            "mkdir -p \"${{PI_CODING_AGENT_DIR:-$HOME/.pi/agent}}/extensions\"\n\
             printf '%s' {ext} > \"${{PI_CODING_AGENT_DIR:-$HOME/.pi/agent}}/extensions/crucible-interactive.ts\"\n",
            ext = sh_quote(&ext),
        )
    } else {
        String::new()
    };
    let banner = if auto_exit {
        "[crucible] Watch or intervene live. Auto-exits when PLAN_TASK_RESULT.json is written; exit early (/exit or Ctrl-D) to cede control."
    } else {
        "[crucible] Watch or intervene live (--keep-open). Exit (/exit or Ctrl-D) when ready to continue, or exit early to cede control."
    };
    format!(
        "#!/usr/bin/env bash\n\
         set -u\n\
         cd {workdir} || exit 1\n\
         . {env_script}\n\
         {pre_launch}\
         prompt=$(cat {prompt_path})\n\
         {dash_guard}\
         printf '%s' {working_osc}\n\
         printf '\\n[crucible] task=%s sandbox=%s harness=%s\\n' {task} {sandbox} {harness}\n\
         printf '%s\\n\\n' {banner}\n\
         echo $$ > /tmp/.crucible-agent.pid\n\
         exec {quoted_argv} \"$prompt\"\n",
        workdir = sh_quote(workdir),
        env_script = sh_quote(paths.env_script),
        prompt_path = sh_quote(paths.prompt),
        working_osc = sh_quote(&working_osc),
        task = sh_quote(task_name),
        sandbox = sh_quote(sandbox_name),
        harness = sh_quote(harness_name),
        banner = sh_quote(banner),
    )
}

fn claude_onboarding_json(workdir: &str) -> String {
    serde_json::json!({
        "hasCompletedOnboarding": true,
        "bypassPermissionsModeAccepted": true,
        "projects": {
            workdir: {
                "hasTrustDialogAccepted": true
            }
        }
    })
    .to_string()
}

fn claude_stop_hook_settings_json() -> String {
    serde_json::json!({
        "hooks": {
            "Stop": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": "/tmp/.crucible-stop-hook.sh"
                        }
                    ]
                }
            ]
        }
    })
    .to_string()
}

fn claude_stop_hook_script(workdir: &str, task_name: &str, auto_exit: bool) -> String {
    let result_file = format!("{workdir}/PLAN_TASK_RESULT.json");
    let done_osc = osc7501("done", Some(task_name), None, None);
    let blocked_osc = osc7501("blocked", Some(task_name), Some("question"), None);
    let auto_exit_block = if auto_exit {
        "  if [ -f /tmp/.crucible-agent.pid ]; then\n\
             pid=$(cat /tmp/.crucible-agent.pid)\n\
             if [ -n \"$pid\" ]; then\n\
               (sleep 1 && kill -TERM \"$pid\" 2>/dev/null) </dev/null >/dev/null 2>&1 &\n\
             fi\n\
           fi\n"
    } else {
        ""
    };
    format!(
        "#!/usr/bin/env bash\n\
         if [ -s {result} ]; then\n\
           printf '%s' {done_osc} >/dev/tty 2>/dev/null || true\n\
         {auto_exit_block}\
         else\n\
           printf '%s' {blocked_osc} >/dev/tty 2>/dev/null || true\n\
         fi\n",
        result = sh_quote(&result_file),
        done_osc = sh_quote(&done_osc),
        blocked_osc = sh_quote(&blocked_osc),
    )
}

fn pi_interactive_extension(workdir: &str, task_name: &str, auto_exit: bool) -> String {
    let result_file = serde_json::to_string(&format!("{workdir}/PLAN_TASK_RESULT.json"))
        .unwrap_or_else(|_| "\"PLAN_TASK_RESULT.json\"".to_string());
    let working_osc = serde_json::to_string(&osc7501("working", Some(task_name), None, None))
        .unwrap_or_else(|_| "\"\"".to_string());
    let done_osc = serde_json::to_string(&osc7501("done", Some(task_name), None, None))
        .unwrap_or_else(|_| "\"\"".to_string());
    let blocked_osc =
        serde_json::to_string(&osc7501("blocked", Some(task_name), Some("question"), None))
            .unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "import * as fs from \"node:fs\";\n\
         const RESULT_FILE = {result_file};\n\
         const AUTO_EXIT = {auto_exit};\n\
         const WORKING_OSC = {working_osc};\n\
         const DONE_OSC = {done_osc};\n\
         const BLOCKED_OSC = {blocked_osc};\n\
         function emitOsc(seq: string) {{\n\
           try {{ fs.writeFileSync(\"/dev/tty\", seq); }} catch {{ try {{ process.stdout.write(seq); }} catch {{}} }}\n\
         }}\n\
         function hasResult(): boolean {{\n\
           try {{ return fs.statSync(RESULT_FILE).size > 0; }} catch {{ return false; }}\n\
         }}\n\
         export default function (pi: any) {{\n\
           pi.on(\"agent_start\", () => {{ emitOsc(WORKING_OSC); }});\n\
           pi.on(\"agent_end\", (_event: any, ctx: any) => {{\n\
             if (hasResult()) {{\n\
               emitOsc(DONE_OSC);\n\
               if (AUTO_EXIT) {{\n\
                 setTimeout(() => {{\n\
                   if (typeof ctx?.shutdown === \"function\") {{ ctx.shutdown(); }}\n\
                   else {{ process.kill(process.pid, \"SIGTERM\"); }}\n\
                 }}, 800);\n\
               }}\n\
             }} else {{\n\
               emitOsc(BLOCKED_OSC);\n\
             }}\n\
           }});\n\
         }}\n"
    )
}

pub(crate) async fn run_interactive_session(
    sandbox_name: &str,
    cfg: &InteractiveCfg,
    cancel: &CancellationToken,
) -> Result<()> {
    let ssh_config = fetch_ssh_config(sandbox_name, cancel).await?;
    let host = parse_ssh_host(&ssh_config).ok_or_else(|| InteractiveError::NoSshHost {
        sandbox: sandbox_name.to_string(),
    })?;
    let ssh_cfg_file = write_private_ssh_config(&ssh_config).await?;
    let ssh_cfg_path = ssh_cfg_file.path().to_string_lossy().into_owned();

    let session = sanitize_mux_target(&cfg.session);
    let window = sanitize_mux_target(if cfg.task_name.is_empty() {
        sandbox_name
    } else {
        &cfg.task_name
    });
    let launch = MuxLaunch {
        session,
        window,
        command: vec![
            "ssh".to_string(),
            "-F".to_string(),
            ssh_cfg_path,
            "-o".to_string(),
            "StrictHostKeyChecking=no".to_string(),
            "-o".to_string(),
            "UserKnownHostsFile=/dev/null".to_string(),
            "-o".to_string(),
            "LogLevel=ERROR".to_string(),
            "-t".to_string(),
            host,
            "bash".to_string(),
            REMOTE_SCRIPT.to_string(),
        ],
        state: cfg.state.clone(),
    };
    cfg.mux.adapter().run(&launch, cancel).await
}

async fn fetch_ssh_config(sandbox_name: &str, cancel: &CancellationToken) -> Result<String> {
    let mut cmd = Command::new("openshell");
    cmd.args(["sandbox", "ssh-config", sandbox_name])
        .kill_on_drop(true);
    let out = tokio::select! {
        _ = cancel.cancelled() => return Err(InteractiveError::Cancelled.into()),
        res = cmd.output() => res.with_context(|| format!("exec `openshell sandbox ssh-config {sandbox_name}`"))?,
    };
    if !out.status.success() {
        return Err(InteractiveError::SshConfigFailed {
            sandbox: sandbox_name.to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn write_private_ssh_config(content: &str) -> Result<tempfile::NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix("crucible-ssh-")
        .suffix(".cfg")
        .tempfile()
        .context("creating temporary ssh config")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600))
            .context("setting permissions on temporary ssh config")?;
    }
    tokio::fs::write(file.path(), content)
        .await
        .context("writing temporary ssh config")?;
    Ok(file)
}

struct Tmux;

impl Tmux {
    fn shell_wrapper(command: &[String], channel: &str) -> String {
        let quoted_cmd = command
            .iter()
            .map(|arg| sh_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let safe_channel = sanitize_mux_target(channel);
        format!(
            "trap 'tmux wait-for -S {safe_channel} >/dev/null 2>&1 || true' EXIT; \
             {quoted_cmd}; rc=$?; \
             if [ \"$rc\" -ne 0 ]; then \
               printf '\\n[crucible] interactive session exited with status %s\\n' \"$rc\"; \
               sleep 4; \
             fi"
        )
    }

    async fn has_session(session: &str) -> Result<bool> {
        let out = Command::new("tmux")
            .args(["has-session", "-t", session])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .context("checking tmux session")?;
        Ok(out.success())
    }

    async fn spawn_pane(
        session: &str,
        title: &str,
        script: &str,
        state: &InteractiveState,
    ) -> Result<String> {
        let _guard = state.mux_lock.lock().await;
        let existed = Self::has_session(session).await?;
        let has_graph = state.has_graph_pane.load(Ordering::SeqCst);
        let existing_agent_pane = state.agent_panes.lock().await.last().cloned();
        let mut cmd = Command::new("tmux");
        if existed && has_graph {
            if let Some(target) = existing_agent_pane.as_deref() {
                cmd.args([
                    "split-window",
                    "-v",
                    "-t",
                    target,
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "sh",
                    "-c",
                    script,
                ]);
            } else {
                cmd.args([
                    "split-window",
                    "-f",
                    "-h",
                    "-l",
                    "62%",
                    "-t",
                    session,
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "sh",
                    "-c",
                    script,
                ]);
            }
        } else if existed {
            cmd.args([
                "split-window",
                "-t",
                session,
                "-P",
                "-F",
                "#{pane_id}",
                "sh",
                "-c",
                script,
            ]);
        } else {
            cmd.args([
                "new-session",
                "-d",
                "-s",
                session,
                "-n",
                title,
                "-P",
                "-F",
                "#{pane_id}",
                "sh",
                "-c",
                script,
            ]);
        }
        let out = cmd.output().await.context("starting tmux pane")?;
        if !out.status.success() {
            return Err(InteractiveError::MuxFailed {
                mux: "tmux",
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            }
            .into());
        }
        let pane_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !existed {
            let _ = Command::new("tmux")
                .args(["set-option", "-t", session, "pane-border-status", "top"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            let _ = Command::new("tmux")
                .args([
                    "set-option",
                    "-t",
                    session,
                    "pane-border-format",
                    " #{pane_title} ",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        if !pane_id.is_empty() {
            let _ = Command::new("tmux")
                .args(["select-pane", "-t", &pane_id, "-T", title])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            state.agent_panes.lock().await.push(pane_id.clone());
        }
        if existed && !has_graph {
            let _ = Command::new("tmux")
                .args(["select-layout", "-t", session, "tiled"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        } else if has_graph {
            state.signal_graph_refresh();
        }
        Ok(pane_id)
    }

    async fn forget_pane(state: &InteractiveState, pane_id: &str) {
        if pane_id.is_empty() {
            return;
        }
        state.agent_panes.lock().await.retain(|id| id != pane_id);
    }

    async fn kill_pane(pane_id: &str) {
        if pane_id.is_empty() {
            return;
        }
        let _ = Command::new("tmux")
            .args(["kill-pane", "-t", pane_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    fn ensure_attached(session: &str, state: &InteractiveState) {
        state.attach_in_background(session);
    }
}

impl Multiplexer for Tmux {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn attach_hint(&self, session: &str, _window: &str) -> String {
        if std::env::var_os("TMUX").is_some() {
            format!("tmux switch-client -t {session}")
        } else {
            format!("tmux attach -t {session}")
        }
    }

    fn run<'a>(
        &'a self,
        launch: &'a MuxLaunch,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let channel = format!("crucible-done-{}", uuid::Uuid::now_v7().simple());
            let script = Self::shell_wrapper(&launch.command, &channel);

            let mut waiter = Command::new("tmux")
                .args(["wait-for", &channel])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("starting tmux wait-for")?;

            let pane_id =
                match Self::spawn_pane(&launch.session, &launch.window, &script, &launch.state)
                    .await
                {
                    Ok(id) => id,
                    Err(err) => {
                        let _ = waiter.kill().await;
                        return Err(err);
                    }
                };

            let can_attach = std::env::var_os("TMUX").is_none()
                && std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal();

            if can_attach {
                Self::ensure_attached(&launch.session, &launch.state);
            }
            let hint = self.attach_hint(&launch.session, &launch.window);
            tracing::info!(
                mux = self.name(),
                session = %launch.session,
                pane = %launch.window,
                attach = %hint,
                "interactive agent pane ready"
            );

            let result = tokio::select! {
                _ = cancel.cancelled() => {
                    Self::kill_pane(&pane_id).await;
                    Err(InteractiveError::Cancelled.into())
                }
                res = waiter.wait() => {
                    res.context("waiting for tmux interactive pane")?;
                    if launch.state.attached.load(Ordering::SeqCst)
                        && !Self::has_session(&launch.session).await.unwrap_or(true)
                    {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            launch.state.attach_done.notified(),
                        )
                        .await;
                    }
                    Ok(())
                }
            };
            Self::forget_pane(&launch.state, &pane_id).await;
            result
        })
    }
}

struct Rex;

const REX_MAX_GRID_PANES: usize = 4;

#[derive(Debug, PartialEq, Eq)]
enum RexPlacement {
    RightOfGraph { target: String },
    BelowPane { target: String },
    RightOfPane { target: String },
    OverflowWindow { label: String },
}

fn plan_rex_placement(
    graph_block: Option<&str>,
    active_grid: &[String],
    session: &str,
    task_label: &str,
) -> RexPlacement {
    match active_grid.len() {
        0 => match graph_block {
            Some(graph) => RexPlacement::RightOfGraph {
                target: graph.to_string(),
            },
            None => RexPlacement::OverflowWindow {
                label: session.to_string(),
            },
        },
        1 => RexPlacement::BelowPane {
            target: active_grid[0].clone(),
        },
        2 => RexPlacement::RightOfPane {
            target: active_grid[0].clone(),
        },
        3 => RexPlacement::RightOfPane {
            target: active_grid[1].clone(),
        },
        _ => RexPlacement::OverflowWindow {
            label: task_label.to_string(),
        },
    }
}

impl Rex {
    async fn spawn_block(
        session: &str,
        title: &str,
        command: &[String],
        state: &InteractiveState,
    ) -> Result<(String, bool)> {
        let _guard = state.mux_lock.lock().await;
        let rex = rex_bin();
        let graph_block = state.graph_pane_id.lock().ok().and_then(|g| g.clone());
        let active_grid = state.agent_panes.lock().await.clone();
        let placement = plan_rex_placement(graph_block.as_deref(), &active_grid, session, title);
        let in_grid = !matches!(placement, RexPlacement::OverflowWindow { .. })
            && active_grid.len() < REX_MAX_GRID_PANES;
        let needs_left_column_rebalance = matches!(placement, RexPlacement::RightOfGraph { .. });

        let mut cmd = Command::new(&rex);
        match &placement {
            RexPlacement::RightOfGraph { target } => {
                cmd.args([
                    "split",
                    "-b",
                    target,
                    "--split=right",
                    "--ratio",
                    "76",
                    "--label",
                    title,
                    "--shell=none",
                    "--json",
                    "--",
                ]);
            }
            RexPlacement::BelowPane { target } => {
                cmd.args([
                    "split",
                    "-b",
                    target,
                    "--split=below",
                    "--ratio",
                    "50",
                    "--label",
                    title,
                    "--shell=none",
                    "--json",
                    "--",
                ]);
            }
            RexPlacement::RightOfPane { target } => {
                cmd.args([
                    "split",
                    "-b",
                    target,
                    "--split=right",
                    "--ratio",
                    "50",
                    "--label",
                    title,
                    "--shell=none",
                    "--json",
                    "--",
                ]);
            }
            RexPlacement::OverflowWindow { label } => {
                cmd.args(["window", "new"]);
                if let Some(sid) = state.rex_session_id.lock().ok().and_then(|s| s.clone()) {
                    cmd.args(["-s", &sid]);
                }
                cmd.args([label, "--focus=false", "--shell=none", "--json", "--"]);
            }
        }
        cmd.args(command);
        let out = cmd.output().await.context("starting rex block")?;
        if !out.status.success() {
            return Err(InteractiveError::MuxFailed {
                mux: "rex",
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            }
            .into());
        }
        let block_id =
            parse_rex_block_id(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
                InteractiveError::MuxFailed {
                    mux: "rex",
                    detail: "rex command returned no block_ids[0]".to_string(),
                }
            })?;
        if needs_left_column_rebalance
            && let Some(graph) = graph_block.as_deref()
            && let Some(log_block) = state.log_pane_id.lock().ok().and_then(|l| l.clone())
        {
            let _ = Command::new(&rex)
                .args(["move", &log_block, "below", graph, "--ratio", "30"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        if in_grid {
            state.agent_panes.lock().await.push(block_id.clone());
        }
        Ok((block_id, in_grid))
    }

    async fn close_block(block_id: &str) {
        if block_id.is_empty() {
            return;
        }
        let _ = Command::new(rex_bin())
            .args(["block", "close", block_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

impl Multiplexer for Rex {
    fn name(&self) -> &'static str {
        "rex"
    }

    fn attach_hint(&self, session: &str, _window: &str) -> String {
        format!("rex focus {session}")
    }

    fn run<'a>(
        &'a self,
        launch: &'a MuxLaunch,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let (block_id, in_grid) = Self::spawn_block(
                &launch.session,
                &launch.window,
                &launch.command,
                &launch.state,
            )
            .await?;

            let hint = self.attach_hint(&launch.session, &launch.window);
            tracing::info!(
                mux = self.name(),
                session = %launch.session,
                pane = %launch.window,
                block_id = %block_id,
                attach = %hint,
                "interactive agent pane ready"
            );

            let mut waiter = Command::new(rex_bin())
                .args(["wait", &block_id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("starting rex wait")?;

            let result = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = waiter.kill().await;
                    Self::close_block(&block_id).await;
                    Err(InteractiveError::Cancelled.into())
                }
                res = waiter.wait() => {
                    res.context("waiting for rex interactive block")?;
                    Ok(())
                }
            };
            if in_grid {
                Tmux::forget_pane(&launch.state, &block_id).await;
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::openshell::interactive::*;

    #[test]
    fn sanitize_mux_target_strips_tmux_delimiters() {
        assert_eq!(sanitize_mux_target("my.run:task/1"), "my-run-task-1");
        assert_eq!(sanitize_mux_target("..."), "crucible");
        assert_eq!(default_session_name("local"), "crucible-local");
    }

    #[test]
    fn parse_ssh_host_skips_wildcards_and_picks_first_concrete_host() {
        let cfg = "\
Host *
  ServerAliveInterval 30

Host openshell-ci-1234
  HostName 127.0.0.1
  Port 2222
";
        assert_eq!(parse_ssh_host(cfg).as_deref(), Some("openshell-ci-1234"));
        assert_eq!(parse_ssh_host("Host *\n  User sandbox\n"), None);
    }

    #[test]
    fn render_remote_script_guards_leading_dash_only_without_end_of_options() {
        let paths = || RemoteScriptPaths {
            workdir: "/sandbox/ws",
            env_script: "/tmp/.crucible-env.sh",
            prompt: "/tmp/.crucible-prompt.txt",
        };
        let claude = render_remote_script(
            paths(),
            "draft",
            "ci-1234",
            "claude",
            &[
                "claude".into(),
                "--session-id".into(),
                "abc".into(),
                "--".into(),
            ],
            true,
        );
        assert!(claude.contains("cd '/sandbox/ws'"));
        assert!(claude.contains(". '/tmp/.crucible-env.sh'"));
        assert!(claude.contains("hasCompletedOnboarding"));
        assert!(claude.contains("hasTrustDialogAccepted"));
        assert!(claude.contains("customApiKeyResponses"));
        assert!(claude.contains("/tmp/.crucible-stop-hook.sh"));
        assert!(claude.contains("echo $$ > /tmp/.crucible-agent.pid"));
        assert!(!claude.contains("case \"$prompt\" in"));

        let claude_keep_open = render_remote_script(
            paths(),
            "draft",
            "ci-1234",
            "claude",
            &["claude".into(), "--".into()],
            false,
        );
        assert!(claude_keep_open.contains("hasCompletedOnboarding"));
        assert!(claude_keep_open.contains("/tmp/.crucible-stop-hook.sh"));
        assert!(!claude_keep_open.contains("kill -TERM"));

        let pi = render_remote_script(
            paths(),
            "draft",
            "ci-1234",
            "pi",
            &["pi".into(), "--session-id".into(), "abc".into()],
            true,
        );
        assert!(pi.contains("case \"$prompt\" in"));
        assert!(!pi.contains("hasCompletedOnboarding"));
        assert!(pi.contains("crucible-interactive.ts"));
        assert!(pi.contains("const AUTO_EXIT = true;"));

        let pi_keep_open = render_remote_script(
            paths(),
            "draft",
            "ci-1234",
            "pi",
            &["pi".into(), "--session-id".into(), "abc".into()],
            false,
        );
        assert!(pi_keep_open.contains("const AUTO_EXIT = false;"));
    }

    #[test]
    fn osc7501_formats_states_ids_kinds_and_clamps_progress() {
        assert_eq!(
            osc7501("working", Some("triage[123]"), None, Some(50)),
            "\x1b]7501;state=working:app=crucible:id=triage-123:progress=50\x1b\\"
        );
        assert_eq!(
            osc7501("blocked", Some("scan"), Some("question"), None),
            "\x1b]7501;state=blocked:app=crucible:id=scan:kind=question\x1b\\"
        );
        assert_eq!(
            osc7501("working", None, None, Some(150)),
            "\x1b]7501;state=working:app=crucible:progress=100\x1b\\"
        );
    }

    #[test]
    fn plan_rex_placement_tiles_2x2_grid_then_overflows_to_tabs() {
        let g = Some("graph");
        assert_eq!(
            plan_rex_placement(g, &[], "sess", "t1"),
            RexPlacement::RightOfGraph {
                target: "graph".into()
            }
        );
        assert_eq!(
            plan_rex_placement(g, &["b1".into()], "sess", "t2"),
            RexPlacement::BelowPane {
                target: "b1".into()
            }
        );
        assert_eq!(
            plan_rex_placement(g, &["b1".into(), "b2".into()], "sess", "t3"),
            RexPlacement::RightOfPane {
                target: "b1".into()
            }
        );
        assert_eq!(
            plan_rex_placement(g, &["b1".into(), "b2".into(), "b3".into()], "sess", "t4"),
            RexPlacement::RightOfPane {
                target: "b2".into()
            }
        );
        assert_eq!(
            plan_rex_placement(
                g,
                &["b1".into(), "b2".into(), "b3".into(), "b4".into()],
                "sess",
                "t5",
            ),
            RexPlacement::OverflowWindow { label: "t5".into() }
        );
    }

    #[test]
    fn tmux_shell_wrapper_always_signals_wait_for_on_exit() {
        let script = Tmux::shell_wrapper(&["ssh".into(), "-t".into(), "host".into()], "chan-1");
        assert!(script.contains("trap 'tmux wait-for -S chan-1 "));
        assert!(script.contains("'ssh' '-t' 'host'"));
    }

    #[test]
    fn parse_rex_block_id_reads_block_ids_array_and_fallback_field() {
        assert_eq!(
            parse_rex_block_id(r#"{"window_id":"w1","block_ids":["b1","b2"]}"#).as_deref(),
            Some("b1")
        );
        assert_eq!(
            parse_rex_block_id(r#"{"block_id":"b9"}"#).as_deref(),
            Some("b9")
        );
        assert_eq!(
            parse_rex_block_id(
                r#"{"session_id":"session:s1","initial_windows":[{"window_id":"w1","block_ids":["b3"]}]}"#
            )
            .as_deref(),
            Some("b3")
        );
        assert_eq!(
            parse_rex_session_id(r#"{"session_id":"session:s1","initial_windows":[]}"#).as_deref(),
            Some("session:s1")
        );
        assert_eq!(parse_rex_block_id(r#"{"block_ids":[]}"#), None);
        assert_eq!(parse_rex_block_id("not json"), None);
    }

    #[test]
    fn mux_selection_auto_detects_rex_env_and_rejects_tmux_with_rex_port() {
        assert_eq!(
            MuxSelection::Auto.resolve_with(false, None),
            Some(MultiplexerKind::Tmux)
        );
        assert_eq!(
            MuxSelection::Auto.resolve_with(true, None),
            Some(MultiplexerKind::Rex)
        );
        assert_eq!(
            MuxSelection::Auto.resolve_with(false, Some(7297)),
            Some(MultiplexerKind::Rex)
        );
        assert_eq!(MuxSelection::Tmux.resolve_with(false, Some(7297)), None);
        assert_eq!(
            MuxSelection::Rex.resolve_with(false, Some(7297)),
            Some(MultiplexerKind::Rex)
        );
    }

    #[test]
    fn should_keep_open_matches_global_flag_or_named_tasks_and_fan_out_parents() {
        let cfg = InteractiveCfg {
            mux: MultiplexerKind::Rex,
            session: "s".into(),
            task_name: String::new(),
            keep_open: false,
            keep_open_tasks: vec!["refine".into()],
            tasks: vec![],
            rex_port: None,
            state: InteractiveState::default(),
        };
        assert!(cfg.should_keep_open("refine"));
        assert!(cfg.should_keep_open("refine[0]"));
        assert!(!cfg.should_keep_open("scorer"));
    }

    #[test]
    fn interactive_format_prints_task_lines_without_info_boilerplate() {
        #[derive(Clone, Default)]
        struct BufWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        struct BufGuard(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for BufGuard {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for BufWriter {
            type Writer = BufGuard;
            fn make_writer(&'a self) -> Self::Writer {
                BufGuard(Arc::clone(&self.0))
            }
        }

        let buf = BufWriter::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(buf.clone())
                .event_format(InteractiveFormat),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                task = "architecture",
                heartbeat = "waiting on the model 4m 4s (no event yet)",
                "task heartbeat"
            );
            tracing::info!(
                task = "architecture",
                line = "agent turn done — downloading the workspace",
                "task stderr"
            );
            tracing::warn!(task = "architecture", reason = "closed", "pane exited");
        });
        let rendered = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            rendered,
            "[architecture] waiting on the model 4m 4s (no event yet)\n\
             [architecture] agent turn done — downloading the workspace\n\
             WARN [architecture] pane exited reason=closed\n"
        );
    }
}
