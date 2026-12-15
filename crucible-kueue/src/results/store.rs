//! Where uploaded results live: an S3-compatible bucket via [`crucible_objects::ObjectStore`], or
//! a local directory for tests and development.
//!
//! Each Job's files sit under `namespaces/<ns>/<job>/<uid>/<pod>/` (or
//! `environments/<home>/<env>/<env-uid>/<ns>/<job>/<uid>/<pod>/`): each upload's
//! `<upload>.tar.gz`, `collected.json` naming the one archive that was collected, and
//! `outcome.json` for a refusal or failure. `collected.json` is written only when absent and read
//! before `outcome.json`, so once a pod's files are collected nothing replaces them. Open uploads
//! sit under `uploads/<namespace>/`, the namespace whose quota they count against.

use crate::config::GuestApi;
use crate::results::{Damaged, Manifest, Receipt};
use bytes::Bytes;
use crucible_objects::{Listed, ObjectError, ObjectStore, Part};
use futures_util::{Stream, StreamExt};
use k8s_openapi::api::batch::v1::Job;
use kube::Api;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

const ARCHIVE: &str = ".tar.gz";
const JSON: &str = ".json";
const COLLECTED: &str = "collected.json";
const OUTCOME: &str = "outcome.json";
const NAMESPACES: &str = "namespaces";
const ENVIRONMENTS: &str = "environments";
const UPLOADS: &str = "uploads";
const OPEN: &str = "open.json";
const PART_PREFIX: &str = "part-";
const COMPLETED: &str = "completed.json";

pub const MAX_PARTS: u64 = 10_000;

pub type ArchiveStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{what} {got:?} is not a Kubernetes name")]
pub struct BadName {
    what: &'static str,
    got: String,
}

fn name(what: &'static str, got: &str) -> Result<String, BadName> {
    let fine = !got.is_empty()
        && got.len() <= 253
        && got.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'_')
        })
        && got
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if fine {
        Ok(got.to_string())
    } else {
        Err(BadName {
            what,
            got: got.to_string(),
        })
    }
}

/// An LLMWorkloadEnvironment, by the namespace it is in, its name and its uid.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
            uid: name("environment uid", uid)?,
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
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
            uid: name("Job uid", uid)?,
        })
    }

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

    /// The namespace whose quota this Job's files count against: an environment's home.
    pub fn charged_to(&self) -> &str {
        self.environment
            .as_ref()
            .map_or(self.namespace.as_str(), |e| e.home.as_str())
    }
}

/// A pod's name, checked to be one path component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

/// An upload's id: the namespace it is charged to, a dot, and 128 random bits in hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadId(String);

fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    crucible_crypto::fill_random(&mut bytes).map_err(io::Error::other)?;
    Ok(hex::encode(bytes))
}

impl UploadId {
    fn new(namespace: &str) -> io::Result<Self> {
        Ok(Self(format!("{namespace}.{}", random_hex()?)))
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let (namespace, random) = raw.rsplit_once('.')?;
        let fine = random.len() == 32
            && random
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && !namespace.contains('.')
            && name("namespace", namespace).is_ok();
        fine.then(|| Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn namespace(&self) -> &str {
        self.0
            .rsplit_once('.')
            .map_or("", |(namespace, _)| namespace)
    }
}

/// What became of one pod's upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Outcome {
    /// `upload` names the upload whose archive was collected.
    Collected {
        sha256: String,
        archive_bytes: u64,
        upload: String,
    },
    Refused {
        reason: String,
    },
    Failed {
        error: String,
    },
}

/// The record stored next to a pod's archive.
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

    pub fn receipt(&self) -> Option<Receipt> {
        match &self.outcome {
            Outcome::Collected {
                sha256,
                archive_bytes,
                ..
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

/// An upload in progress: the pod that opened it, its backend multipart id, and what it may hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open {
    pub key: JobKey,
    pub pod: PodName,
    pub pod_uid: String,
    pub audience: String,
    pub token_sha256: String,
    pub manifest: Manifest,
    pub part_bytes: u64,
    pub max_parts: u32,
    pub opened: u64,
    pub backend_upload_id: String,
}

impl Open {
    pub fn parts_of(manifest: &Manifest) -> (u64, u32) {
        let cap = manifest.archive_cap();
        let part_bytes = crate::results::PART_BYTES.max(cap.div_ceil(MAX_PARTS));
        let parts = cap.div_ceil(part_bytes).clamp(1, MAX_PARTS);
        (part_bytes, u32::try_from(parts).unwrap_or(u32::MAX))
    }

    /// The most bytes this upload's archive may take.
    pub fn reserved(&self) -> u64 {
        self.part_bytes.saturating_mul(u64::from(self.max_parts))
    }
}

/// One received part recorded alongside an open upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPart {
    pub number: u32,
    pub bytes: u64,
    pub etag: Option<String>,
}

/// What [`Store::begin`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    Opened(UploadId),
    Collected(Stored),
    OverQuota {
        namespace: String,
        used: u64,
        wanted: u64,
        limit: u64,
    },
}

/// What [`Store::publish`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Published {
    /// The record in force: this upload's, or one collected before it.
    Stored(Stored),
    /// The archive did not match its manifest or digest; nothing was collected.
    Damaged(String),
}

/// What reading an archive back found.
struct Readback {
    sha256: String,
    bytes: u64,
}

#[derive(Debug, Clone)]
enum Backend {
    S3(ObjectStore),
    Local(PathBuf),
}

