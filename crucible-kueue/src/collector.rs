//! The collector container the server adds to a Job whose plan names a results directory, and the
//! process that runs in it: it waits for the Job's own containers to exit, then uploads the
//! directory's files to the server as its pod, in the [`crate::results`] format.

use crate::config::Config;
use crate::manifest::{self, ManifestError, Normalized, WorkloadKind};
use crate::results::Directory;
use crate::results::store::Store;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

/// The name of the volume and the container the server adds.
pub const NAME: &str = "crucible-results";

/// The volume holding the collector's token for the server.
pub const TOKEN_VOLUME: &str = "crucible-results-token";

/// Where the collector container mounts the directory.
const MOUNT: &str = "/crucible-results";

const TOKEN_MOUNT: &str = "/var/run/secrets/crucible-results";

const TOKEN_FILE: &str = "token";

/// The PEM bundle the collector trusts the server's certificate with.
pub const CA_ENV: &str = "CRUCIBLE_RESULTS_CA";

pub const DEFAULT_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub const DEFAULT_UPLOAD_SECONDS: u32 = 600;

/// How long the kubelet gives the collector beyond its upload window before it kills it.
const GRACE_MARGIN_SECONDS: u32 = 30;

const TOKEN_SECONDS: u32 = 3600;

const POD_SPEC: &str = "/spec/template/spec";

/// The collector this server adds to pods, and where its uploads land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collector {
    /// An image holding this server's binary.
    pub image: String,
    /// The most bytes of files the server takes from one pod.
    pub max_bytes: u64,
    /// This server's base URL as workload pods reach it.
    pub url: url::Url,
    /// The PEM bundle collectors verify the server's certificate with, for an `https` URL.
    pub ca: Option<String>,
    /// How long a collector may spend uploading after the Job's containers exit.
    pub upload_seconds: u32,
    pub store: Store,
}

impl Collector {
    /// Where collectors upload, which is also the audience of their tokens.
    pub fn upload_url(&self) -> String {
        format!(
            "{}{}",
            self.url.as_str().trim_end_matches('/'),
            crate::results::upload::PATH
        )
    }

    /// Where the collectors of a Job in this cluster upload.
    pub fn host_target(&self) -> Target {
        Target {
            url: self.upload_url(),
            address: None,
            token_seconds: TOKEN_SECONDS,
        }
    }

    /// Where the collectors of a Job in environment `environment` of namespace `home` upload.
    /// The guest's DNS knows none of this cluster's Services, so the address this server's host
    /// resolves to here goes with the URL. The guest's API server issues the token once, when
    /// the pod is synced to this cluster, so it lasts `lasts` and the upload window.
    pub async fn guest_target(
        &self,
        home: &str,
        environment: &str,
        lasts: Duration,
    ) -> io::Result<Target> {
        let address = match self.url.host() {
            Some(url::Host::Domain(host)) => {
                let port = self.url.port_or_known_default().unwrap_or(443);
                let mut found = tokio::net::lookup_host((host, port)).await?;
                Some(found.next().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, format!("{host} has no address"))
                })?)
            }
            _ => None,
        };
        let seconds = u32::try_from(lasts.as_secs()).unwrap_or(u32::MAX);
        Ok(Target {
            url: crate::results::upload::environment_url(&self.upload_url(), home, environment),
            address,
            token_seconds: seconds
                .saturating_add(self.upload_seconds)
                .saturating_add(GRACE_MARGIN_SECONDS),
        })
    }
}

/// Where one Job's collectors upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The upload URL, and the audience of the collectors' tokens.
    pub url: String,
    /// The address to connect to for the URL's host, where the pods cannot resolve it.
    pub address: Option<std::net::SocketAddr>,
    pub token_seconds: u32,
}

#[cfg(test)]
impl Collector {
    pub(crate) fn for_test(image: &str, max_bytes: u64) -> Self {
        Self {
            image: image.to_string(),
            max_bytes,
            url: url::Url::parse("https://crucible-kueue.crucible-system.svc.cluster.local:8850")
                .unwrap_or_else(|e| panic!("{e}")),
            ca: None,
            upload_seconds: DEFAULT_UPLOAD_SECONDS,
            store: Store::new("/nonexistent/results"),
        }
    }
}

