//! Client-side dynamic Rex host fan-in (`crux rex-watch`): watches running runs from the
//! controller, opens an authenticated per-run loopback tunnel to `/api/runs/{run_id}/rex` for
//! each live run, updates `~/.local/state/crucible/hosts.{json,lua}`, and reloads Rex.

use crate::client::Client;
use crate::config::Config;
use crate::dto::RunRow;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const WATCH_KEY_PREFIX: &str = "watch:";

#[derive(Debug, thiserror::Error)]
pub enum RexWatchError {
    #[error("could not resolve state directory (HOME is not set)")]
    MissingHome,
    #[error("hub listen address {addr:?} must be a loopback host:port (e.g. 127.0.0.1:17297)")]
    NonLoopbackHub { addr: String },
    #[error("rex binary not found on PATH or standard install locations")]
    MissingRexBinary,
    #[error("rex hub command `{step}` failed: {stderr}")]
    HubCommandFailed { step: &'static str, stderr: String },
}

#[derive(Debug, clap::Args)]
pub struct RexWatchArgs {
    #[arg(
        long,
        help = "Override the Crucible state directory for `hosts.{json,lua}` (defaults to `$HOME/.local/state/crucible`)."
    )]
    pub state_dir: Option<PathBuf>,
    #[arg(
        long,
        help = "Run a single local Rex hub on a loopback `host:port` (e.g. `127.0.0.1:17297`) and dynamically open/close one live session per running run for zero-click viewing in Rex.app."
    )]
    pub hub: Option<String>,
    #[arg(
        long,
        default_value_t = 3,
        help = "Polling interval in seconds for reconciling running runs."
    )]
    pub interval: u64,
    #[arg(
        long,
        help = "Update `hosts.{json,lua}` without invoking `rex config reload`."
    )]
    pub no_reload: bool,
    #[arg(long, help = "Emit JSON events on stdout as run tunnels come and go.")]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct HostEntry {
    #[serde(default)]
    label: Option<String>,
    endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
}

struct ActiveTunnel {
    label: String,
    endpoint: String,
    task: JoinHandle<()>,
}

pub fn default_state_dir() -> Result<PathBuf, RexWatchError> {
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .ok_or(RexWatchError::MissingHome)?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("crucible"))
}

fn lua_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn load_hosts_file(dir: &Path) -> BTreeMap<String, HostEntry> {
    let path = dir.join("hosts.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn write_hosts_files(dir: &Path, active: &BTreeMap<String, ActiveTunnel>) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating crucible state dir {}", dir.display()))?;

    let mut hosts = load_hosts_file(dir);
    hosts.retain(|k, _| !k.starts_with(WATCH_KEY_PREFIX));
    for (run_id, tunnel) in active {
        hosts.insert(
            format!("{WATCH_KEY_PREFIX}{run_id}"),
            HostEntry {
                label: Some(tunnel.label.clone()),
                endpoint: tunnel.endpoint.clone(),
                pid: Some(std::process::id()),
                managed_by: Some("rex-watch".to_string()),
                run_id: Some(run_id.clone()),
            },
        );
    }

    let json_path = dir.join("hosts.json");
    let json = serde_json::to_string_pretty(&hosts).context("serializing hosts.json")?;
    std::fs::write(&json_path, format!("{json}\n"))
        .with_context(|| format!("writing {}", json_path.display()))?;

    let mut lua =
        String::from("-- Managed by crucible.lua / crux rex-watch (do not edit by hand).\n");
    for (name, entry) in &hosts {
        let label = entry.label.as_deref().unwrap_or(name.as_str());
        lua.push_str(&format!(
            "rex.host{{ label = {}, endpoint = {}, icon = \"server\" }}\n",
            lua_quote(label),
            lua_quote(&entry.endpoint)
        ));
    }

    let lua_path = dir.join("hosts.lua");
    std::fs::write(&lua_path, lua).with_context(|| format!("writing {}", lua_path.display()))?;
    Ok(())
}

