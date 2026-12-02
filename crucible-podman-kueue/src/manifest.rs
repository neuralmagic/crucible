//! Admission, validation, resource extraction, and Podman `play/kube` translation for workload
//! manifests (`batch/v1 Job` and `apps/v1 Deployment`).

use crate::caller::{Caller, NameError, Namespace, QueueName};
use crate::config::{AllowlistProfile, Config, Labels};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path};

pub const MAX_EXPOSED_PORTS: usize = 8;
pub const NVIDIA_GPU_RESOURCE: &str = "nvidia.com/gpu";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
pub enum WorkloadKind {
    Job,
    Deployment,
}

impl WorkloadKind {
    pub const ALL: [WorkloadKind; 2] = [Self::Job, Self::Deployment];

    pub fn api_version(self) -> &'static str {
        match self {
            Self::Job => "batch/v1",
            Self::Deployment => "apps/v1",
        }
    }

    pub fn kind(self) -> &'static str {
        match self {
            Self::Job => "Job",
            Self::Deployment => "Deployment",
        }
    }

    pub fn is_batch(self) -> bool {
        matches!(self, Self::Job)
    }

    pub fn is_scalable(self) -> bool {
        matches!(self, Self::Deployment)
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "Job" => Some(Self::Job),
            "Deployment" => Some(Self::Deployment),
            _ => None,
        }
    }
}

/// Resource demand of one pod replica of a workload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDemand {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub gpus: u32,
}

