//! `POST /results/upload`: where a Job's collector opens an upload of its pod's files. The caller
//! is the pod itself: its projected service account token, bound to this server's audience, is
//! checked with a TokenReview, and the pod it names must be a live pod of a Job planned with
//! results in a namespace this server serves. Nothing the request says decides which Job the
//! files belong to.
//!
//! `POST /results/upload/{namespace}/{environment}` takes the same from a pod in an environment's
//! guest. The guest's own API server issued its token, bound to that environment's audience, so
//! the guest's API server reviews it and its pod and Job are read from the guest. A token from
//! any other cluster or environment fails that review.
//!
//! An open upload takes its archive's parts at `PUT /results/uploads/{upload}/{part}`, each with
//! its digest, and is finished at `POST /results/uploads/{upload}`, which checks the joined
//! archive against the manifest before it is kept, or dropped with `DELETE`. Only the token the
//! upload was opened with, or one the same pod was issued since, reaches it.

use crate::collector;
use crate::config::GuestApi;
use crate::namespaces::Namespaces;
use crate::results::store::{
    BadName, Begin, EnvironmentKey, JobKey, Open, Outcome, PodName, Store, Stored, Unassembled,
    UploadId,
};
use crate::results::{Begun, Finish, MAX_MANIFEST_BYTES, Manifest, SHA256_HEADER};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use kube::Api;
use kube::api::PostParams;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub const PATH: &str = "/results/upload";

/// Where open uploads take their parts.
pub const UPLOADS: &str = "/results/uploads";

const MAX_FINISH_BYTES: usize = 64 * 1024;

const POD_NAME: &str = "authentication.kubernetes.io/pod-name";
const POD_UID: &str = "authentication.kubernetes.io/pod-uid";
const SERVICE_ACCOUNT: &str = "system:serviceaccount:";

/// What the upload routes need.
pub struct Uploads {
    /// This server's own credential: it reviews tokens and reads pods and Jobs.
    pub client: kube::Client,
    pub namespaces: Arc<Namespaces>,
    pub store: Store,
    /// The audience a collector's token must be bound to.
    pub audience: String,
    /// The most bytes of files one pod's upload may hold.
    pub max_bytes: u64,
    /// The most bytes one namespace's results, its environments' included, may take.
    pub namespace_max_bytes: u64,
    pub guest_api: GuestApi,
}

/// The audience of the tokens of collectors in environment `environment` of namespace `home`,
/// and where they upload: `audience` and the environment.
pub fn environment_url(audience: &str, home: &str, environment: &str) -> String {
    format!("{audience}/{home}/{environment}")
}

/// Where a token is reviewed and the pod it names is read: this cluster, or an environment's
/// guest.
struct Cluster {
    client: kube::Client,
    audience: String,
    environment: Option<EnvironmentKey>,
}

#[derive(Debug, thiserror::Error)]
enum Refused {
    #[error("the request carries no bearer token")]
    NoToken,
    #[error("the token was not accepted for this server: {0}")]
    Token(String),
    #[error("reviewing the token failed: {0}")]
    Review(String),
    #[error("this server does not serve namespace {0}")]
    NotServed(String),
    #[cfg(feature = "environments")]
    #[error("namespace {namespace} has no environment {environment}")]
    NoEnvironment {
        namespace: String,
        environment: String,
    },
    #[cfg(feature = "environments")]
    #[error("environment {environment}'s guest could not be reached: {reason}")]
    Guest { environment: String, reason: String },
    #[error("pod {0} is not a live pod carrying this server's results collector")]
    NotCollecting(String),
    #[error("the token names pod {got}, not pod {want}, which opened this upload")]
    OtherPod { got: String, want: String },
    #[error("reading {what} failed: {source}")]
    Kube {
        what: String,
        #[source]
        source: kube::Error,
    },
    #[error(transparent)]
    Name(#[from] BadName),
}

impl Refused {
    fn status(&self) -> StatusCode {
        match self {
            Self::NoToken | Self::Token(_) => StatusCode::UNAUTHORIZED,
            Self::NotServed(_) | Self::NotCollecting(_) | Self::OtherPod { .. } | Self::Name(_) => {
                StatusCode::FORBIDDEN
            }
            #[cfg(feature = "environments")]
            Self::NoEnvironment { .. } => StatusCode::FORBIDDEN,
            Self::Review(_) | Self::Kube { .. } => StatusCode::BAD_GATEWAY,
            #[cfg(feature = "environments")]
            Self::Guest { .. } => StatusCode::BAD_GATEWAY,
        }
    }

