//! Admission of agent-supplied workload manifests. A manifest is accepted only for an allowlisted
//! kind, is pinned to the caller's namespace and queue, and every pod template may set only an
//! allowlisted set of fields: anything that grants host access, privilege, another identity, a
//! secret, or a scheduling escape from Kueue is refused by not being on the list.

use crate::caller::{Caller, QueueName};
use crate::config::{Config, Lifetimes, PullSecret, QUEUE_LABEL};
use kube::core::ApiResource;
use kube_quantity::ParsedQuantity;
use rmcp::schemars;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
pub enum WorkloadKind {
    Job,
    RayJob,
    LeaderWorkerSet,
    Deployment,
    StatefulSet,
    JobSet,
    PyTorchJob,
    LLMInferenceService,
}

/// The most ports one workload exposes.
pub const MAX_EXPOSED_PORTS: usize = 8;

/// The label a LeaderWorkerSet puts on each pod with its index in the group; the leader is `0`.
const LWS_WORKER_INDEX_LABEL: &str = "leaderworkerset.sigs.k8s.io/worker-index";

/// How Kueue admits the pods of a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    /// One Workload for the whole object; every pod is admitted together or not at all.
    AllOrNothing,
    /// One Workload per pod; the object can run partially admitted and scale freely.
    PerPod,
}

impl WorkloadKind {
    pub const ALL: [WorkloadKind; 8] = [
        Self::Job,
        Self::RayJob,
        Self::LeaderWorkerSet,
        Self::Deployment,
        Self::StatefulSet,
        Self::JobSet,
        Self::PyTorchJob,
        Self::LLMInferenceService,
    ];

    pub fn admission(self) -> Admission {
        match self {
            Self::Deployment | Self::LLMInferenceService => Admission::PerPod,
            _ => Admission::AllOrNothing,
        }
    }

    /// Runs to completion (Job, RayJob, JobSet, PyTorchJob), so a submission is an MCP task. The
    /// other kinds serve until stopped and report readiness instead.
    pub fn is_batch(self) -> bool {
        matches!(
            self,
            Self::Job | Self::RayJob | Self::JobSet | Self::PyTorchJob
        )
    }

    /// Kinds `expose` gives a Service. A RayJob, JobSet or PyTorchJob has Services its own
    /// controller makes, and an LLMInferenceService a Gateway route.
    pub fn takes_service(self) -> bool {
        matches!(
            self,
            Self::Job | Self::Deployment | Self::StatefulSet | Self::LeaderWorkerSet
        )
    }

    /// Kinds whose stop and resume scale `spec.replicas` to zero and back, since Kueue gives
    /// them no single Workload to deactivate.
    pub fn is_scalable(self) -> bool {
        matches!(self, Self::Deployment | Self::StatefulSet)
    }

    /// Kueue has no integration for the kind, so its pods carry the queue label themselves and
    /// Kueue's pod integration admits each one.
    pub fn queues_pods(self) -> bool {
        self == Self::LLMInferenceService
    }

    /// The controller runs the pods as a service account it creates for the object, and injects a
    /// sidecar that reads the API with its token, so the token stays mounted.
    pub fn mounts_controller_token(self) -> bool {
        self == Self::LLMInferenceService
    }

    pub fn api_version(self) -> &'static str {
        match self {
            Self::Job => "batch/v1",
            Self::RayJob => "ray.io/v1",
            Self::LeaderWorkerSet => "leaderworkerset.x-k8s.io/v1",
            Self::Deployment | Self::StatefulSet => "apps/v1",
            Self::JobSet => "jobset.x-k8s.io/v1alpha2",
            Self::PyTorchJob => "kubeflow.org/v1",
            Self::LLMInferenceService => "serving.kserve.io/v1alpha2",
        }
    }

    pub fn kind(self) -> &'static str {
        match self {
            Self::Job => "Job",
            Self::RayJob => "RayJob",
            Self::LeaderWorkerSet => "LeaderWorkerSet",
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
            Self::JobSet => "JobSet",
            Self::PyTorchJob => "PyTorchJob",
            Self::LLMInferenceService => "LLMInferenceService",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            Self::Job => "jobs",
            Self::RayJob => "rayjobs",
            Self::LeaderWorkerSet => "leaderworkersets",
            Self::Deployment => "deployments",
            Self::StatefulSet => "statefulsets",
            Self::JobSet => "jobsets",
            Self::PyTorchJob => "pytorchjobs",
            Self::LLMInferenceService => "llminferenceservices",
        }
    }

    pub fn api_resource(self) -> ApiResource {
        let (group, version) = match self.api_version().split_once('/') {
            Some((g, v)) => (g, v),
            None => ("", self.api_version()),
        };
        ApiResource {
            group: group.to_string(),
            version: version.to_string(),
            api_version: self.api_version().to_string(),
            kind: self.kind().to_string(),
            plural: self.plural().to_string(),
        }
    }

    fn from_type_meta(api_version: &str, kind: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|k| k.api_version() == api_version && k.kind() == kind)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("manifest must be a JSON object")]
    NotObject,
    #[error(
        "cancel_with_run=true requires a run identity outside an environment; {owner} caller in {namespace} must use cancel_with_run=false"
    )]
    CancelWithRun {
        owner: &'static str,
        namespace: String,
    },
    #[error(
        "expose takes a Job, Deployment, StatefulSet or LeaderWorkerSet; a {kind} makes its own Services"
    )]
    ExposeKind { kind: &'static str },
    #[error("expose takes 1 to {MAX_EXPOSED_PORTS} distinct ports from 1 to 65535, got {got:?}")]
    ExposePorts { got: Vec<u16> },
    #[error("expose is refused in {mode} mode: {reason}")]
    ExposeTunnelUnavailable {
        mode: &'static str,
        reason: &'static str,
    },
    #[error("port {port} is reserved for the SPIRE tunnel sidecar; expose another port")]
    ExposeTunnelPort { port: u16 },
    #[error("results takes a Job, whose pods end; a {kind}'s files are not collected")]
    ResultsKind { kind: &'static str },
    #[error(
        "results takes an absolute directory path with no . or .. in it, such as /results, got {got:?}"
    )]
    ResultsDir { got: String },
    #[error(
        "this server collects no results; have the workload print what it found and read workload_logs"
    )]
    NoCollector,
    #[error(
        "{api_version}/{kind} is not submittable; allowed: batch/v1 Job, ray.io/v1 RayJob, leaderworkerset.x-k8s.io/v1 LeaderWorkerSet, apps/v1 Deployment, apps/v1 StatefulSet, jobset.x-k8s.io/v1alpha2 JobSet, kubeflow.org/v1 PyTorchJob, serving.kserve.io/v1alpha2 LLMInferenceService"
    )]
    Kind { api_version: String, kind: String },
    #[error("metadata.name is required and must be a DNS-1123 label, got {0:?}")]
    Name(String),
    #[error("metadata.generateName is not supported; set metadata.name so submit is idempotent")]
    GenerateName,
    #[error("metadata.namespace {got:?} differs from this run's namespace {want:?}")]
    Namespace { got: String, want: String },
    #[error("label {key}={got:?} conflicts with the value this server sets ({want:?})")]
    LabelConflict {
        key: String,
        got: String,
        want: String,
    },
    #[error("metadata.{0} must not be set")]
    Metadata(&'static str),
    #[error("{path}: {what} is not allowed")]
    Forbidden { path: String, what: &'static str },
    #[error("{path}: a field outside the allowlist for agent manifests; allowed here: {}", allowed.join(", "))]
    NotAllowed { path: String, allowed: Vec<String> },
    #[error("{path}: image pull secret {name:?} is not one this server offers; {}", match allowed.is_empty() {
        true => "it offers none, so only public images can be pulled".to_string(),
        false => format!("it offers {}. The server adds the secret an image's registry needs to the pod itself; an image on any other registry must be public, so dropping the field does not let a private image pull", allowed.join(", ")),
    })]
    PullSecret {
        path: String,
        name: String,
        allowed: Vec<String>,
    },
    #[error("{path}: Secret {name:?} is not one this server lets a pod read; it offers {}", allowed.join(", "))]
    EnvSecret {
        path: String,
        name: String,
        allowed: Vec<String>,
    },
    #[error("{path}: storage class {name:?} is not one this server offers; it offers {}. Without the field a claim takes the cluster's default class", allowed.join(", "))]
    StorageClass {
        path: String,
        name: String,
        allowed: Vec<String>,
    },
    #[error("{path}: expected {expected}")]
    Shape {
        path: String,
        expected: &'static str,
    },
    #[error("{path}: resource quantity {value:?} does not parse")]
    Quantity { path: String, value: String },
    #[error("{kind} has no pod template at {path}")]
    NoTemplate { kind: &'static str, path: String },
}

/// One group of identical pods the workload will ask Kueue to admit.
#[derive(Debug, Clone)]
pub struct PodSet {
    pub name: String,
    pub count: u32,
    pub per_pod: BTreeMap<String, ParsedQuantity>,
}

impl PodSet {
    pub fn total(&self) -> BTreeMap<String, ParsedQuantity> {
        self.per_pod
            .iter()
            .map(|(k, v)| (k.clone(), v.clone() * self.count))
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct Normalized {
    pub kind: WorkloadKind,
    pub name: String,
    pub object: Value,
    pub pod_sets: Vec<PodSet>,
    /// The ports a Service of the workload's name exposes; none, no Service.
    pub expose: Vec<u16>,
    pub tunnel_port: Option<u16>,
    pub tunnel_backend: Option<crate::tunnel::TunnelBackend>,
    pub plan_hash: String,
    /// What the server added to the manifest beyond its own labels and defaults, for the plan.
    pub server_changes: Vec<String>,
    /// The caller's own pull secrets the workload's pods name, to copy beside it.
    pub pull_copies: Vec<PullCopy>,
}

/// A copy of one of the caller's own pull secrets, made in the workload's namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullCopy {
    /// The copy's name, which the workload's pods pull with.
    pub name: String,
    /// The Secret it is copied from, in [`Config::run_pull_secret_namespace`].
    pub source: String,
}

/// The type of an image pull Secret, and the one key it holds.
const DOCKER_CONFIG_TYPE: &str = "kubernetes.io/dockerconfigjson";
const DOCKER_CONFIG_KEY: &str = ".dockerconfigjson";

/// The docker config `secret` holds, when it is an image pull Secret.
pub fn docker_config(secret: &Value) -> Option<&Value> {
    let typed = secret.get("type").and_then(Value::as_str) == Some(DOCKER_CONFIG_TYPE);
    secret
        .pointer("/data")
        .and_then(|data| data.get(DOCKER_CONFIG_KEY))
        .filter(|_| typed)
}

impl Normalized {
    pub fn cancel_with_run(
        mut self,
        enabled: bool,
        caller: &Caller,
        cfg: &Config,
    ) -> Result<Self, ManifestError> {
        if !enabled {
            return Ok(self);
        }
        if caller.owner != crate::caller::OwnerKind::Run || caller.guest.is_some() {
            return Err(ManifestError::CancelWithRun {
                owner: caller.owner.as_str(),
                namespace: caller.namespace.to_string(),
            });
        }
        self.object["metadata"]["labels"][&cfg.labels.cancel_with_run] =
            Value::String("true".into());
        self.rehash();
        Ok(self)
    }

    pub fn total_requests(&self) -> BTreeMap<String, ParsedQuantity> {
        total_requests(&self.pod_sets)
    }

    /// Expose `ports` of the workload's pods through a Service of its name. The ports are part
    /// of the plan, so they change its hash.
    pub fn exposing(mut self, ports: &[u16]) -> Result<Self, ManifestError> {
        if ports.is_empty() {
            return Ok(self);
        }
        if !self.kind.takes_service() {
            return Err(ManifestError::ExposeKind {
                kind: self.kind.kind(),
            });
        }
        let mut distinct = ports.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() != ports.len() || ports.len() > MAX_EXPOSED_PORTS || ports.contains(&0) {
            return Err(ManifestError::ExposePorts {
                got: ports.to_vec(),
            });
        }
        self.expose = distinct;
        self.rehash();
        Ok(self)
    }

    pub(crate) fn rehash(&mut self) {
        self.plan_hash = match self.expose.is_empty() {
            true => plan_hash(&self.object),
            false => plan_hash(&json!({"object": self.object, "expose": self.expose})),
        };
    }

    /// The Secret `copy` names, in `namespace`: `docker_config` under the workload's own labels,
    /// owned by the workload when `owner_uid` names it, so it is deleted with it.
    pub fn pull_secret(
        &self,
        copy: &PullCopy,
        namespace: &str,
        docker_config: &Value,
        owner_uid: Option<&str>,
    ) -> Value {
        let mut metadata = json!({
            "name": copy.name,
            "namespace": namespace,
            "labels": self.object.pointer("/metadata/labels").cloned().unwrap_or_else(|| json!({})),
        });
        if let Some(uid) = owner_uid {
            metadata["ownerReferences"] = json!([{
                "apiVersion": self.kind.api_version(),
                "kind": self.kind.kind(),
                "name": self.name,
                "uid": uid,
            }]);
        }
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": metadata,
            "type": DOCKER_CONFIG_TYPE,
            "data": {DOCKER_CONFIG_KEY: docker_config},
        })
    }

    /// The Service exposing the workload's ports in `namespace`, selecting its pods by the
    /// `workload_label` the server stamps on them (a LeaderWorkerSet's leaders only), carrying
    /// the workload's own labels, and owned by the workload when `owner_uid` names it, so it is
    /// deleted with it. `None` when nothing is exposed.
    pub fn service(
        &self,
        namespace: &str,
        workload_label: &str,
        owner_uid: Option<&str>,
    ) -> Option<Value> {
        if self.expose.is_empty() {
            return None;
        }
        let mut selector = serde_json::Map::new();
        selector.insert(workload_label.to_string(), json!(self.name));
        if self.kind == WorkloadKind::LeaderWorkerSet {
            selector.insert(LWS_WORKER_INDEX_LABEL.to_string(), json!("0"));
        }
        let ports: Vec<Value> = match (self.tunnel_port, self.tunnel_backend) {
            (Some(base), Some(crate::tunnel::TunnelBackend::Ghostunnel)) => self
                .expose
                .iter()
                .enumerate()
                .map(|(idx, &port)| {
                    let target = base.saturating_add(u16::try_from(idx).unwrap_or(0));
                    json!({"name": format!("tunnel-{port}"), "port": port, "targetPort": target, "protocol": "TCP"})
                })
                .collect(),
            (Some(port), _) => std::iter::once(
                json!({"name": "tunnel", "port": port, "targetPort": port, "protocol": "TCP"}),
            )
            .chain(self.expose.iter().map(|port| {
                json!({"name": format!("port-{port}"), "port": port, "targetPort": port, "protocol": "TCP"})
            }))
            .collect(),
            (None, _) => self
                .expose
                .iter()
                .map(|port| {
                    json!({"name": format!("port-{port}"), "port": port, "targetPort": port, "protocol": "TCP"})
                })
                .collect(),
        };
        let mut metadata = json!({
            "name": self.name,
            "namespace": namespace,
            "labels": self.object.pointer("/metadata/labels").cloned().unwrap_or_else(|| json!({})),
        });
        if self.tunnel_port.is_some() {
            let ports_csv: String = self
                .expose
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let backend = self.tunnel_backend.unwrap_or_default().as_str();
            metadata["annotations"] = json!({
                "crucible.dev/tunnel-ports": ports_csv,
                "crucible.dev/tunnel-backend": backend,
            });
        }
        if let Some(uid) = owner_uid {
            metadata["ownerReferences"] = json!([{
                "apiVersion": self.kind.api_version(),
                "kind": self.kind.kind(),
                "name": self.name,
                "uid": uid,
            }]);
        }
        Some(json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": metadata,
            "spec": {"type": "ClusterIP", "selector": selector, "ports": ports},
        }))
    }

    /// The NetworkPolicy beside a tunneled Service, owned like it: anyone may reach the tunnel
    /// port (its mTLS admits only the run's loop pod), the run's own workloads in the namespace
    /// reach the exposed ports directly, and the workload's pods reach each other on any port.
    /// None reaches the exposed ports otherwise, the pods' own addresses included.
    pub fn network_policy(
        &self,
        namespace: &str,
        labels: &crate::config::Labels,
        owner_uid: Option<&str>,
    ) -> Result<Option<Value>, ManifestError> {
        let Some(tunnel) = self.tunnel_port.filter(|_| {
            self.tunnel_backend == Some(crate::tunnel::TunnelBackend::Crucible)
                && !self.expose.is_empty()
        }) else {
            return Ok(None);
        };
        let Some(run) = self
            .object
            .pointer("/metadata/labels")
            .and_then(|l| l.get(&labels.run_id))
            .cloned()
        else {
            return Err(ManifestError::ExposeTunnelUnavailable {
                mode: "tunnel",
                reason: "workload is missing its run-id label, so its exposed ports cannot be isolated",
            });
        };
        let mut metadata = json!({
            "name": self.name,
            "namespace": namespace,
            "labels": self.object.pointer("/metadata/labels").cloned().unwrap_or_else(|| json!({})),
        });
        if let Some(uid) = owner_uid {
            metadata["ownerReferences"] = json!([{
                "apiVersion": self.kind.api_version(),
                "kind": self.kind.kind(),
                "name": self.name,
                "uid": uid,
            }]);
        }
        let ports: Vec<Value> = self
            .expose
            .iter()
            .map(|port| json!({"protocol": "TCP", "port": port}))
            .collect();
        Ok(Some(json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": metadata,
            "spec": {
                "podSelector": {"matchLabels": {
                    (labels.workload.as_str()): self.name,
                    (labels.run_id.as_str()): &run,
                }},
                "policyTypes": ["Ingress"],
                "ingress": [
                    {"ports": [{"protocol": "TCP", "port": tunnel}]},
                    {"from": [{"podSelector": {"matchLabels": {(labels.run_id.as_str()): &run}}}], "ports": ports},
                    {"from": [{"podSelector": {"matchLabels": {
                        (labels.workload.as_str()): self.name,
                        (labels.run_id.as_str()): &run,
                    }}}]},
                ],
            },
        })))
    }

    /// How long Kubernetes keeps the object after it finishes, when it is deleted then.
    pub fn retention_seconds(&self) -> Option<i64> {
        self.object
            .pointer("/spec/ttlSecondsAfterFinished")
            .and_then(Value::as_i64)
    }
}

