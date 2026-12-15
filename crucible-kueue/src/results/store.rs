//! The server's results store: one directory per Job, keyed by where the Job is (a namespace of
//! this cluster, or a namespace of an environment's guest), its name and its uid, holding each
//! pod's archive and the record of what became of its upload. A Job's files live exactly as long
//! as the Job: [`Store::sweep`] removes those of a Job that is gone or was recreated, and those
//! of every Job in an environment that is gone or was recreated.

use crate::config::GuestApi;
use crate::results::Manifest;
use k8s_openapi::api::batch::v1::Job;
use kube::Api;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const ARCHIVE: &str = ".tar.gz";
const RECORD: &str = ".json";
const PARTIAL: &str = ".part";

/// How long an upload's partial file may sit before a sweep takes it for abandoned.
const ABANDONED: Duration = Duration::from_secs(6 * 3600);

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

/// An LLMWorkloadEnvironment, by the namespace it is in, its name and its uid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentKey {
    home: String,
    name: String,
    uid: String,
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
}

/// One Job's place in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobKey {
    environment: Option<EnvironmentKey>,
    namespace: String,
    job: String,
    uid: String,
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
}

/// A pod's name, checked to be one path component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodName(String);

impl PodName {
    pub fn parse(raw: &str) -> Result<Self, BadName> {
        name("pod", raw).map(Self)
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
    /// The upload broke off or did not match its manifest; nothing is stored.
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fails unless the store's directory exists, or can be made, and takes a file.
    pub async fn check(&self) -> io::Result<()> {
        tokio::fs::create_dir_all(&self.root).await?;
        let probe = self.root.join(format!(".probe{PARTIAL}"));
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

    /// A new file for an upload in progress, which [`Store::commit`] makes the pod's archive.
    pub async fn partial(
        &self,
        key: &JobKey,
        pod: &PodName,
    ) -> io::Result<(PathBuf, tokio::fs::File)> {
        tokio::fs::create_dir_all(self.dir(key)).await?;
        loop {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path =
                self.dir(key)
                    .join(format!("{}.{}-{nanos}{PARTIAL}", pod.0, std::process::id()));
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

    pub async fn commit(&self, key: &JobKey, pod: &PodName, partial: &Path) -> io::Result<()> {
        tokio::fs::rename(partial, self.archive(key, pod)).await
    }

    /// Records what became of `pod`'s upload, replacing any earlier record. A record that is not
    /// [`Outcome::Collected`] removes the pod's archive.
    pub async fn record(&self, key: &JobKey, pod: &PodName, stored: &Stored) -> io::Result<()> {
        tokio::fs::create_dir_all(self.dir(key)).await?;
        if !matches!(stored.outcome, Outcome::Collected { .. }) {
            match tokio::fs::remove_file(self.archive(key, pod)).await {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let temp = self.file(key, pod, ".json.part");
        tokio::fs::write(&temp, serde_json::to_vec(stored)?).await?;
        tokio::fs::rename(&temp, self.file(key, pod, RECORD)).await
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

    /// Removes the files of every Job that no longer exists under the uid they were stored for,
    /// with every Job of an environment that is gone or was recreated, and partial uploads
    /// abandoned long ago. A Job or environment whose existence cannot be read is kept.
    pub async fn sweep(&self, client: &kube::Client, guest_api: GuestApi) -> io::Result<()> {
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

    /// Removes the Job's files when the Job is gone, else its abandoned partial uploads; `client`
    /// reads the cluster the Job is in.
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
            return Ok(());
        }
        let mut entries = tokio::fs::read_dir(self.dir(&key)).await?;
        while let Some(entry) = entries.next_entry().await? {
            let abandoned = entry.file_name().to_string_lossy().ends_with(PARTIAL)
                && entry
                    .metadata()
                    .await?
                    .modified()?
                    .elapsed()
                    .is_ok_and(|age| age > ABANDONED);
            if abandoned {
                tokio::fs::remove_file(entry.path()).await?;
            }
        }
        Ok(())
    }

    /// Sweeps every `period`, for as long as the server runs.
    pub async fn sweep_every(self, client: kube::Client, guest_api: GuestApi, period: Duration) {
        let mut tick = tokio::time::interval(period);
        loop {
            tick.tick().await;
            if let Err(error) = self.sweep(&client, guest_api).await {
                tracing::warn!(%error, "sweeping the results store failed");
            }
        }
    }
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

    fn collected() -> Stored {
        Stored::new(
            Outcome::Collected {
                sha256: "ab".into(),
                archive_bytes: 3,
            },
            Manifest {
                files: vec![Entry {
                    path: "a".into(),
                    bytes: 1,
                }],
                unread: Vec::new(),
            },
        )
    }

    #[test]
    fn only_kubernetes_names_become_path_components() {
        for bad in ["", ".", "..", "a/b", "../x", "A", "a b"] {
            assert!(PodName::parse(bad).is_err(), "{bad}");
            assert!(JobKey::new(bad, "j", "u").is_err(), "{bad}");
        }
        assert!(JobKey::new("team-a", "bench.v1", "0b6f2c1e-aaaa").is_ok());
    }

    #[tokio::test]
    async fn a_record_is_read_back_and_a_failure_removes_the_archive() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let (partial, _) = store.partial(&key("u1"), &pod("p")).await.unwrap();
        tokio::fs::write(&partial, b"tgz").await.unwrap();
        store.commit(&key("u1"), &pod("p"), &partial).await.unwrap();
        let record = collected();
        store.record(&key("u1"), &pod("p"), &record).await.unwrap();
        assert_eq!(
            store.read(&key("u1"), &pod("p")).await.unwrap(),
            Some(record)
        );
        assert_eq!(store.pods(&key("u1")).await.unwrap(), [pod("p")]);
        assert_eq!(
            std::fs::read(store.archive(&key("u1"), &pod("p"))).unwrap(),
            b"tgz"
        );
        assert_eq!(store.read(&key("u2"), &pod("p")).await.unwrap(), None);

        let failed = Stored::new(
            Outcome::Failed {
                error: "cut".into(),
            },
            Manifest::default(),
        );
        store.record(&key("u1"), &pod("p"), &failed).await.unwrap();
        assert!(!store.archive(&key("u1"), &pod("p")).exists());
        let raw: Value = serde_json::from_slice(
            &std::fs::read(store.file(&key("u1"), &pod("p"), RECORD)).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["state"], "failed");
        assert_eq!(raw["error"], "cut");

        store.forget(&key("u1")).await.unwrap();
        assert!(store.pods(&key("u1")).await.unwrap().is_empty());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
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
            .sweep(&cluster(Some("live")), GuestApi::Service)
            .await
            .unwrap();
        assert!(store.read(&key("old"), &pod("p")).await.unwrap().is_none());
        assert!(store.read(&key("live"), &pod("p")).await.unwrap().is_some());
        assert!(store.read(&other, &pod("p")).await.unwrap().is_some());

        store
            .sweep(&cluster(None), GuestApi::Service)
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
            .sweep(&environments(None, Some("live")), GuestApi::Service)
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
            .sweep(&environments(None, None), GuestApi::Service)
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
