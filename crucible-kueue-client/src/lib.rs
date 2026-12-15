//! A client for crucible-kueue's MCP endpoint. A run's command and evaluate tasks get
//! the server's URL and a token file from the engine in `CRUCIBLE_TASK_SERVERS`; each call is one
//! `tools/call` request carrying the token the file holds at that moment.

use crucible_contract::task_servers::{ENV_TASK_SERVERS, TaskServer};
use flate2::read::GzDecoder;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// The name the controller grants crucible-kueue under.
pub const DEFAULT_SERVER: &str = "kueue";

/// The reason Kueue gives a workload that finished successfully.
const SUCCEEDED: &str = "Succeeded";

fn failure(reason: &str) -> String {
    match reason {
        "" => "ended before the point waited for".to_string(),
        reason => format!("did not succeed: {reason}"),
    }
}

/// The longest `workload_status` waits on the server for one call.
pub const MAX_SERVER_WAIT_SECS: u64 = 50;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(MAX_SERVER_WAIT_SECS + 30);
const DEFAULT_CA_PATHS: &[&str] = &[
    "/etc/crucible-kueue/ca/ca.crt",
    "/var/run/secrets/kubernetes.io/serviceaccount/service-ca.crt",
];
const ENV_CA_CERT: &str = "CRUCIBLE_KUEUE_CA_CERT";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{ENV_TASK_SERVERS} is not set: the pack's [workflow] servers must name {0:?}")]
    NoServers(String),
    #[error("{ENV_TASK_SERVERS} is not a list of servers: {0}")]
    Servers(#[source] serde_json::Error),
    #[error("{ENV_TASK_SERVERS} names {granted:?}, not {wanted:?}")]
    NotGranted {
        wanted: String,
        granted: Vec<String>,
    },
    #[error("reading the token file {}: {source}", path.display())]
    Token {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("building the HTTP client: {0}")]
    Client(#[source] reqwest::Error),
    #[error("loading CA bundle {}: {reason}", path.display())]
    CaCert { path: PathBuf, reason: String },
    #[error("calling {tool}: {source}")]
    Http {
        tool: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{tool} was refused with HTTP {status}: {body}")]
    Refused {
        tool: String,
        status: u16,
        body: String,
    },
    #[error("{tool} answered something that is no tool result: {reason}")]
    Protocol { tool: String, reason: String },
    #[error("{tool} failed with JSON-RPC error {code}: {message}")]
    Rpc {
        tool: String,
        code: i64,
        message: String,
    },
    #[error("{tool} answered {status}: {body}")]
    Tool {
        tool: String,
        /// The result's `status`: `refused`, `rejected`, `not_found`, `error` or `failed`.
        status: String,
        /// Whether the server says the same call may succeed later.
        retryable: bool,
        body: Box<Value>,
    },
    #[error("{workload} did not reach {until} within {waited:?}")]
    WaitTimeout {
        /// `<kind>/<name>`.
        workload: String,
        until: String,
        waited: Duration,
        /// The last status report.
        body: Box<Value>,
    },
    #[error("{workload} cannot start: a pod is stuck")]
    Stuck {
        /// `<kind>/<name>`.
        workload: String,
        /// The last status report; `problem_pods` says why.
        body: Box<Value>,
    },
    #[error("{workload} {}", failure(.reason))]
    Failed {
        /// `<kind>/<name>`.
        workload: String,
        /// The reason Kueue gives for how it ended; empty for one that was stopped.
        reason: String,
        /// The last status report.
        body: Box<Value>,
    },
    #[error("{workload} has no collected results ({state}){}", detail(.body))]
    NoResults {
        /// `<kind>/<name>`.
        workload: String,
        /// `pending`, `refused` or `failed`.
        state: String,
        /// What `workload_results` answered.
        body: Box<Value>,
    },
    #[error("the results name {path:?}, which is no file below the destination")]
    ResultsPath { path: String },
    #[error("the downloaded results have digest {got}, not the {want} the server stored")]
    Digest { want: String, got: String },
    #[error("the downloaded results do not unpack: {0}")]
    Unpack(String),
    #[error("writing {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn load_ca_bundle(path: &Path) -> Result<Vec<reqwest::Certificate>, Error> {
    let pem = std::fs::read(path).map_err(|e| Error::CaCert {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| Error::CaCert {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    if certs.is_empty() {
        return Err(Error::CaCert {
            path: path.to_path_buf(),
            reason: "no PEM certificates found".to_string(),
        });
    }
    Ok(certs)
}

/// The `error` or `note` a `workload_results` reply explains itself with.
fn detail(body: &Value) -> String {
    ["error", "note"]
        .iter()
        .find_map(|key| body.get(key).and_then(Value::as_str))
        .map(|text| format!(": {text}"))
        .unwrap_or_default()
}

/// The digest header of a downloaded archive.
const SHA256_HEADER: &str = "x-crucible-sha256";

/// Unpacks a gzipped tar of result files below `dest`, refusing any entry that is not a regular
/// file below it, and returns their paths relative to `dest` in the archive's order.
fn unpack(archive: impl Read, dest: &Path) -> Result<Vec<PathBuf>, Error> {
    let broken = |e: std::io::Error| Error::Unpack(e.to_string());
    let mut tar = tar::Archive::new(GzDecoder::new(archive));
    let mut written = Vec::new();
    for entry in tar.entries().map_err(broken)? {
        let mut entry = entry.map_err(broken)?;
        let raw = entry.path().map_err(broken)?;
        let path = raw.to_string_lossy().into_owned();
        let relative = PathBuf::from(&path);
        let below = relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        if path.is_empty() || !below || !entry.header().entry_type().is_file() {
            return Err(Error::ResultsPath { path });
        }
        let full = dest.join(&relative);
        let write = |source| Error::Write {
            path: full.clone(),
            source,
        };
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(write)?;
        }
        let mut file = std::fs::File::create(&full).map_err(write)?;
        std::io::copy(&mut entry, &mut file).map_err(write)?;
        written.push(relative);
    }
    Ok(written)
}

/// Where each request's bearer token comes from.
#[derive(Debug, Clone)]
pub enum Token {
    /// A file the engine rewrites before the token expires; read for every request.
    File(PathBuf),
    Static(String),
}

#[derive(Debug, Clone)]
pub struct Client {
    url: String,
    token: Token,
    http: reqwest::Client,
    /// For downloads, which take as long as their size needs: no deadline, only an idle timeout.
    transfer: reqwest::Client,
}

impl Client {
    /// The client for the server the engine granted this task under `name`.
    pub fn from_env(name: &str) -> Result<Self, Error> {
        let raw = std::env::var(ENV_TASK_SERVERS).unwrap_or_default();
        Self::from_servers(&raw, name)
    }

    /// The client for `name` among the servers `raw` lists, as [`ENV_TASK_SERVERS`] carries them.
    pub fn from_servers(raw: &str, name: &str) -> Result<Self, Error> {
        let servers: Vec<TaskServer> =
            crucible_contract::task_servers::decode(raw).map_err(Error::Servers)?;
        if servers.is_empty() {
            return Err(Error::NoServers(name.to_string()));
        }
        let granted = servers.iter().map(|s| s.name.to_string()).collect();
        let server = servers
            .into_iter()
            .find(|s| s.name.as_str() == name)
            .ok_or_else(|| Error::NotGranted {
                wanted: name.to_string(),
                granted,
            })?;
        Self::new(server.url, Token::File(server.token_file))
    }

    pub fn new(url: impl Into<String>, token: Token) -> Result<Self, Error> {
        let mut certs = Vec::new();
        if let Ok(path) = std::env::var(ENV_CA_CERT)
            && !path.trim().is_empty()
        {
            certs.extend(load_ca_bundle(Path::new(&path))?);
        } else {
            for path in DEFAULT_CA_PATHS {
                if Path::new(path).is_file()
                    && let Ok(found) = load_ca_bundle(Path::new(path))
                {
                    certs.extend(found);
                }
            }
        }
        let build = |builder: reqwest::ClientBuilder| {
            certs
                .iter()
                .fold(builder, |b, cert| b.add_root_certificate(cert.clone()))
                .build()
                .map_err(Error::Client)
        };
        Ok(Self {
            url: url.into(),
            token,
            http: build(reqwest::Client::builder().timeout(REQUEST_TIMEOUT))?,
            transfer: build(
                reqwest::Client::builder()
                    .connect_timeout(REQUEST_TIMEOUT)
                    .read_timeout(REQUEST_TIMEOUT),
            )?,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &Token {
        &self.token
    }

    async fn bearer(&self) -> Result<String, Error> {
        match &self.token {
            Token::Static(token) => Ok(token.clone()),
            Token::File(path) => tokio::fs::read_to_string(path)
                .await
                .map(|t| t.trim().to_string())
                .map_err(|source| Error::Token {
                    path: path.clone(),
                    source,
                }),
        }
    }

    /// Call `tool` with `arguments` and return its JSON result. Any `status` but `ok` is
    /// [`Error::Tool`].
    pub async fn call(&self, tool: &str, arguments: Map<String, Value>) -> Result<Value, Error> {
        let http = |source| Error::Http {
            tool: tool.to_string(),
            source,
        };
        let protocol = |reason: String| Error::Protocol {
            tool: tool.to_string(),
            reason,
        };
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(self.bearer().await?)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tool, "arguments": arguments},
            }))
            .send()
            .await
            .map_err(http)?;
        let status = response.status();
        let event_stream = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("text/event-stream"));
        let body = response.text().await.map_err(http)?;
        if !status.is_success() {
            return Err(Error::Refused {
                tool: tool.to_string(),
                status: status.as_u16(),
                body: body.trim().to_string(),
            });
        }
        let message = match event_stream {
            true => last_event(&body).ok_or_else(|| protocol("an empty event stream".into()))?,
            false => body,
        };
        let message: Value =
            serde_json::from_str(&message).map_err(|e| protocol(format!("not JSON: {e}")))?;
        if let Some(error) = message.get("error") {
            return Err(Error::Rpc {
                tool: tool.to_string(),
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        let result = message
            .get("result")
            .ok_or_else(|| protocol("no result".into()))?;
        let text = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol("no text content".into()))?;
        let value: Value = serde_json::from_str(text)
            .map_err(|e| protocol(format!("content is not JSON: {e}")))?;
        let failed = result.get("isError").and_then(Value::as_bool) == Some(true);
        let answered = value.get("status").and_then(Value::as_str).unwrap_or("ok");
        if failed || answered != "ok" {
            return Err(Error::Tool {
                tool: tool.to_string(),
                status: answered.to_string(),
                retryable: value.get("retryable").and_then(Value::as_bool) == Some(true),
                body: Box::new(value),
            });
        }
        Ok(value)
    }

    /// Write the files a Job planned with `results` left in its results directory below `dest`,
    /// from its newest pod or the one named, and return their paths relative to `dest`. The
    /// archive streams to disk and its digest is checked before any file is written. A Job
    /// whose files are not collected is [`Error::NoResults`]: its containers have not exited,
    /// the server refused its files, or their upload failed.
    pub async fn results(
        &self,
        kind: &str,
        name: &str,
        dest: &Path,
        namespace: Option<&str>,
        environment: Option<&str>,
        pod: Option<&str>,
    ) -> Result<Vec<PathBuf>, Error> {
        const TOOL: &str = "workload_results";
        let mut arguments = Map::new();
        arguments.insert("kind".into(), json!(kind));
        arguments.insert("name".into(), json!(name));
        for (key, value) in [
            ("namespace", namespace),
            ("environment", environment),
            ("pod", pod),
        ] {
            if let Some(value) = value {
                arguments.insert(key.into(), json!(value));
            }
        }
        let reply = self.call(TOOL, arguments).await?;
        let field = |key: &str| reply.get(key).and_then(Value::as_str).map(str::to_string);
        let state = field("state").unwrap_or_default();
        let (Some(download), Some(_)) = (field("download"), field("sha256")) else {
            return Err(Error::NoResults {
                workload: format!("{kind}/{name}"),
                state,
                body: Box::new(reply),
            });
        };
        let protocol = |reason: String| Error::Protocol {
            tool: TOOL.into(),
            reason,
        };
        let url = reqwest::Url::parse(&self.url)
            .and_then(|base| base.join(&download))
            .map_err(|e| protocol(format!("download {download:?} is no URL: {e}")))?;
        let http = |source| Error::Http {
            tool: TOOL.into(),
            source,
        };
        let mut response = self
            .transfer
            .get(url)
            .bearer_auth(self.bearer().await?)
            .send()
            .await
            .map_err(http)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::Refused {
                tool: TOOL.into(),
                status: status.as_u16(),
                body: response.text().await.unwrap_or_default().trim().to_string(),
            });
        }
        let want = response
            .headers()
            .get(SHA256_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| protocol(format!("the download carries no {SHA256_HEADER}")))?;
        let write = |path: &Path| {
            let path = path.to_path_buf();
            move |source| Error::Write { path, source }
        };
        tokio::fs::create_dir_all(dest).await.map_err(write(dest))?;
        let archive = dest.join(format!(".crucible-results-{}.tar.gz", std::process::id()));
        let downloaded = async {
            let mut file = tokio::fs::File::create(&archive)
                .await
                .map_err(write(&archive))?;
            let mut hash = Sha256::new();
            while let Some(chunk) = response.chunk().await.map_err(http)? {
                hash.update(&chunk);
                file.write_all(&chunk).await.map_err(write(&archive))?;
            }
            file.flush().await.map_err(write(&archive))?;
            let got = hex::encode(hash.finalize());
            if got != want {
                return Err(Error::Digest { want, got });
            }
            let file = std::fs::File::open(&archive).map_err(write(&archive))?;
            let dest = dest.to_path_buf();
            tokio::task::spawn_blocking(move || unpack(std::io::BufReader::new(file), &dest))
                .await
                .map_err(|e| Error::Unpack(e.to_string()))?
        }
        .await;
        let removed = tokio::fs::remove_file(&archive).await;
        let written = downloaded?;
        removed.map_err(write(&archive))?;
        Ok(written)
    }

    /// Dropping the future stops the wait and leaves the workload as it is.
    ///
    /// Poll `workload_status` until the workload reaches `until` (`admitted`, `running`, `ready`
    /// or `finished`) and return that report. One that finishes without succeeding, or ends or is
    /// stopped short of `until`, is [`Error::Failed`]; one with a pod that cannot start is
    /// [`Error::Stuck`]; `timeout` passing is [`Error::WaitTimeout`].
    pub async fn wait(
        &self,
        kind: &str,
        name: &str,
        until: &str,
        namespace: Option<&str>,
        environment: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, Error> {
        let started = Instant::now();
        loop {
            let left = timeout.saturating_sub(started.elapsed());
            let mut arguments = Map::new();
            arguments.insert("kind".into(), json!(kind));
            arguments.insert("name".into(), json!(name));
            arguments.insert("until".into(), json!(until));
            arguments.insert(
                "timeout_seconds".into(),
                json!(left.as_secs().clamp(1, MAX_SERVER_WAIT_SECS)),
            );
            for (key, value) in [("namespace", namespace), ("environment", environment)] {
                if let Some(value) = value {
                    arguments.insert(key.into(), json!(value));
                }
            }
            let report = self.call("workload_status", arguments).await?;
            let ended = report
                .pointer("/wait/ended")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Protocol {
                    tool: "workload_status".into(),
                    reason: "a waited status carries no wait.ended".into(),
                })?
                .to_string();
            let workload = format!("{kind}/{name}");
            let reason = || {
                report
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let finished = report.get("phase").and_then(Value::as_str) == Some("finished");
            match ended.as_str() {
                "reached" if finished && reason() != SUCCEEDED => {
                    return Err(Error::Failed {
                        workload,
                        reason: reason(),
                        body: Box::new(report),
                    });
                }
                "reached" => return Ok(report),
                "stuck" => {
                    return Err(Error::Stuck {
                        workload,
                        body: Box::new(report),
                    });
                }
                "timeout" if started.elapsed() < timeout => {}
                "timeout" => {
                    return Err(Error::WaitTimeout {
                        workload,
                        until: until.to_string(),
                        waited: started.elapsed(),
                        body: Box::new(report),
                    });
                }
                _ => {
                    return Err(Error::Failed {
                        workload,
                        reason: reason(),
                        body: Box::new(report),
                    });
                }
            }
        }
    }
}

/// The `data` of the last event in a server-sent event stream.
fn last_event(stream: &str) -> Option<String> {
    stream
        .split("\n\n")
        .filter_map(|event| {
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|data| data.strip_prefix(' ').unwrap_or(data))
                .collect();
            (!data.is_empty()).then(|| data.join("\n"))
        })
        .filter(|data| !data.trim().is_empty())
        .last()
}

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn the_last_event_with_data_is_the_message() {
        let stream = "id: 0\nretry: 3000\ndata:\n\nid: 1\ndata: {\"a\":\ndata: 1}\n\n";
        assert_eq!(last_event(stream).as_deref(), Some("{\"a\":\n1}"));
        assert_eq!(
            last_event("data: {\"a\":1}\n\n").as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(last_event(": keep-alive\n\n"), None);
    }

    fn archive(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, kind, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(u64::try_from(data.len()).unwrap());
            header.set_mode(0o644);
            let name = header.as_old_mut().name.as_mut_slice();
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            tar.append(&header, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn results_are_written_below_the_destination_as_the_bytes_collected() {
        let dir = tempfile::tempdir().unwrap();
        let regular = tar::EntryType::Regular;
        let packed = archive(&[
            ("result.json", regular, b"{\"p50\":1}"),
            ("runs/a b/trace.bin", regular, &[0xff, 0xfe, 0x00]),
            ("runs/empty", regular, b""),
        ]);
        let written = unpack(packed.as_slice(), dir.path()).unwrap();
        assert_eq!(
            written,
            ["result.json", "runs/a b/trace.bin", "runs/empty"].map(PathBuf::from)
        );
        let read = |path: &str| std::fs::read(dir.path().join(path)).unwrap();
        assert_eq!(read("result.json"), b"{\"p50\":1}");
        assert_eq!(read("runs/a b/trace.bin"), [0xff, 0xfe, 0x00]);
        assert_eq!(read("runs/empty"), b"");
    }

    #[test]
    fn a_result_naming_a_path_outside_the_destination_is_refused_and_not_written() {
        let outer = tempfile::tempdir().unwrap();
        let dest = outer.path().join("dest");
        for (path, kind) in [
            ("../escaped", tar::EntryType::Regular),
            ("a/../../escaped", tar::EntryType::Regular),
            ("/absolute", tar::EntryType::Regular),
            ("./a", tar::EntryType::Regular),
            ("link", tar::EntryType::Symlink),
        ] {
            let packed = archive(&[(path, kind, b"x")]);
            let refused = unpack(packed.as_slice(), &dest).unwrap_err();
            assert!(
                matches!(&refused, Error::ResultsPath { path: got } if got == path),
                "{path}: {refused}"
            );
        }
        assert!(matches!(
            unpack(&b"not gzip"[..], &dest),
            Err(Error::Unpack(_))
        ));
        assert_eq!(std::fs::read_dir(outer.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_job_without_collected_results_says_why() {
        let error = |state: &str, body: Value| {
            Error::NoResults {
                workload: "Job/bench".into(),
                state: state.into(),
                body: Box::new(body),
            }
            .to_string()
        };
        assert_eq!(
            error("refused", json!({"note": "the files total 9 bytes"})),
            "Job/bench has no collected results (refused): the files total 9 bytes"
        );
        assert_eq!(
            error("failed", json!({"error": "digest", "note": "n"})),
            "Job/bench has no collected results (failed): digest"
        );
        assert_eq!(
            error("pending", json!({})),
            "Job/bench has no collected results (pending)"
        );
    }

    #[test]
    fn the_client_is_the_named_server_of_the_task_env() {
        let raw = r#"[{"name":"kueue","url":"http://k/mcp","token_file":"/run/t/kueue"}]"#;
        let client = Client::from_servers(raw, "kueue").unwrap();
        assert_eq!(client.url, "http://k/mcp");
        assert!(matches!(&client.token, Token::File(p) if p.as_os_str() == "/run/t/kueue"));
        assert_eq!(
            Client::from_servers(raw, "other").unwrap_err().to_string(),
            "CRUCIBLE_TASK_SERVERS names [\"kueue\"], not \"other\""
        );
        assert!(matches!(
            Client::from_servers("", "kueue"),
            Err(Error::NoServers(_))
        ));
        assert!(matches!(
            Client::from_servers("{", "kueue"),
            Err(Error::Servers(_))
        ));
    }
}