impl PartialEq for Backend {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::S3(a), Self::S3(b)) => a.location() == b.location(),
            (Self::Local(a), Self::Local(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Backend {}

impl Backend {
    fn label(&self) -> String {
        match self {
            Self::S3(s) => {
                let loc = s.location();
                match loc.prefix() {
                    "" => format!("s3://{}", loc.bucket()),
                    p => format!("s3://{}/{p}", loc.bucket()),
                }
            }
            Self::Local(root) => root.display().to_string(),
        }
    }

    async fn check(&self) -> io::Result<()> {
        match self {
            Self::S3(s) => s.check().await.map_err(io::Error::other),
            Self::Local(root) => {
                tokio::fs::create_dir_all(root).await?;
                let probe = root.join(".probe.part");
                tokio::fs::write(&probe, b"").await?;
                tokio::fs::remove_file(&probe).await
            }
        }
    }

    async fn put(&self, key: &str, data: Vec<u8>) -> io::Result<()> {
        match self {
            Self::S3(s) => s.put(&s.key(key), data).await.map_err(io::Error::other),
            Self::Local(root) => {
                let path = root.join(key);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let temp = path.with_extension(format!("{}.part", nanos()));
                tokio::fs::write(&temp, &data).await?;
                tokio::fs::rename(&temp, &path).await
            }
        }
    }

    async fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::S3(s) => match s.get(&s.key(key)).await {
                Ok(data) => Ok(Some(data)),
                Err(e)
                    if matches!(
                        e.downcast_ref::<ObjectError>(),
                        Some(ObjectError::NotFound { .. })
                    ) =>
                {
                    Ok(None)
                }
                Err(e) => Err(io::Error::other(e)),
            },
            Self::Local(root) => match tokio::fs::read(root.join(key)).await {
                Ok(data) => Ok(Some(data)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            },
        }
    }

    async fn get_stream(&self, key: &str) -> io::Result<ArchiveStream> {
        match self {
            Self::S3(s) => {
                let stream = s.get_stream(&s.key(key)).await.map_err(io::Error::other)?;
                Ok(Box::pin(stream.map(|r| r.map_err(io::Error::other))))
            }
            Self::Local(root) => {
                let file = tokio::fs::File::open(root.join(key)).await?;
                Ok(Box::pin(ReaderStream::with_capacity(file, 256 * 1024)))
            }
        }
    }

    async fn put_if_absent(&self, key: &str, data: Vec<u8>) -> io::Result<bool> {
        match self {
            Self::S3(s) => s
                .put_if_absent(&s.key(key), data)
                .await
                .map_err(io::Error::other),
            Self::Local(root) => {
                let path = root.join(key);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let temp = path.with_extension(format!("{}.part", nanos()));
                tokio::fs::write(&temp, &data).await?;
                let linked = tokio::fs::hard_link(&temp, &path).await;
                tokio::fs::remove_file(&temp).await?;
                match linked {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(e),
                }
            }
        }
    }

    async fn delete(&self, key: &str) -> io::Result<()> {
        match self {
            Self::S3(s) => s.delete(&s.key(key)).await.map_err(io::Error::other),
            Self::Local(root) => match tokio::fs::remove_file(root.join(key)).await {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }

    async fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        match self {
            Self::S3(s) => {
                let raw = s
                    .list_sized(&s.key(prefix))
                    .await
                    .map_err(io::Error::other)?;
                let base = match s.location().prefix() {
                    "" => String::new(),
                    p => format!("{p}/"),
                };
                Ok(raw
                    .into_iter()
                    .map(|o| Listed {
                        key: o.key.strip_prefix(&base).unwrap_or(&o.key).to_string(),
                        bytes: o.bytes,
                    })
                    .collect())
            }
            Self::Local(root) => {
                let root = root.clone();
                let prefix = prefix.to_string();
                tokio::task::spawn_blocking(move || local_list(&root, &prefix))
                    .await
                    .map_err(|e| io::Error::other(e.to_string()))?
            }
        }
    }

    async fn delete_prefix(&self, prefix: &str) -> io::Result<()> {
        match self {
            Self::S3(s) => s
                .delete_prefix(&s.key(prefix))
                .await
                .map_err(io::Error::other),
            Self::Local(root) => {
                let path = root.join(prefix.trim_end_matches('/'));
                match tokio::fs::remove_dir_all(&path).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            }
        }
    }

    async fn create_multipart(&self, key: &str) -> io::Result<String> {
        match self {
            Self::S3(s) => s
                .create_multipart(&s.key(key))
                .await
                .map_err(io::Error::other),
            Self::Local(root) => {
                let id = random_hex()?;
                tokio::fs::create_dir_all(root.join(".multipart").join(&id)).await?;
                Ok(id)
            }
        }
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: i32,
        data: Vec<u8>,
    ) -> io::Result<Part> {
        match self {
            Self::S3(s) => s
                .upload_part(&s.key(key), upload_id, part_number, data)
                .await
                .map_err(io::Error::other),
            Self::Local(root) => {
                let dir = root.join(".multipart").join(upload_id);
                let path = dir.join(format!("{part_number:05}"));
                let temp = dir.join(format!("{part_number:05}.{}.part", nanos()));
                tokio::fs::write(&temp, &data).await?;
                tokio::fs::rename(&temp, &path).await?;
                Ok(Part {
                    number: part_number,
                    etag: None,
                })
            }
        }
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[Part],
    ) -> io::Result<()> {
        match self {
            Self::S3(s) => s
                .complete_multipart(&s.key(key), upload_id, parts)
                .await
                .map_err(io::Error::other),
            Self::Local(root) => {
                let dir = root.join(".multipart").join(upload_id);
                let dest = root.join(key);
                if let Some(parent) = dest.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let temp = dest.with_extension(format!("{}.part", nanos()));
                let mut out = tokio::fs::File::create(&temp).await?;
                let res: io::Result<()> = async {
                    for part in parts {
                        let bytes =
                            tokio::fs::read(dir.join(format!("{:05}", part.number))).await?;
                        out.write_all(&bytes).await?;
                    }
                    out.sync_all().await
                }
                .await;
                if let Err(e) = res {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(e);
                }
                tokio::fs::rename(&temp, &dest).await?;
                let _ = tokio::fs::remove_dir_all(&dir).await;
                Ok(())
            }
        }
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> io::Result<()> {
        match self {
            Self::S3(s) => s
                .abort_multipart(&s.key(key), upload_id)
                .await
                .map_err(io::Error::other),
            Self::Local(root) => {
                let dir = root.join(".multipart").join(upload_id);
                match tokio::fs::remove_dir_all(&dir).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            }
        }
    }
}

/// Results store backed by S3 or a local directory.
#[derive(Debug, Clone)]
pub struct Store {
    backend: Backend,
    /// Serializes opening uploads, so a quota check and the upload it admits are one step.
    opening: Arc<tokio::sync::Mutex<()>>,
}

impl PartialEq for Store {
    fn eq(&self, other: &Self) -> bool {
        self.backend == other.backend
    }
}

impl Eq for Store {}

impl Store {
    fn new(backend: Backend) -> Self {
        Self {
            backend,
            opening: Arc::default(),
        }
    }

    pub fn s3(objects: ObjectStore) -> Self {
        Self::new(Backend::S3(objects))
    }

    pub fn local(root: impl Into<PathBuf>) -> Self {
        Self::new(Backend::Local(root.into()))
    }

    /// A fresh prefix of a bucket on the S3-compatible server at `CRUCIBLE_TEST_S3_ENDPOINT`
    /// when it is set, else directory `root`.
    #[doc(hidden)]
    pub async fn for_tests(root: &Path) -> io::Result<Self> {
        let Some(endpoint) = std::env::var("CRUCIBLE_TEST_S3_ENDPOINT")
            .ok()
            .filter(|v| !v.is_empty())
        else {
            return Ok(Self::local(root));
        };
        let key = |var: &str| std::env::var(var).unwrap_or_else(|_| "crucible-test".to_string());
        let conf = crucible_crypto::aws::static_config(
            endpoint,
            "us-east-1",
            key("CRUCIBLE_TEST_S3_ACCESS_KEY"),
            key("CRUCIBLE_TEST_S3_SECRET_KEY"),
        );
        let location = format!("s3://crucible-test-results/t-{}/", random_hex()?)
            .parse()
            .map_err(io::Error::other)?;
        let objects = ObjectStore::from_sdk_config(&conf, location);
        objects.ensure_bucket().await.map_err(io::Error::other)?;
        Ok(Self::s3(objects))
    }

    pub fn label(&self) -> String {
        self.backend.label()
    }

    pub async fn check(&self) -> io::Result<()> {
        self.backend.check().await
    }

    fn job_prefix(key: &JobKey) -> String {
        match &key.environment {
            None => format!("{NAMESPACES}/{}/{}/{}/", key.namespace, key.job, key.uid),
            Some(env) => format!(
                "{ENVIRONMENTS}/{}/{}/{}/{}/{}/{}/",
                env.home, env.name, env.uid, key.namespace, key.job, key.uid
            ),
        }
    }

    #[cfg(feature = "environments")]
    fn env_prefix(env: &EnvironmentKey) -> String {
        format!("{ENVIRONMENTS}/{}/{}/{}/", env.home, env.name, env.uid)
    }

    fn pod_prefix(key: &JobKey, pod: &PodName) -> String {
        format!("{}{}/", Self::job_prefix(key), pod.0)
    }

    fn archive_key(key: &JobKey, pod: &PodName, upload: &str) -> String {
        format!("{}{upload}{ARCHIVE}", Self::pod_prefix(key, pod))
    }

    fn collected_key(key: &JobKey, pod: &PodName) -> String {
        format!("{}{COLLECTED}", Self::pod_prefix(key, pod))
    }

    fn outcome_key(key: &JobKey, pod: &PodName) -> String {
        format!("{}{OUTCOME}", Self::pod_prefix(key, pod))
    }

    fn uploads_of(namespace: &str) -> String {
        format!("{UPLOADS}/{namespace}/")
    }

    fn upload_prefix(id: &UploadId) -> String {
        let random = id.0.rsplit_once('.').map_or("", |(_, r)| r);
        format!("{}{random}/", Self::uploads_of(id.namespace()))
    }

    fn upload_open_key(id: &UploadId) -> String {
        format!("{}{OPEN}", Self::upload_prefix(id))
    }

    fn upload_completed_key(id: &UploadId) -> String {
        format!("{}{COMPLETED}", Self::upload_prefix(id))
    }

    fn upload_part_key(id: &UploadId, part: u32) -> String {
        format!("{}{PART_PREFIX}{part:05}{JSON}", Self::upload_prefix(id))
    }

    async fn get_record(&self, key: &str) -> io::Result<Option<Stored>> {
        match self.backend.get(key).await? {
            Some(raw) => serde_json::from_slice(&raw)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            None => Ok(None),
        }
    }

    async fn collected(&self, key: &JobKey, pod: &PodName) -> io::Result<Option<Stored>> {
        self.get_record(&Self::collected_key(key, pod)).await
    }

    /// The pod's record in force: what was collected, else its last refusal or failure.
    pub async fn read(&self, key: &JobKey, pod: &PodName) -> io::Result<Option<Stored>> {
        match self.collected(key, pod).await? {
            Some(collected) => Ok(Some(collected)),
            None => self.get_record(&Self::outcome_key(key, pod)).await,
        }
    }

    /// Streams the archive `stored` names; it must be the pod's collected record.
    pub async fn open_archive(
        &self,
        key: &JobKey,
        pod: &PodName,
        stored: &Stored,
    ) -> io::Result<ArchiveStream> {
        let Outcome::Collected { upload, .. } = &stored.outcome else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("pod {} has no collected archive", pod.0),
            ));
        };
        self.backend
            .get_stream(&Self::archive_key(key, pod, upload))
            .await
    }

    /// Records `stored` for the pod unless its files are already collected, and answers the
    /// record in force.
    pub async fn record(&self, key: &JobKey, pod: &PodName, stored: &Stored) -> io::Result<Stored> {
        let raw = serde_json::to_vec(stored).map_err(io::Error::other)?;
        if matches!(stored.outcome, Outcome::Collected { .. }) {
            if self
                .backend
                .put_if_absent(&Self::collected_key(key, pod), raw)
                .await?
            {
                return Ok(stored.clone());
            }
        } else if self.collected(key, pod).await?.is_none() {
            self.backend.put(&Self::outcome_key(key, pod), raw).await?;
        }
        Ok(self.read(key, pod).await?.unwrap_or_else(|| stored.clone()))
    }

    pub async fn pods(&self, key: &JobKey) -> io::Result<Vec<PodName>> {
        let prefix = Self::job_prefix(key);
        let mut pods = BTreeSet::new();
        for object in self.backend.list(&prefix).await? {
            if let Some(rest) = object.key.strip_prefix(&prefix)
                && let Some((pod, record)) = rest.split_once('/')
                && (record == COLLECTED || record == OUTCOME)
                && let Ok(pod) = PodName::parse(pod)
            {
                pods.insert(pod);
            }
        }
        Ok(pods.into_iter().collect())
    }

    async fn open_uploads(&self, namespace: &str) -> io::Result<Vec<(UploadId, Open)>> {
        let mut open = Vec::new();
        for object in self.backend.list(&Self::uploads_of(namespace)).await? {
            let Some(random) = object
                .key
                .strip_prefix(&Self::uploads_of(namespace))
                .and_then(|rest| rest.strip_suffix(&format!("/{OPEN}")))
            else {
                continue;
            };
            if let Some(id) = UploadId::parse(&format!("{namespace}.{random}"))
                && let Some(upload) = self.upload(&id).await?
            {
                open.push((id, upload));
            }
        }
        Ok(open)
    }

    /// The bytes namespace `namespace` holds: its archives, its environments', and the most its
    /// open uploads may take.
    pub async fn used(&self, namespace: &str) -> io::Result<u64> {
        let mut used = 0u64;
        for prefix in [
            format!("{NAMESPACES}/{namespace}/"),
            format!("{ENVIRONMENTS}/{namespace}/"),
        ] {
            for object in self.backend.list(&prefix).await? {
                if object.key.ends_with(ARCHIVE) {
                    used = used.saturating_add(object.bytes);
                }
            }
        }
        for (_, upload) in self.open_uploads(namespace).await? {
            used = used.saturating_add(upload.reserved());
        }
        Ok(used)
    }

    /// Opens an upload, in place of any other the same pod opened, when the pod's files are not
    /// collected and its namespace has room for it under `quota` bytes.
    pub async fn begin(&self, mut open: Open, quota: u64) -> io::Result<Begin> {
        let _opening = self.opening.lock().await;
        if let Some(collected) = self.collected(&open.key, &open.pod).await? {
            return Ok(Begin::Collected(collected));
        }
        let namespace = open.key.charged_to().to_string();
        for (id, other) in self.open_uploads(&namespace).await? {
            if other.key == open.key && other.pod == open.pod {
                self.abort(&id).await?;
            }
        }
        let used = self.used(&namespace).await?;
        if used.saturating_add(open.reserved()) > quota {
            return Ok(Begin::OverQuota {
                namespace,
                used,
                wanted: open.reserved(),
                limit: quota,
            });
        }
        let id = UploadId::new(&namespace)?;
        let archive_key = Self::archive_key(&open.key, &open.pod, id.as_str());
        open.backend_upload_id = self.backend.create_multipart(&archive_key).await?;
        let raw = serde_json::to_vec(&open).map_err(io::Error::other)?;
        if let Err(e) = self.backend.put(&Self::upload_open_key(&id), raw).await {
            let _ = self
                .backend
                .abort_multipart(&archive_key, &open.backend_upload_id)
                .await;
            return Err(e);
        }
        Ok(Begin::Opened(id))
    }

    pub async fn upload(&self, id: &UploadId) -> io::Result<Option<Open>> {
        match self.backend.get(&Self::upload_open_key(id)).await? {
            Some(raw) => serde_json::from_slice(&raw)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            None => Ok(None),
        }
    }

    pub async fn put_part(
        &self,
        id: &UploadId,
        open: &Open,
        part: u32,
        data: Vec<u8>,
    ) -> io::Result<()> {
        let bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
        let part_number = i32::try_from(part).map_err(io::Error::other)?;
        let archive_key = Self::archive_key(&open.key, &open.pod, id.as_str());
        let uploaded = self
            .backend
            .upload_part(&archive_key, &open.backend_upload_id, part_number, data)
            .await?;
        let record = StoredPart {
            number: part,
            bytes,
            etag: uploaded.etag,
        };
        let raw = serde_json::to_vec(&record).map_err(io::Error::other)?;
        self.backend
            .put(&Self::upload_part_key(id, part), raw)
            .await
    }

    pub async fn parts(&self, id: &UploadId) -> io::Result<Vec<StoredPart>> {
        let prefix = Self::upload_prefix(id);
        let mut parts = Vec::new();
        for object in self.backend.list(&prefix).await? {
            if let Some(name) = object.key.strip_prefix(&prefix)
                && name.starts_with(PART_PREFIX)
                && name.ends_with(JSON)
                && let Some(raw) = self.backend.get(&object.key).await?
                && let Ok(part) = serde_json::from_slice::<StoredPart>(&raw)
            {
                parts.push(part);
            }
        }
        parts.sort_unstable_by_key(|p| p.number);
        Ok(parts)
    }

    /// Reads the archive at `archive_key` back, checking it against `manifest`.
    async fn read_back(
        &self,
        archive_key: &str,
        manifest: &Manifest,
    ) -> io::Result<Result<Readback, Damaged>> {
        let stream = self.backend.get_stream(archive_key).await?;
        let manifest = manifest.clone();
        tokio::task::spawn_blocking(move || {
            let mut reader = Hashing {
                inner: tokio_util::io::SyncIoBridge::new(tokio_util::io::StreamReader::new(stream)),
                hasher: Sha256::new(),
                bytes: 0,
                failed: None,
            };
            let verified = crate::results::verify(&mut reader, &manifest);
            if let Some(e) = reader.failed {
                return Err(e);
            }
            Ok(verified.map(|()| Readback {
                sha256: hex::encode(reader.hasher.finalize()),
                bytes: reader.bytes,
            }))
        })
        .await
        .map_err(|e| io::Error::other(e.to_string()))?
    }

    /// Joins the upload's `parts` into its archive, checks it against the manifest and `sha256`,
    /// and collects it unless the pod's files were collected first.
    pub async fn publish(
        &self,
        id: &UploadId,
        open: &Open,
        parts: &[StoredPart],
        sha256: &str,
    ) -> io::Result<Published> {
        let archive_key = Self::archive_key(&open.key, &open.pod, id.as_str());
        if let Some(collected) = self.collected(&open.key, &open.pod).await? {
            self.abort(id).await?;
            return Ok(Published::Stored(collected));
        }
        let s3_parts: Vec<Part> = parts
            .iter()
            .map(|p| {
                Ok(Part {
                    number: i32::try_from(p.number).map_err(io::Error::other)?,
                    etag: p.etag.clone(),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let completed_key = Self::upload_completed_key(id);
        if self.backend.get(&completed_key).await?.is_none() {
            self.backend
                .complete_multipart(&archive_key, &open.backend_upload_id, &s3_parts)
                .await?;
            self.backend.put(&completed_key, b"{}".to_vec()).await?;
        }
        let reason = match self.read_back(&archive_key, &open.manifest).await? {
            Err(damaged) => damaged.to_string(),
            Ok(read) if read.sha256 != sha256 => format!(
                "the parts join into an archive with digest {}, not the {sha256} the collector sent",
                read.sha256
            ),
            Ok(read) => {
                let stored = Stored::new(
                    Outcome::Collected {
                        sha256: read.sha256,
                        archive_bytes: read.bytes,
                        upload: id.as_str().to_string(),
                    },
                    open.manifest.clone(),
                );
                let in_force = self.record(&open.key, &open.pod, &stored).await?;
                if in_force != stored {
                    self.backend.delete(&archive_key).await?;
                }
                self.forget_upload(id).await;
                return Ok(Published::Stored(in_force));
            }
        };
        self.backend.delete(&archive_key).await?;
        self.forget_upload(id).await;
        let failed = Stored::new(
            Outcome::Failed {
                error: reason.clone(),
            },
            open.manifest.clone(),
        );
        let in_force = self.record(&open.key, &open.pod, &failed).await?;
        Ok(match in_force.outcome {
            Outcome::Collected { .. } => Published::Stored(in_force),
            _ => Published::Damaged(reason),
        })
    }

    async fn forget_upload(&self, id: &UploadId) {
        if let Err(e) = self.backend.delete_prefix(&Self::upload_prefix(id)).await {
            tracing::warn!(upload = id.as_str(), error = %e, "could not remove a finished upload's metadata");
        }
    }

    pub async fn abort(&self, id: &UploadId) -> io::Result<()> {
        if let Some(open) = self.upload(id).await? {
            let archive_key = Self::archive_key(&open.key, &open.pod, id.as_str());
            if self
                .backend
                .get(&Self::upload_completed_key(id))
                .await?
                .is_some()
            {
                let kept = self.collected(&open.key, &open.pod).await?.is_some_and(|c| {
                    matches!(&c.outcome, Outcome::Collected { upload, .. } if upload == id.as_str())
                });
                if !kept {
                    self.backend.delete(&archive_key).await?;
                }
            } else if let Err(e) = self
                .backend
                .abort_multipart(&archive_key, &open.backend_upload_id)
                .await
            {
                tracing::warn!(upload = id.as_str(), error = %e, "could not abort multipart upload");
            }
        }
        self.backend.delete_prefix(&Self::upload_prefix(id)).await
    }

    pub async fn forget(&self, key: &JobKey) -> io::Result<()> {
        self.backend.delete_prefix(&Self::job_prefix(key)).await
    }

    pub async fn forget_environment(&self, home: &str, name_: &str) -> io::Result<()> {
        let home = name("namespace", home).map_err(io::Error::other)?;
        let env_name = name("environment", name_).map_err(io::Error::other)?;
        self.backend
            .delete_prefix(&format!("{ENVIRONMENTS}/{home}/{env_name}/"))
            .await
    }

    #[cfg(feature = "environments")]
    async fn forget_environment_uid(&self, env: &EnvironmentKey) -> io::Result<()> {
        self.backend.delete_prefix(&Self::env_prefix(env)).await
    }

    async fn sweep_uploads(&self, abandon: Duration) -> io::Result<()> {
        let now = SystemTime::now();
        let mut ids = BTreeSet::new();
        for object in self.backend.list(&format!("{UPLOADS}/")).await? {
            let mut parts = object.key.split('/').skip(1);
            if let (Some(namespace), Some(random)) = (parts.next(), parts.next())
                && let Some(id) = UploadId::parse(&format!("{namespace}.{random}"))
            {
                ids.insert(id.0);
            }
        }
        for raw in ids {
            let Some(id) = UploadId::parse(&raw) else {
                continue;
            };
            let Ok(Some(open)) = self.upload(&id).await else {
                continue;
            };
            let opened = SystemTime::UNIX_EPOCH + Duration::from_secs(open.opened);
            if now.duration_since(opened).is_ok_and(|age| age > abandon) {
                if let Err(e) = self.abort(&id).await {
                    tracing::warn!(upload = id.as_str(), error = %e, "could not remove an abandoned results upload");
                } else {
                    tracing::info!(upload = id.as_str(), "removed an abandoned results upload");
                }
            }
        }
        Ok(())
    }

    pub async fn sweep(
        &self,
        client: &kube::Client,
        guest_api: GuestApi,
        abandon: Duration,
    ) -> io::Result<()> {
        self.sweep_uploads(abandon).await?;
        let mut host_jobs = BTreeSet::new();
        for object in self.backend.list(&format!("{NAMESPACES}/")).await? {
            let mut parts = object.key.split('/');
            if parts.next() == Some(NAMESPACES)
                && let (Some(ns), Some(job), Some(uid), Some(_)) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                && let Ok(job_key) = JobKey::new(ns, job, uid)
            {
                host_jobs.insert(job_key);
            }
        }
        for key in host_jobs {
            self.sweep_job(client, key).await?;
        }
        #[cfg(feature = "environments")]
        self.sweep_environments(client, guest_api).await?;
        #[cfg(not(feature = "environments"))]
        let _ = guest_api;
        Ok(())
    }

    #[cfg(feature = "environments")]
    async fn sweep_environments(
        &self,
        client: &kube::Client,
        guest_api: GuestApi,
    ) -> io::Result<()> {
        let mut envs: BTreeSet<EnvironmentKey> = BTreeSet::new();
        let mut guest_jobs: BTreeSet<JobKey> = BTreeSet::new();
        for object in self.backend.list(&format!("{ENVIRONMENTS}/")).await? {
            let mut parts = object.key.split('/');
            if parts.next() == Some(ENVIRONMENTS)
                && let (Some(home), Some(env_name), Some(env_uid)) =
                    (parts.next(), parts.next(), parts.next())
                && let Ok(env) = EnvironmentKey::new(home, env_name, env_uid)
            {
                envs.insert(env.clone());
                if let (Some(ns), Some(job), Some(uid), Some(_)) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                    && let Ok(job_key) = JobKey::in_environment(env, ns, job, uid)
                {
                    guest_jobs.insert(job_key);
                }
            }
        }
        for env in envs {
            let api: Api<crate::environment::crd::LLMWorkloadEnvironment> =
                Api::namespaced(client.clone(), &env.home);
            let live = match api.get_opt(&env.name).await {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!(namespace = %env.home, environment = %env.name, %error, "reading environment during results sweep failed");
                    continue;
                }
            };
            let Some(live) = live.filter(|e| e.metadata.uid.as_deref() == Some(env.uid.as_str()))
            else {
                self.forget_environment_uid(&env).await?;
                tracing::info!(namespace = %env.home, environment = %env.name, uid = %env.uid, "removed the results of a deleted environment");
                continue;
            };
            let guest = match crate::environment::enter(client, &live, guest_api).await {
                Ok(guest) => guest,
                Err(error) => {
                    tracing::warn!(namespace = %env.home, environment = %env.name, %error, "connecting to guest during results sweep failed");
                    continue;
                }
            };
            for job_key in guest_jobs
                .iter()
                .filter(|k| k.environment.as_ref() == Some(&env))
            {
                self.sweep_job(&guest.client, job_key.clone()).await?;
            }
        }
        Ok(())
    }

    async fn sweep_job(&self, client: &kube::Client, key: JobKey) -> io::Result<()> {
        let jobs: Api<Job> = Api::namespaced(client.clone(), &key.namespace);
        let environment = key.environment.as_ref().map_or("", |e| e.name.as_str());
        let gone = match jobs.get_opt(&key.job).await {
            Ok(Some(job)) => job.metadata.uid.as_deref() != Some(key.uid.as_str()),
            Ok(None) => true,
            Err(error) => {
                tracing::warn!(environment, namespace = %key.namespace, job = %key.job, %error, "reading Job during results sweep failed");
                return Ok(());
            }
        };
        if gone {
            self.forget(&key).await?;
            tracing::info!(environment, namespace = %key.namespace, job = %key.job, uid = %key.uid, "removed the results of a deleted Job");
        }
        Ok(())
    }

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

/// Hashes and counts what it reads, keeping a failure of the reader beneath it apart from damage
/// in the bytes.
struct Hashing<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
    failed: Option<io::Error>,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                self.hasher.update(buf.get(..n).unwrap_or_default());
                self.bytes = self
                    .bytes
                    .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                Ok(n)
            }
            Err(e) => {
                let echo = io::Error::new(e.kind(), e.to_string());
                self.failed = Some(e);
                Err(echo)
            }
        }
    }
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn local_list(root: &Path, prefix: &str) -> io::Result<Vec<Listed>> {
    let base = root.join(prefix.trim_end_matches('/'));
    let mut keys = Vec::new();
    walk_local(root, &base, &mut keys)?;
    keys.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(keys)
}

fn walk_local(root: &Path, dir: &Path, out: &mut Vec<Listed>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk_local(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(Listed {
                key: rel.to_string_lossy().replace('\\', "/"),
                bytes: entry.metadata()?.len(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::results::Directory;
    use crate::results::store::*;
    use serde_json::{Value, json};
    #[cfg(feature = "environments")]
    use tower::ServiceExt;

    fn key(uid: &str) -> JobKey {
        JobKey::new("team-a", "bench", uid).unwrap()
    }

    fn guest_key(uid: &str) -> JobKey {
        let env = EnvironmentKey::new("team-a", "dev", "env-uid").unwrap();
        JobKey::in_environment(env, "default", "bench", uid).unwrap()
    }

    fn pod(name: &str) -> PodName {
        PodName::parse(name).unwrap()
    }

    async fn store() -> (Store, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        (Store::for_tests(root.path()).await.unwrap(), root)
    }

    /// A results directory of `bytes` bytes in one file: its manifest and archive.
    fn archived(bytes: usize) -> (Manifest, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("result.bin"), vec![7; bytes]).unwrap();
        let walked = Directory::walk(dir.path());
        let mut out = Vec::new();
        walked.archive(&mut out).unwrap();
        (walked.manifest, out)
    }

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn collected() -> Stored {
        Stored::new(
            Outcome::Collected {
                sha256: "ab".into(),
                archive_bytes: 3,
                upload: "team-a.00000000000000000000000000000000".into(),
            },
            Manifest::default(),
        )
    }

    fn open(key: JobKey, pod: &str, manifest: Manifest) -> Open {
        let (part_bytes, max_parts) = Open::parts_of(&manifest);
        Open {
            key,
            pod: PodName::parse(pod).unwrap(),
            pod_uid: "pod-uid".into(),
            audience: "https://k/results/upload".into(),
            token_sha256: "00".into(),
            manifest,
            part_bytes,
            max_parts,
            opened: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            backend_upload_id: String::new(),
        }
    }

    async fn sent(
        store: &Store,
        job: &JobKey,
        pod_name: &str,
        bytes: usize,
    ) -> (UploadId, Open, Vec<u8>) {
        let (manifest, archive) = archived(bytes);
        let Begin::Opened(id) = store
            .begin(open(job.clone(), pod_name, manifest), u64::MAX)
            .await
            .unwrap()
        else {
            panic!("opened");
        };
        let opened = store.upload(&id).await.unwrap().unwrap();
        store
            .put_part(&id, &opened, 1, archive.clone())
            .await
            .unwrap();
        (id, opened, archive)
    }

    async fn published(store: &Store, job: &JobKey, pod_name: &str, bytes: usize) -> Stored {
        let (id, opened, archive) = sent(store, job, pod_name, bytes).await;
        let parts = store.parts(&id).await.unwrap();
        match store
            .publish(&id, &opened, &parts, &sha256(&archive))
            .await
            .unwrap()
        {
            Published::Stored(stored) => stored,
            Published::Damaged(reason) => panic!("{reason}"),
        }
    }

    async fn archive_of(store: &Store, job: &JobKey, pod_name: &str, stored: &Stored) -> Vec<u8> {
        let mut stream = store
            .open_archive(job, &pod(pod_name), stored)
            .await
            .unwrap();
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        got
    }

    async fn archives(store: &Store, job: &JobKey) -> usize {
        store
            .backend
            .list(&Store::job_prefix(job))
            .await
            .unwrap()
            .iter()
            .filter(|o| o.key.ends_with(ARCHIVE))
            .count()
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
        let random = "0".repeat(32);
        for bad in [
            "",
            "../../../../etc",
            &"0".repeat(32),
            &format!("team-a.{}", "A".repeat(32)),
            &format!("../x.{random}"),
            &format!("a.b.{random}"),
        ] {
            assert_eq!(UploadId::parse(bad), None, "{bad}");
        }
        assert_eq!(
            UploadId::parse(&format!("team-a.{random}"))
                .unwrap()
                .namespace(),
            "team-a"
        );
    }

    #[tokio::test]
    async fn a_later_failure_never_replaces_collected_files() {
        let (store, _root) = store().await;
        let record = published(&store, &key("u1"), "p", 3).await;
        let (archive_bytes, files) = match &record.outcome {
            Outcome::Collected { archive_bytes, .. } => {
                (*archive_bytes, record.manifest.files.len())
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(files, 1);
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
        let (manifest, _) = archived(3);
        assert_eq!(
            store
                .begin(open(key("u1"), "p", manifest), u64::MAX)
                .await
                .unwrap(),
            Begin::Collected(record.clone())
        );
        let got = archive_of(&store, &key("u1"), "p", &record).await;
        assert_eq!(u64::try_from(got.len()).unwrap(), archive_bytes);

        let other = store.record(&key("u2"), &pod("p"), &failed).await.unwrap();
        assert_eq!(other, failed);
        store.forget(&key("u1")).await.unwrap();
        store.forget(&key("u2")).await.unwrap();
        assert!(store.pods(&key("u1")).await.unwrap().is_empty());
    }

    /// A finish that died after its parts were joined, before the archive was read back.
    async fn joined(store: &Store, id: &UploadId, opened: &Open) {
        let parts: Vec<Part> = store
            .parts(id)
            .await
            .unwrap()
            .into_iter()
            .map(|p| Part {
                number: i32::try_from(p.number).unwrap(),
                etag: p.etag,
            })
            .collect();
        let archive_key = Store::archive_key(&opened.key, &opened.pod, id.as_str());
        store
            .backend
            .complete_multipart(&archive_key, &opened.backend_upload_id, &parts)
            .await
            .unwrap();
        store
            .backend
            .put(&Store::upload_completed_key(id), b"{}".to_vec())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_finish_retried_after_its_parts_were_joined_publishes_them() {
        let (store, _root) = store().await;
        let (id, opened, archive) = sent(&store, &key("u1"), "p", 3).await;
        joined(&store, &id, &opened).await;
        let parts = store.parts(&id).await.unwrap();
        let Published::Stored(stored) = store
            .publish(&id, &opened, &parts, &sha256(&archive))
            .await
            .unwrap()
        else {
            panic!("a retried finish publishes");
        };
        assert_eq!(archive_of(&store, &key("u1"), "p", &stored).await, archive);
    }

    #[tokio::test]
    async fn aborting_a_joined_upload_removes_its_archive() {
        let (store, _root) = store().await;
        let (id, opened, _) = sent(&store, &key("u1"), "p", 3).await;
        joined(&store, &id, &opened).await;
        assert_eq!(archives(&store, &key("u1")).await, 1);
        store.abort(&id).await.unwrap();
        assert_eq!(archives(&store, &key("u1")).await, 0);
        assert_eq!(store.upload(&id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_upload_finished_after_another_collected_the_pod_leaves_the_first_in_force() {
        let (store, _root) = store().await;
        let (late, late_open, _) = sent(&store, &key("u1"), "p", 5).await;
        let first = store
            .record(
                &key("u1"),
                &pod("p"),
                &Stored {
                    outcome: Outcome::Collected {
                        sha256: "first".into(),
                        archive_bytes: 1,
                        upload: "team-a.11111111111111111111111111111111".into(),
                    },
                    ..collected()
                },
            )
            .await
            .unwrap();
        let parts = store.parts(&late).await.unwrap();
        assert_eq!(
            store
                .publish(&late, &late_open, &parts, "ignored")
                .await
                .unwrap(),
            Published::Stored(first.clone())
        );
        assert_eq!(
            store.read(&key("u1"), &pod("p")).await.unwrap(),
            Some(first)
        );
        assert_eq!(archives(&store, &key("u1")).await, 0);
        assert_eq!(store.upload(&late).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_archive_that_does_not_match_its_manifest_or_digest_is_failed_and_removed() {
        let (store, _root) = store().await;
        let (id, opened, _) = sent(&store, &key("u1"), "p", 5).await;
        let parts = store.parts(&id).await.unwrap();
        let Published::Damaged(reason) = store
            .publish(&id, &opened, &parts, &"0".repeat(64))
            .await
            .unwrap()
        else {
            panic!("a wrong digest is refused");
        };
        assert!(reason.contains("not the 0000"), "{reason}");
        assert!(matches!(
            store
                .read(&key("u1"), &pod("p"))
                .await
                .unwrap()
                .unwrap()
                .outcome,
            Outcome::Failed { .. }
        ));
        assert_eq!(archives(&store, &key("u1")).await, 0);

        let (_, other) = archived(6);
        let (manifest, _) = archived(5);
        let Begin::Opened(id) = store
            .begin(open(key("u1"), "p", manifest), u64::MAX)
            .await
            .unwrap()
        else {
            panic!("opened");
        };
        let opened = store.upload(&id).await.unwrap().unwrap();
        store
            .put_part(&id, &opened, 1, other.clone())
            .await
            .unwrap();
        let parts = store.parts(&id).await.unwrap();
        let Published::Damaged(reason) = store
            .publish(&id, &opened, &parts, &sha256(&other))
            .await
            .unwrap()
        else {
            panic!("an archive of other files is refused");
        };
        assert!(reason.contains("result.bin"), "{reason}");
        assert_eq!(archives(&store, &key("u1")).await, 0);

        let record = published(&store, &key("u1"), "p", 5).await;
        assert!(record.receipt().is_some());
        assert_eq!(archives(&store, &key("u1")).await, 1);
    }

    #[tokio::test]
    async fn a_namespaces_archives_environments_and_open_uploads_count_against_its_quota() {
        let (store, _root) = store().await;
        let a = published(&store, &key("u1"), "p", 100).await;
        let b = published(&store, &guest_key("e1"), "p", 50).await;
        published(
            &store,
            &JobKey::new("team-b", "bench", "u").unwrap(),
            "p",
            1000,
        )
        .await;
        let stored = [a, b]
            .iter()
            .map(|s| s.receipt().unwrap().archive_bytes)
            .sum::<u64>();
        assert_eq!(store.used("team-a").await.unwrap(), stored);

        let (manifest, _) = archived(10);
        let first = open(key("u2"), "q", manifest.clone());
        let reserved = first.reserved();
        let quota = stored + reserved;
        let Begin::Opened(id) = store.begin(first.clone(), quota).await.unwrap() else {
            panic!("the first upload fits");
        };
        assert_eq!(store.used("team-a").await.unwrap(), quota);
        assert_eq!(
            store
                .begin(open(key("u2"), "r", manifest), quota)
                .await
                .unwrap(),
            Begin::OverQuota {
                namespace: "team-a".into(),
                used: quota,
                wanted: reserved,
                limit: quota,
            }
        );
        let Begin::Opened(again) = store.begin(first, quota).await.unwrap() else {
            panic!("a pod's new upload takes the place of its old one");
        };
        assert_eq!(store.upload(&id).await.unwrap(), None);
        store.abort(&again).await.unwrap();
        assert_eq!(store.used("team-a").await.unwrap(), stored);
    }

    #[tokio::test]
    async fn an_abandoned_upload_is_swept_and_its_room_returned() {
        let (store, _root) = store().await;
        let (manifest, archive) = archived(3);
        let mut stale = open(key("live"), "p", manifest.clone());
        stale.opened -= 3600;
        let Begin::Opened(stale_id) = store.begin(stale, u64::MAX).await.unwrap() else {
            panic!("opened");
        };
        let stale_open = store.upload(&stale_id).await.unwrap().unwrap();
        store
            .put_part(&stale_id, &stale_open, 1, archive)
            .await
            .unwrap();
        let fresh_open = open(key("live"), "q", manifest);
        let fresh_reserved = fresh_open.reserved();
        let Begin::Opened(fresh) = store.begin(fresh_open, u64::MAX).await.unwrap() else {
            panic!("opened");
        };

        store
            .sweep(
                &cluster(Some("live")),
                GuestApi::Service,
                Duration::from_secs(600),
            )
            .await
            .unwrap();
        assert_eq!(store.upload(&stale_id).await.unwrap(), None);
        assert!(store.parts(&stale_id).await.unwrap().is_empty());
        assert!(store.upload(&fresh).await.unwrap().is_some());
        assert_eq!(store.used("team-a").await.unwrap(), fresh_reserved);
    }

    fn cluster(job_uid: Option<&'static str>) -> kube::Client {
        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| async move {
            let (status, body) = match (req.uri().path(), job_uid) {
                ("/apis/batch/v1/namespaces/team-a/jobs/bench", Some(uid)) => (
                    http::StatusCode::OK,
                    json!({
                        "apiVersion": "batch/v1",
                        "kind": "Job",
                        "metadata": {"name": "bench", "namespace": "team-a", "uid": uid}
                    }),
                ),
                ("/apis/batch/v1/namespaces/team-a/jobs/bench", None) => (
                    http::StatusCode::NOT_FOUND,
                    json!({"kind": "Status", "status": "Failure", "reason": "NotFound", "code": 404}),
                ),
                _ => (
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"kind": "Status", "status": "Failure", "code": 500}),
                ),
            };
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
        });
        let _ = Value::Null;
        kube::Client::new(service, "default")
    }

    const ABANDON: Duration = Duration::from_secs(600);

    #[tokio::test]
    async fn a_sweep_removes_the_files_of_a_deleted_or_recreated_job_only() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_tests(root.path()).await.unwrap();
        store
            .record(&key("old"), &pod("p"), &collected())
            .await
            .unwrap();
        store
            .record(&key("live"), &pod("p"), &collected())
            .await
            .unwrap();
        let other = JobKey::new("team-a", "unreachable", "u").unwrap();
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
        assert!(store.read(&other, &pod("p")).await.unwrap().is_some());
    }

    #[cfg(feature = "environments")]
    #[tokio::test]
    async fn a_sweep_removes_an_environments_files_when_the_environment_is_gone_or_recreated() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::for_tests(root.path()).await.unwrap();
        let env_old = EnvironmentKey::new("team-a", "dev", "old").unwrap();
        let env_live = EnvironmentKey::new("team-a", "dev", "live").unwrap();
        let old_job = JobKey::in_environment(env_old, "default", "bench", "u").unwrap();
        let live_job = JobKey::in_environment(env_live, "default", "bench", "u").unwrap();
        store
            .record(&old_job, &pod("p"), &collected())
            .await
            .unwrap();
        store
            .record(&live_job, &pod("p"), &collected())
            .await
            .unwrap();

        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| async move {
            let (status, body) = match req.uri().path() {
                "/apis/llm.redhat.com/v1alpha1/namespaces/team-a/llmworkloadenvironments/dev" => (
                    http::StatusCode::OK,
                    json!({
                        "apiVersion": "llm.redhat.com/v1alpha1",
                        "kind": "LLMWorkloadEnvironment",
                        "metadata": {"name": "dev", "namespace": "team-a", "uid": "live"},
                        "spec": {},
                        "status": {"phase": "Ready"}
                    }),
                ),
                _ => (
                    http::StatusCode::NOT_FOUND,
                    json!({"kind": "Status", "status": "Failure", "reason": "NotFound", "code": 404}),
                ),
            };
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
        });
        let client = kube::Client::new(service.boxed(), "default");
        store
            .sweep(&client, GuestApi::Service, ABANDON)
            .await
            .unwrap();
        assert!(store.read(&old_job, &pod("p")).await.unwrap().is_none());
        assert!(store.read(&live_job, &pod("p")).await.unwrap().is_some());
    }
}
