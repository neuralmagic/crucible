//! Typed Kubernetes operations through `kube-rs` (server-side apply, pod listing, Secrets,
//! build Jobs, and RBAC checks).
//!
//! Public functions are blocking over an async client: [`block_on`] detects an ambient
//! multi-thread runtime and uses `block_in_place`, otherwise builds a current-thread runtime.

use anyhow::{Context, Result};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{Pod, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::Client;
use kube::api::{Api, DeleteParams, ListParams, LogParams, Patch, PatchParams, PostParams};
use kube::core::{DynamicObject, GroupVersionKind, TypeMeta};
use kube::discovery::{Discovery, Scope};
use std::future::Future;
use std::time::{Duration, Instant};

/// Cluster-side RBAC refusals reported with the missing permission.
#[derive(Debug, thiserror::Error)]
pub enum KubeError {
    #[error(
        "listing pods in namespace {namespace} was denied: {message} (needs a Role/RoleBinding \
         granting `list` on pods in {namespace})"
    )]
    ListPodsDeniedInNamespace { namespace: String, message: String },
    #[error(
        "listing pods cluster-wide was denied: {message} (needs a ClusterRole/ClusterRoleBinding \
         granting `list` on pods across all namespaces; pass --namespace to scope to one \
         namespace you do have access to)"
    )]
    ListPodsDeniedClusterWide { message: String },
}

/// Run a future to completion from sync code, whether or not a tokio runtime is already running. Inside
/// the broker's multi-thread runtime we `block_in_place` + reuse the current handle; from a plain sync
/// caller (a forge bin, the CLI) we build a private current-thread runtime.
fn block_on<F: Future>(fut: F) -> Result<F::Output> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(fut))),
        Err(_) => Ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("building a kube runtime")?
            .block_on(fut)),
    }
}

/// Which cluster a delegated-job call targets. `Ambient` is the client every hub-side path uses
/// (in-cluster SA in a pod, else the ambient kubeconfig); `Kubeconfig` is a per-call remote spoke
/// (a mounted spoke-kubeconfig Secret on the loop pod, or a kubeconfig/context on a laptop).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum KubeTarget {
    #[default]
    Ambient,
    Kubeconfig {
        /// Kubeconfig file path; `None` = the default `$KUBECONFIG`/`~/.kube/config` resolution.
        path: Option<std::path::PathBuf>,
        /// Context to select; `None` = the kubeconfig's current-context.
        context: Option<String>,
        /// HTTP CONNECT proxy for the API server (the proxy-reachable spoke tier). Wins over any
        /// `proxy-url` inside the kubeconfig; `None` keeps the kubeconfig's own.
        proxy_url: Option<String>,
    },
}