impl ResourceDemand {
    pub fn scaled(self, replicas: u32) -> Self {
        Self {
            cpu_millicores: self.cpu_millicores.saturating_mul(u64::from(replicas)),
            memory_bytes: self.memory_bytes.saturating_mul(u64::from(replicas)),
            gpus: self.gpus.saturating_mul(replicas),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest must be a JSON object")]
    NotObject,
    #[error("unsupported kind {got:?}; supported kinds are batch/v1 Job and apps/v1 Deployment")]
    UnsupportedKind { got: String },
    #[error("apiVersion {got:?} does not match kind {kind} (expected {expected:?})")]
    ApiVersionMismatch {
        kind: &'static str,
        got: String,
        expected: &'static str,
    },
    #[error("metadata.name is required")]
    MissingName,
    #[error(transparent)]
    InvalidName(#[from] NameError),
    #[error("manifest field {path} is not allowed under the {profile} allowlist profile")]
    DisallowedField { path: String, profile: &'static str },
    #[error("manifest {path} is invalid: {reason}")]
    InvalidField { path: String, reason: String },
    #[error("quantity {value:?} for {resource} is invalid: {reason}")]
    InvalidQuantity {
        resource: String,
        value: String,
        reason: String,
    },
    #[error("expose accepts at most {max} unique non-zero ports, got {got}")]
    InvalidExpose { max: usize, got: usize },
    #[error("results is only supported for Job workloads, not {kind}")]
    ResultsNotJob { kind: &'static str },
    #[error("results path {path:?} must be an absolute path without '..' components")]
    InvalidResultsPath { path: String },
}

/// Validated, normalized workload ready for planning or submission.
#[derive(Debug, Clone)]
pub struct Normalized {
    pub kind: WorkloadKind,
    pub name: String,
    pub namespace: Namespace,
    pub queue: QueueName,
    pub manifest: Value,
    pub plan_hash: String,
    pub demand_per_pod: ResourceDemand,
    pub replicas: u32,
    pub active_deadline_seconds: Option<u64>,
    pub ttl_seconds_after_finished: Option<u64>,
    pub expose: Vec<u16>,
    pub results_path: Option<String>,
    pub server_changes: Vec<String>,
}

const ALLOWED_POD_STRICT: &[&str] = &[
    "containers",
    "initContainers",
    "restartPolicy",
    "volumes",
    "terminationGracePeriodSeconds",
    "activeDeadlineSeconds",
    "securityContext",
    "dnsPolicy",
    "imagePullSecrets",
    "hostname",
    "subdomain",
    "shareProcessNamespace",
];

const ALLOWED_POD_TENANT_EXTRA: &[&str] = &["tolerations", "priorityClassName"];

const ALLOWED_CONTAINER: &[&str] = &[
    "name",
    "image",
    "imagePullPolicy",
    "command",
    "args",
    "workingDir",
    "env",
    "envFrom",
    "ports",
    "resources",
    "volumeMounts",
    "securityContext",
    "stdin",
    "tty",
    "livenessProbe",
    "readinessProbe",
    "startupProbe",
    "terminationMessagePath",
    "terminationMessagePolicy",
];

const ALLOWED_VOLUME_STRICT: &[&str] = &["name", "emptyDir", "configMap", "downwardAPI"];
const ALLOWED_VOLUME_TENANT_EXTRA: &[&str] = &["secret", "persistentVolumeClaim"];

pub fn normalize(
    raw: &Value,
    caller: &Caller,
    queue: &QueueName,
    expose: &[u16],
    results: Option<&str>,
    config: &Config,
) -> Result<Normalized, ManifestError> {
    let obj = raw.as_object().ok_or(ManifestError::NotObject)?;
    let kind_str = obj.get("kind").and_then(Value::as_str).unwrap_or_default();
    let kind = WorkloadKind::parse_str(kind_str).ok_or_else(|| ManifestError::UnsupportedKind {
        got: kind_str.to_string(),
    })?;
    let api_version = obj
        .get("apiVersion")
        .and_then(Value::as_str)
        .unwrap_or(kind.api_version());
    if api_version != kind.api_version() {
        return Err(ManifestError::ApiVersionMismatch {
            kind: kind.kind(),
            got: api_version.to_string(),
            expected: kind.api_version(),
        });
    }

    let name = raw
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(ManifestError::MissingName)?;
    Namespace::parse(name)?;

    let mut expose_clean: Vec<u16> = expose.to_vec();
    expose_clean.sort_unstable();
    expose_clean.dedup();
    if expose_clean.len() > MAX_EXPOSED_PORTS || expose_clean.contains(&0) {
        return Err(ManifestError::InvalidExpose {
            max: MAX_EXPOSED_PORTS,
            got: expose.len(),
        });
    }

    let results_path = match results {
        Some(path) => {
            if !kind.is_batch() {
                return Err(ManifestError::ResultsNotJob { kind: kind.kind() });
            }
            validate_results_path(path)?;
            Some(path.to_string())
        }
        None => None,
    };

    let mut manifest = raw.clone();
    let mut server_changes = Vec::new();
    let root = manifest.as_object_mut().ok_or(ManifestError::NotObject)?;
    root.insert("apiVersion".into(), json!(kind.api_version()));
    root.insert("kind".into(), json!(kind.kind()));

    let meta = root
        .entry("metadata")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| ManifestError::InvalidField {
            path: "metadata".into(),
            reason: "must be an object".into(),
        })?;
    meta.insert("namespace".into(), json!(caller.namespace.as_str()));
    let labels = meta
        .entry("labels")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| ManifestError::InvalidField {
            path: "metadata.labels".into(),
            reason: "must be an object".into(),
        })?;
    labels.insert("kueue.x-k8s.io/queue-name".into(), json!(queue.as_str()));

    let spec = root
        .get_mut("spec")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| ManifestError::InvalidField {
            path: "spec".into(),
            reason: "is required and must be an object".into(),
        })?;

    let (replicas, active_deadline_seconds, ttl_seconds_after_finished) = match kind {
        WorkloadKind::Job => {
            let deadline = match spec.get("activeDeadlineSeconds").and_then(Value::as_u64) {
                Some(d) => Some(d),
                None => {
                    if let Some(default_d) = config.lifetimes.active_deadline_seconds {
                        spec.insert("activeDeadlineSeconds".into(), json!(default_d));
                        server_changes.push(format!("set spec.activeDeadlineSeconds={default_d}"));
                    }
                    config.lifetimes.active_deadline_seconds
                }
            };
            let ttl = match spec.get("ttlSecondsAfterFinished").and_then(Value::as_u64) {
                Some(t) => Some(t),
                None => {
                    if let Some(default_t) = config.lifetimes.ttl_seconds_after_finished {
                        spec.insert("ttlSecondsAfterFinished".into(), json!(default_t));
                        server_changes
                            .push(format!("set spec.ttlSecondsAfterFinished={default_t}"));
                    }
                    config.lifetimes.ttl_seconds_after_finished
                }
            };
            (1u32, deadline, ttl)
        }
        WorkloadKind::Deployment => {
            let raw_replicas = spec.get("replicas").and_then(Value::as_i64).unwrap_or(1);
            if !(0..=1000).contains(&raw_replicas) {
                return Err(ManifestError::InvalidField {
                    path: "spec.replicas".into(),
                    reason: format!("must be between 0 and 1000, got {raw_replicas}"),
                });
            }
            let r = u32::try_from(raw_replicas).map_err(|_| ManifestError::InvalidField {
                path: "spec.replicas".into(),
                reason: "out of range".into(),
            })?;
            (r, None, None)
        }
    };

    let pod_spec = spec
        .get("template")
        .and_then(|t| t.pointer("/spec"))
        .and_then(Value::as_object)
        .ok_or_else(|| ManifestError::InvalidField {
            path: "spec.template.spec".into(),
            reason: "is required and must be an object".into(),
        })?;

    validate_pod_spec(pod_spec, config.allowlist_profile)?;
    let demand_per_pod = extract_demand(pod_spec)?;

    let hash_input = json!({
        "namespace": caller.namespace.as_str(),
        "queue": queue.as_str(),
        "manifest": &manifest,
        "expose": &expose_clean,
        "results": &results_path,
    });
    let plan_hash = compute_plan_hash(&hash_input);

    Ok(Normalized {
        kind,
        name: name.to_string(),
        namespace: caller.namespace.clone(),
        queue: queue.clone(),
        manifest,
        plan_hash,
        demand_per_pod,
        replicas,
        active_deadline_seconds,
        ttl_seconds_after_finished,
        expose: expose_clean,
        results_path,
        server_changes,
    })
}

fn validate_results_path(path: &str) -> Result<(), ManifestError> {
    let p = Path::new(path);
    if !p.is_absolute() || path == "/" {
        return Err(ManifestError::InvalidResultsPath {
            path: path.to_string(),
        });
    }
    for comp in p.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(ManifestError::InvalidResultsPath {
                path: path.to_string(),
            });
        }
    }
    Ok(())
}

