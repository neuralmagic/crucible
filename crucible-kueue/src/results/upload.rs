//! `POST /results/upload`: where a Job's collector sends its pod's files. The caller is the pod
//! itself: its projected service account token, bound to this server's audience, is checked with
//! a TokenReview, and the pod it names must be a live pod of a Job planned with results in a
//! namespace this server serves. Nothing the request says decides which Job the files belong to.
//!
//! `POST /results/upload/{namespace}/{environment}` takes the same from a pod in an environment's
//! guest. The guest's own API server issued its token, bound to that environment's audience, so
//! the guest's API server reviews it and its pod and Job are read from the guest. A token from
//! any other cluster or environment fails that review.

use crate::collector;
use crate::config::GuestApi;
use crate::namespaces::Namespaces;
use crate::results::store::{BadName, EnvironmentKey, JobKey, Outcome, PodName, Store, Stored};
use crate::results::{MAX_MANIFEST_BYTES, Manifest, verify};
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

const POD_NAME: &str = "authentication.kubernetes.io/pod-name";
const POD_UID: &str = "authentication.kubernetes.io/pod-uid";
const SERVICE_ACCOUNT: &str = "system:serviceaccount:";

/// What the upload route needs.
pub struct Uploads {
    /// This server's own credential: it reviews tokens and reads pods and Jobs.
    pub client: kube::Client,
    pub namespaces: Arc<Namespaces>,
    pub store: Store,
    /// The audience a collector's token must be bound to.
    pub audience: String,
    /// The most bytes of files one pod's upload may hold.
    pub max_bytes: u64,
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
    #[error("the upload carries no bearer token")]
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
            Self::NotServed(_) | Self::NotCollecting(_) | Self::Name(_) => StatusCode::FORBIDDEN,
            #[cfg(feature = "environments")]
            Self::NoEnvironment { .. } => StatusCode::FORBIDDEN,
            Self::Review(_) | Self::Kube { .. } => StatusCode::BAD_GATEWAY,
            #[cfg(feature = "environments")]
            Self::Guest { .. } => StatusCode::BAD_GATEWAY,
        }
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

/// The pod a request's token names in `cluster`, and its Job.
async fn identify(
    uploads: &Uploads,
    cluster: &Cluster,
    headers: &HeaderMap,
) -> Result<(JobKey, PodName), Refused> {
    let token = bearer(headers).ok_or(Refused::NoToken)?;
    let token = review(&cluster.client, token, &cluster.audience).await?;
    job_of(uploads, cluster, &token).await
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

/// How an upload that got past authentication ended, when it did not store the files.
#[derive(Debug, thiserror::Error)]
enum Lost {
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Malformed(String),
    #[error("{0}")]
    Damaged(String),
    #[error("the upload broke off: {0}")]
    BrokeOff(String),
    #[error("storing the files failed: {0}")]
    Storage(std::io::Error),
}

impl Lost {
    fn status(&self) -> StatusCode {
        match self {
            Self::Refused(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Malformed(_) | Self::Damaged(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::BrokeOff(_) => StatusCode::BAD_REQUEST,
            Self::Storage(_) => StatusCode::INSUFFICIENT_STORAGE,
        }
    }

    fn outcome(&self) -> Outcome {
        match self {
            Self::Refused(reason) => Outcome::Refused {
                reason: reason.clone(),
            },
            other => Outcome::Failed {
                error: other.to_string(),
            },
        }
    }
}

/// Splits the manifest line off the front of the body.
async fn manifest(
    body: &mut (impl futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin),
) -> Result<(Manifest, Vec<u8>), Lost> {
    let mut head = Vec::new();
    loop {
        if let Some(end) = head.iter().position(|b| *b == b'\n') {
            let rest = head.split_off(end + 1);
            let manifest = serde_json::from_slice(&head[..end]).map_err(|e| {
                Lost::Malformed(format!("the manifest line is not a manifest: {e}"))
            })?;
            return Ok((manifest, rest));
        }
        if head.len() > MAX_MANIFEST_BYTES {
            return Err(Lost::Refused(format!(
                "the manifest line is longer than {MAX_MANIFEST_BYTES} bytes"
            )));
        }
        match body.next().await {
            Some(Ok(chunk)) => head.extend_from_slice(&chunk),
            Some(Err(e)) => return Err(Lost::BrokeOff(e.to_string())),
            None => {
                return Err(Lost::Malformed(
                    "the body ends before its manifest line".into(),
                ));
            }
        }
    }
}

/// Writes the archive to `partial` and checks it against the manifest; answers its digest and
/// length.
async fn receive(
    mut file: tokio::fs::File,
    partial: &Path,
    first: Vec<u8>,
    body: &mut (impl futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin),
    manifest: &Manifest,
) -> Result<(String, u64), Lost> {
    let cap = manifest.archive_cap();
    let mut hash = Sha256::new();
    let mut bytes: u64 = 0;
    let mut chunk = axum::body::Bytes::from(first);
    loop {
        bytes = bytes.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if bytes > cap {
            return Err(Lost::Damaged(format!(
                "the archive is larger than {cap} bytes, the most its {} listed bytes take",
                manifest.bytes()
            )));
        }
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(Lost::Storage)?;
        chunk = match body.next().await {
            Some(Ok(chunk)) => chunk,
            Some(Err(e)) => {
                return Err(Lost::BrokeOff(format!("after {bytes} archive bytes: {e}")));
            }
            None => break,
        };
    }
    file.sync_all().await.map_err(Lost::Storage)?;
    drop(file);
    let path = partial.to_path_buf();
    let manifest = manifest.clone();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path).map_err(Lost::Storage)?;
        verify(file, &manifest).map_err(|e| Lost::Damaged(e.to_string()))
    })
    .await
    .map_err(|e| Lost::Storage(std::io::Error::other(e.to_string())))??;
    Ok((hex::encode(hash.finalize()), bytes))
}