fn reload_rex_config() {
    let candidates = [
        "rex",
        "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex",
    ];
    for bin in candidates {
        match std::process::Command::new(bin)
            .args(["config", "reload"])
            .output()
        {
            Ok(out) if out.status.success() => return,
            Ok(_) => return,
            Err(_) => continue,
        }
    }
}

fn run_label(row: &RunRow) -> String {
    row.name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(row.issue_key.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&row.run_id)
        .to_string()
}

async fn spawn_run_tunnel(
    base_url: &str,
    headers: Arc<Vec<(&'static str, String)>>,
    run_id: &str,
    label: String,
) -> Result<ActiveTunnel> {
    let ws_url = crate::rex_attach::ws_url(base_url, run_id)?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .with_context(|| format!("binding local loopback listener for run {run_id}"))?;
    let bound: SocketAddr = listener
        .local_addr()
        .with_context(|| format!("reading local address for run {run_id}"))?;
    let endpoint = format!("http://{bound}");

    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let ws_url = ws_url.clone();
            let headers = Arc::clone(&headers);
            tokio::spawn(async move {
                if let Err(e) =
                    crate::rex_attach::proxy_tcp_connection(tcp, bound, &ws_url, &headers).await
                {
                    eprintln!("crux rex-watch: tunnel closed ({ws_url}): {e:#}");
                }
            });
        }
    });

    Ok(ActiveTunnel {
        label,
        endpoint,
        task,
    })
}

async fn reconcile_once(
    base_url: &str,
    headers: &Arc<Vec<(&'static str, String)>>,
    state_dir: &Path,
    rows: &[RunRow],
    active: &mut BTreeMap<String, ActiveTunnel>,
    no_reload: bool,
    json: bool,
) -> Result<bool> {
    let live_ids: BTreeSet<&str> = rows.iter().map(|r| r.run_id.as_str()).collect();
    let mut changed = false;

    let mut events = Vec::new();

    let stale: Vec<String> = active
        .keys()
        .filter(|id| !live_ids.contains(id.as_str()))
        .cloned()
        .collect();
    for id in stale {
        if let Some(tunnel) = active.remove(&id) {
            tunnel.task.abort();
            changed = true;
            events.push(("removed", id, tunnel.label, tunnel.endpoint));
        }
    }

    for row in rows {
        if active.contains_key(&row.run_id) {
            continue;
        }
        let label = run_label(row);
        let tunnel = spawn_run_tunnel(base_url, Arc::clone(headers), &row.run_id, label).await?;
        events.push((
            "added",
            row.run_id.clone(),
            tunnel.label.clone(),
            tunnel.endpoint.clone(),
        ));
        active.insert(row.run_id.clone(), tunnel);
        changed = true;
    }

    if changed {
        write_hosts_files(state_dir, active)?;
        if !no_reload {
            reload_rex_config();
        }
        for (event, run_id, label, endpoint) in events {
            announce_event(event, &run_id, &label, &endpoint, json);
        }
    }
    Ok(changed)
}

fn announce_event(event: &str, run_id: &str, label: &str, endpoint: &str, json: bool) {
    if json {
        let payload = serde_json::json!({
            "event": event,
            "run_id": run_id,
            "label": label,
            "endpoint": endpoint,
        });
        println!("{payload}");
    } else {
        println!("[{event}] {label} ({run_id}) -> {endpoint}");
    }
}

fn parse_hub_addr(raw: &str) -> Result<SocketAddr, RexWatchError> {
    let addr: SocketAddr = raw.parse().map_err(|_| RexWatchError::NonLoopbackHub {
        addr: raw.to_owned(),
    })?;
    if !addr.ip().is_loopback() {
        return Err(RexWatchError::NonLoopbackHub {
            addr: raw.to_owned(),
        });
    }
    Ok(addr)
}

fn find_rex_bin() -> Result<String, RexWatchError> {
    let candidates = [
        "rex",
        "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex",
    ];
    for bin in candidates {
        if std::process::Command::new(bin)
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Ok(bin.to_string());
        }
    }
    Err(RexWatchError::MissingRexBinary)
}