fn validate_pod_spec(
    pod_spec: &Map<String, Value>,
    profile: AllowlistProfile,
) -> Result<(), ManifestError> {
    for key in pod_spec.keys() {
        let allowed = ALLOWED_POD_STRICT.contains(&key.as_str())
            || (profile == AllowlistProfile::Tenant
                && ALLOWED_POD_TENANT_EXTRA.contains(&key.as_str()));
        if !allowed {
            return Err(ManifestError::DisallowedField {
                path: format!("spec.template.spec.{key}"),
                profile: profile.as_str(),
            });
        }
    }

    let containers = pod_spec
        .get("containers")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| ManifestError::InvalidField {
            path: "spec.template.spec.containers".into(),
            reason: "must be a non-empty array".into(),
        })?;

    for (idx, c) in containers.iter().enumerate() {
        validate_container(c, &format!("spec.template.spec.containers[{idx}]"), profile)?;
    }

    if let Some(inits) = pod_spec.get("initContainers").and_then(Value::as_array) {
        for (idx, c) in inits.iter().enumerate() {
            validate_container(
                c,
                &format!("spec.template.spec.initContainers[{idx}]"),
                profile,
            )?;
        }
    }

    if let Some(volumes) = pod_spec.get("volumes").and_then(Value::as_array) {
        for (idx, vol) in volumes.iter().enumerate() {
            let vmap = vol.as_object().ok_or_else(|| ManifestError::InvalidField {
                path: format!("spec.template.spec.volumes[{idx}]"),
                reason: "must be an object".into(),
            })?;
            for key in vmap.keys() {
                let allowed = ALLOWED_VOLUME_STRICT.contains(&key.as_str())
                    || (profile == AllowlistProfile::Tenant
                        && ALLOWED_VOLUME_TENANT_EXTRA.contains(&key.as_str()));
                if !allowed {
                    return Err(ManifestError::DisallowedField {
                        path: format!("spec.template.spec.volumes[{idx}].{key}"),
                        profile: profile.as_str(),
                    });
                }
            }
        }
    }

    Ok(())
}