    fn answer(self) -> Response {
        tracing::warn!(error = %self, "results upload refused");
        error(self.status(), self.to_string())
    }
}

fn answer(status: StatusCode, body: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn error(status: StatusCode, error: impl std::fmt::Display) -> Response {
    answer(status, json!({"error": error.to_string()}))
}

fn storage(error: std::io::Error) -> Response {
    tracing::error!(%error, "the results store failed");
    self::error(
        StatusCode::INSUFFICIENT_STORAGE,
        format!("the results store failed: {error}"),
    )
}

/// The pod a token was issued to: namespace, name and uid.
struct PodToken {
    namespace: String,
    pod: String,
    uid: String,
}

async fn review(client: &kube::Client, token: String, audience: &str) -> Result<PodToken, Refused> {
    let review = TokenReview {
        spec: TokenReviewSpec {
            token: Some(token),
            audiences: Some(vec![audience.to_string()]),
        },
        ..TokenReview::default()
    };
    let status = Api::<TokenReview>::all(client.clone())
        .create(&PostParams::default(), &review)
        .await
        .map_err(|e| Refused::Review(e.to_string()))?
        .status
        .ok_or_else(|| Refused::Review("the API server answered no status".into()))?;
    if status.authenticated != Some(true) {
        return Err(Refused::Token(
            status.error.unwrap_or_else(|| "not authenticated".into()),
        ));
    }
    if !status
        .audiences
        .as_ref()
        .is_some_and(|a| a.iter().any(|a| a == audience))
    {
        return Err(Refused::Token(format!("it is not bound to {audience}")));
    }
    let user = status.user.unwrap_or_default();
    let extra = user.extra.unwrap_or_default();
    let first = |key: &str| extra.get(key).and_then(|v| v.first()).cloned();
    let namespace = user
        .username
        .as_deref()
        .and_then(|u| u.strip_prefix(SERVICE_ACCOUNT))
        .and_then(|rest| rest.split(':').next())
        .map(str::to_string);
    match (namespace, first(POD_NAME), first(POD_UID)) {
        (Some(namespace), Some(pod), Some(uid)) => Ok(PodToken {
            namespace,
            pod,
            uid,
        }),
        _ => Err(Refused::Token(
            "it is no service account token bound to a pod".into(),
        )),
    }
}

/// The Job whose live pod the token names in `cluster`, when that Job was planned with results.
async fn job_of(
    uploads: &Uploads,
    cluster: &Cluster,
    token: &PodToken,
) -> Result<(JobKey, PodName), Refused> {
    if cluster.environment.is_none() && !uploads.namespaces.serves(&token.namespace).await {
        return Err(Refused::NotServed(token.namespace.clone()));
    }
    let not_collecting = || Refused::NotCollecting(token.pod.clone());
    let kube = |what: String| move |source| Refused::Kube { what, source };
    let pod = Api::<Pod>::namespaced(cluster.client.clone(), &token.namespace)
        .get_opt(&token.pod)
        .await
        .map_err(kube(format!("pod {}", token.pod)))?
        .ok_or_else(not_collecting)?;
    if pod.metadata.uid.as_deref() != Some(token.uid.as_str()) || !collector::collects(&pod) {
        return Err(not_collecting());
    }
    let owner = pod
        .metadata
        .owner_references
        .unwrap_or_default()
        .into_iter()
        .find(|o| o.controller == Some(true) && o.kind == "Job" && o.api_version == "batch/v1")
        .ok_or_else(not_collecting)?;
    let job = Api::<Job>::namespaced(cluster.client.clone(), &token.namespace)
        .get_opt(&owner.name)
        .await
        .map_err(kube(format!("Job {}", owner.name)))?
        .ok_or_else(not_collecting)?;
    let planned = job
        .spec
        .and_then(|s| s.template.spec)
        .and_then(|s| s.init_containers)
        .is_some_and(|l| l.iter().any(|c| c.name == collector::NAME));
    if job.metadata.uid.as_deref() != Some(owner.uid.as_str()) || !planned {
        return Err(not_collecting());
    }
    let key = match &cluster.environment {
        None => JobKey::new(&token.namespace, &owner.name, &owner.uid)?,
        Some(env) => {
            JobKey::in_environment(env.clone(), &token.namespace, &owner.name, &owner.uid)?
        }
    };
    Ok((key, PodName::parse(&token.pod)?))
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn host(uploads: &Uploads) -> Cluster {
    Cluster {
        client: uploads.client.clone(),
        audience: uploads.audience.clone(),
        environment: None,
    }
}

/// This cluster's view of environment `environment` in `home`: its key, and its guest.
#[cfg(feature = "environments")]
async fn guest_of(uploads: &Uploads, home: &str, environment: &str) -> Result<Cluster, Refused> {
    use crate::environment::crd::LLMWorkloadEnvironment;
    if !uploads.namespaces.serves(home).await {
        return Err(Refused::NotServed(home.to_string()));
    }
    let missing = || Refused::NoEnvironment {
        namespace: home.to_string(),
        environment: environment.to_string(),
    };
    let obj = Api::<LLMWorkloadEnvironment>::namespaced(uploads.client.clone(), home)
        .get_opt(environment)
        .await
        .map_err(|source| Refused::Kube {
            what: format!("environment {environment}"),
            source,
        })?
        .ok_or_else(missing)?;
    let key = EnvironmentKey::new(home, environment, obj.metadata.uid.as_deref().unwrap_or(""))?;
    let guest = crate::environment::enter(&uploads.client, &obj, uploads.guest_api)
        .await
        .map_err(|e| Refused::Guest {
            environment: environment.to_string(),
            reason: e.to_string(),
        })?;
    Ok(Cluster {
        client: guest.client,
        audience: environment_url(&uploads.audience, home, environment),
        environment: Some(key),
    })
}

/// Where the Jobs of `environment`, or of this cluster, are read.
async fn cluster_of(
    uploads: &Uploads,
    environment: Option<&EnvironmentKey>,
) -> Result<Cluster, Refused> {
    let Some(env) = environment else {
        return Ok(host(uploads));
    };
    #[cfg(feature = "environments")]
    {
        let cluster = guest_of(uploads, env.home(), env.name()).await?;
        match &cluster.environment {
            Some(now) if now == env => Ok(cluster),
            _ => Err(Refused::NoEnvironment {
                namespace: env.home().to_string(),
                environment: env.name().to_string(),
            }),
        }
    }
    #[cfg(not(feature = "environments"))]
    Err(Refused::NotServed(env.home().to_string()))
}

#[derive(Debug, thiserror::Error)]
enum Unread {
    #[error("it is longer than {0} bytes")]
    TooLong(usize),
    #[error("it broke off: {0}")]
    BrokeOff(String),
}

/// A whole request body of at most `limit` bytes.
async fn read_body(body: Body, limit: usize) -> Result<Vec<u8>, Unread> {
    let mut stream = body.into_data_stream();
    let mut read = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| Unread::BrokeOff(e.to_string()))?;
        if read.len().saturating_add(chunk.len()) > limit {
            return Err(Unread::TooLong(limit));
        }
        read.extend_from_slice(&chunk);
    }
    Ok(read)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn collected(stored: &Stored) -> Option<Response> {
    stored
        .receipt()
        .map(|receipt| answer(StatusCode::OK, json!(Begun::Collected(receipt))))
}

async fn begin(State(uploads): State<Arc<Uploads>>, headers: HeaderMap, body: Body) -> Response {
    open(&uploads, Ok(host(&uploads)), &headers, body).await
}

#[cfg(feature = "environments")]
async fn begin_in_environment(
    State(uploads): State<Arc<Uploads>>,
    axum::extract::Path((home, environment)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let cluster = guest_of(&uploads, &home, &environment).await;
    open(&uploads, cluster, &headers, body).await
}

/// Opens an upload for the pod a request's token names in `cluster`, of the files its manifest
/// lists, or answers why not.
async fn open(
    uploads: &Uploads,
    cluster: Result<Cluster, Refused>,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let identified = async {
        let cluster = cluster?;
        let raw = bearer(headers).ok_or(Refused::NoToken)?;
        let token = review(&cluster.client, raw.clone(), &cluster.audience).await?;
        let (key, pod) = job_of(uploads, &cluster, &token).await?;
        Ok::<_, Refused>((key, pod, token.uid, digest(&raw), cluster.audience))
    };
    let (key, pod, pod_uid, token_sha256, audience) = match identified.await {
        Ok(found) => found,
        Err(refused) => return refused.answer(),
    };
    let environment = key.environment().map_or("", |e| e.name()).to_string();
    let manifest = match read_body(body, MAX_MANIFEST_BYTES).await {
        Ok(raw) => serde_json::from_slice::<Manifest>(&raw)
            .map_err(|e| format!("the manifest is not a manifest: {e}")),
        Err(e @ Unread::TooLong(_)) => Err(format!("the manifest is refused: {e}")),
        Err(e @ Unread::BrokeOff(_)) => {
            return error(StatusCode::BAD_REQUEST, format!("the manifest {e}"));
        }
    };
    let manifest = match manifest {
        Ok(manifest) => manifest,
        Err(reason) => {
            tracing::warn!(environment, namespace = key.namespace(), job = key.job(), pod = pod.as_str(), %reason, "results upload refused");
            return error(StatusCode::UNPROCESSABLE_ENTITY, reason);
        }
    };
    let total = manifest.bytes();
    if total > uploads.max_bytes {
        let reason = format!(
            "the files total {total} bytes, over the {} bytes this server takes from one pod",
            uploads.max_bytes
        );
        let refused = Stored::new(
            Outcome::Refused {
                reason: reason.clone(),
            },
            manifest,
        );
        return match uploads.store.record(&key, &pod, &refused).await {
            Ok(in_force) => collected(&in_force).unwrap_or_else(|| {
                tracing::warn!(
                    environment,
                    namespace = key.namespace(),
                    job = key.job(),
                    pod = pod.as_str(),
                    bytes = total,
                    "results upload refused over the pod limit"
                );
                error(StatusCode::PAYLOAD_TOO_LARGE, reason)
            }),
            Err(e) => storage(e),
        };
    }
    let (part_bytes, max_parts) = Open::parts_of(&manifest);
    let open = Open {
        key,
        pod,
        pod_uid,
        audience,
        token_sha256,
        manifest,
        part_bytes,
        max_parts,
        opened: now(),
    };
    let (key, pod) = (&open.key, &open.pod);
    match uploads
        .store
        .begin(&open, uploads.namespace_max_bytes)
        .await
    {
        Ok(Begin::Opened(id)) => {
            tracing::info!(
                environment,
                namespace = key.namespace(),
                job = key.job(),
                pod = pod.as_str(),
                upload = id.as_str(),
                files = open.manifest.files.len(),
                bytes = total,
                "results upload opened"
            );
            answer(
                StatusCode::CREATED,
                json!(Begun::Open {
                    upload: id.as_str().to_string(),
                    part_bytes,
                    location: format!("{UPLOADS}/{}", id.as_str()),
                }),
            )
        }
        Ok(Begin::Collected(stored)) => collected(&stored).unwrap_or_else(|| {
            storage(std::io::Error::other("a collected record holds no receipt"))
        }),
        Ok(Begin::OverQuota {
            namespace,
            used,
            wanted,
            limit,
        }) => {
            tracing::warn!(
                environment,
                namespace,
                job = key.job(),
                pod = pod.as_str(),
                used,
                wanted,
                limit,
                "results upload deferred over the namespace quota"
            );
            error(
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "namespace {namespace} holds {used} bytes of results and open uploads, and this upload may take {wanted} more, over its {limit}-byte quota; try again once Jobs' results are deleted or other uploads finish"
                ),
            )
        }
        Err(e) => storage(e),
    }
}

/// The open upload `raw` names, when the request's token is the one it was opened with or one
/// issued since to the same pod.
async fn authorized(
    uploads: &Uploads,
    raw: &str,
    headers: &HeaderMap,
) -> Result<(UploadId, Open), Box<Response>> {
    let missing = || {
        Box::new(error(
            StatusCode::NOT_FOUND,
            format!("there is no upload {raw:?}"),
        ))
    };
    let id = UploadId::parse(raw).ok_or_else(missing)?;
    let open = match uploads.store.upload(&id).await {
        Ok(Some(open)) => open,
        Ok(None) => return Err(missing()),
        Err(e) => return Err(Box::new(storage(e))),
    };
    let token = bearer(headers).ok_or_else(|| Box::new(Refused::NoToken.answer()))?;
    if crucible_crypto::constant_time_eq(digest(&token).as_bytes(), open.token_sha256.as_bytes()) {
        return Ok((id, open));
    }
    let reviewed = async {
        let cluster = cluster_of(uploads, open.key.environment()).await?;
        let got = review(&cluster.client, token, &open.audience).await?;
        if got.namespace != open.key.namespace()
            || got.pod != open.pod.as_str()
            || got.uid != open.pod_uid
        {
            return Err(Refused::OtherPod {
                got: format!("{}/{}", got.namespace, got.pod),
                want: format!("{}/{}", open.key.namespace(), open.pod.as_str()),
            });
        }
        Ok(())
    };
    match reviewed.await {
        Ok(()) => Ok((id, open)),
        Err(refused) => Err(Box::new(refused.answer())),
    }
}

#[derive(Debug, thiserror::Error)]
enum PartLost {
    #[error("it is longer than the upload's {0}-byte parts")]
    TooLong(u64),
    #[error("it broke off after {bytes} bytes: {error}")]
    BrokeOff { bytes: u64, error: String },
    #[error("storing it failed: {0}")]
    Storage(std::io::Error),
}

/// Writes a part's bytes to `file`; answers their digest and length.
async fn receive_part(
    mut file: tokio::fs::File,
    body: Body,
    most: u64,
) -> Result<(String, u64), PartLost> {
    let mut stream = body.into_data_stream();
    let mut hash = Sha256::new();
    let mut bytes: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| PartLost::BrokeOff {
            bytes,
            error: e.to_string(),
        })?;
        bytes = bytes.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if bytes > most {
            return Err(PartLost::TooLong(most));
        }
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(PartLost::Storage)?;
    }
    file.sync_all().await.map_err(PartLost::Storage)?;
    Ok((hex::encode(hash.finalize()), bytes))
}