/// What the collector's reserved names refuse, for a volume or container a manifest names.
pub fn reserved(name: &str) -> Option<&'static str> {
    match name {
        NAME => Some("the name crucible-results, which the results collector takes,"),
        TOKEN_VOLUME => Some("the name crucible-results-token, which the results collector takes,"),
        _ => None,
    }
}

/// A directory in a workload's containers whose files are collected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultsDir(String);

impl ResultsDir {
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let refused = || ManifestError::ResultsDir {
            got: raw.to_string(),
        };
        let path = Path::new(raw);
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => names.push(name.to_str().ok_or_else(refused)?),
                _ => return Err(refused()),
            }
        }
        if !path.is_absolute() || names.is_empty() {
            return Err(refused());
        }
        Ok(Self(format!("/{}", names.join("/"))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn taken(path: String, what: &'static str) -> ManifestError {
    ManifestError::Forbidden { path, what }
}

fn named(list: &[Value], path: &str) -> Result<(), ManifestError> {
    for (i, v) in list.iter().enumerate() {
        if let Some(what) = v.get("name").and_then(Value::as_str).and_then(reserved) {
            return Err(taken(format!("{path}/{i}/name"), what));
        }
    }
    Ok(())
}

fn list<'a>(
    spec: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Vec<Value>, ManifestError> {
    spec.entry(key)
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| ManifestError::Shape {
            path: format!("{POD_SPEC}/{key}"),
            expected: "an array",
        })
}

fn container(collector: &Collector, target: &Target, run_as: Map<String, Value>) -> Value {
    let mut security = json!({
        "allowPrivilegeEscalation": false,
        "capabilities": {"drop": ["ALL"]},
        "readOnlyRootFilesystem": true,
        "runAsNonRoot": true,
        "seccompProfile": {"type": "RuntimeDefault"},
    });
    if let Some(security) = security.as_object_mut() {
        security.extend(run_as);
    }
    let mut container = json!({
        "name": NAME,
        "image": collector.image,
        "restartPolicy": "Always",
        "command": [
            "crucible-kueue",
            "collect",
            "--dir",
            MOUNT,
            "--url",
            target.url,
            "--token",
            format!("{TOKEN_MOUNT}/{TOKEN_FILE}"),
            "--seconds",
            collector.upload_seconds.to_string(),
        ],
        "volumeMounts": [
            {"name": NAME, "mountPath": MOUNT, "readOnly": true},
            {"name": TOKEN_VOLUME, "mountPath": TOKEN_MOUNT, "readOnly": true},
        ],
        "resources": {
            "requests": {"cpu": "10m", "memory": "32Mi"},
            "limits": {"cpu": "1", "memory": "128Mi"},
        },
        "securityContext": security,
    });
    if let (Some(address), Some(command)) = (target.address, container["command"].as_array_mut()) {
        command.extend([json!("--address"), json!(address.to_string())]);
    }
    if let Some(ca) = &collector.ca {
        container["env"] = json!([{"name": CA_ENV, "value": ca}]);
    }
    container
}

fn token_volume(target: &Target) -> Value {
    json!({
        "name": TOKEN_VOLUME,
        "projected": {"sources": [{"serviceAccountToken": {
            "audience": target.url,
            "expirationSeconds": target.token_seconds,
            "path": TOKEN_FILE,
        }}]},
    })
}

impl Normalized {
    /// Collect the files the Job's containers leave in `dir`: a volume mounted there in each of
    /// them, and a container that uploads them to `target` (this cluster's, when `None`) once
    /// they have exited. Both are part of the object, so they change its hash.
    pub fn collecting(
        mut self,
        dir: Option<&ResultsDir>,
        target: Option<&Target>,
        cfg: &Config,
    ) -> Result<Self, ManifestError> {
        let Some(dir) = dir else {
            return Ok(self);
        };
        if self.kind != WorkloadKind::Job {
            return Err(ManifestError::ResultsKind {
                kind: self.kind.kind(),
            });
        }
        let Some(collector) = &cfg.results else {
            return Err(ManifestError::NoCollector);
        };
        let target = target.cloned().unwrap_or_else(|| collector.host_target());
        let spec = self
            .object
            .pointer_mut(POD_SPEC)
            .and_then(Value::as_object_mut)
            .ok_or(ManifestError::NoTemplate {
                kind: WorkloadKind::Job.kind(),
                path: POD_SPEC.to_string(),
            })?;
        named(list(spec, "volumes")?, &format!("{POD_SPEC}/volumes"))?;
        for key in ["initContainers", "containers"] {
            let containers = list(spec, key)?;
            named(containers, &format!("{POD_SPEC}/{key}"))?;
            for (i, c) in containers.iter().enumerate() {
                let mounts = c.get("volumeMounts").and_then(Value::as_array);
                if let Some(j) = mounts.and_then(|m| {
                    m.iter()
                        .position(|m| m.get("name").and_then(Value::as_str) == Some(TOKEN_VOLUME))
                }) {
                    return Err(taken(
                        format!("{POD_SPEC}/{key}/{i}/volumeMounts/{j}/name"),
                        "a mount of crucible-results-token, the results collector's token,",
                    ));
                }
            }
        }
        let containers = list(spec, "containers")?;
        named(containers, &format!("{POD_SPEC}/containers"))?;
        let mut run_as = Map::new();
        for (i, c) in containers.iter_mut().enumerate() {
            let path = format!("{POD_SPEC}/containers/{i}");
            let c = c.as_object_mut().ok_or_else(|| ManifestError::Shape {
                path: path.clone(),
                expected: "an object",
            })?;
            if i == 0 {
                for key in ["runAsUser", "runAsGroup"] {
                    if let Some(id) = c.get("securityContext").and_then(|s| s.get(key)) {
                        run_as.insert(key.to_string(), id.clone());
                    }
                }
            }
            let mounts = c
                .entry("volumeMounts")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or_else(|| ManifestError::Shape {
                    path: format!("{path}/volumeMounts"),
                    expected: "an array",
                })?;
            let at = |m: &Value| {
                m.get("mountPath")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.trim_end_matches('/') == dir.as_str())
            };
            if let Some(j) = mounts.iter().position(at) {
                return Err(taken(
                    format!("{path}/volumeMounts/{j}/mountPath"),
                    "a mount at the results directory, where the server mounts its own volume,",
                ));
            }
            mounts.push(json!({"name": NAME, "mountPath": dir.as_str()}));
        }
        let volumes = list(spec, "volumes")?;
        volumes.push(json!({"name": NAME, "emptyDir": {}}));
        volumes.push(token_volume(&target));
        list(spec, "initContainers")?.push(container(collector, &target, run_as));
        self.server_changes.push(format!(
            "{POD_SPEC}: added the {NAME} volume at {}, the {NAME} container, which uploads the files there to this server when the Job's containers exit, and the {TOKEN_VOLUME} volume holding its token",
            dir.as_str()
        ));
        let grace = collector
            .upload_seconds
            .saturating_add(GRACE_MARGIN_SECONDS);
        let set = spec
            .get("terminationGracePeriodSeconds")
            .and_then(Value::as_u64);
        if set.is_none_or(|s| s < u64::from(grace)) {
            spec.insert("terminationGracePeriodSeconds".into(), json!(grace));
            self.server_changes.push(format!(
                "{POD_SPEC}/terminationGracePeriodSeconds: set to {grace}, the collector's upload window and a margin"
            ));
        }
        self.server_changes
            .extend(manifest::add_pull_secrets(spec, POD_SPEC, cfg)?);
        self.pod_sets = manifest::pod_sets_of(self.kind, &self.object)?;
        self.rehash();
        Ok(self)
    }
}

