//! The server's results store: one directory per Job, keyed by where the Job is (a namespace of
//! this cluster, or a namespace of an environment's guest), its name and its uid, holding each
//! pod's archive and the record of what became of its upload. A Job's files live exactly as long
//! as the Job: [`Store::sweep`] removes those of a Job that is gone or was recreated, and those
//! of every Job in an environment that is gone or was recreated.
//!
//! Uploads in progress are kept apart, by id, until they are published or abandoned. Once a pod's
//! files are collected nothing replaces them. A namespace's archives, its environments' and the
//! room its open uploads may take stay within its quota.

use crate::config::GuestApi;
use crate::results::{Damaged, Manifest, Receipt, verify};
use k8s_openapi::api::batch::v1::Job;
use kube::Api;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const ARCHIVE: &str = ".tar.gz";
const RECORD: &str = ".json";
const TEMP: &str = ".part";
const OPEN: &str = "upload.json";
const ASSEMBLED: &str = "archive";

/// The most parts an upload is sent in.
pub const MAX_PARTS: u64 = 10_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{what} {got:?} is not a Kubernetes name")]
pub struct BadName {
    what: &'static str,
    got: String,
}

fn name(what: &'static str, got: &str) -> Result<String, BadName> {
    let fine = !got.is_empty()
        && got.len() <= 253
        && got != "."
        && got != ".."
        && got
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    match fine {
        true => Ok(got.to_string()),
        false => Err(BadName {
            what,
            got: got.to_string(),
        }),
    }
}

const NAMESPACES: &str = "namespaces";
const ENVIRONMENTS: &str = "environments";
const UPLOADS: &str = "uploads";

/// An LLMWorkloadEnvironment, by the namespace it is in, its name and its uid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawEnvironment", into = "RawEnvironment")]
pub struct EnvironmentKey {
    home: String,
    name: String,
    uid: String,
}

#[derive(Serialize, Deserialize)]
struct RawEnvironment {
    home: String,
    name: String,
    uid: String,
}

impl TryFrom<RawEnvironment> for EnvironmentKey {
    type Error = BadName;

    fn try_from(raw: RawEnvironment) -> Result<Self, BadName> {
        Self::new(&raw.home, &raw.name, &raw.uid)
    }
}

impl From<EnvironmentKey> for RawEnvironment {
    fn from(key: EnvironmentKey) -> Self {
        Self {
            home: key.home,
            name: key.name,
            uid: key.uid,
        }
    }
}

impl EnvironmentKey {
    pub fn new(home: &str, name_: &str, uid: &str) -> Result<Self, BadName> {
        Ok(Self {
            home: name("namespace", home)?,
            name: name("environment", name_)?,
            uid: name("uid", uid)?,
        })
    }

    pub fn home(&self) -> &str {
        &self.home
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn uid(&self) -> &str {
        &self.uid
    }
}

/// One Job's place in the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawJob", into = "RawJob")]
pub struct JobKey {
    environment: Option<EnvironmentKey>,
    namespace: String,
    job: String,
    uid: String,
}

#[derive(Serialize, Deserialize)]
struct RawJob {
    environment: Option<EnvironmentKey>,
    namespace: String,
    job: String,
    uid: String,
}

impl TryFrom<RawJob> for JobKey {
    type Error = BadName;

    fn try_from(raw: RawJob) -> Result<Self, BadName> {
        let key = Self::new(&raw.namespace, &raw.job, &raw.uid)?;
        Ok(Self {
            environment: raw.environment,
            ..key
        })
    }
}

impl From<JobKey> for RawJob {
    fn from(key: JobKey) -> Self {
        Self {
            environment: key.environment,
            namespace: key.namespace,
            job: key.job,
            uid: key.uid,
        }
    }
}

impl JobKey {
    pub fn new(namespace: &str, job: &str, uid: &str) -> Result<Self, BadName> {
        Ok(Self {
            environment: None,
            namespace: name("namespace", namespace)?,
            job: name("Job", job)?,
            uid: name("uid", uid)?,
        })
    }

    /// A Job in namespace `namespace` of `environment`'s guest.
    pub fn in_environment(
        environment: EnvironmentKey,
        namespace: &str,
        job: &str,
        uid: &str,
    ) -> Result<Self, BadName> {
        Ok(Self {
            environment: Some(environment),
            ..Self::new(namespace, job, uid)?
        })
    }

    pub fn environment(&self) -> Option<&EnvironmentKey> {
        self.environment.as_ref()
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn job(&self) -> &str {
        &self.job
    }

    /// The namespace of this cluster whose quota the Job's files count against: an environment's
    /// count against the namespace the environment is in.
    pub fn charged_to(&self) -> &str {
        self.environment
            .as_ref()
            .map_or(self.namespace.as_str(), |e| e.home.as_str())
    }
}

/// A pod's name, checked to be one path component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PodName(String);

impl TryFrom<String> for PodName {
    type Error = BadName;