/// Connect budget for a remote spoke: an unreachable spoke must become a typed error, never a hang
/// on kernel TCP timeouts.
const SPOKE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A connected client (in-cluster SA token when running in a pod, else the kubeconfig `kube-rs` resolves
/// from `$KUBECONFIG`/`~/.kube/config`, the same precedence `kubectl` uses).
async fn client() -> Result<Client> {
    Client::try_default()
        .await
        .context("connecting to the Kubernetes API (in-cluster SA or kubeconfig)")
}

/// What the ambient client (see [`client`]) points at, for callers that need to tell a human which
/// cluster a probe actually ran against: the in-cluster SA when running in a pod, else the
/// kubeconfig's current context and cluster.
pub fn ambient_context_description() -> String {
    if std::env::var("KUBERNETES_SERVICE_HOST").is_ok() {
        return "the in-cluster service account".to_string();
    }
    match kube::config::Kubeconfig::read() {
        Ok(kc) => {
            let ctx = match &kc.current_context {
                Some(c) => c.clone(),
                None => return "the default kubeconfig (no current-context)".to_string(),
            };
            let cluster = kc
                .contexts
                .iter()
                .find(|c| c.name == ctx)
                .and_then(|c| c.context.as_ref())
                .map(|c| c.cluster.clone())
                .unwrap_or_else(|| "<unknown>".to_string());
            format!("kubeconfig context {ctx} (cluster {cluster})")
        }
        Err(e) => format!("the default kubeconfig (unreadable: {e})"),
    }
}

impl KubeTarget {
    /// A connected client for this target: [`client`] for `Ambient`, else a per-call client built
    /// from the named kubeconfig (never a global), with a bounded connect timeout.
    ///
    /// Token auth must be expressed as a kubeconfig `token_file`, not an inline `token`. The
    /// kubeconfig is handed to `kube` intact, so a `token_file` goes down kube-client's refreshable
    /// path: the token is re-read from disk at least once a minute, which is what keeps a projected
    /// ServiceAccount token (rotated well inside its expiry) working on a long-lived client. Never
    /// read the token yourself into a `String` and inline it, that client dies at the first
    /// rotation.
    pub async fn client(&self) -> Result<Client> {
        Client::try_from(self.config().await?).context("building the kube client")
    }

    pub async fn config(&self) -> Result<kube::Config> {
        let KubeTarget::Kubeconfig {
            path,
            context,
            proxy_url,
        } = self
        else {
            return kube::Config::infer()
                .await
                .context("connecting to the Kubernetes API (in-cluster SA or kubeconfig)");
        };
        let kubeconfig = match path {
            Some(p) => kube::config::Kubeconfig::read_from(p)
                .with_context(|| format!("reading kubeconfig {}", p.display()))?,
            None => kube::config::Kubeconfig::read().context("reading the default kubeconfig")?,
        };
        let options = kube::config::KubeConfigOptions {
            context: context.clone(),
            cluster: None,
            user: None,
        };
        let mut config = kube::Config::from_custom_kubeconfig(kubeconfig, &options)
            .await
            .context("resolving the spoke kubeconfig")?;
        config.connect_timeout = Some(SPOKE_CONNECT_TIMEOUT);
        if let Some(proxy) = proxy_url {
            config.proxy_url = Some(
                proxy
                    .parse::<http::Uri>()
                    .with_context(|| format!("parsing spoke proxy_url {proxy}"))?,
            );
        }
        Ok(config)
    }
}

/// Every pod matching `selector` (`k=v,k2=v2`): `ns` restricts to one namespace, `None` lists across
/// every namespace the client's identity can see (`crucible ps`'s default). A `list` RBAC denial comes
/// back as a clear, actionable error naming the missing permission instead of the raw 403.
pub fn list_pods(ns: Option<&str>, selector: &str) -> Result<Vec<Pod>> {
    block_on(async {
        let c = client().await?;
        let api: Api<Pod> = match ns {
            Some(ns) => Api::namespaced(c, ns),
            None => Api::all(c),
        };
        match api.list(&ListParams::default().labels(selector)).await {
            Ok(list) => Ok(list.items),
            Err(kube::Error::Api(e)) if e.code == 403 => match ns {
                Some(ns) => Err(KubeError::ListPodsDeniedInNamespace {
                    namespace: ns.to_owned(),
                    message: e.message,
                }
                .into()),
                None => Err(KubeError::ListPodsDeniedClusterWide { message: e.message }.into()),
            },
            Err(e) => Err(e).with_context(|| format!("listing pods by selector {selector}")),
        }
    })?
}

/// Server-side apply a multi-document YAML string (the deploy-render output).
/// Resolves each doc's GroupVersionKind by API discovery, so it handles any kind without the engine
/// knowing the type: the typed equivalent of `kubectl apply -f -`.
pub fn apply_yaml(yaml: &str) -> Result<()> {
    block_on(async {
        let c = client().await?;
        let discovery = Discovery::new(c.clone())
            .run()
            .await
            .context("running API discovery for apply")?;
        for doc in yaml.split("\n---").map(str::trim).filter(|d| !d.is_empty()) {
            let obj: DynamicObject =
                serde_norway::from_str(doc).context("parsing a YAML document for apply")?;
            let gvk = gvk_of(&obj)?;
            let name = obj
                .metadata
                .name
                .clone()
                .context("apply: object has no metadata.name")?;
            let (ar, caps) = discovery
                .resolve_gvk(&gvk)
                .with_context(|| format!("resolving {}.{} via discovery", gvk.kind, gvk.group))?;
            let api: Api<DynamicObject> = match caps.scope {
                Scope::Namespaced => {
                    let ns = obj.metadata.namespace.as_deref().unwrap_or("default");
                    Api::namespaced_with(c.clone(), ns, &ar)
                }
                Scope::Cluster => Api::all_with(c.clone(), &ar),
            };
            api.patch(
                &name,
                &PatchParams::apply("forge").force(),
                &Patch::Apply(&obj),
            )
            .await
            .with_context(|| format!("applying {}/{name}", gvk.kind))?;
        }
        Ok(())
    })?
}

/// Create `secret` in its own namespace. Fails if a Secret by that name already exists.
pub fn create_secret(secret: &Secret) -> Result<()> {
    let name = secret.metadata.name.as_deref().unwrap_or_default();
    let ns = secret
        .metadata
        .namespace
        .as_deref()
        .context("create_secret: secret has no metadata.namespace")?;
    block_on(async {
        let api: Api<Secret> = Api::namespaced(client().await?, ns);
        api.create(&PostParams::default(), secret)
            .await
            .with_context(|| format!("creating Secret {name} in {ns}"))?;
        Ok(())
    })?
}

/// The terminal state of a build Job. `Succeeded`/`Failed` are derived from the Job's
/// `Complete`/`Failed` conditions (the signal `kubectl wait --for=condition=complete` reads);
/// `TimedOut` is our own wall-clock deadline firing before either condition; the caller reaps the
/// wedged Job so it can't hold a deployment slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobResult {
    Succeeded,
    Failed,
    TimedOut,
}