async fn discard(path: &Path) {
    if let Err(error) = tokio::fs::remove_file(path).await {
        tracing::warn!(path = %path.display(), %error, "could not remove a received part");
    }
}

async fn put_part(
    State(uploads): State<Arc<Uploads>>,
    axum::extract::Path((raw, part)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (id, open) = match authorized(&uploads, &raw, &headers).await {
        Ok(found) => found,
        Err(refused) => return *refused,
    };
    let part = match part.parse::<u32>() {
        Ok(n) if (1..=open.max_parts).contains(&n) => n,
        _ => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "part {part:?} is not one of the upload's parts, 1 to {}",
                    open.max_parts
                ),
            );
        }
    };
    let Some(want) = headers
        .get(SHA256_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
    else {
        return error(
            StatusCode::BAD_REQUEST,
            format!("part {part} carries no {SHA256_HEADER} header"),
        );
    };
    let (received, file) = match uploads.store.part_file(&id, part).await {
        Ok(opened) => opened,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return error(StatusCode::NOT_FOUND, format!("there is no upload {raw:?}"));
        }
        Err(e) => return storage(e),
    };
    let (sha256, bytes) = match receive_part(file, body, open.part_bytes).await {
        Ok(got) => got,
        Err(lost) => {
            discard(&received).await;
            return match lost {
                PartLost::Storage(e) => storage(e),
                PartLost::TooLong(_) => error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("part {part}: {lost}"),
                ),
                PartLost::BrokeOff { .. } => {
                    error(StatusCode::BAD_REQUEST, format!("part {part}: {lost}"))
                }
            };
        }
    };
    if sha256 != want {
        discard(&received).await;
        return error(
            StatusCode::BAD_REQUEST,
            format!("part {part}'s {bytes} bytes have digest {sha256}, not the {want} sent"),
        );
    }
    match uploads.store.keep_part(&id, part, &received).await {
        Ok(()) => answer(
            StatusCode::OK,
            json!({"part": part, "bytes": bytes, "sha256": sha256}),
        ),
        Err(e) => {
            discard(&received).await;
            storage(e)
        }
    }
}