fn validate_container(
    container: &Value,
    path: &str,
    profile: AllowlistProfile,
) -> Result<(), ManifestError> {
    let cmap = container
        .as_object()
        .ok_or_else(|| ManifestError::InvalidField {
            path: path.to_string(),
            reason: "must be an object".into(),
        })?;
    for key in cmap.keys() {
        if !ALLOWED_CONTAINER.contains(&key.as_str()) {
            return Err(ManifestError::DisallowedField {
                path: format!("{path}.{key}"),
                profile: profile.as_str(),
            });
        }
    }
    if cmap
        .get("name")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(ManifestError::InvalidField {
            path: format!("{path}.name"),
            reason: "is required".into(),
        });
    }
    if cmap
        .get("image")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(ManifestError::InvalidField {
            path: format!("{path}.image"),
            reason: "is required".into(),
        });
    }
    if let Some(sc) = cmap.get("securityContext").and_then(Value::as_object) {
        if sc.get("privileged").and_then(Value::as_bool) == Some(true) {
            return Err(ManifestError::DisallowedField {
                path: format!("{path}.securityContext.privileged"),
                profile: profile.as_str(),
            });
        }
        if sc.get("allowPrivilegeEscalation").and_then(Value::as_bool) == Some(true) {
            return Err(ManifestError::DisallowedField {
                path: format!("{path}.securityContext.allowPrivilegeEscalation"),
                profile: profile.as_str(),
            });
        }
        if sc
            .get("capabilities")
            .and_then(|c| c.get("add"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return Err(ManifestError::DisallowedField {
                path: format!("{path}.securityContext.capabilities.add"),
                profile: profile.as_str(),
            });
        }
    }
    Ok(())
}

fn extract_demand(pod_spec: &Map<String, Value>) -> Result<ResourceDemand, ManifestError> {
    let mut regular = ResourceDemand::default();
    if let Some(containers) = pod_spec.get("containers").and_then(Value::as_array) {
        for c in containers {
            let d = container_demand(c)?;
            regular.cpu_millicores = regular.cpu_millicores.saturating_add(d.cpu_millicores);
            regular.memory_bytes = regular.memory_bytes.saturating_add(d.memory_bytes);
            regular.gpus = regular.gpus.saturating_add(d.gpus);
        }
    }
    let mut init_max = ResourceDemand::default();
    if let Some(inits) = pod_spec.get("initContainers").and_then(Value::as_array) {
        for c in inits {
            let d = container_demand(c)?;
            init_max.cpu_millicores = init_max.cpu_millicores.max(d.cpu_millicores);
            init_max.memory_bytes = init_max.memory_bytes.max(d.memory_bytes);
            init_max.gpus = init_max.gpus.max(d.gpus);
        }
    }
    Ok(ResourceDemand {
        cpu_millicores: regular.cpu_millicores.max(init_max.cpu_millicores),
        memory_bytes: regular.memory_bytes.max(init_max.memory_bytes),
        gpus: regular.gpus.max(init_max.gpus),
    })
}

fn container_demand(container: &Value) -> Result<ResourceDemand, ManifestError> {
    let mut demand = ResourceDemand::default();
    for section in ["requests", "limits"] {
        let Some(map) = container
            .pointer(&format!("/resources/{section}"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        if let Some(cpu) = map.get("cpu") {
            let millis = parse_cpu_millicores(cpu)?;
            demand.cpu_millicores = demand.cpu_millicores.max(millis);
        }
        if let Some(mem) = map.get("memory") {
            let bytes = parse_memory_bytes(mem)?;
            demand.memory_bytes = demand.memory_bytes.max(bytes);
        }
        if let Some(gpu) = map.get(NVIDIA_GPU_RESOURCE) {
            let count = parse_gpu_count(gpu)?;
            demand.gpus = demand.gpus.max(count);
        }
    }
    Ok(demand)
}

fn quantity_string(v: &Value) -> Result<String, ManifestError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(ManifestError::InvalidQuantity {
            resource: "quantity".into(),
            value: v.to_string(),
            reason: "must be string or number".into(),
        }),
    }
}