/// Create a detached build Job and return its UID (so a per-build push secret can be owner-ref'd
/// to it and cascade on TTL-reap). The controller never streams a build context; the Job clones
/// its own source.
pub(crate) fn create_job(target: &KubeTarget, ns: &str, job: &Job) -> Result<String> {
    block_on(async {
        let api: Api<Job> = Api::namespaced(target.client().await?, ns);
        let created = api
            .create(&PostParams::default(), job)
            .await
            .with_context(|| format!("creating build Job in {ns}"))?;
        created.metadata.uid.context("the created Job has no uid")
    })?
}

/// Create a per-dispatch build secret (the registry push `config.json`, or the optional git clone
/// token) the build Job mounts, owner-ref'd to the Job so a TTL-reap of the Job cascades the secret
/// away (buildit's pattern, no dangling creds). `key` is the single data key (and mounted filename);
/// the secret name is unique per dispatch, so this only ever creates.
pub(crate) fn create_build_secret(
    ns: &str,
    name: &str,
    job_name: &str,
    job_uid: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    block_on(async {
        let api: Api<Secret> = Api::namespaced(client().await?, ns);
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some(ns.to_string()),
                owner_references: Some(vec![OwnerReference {
                    api_version: "batch/v1".to_string(),
                    kind: "Job".to_string(),
                    name: job_name.to_string(),
                    uid: job_uid.to_string(),
                    controller: Some(true),
                    // No blockOwnerDeletion: garbage collection already cascades the secret from the
                    // ownerReference, and setting it would demand `update` on batch/jobs/finalizers,
                    // a permission the scoped M1 SA lacks, which would reject AFTER the Job is created
                    // and orphan it.
                    block_owner_deletion: None,
                }]),
                ..Default::default()
            },
            type_: Some("Opaque".to_string()),
            string_data: Some(std::collections::BTreeMap::from([(
                key.to_string(),
                value.to_string(),
            )])),
            ..Default::default()
        };
        api.create(&PostParams::default(), &secret)
            .await
            .with_context(|| format!("creating build secret {name} in {ns}"))?;
        Ok(())
    })?
}

/// Base/ceiling for the status-poll retry backoff on transient `api.get` errors.
const JOB_POLL_INTERVAL: Duration = Duration::from_secs(3);
const JOB_POLL_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// How a failed Job status poll should be handled: `AuthRejected`/`JobGone` are permanent (retrying
/// until the deadline would only bury the real cause under a generic TimedOut), everything else
/// (timeouts, connection resets, 5xx, 429) is worth the backoff retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollFailure {
    AuthRejected(u16),
    JobGone,
    Transient,
}

fn classify_poll_error(e: &kube::Error) -> PollFailure {
    match e {
        kube::Error::Api(resp) => match resp.code {
            401 | 403 => PollFailure::AuthRejected(resp.code),
            404 => PollFailure::JobGone,
            _ => PollFailure::Transient,
        },
        _ => PollFailure::Transient,
    }
}