fn auth_token(auth: &crate::config::Auth) -> Option<&str> {
    match auth {
        crate::config::Auth::ApiKey { token } | crate::config::Auth::Bearer { token } => {
            Some(token.as_str())
        }
        crate::config::Auth::None => None,
    }
}

fn parse_created_session_id(stdout: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(stdout).ok()?;
    val.get("session_id")
        .or_else(|| val.get("id"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

struct HubSession {
    label: String,
    session_id: String,
}

fn start_hub_server(
    rex_bin: &str,
    hub_dir: &Path,
    hub_addr: SocketAddr,
    token: Option<&str>,
) -> Result<String> {
    std::fs::create_dir_all(hub_dir)
        .with_context(|| format!("creating rex hub dir {}", hub_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(hub_dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting permissions on {}", hub_dir.display()))?;
    }
    let sock_path = hub_dir.join("server.sock");
    let state_path = hub_dir.join("state");
    let unix_endpoint = format!("unix://{}", sock_path.display());
    let http_listen = format!("http://{hub_addr}");

    let mut cmd = std::process::Command::new(rex_bin);
    cmd.args([
        "-S",
        &unix_endpoint,
        "server",
        "start",
        "--state-dir",
        &state_path.to_string_lossy(),
        "--restore=false",
        "--extra-listen",
        &http_listen,
        "--allow-anonymous",
    ]);
    if let Some(tok) = token {
        cmd.args(["--env", "CONTROLLER_API_TOKEN"]);
        cmd.env("CONTROLLER_API_TOKEN", tok);
    }
    let out = cmd
        .output()
        .with_context(|| format!("starting local rex hub on {http_listen}"))?;
    if !out.status.success() {
        return Err(RexWatchError::HubCommandFailed {
            step: "server start",
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }
        .into());
    }
    Ok(unix_endpoint)
}

fn stop_hub_server(rex_bin: &str, unix_endpoint: &str) {
    let _ = std::process::Command::new(rex_bin)
        .args(["-S", unix_endpoint, "server", "stop"])
        .output();
}

fn parse_created_block_id(stdout: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(stdout).ok()?;
    val.get("block_id")
        .or_else(|| val.get("block").and_then(|b| b.get("block_id")))
        .or_else(|| {
            val.get("block_ids")
                .and_then(serde_json::Value::as_array)
                .and_then(|a| a.first())
        })
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn hub_rename_block(
    rex_bin: &str,
    unix_endpoint: &str,
    session_id: &str,
    block_id: &str,
    label: &str,
) {
    let _ = std::process::Command::new(rex_bin)
        .args([
            "-S",
            unix_endpoint,
            "block",
            "rename",
            block_id,
            label,
            "-s",
            session_id,
        ])
        .output();
}

fn hub_create_session(
    rex_bin: &str,
    unix_endpoint: &str,
    crux_bin: &Path,
    ctrl_url: &str,
    has_token: bool,
    run_id: &str,
    label: &str,
) -> Result<String> {
    let crux_str = crux_bin.to_string_lossy();
    let attach_script = if has_token {
        "while true; do \"$1\" --url \"$2\" attach \"$3\" --mux tmux && break; printf 'waiting for runner pod attach...\\n'; sleep 2; done"
    } else {
        "while true; do \"$1\" --config /dev/null --url \"$2\" attach \"$3\" --mux tmux && break; printf 'waiting for runner pod attach...\\n'; sleep 2; done"
    };
    let new_args: Vec<&str> = vec![
        "-S",
        unix_endpoint,
        "session",
        "new",
        label,
        "--shell=none",
        "--keep-open",
        "--json",
        "--",
        "sh",
        "-c",
        attach_script,
        "_",
        &crux_str,
        ctrl_url,
        run_id,
    ];
    let out = std::process::Command::new(rex_bin)
        .args(&new_args)
        .output()
        .with_context(|| format!("creating hub session for run {run_id}"))?;
    if !out.status.success() {
        return Err(RexWatchError::HubCommandFailed {
            step: "session new",
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }
        .into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let session_id =
        parse_created_session_id(&stdout).ok_or_else(|| RexWatchError::HubCommandFailed {
            step: "session new",
            stderr: format!("missing session_id in output: {}", stdout.trim()),
        })?;

    if let Some(agent_block) = parse_created_block_id(&stdout) {
        hub_rename_block(rex_bin, unix_endpoint, &session_id, &agent_block, "agent");
    }

    let graph_script = if has_token {
        "while true; do out=$(\"$1\" --url \"$2\" graph \"$3\" 2>&1); rc=$?; printf '\\033[H\\033[2J'; if [ \"$rc\" -eq 0 ]; then printf '%s\\n' \"$out\"; else printf 'waiting for task graph...\\n'; fi; sleep 2; done"
    } else {
        "while true; do out=$(\"$1\" --config /dev/null --url \"$2\" graph \"$3\" 2>&1); rc=$?; printf '\\033[H\\033[2J'; if [ \"$rc\" -eq 0 ]; then printf '%s\\n' \"$out\"; else printf 'waiting for task graph...\\n'; fi; sleep 2; done"
    };
    let graph_out = std::process::Command::new(rex_bin)
        .args([
            "-S",
            unix_endpoint,
            "split",
            "-s",
            &session_id,
            "--split=left",
            "--ratio=42",
            "--focus=false",
            "--shell=none",
            "--keep-open",
            "--json",
            "--",
            "sh",
            "-c",
            graph_script,
            "_",
            &crux_str,
            ctrl_url,
            run_id,
        ])
        .output();

    let graph_block = graph_out
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_created_block_id(&String::from_utf8_lossy(&o.stdout)));

    if let Some(ref gid) = graph_block {
        hub_rename_block(rex_bin, unix_endpoint, &session_id, gid, "task-graph");

        let mut log_args: Vec<&str> = vec![
            "-S",
            unix_endpoint,
            "split",
            "-s",
            &session_id,
            "-b",
            gid,
            "--split=below",
            "--ratio=50",
            "--focus=false",
            "--shell=none",
            "--keep-open",
            "--json",
            "--",
            &crux_str,
        ];
        if !has_token {
            log_args.extend(["--config", "/dev/null"]);
        }
        log_args.extend([
            "--url",
            ctrl_url,
            "run-log",
            run_id,
            "--follow",
            "--interval",
            "2",
        ]);
        let log_out = std::process::Command::new(rex_bin).args(&log_args).output();

        if let Some(log_block) = log_out
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_created_block_id(&String::from_utf8_lossy(&o.stdout)))
        {
            hub_rename_block(rex_bin, unix_endpoint, &session_id, &log_block, "run-logs");
        }
    }

    Ok(session_id)
}

fn hub_kill_session(rex_bin: &str, unix_endpoint: &str, session_id: &str) {
    let _ = std::process::Command::new(rex_bin)
        .args(["-S", unix_endpoint, "kill", session_id])
        .output();
}

#[allow(clippy::too_many_arguments)]
fn reconcile_hub_once(
    rex_bin: &str,
    unix_endpoint: &str,
    hub_http: &str,
    crux_bin: &Path,
    ctrl_url: &str,
    has_token: bool,
    rows: &[RunRow],
    active: &mut BTreeMap<String, HubSession>,
    json: bool,
) -> Result<()> {
    let live_ids: BTreeSet<&str> = rows.iter().map(|r| r.run_id.as_str()).collect();
    let stale: Vec<String> = active
        .keys()
        .filter(|id| !live_ids.contains(id.as_str()))
        .cloned()
        .collect();
    for id in stale {
        if let Some(session) = active.remove(&id) {
            hub_kill_session(rex_bin, unix_endpoint, &session.session_id);
            announce_event("removed", &id, &session.label, hub_http, json);
        }
    }

    for row in rows {
        if active.contains_key(&row.run_id) {
            continue;
        }
        let label = run_label(row);
        let session_id = hub_create_session(
            rex_bin,
            unix_endpoint,
            crux_bin,
            ctrl_url,
            has_token,
            &row.run_id,
            &label,
        )?;
        active.insert(
            row.run_id.clone(),
            HubSession {
                label: label.clone(),
                session_id,
            },
        );
        announce_event("added", &row.run_id, &label, hub_http, json);
    }
    Ok(())
}

async fn run_hub(
    cfg: &Config,
    client: &Client,
    state_dir: &Path,
    hub_raw: &str,
    args: &RexWatchArgs,
) -> Result<()> {
    let hub_addr = parse_hub_addr(hub_raw)?;
    let rex_bin = find_rex_bin()?;
    let crux_bin =
        std::env::current_exe().context("resolving current crux executable path for rex hub")?;
    let hub_dir = state_dir.join("rex-hub");
    let unix_endpoint = start_hub_server(&rex_bin, &hub_dir, hub_addr, auth_token(&cfg.auth))?;
    let hub_http = format!("http://{hub_addr}");

    if !args.json {
        println!(
            "Crucible Rex hub listening on {hub_http} (add once in Rex.app; watching {})",
            cfg.url
        );
    }

    let mut active: BTreeMap<String, HubSession> = BTreeMap::new();
    let interval = Duration::from_secs(args.interval.max(1));
    let mut ticker = tokio::time::interval(interval);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = ticker.tick() => {
                match client.runs::<Vec<RunRow>>(Some("running"), None, None, None).await {
                    Ok(rows) => {
                        if let Err(e) = reconcile_hub_once(
                            &rex_bin,
                            &unix_endpoint,
                            &hub_http,
                            &crux_bin,
                            &cfg.url,
                            auth_token(&cfg.auth).is_some(),
                            &rows,
                            &mut active,
                            args.json,
                        ) {
                            eprintln!("crux rex-watch: hub reconcile failed: {e:#}");
                        }
                    }
                    Err(e) => {
                        eprintln!("crux rex-watch: polling runs failed: {e:#}");
                    }
                }
            }
        }
    }

    for (_, session) in std::mem::take(&mut active) {
        hub_kill_session(&rex_bin, &unix_endpoint, &session.session_id);
    }
    stop_hub_server(&rex_bin, &unix_endpoint);
    Ok(())
}

pub async fn run(cfg: &Config, client: &Client, args: &RexWatchArgs) -> Result<()> {
    let state_dir = match &args.state_dir {
        Some(dir) => dir.clone(),
        None => default_state_dir()?,
    };
    if let Some(hub_raw) = args.hub.as_deref() {
        return run_hub(cfg, client, &state_dir, hub_raw, args).await;
    }
    let headers = Arc::new(cfg.auth.headers());
    let mut active: BTreeMap<String, ActiveTunnel> = BTreeMap::new();
    let interval = Duration::from_secs(args.interval.max(1));

    if !args.json {
        println!(
            "Watching running runs on {} (state: {})",
            cfg.url,
            state_dir.display()
        );
    }

    write_hosts_files(&state_dir, &active)?;

    let mut ticker = tokio::time::interval(interval);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = ticker.tick() => {
                match client.runs::<Vec<RunRow>>(Some("running"), None, None, None).await {
                    Ok(rows) => {
                        if let Err(e) = reconcile_once(
                            &cfg.url,
                            &headers,
                            &state_dir,
                            &rows,
                            &mut active,
                            args.no_reload,
                            args.json,
                        ).await {
                            eprintln!("crux rex-watch: reconcile failed: {e:#}");
                        }
                    }
                    Err(e) => {
                        eprintln!("crux rex-watch: polling runs failed: {e:#}");
                    }
                }
            }
        }
    }

    for (_, tunnel) in std::mem::take(&mut active) {
        tunnel.task.abort();
    }
    let _ = write_hosts_files(&state_dir, &active);
    if !args.no_reload {
        reload_rex_config();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn write_hosts_files_preserves_manual_entries_and_renders_valid_lua() {
        let dir = tempfile::tempdir().expect("tempdir");
        let manual = serde_json::json!({
            "sandbox-a": {
                "label": "sandbox-a",
                "endpoint": "http://127.0.0.1:17301",
                "pid": 1234
            },
            "watch:old-run": {
                "label": "old-run",
                "endpoint": "http://127.0.0.1:17399",
                "managed_by": "rex-watch",
                "run_id": "old-run"
            }
        });
        std::fs::write(
            dir.path().join("hosts.json"),
            serde_json::to_string_pretty(&manual).expect("json"),
        )
        .expect("write");

        let mut active = BTreeMap::new();
        active.insert(
            "run-1".to_string(),
            ActiveTunnel {
                label: "demo \"run\"".to_string(),
                endpoint: "http://127.0.0.1:18100".to_string(),
                task: tokio::runtime::Runtime::new().expect("rt").spawn(async {}),
            },
        );
        write_hosts_files(dir.path(), &active).expect("sync");

        let saved = load_hosts_file(dir.path());
        assert!(saved.contains_key("sandbox-a"));
        assert!(!saved.contains_key("watch:old-run"));
        assert!(saved.contains_key("watch:run-1"));

        let lua = std::fs::read_to_string(dir.path().join("hosts.lua")).expect("lua");
        assert!(lua.contains(r#"rex.host{ label = "sandbox-a", endpoint = "http://127.0.0.1:17301", icon = "server" }"#));
        assert!(lua.contains(r#"rex.host{ label = "demo \"run\"", endpoint = "http://127.0.0.1:18100", icon = "server" }"#));
    }

    #[tokio::test]
    async fn reconcile_starts_and_stops_local_tunnels_dynamically() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_addr = ws_listener.local_addr().expect("ws addr");
        let server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.expect("accept ws");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Binary(data) = msg {
                    ws.send(Message::Binary(data)).await.expect("echo");
                }
            }
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let headers = Arc::new(vec![("authorization", "Bearer test".to_string())]);
        let mut active = BTreeMap::new();
        let base_url = format!("http://{ws_addr}");

        let rows = vec![RunRow {
            run_id: "run-42".to_string(),
            name: Some("live-demo".to_string()),
            status: "running".to_string(),
            repo: None,
            issue_key: None,
            best_score: None,
            cost_usd: None,
            created: None,
            cluster: None,
        }];

        let changed = reconcile_once(
            &base_url,
            &headers,
            dir.path(),
            &rows,
            &mut active,
            true,
            false,
        )
        .await
        .expect("reconcile add");
        assert!(changed);
        assert_eq!(active.len(), 1);

        let endpoint = active["run-42"].endpoint.clone();
        let addr_str = endpoint.strip_prefix("http://").expect("http prefix");
        let mut client = TcpStream::connect(addr_str).await.expect("connect tunnel");
        let req = format!("GET /api/control HTTP/1.1\r\nHost: {addr_str}\r\n\r\n");
        client.write_all(req.as_bytes()).await.expect("write");
        let mut buf = vec![0u8; req.len()];
        client.read_exact(&mut buf).await.expect("read");
        assert_eq!(buf, req.as_bytes());
        drop(client);

        let changed = reconcile_once(
            &base_url,
            &headers,
            dir.path(),
            &[],
            &mut active,
            true,
            false,
        )
        .await
        .expect("reconcile remove");
        assert!(changed);
        assert!(active.is_empty());
        let lua = std::fs::read_to_string(dir.path().join("hosts.lua")).expect("lua");
        assert!(!lua.contains("live-demo"));

        server.abort();
    }

    #[test]
    fn parse_hub_addr_accepts_loopback_and_rejects_wildcard_or_remote() {
        assert!(parse_hub_addr("127.0.0.1:17297").is_ok());
        assert!(parse_hub_addr("[::1]:17297").is_ok());
        assert!(parse_hub_addr("0.0.0.0:17297").is_err());
        assert!(parse_hub_addr("192.168.1.5:17297").is_err());
        assert!(parse_hub_addr("not-an-addr").is_err());
    }

    #[test]
    fn parse_created_session_id_extracts_id_field() {
        assert_eq!(
            parse_created_session_id(r#"{"session_id":"session:abc","label":"demo"}"#),
            Some("session:abc".to_string())
        );
        assert_eq!(
            parse_created_session_id(r#"{"id":"session:xyz"}"#),
            Some("session:xyz".to_string())
        );
        assert_eq!(parse_created_session_id(r#"{}"#), None);
    }
}