/// Every pod set's requests summed.
pub fn total_requests(sets: &[PodSet]) -> BTreeMap<String, ParsedQuantity> {
    let mut total: BTreeMap<String, ParsedQuantity> = BTreeMap::new();
    for set in sets {
        for (k, v) in set.total() {
            crate::quantity::add_into(&mut total, &k, v);
        }
    }
    total
}

/// Bounds a batch workload's lifetime where its manifest does not: an active deadline, and a TTL
/// after it finishes. A RayJob honors a TTL only when it shuts its cluster down after the job, and
/// KubeRay refuses one otherwise, so it gets the TTL only then.
fn insert_default_i64(map: &mut Map<String, Value>, key: &str, value: i64) {
    if matches!(map.get(key), None | Some(Value::Null)) {
        map.insert(key.to_string(), Value::from(value));
    }
}

fn default_lifetimes(
    spec: &mut Map<String, Value>,
    kind: WorkloadKind,
    lifetimes: &Lifetimes,
) -> Result<(), ManifestError> {
    match kind {
        WorkloadKind::JobSet => {
            if let Some(ttl) = lifetimes.ttl_seconds_after_finished {
                insert_default_i64(spec, "ttlSecondsAfterFinished", ttl);
            }
            if let (Some(deadline), Some(Value::Array(jobs))) = (
                lifetimes.active_deadline_seconds,
                spec.get_mut("replicatedJobs"),
            ) {
                for job in jobs.iter_mut() {
                    if let Some(job_spec) = job
                        .pointer_mut("/template/spec")
                        .and_then(Value::as_object_mut)
                    {
                        insert_default_i64(job_spec, "activeDeadlineSeconds", deadline);
                    }
                }
            }
            return Ok(());
        }
        WorkloadKind::PyTorchJob => {
            let run = object_entry(spec, "runPolicy", "/spec/runPolicy")?;
            for (key, value) in [
                ("activeDeadlineSeconds", lifetimes.active_deadline_seconds),
                (
                    "ttlSecondsAfterFinished",
                    lifetimes.ttl_seconds_after_finished,
                ),
            ] {
                if let Some(v) = value {
                    insert_default_i64(run, key, v);
                }
            }
            return Ok(());
        }
        _ => {}
    }
    if let Some(deadline) = lifetimes.active_deadline_seconds {
        insert_default_i64(spec, "activeDeadlineSeconds", deadline);
    }
    let ttl_applies = kind == WorkloadKind::Job
        || spec.get("shutdownAfterJobFinishes") == Some(&Value::Bool(true));
    if let (true, Some(ttl)) = (ttl_applies, lifetimes.ttl_seconds_after_finished) {
        insert_default_i64(spec, "ttlSecondsAfterFinished", ttl);
    }
    Ok(())
}

/// Creates the object suspended where its controller has a suspend switch, for Kueue to start it
/// on admission. Not in an environment: no Kueue runs in the guest, and the host admits each pod.
fn suspend(obj: &mut Map<String, Value>, kind: WorkloadKind) -> Result<(), ManifestError> {
    match kind {
        WorkloadKind::Job | WorkloadKind::JobSet => {
            object_entry(obj, "spec", "spec")?.insert("suspend".into(), Value::Bool(true));
        }
        WorkloadKind::PyTorchJob => {
            let spec = object_entry(obj, "spec", "spec")?;
            object_entry(spec, "runPolicy", "/spec/runPolicy")?
                .insert("suspend".into(), Value::Bool(true));
        }
        _ => {}
    }
    Ok(())
}

pub fn normalize(
    manifest: Value,
    caller: &Caller,
    queue: &QueueName,
    cfg: &Config,
) -> Result<Normalized, ManifestError> {
    let Value::Object(mut obj) = manifest else {
        return Err(ManifestError::NotObject);
    };
    let api_version = str_at(&obj, "apiVersion").unwrap_or_default().to_string();
    let kind_str = str_at(&obj, "kind").unwrap_or_default().to_string();
    let kind =
        WorkloadKind::from_type_meta(&api_version, &kind_str).ok_or(ManifestError::Kind {
            api_version,
            kind: kind_str,
        })?;
    obj.remove("status");

    let meta = object_entry(&mut obj, "metadata", "metadata")?;
    if meta.contains_key("generateName") {
        return Err(ManifestError::GenerateName);
    }
    for forbidden in ["ownerReferences", "finalizers"] {
        if meta.contains_key(forbidden) {
            return Err(ManifestError::Metadata(forbidden));
        }
    }
    for server_set in [
        "uid",
        "resourceVersion",
        "creationTimestamp",
        "managedFields",
    ] {
        meta.remove(server_set);
    }
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if crate::caller::Namespace::parse(&name).is_err() {
        return Err(ManifestError::Name(name));
    }
    let ns = caller.namespace.as_str();
    match meta.get("namespace").and_then(Value::as_str) {
        Some(got) if got != ns => {
            return Err(ManifestError::Namespace {
                got: got.to_string(),
                want: ns.to_string(),
            });
        }
        _ => {
            meta.insert("namespace".into(), Value::String(ns.to_string()));
        }
    }
    let l = &cfg.labels;
    let object_labels = [
        QUEUE_LABEL,
        &l.managed_by,
        &l.run_id,
        &l.owner_kind,
        &l.launched_by,
    ];
    check_reserved(meta, "/metadata", &object_labels, cfg)?;
    let labels = object_entry(meta, "labels", "metadata.labels")?;
    if labels.contains_key(&l.cancel_with_run) {
        return Err(forbidden(
            format!("/metadata/labels/{}", l.cancel_with_run),
            "a server-owned label; use the cancel_with_run argument",
        ));
    }
    set_label(labels, QUEUE_LABEL, queue.as_str())?;
    set_label(labels, &l.managed_by, l.manager.as_str())?;
    set_label(labels, &l.run_id, caller.run_id.as_str())?;
    set_label(labels, &l.owner_kind, caller.owner.as_str())?;
    set_label(labels, &l.launched_by, caller.launched_by.as_str())?;

    if cfg.lifetimes.suspend && caller.guest.is_none() {
        suspend(&mut obj, kind)?;
    }
    if kind.is_batch() {
        default_lifetimes(
            object_entry(&mut obj, "spec", "spec")?,
            kind,
            &cfg.lifetimes,
        )?;
    }

    let own = own_pull_copies(&name, caller, cfg);
    let offering = cfg.offering(own.iter().map(|(_, offered)| offered.clone()).collect());
    let cfg = offering.as_ref();
    let mut root = Value::Object(obj);
    check_object_fields(kind, &root, cfg)?;
    let mut pod_sets = Vec::new();
    let mut server_changes = Vec::new();
    let pod_labels: &[&str] = if kind.queues_pods() {
        &[&l.workload, &l.run_id, QUEUE_LABEL]
    } else {
        &[&l.workload, &l.run_id]
    };
    for slot in template_slots(kind, &root)? {
        let template = root
            .pointer_mut(&slot.pointer)
            .and_then(Value::as_object_mut)
            .ok_or(ManifestError::NoTemplate {
                kind: kind.kind(),
                path: slot.pointer.clone(),
            })?;
        let meta_path = slot.meta_path();
        let tmeta = match slot.meta {
            Some(key) => {
                let m = object_entry(template, key, &meta_path)?;
                only_fields(m, &["labels", "annotations"], &meta_path)?;
                m
            }
            None => &mut *template,
        };
        check_reserved(tmeta, &meta_path, pod_labels, cfg)?;
        let tlabels = object_entry(tmeta, "labels", &format!("{meta_path}/labels"))?;
        set_label(tlabels, &l.workload, &name)?;
        set_label(tlabels, &l.run_id, caller.run_id.as_str())?;
        if kind.queues_pods() {
            set_label(tlabels, QUEUE_LABEL, queue.as_str())?;
        }
        let spec_path = slot.spec_path();
        let spec = object_entry(template, slot.spec, &spec_path)?;
        check_pod_spec(spec, &spec_path, cfg)?;
        if !kind.mounts_controller_token() {
            spec.insert("automountServiceAccountToken".into(), Value::Bool(false));
        }
        server_changes.extend(add_pull_secrets(spec, &spec_path, cfg)?);
        pod_sets.push(PodSet {
            name: slot.name,
            count: slot.count,
            per_pod: pod_requests(spec, &spec_path)?,
        });
    }

    if matches!(kind, WorkloadKind::Deployment | WorkloadKind::StatefulSet) {
        pin_selector(&mut root, &name, caller.run_id.as_str(), cfg)?;
    }
    let named = pull_secret_names(kind, &root)?;
    let pull_copies = own
        .into_iter()
        .filter(|(copy, _)| named.contains(&copy.name))
        .map(|(copy, _)| copy)
        .collect();
    let object = root;
    let plan_hash = plan_hash(&object);
    Ok(Normalized {
        kind,
        name,
        expose: Vec::new(),
        tunnel_port: None,
        tunnel_backend: None,
        object,
        pod_sets,
        plan_hash,
        server_changes,
        pull_copies,
    })
}

/// The copies workload `name` may make of the caller's own pull secrets, each with the pull
/// secret the copy is offered as; none where the server takes no run pull secrets.
fn own_pull_copies(name: &str, caller: &Caller, cfg: &Config) -> Vec<(PullCopy, PullSecret)> {
    if cfg.run_pull_secret_namespace.is_none() {
        return Vec::new();
    }
    caller
        .pull_secrets
        .iter()
        .enumerate()
        .map(|(i, source)| {
            let copy = PullCopy {
                name: format!("{name}-pull-{i}"),
                source: source.name.clone(),
            };
            let offered = PullSecret {
                name: copy.name.clone(),
                registries: source.registries.clone(),
            };
            (copy, offered)
        })
        .collect()
}

/// Every image pull secret the pod templates of `object` name.
fn pull_secret_names(kind: WorkloadKind, object: &Value) -> Result<Vec<String>, ManifestError> {
    Ok(template_slots(kind, object)?
        .into_iter()
        .filter_map(|slot| object.pointer(&format!("{}/imagePullSecrets", slot.spec_path())))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|entry| entry.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect())
}

/// Adds each configured pull secret whose registry serves one of the pod's images and that the
/// pod does not already name, returning a line per addition.
pub(crate) fn add_pull_secrets(
    spec: &mut Map<String, Value>,
    path: &str,
    cfg: &Config,
) -> Result<Vec<String>, ManifestError> {
    let images: Vec<String> = ["initContainers", "containers"]
        .iter()
        .flat_map(|list| {
            spec.get(*list)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|c| c.get("image").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut changes = Vec::new();
    for secret in &cfg.pull_secrets {
        let Some(image) = images.iter().find(|i| secret.serves(i)) else {
            continue;
        };
        let named = spec
            .get("imagePullSecrets")
            .and_then(Value::as_array)
            .is_some_and(|l| {
                l.iter()
                    .any(|e| e.get("name").and_then(Value::as_str) == Some(&secret.name))
            });
        if named {
            continue;
        }
        let list = spec
            .entry("imagePullSecrets")
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(list) = list else {
            return Err(ManifestError::Shape {
                path: format!("{path}/imagePullSecrets"),
                expected: "an array",
            });
        };
        list.push(serde_json::json!({"name": secret.name}));
        changes.push(format!(
            "{path}/imagePullSecrets: added {} to pull {image}",
            secret.name
        ));
    }
    Ok(changes)
}

/// The pod sets of an object already in the cluster, for re-estimating its fit while it waits.
pub fn pod_sets_of(kind: WorkloadKind, object: &Value) -> Result<Vec<PodSet>, ManifestError> {
    template_slots(kind, object)?
        .into_iter()
        .map(|slot| {
            let spec_path = slot.spec_path();
            let spec = object
                .pointer(&spec_path)
                .and_then(Value::as_object)
                .ok_or(ManifestError::NoTemplate {
                    kind: kind.kind(),
                    path: slot.pointer.clone(),
                })?;
            Ok(PodSet {
                name: slot.name,
                count: slot.count,
                per_pod: pod_requests(spec, &spec_path)?,
            })
        })
        .collect()
}

/// SHA-256 over the key-sorted JSON of the normalized object, so the hash depends only on content.
pub fn plan_hash(object: &Value) -> String {
    let mut buf = Vec::new();
    write_canonical(object, &mut buf);
    hex::encode(Sha256::digest(&buf))
}

fn write_canonical(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push(b'{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(&Value::String(k.clone()), out);
                out.push(b':');
                if let Some(child) = map.get(k) {
                    write_canonical(child, out);
                }
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        scalar => out.extend_from_slice(scalar.to_string().as_bytes()),
    }
}

/// Where one set of identical pods is described: `pointer` names the object holding the pod's
/// labels under `meta` (the object itself when `None`) and its PodSpec under `spec`.
struct TemplateSlot {
    name: String,
    pointer: String,
    meta: Option<&'static str>,
    spec: &'static str,
    count: u32,
}

impl TemplateSlot {
    /// A PodTemplateSpec at `pointer`.
    fn pod_template(name: impl Into<String>, pointer: impl Into<String>, count: u32) -> Self {
        Self {
            name: name.into(),
            pointer: pointer.into(),
            meta: Some("metadata"),
            spec: "spec",
            count,
        }
    }

    fn meta_path(&self) -> String {
        match self.meta {
            Some(key) => format!("{}/{key}", self.pointer),
            None => self.pointer.clone(),
        }
    }

    fn spec_path(&self) -> String {
        format!("{}/{}", self.pointer, self.spec)
    }
}

fn template_slots(kind: WorkloadKind, root: &Value) -> Result<Vec<TemplateSlot>, ManifestError> {
    let count_at = |ptr: &str, default: u32| -> Result<u32, ManifestError> {
        match root.pointer(ptr) {
            None | Some(Value::Null) => Ok(default),
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(ManifestError::Shape {
                    path: ptr.to_string(),
                    expected: "a non-negative integer",
                }),
        }
    };
    let require = |ptr: &str| -> Result<(), ManifestError> {
        match root.pointer(ptr) {
            Some(Value::Object(_)) => Ok(()),
            _ => Err(ManifestError::NoTemplate {
                kind: kind.kind(),
                path: ptr.to_string(),
            }),
        }
    };
    let mut slots = Vec::new();
    match kind {
        WorkloadKind::Job => {
            require("/spec/template")?;
            slots.push(TemplateSlot::pod_template(
                "main",
                "/spec/template",
                count_at("/spec/parallelism", 1)?,
            ));
        }
        WorkloadKind::RayJob => {
            let head = "/spec/rayClusterSpec/headGroupSpec/template";
            require(head)?;
            slots.push(TemplateSlot::pod_template("head", head, 1));
            let groups = root
                .pointer("/spec/rayClusterSpec/workerGroupSpecs")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            for i in 0..groups {
                let base = format!("/spec/rayClusterSpec/workerGroupSpecs/{i}");
                require(&format!("{base}/template"))?;
                let name = root
                    .pointer(&format!("{base}/groupName"))
                    .and_then(Value::as_str)
                    .unwrap_or("workers")
                    .to_string();
                let replicas = count_at(&format!("{base}/replicas"), 1)?;
                let hosts = count_at(&format!("{base}/numOfHosts"), 1)?;
                slots.push(TemplateSlot::pod_template(
                    name,
                    format!("{base}/template"),
                    replicas.saturating_mul(hosts),
                ));
            }
            if root.pointer("/spec/submitterPodTemplate").is_some() {
                slots.push(TemplateSlot::pod_template(
                    "submitter",
                    "/spec/submitterPodTemplate",
                    1,
                ));
            }
        }
        WorkloadKind::Deployment | WorkloadKind::StatefulSet => {
            require("/spec/template")?;
            slots.push(TemplateSlot::pod_template(
                "main",
                "/spec/template",
                count_at("/spec/replicas", 1)?,
            ));
        }
        WorkloadKind::JobSet => {
            let jobs = root
                .pointer("/spec/replicatedJobs")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            for i in 0..jobs {
                let base = format!("/spec/replicatedJobs/{i}");
                let pointer = format!("{base}/template/spec/template");
                require(&pointer)?;
                let name = root
                    .pointer(&format!("{base}/name"))
                    .and_then(Value::as_str)
                    .unwrap_or("job")
                    .to_string();
                let replicas = count_at(&format!("{base}/replicas"), 1)?;
                let parallelism = count_at(&format!("{base}/template/spec/parallelism"), 1)?;
                slots.push(TemplateSlot::pod_template(
                    name,
                    pointer,
                    replicas.saturating_mul(parallelism),
                ));
            }
            if jobs == 0 {
                require("/spec/replicatedJobs/0/template/spec/template")?;
            }
        }
        WorkloadKind::PyTorchJob => {
            let specs = root
                .pointer("/spec/pytorchReplicaSpecs")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            if specs.is_empty() {
                require("/spec/pytorchReplicaSpecs/Master/template")?;
            }
            for role in specs {
                let base = format!("/spec/pytorchReplicaSpecs/{role}");
                require(&format!("{base}/template"))?;
                slots.push(TemplateSlot::pod_template(
                    role.to_lowercase(),
                    format!("{base}/template"),
                    count_at(&format!("{base}/replicas"), 1)?,
                ));
            }
        }
        WorkloadKind::LLMInferenceService => {
            require("/spec/template")?;
            slots.push(TemplateSlot {
                name: "decode".into(),
                pointer: "/spec".into(),
                meta: None,
                spec: "template",
                count: count_at("/spec/replicas", 1)?,
            });
            if root.pointer("/spec/prefill").is_some() {
                require("/spec/prefill/template")?;
                slots.push(TemplateSlot {
                    name: "prefill".into(),
                    pointer: "/spec/prefill".into(),
                    meta: None,
                    spec: "template",
                    count: count_at("/spec/prefill/replicas", 1)?,
                });
            }
        }
        WorkloadKind::LeaderWorkerSet => {
            let worker = "/spec/leaderWorkerTemplate/workerTemplate";
            require(worker)?;
            let replicas = count_at("/spec/replicas", 1)?;
            let size = count_at("/spec/leaderWorkerTemplate/size", 1)?;
            let leader = "/spec/leaderWorkerTemplate/leaderTemplate";
            if root.pointer(leader).is_some() {
                slots.push(TemplateSlot::pod_template("leader", leader, replicas));
                slots.push(TemplateSlot::pod_template(
                    "worker",
                    worker,
                    replicas.saturating_mul(size.saturating_sub(1)),
                ));
            } else {
                slots.push(TemplateSlot::pod_template(
                    "worker",
                    worker,
                    replicas.saturating_mul(size),
                ));
            }
        }
    }
    Ok(slots)
}

/// Label and annotation domains only this server, Kueue, OpenShell, or SPIRE may set.
const POD_SECURITY_FIELDS: &[&str] = &[
    "runAsNonRoot",
    "runAsUser",
    "runAsGroup",
    "fsGroup",
    "fsGroupChangePolicy",
    "supplementalGroups",
    "supplementalGroupsPolicy",
    "seccompProfile",
    "appArmorProfile",
];
const CONTAINER_SECURITY_FIELDS: &[&str] = &[
    "runAsNonRoot",
    "runAsUser",
    "runAsGroup",
    "readOnlyRootFilesystem",
    "allowPrivilegeEscalation",
    "privileged",
    "capabilities",
    "seccompProfile",
    "appArmorProfile",
    "procMount",
];
const ENV_FIELDS: &[&str] = &["name", "value", "valueFrom"];
const SECRET_KEY_REF_FIELDS: &[&str] = &["name", "key", "optional"];
const PORT_FIELDS: &[&str] = &["containerPort", "name", "protocol"];
const MOUNT_FIELDS: &[&str] = &[
    "name",
    "mountPath",
    "subPath",
    "subPathExpr",
    "readOnly",
    "recursiveReadOnly",
];
const DNS_POLICIES: &[&str] = &["ClusterFirst", "Default", "None"];
const SAFE_PROFILES: &[&str] = &["RuntimeDefault"];

fn forbidden(path: String, what: &'static str) -> ManifestError {
    ManifestError::Forbidden { path, what }
}

fn object_at<'a>(v: &'a Value, path: &str) -> Result<&'a Map<String, Value>, ManifestError> {
    v.as_object().ok_or(ManifestError::Shape {
        path: path.to_string(),
        expected: "an object",
    })
}