/// Poll a build Job to a terminal condition or `timeout`. On timeout returns [`JobResult::TimedOut`]
/// (not an error) so the caller can reap the wedged Job before failing. A single `block_on` owns the
/// whole wait, like [`rollout_status`]. A transient `api.get` failure (WAN blip, tunnel reconnect on
/// a remote spoke) is retried with backoff instead of aborting a wait whose job is still running;
/// the deadline stays the backstop. Permanent failures (auth rejection, Job deleted out from under
/// the wait) fail fast with the actual cause instead of grinding to a generic timeout.
pub(crate) fn wait_for_job(
    target: &KubeTarget,
    ns: &str,
    name: &str,
    timeout: Duration,
) -> Result<JobResult> {
    block_on(async {
        let api: Api<Job> = Api::namespaced(target.client().await?, ns);
        let deadline = Instant::now() + timeout;
        let mut backoff = JOB_POLL_INTERVAL;
        loop {
            match api.get(name).await {
                Ok(job) => {
                    backoff = JOB_POLL_INTERVAL;
                    if let Some(conditions) =
                        job.status.as_ref().and_then(|s| s.conditions.as_ref())
                    {
                        for c in conditions {
                            if c.status != "True" {
                                continue;
                            }
                            match c.type_.as_str() {
                                "Complete" => return Ok(JobResult::Succeeded),
                                "Failed" => return Ok(JobResult::Failed),
                                _ => {}
                            }
                        }
                    }
                }
                Err(e) => match classify_poll_error(&e) {
                    PollFailure::AuthRejected(code) => {
                        return Err(e).with_context(|| format!(
                            "polling Job {name} in {ns}: the API server rejected the credentials \
                             (HTTP {code}); on a delegated spoke this usually means the spoke SA \
                             token expired — mint a long-lived Secret-based token, not `kubectl \
                             create token`"
                        ));
                    }
                    PollFailure::JobGone => {
                        return Err(e).with_context(|| {
                            format!(
                                "polling Job {name} in {ns}: the Job is gone (deleted externally?)"
                            )
                        });
                    }
                    PollFailure::Transient => {
                        tracing::warn!(
                            job = %name,
                            error = %format!("{e:#}"),
                            "job status poll failed; retrying until the deadline"
                        );
                        backoff = (backoff * 2).min(JOB_POLL_BACKOFF_MAX);
                    }
                },
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(JobResult::TimedOut);
            }
            tokio::time::sleep(backoff.min(remaining)).await;
        }
    })?
}

/// Delete a build Job and its pods (propagation `Background`), ignoring a not-found. Used to reap a
/// wedged Job when the wait times out so it can't hold cluster resources past its deadline.
pub(crate) fn delete_job(target: &KubeTarget, ns: &str, name: &str) -> Result<()> {
    block_on(async {
        let api: Api<Job> = Api::namespaced(target.client().await?, ns);
        let dp = DeleteParams {
            propagation_policy: Some(kube::api::PropagationPolicy::Background),
            ..Default::default()
        };
        match api.delete(name, &dp).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting build Job {name} in {ns}")),
        }
    })?
}

/// Byte budget for a full (untailed) log fetch: big enough for any real measure log, small enough
/// that a runaway printer can't balloon the broker. It caps the log's HEAD (not a sliding tail),
/// so a capped log stops growing but never slides, and reads by offset stay stable.
const FULL_LOG_BYTE_BUDGET: i64 = 64 * 1024 * 1024;

/// Combined logs of `container` across the Job's pod(s) (selected by the standard `job-name` label).
/// `tail = Some(n)` keeps the last n lines (a failure-evidence pointer); `None` fetches the whole
/// log (byte-budgeted) so the caller sees a GROWING PREFIX, required by live tailing, where a
/// sliding window would tear a concurrent reader's offset. Best-effort per pod: a per-pod log error
/// is skipped rather than fatal.
pub(crate) fn job_logs(
    target: &KubeTarget,
    ns: &str,
    job_name: &str,
    container: &str,
    tail: Option<i64>,
) -> Result<String> {
    block_on(async {
        let api: Api<Pod> = Api::namespaced(target.client().await?, ns);
        let pods = api
            .list(&ListParams::default().labels(&format!("job-name={job_name}")))
            .await
            .with_context(|| format!("listing pods of build Job {job_name}"))?;
        let mut out = String::new();
        for p in pods.items {
            let Some(name) = p.metadata.name.clone() else {
                continue;
            };
            let lp = LogParams {
                container: Some(container.to_string()),
                tail_lines: tail,
                limit_bytes: tail.is_none().then_some(FULL_LOG_BYTE_BUDGET),
                ..Default::default()
            };
            if let Ok(body) = api.logs(&name, &lp).await
                && !body.trim().is_empty()
            {
                out.push_str(&format!(
                    "----- {name} ({container}) -----\n{}\n",
                    body.trim_end()
                ));
            }
        }
        Ok(out)
    })?
}

