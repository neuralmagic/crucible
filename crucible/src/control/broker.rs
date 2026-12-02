//! Spawn the loop-pod provisioning broker (`[agent.broker].bin`) as a child of crucible.
//!
//! The sandboxed agent has no direct authority to spend GPU / submit a Workload / dispatch CI; it
//! asks this server-side broker, which holds the privilege and the admission logic. crucible spawns
//! it once per run and the sandboxed claude reaches it over streamable-http at
//! `host.containers.internal:8849` (egress-allowlisted, seeded as `.mcp.json` by
//! [`crate::openshell::run`]).
//!
//! Like the openshell gateway (see [`crate::openshell::gateway`]), the broker is a run-lifetime
//! daemon, not handle-held: crucible is the pod entrypoint, so when it exits the container exits and
//! the runtime reaps the child, no teardown needed. We spawn it detached and block until its port
//! accepts a connection, so the first turn's MCP calls never race the boot.

use crate::manifest::BrokerCfg;
use anyhow::{Context, Result};
use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
enum BrokerError {
    #[error("provisioning broker (`{bin}`) did not start listening on {probe} within {seconds}s")]
    BootTimeout {
        bin: String,
        probe: String,
        seconds: u64,
    },
    #[error(
        "existing broker on {probe} rejected {credential} with 401; stop the stale broker or set matching BROKER_TOKEN"
    )]
    AuthMismatch {
        probe: String,
        credential: &'static str,
    },
}

/// How long to wait for the broker to start listening before giving up.
const BOOT_TIMEOUT: Duration = Duration::from_secs(5);