/// Whether parts `held` are exactly 1 to `parts`, every one but the last `part_bytes` long.
fn complete(held: &[(u32, u64)], parts: u32, part_bytes: u64) -> Result<(), String> {
    if parts == 0 {
        return Err("an archive is sent in at least one part".into());
    }
    let want = usize::try_from(parts).unwrap_or(usize::MAX);
    for (i, n) in (1..=parts).enumerate() {
        match held.get(i) {
            Some((got, _)) if *got == n => {}
            _ => return Err(format!("part {n} of {parts} has not been received")),
        }
    }
    if let Some((extra, _)) = held.get(want) {
        return Err(format!(
            "the upload holds part {extra}, past the {parts} its archive was sent in"
        ));
    }
    let short = held
        .iter()
        .take(want.saturating_sub(1))
        .find(|(_, len)| *len != part_bytes);
    match short {
        Some((n, len)) => Err(format!(
            "part {n} holds {len} bytes; every part but the last holds {part_bytes}"
        )),
        None => Ok(()),
    }
}

/// Records that upload `id` failed and drops it, unless the pod's files are collected.
async fn failed(uploads: &Uploads, id: &UploadId, open: &Open, reason: String) -> Response {
    let (key, pod) = (&open.key, &open.pod);
    let record = Stored::new(
        Outcome::Failed {
            error: reason.clone(),
        },
        open.manifest.clone(),
    );
    let in_force = uploads.store.record(key, pod, &record).await;
    if let Err(e) = uploads.store.abort(id).await {
        tracing::warn!(upload = id.as_str(), error = %e, "could not remove a failed upload");
    }
    match in_force {
        Ok(stored) => match stored.receipt() {
            Some(receipt) => answer(StatusCode::OK, json!(receipt)),
            None => {
                tracing::warn!(namespace = key.namespace(), job = key.job(), pod = pod.as_str(), error = %reason, "results upload not stored");
                error(StatusCode::UNPROCESSABLE_ENTITY, reason)
            }
        },
        Err(e) => storage(e),
    }
}