/// Whether a cluster of this version runs an init container that restarts always as a sidecar,
/// which Kubernetes does from 1.29.
pub fn runs_sidecars(major: &str, minor: &str) -> bool {
    let number = |s: &str| {
        s.trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse::<u32>()
            .ok()
    };
    match (number(major), number(minor)) {
        (Some(major), Some(minor)) => major > 1 || (major == 1 && minor >= 29),
        _ => false,
    }
}

/// Whether `pod` carries the collector.
pub fn collects(pod: &k8s_openapi::api::core::v1::Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .is_some_and(|l| l.iter().any(|c| c.name == NAME))
}

/// Where and how long the collector uploads.
#[derive(Debug, Clone)]
pub struct Upload {
    pub url: String,
    /// The address to connect to for the URL's host, in place of resolving it.
    pub address: Option<std::net::SocketAddr>,
    /// The file the kubelet keeps the pod's token for the server in.
    pub token: PathBuf,
    /// PEM certificates to trust the server's with.
    pub ca: Option<String>,
    pub window: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("reading the token {}: {source}", path.display())]
    Token {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("building the HTTP client: {0}")]
    Client(#[source] reqwest::Error),
    #[error("archiving the files: {0}")]
    Archive(#[source] io::Error),
    #[error("sending the files: {0}")]
    Send(#[source] reqwest::Error),
    #[error("the server answered HTTP {status}: {error}")]
    Answered { status: u16, error: String },
    #[error("the server stored an archive with digest {stored}, not the {sent} sent")]
    Digest { stored: String, sent: String },
    #[error("the archiver stopped: {0}")]
    Join(String),
}

impl UploadError {
    /// Whether the same upload may succeed if tried again.
    fn transient(&self) -> bool {
        match self {
            Self::Token { .. } | Self::Send(_) | Self::Digest { .. } | Self::Join(_) => true,
            Self::Answered { status, .. } => *status >= 500 && *status != 507,
            Self::Client(_) | Self::Archive(_) => false,
        }
    }
}

const CHUNK: usize = 256 * 1024;

/// The archive's bytes in chunks for the request body, and their digest and length.
struct Chunks {
    tx: tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>,
    pending: Vec<u8>,
    hash: Sha256,
    bytes: u64,
}

impl Chunks {
    fn send(&mut self, chunk: Vec<u8>) -> io::Result<()> {
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the request ended"))
    }
}

impl Write for Chunks {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hash.update(buf);
        self.bytes += u64::try_from(buf.len()).unwrap_or(u64::MAX);
        self.pending.extend_from_slice(buf);
        if self.pending.len() >= CHUNK {
            let chunk = std::mem::replace(&mut self.pending, Vec::with_capacity(CHUNK));
            self.send(chunk)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let chunk = std::mem::take(&mut self.pending);
            self.send(chunk)?;
        }
        Ok(())
    }
}

/// What the server stored.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct Receipt {
    pub files: usize,
    pub bytes: u64,
    pub sha256: String,
    pub archive_bytes: u64,
}