fn array_of<'a>(v: &'a Value, path: &str) -> Result<&'a [Value], ManifestError> {
    v.as_array().map(Vec::as_slice).ok_or(ManifestError::Shape {
        path: path.to_string(),
        expected: "an array",
    })
}

/// A set of field names a JSON object may use.
trait Allowlist {
    fn allows(&self, key: &str) -> bool;
    fn names(&self) -> Vec<String>;
}

impl Allowlist for &[&str] {
    fn allows(&self, key: &str) -> bool {
        self.contains(&key)
    }
    fn names(&self) -> Vec<String> {
        self.iter().map(|s| s.to_string()).collect()
    }
}

impl<const N: usize> Allowlist for &[&str; N] {
    fn allows(&self, key: &str) -> bool {
        self.contains(&key)
    }
    fn names(&self) -> Vec<String> {
        self.iter().map(|s| s.to_string()).collect()
    }
}

impl Allowlist for &BTreeSet<String> {
    fn allows(&self, key: &str) -> bool {
        self.contains(key)
    }
    fn names(&self) -> Vec<String> {
        self.iter().cloned().collect()
    }
}

fn only_fields(
    obj: &Map<String, Value>,
    allowed: impl Allowlist,
    path: &str,
) -> Result<(), ManifestError> {
    match obj.keys().find(|k| !allowed.allows(k)) {
        Some(k) => Err(ManifestError::NotAllowed {
            path: format!("{path}/{k}"),
            allowed: allowed.names(),
        }),
        None => Ok(()),
    }
}

/// Keys the server and the platform own: the server's label domain, the queue label it sets,
/// and the profile's reserved domains.
fn is_reserved(key: &str, cfg: &Config) -> bool {
    if key == QUEUE_LABEL {
        return true;
    }
    let Some((domain, _)) = key.split_once('/') else {
        return false;
    };
    let reserved = |d: &str| domain == d || domain.ends_with(&format!(".{d}"));
    reserved(&cfg.labels.domain)
        || cfg
            .profile
            .lists
            .reserved_domains
            .iter()
            .any(|d| reserved(d))
}

/// Refuses reserved labels and annotations other than the server-set `server_labels` and the
/// ones the profile allows, so an agent can neither pick a Kueue setting the profile withholds
/// nor forge the server's own bookkeeping.
fn check_reserved(
    meta: &Map<String, Value>,
    path: &str,
    server_labels: &[&str],
    cfg: &Config,
) -> Result<(), ManifestError> {
    let lists = &cfg.profile.lists;
    for field in ["labels", "annotations"] {
        let Some(map) = meta.get(field).filter(|v| !v.is_null()) else {
            continue;
        };
        let map = object_at(map, &format!("{path}/{field}"))?;
        let allowed = |k: &str| match field {
            "labels" => server_labels.contains(&k) || lists.allowed_labels.contains(k),
            _ => lists.allowed_annotations.contains(k),
        };
        if let Some(key) = map.keys().find(|k| is_reserved(k, cfg) && !allowed(k)) {
            return Err(forbidden(
                format!("{path}/{field}/{key}"),
                "a label or annotation reserved for the server",
            ));
        }
    }
    Ok(())
}

const TOP_FIELDS: &[&str] = &["apiVersion", "kind", "metadata", "spec"];
const JOB_SPEC: &[&str] = &[
    "template",
    "parallelism",
    "completions",
    "completionMode",
    "backoffLimit",
    "backoffLimitPerIndex",
    "maxFailedIndexes",
    "activeDeadlineSeconds",
    "ttlSecondsAfterFinished",
    "podFailurePolicy",
    "successPolicy",
    "podReplacementPolicy",
    "suspend",
];
const DEPLOYMENT_SPEC: &[&str] = &[
    "replicas",
    "selector",
    "template",
    "strategy",
    "minReadySeconds",
    "revisionHistoryLimit",
    "progressDeadlineSeconds",
    "paused",
];
const STATEFULSET_SPEC: &[&str] = &[
    "replicas",
    "selector",
    "template",
    "serviceName",
    "podManagementPolicy",
    "updateStrategy",
    "revisionHistoryLimit",
    "minReadySeconds",
    "persistentVolumeClaimRetentionPolicy",
    "ordinals",
    "volumeClaimTemplates",
];
const LWS_SPEC: &[&str] = &[
    "replicas",
    "leaderWorkerTemplate",
    "rolloutStrategy",
    "startupPolicy",
    "networkConfig",
];
const LWS_TEMPLATE: &[&str] = &[
    "size",
    "leaderTemplate",
    "workerTemplate",
    "restartPolicy",
    "subGroupPolicy",
    "volumeClaimTemplates",
];
const RAYJOB_SPEC: &[&str] = &[
    "entrypoint",
    "entrypointNumCpus",
    "entrypointNumGpus",
    "entrypointResources",
    "runtimeEnvYAML",
    "jobId",
    "shutdownAfterJobFinishes",
    "ttlSecondsAfterFinished",
    "activeDeadlineSeconds",
    "backoffLimit",
    "rayClusterSpec",
    "submitterPodTemplate",
    "submitterConfig",
    "submissionMode",
    "suspend",
    "deletionStrategy",
];
const RAYCLUSTER_SPEC: &[&str] = &[
    "rayVersion",
    "headGroupSpec",
    "workerGroupSpecs",
    "enableInTreeAutoscaling",
    "suspend",
];
const RAY_HEAD: &[&str] = &["template", "rayStartParams", "serviceType"];
const RAY_WORKER: &[&str] = &[
    "groupName",
    "replicas",
    "minReplicas",
    "maxReplicas",
    "numOfHosts",
    "rayStartParams",
    "template",
    "scaleStrategy",
    "idleTimeoutSeconds",
    "suspend",
];
const JOBSET_SPEC: &[&str] = &[
    "replicatedJobs",
    "network",
    "successPolicy",
    "failurePolicy",
    "startupPolicy",
    "suspend",
    "ttlSecondsAfterFinished",
];
const REPLICATED_JOB: &[&str] = &["name", "replicas", "template", "dependsOn"];
const PYTORCHJOB_SPEC: &[&str] = &[
    "pytorchReplicaSpecs",
    "runPolicy",
    "elasticPolicy",
    "nprocPerNode",
];
const RUN_POLICY: &[&str] = &[
    "cleanPodPolicy",
    "ttlSecondsAfterFinished",
    "activeDeadlineSeconds",
    "backoffLimit",
    "suspend",
];
const REPLICA_SPEC: &[&str] = &["replicas", "restartPolicy", "template"];
const LLMISVC_SPEC: &[&str] = &[
    "model",
    "replicas",
    "parallelism",
    "template",
    "prefill",
    "router",
    "labels",
    "annotations",
    "storageInitializer",
];
const LLMISVC_PREFILL: &[&str] = &[
    "replicas",
    "parallelism",
    "template",
    "labels",
    "annotations",
];
const LLMISVC_PARALLELISM: &[&str] = &["tensor", "pipeline", "data", "dataLocal", "expert"];
const LLMISVC_MODEL_SCHEMES: &[&str] = &["hf://", "pvc://"];
const LLMISVC_CONTROLLER_DOMAINS: &[&str] = &["kserve.io", "llm-d.ai", "opendatahub.io"];
const PVC_TEMPLATE: &[&str] = &["metadata", "spec"];
const PVC_SPEC: &[&str] = &["accessModes", "resources", "volumeMode"];
const PVC_SPEC_CLASSED: &[&str] = &["accessModes", "resources", "storageClassName", "volumeMode"];

/// Object-level fields outside the pod templates. Each kind's spec is allowlisted, so fields that
/// hand the object to another controller (`managedBy`, `clusterSelector`), adopt foreign pods,
/// or provision storage from another claim or class never reach the cluster.
fn check_object_fields(
    kind: WorkloadKind,
    root: &Value,
    cfg: &Config,
) -> Result<(), ManifestError> {
    let top = object_at(root, "")?;
    only_fields(top, TOP_FIELDS, "")?;
    let Some(spec) = top.get("spec") else {
        return Ok(());
    };
    let spec = object_at(spec, "/spec")?;
    match kind {
        WorkloadKind::Job => only_fields(spec, JOB_SPEC, "/spec"),
        WorkloadKind::Deployment => only_fields(spec, DEPLOYMENT_SPEC, "/spec"),
        WorkloadKind::StatefulSet => {
            only_fields(spec, STATEFULSET_SPEC, "/spec")?;
            check_claim_templates(spec, "/spec", cfg)
        }
        WorkloadKind::LeaderWorkerSet => {
            only_fields(spec, LWS_SPEC, "/spec")?;
            if let Some(t) = spec.get("leaderWorkerTemplate") {
                let path = "/spec/leaderWorkerTemplate";
                let t = object_at(t, path)?;
                only_fields(t, LWS_TEMPLATE, path)?;
                check_claim_templates(t, path, cfg)?;
            }
            Ok(())
        }
        WorkloadKind::RayJob => check_rayjob(spec),
        WorkloadKind::JobSet => check_jobset(spec, cfg),
        WorkloadKind::PyTorchJob => check_pytorchjob(spec),
        WorkloadKind::LLMInferenceService => {
            if let Some(meta) = top.get("metadata") {
                check_controller_keys(object_at(meta, "/metadata")?, "/metadata")?;
            }
            check_llm_service(spec, cfg)
        }
    }
}

/// Only the decode and prefill pod templates are the caller's: the router is the cluster's preset,
/// and the model comes from a source whose access is checked.
fn check_llm_service(spec: &Map<String, Value>, cfg: &Config) -> Result<(), ManifestError> {
    only_fields(spec, LLMISVC_SPEC, "/spec")?;
    check_controller_keys(spec, "/spec")?;
    if let Some(model) = spec.get("model") {
        let model = object_at(model, "/spec/model")?;
        only_fields(model, &["uri", "name"], "/spec/model")?;
        if let Some(uri) = model.get("uri") {
            let allow_pvc = cfg
                .profile
                .lists
                .volume_sources
                .contains("persistentVolumeClaim");
            let u = uri.as_str().unwrap_or_default();
            if u.starts_with("pvc://") {
                if !allow_pvc {
                    return Err(forbidden(
                        "/spec/model/uri".into(),
                        "pvc:// model sources under this profile",
                    ));
                }
            } else if !LLMISVC_MODEL_SCHEMES.iter().any(|s| u.starts_with(s)) {
                return Err(forbidden(
                    "/spec/model/uri".into(),
                    "a model source other than hf:// or pvc://",
                ));
            }
        }
    }
    if let Some(si) = spec.get("storageInitializer") {
        let si_path = "/spec/storageInitializer";
        let si = object_at(si, si_path)?;
        only_fields(si, &["enabled"], si_path)?;
        if let Some(enabled) = si.get("enabled")
            && !enabled.is_boolean()
        {
            return Err(ManifestError::Shape {
                path: format!("{si_path}/enabled"),
                expected: "a boolean",
            });
        }
    }
    for (path, value) in [
        ("/spec/parallelism", spec.get("parallelism")),
        (
            "/spec/prefill/parallelism",
            spec.get("prefill").and_then(|p| p.get("parallelism")),
        ),
    ] {
        if let Some(v) = value {
            only_fields(object_at(v, path)?, LLMISVC_PARALLELISM, path)?;
        }
    }
    if let Some(prefill) = spec.get("prefill") {
        let prefill = object_at(prefill, "/spec/prefill")?;
        only_fields(prefill, LLMISVC_PREFILL, "/spec/prefill")?;
        check_controller_keys(prefill, "/spec/prefill")?;
    }
    if let Some(router) = spec.get("router") {
        let router = object_at(router, "/spec/router")?;
        only_fields(router, &["scheduler", "route", "gateway"], "/spec/router")?;
        if let Some((part, _)) = router
            .iter()
            .find(|(_, v)| v.as_object().is_none_or(|m| !m.is_empty()))
        {
            return Err(forbidden(
                format!("/spec/router/{part}"),
                "configuring the router beyond the cluster's preset",
            ));
        }
    }
    Ok(())
}

/// Refuses labels and annotations in the domains KServe and llm-d read, which select pods,
/// route traffic and switch the controller's behavior.
fn check_controller_keys(meta: &Map<String, Value>, path: &str) -> Result<(), ManifestError> {
    for field in ["labels", "annotations"] {
        let Some(map) = meta.get(field).filter(|v| !v.is_null()) else {
            continue;
        };
        let map = object_at(map, &format!("{path}/{field}"))?;
        let controlled = |key: &str| {
            key.split_once('/').is_some_and(|(domain, _)| {
                LLMISVC_CONTROLLER_DOMAINS
                    .iter()
                    .any(|d| domain == *d || domain.ends_with(&format!(".{d}")))
            }) || key.starts_with("app.kubernetes.io/")
        };
        if let Some(key) = map.keys().find(|k| controlled(k)) {
            return Err(forbidden(
                format!("{path}/{field}/{key}"),
                "a label or annotation the inference service controller reads",
            ));
        }
    }
    Ok(())
}

fn check_jobset(spec: &Map<String, Value>, cfg: &Config) -> Result<(), ManifestError> {
    only_fields(spec, JOBSET_SPEC, "/spec")?;
    let Some(jobs) = spec.get("replicatedJobs") else {
        return Ok(());
    };
    for (i, job) in array_of(jobs, "/spec/replicatedJobs")?.iter().enumerate() {
        let path = format!("/spec/replicatedJobs/{i}");
        let job = object_at(job, &path)?;
        only_fields(job, REPLICATED_JOB, &path)?;
        if let Some(template) = job.get("template") {
            let t_path = format!("{path}/template");
            let template = object_at(template, &t_path)?;
            only_fields(template, &["metadata", "spec"], &t_path)?;
            if let Some(meta) = template.get("metadata") {
                let m_path = format!("{t_path}/metadata");
                let meta = object_at(meta, &m_path)?;
                only_fields(meta, &["labels", "annotations"], &m_path)?;
                check_reserved(meta, &m_path, &[], cfg)?;
            }
            if let Some(job_spec) = template.get("spec") {
                let s_path = format!("{t_path}/spec");
                only_fields(object_at(job_spec, &s_path)?, JOB_SPEC, &s_path)?;
            }
        }
    }
    Ok(())
}

fn check_pytorchjob(spec: &Map<String, Value>) -> Result<(), ManifestError> {
    only_fields(spec, PYTORCHJOB_SPEC, "/spec")?;
    if let Some(run) = spec.get("runPolicy") {
        only_fields(
            object_at(run, "/spec/runPolicy")?,
            RUN_POLICY,
            "/spec/runPolicy",
        )?;
    }
    let Some(replicas) = spec.get("pytorchReplicaSpecs") else {
        return Ok(());
    };
    let path = "/spec/pytorchReplicaSpecs";
    let replicas = object_at(replicas, path)?;
    only_fields(replicas, &["Master", "Worker"], path)?;
    for (role, r) in replicas {
        let r_path = format!("{path}/{role}");
        only_fields(object_at(r, &r_path)?, REPLICA_SPEC, &r_path)?;
    }
    Ok(())
}

fn check_rayjob(spec: &Map<String, Value>) -> Result<(), ManifestError> {
    only_fields(spec, RAYJOB_SPEC, "/spec")?;
    let Some(cluster) = spec.get("rayClusterSpec") else {
        return Ok(());
    };
    let path = "/spec/rayClusterSpec";
    let cluster = object_at(cluster, path)?;
    only_fields(cluster, RAYCLUSTER_SPEC, path)?;
    if cluster.get("enableInTreeAutoscaling") == Some(&Value::Bool(true)) {
        return Err(forbidden(
            format!("{path}/enableInTreeAutoscaling"),
            "the in-tree autoscaler sidecar",
        ));
    }
    if let Some(head) = cluster.get("headGroupSpec") {
        let h_path = format!("{path}/headGroupSpec");
        let head = object_at(head, &h_path)?;
        only_fields(head, RAY_HEAD, &h_path)?;
        if let Some(service) = head.get("serviceType").and_then(Value::as_str)
            && service != "ClusterIP"
        {
            return Err(forbidden(
                format!("{h_path}/serviceType"),
                "exposing the head outside the cluster",
            ));
        }
    }
    if let Some(groups) = cluster.get("workerGroupSpecs") {
        let g_path = format!("{path}/workerGroupSpecs");
        for (i, g) in array_of(groups, &g_path)?.iter().enumerate() {
            let w_path = format!("{g_path}/{i}");
            only_fields(object_at(g, &w_path)?, RAY_WORKER, &w_path)?;
        }
    }
    Ok(())
}