    fn try_from(raw: String) -> Result<Self, BadName> {
        Self::parse(&raw)
    }
}

impl From<PodName> for String {
    fn from(pod: PodName) -> Self {
        pod.0
    }
}

impl PodName {
    pub fn parse(raw: &str) -> Result<Self, BadName> {
        name("pod", raw).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An upload's id: 128 random bits in hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadId(String);

impl UploadId {
    fn new() -> io::Result<Self> {
        let mut bytes = [0u8; 16];
        crucible_crypto::fill_random(&mut bytes).map_err(io::Error::other)?;
        Ok(Self(hex::encode(bytes)))
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let fine = raw.len() == 32
            && raw
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        fine.then(|| Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What became of one pod's upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Outcome {
    /// The archive is stored; `sha256` and `archive_bytes` are of the gzipped tar.
    Collected { sha256: String, archive_bytes: u64 },
    /// The server would not take the files; nothing is stored.
    Refused { reason: String },
    /// The upload did not match its manifest; nothing is stored.
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    #[serde(flatten)]
    pub outcome: Outcome,
    pub manifest: Manifest,
    pub stored_at: String,
}

impl Stored {
    pub fn new(outcome: Outcome, manifest: Manifest) -> Self {
        Self {
            outcome,
            manifest,
            stored_at: jiff::Timestamp::now().to_string(),
        }
    }

    /// The receipt of collected files.
    pub fn receipt(&self) -> Option<Receipt> {
        match &self.outcome {
            Outcome::Collected {
                sha256,
                archive_bytes,
            } => Some(Receipt {
                files: self.manifest.files.len(),
                bytes: self.manifest.bytes(),
                sha256: sha256.clone(),
                archive_bytes: *archive_bytes,
            }),
            _ => None,
        }
    }
}

/// An upload in progress: the pod that opened it, and what it may hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open {
    pub key: JobKey,
    pub pod: PodName,
    pub pod_uid: String,
    /// The audience the pod's token was reviewed for.
    pub audience: String,
    /// The hex SHA-256 of the token the upload was opened with.
    pub token_sha256: String,
    pub manifest: Manifest,
    pub part_bytes: u64,
    pub max_parts: u32,
    /// Seconds since the Unix epoch.
    pub opened: u64,
}

impl Open {
    /// The parts an archive of `manifest` is sent in: their size, and the most of them.
    pub fn parts_of(manifest: &Manifest) -> (u64, u32) {
        let cap = manifest.archive_cap();
        let part_bytes = crate::results::PART_BYTES.max(cap.div_ceil(MAX_PARTS));
        let parts = cap.div_ceil(part_bytes).clamp(1, MAX_PARTS);
        (part_bytes, u32::try_from(parts).unwrap_or(u32::MAX))
    }

    /// The most bytes the upload's parts may take.
    pub fn reserved(&self) -> u64 {
        self.part_bytes.saturating_mul(u64::from(self.max_parts))
    }
}

/// What [`Store::begin`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    Opened(UploadId),
    /// The pod's files are already collected.
    Collected(Stored),
    /// The upload would take the namespace past its quota.
    OverQuota {
        namespace: String,
        used: u64,
        wanted: u64,
        limit: u64,
    },
}

/// Why [`Store::assemble`] made no archive.
#[derive(Debug, thiserror::Error)]
pub enum Unassembled {
    #[error(transparent)]
    Damaged(#[from] Damaged),
    #[error("{0}")]
    Storage(#[from] io::Error),
}

/// An upload's parts joined into one archive that matches its manifest.
#[derive(Debug)]
pub struct Assembled {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    /// Held while a record, a publication or an upload's reservation is decided.
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl PartialEq for Store {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
    }
}

impl Eq for Store {}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            lock: Arc::default(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fails unless the store's directory exists, or can be made, and takes a file.
    pub async fn check(&self) -> io::Result<()> {
        tokio::fs::create_dir_all(&self.root).await?;
        let probe = self.root.join(format!(".probe{TEMP}"));
        tokio::fs::write(&probe, b"").await?;
        tokio::fs::remove_file(&probe).await
    }

    fn environments(&self) -> PathBuf {
        self.root.join(ENVIRONMENTS)
    }

    fn environment_dir(&self, env: &EnvironmentKey) -> PathBuf {
        self.environments()
            .join(&env.home)
            .join(&env.name)
            .join(&env.uid)
    }

    /// The directory the Jobs of `key`'s namespace are in.
    fn namespace_dir(&self, key: &JobKey) -> PathBuf {
        match &key.environment {
            None => self.root.join(NAMESPACES),
            Some(env) => self.environment_dir(env),
        }
        .join(&key.namespace)
    }

    fn dir(&self, key: &JobKey) -> PathBuf {
        self.namespace_dir(key).join(&key.job).join(&key.uid)
    }

    fn file(&self, key: &JobKey, pod: &PodName, suffix: &str) -> PathBuf {
        self.dir(key).join(format!("{}{suffix}", pod.0))
    }

    /// Where a collected pod's archive is.
    pub fn archive(&self, key: &JobKey, pod: &PodName) -> PathBuf {
        self.file(key, pod, ARCHIVE)
    }

    async fn write_record(&self, key: &JobKey, pod: &PodName, stored: &Stored) -> io::Result<()> {
        tokio::fs::create_dir_all(self.dir(key)).await?;
        let temp = self.file(key, pod, &format!("{RECORD}{TEMP}"));
        tokio::fs::write(&temp, serde_json::to_vec(stored)?).await?;
        tokio::fs::rename(&temp, self.file(key, pod, RECORD)).await
    }

    async fn collected(&self, key: &JobKey, pod: &PodName) -> io::Result<Option<Stored>> {
        Ok(self
            .read(key, pod)
            .await?
            .filter(|s| matches!(s.outcome, Outcome::Collected { .. })))
    }

    /// Records what became of `pod`'s upload, unless its files are already collected; answers
    /// the record in force.
    pub async fn record(&self, key: &JobKey, pod: &PodName, stored: &Stored) -> io::Result<Stored> {
        let _held = self.lock.lock().await;
        if let Some(collected) = self.collected(key, pod).await? {
            return Ok(collected);
        }
        self.write_record(key, pod, stored).await?;
        Ok(stored.clone())
    }

    /// Makes `archive` the pod's collected files, or removes it when they are already collected;
    /// answers the record in force.
    pub async fn publish(
        &self,
        key: &JobKey,
        pod: &PodName,
        archive: &Path,
        stored: &Stored,
    ) -> io::Result<Stored> {
        let _held = self.lock.lock().await;
        if let Some(collected) = self.collected(key, pod).await? {
            tokio::fs::remove_file(archive).await?;
            return Ok(collected);
        }
        tokio::fs::create_dir_all(self.dir(key)).await?;
        tokio::fs::rename(archive, self.archive(key, pod)).await?;
        self.write_record(key, pod, stored).await?;
        Ok(stored.clone())
    }

    pub async fn read(&self, key: &JobKey, pod: &PodName) -> io::Result<Option<Stored>> {
        match tokio::fs::read(self.file(key, pod, RECORD)).await {
            Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The pods of the Job that have a record.
    pub async fn pods(&self, key: &JobKey) -> io::Result<Vec<PodName>> {
        let mut pods = Vec::new();
        let mut entries = match tokio::fs::read_dir(self.dir(key)).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(pods),
            Err(e) => return Err(e),
        };
        while let Some(entry) = entries.next_entry().await? {
            let file = entry.file_name();
            if let Some(pod) = file.to_str().and_then(|f| f.strip_suffix(RECORD))
                && let Ok(pod) = PodName::parse(pod)
            {
                pods.push(pod);
            }
        }
        pods.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(pods)
    }

    fn uploads(&self) -> PathBuf {
        self.root.join(UPLOADS)
    }

    fn upload_dir(&self, id: &UploadId) -> PathBuf {
        self.uploads().join(&id.0)
    }

    fn part_path(&self, id: &UploadId, part: u32) -> PathBuf {
        self.upload_dir(id).join(format!("{part:05}"))
    }

    /// Every upload in progress that can be read.
    async fn open_uploads(&self) -> io::Result<Vec<(UploadId, Open)>> {
        let mut open = Vec::new();
        for dir in subdirs(&self.uploads()).await? {
            if let Some(id) = UploadId::parse(&dir)
                && let Ok(Some(upload)) = self.upload(&id).await
            {
                open.push((id, upload));
            }
        }
        Ok(open)
    }

    /// The bytes namespace `namespace` holds: its archives, its environments', and the most its
    /// open uploads may take.
    pub async fn used(&self, namespace: &str) -> io::Result<u64> {
        let dirs = [
            self.root.join(NAMESPACES).join(namespace),
            self.environments().join(namespace),
        ];
        let stored = tokio::task::spawn_blocking(move || {
            dirs.iter().try_fold(0u64, |sum, dir| {
                archive_bytes(dir).map(|bytes| sum.saturating_add(bytes))
            })
        })
        .await
        .map_err(|e| io::Error::other(e.to_string()))??;
        let open = self
            .open_uploads()
            .await?
            .iter()
            .filter(|(_, u)| u.key.charged_to() == namespace)
            .fold(0u64, |sum, (_, u)| sum.saturating_add(u.reserved()));
        Ok(stored.saturating_add(open))
    }

    /// Opens an upload, in place of any other the same pod opened, when the pod's files are not
    /// collected and its namespace has room for it under `quota` bytes.
    pub async fn begin(&self, open: &Open, quota: u64) -> io::Result<Begin> {
        let _held = self.lock.lock().await;
        if let Some(collected) = self.collected(&open.key, &open.pod).await? {
            return Ok(Begin::Collected(collected));
        }
        for (id, other) in self.open_uploads().await? {
            if other.key == open.key && other.pod == open.pod {
                remove_all(&self.upload_dir(&id)).await?;
            }
        }
        let namespace = open.key.charged_to();
        let used = self.used(namespace).await?;
        if used.saturating_add(open.reserved()) > quota {
            return Ok(Begin::OverQuota {
                namespace: namespace.to_string(),
                used,
                wanted: open.reserved(),
                limit: quota,
            });
        }
        let id = UploadId::new()?;
        let dir = self.upload_dir(&id);
        tokio::fs::create_dir_all(&dir).await?;
        let temp = dir.join(format!("{OPEN}{TEMP}"));
        tokio::fs::write(&temp, serde_json::to_vec(open)?).await?;
        tokio::fs::rename(&temp, dir.join(OPEN)).await?;
        Ok(Begin::Opened(id))
    }

    pub async fn upload(&self, id: &UploadId) -> io::Result<Option<Open>> {
        match tokio::fs::read(self.upload_dir(id).join(OPEN)).await {
            Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// A new file for part `part` of upload `id`, which [`Store::keep_part`] makes the part.
    pub async fn part_file(
        &self,
        id: &UploadId,
        part: u32,
    ) -> io::Result<(PathBuf, tokio::fs::File)> {
        loop {
            let path = self
                .upload_dir(id)
                .join(format!("{part:05}.{}{TEMP}", nanos()));
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
            {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Makes `received` part `part` of upload `id`, replacing any earlier copy of it.
    pub async fn keep_part(&self, id: &UploadId, part: u32, received: &Path) -> io::Result<()> {
        tokio::fs::rename(received, self.part_path(id, part)).await
    }

    /// The parts upload `id` holds, by number, with their lengths.
    pub async fn parts(&self, id: &UploadId) -> io::Result<Vec<(u32, u64)>> {
        let mut parts = Vec::new();
        let mut entries = tokio::fs::read_dir(self.upload_dir(id)).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let number = name
                .to_str()
                .filter(|n| n.len() == 5 && n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse::<u32>().ok());
            if let Some(number) = number {
                parts.push((number, entry.metadata().await?.len()));
            }
        }
        parts.sort_unstable();
        Ok(parts)
    }

    /// Joins parts 1 to `parts` of upload `id` into one archive and checks it against
    /// `manifest`.
    pub async fn assemble(
        &self,
        id: &UploadId,
        parts: u32,
        manifest: &Manifest,
    ) -> Result<Assembled, Unassembled> {
        let sources: Vec<PathBuf> = (1..=parts).map(|n| self.part_path(id, n)).collect();
        let path = self
            .upload_dir(id)
            .join(format!("{ASSEMBLED}.{}{TEMP}", nanos()));
        let manifest = manifest.clone();
        tokio::task::spawn_blocking(move || {
            let out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            let mut joined = Joined {
                sources: sources.into_iter(),
                current: None,
                out: io::BufWriter::with_capacity(1 << 20, out),
                hash: Sha256::new(),
                bytes: 0,
                failed: None,
            };
            let verified = verify(&mut joined, &manifest);
            if let Some(error) = joined.failed.take() {
                return Err(Unassembled::Storage(error));
            }
            verified?;
            let out = joined.out.into_inner().map_err(|e| e.into_error())?;
            out.sync_all()?;
            Ok(Assembled {
                path,
                sha256: hex::encode(joined.hash.finalize()),
                bytes: joined.bytes,
            })
        })
        .await
        .map_err(|e| Unassembled::Storage(io::Error::other(e.to_string())))?
    }

    /// Drops upload `id` and its parts.
    pub async fn abort(&self, id: &UploadId) -> io::Result<()> {
        remove_all(&self.upload_dir(id)).await?;
        prune(vec![self.uploads()]).await;
        Ok(())
    }

    /// Removes everything stored for the Job.
    pub async fn forget(&self, key: &JobKey) -> io::Result<()> {
        remove_all(&self.dir(key)).await?;
        let mut parents = vec![
            self.namespace_dir(key).join(&key.job),
            self.namespace_dir(key),
        ];
        match &key.environment {
            None => parents.push(self.root.join(NAMESPACES)),
            Some(env) => parents.extend(self.environment_parents(env)),
        }
        prune(parents).await;
        Ok(())
    }

    /// Removes everything stored for the Jobs of every environment named `name` in `home`.
    pub async fn forget_environment(&self, home: &str, name_: &str) -> io::Result<()> {
        let (home, name_) = (name("namespace", home), name("environment", name_));
        let (Ok(home), Ok(name_)) = (home, name_) else {
            return Ok(());
        };
        remove_all(&self.environments().join(&home).join(&name_)).await?;
        prune(vec![self.environments().join(&home), self.environments()]).await;
        Ok(())
    }

    fn environment_parents(&self, env: &EnvironmentKey) -> Vec<PathBuf> {
        vec![
            self.environment_dir(env),
            self.environments().join(&env.home).join(&env.name),
            self.environments().join(&env.home),
            self.environments(),
        ]
    }

    /// The Jobs the store holds files of below `dir`, a directory of namespaces.
    async fn jobs_in(
        &self,
        dir: &Path,
        environment: Option<&EnvironmentKey>,
    ) -> io::Result<Vec<JobKey>> {
        let mut keys = Vec::new();
        for namespace in subdirs(dir).await? {
            for job in subdirs(&dir.join(&namespace)).await? {
                for uid in subdirs(&dir.join(&namespace).join(&job)).await? {
                    let key = match environment {
                        None => JobKey::new(&namespace, &job, &uid),
                        Some(env) => JobKey::in_environment(env.clone(), &namespace, &job, &uid),
                    };
                    if let Ok(key) = key {
                        keys.push(key);
                    }
                }
            }
        }
        Ok(keys)
    }

    /// Every environment the store holds files of.
    #[cfg(feature = "environments")]
    async fn environment_keys(&self) -> io::Result<Vec<EnvironmentKey>> {
        let mut keys = Vec::new();
        let root = self.environments();
        for home in subdirs(&root).await? {
            for env in subdirs(&root.join(&home)).await? {
                for uid in subdirs(&root.join(&home).join(&env)).await? {
                    if let Ok(key) = EnvironmentKey::new(&home, &env, &uid) {
                        keys.push(key);
                    }
                }
            }
        }
        Ok(keys)
    }

    /// Removes the uploads opened more than `abandon` ago, which no collector still sends.
    async fn sweep_uploads(&self, abandon: Duration) -> io::Result<()> {
        let now = SystemTime::now();
        for dir in subdirs(&self.uploads()).await? {
            let path = self.uploads().join(&dir);
            let opened = match UploadId::parse(&dir) {
                Some(id) => match self.upload(&id).await {
                    Ok(Some(open)) => SystemTime::UNIX_EPOCH + Duration::from_secs(open.opened),
                    _ => tokio::fs::metadata(&path).await?.modified()?,
                },
                None => tokio::fs::metadata(&path).await?.modified()?,
            };
            if now.duration_since(opened).is_ok_and(|age| age > abandon) {
                remove_all(&path).await?;
                tracing::info!(upload = %dir, "removed an abandoned results upload");
            }
        }
        prune(vec![self.uploads()]).await;
        Ok(())
    }

    /// Removes the files of every Job that no longer exists under the uid they were stored for,
    /// with every Job of an environment that is gone or was recreated, and the uploads opened
    /// more than `abandon` ago. A Job or environment whose existence cannot be read is kept.
    pub async fn sweep(
        &self,
        client: &kube::Client,
        guest_api: GuestApi,
        abandon: Duration,
    ) -> io::Result<()> {
        self.sweep_uploads(abandon).await?;
        for key in self.jobs_in(&self.root.join(NAMESPACES), None).await? {
            self.sweep_job(client, key).await?;
        }
        #[cfg(feature = "environments")]
        for env in self.environment_keys().await? {
            let Some(guest) = self.sweep_environment(client, &env, guest_api).await? else {
                continue;
            };
            for key in self
                .jobs_in(&self.environment_dir(&env), Some(&env))
                .await?
            {
                self.sweep_job(&guest, key).await?;
            }
        }
        #[cfg(not(feature = "environments"))]
        let _ = guest_api;
        Ok(())
    }

    /// The guest client of `env` when it still exists; removes its files when it does not.
    #[cfg(feature = "environments")]
    async fn sweep_environment(
        &self,
        client: &kube::Client,
        env: &EnvironmentKey,
        guest_api: GuestApi,
    ) -> io::Result<Option<kube::Client>> {
        use crate::environment::crd::LLMWorkloadEnvironment;
        let found = Api::<LLMWorkloadEnvironment>::namespaced(client.clone(), &env.home)
            .get_opt(&env.name)
            .await;
        let obj = match found {
            Ok(Some(obj)) if obj.metadata.uid.as_deref() == Some(env.uid.as_str()) => obj,
            Ok(_) => {
                remove_all(&self.environment_dir(env)).await?;
                prune(self.environment_parents(env)).await;
                tracing::info!(namespace = %env.home, environment = %env.name, uid = %env.uid, "removed the results of a deleted environment");
                return Ok(None);
            }
            Err(error) => {
                tracing::warn!(namespace = %env.home, environment = %env.name, %error, "kept results of an environment that could not be read");
                return Ok(None);
            }
        };
        match crate::environment::enter(client, &obj, guest_api).await {
            Ok(guest) => Ok(Some(guest.client)),
            Err(error) => {
                tracing::warn!(namespace = %env.home, environment = %env.name, %error, "kept results of an environment whose guest could not be reached");
                Ok(None)
            }
        }
    }

    /// Removes the Job's files when the Job is gone; `client` reads the cluster the Job is in.
    async fn sweep_job(&self, client: &kube::Client, key: JobKey) -> io::Result<()> {
        let jobs: Api<Job> = Api::namespaced(client.clone(), &key.namespace);
        let environment = key.environment.as_ref().map_or("", |e| e.name.as_str());
        let gone = match jobs.get_opt(&key.job).await {
            Ok(None) => true,
            Ok(Some(job)) => job.metadata.uid.as_deref() != Some(key.uid.as_str()),
            Err(error) => {
                tracing::warn!(environment, namespace = %key.namespace, job = %key.job, %error, "kept results of a Job that could not be read");
                false
            }
        };
        if gone {
            self.forget(&key).await?;
            tracing::info!(environment, namespace = %key.namespace, job = %key.job, uid = %key.uid, "removed the results of a deleted Job");
        }
        Ok(())
    }

    /// Sweeps every `period`, for as long as the server runs.
    pub async fn sweep_every(
        self,
        client: kube::Client,
        guest_api: GuestApi,
        period: Duration,
        abandon: Duration,
    ) {
        let mut tick = tokio::time::interval(period);
        loop {
            tick.tick().await;
            if let Err(error) = self.sweep(&client, guest_api, abandon).await {
                tracing::warn!(%error, "sweeping the results store failed");
            }
        }
    }
}

/// An upload's parts read in order, copied to `out` and hashed as they are read.
struct Joined {
    sources: std::vec::IntoIter<PathBuf>,
    current: Option<std::fs::File>,
    out: io::BufWriter<std::fs::File>,
    hash: Sha256,
    bytes: u64,
    /// The first error reading a part or writing `out`, which is the store's, not the archive's.
    failed: Option<io::Error>,
}

impl Joined {
    fn fail(&mut self, error: io::Error) -> io::Error {
        let kind = error.kind();
        let shown = error.to_string();
        self.failed.get_or_insert(error);
        io::Error::new(kind, shown)
    }
}

impl Read for Joined {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(file) = self.current.as_mut() else {
                let Some(next) = self.sources.next() else {
                    return Ok(0);
                };
                match std::fs::File::open(&next) {
                    Ok(file) => self.current = Some(file),
                    Err(e) => return Err(self.fail(e)),
                }
                continue;
            };
            let n = match file.read(buf) {
                Ok(0) => {
                    self.current = None;
                    continue;
                }
                Ok(n) => n,
                Err(e) => return Err(self.fail(e)),
            };
            if let Err(e) = self.out.write_all(&buf[..n]) {
                return Err(self.fail(e));
            }
            self.hash.update(&buf[..n]);
            self.bytes = self
                .bytes
                .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
            return Ok(n);
        }
    }
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// The bytes of the archives below `dir`.
fn archive_bytes(dir: &Path) -> io::Result<u64> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut total = 0u64;
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let bytes = if kind.is_dir() {
            archive_bytes(&entry.path())?
        } else if kind.is_file() && entry.file_name().to_string_lossy().ends_with(ARCHIVE) {
            entry.metadata()?.len()
        } else {
            0
        };
        total = total.saturating_add(bytes);
    }
    Ok(total)
}

async fn remove_all(dir: &Path) -> io::Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes each of `dirs` in turn while it is empty or already gone.
async fn prune(dirs: Vec<PathBuf>) {
    for dir in dirs {
        match tokio::fs::remove_dir(&dir).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => break,
            _ => {}
        }
    }
}

async fn subdirs(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e),
    };
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use crate::results::Entry;
    use crate::results::store::*;
    use serde_json::{Value, json};

    fn key(uid: &str) -> JobKey {
        JobKey::new("team-a", "bench", uid).unwrap()
    }

    fn pod(name: &str) -> PodName {
        PodName::parse(name).unwrap()
    }

    fn manifest() -> Manifest {
        Manifest {
            files: vec![Entry {
                path: "a".into(),
                bytes: 1,
            }],
            unread: Vec::new(),
        }
    }

    fn collected() -> Stored {
        Stored::new(
            Outcome::Collected {
                sha256: "ab".into(),
                archive_bytes: 3,
            },
            manifest(),
        )
    }

    /// Publishes `bytes` as the archive of `pod` of the Job `key` names.
    async fn published(store: &Store, key: &JobKey, pod: &PodName, bytes: &[u8]) -> Stored {
        let source = store.root().join("source.tar.gz");
        tokio::fs::write(&source, bytes).await.unwrap();
        store
            .publish(key, pod, &source, &collected())
            .await
            .unwrap()
    }

    fn open(key: JobKey, pod: &str) -> Open {
        let (part_bytes, max_parts) = Open::parts_of(&manifest());
        Open {
            key,
            pod: PodName::parse(pod).unwrap(),
            pod_uid: "pod-uid".into(),
            audience: "https://k/results/upload".into(),
            token_sha256: "00".into(),
            manifest: manifest(),
            part_bytes,
            max_parts,
            opened: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        }
    }

    #[test]
    fn only_kubernetes_names_become_path_components() {
        for bad in ["", ".", "..", "a/b", "../x", "A", "a b"] {
            assert!(PodName::parse(bad).is_err(), "{bad}");
            assert!(JobKey::new(bad, "j", "u").is_err(), "{bad}");
            assert!(
                serde_json::from_value::<PodName>(json!(bad)).is_err(),
                "{bad}"
            );
        }
        assert!(JobKey::new("team-a", "bench.v1", "0b6f2c1e-aaaa").is_ok());
        for bad in ["", "../../../../etc", &"A".repeat(32), &"0".repeat(31)] {
            assert_eq!(UploadId::parse(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_later_failure_never_replaces_collected_files() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let record = published(&store, &key("u1"), &pod("p"), b"tgz").await;
        assert_eq!(
            store.read(&key("u1"), &pod("p")).await.unwrap(),
            Some(record.clone())
        );
        assert_eq!(store.pods(&key("u1")).await.unwrap(), [pod("p")]);

        let failed = Stored::new(
            Outcome::Failed {
                error: "cut".into(),
            },
            Manifest::default(),
        );
        assert_eq!(
            store.record(&key("u1"), &pod("p"), &failed).await.unwrap(),
            record
        );
        let again = published(&store, &key("u1"), &pod("p"), b"other").await;
        assert_eq!(again, record);
        assert_eq!(
            store.begin(&open(key("u1"), "p"), u64::MAX).await.unwrap(),
            Begin::Collected(record.clone())
        );
        assert_eq!(
            std::fs::read(store.archive(&key("u1"), &pod("p"))).unwrap(),
            b"tgz"
        );
        let raw: Value = serde_json::from_slice(
            &std::fs::read(store.file(&key("u1"), &pod("p"), RECORD)).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["state"], "collected");

        let other = store.record(&key("u2"), &pod("p"), &failed).await.unwrap();
        assert_eq!(
            other, failed,
            "a pod with nothing collected records its failure"
        );

        store.forget(&key("u1")).await.unwrap();
        store.forget(&key("u2")).await.unwrap();
        assert!(store.pods(&key("u1")).await.unwrap().is_empty());
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn a_namespaces_archives_environments_and_open_uploads_count_against_its_quota() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        published(&store, &key("u1"), &pod("p"), &[0; 100]).await;
        published(&store, &guest_key("e1"), &pod("p"), &[0; 50]).await;
        published(
            &store,
            &JobKey::new("team-b", "bench", "u").unwrap(),
            &pod("p"),
            &[0; 1000],
        )
        .await;
        assert_eq!(store.used("team-a").await.unwrap(), 150);

        let first = open(key("u2"), "q");
        let reserved = first.reserved();
        let quota = 150 + reserved;
        let Begin::Opened(id) = store.begin(&first, quota).await.unwrap() else {
            panic!("the first upload fits");
        };
        assert_eq!(store.used("team-a").await.unwrap(), quota);
        assert_eq!(
            store.begin(&open(key("u2"), "r"), quota).await.unwrap(),
            Begin::OverQuota {
                namespace: "team-a".into(),
                used: quota,
                wanted: reserved,
                limit: quota,
            }
        );
        let Begin::Opened(again) = store.begin(&first, quota).await.unwrap() else {
            panic!("a pod's new upload takes the place of its old one");
        };
        assert_eq!(store.upload(&id).await.unwrap(), None);
        store.abort(&again).await.unwrap();
        assert_eq!(store.used("team-a").await.unwrap(), 150);
    }

    #[tokio::test]
    async fn an_abandoned_upload_is_swept_and_its_room_returned() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let mut stale = open(key("live"), "p");
        stale.opened -= 3600;
        let Begin::Opened(stale_id) = store.begin(&stale, u64::MAX).await.unwrap() else {
            panic!("opened");
        };
        let (received, _) = store.part_file(&stale_id, 1).await.unwrap();
        store.keep_part(&stale_id, 1, &received).await.unwrap();
        let Begin::Opened(fresh) = store
            .begin(&open(key("live"), "q"), u64::MAX)
            .await
            .unwrap()
        else {
            panic!("opened");
        };
        let before = store.used("team-a").await.unwrap();

        store
            .sweep(
                &cluster(Some("live")),
                GuestApi::Service,
                Duration::from_secs(600),
            )
            .await
            .unwrap();
        assert_eq!(store.upload(&stale_id).await.unwrap(), None);
        assert!(!store.upload_dir(&stale_id).exists());
        assert!(store.upload(&fresh).await.unwrap().is_some());
        assert_eq!(
            store.used("team-a").await.unwrap(),
            before - stale.reserved()
        );
    }

    fn cluster(job_uid: Option<&'static str>) -> kube::Client {
        environments(job_uid, None)
    }

    /// A cluster whose Job team-a/bench has `job_uid`, and whose environment team-a/rp has
    /// `environment_uid` and is not ready.
    fn environments(
        job_uid: Option<&'static str>,
        environment_uid: Option<&'static str>,
    ) -> kube::Client {
        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let path = req.uri().path().to_string();
            async move {
                let environment =
                    "/apis/llm.redhat.com/v1alpha1/namespaces/team-a/llmworkloadenvironments/rp";
                let (code, body) = match (path.as_str(), job_uid) {
                    (p, _) if p == environment => match environment_uid {
                        Some(uid) => (
                            200,
                            json!({"apiVersion": "llm.redhat.com/v1alpha1",
                                   "kind": "LLMWorkloadEnvironment",
                                   "metadata": {"name": "rp", "namespace": "team-a", "uid": uid},
                                   "spec": {}}),
                        ),
                        None => (
                            404,
                            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                                   "reason": "NotFound", "code": 404}),
                        ),
                    },
                    ("/apis/batch/v1/namespaces/team-a/jobs/bench", Some(uid)) => (
                        200,
                        json!({"apiVersion": "batch/v1", "kind": "Job",
                               "metadata": {"name": "bench", "namespace": "team-a", "uid": uid}}),
                    ),
                    ("/apis/batch/v1/namespaces/team-a/jobs/bench", None) => (
                        404,
                        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                               "reason": "NotFound", "code": 404}),
                    ),
                    _ => (
                        500,
                        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                               "code": 500}),
                    ),
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
            }
        });
        kube::Client::new(service, "default")
    }