/// Sends the files under `dir` to the server once.
pub async fn send(
    client: &reqwest::Client,
    dir: &Path,
    upload: &Upload,
) -> Result<Receipt, UploadError> {
    let token = tokio::fs::read_to_string(&upload.token)
        .await
        .map_err(|source| UploadError::Token {
            path: upload.token.clone(),
            source,
        })?;
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(8);
    let dir = dir.to_path_buf();
    let archiver = tokio::task::spawn_blocking(move || {
        let walked = Directory::walk(&dir);
        let mut line = serde_json::to_vec(&walked.manifest)?;
        line.push(b'\n');
        let mut chunks = Chunks {
            tx,
            pending: Vec::with_capacity(CHUNK),
            hash: Sha256::new(),
            bytes: 0,
        };
        chunks.send(line)?;
        let archived = walked.archive(&mut chunks).and_then(|()| chunks.flush());
        if let Err(e) = archived {
            let _ = chunks
                .tx
                .blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            return Err(e);
        }
        Ok(hex::encode(chunks.hash.finalize()))
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let sent = client
        .post(&upload.url)
        .bearer_auth(token.trim())
        .header("content-type", "application/octet-stream")
        .body(reqwest::Body::wrap_stream(body))
        .send()
        .await;
    let digest = match archiver
        .await
        .map_err(|e| UploadError::Join(e.to_string()))?
    {
        Ok(digest) => Some(digest),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => None,
        Err(e) => return Err(UploadError::Archive(e)),
    };
    let response = sent.map_err(UploadError::Send)?;
    let status = response.status();
    let text = response.text().await.map_err(UploadError::Send)?;
    let answered = |error: String| UploadError::Answered {
        status: status.as_u16(),
        error,
    };
    if !status.is_success() {
        let error = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
            .unwrap_or(text);
        return Err(answered(error));
    }
    let receipt: Receipt = serde_json::from_str(&text)
        .map_err(|e| answered(format!("an answer that is no receipt: {e}")))?;
    match digest {
        Some(sent) if sent == receipt.sha256 => Ok(receipt),
        sent => Err(UploadError::Digest {
            stored: receipt.sha256,
            sent: sent.unwrap_or_default(),
        }),
    }
}

/// Waits for SIGTERM, which the kubelet sends once the pod's own containers have exited, then
/// uploads the files under `dir`, trying again within the upload window while the failure is
/// one that may pass.
pub async fn collect(dir: PathBuf, upload: Upload) -> Result<Receipt, UploadError> {
    let mut term = signal(SignalKind::terminate()).map_err(UploadError::Archive)?;
    term.recv().await;
    let deadline = Instant::now() + upload.window;
    let client = client(&upload)?;
    let mut pause = Duration::from_secs(1);
    loop {
        let error = match send(&client, &dir, &upload).await {
            Ok(receipt) => {
                tracing::info!(files = receipt.files, bytes = receipt.bytes, sha256 = %receipt.sha256, "results uploaded");
                return Ok(receipt);
            }
            Err(error) => error,
        };
        if !error.transient() || Instant::now() + pause >= deadline {
            return Err(error);
        }
        tracing::warn!(%error, retry_in = ?pause, "results upload failed; trying again");
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(30));
    }
}

/// The HTTP client an upload is sent with: trusting its CA, and connecting to its address.
pub fn client(upload: &Upload) -> Result<reqwest::Client, UploadError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Duration::from_secs(30));
    if let Some(pem) = &upload.ca {
        for cert in
            reqwest::Certificate::from_pem_bundle(pem.as_bytes()).map_err(UploadError::Client)?
        {
            builder = builder.add_root_certificate(cert);
        }
    }
    if let Some(address) = upload.address
        && let Some(host) = reqwest::Url::parse(&upload.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
    {
        builder = builder.resolve(&host, address);
    }
    builder.build().map_err(UploadError::Client)
}