fn check_claim_templates(
    spec: &Map<String, Value>,
    path: &str,
    cfg: &Config,
) -> Result<(), ManifestError> {
    let Some(templates) = spec.get("volumeClaimTemplates") else {
        return Ok(());
    };
    let t_path = format!("{path}/volumeClaimTemplates");
    for (i, t) in array_of(templates, &t_path)?.iter().enumerate() {
        check_claim_template(t, &format!("{t_path}/{i}"), cfg)?;
    }
    Ok(())
}

/// A claim the workload provisions: empty, never cloned from or bound to an existing volume, on
/// the default storage class or one the server offers.
fn check_claim_template(t: &Value, path: &str, cfg: &Config) -> Result<(), ManifestError> {
    let t = object_at(t, path)?;
    only_fields(t, PVC_TEMPLATE, path)?;
    if let Some(meta) = t.get("metadata") {
        let m_path = format!("{path}/metadata");
        let meta = object_at(meta, &m_path)?;
        only_fields(meta, &["name", "labels", "annotations"], &m_path)?;
        check_reserved(meta, &m_path, &[], cfg)?;
    }
    let Some(spec) = t.get("spec") else {
        return Ok(());
    };
    let s_path = format!("{path}/spec");
    let spec = object_at(spec, &s_path)?;
    let offered = &cfg.storage_classes;
    if offered.is_empty() {
        return only_fields(spec, PVC_SPEC, &s_path);
    }
    only_fields(spec, PVC_SPEC_CLASSED, &s_path)?;
    let Some(class) = spec.get("storageClassName") else {
        return Ok(());
    };
    let c_path = format!("{s_path}/storageClassName");
    let name = class.as_str().ok_or(ManifestError::Shape {
        path: c_path.clone(),
        expected: "a string",
    })?;
    if offered.contains(name) {
        return Ok(());
    }
    Err(ManifestError::StorageClass {
        path: c_path,
        name: name.to_string(),
        allowed: offered.iter().cloned().collect(),
    })
}

/// Pins a Deployment or StatefulSet selector to the server-set template labels, so its
/// controller can only adopt pods this object created.
fn pin_selector(
    root: &mut Value,
    name: &str,
    run: &str,
    cfg: &Config,
) -> Result<(), ManifestError> {
    let Some(spec) = root.get_mut("spec").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let selector = object_entry(spec, "selector", "/spec/selector")?;
    only_fields(
        selector,
        &["matchLabels", "matchExpressions"],
        "/spec/selector",
    )?;
    let labels = object_entry(selector, "matchLabels", "/spec/selector/matchLabels")?;
    set_label(labels, &cfg.labels.workload, name)?;
    set_label(labels, &cfg.labels.run_id, run)
}

fn check_pod_spec(
    spec: &Map<String, Value>,
    path: &str,
    cfg: &Config,
) -> Result<(), ManifestError> {
    only_fields(spec, &cfg.profile.lists.pod, path)?;
    if spec.get("automountServiceAccountToken") == Some(&Value::Bool(true)) {
        return Err(forbidden(
            format!("{path}/automountServiceAccountToken"),
            "mounting the service account token",
        ));
    }
    if let Some(policy) = spec.get("dnsPolicy").and_then(Value::as_str)
        && !DNS_POLICIES.contains(&policy)
    {
        return Err(forbidden(format!("{path}/dnsPolicy"), "this DNS policy"));
    }
    if let Some(sc) = spec.get("securityContext") {
        let sc_path = format!("{path}/securityContext");
        check_security_context(object_at(sc, &sc_path)?, POD_SECURITY_FIELDS, &sc_path)?;
    }
    if let Some(secrets) = spec.get("imagePullSecrets") {
        let s_path = format!("{path}/imagePullSecrets");
        for (i, entry) in array_of(secrets, &s_path)?.iter().enumerate() {
            let e_path = format!("{s_path}/{i}");
            let entry = object_at(entry, &e_path)?;
            only_fields(entry, &["name"], &e_path)?;
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !cfg.pull_secrets.iter().any(|s| s.name == name) {
                return Err(ManifestError::PullSecret {
                    path: format!("{e_path}/name"),
                    name: name.to_string(),
                    allowed: cfg.pull_secrets.iter().map(ToString::to_string).collect(),
                });
            }
        }
    }
    if let Some(volumes) = spec.get("volumes") {
        for (i, vol) in array_of(volumes, &format!("{path}/volumes"))?
            .iter()
            .enumerate()
        {
            check_volume(vol, &format!("{path}/volumes/{i}"), cfg)?;
        }
    }
    for list in ["containers", "initContainers"] {
        let Some(containers) = spec.get(list) else {
            continue;
        };
        for (i, c) in array_of(containers, &format!("{path}/{list}"))?
            .iter()
            .enumerate()
        {
            check_container(c, &format!("{path}/{list}/{i}"), cfg)?;
        }
    }
    Ok(())
}