/// Whether `system:serviceaccount:<ns>:<sa>` can read the named Secret in `ns`, via
/// SubjectAccessReview: `get` on the Secret by name, or `list`/`watch` on secrets in the namespace
/// (either exposes contents just the same). The `crucible check` isolation probe for the spoke
/// kubeconfig Secret mounted on the loop pod. Necessary but not sufficient: an SA with
/// `pods/create` in the namespace can mount the Secret into a pod of its own without any secrets
/// RBAC.
pub fn sa_can_read_secret(ns: &str, sa: &str, secret: &str) -> Result<bool> {
    use k8s_openapi::api::authorization::v1::{
        ResourceAttributes, SubjectAccessReview, SubjectAccessReviewSpec,
    };
    block_on(async {
        let api: Api<SubjectAccessReview> = Api::all(client().await?);
        let user = format!("system:serviceaccount:{ns}:{sa}");
        for (verb, name) in [
            ("get", Some(secret.to_string())),
            ("list", None),
            ("watch", None),
        ] {
            let sar = SubjectAccessReview {
                metadata: ObjectMeta::default(),
                spec: SubjectAccessReviewSpec {
                    user: Some(user.clone()),
                    resource_attributes: Some(ResourceAttributes {
                        namespace: Some(ns.to_string()),
                        verb: Some(verb.to_string()),
                        resource: Some("secrets".to_string()),
                        name,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                status: None,
            };
            let created = api
                .create(&PostParams::default(), &sar)
                .await
                .with_context(|| format!("creating a SubjectAccessReview ({verb} secrets)"))?;
            if created.status.map(|s| s.allowed).unwrap_or(false) {
                return Ok(true);
            }
        }
        Ok(false)
    })?
}

/// The GroupVersionKind from a dynamic object's `apiVersion`/`kind` (`apps/v1` → group `apps`, version
/// `v1`; a core `v1` → empty group).
fn gvk_of(obj: &DynamicObject) -> Result<GroupVersionKind> {
    let TypeMeta { api_version, kind } = obj
        .types
        .clone()
        .context("apply: object has no apiVersion/kind")?;
    let (group, version) = match api_version.split_once('/') {
        Some((g, v)) => (g.to_string(), v.to_string()),
        None => (String::new(), api_version),
    };
    Ok(GroupVersionKind {
        group,
        version,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use crate::kube::*;

    #[test]
    fn poll_errors_classify_fatal_vs_transient() {
        let api_err = |code: u16| {
            let mut status = kube::core::Status::failure("m", "r");
            status.code = code;
            kube::Error::Api(Box::new(status))
        };
        assert_eq!(
            classify_poll_error(&api_err(401)),
            PollFailure::AuthRejected(401)
        );
        assert_eq!(
            classify_poll_error(&api_err(403)),
            PollFailure::AuthRejected(403)
        );
        assert_eq!(classify_poll_error(&api_err(404)), PollFailure::JobGone);
        for code in [429, 500, 502, 503, 504] {
            assert_eq!(classify_poll_error(&api_err(code)), PollFailure::Transient);
        }
        let transport = kube::Error::LinesCodecMaxLineLengthExceeded;
        assert_eq!(classify_poll_error(&transport), PollFailure::Transient);
    }

    #[test]
    fn gvk_parses_grouped_and_core() {
        let mk = |av: &str, kind: &str| {
            let mut o = DynamicObject::new("x", &kube::core::ApiResource::erase::<Pod>(&()));
            o.types = Some(TypeMeta {
                api_version: av.to_string(),
                kind: kind.to_string(),
            });
            gvk_of(&o).unwrap()
        };
        let apps = mk("apps/v1", "Deployment");
        assert_eq!((apps.group.as_str(), apps.version.as_str()), ("apps", "v1"));
        let core = mk("v1", "Pod");
        assert_eq!((core.group.as_str(), core.version.as_str()), ("", "v1"));
        let rbac = mk("rbac.authorization.k8s.io/v1", "RoleBinding");
        assert_eq!(rbac.group, "rbac.authorization.k8s.io");
    }
}
