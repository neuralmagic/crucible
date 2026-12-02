//! Server configuration: remote SSH/Podman hosts, queues, lifetimes, allowlist profiles, and ACLs.

use crate::caller::{Manager, Namespace, QueueName};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_LABEL_DOMAIN: &str = "crucible.dev";
pub const DEFAULT_MANAGER: &str = "crucible-podman-kueue";
pub const DEFAULT_ACTIVE_DEADLINE_SECS: u64 = 86_400;
pub const DEFAULT_TTL_AFTER_FINISHED_SECS: u64 = 3_600;
pub const DEFAULT_RESULTS_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_IDLE_GPU_MEMORY_MIB: u64 = 512;
pub const DEFAULT_PODMAN_SOCKET: &str = "/run/podman/podman.sock";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading config {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// How workloads are scoped for mutation/listing: `managed` restricts to the caller's own run;
/// `acl` allows any workload in namespaces the caller's ACL permits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Ownership {
    #[default]
    Managed,
    Acl,
}

/// How GPU availability and reservations are coordinated on a host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuCoordinatorMode {
    #[default]
    Auto,
    Canhazgpu,
    Probe,
    None,
}

/// SSH authentication method for a remote host.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SshAuth {
    KeyFile { path: PathBuf },
    Agent,
}

/// Strict SSH host key verification source. Every host requires one; unknown host keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostKeyVerify {
    Fingerprint { sha256: String },
    KnownHosts { path: PathBuf },
}

/// Optional static hardware declaration for a host, overriding or supplementing live probing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostHardwareOverride {
    pub cpu_millicores: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub gpu_count: Option<u32>,
    pub gpu_product: Option<String>,
    pub gpu_driver_version: Option<String>,
    #[serde(default)]
    pub gpu_resource: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// mTLS gRPC transport configuration for connecting to a target-side `crucible-podman-kueue agent`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpcTransportConfig {
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
    #[serde(default)]
    pub client_cert: Option<PathBuf>,
    #[serde(default)]
    pub client_key: Option<PathBuf>,
    #[serde(default)]
    pub domain_name: Option<String>,
    #[serde(default)]
    pub insecure_plaintext: bool,
}

/// One remote host running Podman, reached either via SSH or via a target-side mTLS gRPC agent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub name: String,
    pub address: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub auth: Option<SshAuth>,
    #[serde(default)]
    pub host_key: Option<HostKeyVerify>,
    #[serde(default)]
    pub grpc: Option<GrpcTransportConfig>,
    #[serde(default = "default_podman_socket")]
    pub podman_socket: String,
    #[serde(default)]
    pub gpu_coordinator: GpuCoordinatorMode,
    #[serde(default = "default_canhazgpu_bin")]
    pub canhazgpu_bin: String,
    #[serde(default = "default_true")]
    pub yield_to_canhazgpu_queue: bool,
    #[serde(default = "default_idle_gpu_memory_mib")]
    pub idle_gpu_memory_mib: u64,
    #[serde(default)]
    pub reserved_cpu_millicores: u64,
    #[serde(default)]
    pub reserved_memory_bytes: u64,
    #[serde(default)]
    pub allow_expose: bool,
    #[serde(default)]
    pub expose_host: Option<String>,
    #[serde(default = "default_cdi_prefix")]
    pub cdi_gpu_prefix: String,
    #[serde(default)]
    pub hardware: HostHardwareOverride,
}

/// A named queue pooling one or more SSH hosts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    pub name: String,
    pub namespaces: Vec<String>,
    pub hosts: Vec<String>,
    #[serde(default)]
    pub flavor: Option<String>,
    #[serde(default)]
    pub max_gpus: Option<u64>,
    #[serde(default)]
    pub max_cpu_millicores: Option<u64>,
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
}

/// Declarative ACL rule granting permissions to matching principals.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclRule {
    #[serde(default)]
    pub caller: Option<AclCallerKind>,
    #[serde(default)]
    pub users: Vec<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub namespaces: Vec<String>,
    #[serde(default)]
    pub queues: Vec<String>,
    pub verbs: Vec<AclVerb>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AclCallerKind {
    Run,
    Person,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AclVerb {
    Read,
    Submit,
    Exec,
    Manage,
}

/// Claim names read from validated OAuth access tokens.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimMap {
    #[serde(default = "default_user_claim")]
    pub user: String,
    #[serde(default)]
    pub user_prefix: String,
    #[serde(default = "default_groups_claim")]
    pub groups: String,
    #[serde(default = "default_run_id_claim")]
    pub run_id: String,
    #[serde(default = "default_namespace_claim")]
    pub namespace: String,
}

impl Default for ClaimMap {
    fn default() -> Self {
        Self {
            user: default_user_claim(),
            user_prefix: String::new(),
            groups: default_groups_claim(),
            run_id: default_run_id_claim(),
            namespace: default_namespace_claim(),
        }
    }
}

