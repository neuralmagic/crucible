use crate::openshell::grpc::{
    Gateway, GrpcError, POLL_ERROR, POLL_READY, POLL_TIMEOUT, ProviderName, ReadyStage,
    record_poll_summary,
};
use crate::openshell::workspace::scoped;
use anyhow::{Context, Result};
use openshell_core::proto::{
    CreateSandboxRequest, DeleteSandboxRequest, FilesystemPolicy, GetSandboxRequest,
    GpuResourceRequirements, ResourceRequirements, SandboxCondition, SandboxPhase, SandboxPolicy,
    SandboxSpec, SandboxTemplate,
};
use prost_types::Struct;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// How long a sandbox gets to reach `Ready` once its image is pulled (mirrors the CLI's
/// `OPENSHELL_PROVISION_TIMEOUT`, default 300s).
fn provision_timeout() -> Duration {
    let secs = std::env::var("OPENSHELL_PROVISION_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    Duration::from_secs(secs)
}

/// The cap on the whole wait while the image may still be pulling. The first create after a node
/// roll pulls a multi-GB agent image, which routinely outlasts [`provision_timeout`]: counting the
/// short deadline from create killed the sandbox mid-pull and burned another full pull on the
/// retry. Overridable via `OPENSHELL_PULL_TIMEOUT`.
pub fn pull_timeout() -> Duration {
    let secs = std::env::var("OPENSHELL_PULL_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1800);
    Duration::from_secs(secs)
}

/// Condition reasons that prove the image is on the node. Kubelet reports the pull and the
/// container lifecycle through these; matched case-insensitively because the driver passes the
/// platform's spelling through untouched.
const PULL_DONE_REASONS: [&str; 3] = ["pulled", "started", "created"];

/// Condition types whose `True` status implies the containers are running, hence pulled.
const PULLED_IMPLYING_TYPES: [&str; 2] = ["ContainersReady", "Ready"];

/// Whether the sandbox's conditions carry evidence that the image pull finished. A driver that
/// never populates conditions yields no evidence, and the wait stays bounded by [`pull_timeout`].
fn pull_complete(conditions: &[SandboxCondition]) -> bool {
    conditions.iter().any(|c| {
        PULL_DONE_REASONS
            .iter()
            .any(|r| c.reason.eq_ignore_ascii_case(r))
            || (PULLED_IMPLYING_TYPES.contains(&c.r#type.as_str()) && c.status == "True")
    })
}

/// The instant the ready-wait gives up: the pull cap until pull completion is observed, then the
/// earlier of that cap and the provision window measured from the pull. Keeping the pull cap in
/// the `min` means late evidence cannot extend the wait past the outer bound.
fn ready_deadline(
    started: Instant,
    pull_done_at: Option<Instant>,
    pull_cap: Duration,
    ready_cap: Duration,
) -> Instant {
    let outer = started + pull_cap;
    match pull_done_at {
        None => outer,
        Some(t) => outer.min(t + ready_cap),
    }
}

impl Gateway {
    /// Create the sandbox and wait for it to reach `Ready`, deleting it if either step fails.
    /// Returns the gateway-assigned sandbox id, when the gateway names one.
    /// `--no-auto-providers` is expressed by passing exactly the providers we manage (the gateway
    /// attaches only those). Labels ride the create request; the image lands on the template. No
    /// boot command is run, the sandbox stays up for a later [`Gateway::exec`], so the old
    /// `-- true` no-op is gone.
    #[tracing::instrument(skip_all, fields(rpc = "create_sandbox", sandbox = name))]
    pub async fn create_sandbox(
        &self,
        name: &str,
        image: Option<&str>,
        providers: &[ProviderName],
        labels: &[(String, String)],
        read_only_paths: &[String],
        resources: &crate::manifest::SandboxResources,
    ) -> Result<Option<String>> {
        let driver_config = sandbox_driver_config(
            &env_json("CRUCIBLE_SANDBOX_HOST_ALIASES")?.unwrap_or_default(),
            &env_json(crate::openshell::placement::GPU_PLACEMENT_ENV)?.unwrap_or_default(),
            resources,
        )?;
        let template = match (image, driver_config) {
            (Some(img), driver_config) => Some(SandboxTemplate {
                image: img.to_string(),
                driver_config,
                ..SandboxTemplate::default()
            }),
            (None, Some(driver_config)) => Some(SandboxTemplate {
                driver_config: Some(driver_config),
                ..SandboxTemplate::default()
            }),
            (None, None) => None,
        };
        // The filesystem half of the policy is STATIC: the gateway refuses to change it after
        // creation, so it rides the create request. The network half stays absent here and is
        // merged in afterwards by `update_policy_wait` (merge ops are additive, and only network
        // ops exist), so declaring paths cannot disturb egress. `include_workdir` must stay true —
        // it is what makes the agent's own workspace writable.
        let policy = sandbox_filesystem_policy(read_only_paths, resources.gpus);
        let request = scoped(CreateSandboxRequest {
            spec: Some(SandboxSpec {
                providers: providers.iter().map(|p| p.as_str().to_string()).collect(),
                template,
                policy,
                resource_requirements: (resources.gpus > 0).then_some(ResourceRequirements {
                    gpu: Some(GpuResourceRequirements {
                        count: Some(resources.gpus),
                    }),
                }),
                ..SandboxSpec::default()
            }),
            name: name.to_string(),
            labels: labels.iter().cloned().collect(),
            ..Default::default()
        });
        let mut client = self.client();
        let created = match client.create_sandbox(request).await {
            Ok(response) => {
                let id = response
                    .into_inner()
                    .sandbox
                    .and_then(|s| s.metadata)
                    .map(|m| m.id)
                    .filter(|id| !id.is_empty());
                self.wait_ready(name).await.map(|()| id)
            }
            Err(s) => Err(GrpcError::rpc(format!("create_sandbox({name})"))(s).into()),
        };
        if created.is_err()
            && let Err(e) = self.delete_sandbox(name).await
        {
            tracing::warn!("deleting sandbox {name} after its create failed: {e:#}");
        }
        created
    }

    /// Poll `GetSandbox` until the sandbox is `Ready` (or `Error`/timeout). A fresh create starts
    /// in `Provisioning`; the wait covers the in-pod image pull. The deadline is split: the
    /// generous [`pull_timeout`] until the status conditions show the pull finished, then
    /// [`provision_timeout`] from that point (see [`ready_deadline`]). The ticks ride the untraced
    /// [`Gateway::poll_client`]; the loop's story lands on this span.
    #[tracing::instrument(skip_all, fields(
        rpc = "wait_ready",
        sandbox = name,
        attempts = tracing::field::Empty,
        elapsed_ms = tracing::field::Empty,
        pull_ms = tracing::field::Empty,
        outcome = tracing::field::Empty,
    ))]
    async fn wait_ready(&self, name: &str) -> Result<()> {
        let started = Instant::now();
        let pull_cap = pull_timeout();
        let ready_cap = provision_timeout();
        let mut pull_done_at: Option<Instant> = None;
        let mut client = self.poll_client();
        let mut attempts: u64 = 0;

        let (outcome, result) = loop {
            attempts += 1;
            let status =
                match client
                    .get_sandbox(scoped(GetSandboxRequest {
                        name: name.to_string(),
                        ..Default::default()
                    }))
                    .await
                {
                    Ok(resp) => resp.into_inner().sandbox.and_then(|s| s.status),
                    Err(s) => {
                        break (
                            POLL_ERROR,
                            Err(GrpcError::rpc(format!(
                                "get_sandbox({name}) while waiting for ready"
                            ))(s)
                            .into()),
                        );
                    }
                };
            let phase = status.as_ref().map_or(0, |s| s.phase);
            if pull_done_at.is_none()
                && status
                    .as_ref()
                    .is_some_and(|s| pull_complete(&s.conditions))
            {
                let now = Instant::now();
                pull_done_at = Some(now);
                tracing::Span::current().record(
                    "pull_ms",
                    u64::try_from((now - started).as_millis()).unwrap_or(u64::MAX),
                );
            }
            match SandboxPhase::try_from(phase) {
                Ok(SandboxPhase::Ready) => break (POLL_READY, Ok(())),
                Ok(SandboxPhase::Error) => {
                    break (
                        POLL_ERROR,
                        Err(GrpcError::SandboxErrorPhase {
                            name: name.to_owned(),
                        }
                        .into()),
                    );
                }
                _ => {}
            }
            if Instant::now() >= ready_deadline(started, pull_done_at, pull_cap, ready_cap) {
                let stage = match pull_done_at {
                    None => ReadyStage::PullIncomplete {
                        seconds: started.elapsed().as_secs(),
                    },
                    Some(t) => ReadyStage::AfterPull {
                        seconds: t.elapsed().as_secs(),
                    },
                };
                break (
                    POLL_TIMEOUT,
                    Err(GrpcError::SandboxNotReady {
                        name: name.to_owned(),
                        stage,
                    }
                    .into()),
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };

        record_poll_summary(attempts, started, outcome);
        result
    }

    /// Delete the sandbox by name (`DeleteSandbox`). Idempotent: a missing sandbox is success
    /// (the RPC reports it as `deleted: false` or a NotFound status, both swallowed here); only
    /// other failures surface.
    #[tracing::instrument(skip_all, fields(rpc = "delete_sandbox", sandbox = name))]
    pub async fn delete_sandbox(&self, name: &str) -> Result<()> {
        let mut client = self.client();
        match client
            .delete_sandbox(scoped(DeleteSandboxRequest {
                name: name.to_string(),
                ..Default::default()
            }))
            .await
        {
            Ok(_) => Ok(()),
            Err(s) if s.code() == tonic::Code::NotFound => Ok(()),
            Err(s) => Err(GrpcError::rpc(format!("delete_sandbox({name})"))(s).into()),
        }
    }

    /// Poll until the sandbox is actually GONE (`GetSandbox` returns NotFound). Deletion is
    /// asynchronous (finalizers, pod teardown), so a delete followed by an immediate create races
    /// the terminating CR and loses with "already exists" — once leaked, that collision burned
    /// every remaining iteration of a run. Bounded by the same provisioning timeout as
    /// [`Gateway::wait_ready`].
    #[tracing::instrument(skip_all, fields(rpc = "wait_deleted", sandbox = name))]
    pub async fn wait_deleted(&self, name: &str) -> Result<()> {
        let deadline = Instant::now() + provision_timeout();
        let mut client = self.poll_client();
        loop {
            match client
                .get_sandbox(scoped(GetSandboxRequest {
                    name: name.to_string(),
                    ..Default::default()
                }))
                .await
            {
                Err(s) if s.code() == tonic::Code::NotFound => return Ok(()),
                Err(s) => {
                    return Err(GrpcError::rpc(format!(
                        "get_sandbox({name}) while waiting for delete"
                    ))(s)
                    .into());
                }
                Ok(_) => {}
            }
            if Instant::now() >= deadline {
                return Err(GrpcError::SandboxStillExists {
                    name: name.to_owned(),
                    seconds: provision_timeout().as_secs(),
                }
                .into());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// A deployment variable holding JSON, `None` when unset.
fn env_json<T: serde::de::DeserializeOwned>(name: &str) -> Result<Option<T>> {
    match std::env::var(name) {
        Ok(raw) => serde_json::from_str(&raw)
            .map(Some)
            .with_context(|| format!("parsing {name}")),
        Err(_) => Ok(None),
    }
}

/// The Kubernetes driver config one sandbox is created with, wrapped under the driver's name as
/// the public API takes it: the deployment's DNS-dark host aliases (rendered as pod hostAliases),
/// the pack's node selector, where the deployment schedules GPU sandboxes when this one asks for
/// GPUs (its selector keys win over the pack's), and the pack's CPU and memory as the agent
/// container's requests and limits. `None` when there is nothing to say.
fn sandbox_driver_config(
    host_aliases: &BTreeMap<String, String>,
    gpu: &crate::openshell::placement::GpuPlacement,
    resources: &crate::manifest::SandboxResources,
) -> Result<Option<Struct>> {
    let mut pod = serde_json::Map::new();
    if !host_aliases.is_empty() {
        pod.insert("host_aliases".into(), serde_json::to_value(host_aliases)?);
    }
    let mut node_selector = resources.node_selector.clone();
    if resources.gpus > 0 {
        node_selector.extend(gpu.node_selector.clone());
        if !gpu.tolerations.is_empty() {
            pod.insert(
                "tolerations".into(),
                serde_json::to_value(&gpu.tolerations)?,
            );
        }
        if let Some(runtime_class) = &gpu.runtime_class_name {
            pod.insert("runtime_class_name".into(), runtime_class.clone().into());
        }
    }
    if !node_selector.is_empty() {
        pod.insert("node_selector".into(), serde_json::to_value(node_selector)?);
    }
    let quantities: BTreeMap<&str, &str> = [("cpu", &resources.cpu), ("memory", &resources.memory)]
        .into_iter()
        .filter_map(|(name, q)| q.as_ref().map(|q| (name, q.as_str())))
        .collect();

    let mut kubernetes = serde_json::Map::new();
    if !pod.is_empty() {
        kubernetes.insert("pod".into(), serde_json::Value::Object(pod));
    }
    if !quantities.is_empty() {
        kubernetes.insert(
            "containers".into(),
            serde_json::json!({"agent": {"resources": {"requests": quantities, "limits": quantities}}}),
        );
    }
    if kubernetes.is_empty() {
        return Ok(None);
    }
    check_driver_config(&kubernetes)?;
    let wrapped = serde_json::Map::from_iter([(
        "kubernetes".to_string(),
        serde_json::Value::Object(kubernetes),
    )]);
    Ok(Some(openshell_core::proto_struct::json_object_to_struct(
        wrapped,
    )?))
}

/// The `driver_config` fields crucible may send: placement and the agent container's resources.
/// Volumes, volume mounts, and priority classes never leave this process, whoever asks.
const DRIVER_CONFIG_POD_FIELDS: &[&str] = &[
    "host_aliases",
    "node_selector",
    "tolerations",
    "runtime_class_name",
];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("driver_config field {0} is not one crucible sends")]
pub struct DriverConfigFieldRefused(pub String);

/// Refuse a kubernetes `driver_config` holding anything outside [`DRIVER_CONFIG_POD_FIELDS`] and
/// `containers.agent.resources`.
fn check_driver_config(
    kubernetes: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), DriverConfigFieldRefused> {
    let refuse = |path: String| Err(DriverConfigFieldRefused(path));
    for (key, value) in kubernetes {
        match (key.as_str(), value) {
            ("pod", serde_json::Value::Object(pod)) => {
                if let Some(field) = pod
                    .keys()
                    .find(|f| !DRIVER_CONFIG_POD_FIELDS.contains(&f.as_str()))
                {
                    return refuse(format!("pod.{field}"));
                }
            }
            ("containers", serde_json::Value::Object(containers)) => {
                for (name, container) in containers {
                    let fields = container.as_object().map(|c| c.keys().collect::<Vec<_>>());
                    match (name.as_str(), fields) {
                        ("agent", Some(fields)) => {
                            if let Some(field) = fields.into_iter().find(|f| *f != "resources") {
                                return refuse(format!("containers.agent.{field}"));
                            }
                        }
                        _ => return refuse(format!("containers.{name}")),
                    }
                }
            }
            (other, _) => return refuse(other.to_string()),
        }
    }
    Ok(())
}

/// The domain's declared paths ADDED to openshell's restrictive default, or `None` when it declared
/// none (the gateway then applies that same default itself).
///
/// Extending rather than authoring is load-bearing: the default is what grants `/usr`, `/etc`,
/// `/proc` and, critically, read-write `/dev/null`. A policy listing only the domain's paths takes
/// those away and the sandbox breaks before it runs anything — bash cannot initialize without
/// `/dev/null`, so every tool call fails with a shell that never started.
fn sandbox_filesystem_policy(read_only_paths: &[String], gpus: u32) -> Option<SandboxPolicy> {
    if read_only_paths.is_empty() && gpus == 0 {
        return None;
    }
    let mut policy = openshell_policy::restrictive_default_policy();
    let filesystem = policy
        .filesystem
        .get_or_insert_with(FilesystemPolicy::default);
    filesystem.include_workdir = true;
    for path in read_only_paths {
        if !filesystem.read_only.contains(path) {
            filesystem.read_only.push(path.clone());
        }
    }
    if gpus > 0 {
        grant_gpu_paths(filesystem);
    }
    Some(policy)
}

/// Device nodes take their host index, so a one-GPU sandbox may see only `/dev/nvidia5`.
const MAX_GPU_DEVICE_INDEX: u32 = 16;

/// The paths openshell's supervisor grants a GPU workload, which its kubernetes driver never
/// requests. Absent paths are skipped under the default's best-effort landlock compatibility.
fn grant_gpu_paths(filesystem: &mut FilesystemPolicy) {
    let read_write = [
        "/dev/nvidiactl",
        "/dev/nvidia-uvm",
        "/dev/nvidia-uvm-tools",
        "/dev/nvidia-modeset",
        "/proc",
    ]
    .map(String::from)
    .into_iter()
    .chain((0..MAX_GPU_DEVICE_INDEX).map(|i| format!("/dev/nvidia{i}")));
    for path in read_write {
        filesystem.read_only.retain(|p| *p != path);
        if !filesystem.read_write.contains(&path) {
            filesystem.read_write.push(path);
        }
    }
    let persistenced = "/run/nvidia-persistenced".to_string();
    if !filesystem.read_only.contains(&persistenced) {
        filesystem.read_only.push(persistenced);
    }
}

#[cfg(test)]
mod tests {
    use crate::openshell::grpc::in_process::FakeGateway;
    use crate::openshell::grpc::sandbox::*;
    use crate::openshell::grpc::*;

    /// The sandbox is landlock-confined to its workdir, so a domain that ships a pipeline or a
    /// toolbox elsewhere in the image must declare those paths or the agent gets `Permission
    /// denied` on files it can plainly see. The filesystem half is static (the gateway rejects
    /// changing it later), so it has to ride the create request, and `include_workdir` must survive
    /// — dropping it would take the agent's own workspace with it.
    #[test]
    fn declared_paths_ride_the_create_request_as_a_static_filesystem_policy() {
        let policy = sandbox_filesystem_policy(
            &[
                "/opt/ai_auto_analyze".to_string(),
                "/opt/crucible-tools".to_string(),
            ],
            0,
        )
        .expect("declared paths must produce a policy");
        let fs = policy.filesystem.expect("filesystem half is set");
        assert!(fs.include_workdir, "the workspace must stay writable");
        for declared in ["/opt/ai_auto_analyze", "/opt/crucible-tools"] {
            assert!(
                fs.read_only.iter().any(|p| p == declared),
                "declared path {declared} must be readable: {:?}",
                fs.read_only
            );
        }
        // The default's paths must survive. /dev/null especially: without it the sandbox's shell
        // cannot initialize, so every tool call fails before it runs.
        assert!(
            fs.read_write.iter().any(|p| p == "/dev/null"),
            "/dev/null must stay read-write: {:?}",
            fs.read_write
        );
        for base in ["/usr", "/etc", "/proc"] {
            assert!(
                fs.read_only.iter().any(|p| p == base),
                "default path {base} must survive: {:?}",
                fs.read_only
            );
        }
        assert!(
            policy.network_policies.is_empty(),
            "egress is merged in later; creating must not assert a network half"
        );
    }

    /// No declared paths -> no policy at all, so the sandbox keeps the gateway's default rather
    /// than a crucible-authored one that happens to be empty.
    #[test]
    fn no_declared_paths_sends_no_policy() {
        assert!(sandbox_filesystem_policy(&[], 0).is_none());
    }

    #[test]
    fn gpu_sandbox_can_open_its_devices() {
        let policy = sandbox_filesystem_policy(&[], 1).expect("a GPU sandbox carries a policy");
        let fs = policy.filesystem.expect("filesystem half is set");
        assert!(fs.include_workdir);
        for rw in [
            "/dev/nvidiactl",
            "/dev/nvidia-uvm",
            "/dev/nvidia-uvm-tools",
            "/dev/nvidia-modeset",
            "/dev/nvidia0",
            "/dev/nvidia7",
            "/dev/nvidia15",
            "/proc",
            "/dev/null",
        ] {
            assert!(
                fs.read_write.iter().any(|p| p == rw),
                "{rw}: {:?}",
                fs.read_write
            );
        }
        assert!(
            !fs.read_only.iter().any(|p| p == "/proc"),
            "/proc must not be listed read-only as well: {:?}",
            fs.read_only
        );
        assert!(fs.read_only.iter().any(|p| p == "/run/nvidia-persistenced"));
        assert!(fs.read_only.iter().any(|p| p == "/usr"));
        assert!(fs.read_only.len() + fs.read_write.len() <= 256);
    }

    #[test]
    fn cpu_sandbox_gets_no_gpu_paths() {
        let policy = sandbox_filesystem_policy(&["/opt/x".to_string()], 0).expect("policy");
        let fs = policy.filesystem.expect("filesystem half is set");
        assert!(!fs.read_write.iter().any(|p| p.starts_with("/dev/nvidia")));
        assert!(!fs.read_write.iter().any(|p| p == "/proc"));
    }

    fn gpu_placement() -> crate::openshell::placement::GpuPlacement {
        serde_json::from_value(serde_json::json!({
            "node_selector": {"nvidia.com/gpu.present": "true"},
            "tolerations": [{"key": "nvidia.com/gpu", "operator": "Exists", "effect": "NoSchedule"}],
            "runtime_class_name": "nvidia",
        }))
        .expect("placement")
    }

    fn resources(toml: &str) -> crate::manifest::SandboxResources {
        toml::from_str(toml).expect("resources")
    }

    #[test]
    fn sandbox_host_aliases_are_wrapped_for_the_kubernetes_driver() {
        let aliases = BTreeMap::from([("maas.example.com".to_string(), "10.0.0.8".to_string())]);
        let config = sandbox_driver_config(&aliases, &gpu_placement(), &resources(""))
            .expect("config")
            .expect("configured aliases produce driver config");
        let value = openshell_core::proto_struct::struct_to_json_value(&config);
        assert_eq!(
            value,
            serde_json::json!({"kubernetes": {"pod": {"host_aliases": {"maas.example.com": "10.0.0.8"}}}}),
            "a sandbox that asks for no GPUs is not steered onto GPU nodes"
        );
    }

    #[test]
    fn a_sandbox_asking_for_gpus_lands_where_the_deployment_puts_them() {
        let aliases = BTreeMap::from([("maas.example.com".to_string(), "10.0.0.8".to_string())]);
        let config = sandbox_driver_config(
            &aliases,
            &gpu_placement(),
            &resources("gpus = 1\ncpu = \"8\"\nmemory = \"32Gi\""),
        )
        .expect("config")
        .expect("a GPU sandbox has driver config");
        let value = openshell_core::proto_struct::struct_to_json_value(&config);
        assert_eq!(
            value,
            serde_json::json!({"kubernetes": {
                "pod": {
                    "host_aliases": {"maas.example.com": "10.0.0.8"},
                    "node_selector": {"nvidia.com/gpu.present": "true"},
                    "tolerations": [{"key": "nvidia.com/gpu", "operator": "Exists", "effect": "NoSchedule"}],
                    "runtime_class_name": "nvidia",
                },
                "containers": {"agent": {"resources": {
                    "requests": {"cpu": "8", "memory": "32Gi"},
                    "limits": {"cpu": "8", "memory": "32Gi"},
                }}},
            }})
        );
    }

    /// A pack picks its nodes by label; on a GPU sandbox the deployment's placement is added, and
    /// where both name the same label the deployment's value holds.
    #[test]
    fn a_packs_node_selector_passes_through_under_the_deployments() {
        let h100 = "[node_selector]\n\"nvidia.com/gpu.product\" = \"NVIDIA-H100-80GB-HBM3\"\n\
                    \"nvidia.com/gpu.present\" = \"false\"";
        let value = |toml: &str| {
            let config =
                sandbox_driver_config(&BTreeMap::new(), &gpu_placement(), &resources(toml))
                    .expect("config")
                    .expect("a selector produces driver config");
            openshell_core::proto_struct::struct_to_json_value(&config)
        };
        assert_eq!(
            value(h100)["kubernetes"],
            serde_json::json!({"pod": {"node_selector": {
                "nvidia.com/gpu.product": "NVIDIA-H100-80GB-HBM3",
                "nvidia.com/gpu.present": "false",
            }}}),
            "without GPUs the pack's selector is the whole placement"
        );
        let pod = &value(&format!("gpus = 1\n{h100}"))["kubernetes"]["pod"];
        assert_eq!(
            pod["node_selector"],
            serde_json::json!({
                "nvidia.com/gpu.product": "NVIDIA-H100-80GB-HBM3",
                "nvidia.com/gpu.present": "true",
            })
        );
        assert_eq!(pod["runtime_class_name"], "nvidia");
    }

    #[test]
    fn nothing_declared_sends_no_driver_config() {
        assert!(
            sandbox_driver_config(&BTreeMap::new(), &gpu_placement(), &resources(""))
                .expect("config")
                .is_none()
        );
        let config = sandbox_driver_config(
            &BTreeMap::new(),
            &crate::openshell::placement::GpuPlacement::default(),
            &resources("gpus = 2"),
        )
        .expect("config");
        assert!(
            config.is_none(),
            "a GPU count rides the spec; with no placement there is no driver config to send"
        );
    }

    fn condition(r#type: &str, status: &str, reason: &str) -> SandboxCondition {
        SandboxCondition {
            r#type: r#type.to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
            message: String::new(),
            transition_time: None,
        }
    }

    /// No conditions at all is the shape a driver that reports nothing produces: no evidence, so
    /// the wait must stay on the pull cap rather than assume the image landed.
    #[test]
    fn pull_complete_needs_evidence() {
        assert!(!pull_complete(&[]));
        assert!(!pull_complete(&[condition(
            "PodScheduled",
            "True",
            "Scheduled"
        )]));
        assert!(!pull_complete(&[condition("Ready", "False", "Pulling")]));
        assert!(!pull_complete(&[condition(
            "ContainersReady",
            "Unknown",
            ""
        )]));
    }

    /// Kubelet's spelling of the reason is passed through by the driver, so matching is
    /// case-insensitive on the whole pull/start/create family.
    #[test]
    fn pull_complete_reads_pull_reasons_case_insensitively() {
        for reason in ["Pulled", "pulled", "PULLED", "Started", "Created"] {
            assert!(
                pull_complete(&[condition("Whatever", "False", reason)]),
                "reason {reason} proves the image is on the node"
            );
        }
    }

    /// A running container implies a finished pull even when no reason survived the driver's
    /// translation, but only when the condition is actually true.
    #[test]
    fn pull_complete_reads_container_readiness_types() {
        assert!(pull_complete(&[condition("ContainersReady", "True", "")]));
        assert!(pull_complete(&[condition("Ready", "True", "")]));
        assert!(!pull_complete(&[condition("Ready", "false", "")]));
        assert!(!pull_complete(&[condition("ContainersReady", "False", "")]));
    }

    #[test]
    fn ready_deadline_without_evidence_is_the_pull_cap() {
        let started = Instant::now();
        let cap = Duration::from_secs(1800);
        assert_eq!(
            ready_deadline(started, None, cap, Duration::from_secs(300)),
            started + cap
        );
    }

    #[test]
    fn ready_deadline_after_early_evidence_is_the_ready_cap_from_the_pull() {
        let started = Instant::now();
        let pull = started + Duration::from_secs(60);
        assert_eq!(
            ready_deadline(
                started,
                Some(pull),
                Duration::from_secs(1800),
                Duration::from_secs(300)
            ),
            pull + Duration::from_secs(300)
        );
    }

    /// Evidence arriving just under the pull cap must not push the wait past it: a sandbox that
    /// pulls for 29 minutes still has to fail by 30, not by 35.
    #[test]
    fn ready_deadline_never_exceeds_the_pull_cap() {
        let started = Instant::now();
        let pull_cap = Duration::from_secs(1800);
        let pull = started + Duration::from_secs(1790);
        assert_eq!(
            ready_deadline(started, Some(pull), pull_cap, Duration::from_secs(300)),
            started + pull_cap
        );
    }

    #[test]
    fn ready_deadline_with_a_zero_ready_cap_expires_at_the_pull() {
        let started = Instant::now();
        let pull = started + Duration::from_secs(5);
        assert_eq!(
            ready_deadline(
                started,
                Some(pull),
                Duration::from_secs(1800),
                Duration::ZERO
            ),
            pull
        );
    }

    #[test]
    fn pull_timeout_defaults_to_thirty_minutes_and_honors_the_env() {
        let _guard = crate::test_support::env_lock();
        unsafe {
            std::env::remove_var("OPENSHELL_PULL_TIMEOUT");
        }
        assert_eq!(pull_timeout(), Duration::from_secs(1800));
        unsafe {
            std::env::set_var("OPENSHELL_PULL_TIMEOUT", "42");
        }
        let overridden = pull_timeout();
        // A garbage value falls back to the default rather than failing the turn.
        unsafe {
            std::env::set_var("OPENSHELL_PULL_TIMEOUT", "soon");
        }
        let garbage = pull_timeout();
        unsafe {
            std::env::remove_var("OPENSHELL_PULL_TIMEOUT");
        }
        assert_eq!(overridden, Duration::from_secs(42));
        assert_eq!(garbage, Duration::from_secs(1800));
    }

    /// Drive `Gateway::create_sandbox` against a real gRPC server on a loopback port and return
    /// the create's outcome plus every name the server was asked to delete.
    fn create_against(
        create: Result<&'static str, tonic::Code>,
        phase: SandboxPhase,
    ) -> (Result<Option<String>>, Vec<String>) {
        let _guard = crate::test_support::env_lock();
        let fake = FakeGateway::new().creating(create).in_phase(phase);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(async {
            let gw = fake.serve().await;
            gw.create_sandbox(
                "ci-leak",
                None,
                &[],
                &[],
                &[],
                &crate::manifest::SandboxResources::default(),
            )
            .await
        });
        (result, fake.deleted())
    }

    #[test]
    fn a_sandbox_that_reaches_error_is_deleted() {
        let (result, deleted) = create_against(Ok("sbx-1"), SandboxPhase::Error);
        let err = result.expect_err("an Error-phase sandbox must fail the create");
        assert!(
            matches!(
                err.downcast_ref::<GrpcError>(),
                Some(GrpcError::SandboxErrorPhase { name }) if name == "ci-leak"
            ),
            "{err:#}"
        );
        assert_eq!(deleted, ["ci-leak"]);
    }

    #[test]
    fn a_refused_create_rpc_still_deletes_the_name() {
        let (result, deleted) = create_against(Err(tonic::Code::Unavailable), SandboxPhase::Ready);
        assert!(result.is_err());
        assert_eq!(deleted, ["ci-leak"]);
    }

    #[test]
    fn a_ready_sandbox_is_kept_and_its_id_returned() {
        let (result, deleted) = create_against(Ok("sbx-1"), SandboxPhase::Ready);
        assert_eq!(result.unwrap().as_deref(), Some("sbx-1"));
        assert!(deleted.is_empty(), "{deleted:?}");
    }

    #[test]
    fn a_create_answered_without_an_id_is_kept_without_one() {
        let (result, deleted) = create_against(Ok(""), SandboxPhase::Ready);
        assert_eq!(result.unwrap(), None);
        assert!(deleted.is_empty(), "{deleted:?}");
    }

    #[test]
    fn driver_config_carries_only_placement_and_agent_resources() {
        let resources = crate::manifest::SandboxResources {
            gpus: 1,
            cpu: Some(crate::manifest::Quantity::try_from("2".to_string()).unwrap()),
            memory: Some(crate::manifest::Quantity::try_from("4Gi".to_string()).unwrap()),
            node_selector: BTreeMap::from([("pool".to_string(), "gpu".to_string())]),
        };
        let gpu = crate::openshell::placement::GpuPlacement {
            node_selector: BTreeMap::from([(
                "nvidia.com/gpu.present".to_string(),
                "true".to_string(),
            )]),
            tolerations: vec![k8s_openapi::api::core::v1::Toleration {
                key: Some("nvidia.com/gpu".into()),
                operator: Some("Exists".into()),
                ..Default::default()
            }],
            runtime_class_name: Some("nvidia".into()),
        };
        let aliases = BTreeMap::from([("svc.example".to_string(), "10.0.0.9".to_string())]);
        let built = sandbox_driver_config(&aliases, &gpu, &resources)
            .unwrap()
            .expect("a config");
        let json = openshell_core::proto_struct::struct_to_json_object(&built);
        let kubernetes = json["kubernetes"].as_object().expect("kubernetes table");
        check_driver_config(kubernetes)
            .expect("everything crucible builds passes its own allowlist");
        assert_eq!(
            kubernetes["pod"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            [
                "host_aliases",
                "node_selector",
                "runtime_class_name",
                "tolerations"
            ]
        );
    }

    #[test]
    fn driver_config_volumes_mounts_and_priority_classes_are_refused() {
        let cases = [
            (serde_json::json!({"volumes": []}), "volumes"),
            (
                serde_json::json!({"pod": {"priority_class_name": "x"}}),
                "pod.priority_class_name",
            ),
            (
                serde_json::json!({"containers": {"agent": {"volume_mounts": []}}}),
                "containers.agent.volume_mounts",
            ),
            (
                serde_json::json!({"containers": {"sidecar": {}}}),
                "containers.sidecar",
            ),
        ];
        for (config, field) in cases {
            let map = config.as_object().unwrap().clone();
            assert_eq!(
                check_driver_config(&map),
                Err(DriverConfigFieldRefused(field.to_string())),
                "{config}"
            );
        }
    }
}