async fn store(
    uploads: &Uploads,
    key: &JobKey,
    pod: &PodName,
    body: Body,
) -> Result<Stored, (Lost, Manifest)> {
    let mut body = body.into_data_stream();
    let (manifest, first) = manifest(&mut body)
        .await
        .map_err(|lost| (lost, Manifest::default()))?;
    let total = manifest.bytes();
    if total > uploads.max_bytes {
        return Err((
            Lost::Refused(format!(
                "the files total {total} bytes, over the {} bytes this server takes from one pod",
                uploads.max_bytes
            )),
            manifest,
        ));
    }
    let (partial, file) = match uploads.store.partial(key, pod).await {
        Ok(opened) => opened,
        Err(e) => return Err((Lost::Storage(e), manifest)),
    };
    let received = receive(file, &partial, first, &mut body, &manifest).await;
    let committed = match received {
        Ok(digest) => uploads
            .store
            .commit(key, pod, &partial)
            .await
            .map(|()| digest)
            .map_err(Lost::Storage),
        Err(lost) => Err(lost),
    };
    match committed {
        Ok((sha256, archive_bytes)) => Ok(Stored::new(
            Outcome::Collected {
                sha256,
                archive_bytes,
            },
            manifest,
        )),
        Err(lost) => {
            if let Err(error) = tokio::fs::remove_file(&partial).await {
                tracing::warn!(path = %partial.display(), %error, "could not remove a partial upload");
            }
            Err((lost, manifest))
        }
    }
}

async fn upload(State(uploads): State<Arc<Uploads>>, headers: HeaderMap, body: Body) -> Response {
    let cluster = Cluster {
        client: uploads.client.clone(),
        audience: uploads.audience.clone(),
        environment: None,
    };
    let identified = identify(&uploads, &cluster, &headers).await;
    take(&uploads, identified, body).await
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

#[cfg(feature = "environments")]
async fn upload_in_environment(
    State(uploads): State<Arc<Uploads>>,
    axum::extract::Path((home, environment)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let identified = match guest_of(&uploads, &home, &environment).await {
        Ok(cluster) => identify(&uploads, &cluster, &headers).await,
        Err(refused) => Err(refused),
    };
    take(&uploads, identified, body).await
}

/// Stores the upload of the pod `identified` names, or answers why it is refused.
async fn take(
    uploads: &Uploads,
    identified: Result<(JobKey, PodName), Refused>,
    body: Body,
) -> Response {
    let (key, pod) = match identified {
        Ok(found) => found,
        Err(refused) => {
            tracing::warn!(error = %refused, "results upload refused");
            return answer(refused.status(), json!({"error": refused.to_string()}));
        }
    };
    let environment = key.environment().map_or("", |e| e.name()).to_string();
    let stored = store(uploads, &key, &pod, body).await;
    let (status, record) = match stored {
        Ok(stored) => (StatusCode::OK, stored),
        Err((lost, manifest)) => (lost.status(), Stored::new(lost.outcome(), manifest)),
    };
    if let Err(error) = uploads.store.record(&key, &pod, &record).await {
        tracing::error!(environment, namespace = key.namespace(), job = key.job(), pod = pod.as_str(), %error, "recording a results upload failed");
        return answer(
            StatusCode::INSUFFICIENT_STORAGE,
            json!({"error": format!("recording the upload failed: {error}")}),
        );
    }
    let files = record.manifest.files.len();
    let bytes = record.manifest.bytes();
    match &record.outcome {
        Outcome::Collected {
            sha256,
            archive_bytes,
        } => {
            tracing::info!(
                environment,
                namespace = key.namespace(),
                job = key.job(),
                pod = pod.as_str(),
                files,
                bytes,
                archive_bytes,
                "results stored"
            );
            answer(
                status,
                json!({"files": files, "bytes": bytes, "sha256": sha256, "archive_bytes": archive_bytes}),
            )
        }
        Outcome::Refused { reason: error } | Outcome::Failed { error } => {
            tracing::warn!(environment, namespace = key.namespace(), job = key.job(), pod = pod.as_str(), %error, "results upload not stored");
            answer(status, json!({"error": error}))
        }
    }
}

pub fn router(uploads: Arc<Uploads>) -> Router {
    let router = Router::new().route(PATH, axum::routing::post(upload));
    #[cfg(feature = "environments")]
    let router = router.route(
        &format!("{PATH}/{{namespace}}/{{environment}}"),
        axum::routing::post(upload_in_environment),
    );
    router.with_state(uploads)
}