fn check_volume(vol: &Value, path: &str, cfg: &Config) -> Result<(), ManifestError> {
    let lists = &cfg.profile.lists;
    let vol = object_at(vol, path)?;
    if let Some(what) = vol
        .get("name")
        .and_then(Value::as_str)
        .and_then(crate::collector::reserved)
    {
        return Err(forbidden(format!("{path}/name"), what));
    }
    let mut source_count = 0usize;
    for k in vol.keys().filter(|k| k.as_str() != "name") {
        if !lists.volume_sources.contains(k) {
            return Err(forbidden(format!("{path}/{k}"), "this volume type"));
        }
        source_count += 1;
    }
    if source_count == 0 {
        return Ok(());
    }
    if source_count > 1 {
        return Err(ManifestError::Shape {
            path: path.to_string(),
            expected: "a name and exactly one volume source",
        });
    }
    if let Some(secret) = vol.get("secret") {
        let s_path = format!("{path}/secret");
        only_fields(
            object_at(secret, &s_path)?,
            &["secretName", "items", "defaultMode", "optional"],
            &s_path,
        )?;
    }
    if let Some(ephemeral) = vol.get("ephemeral") {
        let e_path = format!("{path}/ephemeral");
        let ephemeral = object_at(ephemeral, &e_path)?;
        only_fields(ephemeral, &["volumeClaimTemplate"], &e_path)?;
        if let Some(template) = ephemeral.get("volumeClaimTemplate") {
            check_claim_template(template, &format!("{e_path}/volumeClaimTemplate"), cfg)?;
        }
    }
    if let Some(projected) = vol.get("projected") {
        let p_path = format!("{path}/projected");
        let projected = object_at(projected, &p_path)?;
        if let Some(sources) = projected.get("sources") {
            for (i, src) in array_of(sources, &format!("{p_path}/sources"))?
                .iter()
                .enumerate()
            {
                let s_path = format!("{p_path}/sources/{i}");
                let src = object_at(src, &s_path)?;
                only_fields(src, &lists.projected_sources, &s_path)?;
                if let Some(secret) = src.get("secret") {
                    let sec_path = format!("{s_path}/secret");
                    only_fields(
                        object_at(secret, &sec_path)?,
                        &["name", "items", "optional"],
                        &sec_path,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// A `valueFrom`: one of the profile's `env_sources`, or a `secretKeyRef` naming one of its
/// `env_secrets`.
fn check_env_source(
    from: &Map<String, Value>,
    lists: &crate::profile::Lists,
    path: &str,
) -> Result<(), ManifestError> {
    let named = from.get("secretKeyRef").filter(|_| {
        from.len() == 1
            && !lists.env_secrets.is_empty()
            && !lists.env_sources.contains("secretKeyRef")
    });
    let Some(secret) = named else {
        return only_fields(from, &lists.env_sources, path);
    };
    let ref_path = format!("{path}/secretKeyRef");
    let secret = object_at(secret, &ref_path)?;
    only_fields(secret, SECRET_KEY_REF_FIELDS, &ref_path)?;
    let name = secret
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match lists.env_secrets.contains(name) {
        true => Ok(()),
        false => Err(ManifestError::EnvSecret {
            path: format!("{ref_path}/name"),
            name: name.to_string(),
            allowed: lists.env_secrets.iter().cloned().collect(),
        }),
    }
}

fn check_container(c: &Value, path: &str, cfg: &Config) -> Result<(), ManifestError> {
    let lists = &cfg.profile.lists;
    let c = object_at(c, path)?;
    if let Some(what) = c
        .get("name")
        .and_then(Value::as_str)
        .and_then(crate::collector::reserved)
    {
        return Err(forbidden(format!("{path}/name"), what));
    }
    only_fields(c, &lists.container, path)?;
    if let Some(env) = c.get("env") {
        for (i, e) in array_of(env, &format!("{path}/env"))?.iter().enumerate() {
            let e_path = format!("{path}/env/{i}");
            let e = object_at(e, &e_path)?;
            only_fields(e, ENV_FIELDS, &e_path)?;
            if let Some(from) = e.get("valueFrom") {
                let f_path = format!("{e_path}/valueFrom");
                check_env_source(object_at(from, &f_path)?, lists, &f_path)?;
            }
        }
    }
    if let Some(env_from) = c.get("envFrom") {
        for (i, e) in array_of(env_from, &format!("{path}/envFrom"))?
            .iter()
            .enumerate()
        {
            let e_path = format!("{path}/envFrom/{i}");
            only_fields(object_at(e, &e_path)?, &lists.env_from, &e_path)?;
        }
    }
    if let Some(ports) = c.get("ports") {
        for (i, p) in array_of(ports, &format!("{path}/ports"))?
            .iter()
            .enumerate()
        {
            let p_path = format!("{path}/ports/{i}");
            only_fields(object_at(p, &p_path)?, PORT_FIELDS, &p_path)?;
        }
    }
    if let Some(res) = c.get("resources") {
        let r_path = format!("{path}/resources");
        only_fields(object_at(res, &r_path)?, &lists.resources, &r_path)?;
    }
    if let Some(mounts) = c.get("volumeMounts") {
        for (i, m) in array_of(mounts, &format!("{path}/volumeMounts"))?
            .iter()
            .enumerate()
        {
            let m_path = format!("{path}/volumeMounts/{i}");
            only_fields(object_at(m, &m_path)?, MOUNT_FIELDS, &m_path)?;
        }
    }
    for handler_owner in [
        "livenessProbe",
        "readinessProbe",
        "startupProbe",
        "lifecycle",
    ] {
        if let Some(v) = c.get(handler_owner) {
            check_no_remote_host(v, &format!("{path}/{handler_owner}"))?;
        }
    }
    if let Some(sc) = c.get("securityContext") {
        let sc_path = format!("{path}/securityContext");
        check_security_context(
            object_at(sc, &sc_path)?,
            CONTAINER_SECURITY_FIELDS,
            &sc_path,
        )?;
    }
    Ok(())
}

/// Probe and lifecycle handlers run from the kubelet; a `host` would aim it at another address.
fn check_no_remote_host(v: &Value, path: &str) -> Result<(), ManifestError> {
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                let child_path = format!("{path}/{k}");
                if k == "host" {
                    return Err(forbidden(
                        child_path,
                        "a probe or hook aimed at another host",
                    ));
                }
                check_no_remote_host(child, &child_path)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                check_no_remote_host(item, &format!("{path}/{i}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_security_context(
    sc: &Map<String, Value>,
    allowed: &[&str],
    path: &str,
) -> Result<(), ManifestError> {
    only_fields(sc, allowed, path)?;
    let field = |k: &str| format!("{path}/{k}");
    for (key, what) in [
        ("privileged", "privileged containers"),
        ("allowPrivilegeEscalation", "privilege escalation"),
    ] {
        if sc.get(key) == Some(&Value::Bool(true)) {
            return Err(forbidden(field(key), what));
        }
    }
    if sc.get("runAsNonRoot") == Some(&Value::Bool(false)) {
        return Err(forbidden(field("runAsNonRoot"), "running as root"));
    }
    if sc.get("runAsUser").and_then(Value::as_i64) == Some(0) {
        return Err(forbidden(field("runAsUser"), "running as root"));
    }
    for key in ["runAsGroup", "fsGroup"] {
        if sc.get(key).and_then(Value::as_i64) == Some(0) {
            return Err(forbidden(field(key), "running as root group"));
        }
    }
    if sc
        .get("supplementalGroups")
        .and_then(Value::as_array)
        .is_some_and(|groups| groups.iter().any(|g| g.as_i64() == Some(0)))
    {
        return Err(forbidden(
            field("supplementalGroups"),
            "running as root group",
        ));
    }
    if let Some(mount) = sc.get("procMount").and_then(Value::as_str)
        && mount != "Default"
    {
        return Err(forbidden(field("procMount"), "an unmasked /proc"));
    }
    for profile in ["seccompProfile", "appArmorProfile"] {
        if let Some(p) = sc.get(profile) {
            let kind = p.get("type").and_then(Value::as_str).unwrap_or_default();
            if !SAFE_PROFILES.contains(&kind) {
                return Err(forbidden(
                    field(profile),
                    "a profile other than RuntimeDefault",
                ));
            }
        }
    }
    if let Some(caps) = sc.get("capabilities") {
        let c_path = field("capabilities");
        let caps = object_at(caps, &c_path)?;
        only_fields(caps, &["add", "drop"], &c_path)?;
        if caps
            .get("add")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return Err(forbidden(format!("{c_path}/add"), "added capabilities"));
        }
    }
    Ok(())
}

/// Effective per-pod requests, with limits standing in for requests a container leaves unset:
/// the sum over containers and sidecars (init containers that restart always), raised to the
/// largest init container counted with the sidecars started before it.
fn pod_requests(
    spec: &Map<String, Value>,
    path: &str,
) -> Result<BTreeMap<String, ParsedQuantity>, ManifestError> {
    let mut sidecars: BTreeMap<String, ParsedQuantity> = BTreeMap::new();
    let mut init_peak: BTreeMap<String, ParsedQuantity> = BTreeMap::new();
    for (i, c) in array_at(spec, "initContainers").iter().enumerate() {
        let requests = container_requests(c, &format!("{path}/initContainers/{i}"))?;
        if c.get("restartPolicy").and_then(Value::as_str) == Some("Always") {
            for (k, v) in requests {
                crate::quantity::add_into(&mut sidecars, &k, v);
            }
            continue;
        }
        let mut running = sidecars.clone();
        for (k, v) in requests {
            crate::quantity::add_into(&mut running, &k, v);
        }
        for (k, v) in running {
            if init_peak.get(&k).is_none_or(|cur| v > *cur) {
                init_peak.insert(k, v);
            }
        }
    }
    let mut sum = sidecars;
    for (i, c) in array_at(spec, "containers").iter().enumerate() {
        for (k, v) in container_requests(c, &format!("{path}/containers/{i}"))? {
            crate::quantity::add_into(&mut sum, &k, v);
        }
    }
    for (k, v) in init_peak {
        if sum.get(&k).is_none_or(|cur| v > *cur) {
            sum.insert(k, v);
        }
    }
    Ok(sum)
}

fn container_requests(
    c: &Value,
    path: &str,
) -> Result<BTreeMap<String, ParsedQuantity>, ManifestError> {
    let mut out = BTreeMap::new();
    for source in ["limits", "requests"] {
        let Some(Value::Object(map)) = c.pointer(&format!("/resources/{source}")) else {
            continue;
        };
        for (k, v) in map {
            let text = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => {
                    return Err(ManifestError::Shape {
                        path: format!("{path}/resources/{source}/{k}"),
                        expected: "a quantity string",
                    });
                }
            };
            let q =
                ParsedQuantity::try_from(text.as_str()).map_err(|_| ManifestError::Quantity {
                    path: format!("{path}/resources/{source}/{k}"),
                    value: text.clone(),
                })?;
            if !crate::quantity::in_bounds(&q) {
                return Err(ManifestError::Quantity {
                    path: format!("{path}/resources/{source}/{k}"),
                    value: text,
                });
            }
            out.insert(k.clone(), q);
        }
    }
    Ok(out)
}

fn set_label(labels: &mut Map<String, Value>, key: &str, value: &str) -> Result<(), ManifestError> {
    match labels.get(key).and_then(Value::as_str) {
        Some(got) if got != value => Err(ManifestError::LabelConflict {
            key: key.to_string(),
            got: got.to_string(),
            want: value.to_string(),
        }),
        _ => {
            labels.insert(key.to_string(), Value::String(value.to_string()));
            Ok(())
        }
    }
}

fn str_at<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn array_at<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a [Value] {
    obj.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn object_entry<'a>(
    obj: &'a mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<&'a mut Map<String, Value>, ManifestError> {
    let slot = obj
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if slot.is_null() {
        *slot = Value::Object(Map::new());
    }
    slot.as_object_mut().ok_or(ManifestError::Shape {
        path: path.to_string(),
        expected: "an object",
    })
}

#[cfg(test)]
mod tests {
    use crate::caller::{Launcher, QueueName};
    use crate::config::PullSecret;
    use crate::manifest::*;
    use serde_json::json;

    #[test]
    fn run_lifetime_is_opt_in_and_bound_to_the_plan_hash() {
        let cfg = Config::default();
        let caller = caller();
        let independent = normalize(job(), &caller, &queue(), &cfg).unwrap();
        let default_hash = independent.plan_hash.clone();
        let independent = independent.cancel_with_run(false, &caller, &cfg).unwrap();
        assert_eq!(independent.plan_hash, default_hash);
        assert!(
            independent.object["metadata"]["labels"]
                .get(&cfg.labels.cancel_with_run)
                .is_none()
        );
        let bound = normalize(job(), &caller, &queue(), &cfg)
            .unwrap()
            .cancel_with_run(true, &caller, &cfg)
            .unwrap();
        assert_eq!(
            bound.object["metadata"]["labels"][&cfg.labels.cancel_with_run],
            "true"
        );
        assert_ne!(bound.plan_hash, default_hash);
        let mut forged = job();
        forged["metadata"]["labels"] = json!({cfg.labels.cancel_with_run.clone(): "true"});
        assert!(normalize(forged, &caller, &queue(), &cfg).is_err());
    }

    #[test]
    fn custom_label_allowlists_cannot_forge_run_lifetime_policy() {
        let mut cfg = Config::default();
        cfg.profile
            .lists
            .allowed_labels
            .insert(cfg.labels.cancel_with_run.clone());
        let mut object = job();
        object["metadata"]["labels"] = json!({cfg.labels.cancel_with_run.clone(): "true"});
        let error = normalize(object, &caller(), &queue(), &cfg).unwrap_err();
        assert!(
            error.to_string().contains("cancel_with_run argument"),
            "{error}"
        );
    }

    #[test]
    fn personal_workloads_cannot_claim_a_run_lifetime() {
        let cfg = Config::default();
        let mut caller = caller();
        caller.owner = crate::caller::OwnerKind::Person;
        let normalized = normalize(job(), &caller, &queue(), &cfg).unwrap();
        assert!(matches!(
            normalized.cancel_with_run(true, &caller, &cfg),
            Err(ManifestError::CancelWithRun { .. })
        ));
    }

    #[tokio::test]
    async fn environment_workloads_use_the_environment_lifetime() {
        let cfg = Config::default();
        let mut caller = caller();
        let client =
            kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap()))
                .unwrap();
        caller.guest = Some(crate::caller::Guest {
            environment: "env-a".into(),
            uid: "env-uid".into(),
            client,
            home: caller.namespace.clone(),
            backing: caller.namespace.clone(),
            queue: queue(),
        });
        let normalized = normalize(job(), &caller, &queue(), &cfg).unwrap();
        assert!(matches!(
            normalized.cancel_with_run(true, &caller, &cfg),
            Err(ManifestError::CancelWithRun { .. })
        ));
        assert!(
            normalize(job(), &caller, &queue(), &cfg)
                .unwrap()
                .cancel_with_run(false, &caller, &cfg)
                .is_ok()
        );
    }

    fn caller() -> Caller {
        Caller::for_test()
    }

    fn queue() -> QueueName {
        QueueName::parse("gpu").unwrap()
    }

    fn job() -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "train"},
            "spec": {
                "parallelism": 2,
                "template": {"spec": {
                    "restartPolicy": "Never",
                    "containers": [{
                        "name": "main",
                        "image": "ubi9",
                        "resources": {"requests": {"cpu": "500m", "memory": "1Gi"}, "limits": {"nvidia.com/gpu": "1"}}
                    }]
                }}
            }
        })
    }

    fn tenant() -> Config {
        Config {
            profile: crate::profile::Profile::tenant(),
            ..Config::default()
        }
    }

    fn with_pod(patch: Value) -> Value {
        let mut m = job();
        for (k, v) in patch.as_object().unwrap() {
            m["spec"]["template"]["spec"][k] = v.clone();
        }
        m
    }

    fn llm_service() -> Value {
        let pod = json!({"containers": [{
            "name": "main",
            "resources": {"requests": {"nvidia.com/gpu": "1"}, "limits": {"nvidia.com/gpu": "1"}}
        }]});
        json!({
            "apiVersion": "serving.kserve.io/v1alpha2",
            "kind": "LLMInferenceService",
            "metadata": {"name": "llm"},
            "spec": {
                "model": {"uri": "hf://Qwen/Qwen3-0.6B", "name": "Qwen/Qwen3-0.6B"},
                "replicas": 2,
                "template": pod,
                "prefill": {"replicas": 3, "template": pod},
                "router": {"scheduler": {}, "route": {}, "gateway": {}}
            }
        })
    }

    #[test]
    fn an_inference_service_queues_its_decode_and_prefill_pods_itself() {
        let n = normalize(llm_service(), &caller(), &queue(), &Config::default()).unwrap();
        for labels in ["/spec/labels", "/spec/prefill/labels"] {
            let labels = n.object.pointer(labels).unwrap();
            assert_eq!(labels[QUEUE_LABEL], "gpu");
            assert_eq!(labels["crucible.dev/workload"], "llm");
            assert_eq!(labels["crucible.dev/run-id"], "run-7");
        }
        for spec in ["/spec/template", "/spec/prefill/template"] {
            assert_eq!(
                n.object
                    .pointer(&format!("{spec}/automountServiceAccountToken")),
                None
            );
        }
        let sets: Vec<(&str, u32)> = n
            .pod_sets
            .iter()
            .map(|s| (s.name.as_str(), s.count))
            .collect();
        assert_eq!(sets, [("decode", 2), ("prefill", 3)]);
        let mut hostile = llm_service();
        hostile["spec"]["prefill"]["template"]["hostNetwork"] = json!(true);
        assert!(normalize(hostile, &caller(), &queue(), &Config::default()).is_err());
    }

    #[test]
    fn an_inference_service_takes_only_the_preset_router_and_checked_model_sources() {
        let refused = |path: &str, value: Value| {
            let mut m = llm_service();
            let (parent, key) = path.rsplit_once('/').unwrap();
            m.pointer_mut(parent).unwrap()[key] = value;
            match normalize(m, &caller(), &queue(), &Config::default()) {
                Err(ManifestError::Forbidden { .. } | ManifestError::NotAllowed { .. }) => {}
                other => panic!("{path}: {other:?}"),
            }
        };
        refused(
            "/spec/router/scheduler",
            json!({"template": {"containers": []}}),
        );
        refused(
            "/spec/router/route",
            json!({"http": {"refs": [{"name": "other"}]}}),
        );
        refused(
            "/spec/model",
            json!({"uri": "s3://bucket/model", "name": "m"}),
        );
        refused("/spec/model", json!({"uri": "hf://m", "lora": {}}));
        refused("/spec/prefill", json!({"worker": {}}));
        refused("/spec/parallelism", json!({"dataRPCPort": 1}));
        refused(
            "/metadata",
            json!({"name": "llm", "annotations": {"serving.kserve.io/stop": "true"}}),
        );
        refused(
            "/spec/router",
            json!({"scheduler": {}, "route": {}, "gateway": {}, "ingress": {}}),
        );
        let mut m = llm_service();
        m["spec"]["labels"] = json!({"app.kubernetes.io/name": "other"});
        assert!(normalize(m, &caller(), &queue(), &Config::default()).is_err());
        let mut m = llm_service();
        m["spec"]["prefill"]["labels"] = json!({"llm-d.ai/role": "decode"});
        assert!(normalize(m, &caller(), &queue(), &Config::default()).is_err());
        let mut m = llm_service();
        m["spec"]["worker"] = json!({});
        assert!(normalize(m, &caller(), &queue(), &Config::default()).is_err());
    }

    #[test]
    fn the_label_domain_decides_every_key_the_server_stamps_and_reserves() {
        let cfg = Config {
            labels: crate::config::Labels::new("kueue-mcp.example.com"),
            ..Config::default()
        };
        let n = normalize(job(), &caller(), &queue(), &cfg).unwrap();
        let o = &n.object;
        assert_eq!(
            o.pointer("/metadata/labels/kueue-mcp.example.com~1run-id"),
            Some(&json!("run-7"))
        );
        assert_eq!(
            o.pointer("/metadata/labels/kueue-mcp.example.com~1managed-by"),
            Some(&json!("crucible-kueue"))
        );
        assert_eq!(
            o.pointer("/spec/template/metadata/labels/kueue-mcp.example.com~1workload"),
            Some(&json!("train"))
        );
        assert!(o.pointer("/metadata/labels/crucible.dev~1run-id").is_none());
        let managed = Config {
            labels: crate::config::Labels::new("kueue-mcp.example.com")
                .managed_as(crate::caller::Manager::parse("team-b-kueue").unwrap()),
            ..Config::default()
        };
        let n = normalize(job(), &caller(), &queue(), &managed).unwrap();
        assert_eq!(
            n.object
                .pointer("/metadata/labels/kueue-mcp.example.com~1managed-by"),
            Some(&json!("team-b-kueue"))
        );
        let mut forged = job();
        forged["metadata"]["annotations"] = json!({"kueue-mcp.example.com/actor": "x"});
        assert!(
            normalize(forged, &caller(), &queue(), &cfg)
                .unwrap_err()
                .to_string()
                .contains("reserved for the server")
        );
    }

    #[test]
    fn strict_admits_env_values_from_only_the_secrets_it_is_given() {
        let strict = Config {
            profile: crate::profile::Profile::strict().with_env_secrets(&["hf-token".into()]),
            ..Config::default()
        };
        let env = |secret: &str| {
            json!({"containers": [{"name": "main", "image": "i",
                "env": [{"name": "T", "valueFrom": {"secretKeyRef": {"name": secret, "key": "t"}}}]}]})
        };
        normalize(with_pod(env("hf-token")), &caller(), &queue(), &strict)
            .unwrap_or_else(|e| panic!("refused the named Secret: {e}"));
        match normalize(with_pod(env("other")), &caller(), &queue(), &strict) {
            Err(ManifestError::EnvSecret { name, allowed, .. }) => {
                assert_eq!(
                    (name.as_str(), allowed),
                    ("other", vec!["hf-token".to_string()])
                );
            }
            other => panic!("expected EnvSecret, got {other:?}"),
        }
        for patch in [
            json!({"volumes": [{"name": "s", "secret": {"secretName": "hf-token"}}]}),
            json!({"containers": [{"name": "main", "image": "i",
                "envFrom": [{"secretRef": {"name": "hf-token"}}]}]}),
        ] {
            assert!(
                normalize(with_pod(patch.clone()), &caller(), &queue(), &strict).is_err(),
                "strict admitted {patch}"
            );
        }
        let tenant = Config {
            profile: crate::profile::Profile::tenant().with_env_secrets(&["hf-token".into()]),
            ..Config::default()
        };
        normalize(with_pod(env("other")), &caller(), &queue(), &tenant)
            .unwrap_or_else(|e| panic!("tenant narrowed to the named Secrets: {e}"));
    }

    #[test]
    fn strict_refuses_what_tenant_admits() {
        let cases = [
            json!({"tolerations": [{"key": "nvidia.com/gpu", "operator": "Exists"}]}),
            json!({"priorityClassName": "high"}),
            json!({"resourceClaims": [{"name": "gpu", "resourceClaimTemplateName": "a100"}]}),
            json!({"volumes": [{"name": "s", "secret": {"secretName": "tls"}}]}),
            json!({"volumes": [{"name": "d", "persistentVolumeClaim": {"claimName": "data"}}]}),
            json!({"containers": [{"name": "main", "image": "i",
                "env": [{"name": "T", "valueFrom": {"secretKeyRef": {"name": "hf", "key": "t"}}}],
                "envFrom": [{"secretRef": {"name": "s3"}}],
                "resources": {"claims": [{"name": "gpu"}]}}]}),
        ];
        for patch in cases {
            assert!(
                normalize(
                    with_pod(patch.clone()),
                    &caller(),
                    &queue(),
                    &Config::default()
                )
                .is_err(),
                "strict admitted {patch}"
            );
            normalize(with_pod(patch.clone()), &caller(), &queue(), &tenant())
                .unwrap_or_else(|e| panic!("tenant refused {patch}: {e}"));
        }
        for patch in [
            json!({"hostNetwork": true}),
            json!({"serviceAccountName": "admin"}),
            json!({"nodeName": "n1"}),
            json!({"volumes": [{"name": "h", "hostPath": {"path": "/"}}]}),
        ] {
            assert!(
                normalize(with_pod(patch.clone()), &caller(), &queue(), &tenant()).is_err(),
                "tenant admitted {patch}"
            );
        }
    }

    #[test]
    fn tenant_reserves_only_the_server_domain_and_the_keys_it_sets() {
        let mut m = job();
        m["metadata"]["labels"] = json!({"kueue.x-k8s.io/priority-class": "high"});
        m["spec"]["template"]["metadata"] = json!({"annotations": {
            "kueue.x-k8s.io/podset-required-topology": "cloud.provider.com/topology-block"}});
        assert!(normalize(m.clone(), &caller(), &queue(), &Config::default()).is_err());
        let n = normalize(m, &caller(), &queue(), &tenant()).unwrap();
        assert_eq!(
            n.object
                .pointer("/metadata/labels/kueue.x-k8s.io~1priority-class"),
            Some(&json!("high"))
        );
        let mut queue_label = job();
        queue_label["spec"]["template"]["metadata"] =
            json!({"labels": {"kueue.x-k8s.io/queue-name": "other"}});
        assert!(
            normalize(queue_label, &caller(), &queue(), &tenant())
                .unwrap_err()
                .to_string()
                .contains("reserved")
        );
        let mut own = job();
        own["metadata"]["annotations"] = json!({"crucible.dev/plan-hash": "forged"});
        assert!(normalize(own, &caller(), &queue(), &tenant()).is_err());
    }

    #[test]
    fn a_field_outside_the_allowlist_names_the_fields_allowed_beside_it() {
        let err = normalize(
            with_pod(json!({"schedulerName": "mine"})),
            &caller(),
            &queue(),
            &Config::default(),
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(
            text.starts_with("/spec/template/spec/schedulerName: a field outside the allowlist"),
            "{text}"
        );
        assert!(
            text.contains("allowed here: activeDeadlineSeconds, affinity,"),
            "{text}"
        );
        assert!(text.contains("nodeSelector"), "{text}");
        assert!(!text.contains("tolerations"), "{text}");
    }

    #[test]
    fn a_pod_names_only_the_pull_secrets_the_server_offers() {
        let pulling = |name: &str| with_pod(json!({"imagePullSecrets": [{"name": name}]}));
        let none = normalize(
            pulling("quay-pull"),
            &caller(),
            &queue(),
            &Config::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(none.contains("imagePullSecrets/0/name"), "{none}");
        assert!(none.contains("it offers none"), "{none}");
        let cfg = Config {
            pull_secrets: vec![
                PullSecret::parse("quay-pull=quay.io/example").unwrap(),
                PullSecret::parse("ghcr").unwrap(),
            ],
            ..Config::default()
        };
        normalize(pulling("quay-pull"), &caller(), &queue(), &cfg).unwrap();
        let other = normalize(pulling("someone-elses"), &caller(), &queue(), &cfg)
            .unwrap_err()
            .to_string();
        assert!(
            other.contains(
                "\"someone-elses\" is not one this server offers; it offers quay-pull (quay.io/example), ghcr. The server adds the secret an image's registry needs to the pod itself"
            ),
            "{other}"
        );
        assert!(
            other.contains("dropping the field does not let a private image pull"),
            "{other}"
        );
        let extra = with_pod(json!({"imagePullSecrets": [{"name": "ghcr", "namespace": "x"}]}));
        assert!(normalize(extra, &caller(), &queue(), &cfg).is_err());
        normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
    }

    fn quay() -> Config {
        Config {
            pull_secrets: vec![PullSecret::parse("quay-pull=quay.io/example").unwrap()],
            ..Config::default()
        }
    }

    fn taking() -> Config {
        Config {
            run_pull_secret_namespace: Some("crucible-kueue".into()),
            ..quay()
        }
    }

    fn bringing() -> Caller {
        Caller {
            pull_secrets: vec![
                PullSecret::parse("run-7-pull-0=quay.io/mine").unwrap(),
                PullSecret::parse("run-7-pull-1=ghcr.io/mine").unwrap(),
            ],
            ..caller()
        }
    }

    #[test]
    fn a_pod_pulling_from_a_callers_registry_names_a_copy_of_the_callers_secret() {
        let n = normalize(
            imaged("ghcr.io/mine/smoke@sha256:ab"),
            &bringing(),
            &queue(),
            &taking(),
        )
        .unwrap();
        assert_eq!(
            n.object.pointer("/spec/template/spec/imagePullSecrets"),
            Some(&json!([{"name": "train-pull-1"}]))
        );
        assert_eq!(
            n.server_changes,
            [
                "/spec/template/spec/imagePullSecrets: added train-pull-1 to pull ghcr.io/mine/smoke@sha256:ab"
            ]
        );
        assert_eq!(
            n.pull_copies,
            [PullCopy {
                name: "train-pull-1".into(),
                source: "run-7-pull-1".into(),
            }]
        );
        let again = normalize(n.object.clone(), &bringing(), &queue(), &taking()).unwrap();
        assert_eq!(
            again.plan_hash, n.plan_hash,
            "a normalized manifest is its own plan"
        );
        assert_eq!(again.pull_copies, n.pull_copies);
        assert!(
            again.server_changes.is_empty(),
            "{:?}",
            again.server_changes
        );
    }

    #[test]
    fn a_callers_own_pull_secret_is_offered_to_it_alone_and_only_where_the_server_takes_them() {
        let image = || imaged("quay.io/mine/smoke@sha256:ab");
        let others = normalize(image(), &caller(), &queue(), &taking()).unwrap();
        assert!(others.pull_copies.is_empty());
        assert!(
            others.server_changes.is_empty(),
            "{:?}",
            others.server_changes
        );

        let not_taking = normalize(image(), &bringing(), &queue(), &quay()).unwrap();
        assert!(not_taking.pull_copies.is_empty());
        assert_eq!(
            not_taking
                .object
                .pointer("/spec/template/spec/imagePullSecrets"),
            None
        );

        let pulling = |name: &str| with_pod(json!({"imagePullSecrets": [{"name": name}]}));
        let source = normalize(pulling("run-7-pull-0"), &bringing(), &queue(), &taking())
            .unwrap_err()
            .to_string();
        assert!(
            source.contains(
                "\"run-7-pull-0\" is not one this server offers; it offers quay-pull (quay.io/example), train-pull-0 (quay.io/mine), train-pull-1 (ghcr.io/mine)"
            ),
            "{source}"
        );
        let public = normalize(job(), &bringing(), &queue(), &taking()).unwrap();
        assert!(public.pull_copies.is_empty());
    }

    #[test]
    fn a_pull_copy_is_the_sources_docker_config_owned_by_the_workload() {
        let n = normalize(
            imaged("quay.io/mine/smoke@sha256:ab"),
            &bringing(),
            &queue(),
            &taking(),
        )
        .unwrap();
        let copy = &n.pull_copies[0];
        let source = json!({
            "metadata": {"name": "run-7-pull-0", "namespace": "crucible-kueue", "uid": "s-1"},
            "type": "kubernetes.io/dockerconfigjson",
            "data": {".dockerconfigjson": "eyJhdXRocyI6e319"},
        });
        let config = docker_config(&source).unwrap();
        let owned = n.pull_secret(copy, "team-a", config, Some("uid-9"));
        assert_eq!(
            owned,
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": "train-pull-0",
                    "namespace": "team-a",
                    "labels": n.object["metadata"]["labels"],
                    "ownerReferences": [{
                        "apiVersion": "batch/v1",
                        "kind": "Job",
                        "name": "train",
                        "uid": "uid-9",
                    }],
                },
                "type": "kubernetes.io/dockerconfigjson",
                "data": {".dockerconfigjson": "eyJhdXRocyI6e319"},
            })
        );
        assert_eq!(owned["metadata"]["labels"]["crucible.dev/run-id"], "run-7");
        let dry = n.pull_secret(copy, "team-a", config, None);
        assert!(dry["metadata"].get("ownerReferences").is_none());

        let mut opaque = source.clone();
        opaque["type"] = json!("Opaque");
        assert_eq!(docker_config(&opaque), None);
        let mut empty = source.clone();
        empty["data"] = json!({});
        assert_eq!(docker_config(&empty), None);
    }

    fn imaged(image: &str) -> Value {
        let mut m = job();
        m["spec"]["template"]["spec"]["containers"][0]["image"] = json!(image);
        m
    }

    #[test]
    fn the_server_adds_the_pull_secret_an_images_registry_needs_and_reports_it() {
        let n = normalize(
            imaged("quay.io/example/crucible-smoke@sha256:ab"),
            &caller(),
            &queue(),
            &quay(),
        )
        .unwrap();
        assert_eq!(
            n.object.pointer("/spec/template/spec/imagePullSecrets"),
            Some(&json!([{"name": "quay-pull"}]))
        );
        assert_eq!(
            n.server_changes,
            [
                "/spec/template/spec/imagePullSecrets: added quay-pull to pull quay.io/example/crucible-smoke@sha256:ab"
            ]
        );
        let again = normalize(
            imaged("quay.io/example/crucible-smoke@sha256:ab"),
            &caller(),
            &queue(),
            &quay(),
        )
        .unwrap();
        assert_eq!(
            n.plan_hash, again.plan_hash,
            "the addition is part of a stable plan"
        );
    }

    #[test]
    fn no_secret_is_added_for_another_registry_or_twice() {
        let public = normalize(
            imaged("registry.access.redhat.com/ubi9/ubi-minimal"),
            &caller(),
            &queue(),
            &quay(),
        )
        .unwrap();
        assert_eq!(
            public
                .object
                .pointer("/spec/template/spec/imagePullSecrets"),
            None
        );
        assert!(public.server_changes.is_empty());
        let mut named = imaged("quay.io/example/x:1");
        named["spec"]["template"]["spec"]["imagePullSecrets"] = json!([{"name": "quay-pull"}]);
        let n = normalize(named, &caller(), &queue(), &quay()).unwrap();
        assert_eq!(
            n.object.pointer("/spec/template/spec/imagePullSecrets"),
            Some(&json!([{"name": "quay-pull"}]))
        );
        assert!(n.server_changes.is_empty());
        let plain = Config {
            pull_secrets: vec![PullSecret::parse("quay-pull").unwrap()],
            ..Config::default()
        };
        let unmapped =
            normalize(imaged("quay.io/example/x:1"), &caller(), &queue(), &plain).unwrap();
        assert!(
            unmapped.server_changes.is_empty(),
            "a secret without a registry is never added"
        );
    }

    #[test]
    fn every_pod_template_gets_the_secret_its_own_images_need() {
        let mut m = json!({
            "apiVersion": "ray.io/v1",
            "kind": "RayJob",
            "metadata": {"name": "r"},
            "spec": {"rayClusterSpec": {
                "headGroupSpec": {"template": {"spec": {"containers": [{"name": "h", "image": "quay.io/example/ray:1"}]}}},
                "workerGroupSpecs": [{"groupName": "w", "template": {"spec": {
                    "initContainers": [{"name": "i", "image": "quay.io/example/init:1"}],
                    "containers": [{"name": "w", "image": "docker.io/rayproject/ray:2"}]}}}]
            }}
        });
        m["spec"]["submitterPodTemplate"] = json!({"spec": {"restartPolicy": "Never", "containers": [{"name": "s", "image": "docker.io/rayproject/ray:2"}]}});
        let n = normalize(m, &caller(), &queue(), &quay()).unwrap();
        let o = &n.object;
        assert!(
            o.pointer("/spec/rayClusterSpec/headGroupSpec/template/spec/imagePullSecrets")
                .is_some()
        );
        assert!(
            o.pointer("/spec/rayClusterSpec/workerGroupSpecs/0/template/spec/imagePullSecrets")
                .is_some(),
            "an init container's image counts"
        );
        assert!(
            o.pointer("/spec/submitterPodTemplate/spec/imagePullSecrets")
                .is_none()
        );
        assert_eq!(n.server_changes.len(), 2, "{:?}", n.server_changes);
    }

    #[test]
    fn lifetimes_and_suspend_follow_the_config() {
        let cfg = Config {
            lifetimes: Lifetimes {
                active_deadline_seconds: None,
                ttl_seconds_after_finished: Some(120),
                suspend: false,
            },
            ..Config::default()
        };
        let n = normalize(job(), &caller(), &queue(), &cfg).unwrap();
        assert_eq!(n.object.pointer("/spec/activeDeadlineSeconds"), None);
        assert_eq!(
            n.object.pointer("/spec/ttlSecondsAfterFinished"),
            Some(&json!(120))
        );
        assert_eq!(n.object.pointer("/spec/suspend"), None);
        assert_eq!(n.retention_seconds(), Some(120));
    }

    #[tokio::test]
    async fn a_job_in_an_environment_is_not_suspended_since_the_host_admits_its_pods() {
        let client =
            kube::Client::try_from(kube::Config::new("https://guest.invalid".parse().unwrap()))
                .unwrap();
        let guest = crate::caller::Guest {
            environment: "kserve".into(),
            uid: "env-uid".into(),
            client,
            home: crate::caller::Namespace::parse("team-a").unwrap(),
            backing: crate::caller::Namespace::parse("env-kserve").unwrap(),
            queue: queue(),
        };
        let inside = caller().in_guest(guest, crate::caller::Namespace::parse("default").unwrap());
        let n = normalize(job(), &inside, &queue(), &Config::default()).unwrap();
        assert_eq!(n.object.pointer("/spec/suspend"), None);
        let n = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(n.object.pointer("/spec/suspend"), Some(&json!(true)));
    }

    fn jobset() -> Value {
        json!({
            "apiVersion": "jobset.x-k8s.io/v1alpha2",
            "kind": "JobSet",
            "metadata": {"name": "train"},
            "spec": {"replicatedJobs": [
                {"name": "leader", "replicas": 1, "template": {"spec": {"template": {"spec": {
                    "restartPolicy": "Never",
                    "containers": [{"name": "m", "image": "i", "resources": {"requests": {"cpu": "1"}}}]}}}}},
                {"name": "workers", "replicas": 2, "template": {"spec": {"parallelism": 4, "template": {"spec": {
                    "restartPolicy": "Never",
                    "containers": [{"name": "m", "image": "i", "resources": {"requests": {"nvidia.com/gpu": "1"}}}]}}}}}
            ]}
        })
    }

    #[test]
    fn a_jobset_is_suspended_bounded_and_counted_per_replicated_job() {
        let n = normalize(jobset(), &caller(), &queue(), &Config::default()).unwrap();
        let sets: Vec<(&str, u32)> = n
            .pod_sets
            .iter()
            .map(|p| (p.name.as_str(), p.count))
            .collect();
        assert_eq!(sets, vec![("leader", 1), ("workers", 8)]);
        assert_eq!(n.total_requests()["nvidia.com/gpu"].to_string(), "8");
        assert_eq!(n.object.pointer("/spec/suspend"), Some(&json!(true)));
        assert_eq!(
            n.object.pointer("/spec/ttlSecondsAfterFinished"),
            Some(&json!(3600))
        );
        assert_eq!(
            n.object
                .pointer("/spec/replicatedJobs/1/template/spec/activeDeadlineSeconds"),
            Some(&json!(86400))
        );
        assert_eq!(
            n.object.pointer("/spec/replicatedJobs/1/template/spec/template/metadata/labels/crucible.dev~1workload"),
            Some(&json!("train"))
        );
        let mut escaped = jobset();
        escaped["spec"]["managedBy"] = json!("other-controller");
        assert!(normalize(escaped, &caller(), &queue(), &Config::default()).is_err());
        let mut privileged = jobset();
        privileged["spec"]["replicatedJobs"][0]["template"]["spec"]["template"]["spec"]["hostPID"] =
            json!(true);
        assert!(normalize(privileged, &caller(), &queue(), &Config::default()).is_err());
    }

    fn pytorchjob() -> Value {
        let pod = json!({"spec": {"containers": [{"name": "pytorch", "image": "i",
            "resources": {"limits": {"nvidia.com/gpu": "2"}}}]}});
        json!({
            "apiVersion": "kubeflow.org/v1",
            "kind": "PyTorchJob",
            "metadata": {"name": "ddp"},
            "spec": {"pytorchReplicaSpecs": {
                "Master": {"replicas": 1, "restartPolicy": "OnFailure", "template": pod},
                "Worker": {"replicas": 3, "restartPolicy": "OnFailure", "template": pod}
            }}
        })
    }

    #[test]
    fn a_pytorchjob_is_suspended_and_bounded_through_its_run_policy() {
        let n = normalize(pytorchjob(), &caller(), &queue(), &Config::default()).unwrap();
        let sets: Vec<(&str, u32)> = n
            .pod_sets
            .iter()
            .map(|p| (p.name.as_str(), p.count))
            .collect();
        assert_eq!(sets, vec![("master", 1), ("worker", 3)]);
        assert_eq!(n.total_requests()["nvidia.com/gpu"].to_string(), "8");
        assert_eq!(
            n.object.pointer("/spec/runPolicy/suspend"),
            Some(&json!(true))
        );
        assert_eq!(
            n.object.pointer("/spec/runPolicy/activeDeadlineSeconds"),
            Some(&json!(86400))
        );
        assert_eq!(
            n.object.pointer("/spec/runPolicy/ttlSecondsAfterFinished"),
            Some(&json!(3600))
        );
        assert!(WorkloadKind::PyTorchJob.is_batch() && WorkloadKind::JobSet.is_batch());
        let mut volcano = pytorchjob();
        volcano["spec"]["runPolicy"] = json!({"schedulingPolicy": {"queue": "other"}});
        assert!(
            normalize(volcano, &caller(), &queue(), &Config::default())
                .unwrap_err()
                .to_string()
                .contains("schedulingPolicy")
        );
        let mut chief = pytorchjob();
        chief["spec"]["pytorchReplicaSpecs"]["Chief"] =
            chief["spec"]["pytorchReplicaSpecs"]["Master"].clone();
        assert!(normalize(chief, &caller(), &queue(), &Config::default()).is_err());
    }

    #[test]
    fn a_live_objects_pod_sets_match_what_its_plan_counted() {
        let n = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        let mut live = n.object.clone();
        live["status"] = json!({"active": 2});
        let sets = pod_sets_of(WorkloadKind::Job, &live).unwrap();
        assert_eq!(sets.len(), n.pod_sets.len());
        assert_eq!(sets[0].count, 2);
        assert_eq!(sets[0].per_pod, n.pod_sets[0].per_pod);
        assert!(matches!(
            pod_sets_of(WorkloadKind::Job, &json!({"spec": {}})),
            Err(ManifestError::NoTemplate { .. })
        ));
    }

    #[test]
    fn a_job_is_pinned_to_the_callers_namespace_queue_and_run() {
        let n = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        let o = &n.object;
        assert_eq!(o.pointer("/metadata/namespace"), Some(&json!("team-a")));
        assert_eq!(
            o.pointer("/metadata/labels/kueue.x-k8s.io~1queue-name"),
            Some(&json!("gpu"))
        );
        assert_eq!(
            o.pointer("/metadata/labels/crucible.dev~1run-id"),
            Some(&json!("run-7"))
        );
        assert_eq!(o.pointer("/spec/suspend"), Some(&json!(true)));
        assert_eq!(
            o.pointer("/spec/template/metadata/labels/crucible.dev~1workload"),
            Some(&json!("train"))
        );
        assert_eq!(
            o.pointer("/spec/template/spec/automountServiceAccountToken"),
            Some(&json!(false))
        );
    }

    #[test]
    fn batch_workloads_get_a_default_deadline_and_ttl_unless_they_set_their_own() {
        let n = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(
            n.object.pointer("/spec/activeDeadlineSeconds"),
            Some(&json!(
                Lifetimes::default().active_deadline_seconds.unwrap()
            ))
        );
        assert_eq!(
            n.object.pointer("/spec/ttlSecondsAfterFinished"),
            Some(&json!(
                Lifetimes::default().ttl_seconds_after_finished.unwrap()
            ))
        );
        assert_eq!(
            n.retention_seconds(),
            Some(Lifetimes::default().ttl_seconds_after_finished.unwrap())
        );

        let mut own = job();
        own["spec"]["activeDeadlineSeconds"] = json!(600);
        own["spec"]["ttlSecondsAfterFinished"] = json!(0);
        let n = normalize(own, &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(
            n.object.pointer("/spec/activeDeadlineSeconds"),
            Some(&json!(600))
        );
        assert_eq!(
            n.object.pointer("/spec/ttlSecondsAfterFinished"),
            Some(&json!(0))
        );
        assert_eq!(n.retention_seconds(), Some(0));

        let ray = |shutdown: Option<bool>| {
            let mut m = json!({
                "apiVersion": "ray.io/v1",
                "kind": "RayJob",
                "metadata": {"name": "r"},
                "spec": {"rayClusterSpec": {
                    "headGroupSpec": {"template": {"spec": {"containers": [{"name": "h"}]}}}
                }}
            });
            if let Some(shutdown) = shutdown {
                m["spec"]["shutdownAfterJobFinishes"] = json!(shutdown);
            }
            normalize(m, &caller(), &queue(), &Config::default())
                .unwrap()
                .object
        };
        for kept_cluster in [ray(None), ray(Some(false))] {
            assert_eq!(
                kept_cluster.pointer("/spec/activeDeadlineSeconds"),
                Some(&json!(
                    Lifetimes::default().active_deadline_seconds.unwrap()
                ))
            );
            assert_eq!(kept_cluster.pointer("/spec/ttlSecondsAfterFinished"), None);
        }
        assert_eq!(
            ray(Some(true)).pointer("/spec/ttlSecondsAfterFinished"),
            Some(&json!(
                Lifetimes::default().ttl_seconds_after_finished.unwrap()
            ))
        );
    }

    #[test]
    fn serving_workloads_get_no_lifetime_defaults() {
        let deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "d"},
            "spec": {"replicas": 1, "template": {"spec": {"containers": [{"name": "c"}]}}}
        });
        let n = normalize(deployment, &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(n.object.pointer("/spec/activeDeadlineSeconds"), None);
        assert_eq!(n.object.pointer("/spec/ttlSecondsAfterFinished"), None);
    }

    fn deployment() -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "serve"},
            "spec": {"replicas": 1, "template": {"spec": {"containers": [{"name": "c"}]}}}
        })
    }

    #[test]
    fn an_exposed_workload_gets_a_service_of_its_name_selecting_its_pods() {
        let plain = normalize(deployment(), &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(plain.service("team-a", "crucible.dev/workload", None), None);
        let unexposed = plain.plan_hash.clone();
        assert_eq!(plain.exposing(&[]).unwrap().plan_hash, unexposed);

        let n = normalize(deployment(), &caller(), &queue(), &Config::default())
            .unwrap()
            .exposing(&[8000, 9090])
            .unwrap();
        assert_ne!(n.plan_hash, unexposed, "the ports are part of the plan");
        let reordered = normalize(deployment(), &caller(), &queue(), &Config::default())
            .unwrap()
            .exposing(&[9090, 8000])
            .unwrap();
        assert_eq!(n.plan_hash, reordered.plan_hash);
        let service = n
            .service("team-a", "crucible.dev/workload", Some("uid-1"))
            .unwrap();
        assert_eq!(
            service["metadata"],
            json!({
                "name": "serve",
                "namespace": "team-a",
                "labels": n.object["metadata"]["labels"],
                "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "Deployment", "name": "serve", "uid": "uid-1"
                }],
            })
        );
        assert_eq!(
            service["spec"],
            json!({
                "type": "ClusterIP",
                "selector": {"crucible.dev/workload": "serve"},
                "ports": [
                    {"name": "port-8000", "port": 8000, "targetPort": 8000, "protocol": "TCP"},
                    {"name": "port-9090", "port": 9090, "targetPort": 9090, "protocol": "TCP"},
                ],
            })
        );
        assert_eq!(
            n.object["spec"]["template"]["metadata"]["labels"]["crucible.dev/workload"], "serve",
            "the selector matches the label the server stamps on the pods"
        );
        assert!(
            n.service("team-a", "crucible.dev/workload", None).unwrap()["metadata"]
                .get("ownerReferences")
                .is_none(),
            "a dry run names no owner"
        );
    }

    #[test]
    fn a_leader_worker_sets_service_selects_its_leaders() {
        let lws = json!({
            "apiVersion": "leaderworkerset.x-k8s.io/v1",
            "kind": "LeaderWorkerSet",
            "metadata": {"name": "vllm"},
            "spec": {"replicas": 1, "leaderWorkerTemplate": {"size": 2, "workerTemplate": {
                "spec": {"containers": [{"name": "c"}]}
            }}}
        });
        let n = normalize(lws, &caller(), &queue(), &Config::default())
            .unwrap()
            .exposing(&[8000])
            .unwrap();
        assert_eq!(
            n.service("team-a", "crucible.dev/workload", None).unwrap()["spec"]["selector"],
            json!({
                "crucible.dev/workload": "vllm",
                "leaderworkerset.sigs.k8s.io/worker-index": "0",
            })
        );
    }

    #[test]
    fn an_exposed_job_gets_a_service_it_owns_selecting_its_pods() {
        let n = normalize(job(), &caller(), &queue(), &Config::default())
            .unwrap()
            .exposing(&[8000])
            .unwrap();
        let service = n
            .service("team-a", "crucible.dev/workload", Some("uid-1"))
            .unwrap();
        assert_eq!(
            service["metadata"]["ownerReferences"],
            json!([{"apiVersion": "batch/v1", "kind": "Job", "name": n.name, "uid": "uid-1"}])
        );
        assert_eq!(
            service["spec"]["selector"],
            json!({"crucible.dev/workload": n.name})
        );
        assert_eq!(
            n.object["spec"]["template"]["metadata"]["labels"]["crucible.dev/workload"],
            json!(n.name)
        );
    }

    #[test]
    fn kinds_with_their_own_services_do_not_expose() {
        let ray = json!({
            "apiVersion": "ray.io/v1",
            "kind": "RayJob",
            "metadata": {"name": "tune"},
            "spec": {"entrypoint": "python t.py", "rayClusterSpec": {"headGroupSpec": {
                "template": {"spec": {"containers": [{"name": "head"}]}}
            }}}
        });
        for (manifest, kind) in [
            (jobset(), "JobSet"),
            (pytorchjob(), "PyTorchJob"),
            (ray, "RayJob"),
        ] {
            let refused = normalize(manifest, &caller(), &queue(), &Config::default())
                .unwrap()
                .exposing(&[8000]);
            assert_eq!(
                refused.unwrap_err().to_string(),
                format!(
                    "expose takes a Job, Deployment, StatefulSet or LeaderWorkerSet; a {kind} makes its own Services"
                )
            );
        }
        for kind in WorkloadKind::ALL {
            assert_eq!(
                kind.takes_service(),
                !matches!(
                    kind,
                    WorkloadKind::RayJob
                        | WorkloadKind::JobSet
                        | WorkloadKind::PyTorchJob
                        | WorkloadKind::LLMInferenceService
                ),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn only_a_few_distinct_ports_are_exposed() {
        for bad in [vec![0], vec![8000, 8000], (1..=9).collect::<Vec<u16>>()] {
            let refused = normalize(deployment(), &caller(), &queue(), &Config::default())
                .unwrap()
                .exposing(&bad);
            assert!(
                matches!(&refused, Err(ManifestError::ExposePorts { got }) if got == &bad),
                "{bad:?}"
            );
        }
        normalize(deployment(), &caller(), &queue(), &Config::default())
            .unwrap()
            .exposing(&(1..=8).collect::<Vec<u16>>())
            .unwrap();
    }

    #[test]
    fn job_requests_multiply_by_parallelism_and_limits_fill_missing_requests() {
        let n = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        let total = n.total_requests();
        assert_eq!(total["cpu"], ParsedQuantity::try_from("1").unwrap());
        assert_eq!(total["memory"], ParsedQuantity::try_from("2Gi").unwrap());
        assert_eq!(
            total["nvidia.com/gpu"],
            ParsedQuantity::try_from("2").unwrap()
        );
    }

    #[test]
    fn the_plan_hash_ignores_key_order_but_tracks_content() {
        let a = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        let reordered: Value = serde_json::from_str(
            r#"{"spec":{"template":{"spec":{"containers":[{"resources":{"limits":{"nvidia.com/gpu":"1"},"requests":{"memory":"1Gi","cpu":"500m"}},"image":"ubi9","name":"main"}],"restartPolicy":"Never"}},"parallelism":2},"metadata":{"name":"train"},"kind":"Job","apiVersion":"batch/v1"}"#,
        )
        .unwrap();
        let b = normalize(reordered, &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(a.plan_hash, b.plan_hash);
        let mut changed = job();
        changed["spec"]["parallelism"] = json!(3);
        let c = normalize(changed, &caller(), &queue(), &Config::default()).unwrap();
        assert_ne!(a.plan_hash, c.plan_hash);
        let other_queue = normalize(
            job(),
            &caller(),
            &QueueName::parse("cpu").unwrap(),
            &Config::default(),
        )
        .unwrap();
        assert_ne!(a.plan_hash, other_queue.plan_hash);
    }

    #[test]
    fn kinds_outside_the_allowlist_are_refused() {
        let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"}});
        assert!(matches!(
            normalize(pod, &caller(), &queue(), &Config::default()),
            Err(ManifestError::Kind { .. })
        ));
        let old_job = json!({"apiVersion": "batch/v2", "kind": "Job", "metadata": {"name": "j"}});
        assert!(matches!(
            normalize(old_job, &caller(), &queue(), &Config::default()),
            Err(ManifestError::Kind { .. })
        ));
    }

    #[test]
    fn another_namespace_or_a_conflicting_queue_label_is_refused() {
        let mut m = job();
        m["metadata"]["namespace"] = json!("team-b");
        assert!(matches!(
            normalize(m, &caller(), &queue(), &Config::default()),
            Err(ManifestError::Namespace { .. })
        ));
        let mut m = job();
        m["metadata"]["labels"] = json!({"kueue.x-k8s.io/queue-name": "other"});
        assert!(matches!(
            normalize(m, &caller(), &queue(), &Config::default()),
            Err(ManifestError::LabelConflict { .. })
        ));
        let mut m = job();
        m["metadata"]["labels"] = json!({"crucible.dev/run-id": "someone-else"});
        assert!(matches!(
            normalize(m, &caller(), &queue(), &Config::default()),
            Err(ManifestError::LabelConflict { .. })
        ));
    }

    #[test]
    fn privileged_or_host_level_pod_specs_are_refused_with_the_offending_path() {
        let cases: Vec<(&str, Value)> = vec![
            ("serviceAccountName", json!({"serviceAccountName": "admin"})),
            (
                "automountServiceAccountToken",
                json!({"automountServiceAccountToken": true}),
            ),
            ("hostNetwork", json!({"hostNetwork": true})),
            ("hostPID", json!({"hostPID": true})),
            ("nodeName", json!({"nodeName": "a100-01"})),
            (
                "hostPath",
                json!({"volumes": [{"name": "h", "hostPath": {"path": "/"}}]}),
            ),
        ];
        for (needle, patch) in cases {
            let mut m = job();
            for (k, v) in patch.as_object().unwrap() {
                m["spec"]["template"]["spec"][k] = v.clone();
            }
            let err = normalize(m, &caller(), &queue(), &Config::default()).unwrap_err();
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        }
        for (needle, sc) in [
            ("privileged", json!({"privileged": true})),
            (
                "allowPrivilegeEscalation",
                json!({"allowPrivilegeEscalation": true}),
            ),
            (
                "capabilities/add",
                json!({"capabilities": {"add": ["SYS_ADMIN"]}}),
            ),
        ] {
            let mut m = job();
            m["spec"]["template"]["spec"]["containers"][0]["securityContext"] = sc;
            let err = normalize(m, &caller(), &queue(), &Config::default()).unwrap_err();
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        }
    }

    #[test]
    fn metadata_that_would_hijack_ownership_is_refused() {
        for (field, v) in [
            ("ownerReferences", json!([{"kind": "X"}])),
            ("finalizers", json!(["x"])),
        ] {
            let mut m = job();
            m["metadata"][field] = v;
            assert_eq!(
                normalize(m, &caller(), &queue(), &Config::default()).unwrap_err(),
                ManifestError::Metadata(field)
            );
        }
        let mut m = job();
        m["metadata"] = json!({"generateName": "x-"});
        assert_eq!(
            normalize(m, &caller(), &queue(), &Config::default()).unwrap_err(),
            ManifestError::GenerateName
        );
    }

    #[test]
    fn a_rayjob_counts_head_and_every_worker_host() {
        let ray = json!({
            "apiVersion": "ray.io/v1",
            "kind": "RayJob",
            "metadata": {"name": "r"},
            "spec": {"rayClusterSpec": {
                "headGroupSpec": {"template": {"spec": {"containers": [{"name": "h", "resources": {"requests": {"cpu": "1"}}}]}}},
                "workerGroupSpecs": [{
                    "groupName": "gpu", "replicas": 2, "numOfHosts": 2,
                    "template": {"spec": {"containers": [{"name": "w", "resources": {"limits": {"nvidia.com/gpu": "8"}}}]}}
                }]
            }}
        });
        let n = normalize(ray, &caller(), &queue(), &Config::default()).unwrap();
        let names: Vec<_> = n
            .pod_sets
            .iter()
            .map(|p| (p.name.as_str(), p.count))
            .collect();
        assert_eq!(names, vec![("head", 1), ("gpu", 4)]);
        assert_eq!(
            n.total_requests()["nvidia.com/gpu"],
            ParsedQuantity::try_from("32").unwrap()
        );
        assert!(n.object.pointer("/spec/suspend").is_none());
    }

    #[test]
    fn a_leaderworkerset_splits_leader_and_workers_by_size() {
        let lws = json!({
            "apiVersion": "leaderworkerset.x-k8s.io/v1",
            "kind": "LeaderWorkerSet",
            "metadata": {"name": "l"},
            "spec": {"replicas": 2, "leaderWorkerTemplate": {
                "size": 4,
                "leaderTemplate": {"spec": {"containers": [{"name": "l"}]}},
                "workerTemplate": {"spec": {"containers": [{"name": "w", "resources": {"limits": {"nvidia.com/gpu": "8"}}}]}}
            }}
        });
        let n = normalize(lws, &caller(), &queue(), &Config::default()).unwrap();
        let names: Vec<_> = n
            .pod_sets
            .iter()
            .map(|p| (p.name.as_str(), p.count))
            .collect();
        assert_eq!(names, vec![("leader", 2), ("worker", 6)]);
    }

    #[test]
    fn init_containers_raise_but_do_not_add_to_requests() {
        let mut m = job();
        m["spec"]["parallelism"] = json!(1);
        m["spec"]["template"]["spec"]["initContainers"] =
            json!([{"name": "i", "resources": {"requests": {"cpu": "2", "memory": "1Mi"}}}]);
        let total = normalize(m, &caller(), &queue(), &Config::default())
            .unwrap()
            .total_requests();
        assert_eq!(total["cpu"], ParsedQuantity::try_from("2").unwrap());
        assert_eq!(total["memory"], ParsedQuantity::try_from("1Gi").unwrap());
    }

    #[test]
    fn sidecars_add_to_requests_and_to_the_init_containers_started_after_them() {
        let total = |init_cpu: &str| {
            let mut m = job();
            m["spec"]["parallelism"] = json!(1);
            m["spec"]["template"]["spec"]["initContainers"] = json!([
                {"name": "s1", "restartPolicy": "Always", "resources": {"requests": {"cpu": "1", "memory": "32Mi"}}},
                {"name": "i", "resources": {"requests": {"cpu": init_cpu}}},
                {"name": "s2", "restartPolicy": "Always", "resources": {"limits": {"cpu": "1"}}},
            ]);
            normalize(m, &caller(), &queue(), &Config::default())
                .unwrap()
                .total_requests()
        };
        let q = |s: &str| ParsedQuantity::try_from(s).unwrap();
        assert_eq!(total("1")["cpu"], q("2500m"));
        assert_eq!(total("1")["memory"], q("1056Mi"));
        assert_eq!(total("4")["cpu"], q("5"));
    }

    #[test]
    fn unparseable_quantities_are_refused_with_their_path() {
        let mut m = job();
        m["spec"]["template"]["spec"]["containers"][0]["resources"]["requests"]["cpu"] =
            json!("lots");
        let err = normalize(m, &caller(), &queue(), &Config::default()).unwrap_err();
        assert!(
            err.to_string()
                .contains("containers/0/resources/requests/cpu"),
            "{err}"
        );
    }

    #[test]
    fn a_deployment_counts_replicas_and_is_admitted_per_pod() {
        let d = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "svc"},
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "svc"}},
                "template": {"metadata": {"labels": {"app": "svc"}}, "spec": {"containers": [
                    {"name": "s", "resources": {"requests": {"cpu": "250m"}}}
                ]}}
            }
        });
        let n = normalize(d, &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(n.kind.admission(), Admission::PerPod);
        assert_eq!(
            n.total_requests()["cpu"],
            ParsedQuantity::try_from("750m").unwrap()
        );
        assert!(n.object.pointer("/spec/suspend").is_none());
        assert_eq!(
            n.object.pointer("/spec/template/metadata/labels/app"),
            Some(&json!("svc")),
            "selector labels survive"
        );
        assert_eq!(
            n.object
                .pointer("/spec/template/metadata/labels/crucible.dev~1workload"),
            Some(&json!("svc"))
        );
    }

    #[test]
    fn a_statefulset_is_one_all_or_nothing_group_defaulting_to_one_replica() {
        let s = json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": {"name": "db"},
            "spec": {"template": {"spec": {"containers": [{"name": "d", "resources": {"requests": {"memory": "1Gi"}}}]}}}
        });
        let n = normalize(s, &caller(), &queue(), &Config::default()).unwrap();
        assert_eq!(n.kind.admission(), Admission::AllOrNothing);
        assert_eq!(n.pod_sets[0].count, 1);
        assert!(n.kind.is_scalable());
    }

    #[test]
    fn a_job_without_a_pod_template_is_refused() {
        let m =
            json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "j"}, "spec": {}});
        assert!(matches!(
            normalize(m, &caller(), &queue(), &Config::default()),
            Err(ManifestError::NoTemplate { .. })
        ));
    }

    #[test]
    fn a_delegated_callers_launcher_is_stamped_and_cannot_be_overridden() {
        let delegated = caller();
        let n = normalize(job(), &delegated, &queue(), &Config::default()).unwrap();
        assert_eq!(
            n.object
                .pointer("/metadata/labels/crucible.dev~1launched-by"),
            Some(&json!("alice"))
        );
        let mut forged = job();
        forged["metadata"]["labels"] = json!({"crucible.dev/launched-by": "someone-else"});
        assert!(matches!(
            normalize(forged, &delegated, &queue(), &Config::default()),
            Err(ManifestError::LabelConflict { key, .. }) if key == "crucible.dev/launched-by"
        ));
    }

    #[test]
    fn the_launcher_is_part_of_the_plan_hash() {
        let mut delegated = caller();
        delegated.launched_by = Launcher::parse("bob").unwrap();
        let a = normalize(job(), &caller(), &queue(), &Config::default()).unwrap();
        let b = normalize(job(), &delegated, &queue(), &Config::default()).unwrap();
        assert_ne!(a.plan_hash, b.plan_hash);
    }

    fn refused_with(m: Value, needle: &str) {
        let err = normalize(m, &caller(), &queue(), &Config::default()).unwrap_err();
        assert!(err.to_string().contains(needle), "{needle}: {err}");
    }

    #[test]
    fn pod_fields_outside_the_allowlist_are_refused_with_their_path() {
        let pod: Vec<(&str, Value)> = vec![
            (
                "serviceAccountToken",
                json!({"volumes": [{"name": "t", "projected": {"sources": [{"serviceAccountToken": {"path": "t"}}]}}]}),
            ),
            (
                "nfs",
                json!({"volumes": [{"name": "n", "nfs": {"server": "s", "path": "/"}}]}),
            ),
            (
                "csi",
                json!({"volumes": [{"name": "c", "csi": {"driver": "d"}}]}),
            ),
            (
                "secret",
                json!({"volumes": [{"name": "s", "secret": {"secretName": "x"}}]}),
            ),
            ("runAsUser", json!({"securityContext": {"runAsUser": 0}})),
            (
                "runAsNonRoot",
                json!({"securityContext": {"runAsNonRoot": false}}),
            ),
            (
                "seccompProfile",
                json!({"securityContext": {"seccompProfile": {"type": "Unconfined"}}}),
            ),
            (
                "seLinuxOptions",
                json!({"securityContext": {"seLinuxOptions": {"type": "spc_t"}}}),
            ),
            (
                "sysctls",
                json!({"securityContext": {"sysctls": [{"name": "kernel.x", "value": "1"}]}}),
            ),
            ("hostUsers", json!({"hostUsers": false})),
            ("runtimeClassName", json!({"runtimeClassName": "kata"})),
            (
                "tolerations",
                json!({"tolerations": [{"operator": "Exists"}]}),
            ),
            (
                "priorityClassName",
                json!({"priorityClassName": "system-node-critical"}),
            ),
            (
                "resourceClaims",
                json!({"resourceClaims": [{"name": "gpu"}]}),
            ),
            (
                "schedulingGates",
                json!({"schedulingGates": [{"name": "g"}]}),
            ),
            (
                "ephemeralContainers",
                json!({"ephemeralContainers": [{"name": "e"}]}),
            ),
            ("dnsPolicy", json!({"dnsPolicy": "ClusterFirstWithHostNet"})),
        ];
        for (needle, patch) in pod {
            let mut m = job();
            for (k, v) in patch.as_object().unwrap() {
                m["spec"]["template"]["spec"][k] = v.clone();
            }
            refused_with(m, needle);
        }
        let container: Vec<(&str, Value)> = vec![
            (
                "hostPort",
                json!({"ports": [{"containerPort": 80, "hostPort": 80}]}),
            ),
            (
                "secretKeyRef",
                json!({"env": [{"name": "T", "valueFrom": {"secretKeyRef": {"name": "s", "key": "k"}}}]}),
            ),
            (
                "secretRef",
                json!({"envFrom": [{"secretRef": {"name": "s"}}]}),
            ),
            (
                "claims",
                json!({"resources": {"claims": [{"name": "gpu"}]}}),
            ),
            (
                "volumeDevices",
                json!({"volumeDevices": [{"name": "d", "devicePath": "/dev/x"}]}),
            ),
            (
                "mountPropagation",
                json!({"volumeMounts": [{"name": "v", "mountPath": "/m", "mountPropagation": "Bidirectional"}]}),
            ),
            (
                "procMount",
                json!({"securityContext": {"procMount": "Unmasked"}}),
            ),
            (
                "windowsOptions",
                json!({"securityContext": {"windowsOptions": {"hostProcess": true}}}),
            ),
            (
                "host",
                json!({"livenessProbe": {"httpGet": {"host": "169.254.169.254", "path": "/", "port": 80}}}),
            ),
            (
                "host",
                json!({"lifecycle": {"preStop": {"tcpSocket": {"host": "10.0.0.1", "port": 22}}}}),
            ),
        ];
        for (needle, patch) in container {
            let mut m = job();
            for (k, v) in patch.as_object().unwrap() {
                m["spec"]["template"]["spec"]["containers"][0][k] = v.clone();
            }
            refused_with(m, needle);
        }
    }

    #[test]
    fn a_hardened_pod_spec_is_accepted() {
        let mut m = job();
        m["spec"]["template"]["spec"]["securityContext"] = json!({
            "runAsNonRoot": true, "runAsUser": 1001, "fsGroup": 1001,
            "seccompProfile": {"type": "RuntimeDefault"}
        });
        m["spec"]["template"]["spec"]["volumes"] = json!([
            {"name": "scratch", "emptyDir": {}},
            {"name": "cfg", "configMap": {"name": "settings"}},
            {"name": "info", "projected": {"sources": [{"downwardAPI": {"items": [{"path": "labels", "fieldRef": {"fieldPath": "metadata.labels"}}]}}]}}
        ]);
        let c = &mut m["spec"]["template"]["spec"]["containers"][0];
        c["securityContext"] = json!({
            "allowPrivilegeEscalation": false, "readOnlyRootFilesystem": true,
            "capabilities": {"drop": ["ALL"]}
        });
        c["env"] = json!([
            {"name": "POD", "valueFrom": {"fieldRef": {"fieldPath": "metadata.name"}}},
            {"name": "MODE", "valueFrom": {"configMapKeyRef": {"name": "settings", "key": "mode"}}}
        ]);
        c["ports"] = json!([{"containerPort": 8080, "name": "http"}]);
        c["readinessProbe"] = json!({"httpGet": {"path": "/healthz", "port": 8080}});
        c["volumeMounts"] = json!([{"name": "scratch", "mountPath": "/tmp"}]);
        assert!(normalize(m, &caller(), &queue(), &Config::default()).is_ok());
    }

    #[test]
    fn reserved_labels_and_annotations_are_refused_on_the_object_and_its_templates() {
        let cases: Vec<(&str, &str, Value)> = vec![
            (
                "/metadata/labels",
                "kueue.x-k8s.io/priority-class",
                json!("high"),
            ),
            ("/metadata/labels", "crucible.dev/workload", json!("x")),
            (
                "/metadata/annotations",
                "crucible.dev/task-completed",
                json!("done"),
            ),
            (
                "/metadata/annotations",
                "crucible.dev/plan-hash",
                json!("abc"),
            ),
            (
                "/metadata/annotations",
                "kueue.x-k8s.io/podset-required-topology",
                json!("rack"),
            ),
            (
                "/spec/template/metadata/labels",
                "kueue.x-k8s.io/queue-name",
                json!("gpu"),
            ),
            (
                "/spec/template/metadata/labels",
                "kueue.x-k8s.io/pod-group-name",
                json!("g"),
            ),
            (
                "/spec/template/metadata/annotations",
                "openshell.ai/sandbox-id",
                json!("s"),
            ),
            (
                "/spec/template/metadata/labels",
                "workload.spiffe.io/x",
                json!("y"),
            ),
            (
                "/spec/template/metadata/labels",
                "evil.crucible.dev/run-id",
                json!("run-7"),
            ),
        ];
        for (at, key, value) in cases {
            let mut m = job();
            m["spec"]["template"]["metadata"] = json!({});
            let (parent, field) = at.rsplit_once('/').unwrap();
            m.pointer_mut(parent).unwrap()[field] = json!({ key: value });
            refused_with(m, key);
        }
        let mut ok = job();
        ok["metadata"]["labels"] = json!({"app.kubernetes.io/name": "train", "team": "a"});
        ok["spec"]["template"]["metadata"] = json!({"annotations": {"example.com/note": "x"}});
        assert!(normalize(ok, &caller(), &queue(), &Config::default()).is_ok());
    }

    #[test]
    fn rayjob_paths_outside_its_pod_templates_cannot_escape_admission() {
        let ray = || {
            json!({
                "apiVersion": "ray.io/v1",
                "kind": "RayJob",
                "metadata": {"name": "r"},
                "spec": {"rayClusterSpec": {
                    "headGroupSpec": {"template": {"spec": {"containers": [{"name": "h"}]}}}
                }}
            })
        };
        let mut m = ray();
        m["spec"]["clusterSelector"] = json!({"ray.io/cluster": "someone-elses"});
        refused_with(m, "clusterSelector");
        let mut m = ray();
        m["spec"]["rayClusterSpec"]["autoscalerOptions"] =
            json!({"securityContext": {"privileged": true}});
        refused_with(m, "autoscalerOptions");
        let mut m = ray();
        m["spec"]["rayClusterSpec"]["enableInTreeAutoscaling"] = json!(true);
        refused_with(m, "enableInTreeAutoscaling");
        let mut m = ray();
        m["spec"]["rayClusterSpec"]["headGroupSpec"]["serviceType"] = json!("LoadBalancer");
        refused_with(m, "serviceType");
        let mut m = ray();
        m["spec"]["submitterPodTemplate"] =
            json!({"spec": {"containers": [{"name": "s"}], "hostNetwork": true}});
        refused_with(m, "hostNetwork");
        assert!(normalize(ray(), &caller(), &queue(), &Config::default()).is_ok());
    }

    fn statefulset() -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": {"name": "db"},
            "spec": {
                "selector": {"matchLabels": {"app": "db"}},
                "template": {"metadata": {"labels": {"app": "db"}}, "spec": {"containers": [{"name": "d"}]}},
                "volumeClaimTemplates": [{
                    "metadata": {"name": "data"},
                    "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}
                }]
            }
        })
    }

    #[test]
    fn object_fields_outside_each_kinds_allowlist_are_refused() {
        let mut m = job();
        m["spec"]["managedBy"] = json!("kueue.x-k8s.io/multikueue");
        refused_with(m, "managedBy");
        let mut m = job();
        m["spec"]["manualSelector"] = json!(true);
        refused_with(m, "manualSelector");
        let mut m = job();
        m["extra"] = json!({});
        refused_with(m, "/extra");
        for (needle, field, value) in [
            ("storageClassName", "storageClassName", json!("fast-local")),
            (
                "dataSource",
                "dataSource",
                json!({"kind": "PersistentVolumeClaim", "name": "victim"}),
            ),
            (
                "dataSourceRef",
                "dataSourceRef",
                json!({"kind": "PersistentVolumeClaim", "name": "victim"}),
            ),
            ("volumeName", "volumeName", json!("pv-victim")),
            ("selector", "selector", json!({"matchLabels": {"app": "x"}})),
        ] {
            let mut m = statefulset();
            m["spec"]["volumeClaimTemplates"][0]["spec"][field] = value;
            refused_with(m, needle);
        }
        let mut m = statefulset();
        m["spec"]["volumeClaimTemplates"][0]["metadata"]["labels"] =
            json!({"crucible.dev/run-id": "other"});
        refused_with(m, "crucible.dev/run-id");
        let lws = json!({
            "apiVersion": "leaderworkerset.x-k8s.io/v1",
            "kind": "LeaderWorkerSet",
            "metadata": {"name": "l"},
            "spec": {"leaderWorkerTemplate": {
                "workerTemplate": {"spec": {"containers": [{"name": "w"}]}},
                "volumeClaimTemplates": [{"metadata": {"name": "c"}, "spec": {"dataSource": {"kind": "VolumeSnapshot", "name": "s"}}}]
            }}
        });
        refused_with(lws, "dataSource");
        let ray = |patch: Value| {
            let mut m = json!({
                "apiVersion": "ray.io/v1",
                "kind": "RayJob",
                "metadata": {"name": "r"},
                "spec": {"rayClusterSpec": {"headGroupSpec": {"template": {"spec": {"containers": [{"name": "h"}]}}}}}
            });
            for (ptr, v) in patch.as_object().unwrap() {
                let (parent, field) = ptr.rsplit_once('/').unwrap();
                m.pointer_mut(parent).unwrap()[field] = v.clone();
            }
            m
        };
        refused_with(ray(json!({"/spec/managedBy": "x"})), "managedBy");
        refused_with(
            ray(
                json!({"/spec/rayClusterSpec/headGroupSpec/headService": {"spec": {"type": "NodePort"}}}),
            ),
            "headService",
        );
        refused_with(
            ray(json!({"/spec/rayClusterSpec/headGroupSpec/enableIngress": true})),
            "enableIngress",
        );
        refused_with(
            ray(json!({"/spec/rayClusterSpec/gcsFaultToleranceOptions": {"redisAddress": "r"}})),
            "gcsFaultToleranceOptions",
        );
    }

    #[test]
    fn pod_volumes_cannot_mount_or_clone_existing_claims() {
        let mut m = job();
        m["spec"]["template"]["spec"]["volumes"] =
            json!([{"name": "v", "persistentVolumeClaim": {"claimName": "another-runs-data"}}]);
        refused_with(m, "persistentVolumeClaim");
        let mut m = job();
        m["spec"]["template"]["spec"]["volumes"] = json!([{"name": "v", "ephemeral": {"volumeClaimTemplate": {
            "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": "x", "resources": {"requests": {"storage": "1Gi"}}}
        }}}]);
        refused_with(m, "storageClassName");
        let mut m = job();
        m["spec"]["template"]["spec"]["volumes"] = json!([{"name": "v", "ephemeral": {"volumeClaimTemplate": {
            "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}
        }}}]);
        assert!(normalize(m, &caller(), &queue(), &Config::default()).is_ok());
    }

    #[test]
    fn a_claim_may_name_only_a_storage_class_the_server_offers() {
        let cfg = Config {
            storage_classes: ["gpu-local", "shared"].map(String::from).into(),
            ..Config::default()
        };
        let classed = |class: Value| {
            let mut m = statefulset();
            m["spec"]["volumeClaimTemplates"][0]["spec"]["storageClassName"] = class;
            m
        };
        let ephemeral = |class: &str| {
            let mut m = job();
            m["spec"]["template"]["spec"]["volumes"] = json!([{"name": "v", "ephemeral": {"volumeClaimTemplate": {
                "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": class, "resources": {"requests": {"storage": "1Gi"}}}
            }}}]);
            m
        };

        let n = normalize(classed(json!("gpu-local")), &caller(), &queue(), &cfg).unwrap();
        assert_eq!(
            n.object
                .pointer("/spec/volumeClaimTemplates/0/spec/storageClassName"),
            Some(&json!("gpu-local"))
        );
        assert!(normalize(ephemeral("shared"), &caller(), &queue(), &cfg).is_ok());
        assert!(normalize(statefulset(), &caller(), &queue(), &cfg).is_ok());

        let err =
            normalize(classed(json!("control-plane")), &caller(), &queue(), &cfg).unwrap_err();
        assert_eq!(
            err.to_string(),
            "/spec/volumeClaimTemplates/0/spec/storageClassName: storage class \"control-plane\" is not one this server offers; it offers gpu-local, shared. Without the field a claim takes the cluster's default class"
        );
        for refused in [
            ephemeral("control-plane"),
            ephemeral(""),
            classed(json!(null)),
            classed(json!(["gpu-local"])),
        ] {
            let err = normalize(refused, &caller(), &queue(), &cfg).unwrap_err();
            assert!(err.to_string().contains("storageClassName"), "{err}");
        }
        for (needle, field, value) in [
            ("volumeName", "volumeName", json!("pv-victim")),
            (
                "dataSource",
                "dataSource",
                json!({"kind": "PersistentVolumeClaim", "name": "victim"}),
            ),
        ] {
            let mut m = classed(json!("gpu-local"));
            m["spec"]["volumeClaimTemplates"][0]["spec"][field] = value;
            let err = normalize(m, &caller(), &queue(), &cfg).unwrap_err();
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        }

        let err = normalize(
            classed(json!("gpu-local")),
            &caller(),
            &queue(),
            &Config::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, ManifestError::NotAllowed { .. }),
            "with no classes offered the field itself is refused: {err}"
        );
    }

    #[test]
    fn deployment_and_statefulset_selectors_are_pinned_to_the_server_labels() {
        let n = normalize(statefulset(), &caller(), &queue(), &Config::default()).unwrap();
        let sel = n.object.pointer("/spec/selector/matchLabels").unwrap();
        assert_eq!(sel["app"], "db");
        assert_eq!(sel["crucible.dev/workload"], "db");
        assert_eq!(sel["crucible.dev/run-id"], "run-7");
        let mut m = statefulset();
        m["spec"]["selector"]["matchLabels"]["crucible.dev/run-id"] = json!("another-run");
        assert!(matches!(
            normalize(m, &caller(), &queue(), &Config::default()),
            Err(ManifestError::LabelConflict { .. })
        ));
        let mut m = statefulset();
        m["spec"]["selector"]["matchFields"] = json!([]);
        refused_with(m, "matchFields");
    }

    #[test]
    fn projected_secret_rejects_unknown_secret_name_field() {
        let cfg = Config {
            profile: crate::profile::Profile::tenant(),
            ..Default::default()
        };
        let mut m = job();
        m["spec"]["template"]["spec"]["volumes"] = json!([{
            "name": "v",
            "projected": {
                "sources": [{
                    "secret": {
                        "secretName": "allowed",
                        "name": "target"
                    }
                }]
            }
        }]);
        let err = normalize(m, &caller(), &queue(), &cfg).unwrap_err();
        assert!(err.to_string().contains("secretName"), "{err}");
    }

    #[test]
    fn volume_without_name_rejects_multiple_or_disallowed_sources() {
        let mut m = job();
        m["spec"]["template"]["spec"]["volumes"] = json!([{
            "emptyDir": {},
            "hostPath": {"path": "/"}
        }]);
        let err = normalize(m, &caller(), &queue(), &Config::default()).unwrap_err();
        assert!(err.to_string().contains("hostPath"), "{err}");
    }

    #[test]
    fn llm_inference_service_restricts_storage_initializer_and_strict_pvc_uri() {
        let base = || {
            json!({
                "apiVersion": "serving.kserve.io/v1alpha2",
                "kind": "LLMInferenceService",
                "metadata": {"name": "llm"},
                "spec": {
                    "model": {"uri": "hf://org/model"},
                    "template": {"containers": [{"name": "main", "image": "vllm:latest"}]}
                }
            })
        };
        let mut ok_si = base();
        ok_si["spec"]["storageInitializer"] = json!({"enabled": false});
        normalize(ok_si, &caller(), &queue(), &Config::default()).unwrap();

        let mut bad_si = base();
        bad_si["spec"]["storageInitializer"] = json!({"image": "attacker/init:latest"});
        refused_with(bad_si, "storageInitializer");

        let mut pvc_uri = base();
        pvc_uri["spec"]["model"]["uri"] = json!("pvc://other-claim/model");
        refused_with(pvc_uri.clone(), "pvc://");

        let tenant_cfg = Config {
            profile: crate::profile::Profile::tenant(),
            ..Default::default()
        };
        normalize(pvc_uri, &caller(), &queue(), &tenant_cfg).unwrap();
    }

    #[test]
    fn jobset_replicated_job_template_metadata_blocks_reserved_labels_and_finalizers() {
        let mut m = json!({
            "apiVersion": "jobset.x-k8s.io/v1alpha2",
            "kind": "JobSet",
            "metadata": {"name": "train"},
            "spec": {
                "replicatedJobs": [{
                    "name": "w",
                    "template": {
                        "metadata": {"labels": {"crucible.dev/run-id": "victim"}},
                        "spec": {"template": {"spec": {"containers": [{"name": "c", "image": "i"}]}}}
                    }
                }]
            }
        });
        refused_with(m.clone(), "crucible.dev/run-id");
        m["spec"]["replicatedJobs"][0]["template"]["metadata"] =
            json!({"finalizers": ["example.com/hold"]});
        refused_with(m, "finalizers");
    }

    #[test]
    fn pod_and_pvc_templates_reject_finalizers_and_owner_references() {
        let mut m = job();
        m["spec"]["template"]["metadata"] = json!({"finalizers": ["example.com/hold"]});
        refused_with(m, "finalizers");

        let mut s = statefulset();
        s["spec"]["volumeClaimTemplates"] = json!([{
            "metadata": {"name": "data", "finalizers": ["example.com/hold"]},
            "spec": {"accessModes": ["ReadWriteOnce"]}
        }]);
        refused_with(s, "finalizers");
    }

    #[test]
    fn explicit_null_lifetimes_still_receive_defaults() {
        let mut m = job();
        m["spec"]["activeDeadlineSeconds"] = Value::Null;
        m["spec"]["ttlSecondsAfterFinished"] = Value::Null;
        let cfg = Config::default();
        let n = normalize(m, &caller(), &queue(), &cfg).unwrap();
        assert_eq!(
            n.object
                .pointer("/spec/activeDeadlineSeconds")
                .and_then(Value::as_i64),
            cfg.lifetimes.active_deadline_seconds
        );
        assert_eq!(
            n.object
                .pointer("/spec/ttlSecondsAfterFinished")
                .and_then(Value::as_i64),
            cfg.lifetimes.ttl_seconds_after_finished
        );
    }

    #[test]
    fn negative_quantities_and_root_gids_are_refused() {
        let mut neg = job();
        neg["spec"]["template"]["spec"]["containers"][0]["resources"] =
            json!({"requests": {"nvidia.com/gpu": "-1"}});
        assert!(matches!(
            normalize(neg, &caller(), &queue(), &Config::default()),
            Err(ManifestError::Quantity { .. })
        ));

        for (field, val) in [
            ("runAsGroup", json!(0)),
            ("fsGroup", json!(0)),
            ("supplementalGroups", json!([1000, 0])),
        ] {
            let mut m = job();
            m["spec"]["template"]["spec"]["securityContext"] = json!({ field: val });
            refused_with(m, field);
        }
    }

    #[test]
    fn huge_and_extreme_scale_quantities_are_refused_without_panicking() {
        for (a, b) in [
            (
                "50000000000000000000000000000",
                "50000000000000000000000000000",
            ),
            ("100Ei", "1n"),
        ] {
            let mut m = job();
            m["spec"]["template"]["spec"]["containers"] = json!([
                {"name": "a", "image": "img", "resources": {"requests": {"memory": a}}},
                {"name": "b", "image": "img", "resources": {"requests": {"memory": b}}},
            ]);
            assert!(matches!(
                normalize(m, &caller(), &queue(), &Config::default()),
                Err(ManifestError::Quantity { .. })
            ));
        }
    }

    #[test]
    fn collector_name_is_reserved_even_without_results() {
        let mut init = job();
        init["spec"]["template"]["spec"]["initContainers"] =
            json!([{"name": "crucible-results", "image": "busybox"}]);
        refused_with(init, "crucible-results");

        let mut vol = job();
        vol["spec"]["template"]["spec"]["volumes"] =
            json!([{"name": "crucible-results", "emptyDir": {}}]);
        refused_with(vol, "crucible-results");

        let mut token = job();
        token["spec"]["template"]["spec"]["volumes"] =
            json!([{"name": "crucible-results-token", "emptyDir": {}}]);
        refused_with(token, "crucible-results-token");
    }
}
