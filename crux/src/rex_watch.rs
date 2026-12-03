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

pub async fn run(cfg: &Config, client: &Client, args: &RexWatchArgs) -> Result<()> {
    let state_dir = match &args.state_dir {
        Some(dir) => dir.clone(),
        None => default_state_dir()?,
    };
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
}