#[cfg(test)]
mod tests {
    use crate::caller::{Caller, QueueName};
    use crate::collector::*;
    use crate::config::PullSecret;
    use crate::manifest::normalize;

    fn collecting_cfg() -> Config {
        Config {
            results: Some(Collector::for_test(
                "quay.io/crucible/crucible-kueue:1",
                4096,
            )),
            ..Config::default()
        }
    }

    fn job(pod: Value) -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "bench"},
            "spec": {"template": {"spec": pod}},
        })
    }

    fn bench() -> Value {
        job(json!({
            "restartPolicy": "Never",
            "containers": [{
                "name": "main",
                "image": "ubi9",
                "resources": {"requests": {"cpu": "2", "memory": "1Gi"}},
            }],
        }))
    }

    fn planned(manifest: Value, dir: &str, cfg: &Config) -> Result<Normalized, ManifestError> {
        let queue = QueueName::parse("gpu").unwrap();
        normalize(manifest, &Caller::for_test(), &queue, cfg)?.collecting(
            Some(&ResultsDir::parse(dir)?),
            None,
            cfg,
        )
    }

    #[tokio::test]
    async fn a_guest_jobs_collector_uploads_to_its_environment_at_this_servers_address() {
        let mut collector = Collector::for_test("quay.io/crucible/crucible-kueue:1", 4096);
        collector.url = url::Url::parse("http://localhost:8850").unwrap();
        let target = collector
            .guest_target("team-a", "rp-1a2b3c4d", Duration::from_secs(43_200))
            .await
            .unwrap();
        let upload = "http://localhost:8850/results/upload/team-a/rp-1a2b3c4d";
        assert_eq!(target.url, upload);
        let address = target.address.unwrap();
        assert!(
            address.ip().is_loopback() && address.port() == 8850,
            "{address}"
        );
        assert_eq!(target.token_seconds, 43_200 + 600 + 30);

        let cfg = Config {
            results: Some(collector),
            ..Config::default()
        };
        let n = normalize(
            bench(),
            &Caller::for_test(),
            &QueueName::parse("gpu").unwrap(),
            &cfg,
        )
        .unwrap()
        .collecting(
            Some(&ResultsDir::parse("/out").unwrap()),
            Some(&target),
            &cfg,
        )
        .unwrap();
        let spec = n.object.pointer(POD_SPEC).unwrap();
        assert_eq!(
            spec["volumes"][1]["projected"]["sources"][0]["serviceAccountToken"],
            json!({"audience": upload, "expirationSeconds": 43_830, "path": "token"})
        );
        let command = spec["initContainers"][0]["command"].as_array().unwrap();
        assert_eq!(command[5], upload);
        assert_eq!(
            command[command.len() - 2..],
            [json!("--address"), json!(address.to_string())]
        );

        let mut literal = Collector::for_test("i", 1);
        literal.url = url::Url::parse("http://10.0.0.7:8850").unwrap();
        let target = literal
            .guest_target("team-a", "rp", Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(target.address, None, "an address needs no resolving");
    }

    #[test]
    fn a_job_gets_the_volume_in_its_containers_and_the_collector_as_a_sidecar() {
        let n = planned(bench(), "/work/out/", &collecting_cfg()).unwrap();
        let spec = n.object.pointer(POD_SPEC).unwrap();
        let upload = "https://crucible-kueue.crucible-system.svc.cluster.local:8850/results/upload";
        assert_eq!(
            spec["volumes"],
            json!([
                {"name": "crucible-results", "emptyDir": {}},
                {"name": "crucible-results-token", "projected": {"sources": [{"serviceAccountToken": {
                    "audience": upload, "expirationSeconds": 3600, "path": "token"}}]}},
            ])
        );
        assert_eq!(
            spec["containers"][0]["volumeMounts"],
            json!([{"name": "crucible-results", "mountPath": "/work/out"}])
        );
        assert_eq!(spec["terminationGracePeriodSeconds"], 630);
        assert_eq!(
            spec["initContainers"],
            json!([{
                "name": "crucible-results",
                "image": "quay.io/crucible/crucible-kueue:1",
                "restartPolicy": "Always",
                "command": [
                    "crucible-kueue", "collect", "--dir", "/crucible-results", "--url", upload,
                    "--token", "/var/run/secrets/crucible-results/token", "--seconds", "600",
                ],
                "volumeMounts": [
                    {"name": "crucible-results", "mountPath": "/crucible-results", "readOnly": true},
                    {"name": "crucible-results-token", "mountPath": "/var/run/secrets/crucible-results", "readOnly": true},
                ],
                "resources": {
                    "requests": {"cpu": "10m", "memory": "32Mi"},
                    "limits": {"cpu": "1", "memory": "128Mi"},
                },
                "securityContext": {
                    "allowPrivilegeEscalation": false,
                    "capabilities": {"drop": ["ALL"]},
                    "readOnlyRootFilesystem": true,
                    "runAsNonRoot": true,
                    "seccompProfile": {"type": "RuntimeDefault"},
                },
            }])
        );
        assert_eq!(
            n.server_changes,
            [
                "/spec/template/spec: added the crucible-results volume at /work/out, the crucible-results container, which uploads the files there to this server when the Job's containers exit, and the crucible-results-token volume holding its token",
                "/spec/template/spec/terminationGracePeriodSeconds: set to 630, the collector's upload window and a margin",
            ]
        );
    }

    #[test]
    fn a_longer_grace_period_is_kept_and_the_ca_reaches_the_collector() {
        let mut m = bench();
        m["spec"]["template"]["spec"]["terminationGracePeriodSeconds"] = json!(3600);
        let mut cfg = collecting_cfg();
        if let Some(c) = cfg.results.as_mut() {
            c.ca = Some("-----BEGIN CERTIFICATE-----".into());
        }
        let n = planned(m, "/out", &cfg).unwrap();
        let spec = n.object.pointer(POD_SPEC).unwrap();
        assert_eq!(spec["terminationGracePeriodSeconds"], 3600);
        assert_eq!(n.server_changes.len(), 1, "{:?}", n.server_changes);
        assert_eq!(
            spec["initContainers"][0]["env"],
            json!([{"name": "CRUCIBLE_RESULTS_CA", "value": "-----BEGIN CERTIFICATE-----"}])
        );
    }

    #[test]
    fn a_container_may_not_mount_the_collectors_token() {
        let mut m = bench();
        m["spec"]["template"]["spec"]["containers"][0]["volumeMounts"] =
            json!([{"name": "crucible-results-token", "mountPath": "/steal"}]);
        let cfg = collecting_cfg();
        let queue = QueueName::parse("gpu").unwrap();
        let n = normalize(m, &Caller::for_test(), &queue, &cfg);
        let refused = match n {
            Ok(n) => n
                .collecting(Some(&ResultsDir::parse("/out").unwrap()), None, &cfg)
                .unwrap_err(),
            Err(e) => e,
        };
        assert!(
            refused.to_string().contains("crucible-results-token"),
            "{refused}"
        );
    }

    #[test]
    fn the_collector_is_part_of_the_plan_hash_and_the_requests() {
        let cfg = collecting_cfg();
        let queue = QueueName::parse("gpu").unwrap();
        let plain = normalize(bench(), &Caller::for_test(), &queue, &cfg).unwrap();
        assert_eq!(
            plain
                .clone()
                .collecting(None, None, &cfg)
                .unwrap()
                .plan_hash,
            plain.plan_hash
        );
        let a = planned(bench(), "/out", &cfg).unwrap();
        let b = planned(bench(), "/other", &cfg).unwrap();
        assert_ne!(a.plan_hash, plain.plan_hash);
        assert_ne!(a.plan_hash, b.plan_hash);
        assert_eq!(
            a.plan_hash,
            planned(bench(), "/out", &cfg).unwrap().plan_hash
        );
        let exposed = planned(bench(), "/out", &cfg)
            .unwrap()
            .exposing(&[8000])
            .unwrap();
        assert_ne!(exposed.plan_hash, a.plan_hash);
        assert_eq!(
            exposed.plan_hash,
            normalize(bench(), &Caller::for_test(), &queue, &cfg)
                .unwrap()
                .exposing(&[8000])
                .unwrap()
                .collecting(Some(&ResultsDir::parse("/out").unwrap()), None, &cfg)
                .unwrap()
                .plan_hash
        );

        let q = |s: &str| kube_quantity::ParsedQuantity::try_from(s).unwrap();
        let requests = a.total_requests();
        assert_eq!(requests["cpu"], q("2010m"));
        assert_eq!(requests["memory"], q("1056Mi"));
    }

    #[test]
    fn the_collector_runs_as_the_first_containers_user() {
        let mut m = bench();
        m["spec"]["template"]["spec"]["containers"][0]["securityContext"] =
            json!({"runAsUser": 1000, "runAsGroup": 3000, "runAsNonRoot": true});
        let n = planned(m, "/out", &collecting_cfg()).unwrap();
        assert_eq!(
            n.object
                .pointer(&format!("{POD_SPEC}/initContainers/0/securityContext")),
            Some(&json!({
                "allowPrivilegeEscalation": false,
                "capabilities": {"drop": ["ALL"]},
                "readOnlyRootFilesystem": true,
                "runAsNonRoot": true,
                "seccompProfile": {"type": "RuntimeDefault"},
                "runAsUser": 1000,
                "runAsGroup": 3000,
            }))
        );
    }

    #[test]
    fn every_container_gets_the_mount_and_the_collector_starts_after_the_jobs_own_init() {
        let m = job(json!({
            "restartPolicy": "Never",
            "initContainers": [{"name": "setup", "image": "ubi9"}],
            "volumes": [{"name": "scratch", "emptyDir": {}}],
            "containers": [
                {"name": "a", "image": "ubi9", "volumeMounts": [{"name": "scratch", "mountPath": "/scratch"}]},
                {"name": "b", "image": "ubi9"},
            ],
        }));
        let n = planned(m, "/out", &collecting_cfg()).unwrap();
        let spec = n.object.pointer(POD_SPEC).unwrap();
        let names = |list: &str| -> Vec<&str> {
            spec[list]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect()
        };
        assert_eq!(names("initContainers"), ["setup", "crucible-results"]);
        assert_eq!(
            names("volumes"),
            ["scratch", "crucible-results", "crucible-results-token"]
        );
        assert_eq!(
            spec["containers"][0]["volumeMounts"],
            json!([
                {"name": "scratch", "mountPath": "/scratch"},
                {"name": "crucible-results", "mountPath": "/out"},
            ])
        );
        assert_eq!(
            spec["containers"][1]["volumeMounts"],
            json!([{"name": "crucible-results", "mountPath": "/out"}])
        );
        assert_eq!(spec["initContainers"][0].get("volumeMounts"), None);
    }

    #[test]
    fn the_collectors_image_gets_the_pull_secret_its_registry_needs() {
        let cfg = Config {
            pull_secrets: vec![PullSecret::parse("quay-pull=quay.io/crucible").unwrap()],
            ..collecting_cfg()
        };
        let n = planned(bench(), "/out", &cfg).unwrap();
        assert_eq!(
            n.object.pointer(&format!("{POD_SPEC}/imagePullSecrets")),
            Some(&json!([{"name": "quay-pull"}]))
        );
        assert_eq!(n.server_changes.len(), 3);
        assert!(
            n.server_changes[2].contains("added quay-pull"),
            "{:?}",
            n.server_changes
        );
    }

    #[test]
    fn names_and_mounts_the_collector_takes_are_refused() {
        let cfg = collecting_cfg();
        let mut volume = bench();
        volume["spec"]["template"]["spec"]["volumes"] =
            json!([{"name": "crucible-results", "emptyDir": {}}]);
        let mut named = bench();
        named["spec"]["template"]["spec"]["containers"][0]["name"] = json!("crucible-results");
        let mut init = bench();
        init["spec"]["template"]["spec"]["initContainers"] =
            json!([{"name": "crucible-results", "image": "ubi9"}]);
        let mut mounted = bench();
        mounted["spec"]["template"]["spec"]["volumes"] = json!([{"name": "v", "emptyDir": {}}]);
        mounted["spec"]["template"]["spec"]["containers"][0]["volumeMounts"] =
            json!([{"name": "v", "mountPath": "/out/"}]);
        for (manifest, path) in [
            (volume, "/spec/template/spec/volumes/0/name"),
            (named, "/spec/template/spec/containers/0/name"),
            (init, "/spec/template/spec/initContainers/0/name"),
            (
                mounted,
                "/spec/template/spec/containers/0/volumeMounts/0/mountPath",
            ),
        ] {
            match planned(manifest, "/out", &cfg) {
                Err(ManifestError::Forbidden { path: got, .. }) => assert_eq!(got, path),
                other => panic!("{path}: {other:?}"),
            }
        }
        assert_eq!(
            planned(bench(), "/out", &cfg)
                .and_then(|n| planned(n.object, "/out", &cfg))
                .unwrap_err()
                .to_string(),
            "/spec/template/spec/volumes/0/name: the name crucible-results, which the results collector takes, is not allowed"
        );
    }

    #[test]
    fn results_take_a_job_on_a_server_with_a_collector() {
        let deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "serve"},
            "spec": {"template": {"spec": {"containers": [{"name": "m", "image": "ubi9"}]}}},
        });
        assert_eq!(
            planned(deployment, "/out", &collecting_cfg()).unwrap_err(),
            ManifestError::ResultsKind { kind: "Deployment" }
        );
        assert_eq!(
            planned(bench(), "/out", &Config::default()).unwrap_err(),
            ManifestError::NoCollector
        );
    }

    #[test]
    fn sidecars_run_from_kubernetes_1_29() {
        for (major, minor) in [("1", "29"), ("1", "33+"), ("2", "0")] {
            assert!(runs_sidecars(major, minor), "{major}.{minor}");
        }
        for (major, minor) in [("1", "28"), ("1", "28+"), ("1", ""), ("", "30")] {
            assert!(!runs_sidecars(major, minor), "{major}.{minor}");
        }
    }

    #[test]
    fn a_results_directory_is_an_absolute_path_below_the_root() {
        for (raw, want) in [
            ("/out", "/out"),
            ("/work/out/", "/work/out"),
            ("//work//out", "/work/out"),
        ] {
            assert_eq!(ResultsDir::parse(raw).unwrap().as_str(), want);
        }
        for bad in ["", "/", "out", "./out", "/work/../etc", "/work/./out/.."] {
            assert_eq!(
                ResultsDir::parse(bad),
                Err(ManifestError::ResultsDir {
                    got: bad.to_string()
                }),
                "{bad}"
            );
        }
    }
}