/// Default batch workload deadlines and finished retention.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lifetimes {
    #[serde(default = "default_active_deadline")]
    pub active_deadline_seconds: Option<u64>,
    #[serde(default = "default_ttl_after_finished")]
    pub ttl_seconds_after_finished: Option<u64>,
}

impl Default for Lifetimes {
    fn default() -> Self {
        Self {
            active_deadline_seconds: Some(DEFAULT_ACTIVE_DEADLINE_SECS),
            ttl_seconds_after_finished: Some(DEFAULT_TTL_AFTER_FINISHED_SECS),
        }
    }
}

/// Label keys stamped on every Podman pod and container managed by this server.
#[derive(Debug, Clone)]
pub struct Labels {
    pub domain: String,
    pub manager: Manager,
}

impl Labels {
    pub fn new(domain: impl Into<String>, manager: Manager) -> Self {
        Self {
            domain: domain.into(),
            manager,
        }
    }

    pub fn managed_by(&self) -> String {
        format!("{}/managed-by", self.domain)
    }

    pub fn namespace(&self) -> String {
        format!("{}/namespace", self.domain)
    }

    pub fn queue(&self) -> String {
        format!("{}/queue", self.domain)
    }

    pub fn workload(&self) -> String {
        format!("{}/workload", self.domain)
    }

    pub fn kind(&self) -> String {
        format!("{}/kind", self.domain)
    }

    pub fn run_id(&self) -> String {
        format!("{}/run-id", self.domain)
    }

    pub fn launched_by(&self) -> String {
        format!("{}/launched-by", self.domain)
    }

    pub fn actor(&self) -> String {
        format!("{}/actor", self.domain)
    }

    pub fn plan_hash(&self) -> String {
        format!("{}/plan-hash", self.domain)
    }
}

impl Default for Labels {
    fn default() -> Self {
        Self::new(DEFAULT_LABEL_DOMAIN, Manager::default())
    }
}

/// Allowlist profile controlling which K8s pod/container fields are accepted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AllowlistProfile {
    #[default]
    Strict,
    Tenant,
}

impl AllowlistProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Tenant => "tenant",
        }
    }
}

/// Complete TOML configuration file for `crucible-podman-kueue`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default = "default_label_domain")]
    pub label_domain: String,
    #[serde(default = "default_manager")]
    pub manager: String,
    #[serde(default)]
    pub ownership: Ownership,
    #[serde(default)]
    pub allowlist_profile: AllowlistProfile,
    #[serde(default)]
    pub claims: ClaimMap,
    #[serde(default)]
    pub lifetimes: Lifetimes,
    #[serde(default = "default_results_max_bytes")]
    pub results_max_bytes: u64,
    #[serde(default)]
    pub allow_exec: bool,
    #[serde(default)]
    pub hosts: Vec<HostConfig>,
    #[serde(default)]
    pub queues: Vec<QueueConfig>,
    #[serde(default)]
    pub acl: Vec<AclRule>,
}

/// Validated runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub labels: Labels,
    pub ownership: Ownership,
    pub allowlist_profile: AllowlistProfile,
    pub claims: ClaimMap,
    pub lifetimes: Lifetimes,
    pub results_max_bytes: u64,
    pub allow_exec: bool,
    pub hosts: BTreeMap<String, HostConfig>,
    pub queues: BTreeMap<String, QueueConfig>,
    pub namespaces: BTreeSet<String>,
    pub acl: Vec<AclRule>,
}