async fn finish(
    State(uploads): State<Arc<Uploads>>,
    axum::extract::Path(raw): axum::extract::Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (id, open) = match authorized(&uploads, &raw, &headers).await {
        Ok(found) => found,
        Err(refused) => return *refused,
    };
    let finish = match read_body(body, MAX_FINISH_BYTES).await {
        Ok(raw) => serde_json::from_slice::<Finish>(&raw).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let finish = match finish {
        Ok(finish) => finish,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("the finish call: {e}")),
    };
    let held = match uploads.store.parts(&id).await {
        Ok(held) => held,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return error(StatusCode::NOT_FOUND, format!("there is no upload {raw:?}"));
        }
        Err(e) => return storage(e),
    };
    if let Err(missing) = complete(&held, finish.parts, open.part_bytes) {
        return error(StatusCode::CONFLICT, missing);
    }
    let assembled = match uploads
        .store
        .assemble(&id, finish.parts, &open.manifest)
        .await
    {
        Ok(assembled) => assembled,
        Err(Unassembled::Storage(e)) => return storage(e),
        Err(Unassembled::Damaged(damaged)) => {
            return failed(&uploads, &id, &open, damaged.to_string()).await;
        }
    };
    if assembled.sha256 != finish.sha256.to_ascii_lowercase() {
        let reason = format!(
            "the parts join into an archive with digest {}, not the {} the collector sent",
            assembled.sha256, finish.sha256
        );
        return failed(&uploads, &id, &open, reason).await;
    }
    let stored = Stored::new(
        Outcome::Collected {
            sha256: assembled.sha256.clone(),
            archive_bytes: assembled.bytes,
        },
        open.manifest.clone(),
    );
    let in_force = uploads
        .store
        .publish(&open.key, &open.pod, &assembled.path, &stored)
        .await;
    if let Err(e) = uploads.store.abort(&id).await {
        tracing::warn!(upload = id.as_str(), error = %e, "could not remove a finished upload");
    }
    let in_force = match in_force {
        Ok(in_force) => in_force,
        Err(e) => return storage(e),
    };
    let Some(receipt) = in_force.receipt() else {
        return storage(std::io::Error::other("a published record holds no receipt"));
    };
    let key = &open.key;
    tracing::info!(
        environment = key.environment().map_or("", |e| e.name()),
        namespace = key.namespace(),
        job = key.job(),
        pod = open.pod.as_str(),
        files = receipt.files,
        bytes = receipt.bytes,
        archive_bytes = receipt.archive_bytes,
        parts = finish.parts,
        "results stored"
    );
    answer(StatusCode::OK, json!(receipt))
}

async fn abort(
    State(uploads): State<Arc<Uploads>>,
    axum::extract::Path(raw): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let (id, _) = match authorized(&uploads, &raw, &headers).await {
        Ok(found) => found,
        Err(refused) => return *refused,
    };
    match uploads.store.abort(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => storage(e),
    }
}

pub fn router(uploads: Arc<Uploads>) -> Router {
    let router = Router::new()
        .route(PATH, axum::routing::post(begin))
        .route(
            &format!("{UPLOADS}/{{upload}}"),
            axum::routing::post(finish).delete(abort),
        )
        .route(
            &format!("{UPLOADS}/{{upload}}/{{part}}"),
            axum::routing::put(put_part),
        );
    #[cfg(feature = "environments")]
    let router = router.route(
        &format!("{PATH}/{{namespace}}/{{environment}}"),
        axum::routing::post(begin_in_environment),
    );
    router.with_state(uploads)
}