fn parse_quantity_f64(raw: &str, resource: &str) -> Result<f64, ManifestError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(ManifestError::InvalidQuantity {
            resource: resource.into(),
            value: raw.into(),
            reason: "empty quantity".into(),
        });
    }
    let suffixes: &[(&str, f64)] = &[
        ("Ki", 1024.0),
        ("Mi", 1024.0 * 1024.0),
        ("Gi", 1024.0 * 1024.0 * 1024.0),
        ("Ti", 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("Pi", 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("m", 1e-3),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
    ];
    let (num_str, mult) = suffixes
        .iter()
        .find_map(|&(suf, m)| s.strip_suffix(suf).map(|prefix| (prefix, m)))
        .unwrap_or((s, 1.0));
    let base: f64 = num_str
        .parse()
        .map_err(|_| ManifestError::InvalidQuantity {
            resource: resource.into(),
            value: raw.into(),
            reason: "invalid number".into(),
        })?;
    let val = base * mult;
    if !val.is_finite() || val < 0.0 {
        return Err(ManifestError::InvalidQuantity {
            resource: resource.into(),
            value: raw.into(),
            reason: "must be finite and non-negative".into(),
        });
    }
    Ok(val)
}

fn parse_cpu_millicores(v: &Value) -> Result<u64, ManifestError> {
    let raw = quantity_string(v)?;
    let cores = parse_quantity_f64(&raw, "cpu")?;
    let millis = (cores * 1000.0).ceil();
    if millis > u64::MAX as f64 {
        return Err(ManifestError::InvalidQuantity {
            resource: "cpu".into(),
            value: raw,
            reason: "overflow".into(),
        });
    }
    Ok(millis as u64)
}

fn parse_memory_bytes(v: &Value) -> Result<u64, ManifestError> {
    let raw = quantity_string(v)?;
    let bytes = parse_quantity_f64(&raw, "memory")?.ceil();
    if bytes > u64::MAX as f64 {
        return Err(ManifestError::InvalidQuantity {
            resource: "memory".into(),
            value: raw,
            reason: "overflow".into(),
        });
    }
    Ok(bytes as u64)
}

fn parse_gpu_count(v: &Value) -> Result<u32, ManifestError> {
    let raw = quantity_string(v)?;
    let count: u32 = raw.parse().map_err(|_| ManifestError::InvalidQuantity {
        resource: NVIDIA_GPU_RESOURCE.into(),
        value: raw,
        reason: "must be a non-negative integer".into(),
    })?;
    Ok(count)
}

fn compute_plan_hash(value: &Value) -> String {
    let canonical = serde_json::to_string(value).unwrap_or_default();
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// Parameters for translating a normalized workload into a Podman `play/kube` v1/Pod manifest.
pub struct PodmanPodSpec<'a> {
    pub pod_name: &'a str,
    pub manifest: &'a Value,
    pub kind: WorkloadKind,
    pub workload_name: &'a str,
    pub namespace: &'a str,
    pub queue: &'a str,
    pub run_id: &'a str,
    pub launched_by: &'a str,
    pub actor: Option<&'a str>,
    pub plan_hash: &'a str,
    pub labels: &'a Labels,
    pub assigned_gpus: &'a [u32],
    pub cdi_gpu_prefix: &'a str,
    pub expose_ports: &'a [u16],
}

pub fn build_podman_pod(spec: &PodmanPodSpec<'_>) -> Result<Value, ManifestError> {
    let mut pod_spec = spec
        .manifest
        .pointer("/spec/template/spec")
        .cloned()
        .ok_or_else(|| ManifestError::InvalidField {
            path: "spec.template.spec".into(),
            reason: "missing pod template spec".into(),
        })?;

    let ps = pod_spec
        .as_object_mut()
        .ok_or_else(|| ManifestError::InvalidField {
            path: "spec.template.spec".into(),
            reason: "must be an object".into(),
        })?;

    let restart = match spec.kind {
        WorkloadKind::Job => ps
            .get("restartPolicy")
            .and_then(Value::as_str)
            .unwrap_or("Never")
            .to_string(),
        WorkloadKind::Deployment => "Always".to_string(),
    };
    ps.insert("restartPolicy".into(), json!(restart));

    let mut annotations = BTreeMap::<String, String>::new();

    if let Some(containers) = ps.get_mut("containers").and_then(Value::as_array_mut) {
        let mut remaining_gpus = spec.assigned_gpus;
        for container in containers.iter_mut() {
            let wanted_gpus = container_demand(container)?.gpus as usize;
            for section in ["requests", "limits"] {
                if let Some(res) = container
                    .pointer_mut(&format!("/resources/{section}"))
                    .and_then(Value::as_object_mut)
                {
                    res.remove(NVIDIA_GPU_RESOURCE);
                }
            }

            if wanted_gpus > 0 {
                let take = wanted_gpus.min(remaining_gpus.len());
                let slice = &remaining_gpus[..take];
                remaining_gpus = &remaining_gpus[take..];
                if !slice.is_empty() {
                    let cdi_list = slice
                        .iter()
                        .map(|id| format!("{}={id}", spec.cdi_gpu_prefix))
                        .collect::<Vec<_>>()
                        .join(",");
                    let cname = container
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("main");
                    annotations.insert(format!("cdi.k8s.io/{cname}"), cdi_list);

                    let visible = slice
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let env = container
                        .as_object_mut()
                        .ok_or_else(|| ManifestError::InvalidField {
                            path: "containers".into(),
                            reason: "must be an object".into(),
                        })?
                        .entry("env")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        .ok_or_else(|| ManifestError::InvalidField {
                            path: "containers.env".into(),
                            reason: "must be an array".into(),
                        })?;
                    env.retain(|e| {
                        let n = e.get("name").and_then(Value::as_str);
                        n != Some("NVIDIA_VISIBLE_DEVICES")
                    });
                    env.push(json!({"name": "NVIDIA_VISIBLE_DEVICES", "value": visible}));
                }
            }

            if !spec.expose_ports.is_empty() {
                let ports = container
                    .as_object_mut()
                    .ok_or_else(|| ManifestError::InvalidField {
                        path: "containers".into(),
                        reason: "must be an object".into(),
                    })?
                    .entry("ports")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or_else(|| ManifestError::InvalidField {
                        path: "containers.ports".into(),
                        reason: "must be an array".into(),
                    })?;
                for &port in spec.expose_ports {
                    let exists = ports.iter_mut().find(|p| {
                        p.get("containerPort").and_then(Value::as_u64) == Some(u64::from(port))
                    });
                    match exists {
                        Some(p) => {
                            if let Some(pm) = p.as_object_mut() {
                                pm.insert("hostPort".into(), json!(port));
                            }
                        }
                        None => {
                            ports.push(json!({"containerPort": port, "hostPort": port}));
                        }
                    }
                }
            }
        }
    }

    let mut labels = BTreeMap::new();
    labels.insert(
        spec.labels.managed_by(),
        spec.labels.manager.as_str().to_string(),
    );
    labels.insert(spec.labels.namespace(), spec.namespace.to_string());
    labels.insert(spec.labels.queue(), spec.queue.to_string());
    labels.insert(spec.labels.workload(), spec.workload_name.to_string());
    labels.insert(spec.labels.kind(), spec.kind.kind().to_string());
    labels.insert(spec.labels.run_id(), spec.run_id.to_string());
    labels.insert(spec.labels.launched_by(), spec.launched_by.to_string());
    if let Some(actor) = spec.actor {
        labels.insert(spec.labels.actor(), actor.to_string());
    }
    labels.insert(spec.labels.plan_hash(), spec.plan_hash.to_string());

    Ok(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": spec.pod_name,
            "labels": labels,
            "annotations": annotations,
        },
        "spec": pod_spec,
    }))
}