impl Config {
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&raw)
    }

    pub fn from_toml(raw: &str) -> Result<Self, ConfigError> {
        let file: FileConfig = toml::from_str(raw)?;
        Self::from_file_config(file)
    }

    pub fn from_file_config(file: FileConfig) -> Result<Self, ConfigError> {
        let manager = Manager::parse(&file.manager)
            .map_err(|e| ConfigError::Invalid(format!("manager: {e}")))?;
        let mut hosts = BTreeMap::new();
        for host in file.hosts {
            if host.name.is_empty() {
                return Err(ConfigError::Invalid("host name cannot be empty".into()));
            }
            match &host.grpc {
                Some(grpc) => {
                    if !grpc.insecure_plaintext
                        && (grpc.ca_cert.is_none()
                            || grpc.client_cert.is_none()
                            || grpc.client_key.is_none())
                    {
                        return Err(ConfigError::Invalid(format!(
                            "gRPC host {} requires ca_cert, client_cert, and client_key for mTLS",
                            host.name
                        )));
                    }
                }
                None => {
                    if host.user.as_deref().is_none_or(str::is_empty)
                        || host.auth.is_none()
                        || host.host_key.is_none()
                    {
                        return Err(ConfigError::Invalid(format!(
                            "SSH host {} requires user, auth, and host_key (or configure [hosts.grpc])",
                            host.name
                        )));
                    }
                }
            }
            if hosts.insert(host.name.clone(), host).is_some() {
                return Err(ConfigError::Invalid("duplicate host name".into()));
            }
        }
        let mut queues = BTreeMap::new();
        let mut namespaces = BTreeSet::new();
        for queue in file.queues {
            QueueName::parse(&queue.name)
                .map_err(|e| ConfigError::Invalid(format!("queue {}: {e}", queue.name)))?;
            if queue.hosts.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "queue {} must name at least one host",
                    queue.name
                )));
            }
            for host_name in &queue.hosts {
                if !hosts.contains_key(host_name) {
                    return Err(ConfigError::Invalid(format!(
                        "queue {} references unknown host {:?}",
                        queue.name, host_name
                    )));
                }
            }
            if queue.namespaces.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "queue {} must list at least one namespace",
                    queue.name
                )));
            }
            for ns in &queue.namespaces {
                Namespace::parse(ns).map_err(|e| {
                    ConfigError::Invalid(format!("queue {} namespace: {e}", queue.name))
                })?;
                namespaces.insert(ns.clone());
            }
            if queues.insert(queue.name.clone(), queue).is_some() {
                return Err(ConfigError::Invalid("duplicate queue name".into()));
            }
        }
        Ok(Self {
            labels: Labels::new(file.label_domain, manager),
            ownership: file.ownership,
            allowlist_profile: file.allowlist_profile,
            claims: file.claims,
            lifetimes: file.lifetimes,
            results_max_bytes: file.results_max_bytes,
            allow_exec: file.allow_exec,
            hosts,
            queues,
            namespaces,
            acl: file.acl,
        })
    }

    pub fn queues_in_namespace(&self, namespace: &str) -> Vec<&QueueConfig> {
        self.queues
            .values()
            .filter(|q| q.namespaces.iter().any(|ns| ns == namespace))
            .collect()
    }

    pub fn queue_in_namespace(&self, namespace: &str, queue: &str) -> Option<&QueueConfig> {
        self.queues
            .get(queue)
            .filter(|q| q.namespaces.iter().any(|ns| ns == namespace))
    }
}

fn default_label_domain() -> String {
    DEFAULT_LABEL_DOMAIN.to_string()
}

fn default_manager() -> String {
    DEFAULT_MANAGER.to_string()
}

fn default_podman_socket() -> String {
    DEFAULT_PODMAN_SOCKET.to_string()
}

fn default_canhazgpu_bin() -> String {
    "canhazgpu".to_string()
}

fn default_cdi_prefix() -> String {
    "nvidia.com/gpu".to_string()
}

fn default_true() -> bool {
    true
}

fn default_idle_gpu_memory_mib() -> u64 {
    DEFAULT_IDLE_GPU_MEMORY_MIB
}

fn default_results_max_bytes() -> u64 {
    DEFAULT_RESULTS_MAX_BYTES
}

fn default_user_claim() -> String {
    "kube_user".to_string()
}

fn default_groups_claim() -> String {
    "kube_groups".to_string()
}

fn default_run_id_claim() -> String {
    "run_id".to_string()
}

fn default_namespace_claim() -> String {
    "namespace".to_string()
}

fn default_active_deadline() -> Option<u64> {
    Some(DEFAULT_ACTIVE_DEADLINE_SECS)
}

fn default_ttl_after_finished() -> Option<u64> {
    Some(DEFAULT_TTL_AFTER_FINISHED_SECS)
}

#[cfg(test)]
mod tests {
    use crate::config::*;

    const SAMPLE: &str = r#"
[[hosts]]
name = "gpu-box-1"
address = "10.0.0.10:22"
user = "podman"
auth = { type = "agent" }
host_key = { type = "fingerprint", sha256 = "SHA256:abc123" }

[[queues]]
name = "h100-ssh"
namespaces = ["team-a"]
hosts = ["gpu-box-1"]

[[acl]]
users = ["alice"]
namespaces = ["team-a"]
queues = ["h100-ssh"]
verbs = ["read", "submit"]
"#;

    #[test]
    fn valid_toml_config_parses_hosts_queues_and_namespaces() {
        let cfg = Config::from_toml(SAMPLE).unwrap();
        assert!(cfg.hosts.contains_key("gpu-box-1"));
        assert!(cfg.namespaces.contains("team-a"));
        assert!(cfg.queue_in_namespace("team-a", "h100-ssh").is_some());
        assert!(cfg.queue_in_namespace("team-b", "h100-ssh").is_none());
    }

    #[test]
    fn queue_referencing_unknown_host_is_rejected() {
        let bad = r#"
[[queues]]
name = "h100-ssh"
namespaces = ["team-a"]
hosts = ["missing-host"]
"#;
        let err = Config::from_toml(bad).unwrap_err();
        assert!(err.to_string().contains("unknown host"));
    }
}