/// Start the broker if it isn't already listening, blocking until its port accepts a connection.
/// `env` is the manifest's `[agent].env`, forwarded so the broker's backends see the same config
/// the agent does; crucible's own environment (KUBECONFIG, the PR token, ...) is inherited too,
/// including `TRACEPARENT`, deliberately: broker spans grafting onto the run trace is telemetry,
/// not a leak (unlike the agent child, which strips it).
/// `bounds_env` is the frozen manifest's resolved output bounds (`BROKER_OUTPUTS` and friends).
/// `control_port`, when set, is handed to the broker as `BROKER_CONTROL_ADDR` so its approval
/// watcher can send a re-scope back to the loop's control bridge on a granted approval.
///
/// Returns the bearer token guarding the broker's http endpoint. The broker binds `0.0.0.0`, so on
/// a cluster pod its port is reachable from any pod that can route to it, the token (seeded into
/// the sandbox's `.mcp.json` headers, checked by the broker) closes that side while the sandbox
/// keeps its capability. `BROKER_TOKEN` in crucible's env wins (an operator pairing with an
/// externally-started broker); otherwise a fresh random token is minted per run. `None` only when
/// the broker was already listening and no `BROKER_TOKEN` is set, we can't retrofit a token onto a
/// process we didn't start, so that broker stays open (the pre-token behavior).
pub fn ensure_running(
    cfg: &BrokerCfg,
    env: &[(String, String)],
    bounds_env: &[(String, String)],
    control_port: Option<u16>,
    sandbox_name: &str,
) -> Result<Option<String>> {
    let env_token = std::env::var("BROKER_TOKEN").ok().filter(|t| !t.is_empty());
    let probe = probe_addr(&cfg.bind);
    if port_open(&probe) {
        if !probe_auth_matches(&probe, env_token.as_deref()) {
            let credential = if env_token.is_some() {
                "BROKER_TOKEN"
            } else {
                "unauthenticated request (BROKER_TOKEN unset)"
            };
            return Err(BrokerError::AuthMismatch { probe, credential }.into());
        }
        // Already up (idempotent, a re-entry or an externally-started broker).
        return Ok(env_token);
    }
    let token = match env_token {
        Some(t) => t,
        None => mint_token().context("minting the broker bearer token")?,
    };

    let mut cmd = Command::new(&cfg.bin);
    cmd.env("BROKER_NAME", &cfg.name)
        .env("BROKER_BIND", &cfg.bind)
        .env("BROKER_TOKEN", &token)
        // The deep loop's per-workspace sandbox name (the pid in it is ours, crucible spawns the
        // broker), so the broker's build sync downloads from the right sandbox, not a fixed "ci".
        .env("BROKER_SANDBOX_NAME", sandbox_name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(port) = control_port {
        // The bridge binds 0.0.0.0:<port>; the broker is a same-pod child, so loopback reaches it.
        cmd.env("BROKER_CONTROL_ADDR", format!("127.0.0.1:{port}"));
    }
    if cfg.build {
        // Arm the engine-side build tools; the build target comes from the loop pod's
        // FORGE_* env, which the broker inherits along with the rest of crucible's environment.
        cmd.env("BROKER_BUILD", "1");
    }
    if let Some(allowed) = merged_allowed_hosts(
        cfg.url.as_deref(),
        std::env::var("BROKER_ALLOWED_HOSTS").ok().as_deref(),
    ) {
        cmd.env("BROKER_ALLOWED_HOSTS", allowed);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    // The frozen manifest's output bounds, applied after `[agent].env` so a manifest key can
    // never shadow the bounds it is bounded by.
    for (k, v) in bounds_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning the provisioning broker (`{}`)", cfg.bin))?;
    forward_stderr(child.stderr.take(), cfg.log);

    let deadline = Instant::now() + BOOT_TIMEOUT;
    while Instant::now() < deadline {
        if port_open(&probe) {
            return Ok(Some(token));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(BrokerError::BootTimeout {
        bin: cfg.bin.clone(),
        probe: probe.to_string(),
        seconds: BOOT_TIMEOUT.as_secs(),
    }
    .into())
}

fn merged_allowed_hosts(url: Option<&str>, existing: Option<&str>) -> Option<String> {
    let host = url.and_then(url_host);
    let mut hosts: Vec<&str> = existing
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .collect();
    if let Some(h) = host
        && !hosts.contains(&h)
    {
        hosts.push(h);
    }
    if hosts.is_empty() {
        None
    } else {
        Some(hosts.join(","))
    }
}

fn url_host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

fn forward_stderr(stderr: Option<std::process::ChildStderr>, log: crate::manifest::McpLog) {
    let Some(stderr) = stderr else { return };
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let mut reader = BufReader::new(stderr);
        let mut out = std::io::stderr();
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            if log.passes(&String::from_utf8_lossy(&line)) {
                let _ = out.write_all(&line);
            }
            line.clear();
        }
    });
}

/// A fresh random bearer token: 24 bytes of OS entropy, hex-encoded. Read from `/dev/urandom`
/// directly so no rand crate is pulled in for one token per run (linux pods + macOS both have it).
pub(crate) fn mint_token() -> Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("reading /dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The address to probe for liveness. Binding `0.0.0.0` also listens on loopback, and connecting to
/// `0.0.0.0` isn't portable, so probe the bind port on `127.0.0.1`.
fn probe_addr(bind: &str) -> String {
    match bind.rsplit_once(':') {
        Some((_, port)) => format!("127.0.0.1:{port}"),
        None => bind.to_string(),
    }
}

/// True if a TCP connection to `addr` succeeds within a short timeout.
pub(crate) fn port_open(addr: &str) -> bool {
    addr.parse::<SocketAddr>()
        .ok()
        .and_then(|sa| TcpStream::connect_timeout(&sa, Duration::from_millis(300)).ok())
        .is_some()
}

/// Returns false if an existing HTTP server on `addr` answers 401 Unauthorized to our token.
fn probe_auth_matches(addr: &str, token: Option<&str>) -> bool {
    use std::io::{Read, Write};

    let Ok(sa) = addr.parse::<SocketAddr>() else {
        return true;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&sa, Duration::from_millis(500)) else {
        return true;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let mut req = format!("GET /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return true;
    }

    let mut buf = [0u8; 128];
    let Ok(n) = stream.read(&mut buf) else {
        return true;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1));
    status != Some("401")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_addr_maps_bind_to_loopback_port() {
        assert_eq!(probe_addr("0.0.0.0:8849"), "127.0.0.1:8849");
        assert_eq!(probe_addr("0.0.0.0:1234"), "127.0.0.1:1234");
        // No port: passed through unchanged (degenerate, but don't panic).
        assert_eq!(probe_addr("localhost"), "localhost");
    }

    #[test]
    fn port_open_false_on_garbage_and_dead_port() {
        assert!(!port_open("not-an-addr"));
        // Port 1 on loopback is not listening in CI; connect fails fast.
        assert!(!port_open("127.0.0.1:1"));
    }

    /// Real entropy read (no mock): 48 hex chars, and two mints never collide.
    #[test]
    fn mint_token_is_hex_and_unique() {
        let a = mint_token().unwrap();
        let b = mint_token().unwrap();
        assert_eq!(a.len(), 48);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn merged_allowed_hosts_extracts_broker_url_host_and_deduplicates_existing() {
        assert_eq!(
            merged_allowed_hosts(Some("http://192.168.127.254:8849/mcp"), None).as_deref(),
            Some("192.168.127.254")
        );
        assert_eq!(
            merged_allowed_hosts(Some("http://192.168.127.254:8849/mcp"), Some("broker.svc"))
                .as_deref(),
            Some("broker.svc,192.168.127.254")
        );
        assert_eq!(
            merged_allowed_hosts(
                Some("http://192.168.127.254:8849/mcp"),
                Some("192.168.127.254")
            )
            .as_deref(),
            Some("192.168.127.254")
        );
        assert_eq!(merged_allowed_hosts(None, None), None);
    }

    #[test]
    fn probe_auth_matches_detects_401_and_accepts_matching_bearer_token() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 512];
                let n = stream.read(&mut buf).expect("read");
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.contains("Authorization: Bearer good-tok\r\n") {
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n"
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        assert!(!probe_auth_matches(&addr, None));
        assert!(!probe_auth_matches(&addr, Some("wrong-tok")));
        assert!(probe_auth_matches(&addr, Some("good-tok")));
        server.join().expect("server");
    }
}