    const ABANDON: Duration = Duration::from_secs(600);

    #[tokio::test]
    async fn a_sweep_removes_the_files_of_a_deleted_or_recreated_job_only() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        for uid in ["old", "live"] {
            store
                .record(&key(uid), &pod("p"), &collected())
                .await
                .unwrap();
        }
        let other = JobKey::new("team-b", "unreadable", "u").unwrap();
        store.record(&other, &pod("p"), &collected()).await.unwrap();

        store
            .sweep(&cluster(Some("live")), GuestApi::Service, ABANDON)
            .await
            .unwrap();
        assert!(store.read(&key("old"), &pod("p")).await.unwrap().is_none());
        assert!(store.read(&key("live"), &pod("p")).await.unwrap().is_some());
        assert!(store.read(&other, &pod("p")).await.unwrap().is_some());

        store
            .sweep(&cluster(None), GuestApi::Service, ABANDON)
            .await
            .unwrap();
        assert!(store.read(&key("live"), &pod("p")).await.unwrap().is_none());
        assert!(!root.path().join(NAMESPACES).join("team-a").exists());
    }

    fn guest_key(environment_uid: &str) -> JobKey {
        JobKey::in_environment(
            EnvironmentKey::new("team-a", "rp", environment_uid).unwrap(),
            "default",
            "bench",
            "u",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_guests_job_is_kept_apart_from_the_hosts_job_of_the_same_name() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let host = JobKey::new("default", "bench", "u").unwrap();
        store.record(&host, &pod("p"), &collected()).await.unwrap();
        assert!(
            store
                .read(&guest_key("e1"), &pod("p"))
                .await
                .unwrap()
                .is_none()
        );
        store
            .record(&guest_key("e1"), &pod("p"), &collected())
            .await
            .unwrap();
        store.forget(&guest_key("e1")).await.unwrap();
        assert!(store.read(&host, &pod("p")).await.unwrap().is_some());
        assert!(!root.path().join(ENVIRONMENTS).exists());

        store
            .record(&guest_key("e1"), &pod("p"), &collected())
            .await
            .unwrap();
        store.forget_environment("team-a", "rp").await.unwrap();
        assert!(
            store
                .read(&guest_key("e1"), &pod("p"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(!root.path().join(ENVIRONMENTS).exists());
    }

    #[cfg(feature = "environments")]
    #[tokio::test]
    async fn a_sweep_removes_the_files_of_a_deleted_or_recreated_environment_only() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        for uid in ["old", "live"] {
            store
                .record(&guest_key(uid), &pod("p"), &collected())
                .await
                .unwrap();
        }
        store
            .sweep(
                &environments(None, Some("live")),
                GuestApi::Service,
                ABANDON,
            )
            .await
            .unwrap();
        assert!(
            store
                .read(&guest_key("old"), &pod("p"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read(&guest_key("live"), &pod("p"))
                .await
                .unwrap()
                .is_some(),
            "an environment whose guest cannot be reached keeps its files"
        );

        store
            .sweep(&environments(None, None), GuestApi::Service, ABANDON)
            .await
            .unwrap();
        assert!(
            store
                .read(&guest_key("live"), &pod("p"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(!root.path().join(ENVIRONMENTS).exists());
    }
}