#[cfg(test)]
mod tests {
    use crate::caller::{Identity, Launcher, RunId};
    use crate::manifest::*;

    fn test_caller() -> Caller {
        Caller {
            identity: Identity {
                run_id: RunId::parse("run-1").unwrap(),
                launched_by: Launcher::from_subject("alice"),
                actor: None,
                user: Some("alice".into()),
                groups: vec![],
                default_namespace: Some(Namespace::parse("team-a").unwrap()),
                is_run: true,
            },
            namespace: Namespace::parse("team-a").unwrap(),
        }
    }

    fn test_config() -> Config {
        Config::from_toml(
            r#"
[[hosts]]
name = "h1"
address = "127.0.0.1:22"
user = "u"
auth = { type = "agent" }
host_key = { type = "fingerprint", sha256 = "SHA256:x" }

[[queues]]
name = "gpu"
namespaces = ["team-a"]
hosts = ["h1"]
"#,
        )
        .unwrap()
    }

    #[test]
    fn privileged_containers_and_host_network_are_refused() {
        let cfg = test_config();
        let caller = test_caller();
        let q = QueueName::parse("gpu").unwrap();

        let bad_host = json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "j1"},
            "spec": {
                "template": {
                    "spec": {
                        "hostNetwork": true,
                        "containers": [{"name": "c", "image": "alpine"}]
                    }
                }
            }
        });
        assert!(matches!(
            normalize(&bad_host, &caller, &q, &[], None, &cfg),
            Err(ManifestError::DisallowedField { .. })
        ));

        let bad_priv = json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "j1"},
            "spec": {
                "template": {
                    "spec": {
                        "containers": [{
                            "name": "c",
                            "image": "alpine",
                            "securityContext": {"privileged": true}
                        }]
                    }
                }
            }
        });
        assert!(matches!(
            normalize(&bad_priv, &caller, &q, &[], None, &cfg),
            Err(ManifestError::DisallowedField { .. })
        ));
    }

    #[test]
    fn gpu_job_translates_to_podman_pod_with_explicit_cdi_and_env() {
        let cfg = test_config();
        let caller = test_caller();
        let q = QueueName::parse("gpu").unwrap();
        let job = json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "train"},
            "spec": {
                "template": {
                    "spec": {
                        "containers": [{
                            "name": "trainer",
                            "image": "nvcr.io/nvidia/pytorch:latest",
                            "resources": {
                                "requests": {"cpu": "2", "memory": "4Gi"},
                                "limits": {"nvidia.com/gpu": "2"}
                            }
                        }]
                    }
                }
            }
        });
        let norm = normalize(&job, &caller, &q, &[], Some("/results"), &cfg).unwrap();
        assert_eq!(norm.demand_per_pod.cpu_millicores, 2000);
        assert_eq!(norm.demand_per_pod.memory_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(norm.demand_per_pod.gpus, 2);

        let pod = build_podman_pod(&PodmanPodSpec {
            pod_name: "team-a-train",
            manifest: &norm.manifest,
            kind: norm.kind,
            workload_name: &norm.name,
            namespace: norm.namespace.as_str(),
            queue: norm.queue.as_str(),
            run_id: "run-1",
            launched_by: "alice",
            actor: None,
            plan_hash: &norm.plan_hash,
            labels: &cfg.labels,
            assigned_gpus: &[1, 3],
            cdi_gpu_prefix: "nvidia.com/gpu",
            expose_ports: &[],
        })
        .unwrap();

        assert_eq!(
            pod.pointer("/metadata/annotations/cdi.k8s.io~1trainer")
                .and_then(Value::as_str),
            Some("nvidia.com/gpu=1,nvidia.com/gpu=3")
        );
        assert!(
            pod.pointer("/spec/containers/0/resources/limits/nvidia.com~1gpu")
                .is_none()
        );
    }
}
