use crate::deploy::profile::DeployProfile;
use crate::deploy::render::pod::{downward, env_var};
use crate::deploy::render::{DigestResolver, pin_image};
use crate::manifest::agent::AgentCfg;
use crate::manifest::{DeployCfg, Manifest};
use crate::openshell::gateway::{AWS_WEB_IDENTITY_TOKEN_PATH, ComputeDriver, POD_IP_ENV};
use anyhow::{Context, Result};
use crucible_contract::driver_env::SandboxDriverEnv;
use crucible_contract::pack_tree::{DELIVERY_BUDGET_BYTES, PackFilePath, encode_tarball, walk_dir};
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::api::rbac::v1 as rbac;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

mod buildit;
mod env;
mod loop_pod;
mod netpol;
mod roles;
mod wrapper;

#[derive(Debug, thiserror::Error)]
#[error(
    "{name}: rendering a single-domain manifest needs a [deploy] block (deploy_name and/or \
     buildah); add one, or run this domain as part of a composite instead"
)]
struct MissingDeployBlock {
    name: String,
}

/// What the loop-pod render refuses: an unimplemented topology, and the two pack-delivery
/// limits that would otherwise produce a ConfigMap the API server rejects.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error(
        "pack dir {} has no files to deliver (expected at least crucible.toml)",
        .path.display()
    )]
    EmptyPackDir { path: std::path::PathBuf },
    #[error(
        "pack at {} delivers {bytes} gzipped bytes, over the {DELIVERY_BUDGET_BYTES}-byte \
         delivery budget; shrink the pack",
        .path.display()
    )]
    PackOverDeliveryBudget {
        path: std::path::PathBuf,
        bytes: usize,
    },
    #[error("the openshell-loop deploy template needs [agent].sandbox_image (the agent's sandbox)")]
    MissingSandboxImage,
    #[error(
        "a rerun pod fetches its parent's evidence from the controller, and this profile names no \
         [cluster].ingest_url to reach it"
    )]
    RerunNeedsControllerUrl,
}

/// In-pod paths fixed by the openshell-loop template (the volume mounts the renderer always emits).
const KUBECONFIG_PATH: &str = "/etc/kube/kubeconfig";
const PUSH_AUTHFILE_PATH: &str = "/etc/quay/push.json";
pub(crate) const PULL_AUTHFILE_PATH: &str = "/etc/containers/auth.json";
pub(crate) const FORGE_STORAGE_ROOT: &str = "/var/lib/forge";
pub(crate) const KUBE_API_DIR: &str = "/var/run/kube";
pub(crate) const KUBECONFIG_DIR: &str = "/etc/kube";
pub(crate) const PUSH_AUTHFILE_DIR: &str = "/etc/quay";
/// The `crucible ps` selector every rendered loop pod carries, so listing needs no per-domain wiring.
/// The shared `key=value` literal lives in `crucible-contract` (both crates select on it).
pub use crucible_contract::MANAGED_BY_SELECTOR as MANAGED_BY_LABEL;
/// Mount + file for the IRSA web-identity token (publish-on-keep, the gateway's sandbox role).
pub(crate) const AWS_TOKEN_DIR: &str = "/var/run/secrets/aws";
const AWS_TOKEN_PATH: &str = AWS_WEB_IDENTITY_TOKEN_PATH;

/// Options that vary per render invocation (not per cluster). `Default` is a manual
/// `crucible deploy render`: one iteration, no budget, no pin, baked domain, the loop.
#[derive(Clone)]
pub struct RenderOpts {
    /// Agent iterations the wrapper runs. The controller passes its `run_iterations` knob; a manual
    /// `crucible deploy render` defaults to 1.
    pub iterations: u32,
    /// Cumulative agent-cost ceiling in USD the wrapper passes as `--max-cost` (0 = unlimited). The
    /// controller passes its `run_max_cost` knob so a dispatched run has a real budget; a manual
    /// render defaults to 0.
    pub max_cost: f64,
    /// Resolve image tags to `@sha256:…` through this resolver (the footgun fix). `None` emits the
    /// tag verbatim, for an air-gapped render where the registry isn't reachable.
    pub digests: Option<Arc<dyn DigestResolver>>,
    /// Publish-on-keep single-repo fork (`owner/repo`): the loop opens its kept-commits draft PR here.
    /// The controller passes its per-repo default so a dispatched run publishes; a manual render leaves
    /// it `None` (no `--pr-repo`, so `crucible run` opens no PR unless the manifest's `[publish] pr_repo`
    /// names one).
    pub pr_repo: Option<String>,
    /// Pack delivery: the manifest being rendered is a controller-drafted PACK on the
    /// state PVC, NOT a domain baked into the loop image. `Some` makes the render (a) emit a ConfigMap
    /// document carrying every pack file, and (b) grow the pod an init-container that stages that
    /// ConfigMap into a writable emptyDir at the in-pod domain path the wrapper resolves, so `crucible
    /// run` finds the manifest the image never baked. `None` is a baked-domain render (the gitops path):
    /// no ConfigMap, byte-identical output to before this feature. This is an explicit flag, not a
    /// path-sniff, so the ONLY caller that gets pack delivery is the one that means it (the controller's
    /// run dispatch); a human `crucible deploy render` of a baked domain stays unchanged.
    pub pack: Option<PackDelivery>,
    /// Explicit fleet-file path (`--clusters`), overriding the `clusters.toml` sibling of the
    /// profile. `None` = the sibling, when it exists.
    pub clusters_file: Option<std::path::PathBuf>,
    /// The agent harness the loop runs, rendered as `--harness=<h>` into the wrapper's `crucible`
    /// invocation. `None` emits no flag, the loop keeps the manifest's `[agent].harness`.
    pub harness: Option<crate::knobs::Harness>,
    /// The model the loop runs, rendered as `--model=<m>` into the wrapper's `crucible` invocation.
    /// `None` emits no flag, the loop derives the model from the resolved harness.
    pub model: Option<String>,
    /// Playbook launch: the wrapper runs `crucible plan run` over the manifest's `[workflow]` rather
    /// than the agent loop. `None` renders the loop.
    pub playbook: Option<PlaybookLaunch>,
    /// The platform of the cluster rendered for, over `[cluster] platform`: a render does not ask
    /// the cluster.
    pub platform: Option<forge::fleet::Platform>,
    pub cluster: Option<String>,
}

impl Default for RenderOpts {
    fn default() -> Self {
        Self {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        }
    }
}

/// The knobs the controller supplies for a pack render (see [`RenderOpts::pack`]).
#[derive(Debug, Clone)]
pub struct PackDelivery {
    /// The ConfigMap object name, the controller owns it (run-unique, derived from the pod name), and
    /// it is used for BOTH the emitted ConfigMap's `metadata.name` AND the pod volume that references
    /// it, so the two never drift. The controller creates the CM under exactly this name and owner-refs
    /// it to the created pod for cascade GC.
    pub configmap_name: String,
    /// The run's name, in place of the pack directory's. A delivered pack is unpacked under a
    /// fixed directory name, so without this every run renders under the same name and shares
    /// its state subtree and claim.
    pub run_name: String,
    /// Per-run files that are not pack content (steering, a schedule's cursor file). They ride
    /// their own ConfigMap key and `pack-stage` writes them over the extracted pack, so the pack
    /// key holds exactly the pack's tree.
    pub inputs: BTreeMap<PackFilePath, Vec<u8>>,
}

/// Terminal multiplexer wired into a playbook runner pod for live attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractiveMux {
    Tmux,
    Rex { port: u16 },
}

/// The knobs a playbook launch supplies (see [`RenderOpts::playbook`]).
#[derive(Debug, Clone)]
pub struct PlaybookLaunch {
    pub max_time: crate::duration::MaxTime,
    pub max_cost: f64,
    pub params: BTreeMap<String, String>,
    /// The manifest variant the run reads; the base manifest when `None`.
    pub variant: Option<crate::manifest::variant::VariantName>,
    /// The finished run this launch reruns, fetched from the controller.
    pub rerun: Option<RerunLaunch>,
    pub interactive_mux: Option<InteractiveMux>,
}

/// A rerun launch: the parent run's controller id, and the tasks dispatched again.
#[derive(Debug, Clone)]
pub struct RerunLaunch {
    pub parent: String,
    pub from: Vec<String>,
}

/// The in-pod init-container mount where the pack ConfigMap is projected (read-only) before it is
/// staged into the writable domain dir.
const PACK_SRC_DIR: &str = "/opt/crucible/pack-src";
/// The pod-volume name for the pack ConfigMap (the tarball `pack-stage` extracts).
const PACK_CM_VOLUME: &str = "pack-cm";
/// The pod-volume name for the writable emptyDir the pack is staged into (the domain dir the wrapper
/// resolves). Read-write: the loop writes `STEER.md`, `state/`, and the cloned workspace INTO the
/// manifest dir, so a bare read-only ConfigMap mount would break it; extracting the tarball here is
/// what makes the whole tree writable while still frozen-inject honest (see `command_judge`'s re-copy).
const PACK_WORKDIR_VOLUME: &str = "pack-workdir";
/// The pack ConfigMap key holding the pack's gzipped tar, which `pack-stage` extracts into the
/// domain dir.
pub const PACK_TARBALL_KEY: &str = "pack.tar.gz";
/// The emptyDir `buildit-bin` copies `[buildit] image`'s binary into, and the loop container's
/// read-only mount of it, first on its PATH.
const BUILDIT_BIN_VOLUME: &str = "buildit-bin";
pub const BUILDIT_BIN_DIR: &str = "/opt/crucible/buildit/bin";
/// The pack ConfigMap key holding [`PackDelivery::inputs`] as a gzipped tar, present only when
/// there are inputs.
pub const RUN_INPUTS_KEY: &str = "inputs.tar.gz";

/// POSIX single-quote one argv element for the `/bin/sh -c` wrapper.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The renderer's manifest-derived inputs.
pub struct RenderInput<'a> {
    /// The k8s object name (pod `<name>-loop`, the `issue` label, the RBAC's target-namespace binding).
    /// The composite's `[composite].name` for a composite (may differ from its domain directory, e.g.
    /// an issue overlay); the domain directory name for a single domain.
    pub name: &'a str,
    pub agent: &'a AgentCfg,
    /// One deploy target per component (a single domain contributes exactly one, itself).
    pub deploy_targets: Vec<DeployCfg>,
    /// The manifest's `[workspace].dir`. Its basename decides the IN-SANDBOX workspace path
    /// (`/sandbox/<basename>`, the openshell driver's upload rule), projected as
    /// BROKER_SANDBOX_WORKDIR so the broker's live-sandbox pull targets the real tree.
    pub workspace_dir: &'a str,
    /// The `[mcp]` servers the loop pod starts, one ingress port apiece.
    pub mcp: &'a BTreeMap<String, crate::manifest::McpCfg>,
    pub interactive_playbook: bool,
}

impl<'a> RenderInput<'a> {
    /// Project a plain single-domain manifest: a degenerate composite of one component (itself), so
    /// it needs its own `[deploy]` block naming that one target.
    pub fn from_manifest(manifest: &'a Manifest, name: &'a str) -> Result<Self> {
        let deploy = manifest.deploy.as_ref().ok_or_else(|| MissingDeployBlock {
            name: name.to_owned(),
        })?;
        Ok(Self::with_deploy_targets(
            manifest,
            name,
            vec![deploy.clone()],
        ))
    }

    /// Project a manifest launched as a playbook: `plan run` builds and deploys nothing, so
    /// `[deploy]` is optional and its targets are whatever the manifest happens to declare.
    pub fn from_playbook_manifest(manifest: &'a Manifest, name: &'a str) -> Self {
        Self::with_deploy_targets(manifest, name, manifest.deploy.iter().cloned().collect())
    }

    fn with_deploy_targets(
        manifest: &'a Manifest,
        name: &'a str,
        deploy_targets: Vec<DeployCfg>,
    ) -> Self {
        Self {
            name,
            agent: &manifest.agent,
            deploy_targets,
            workspace_dir: &manifest.workspace.dir,
            mcp: &manifest.mcp,
            interactive_playbook: manifest
                .workflow
                .as_ref()
                .is_some_and(crate::plan::workflow::WorkflowCfg::has_interactive_tasks),
        }
    }
}

/// Render the loop pod + RBAC as one multi-document YAML string.
pub fn render(
    input: RenderInput<'_>,
    manifest_dir: &Path,
    manifest_file: &str,
    profile: &DeployProfile,
    opts: &RenderOpts,
) -> Result<String> {
    let image = pin_image(
        opts.digests.as_deref(),
        "loop image",
        &profile.image.loop_image,
    )?;
    let buildit_image = profile
        .buildit
        .as_ref()
        .and_then(|b| b.image.as_deref())
        .map(|i| pin_image(opts.digests.as_deref(), "buildit image", i))
        .transpose()?;
    // The loop image bakes the domain pack at its DIRECTORY name, which is
    // not the composite's `[composite].name` (an issue overlay may rename it). The wrapper resolves
    // `<domains_root>/<domain-dir>`.
    let domain = manifest_dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("manifest dir has a name")?;
    // The openshell-loop template runs a sandboxed agent turn, so the sandbox image is required.
    let sandbox_image = input.agent.sandbox_image.clone();
    if sandbox_image.is_none() && opts.playbook.is_none() {
        return Err(RenderError::MissingSandboxImage.into());
    }
    let r = Renderer {
        input,
        domain,
        manifest_file,
        profile,
        opts,
        image,
        buildit_image,
        sandbox_image,
        driver: profile.cluster.sandbox_driver(),
    };

    let pod_yaml = serde_norway::to_string(&r.pod()?).context("serializing the loop pod")?;
    let rbac_yaml = serde_norway::to_string(&r.rbac()).context("serializing the RBAC")?;
    let netpol_yaml =
        serde_norway::to_string(&r.netpol()).context("serializing the NetworkPolicy")?;
    let mut out = format!("{pod_yaml}---\n{rbac_yaml}---\n{netpol_yaml}");
    // Appended, not prepended: controllers index the [pod, rbac, netpol] head layout by `kind`.
    // Apply-order within one file is irrelevant, the pod waits for its claim.
    if let Some(pvc) = r.state_pvc_doc() {
        let yaml = serde_norway::to_string(&pvc).context("serializing the state PVC")?;
        out.push_str(&format!("---\n{yaml}"));
    }
    // Under the kubernetes driver the gateway SA needs sandbox CRD RBAC + a ClusterRole for
    // tokenreviews and node reads.
    if profile.cluster.sandbox_driver() == ComputeDriver::Kubernetes {
        for obj in r.sandbox_rbac() {
            let yaml = serde_norway::to_string(&obj).context("serializing sandbox RBAC")?;
            out.push_str(&format!("---\n{yaml}"));
        }
    }
    for obj in r.dispatch_rbac() {
        let yaml = serde_norway::to_string(&obj).context("serializing dispatch RBAC")?;
        out.push_str(&format!("---\n{yaml}"));
    }
    for obj in r.buildit_rbac() {
        let yaml = serde_norway::to_string(&obj).context("serializing buildit RBAC")?;
        out.push_str(&format!("---\n{yaml}"));
    }
    for obj in r.kueue_environments_reaper_rbac() {
        let yaml =
            serde_norway::to_string(&obj).context("serializing kueue environments reaper RBAC")?;
        out.push_str(&format!("---\n{yaml}"));
    }
    if let Some(policy) = r.builder_netpol() {
        let yaml = serde_norway::to_string(&policy)
            .context("serializing the builder pods' NetworkPolicy")?;
        out.push_str(&format!("---\n{yaml}"));
    }
    if let Some(quota) = r.builder_quota() {
        let yaml =
            serde_norway::to_string(&quota).context("serializing the builder pods' quota")?;
        out.push_str(&format!("---\n{yaml}"));
    }
    if let Some((policy, binding)) = r.builder_admission()? {
        let policy = serde_norway::to_string(&policy)
            .context("serializing the builder pods' admission policy")?;
        let binding = serde_norway::to_string(&binding)
            .context("serializing the builder pods' admission policy binding")?;
        out.push_str(&format!("---\n{policy}---\n{binding}"));
    }
    // Pack delivery: append the ConfigMap carrying the pack files. Last so a baked-domain render (no
    // pack) keeps its exact three-doc [pod, rbac, netpol] layout, the controller extracts by `kind`,
    // never by index, so ordering is free here.
    if let Some(pack) = &opts.pack {
        let cm = pack_configmap(manifest_dir, pack, &profile.cluster.loop_namespace)
            .context("building the pack ConfigMap")?;
        let cm_yaml = serde_norway::to_string(&cm).context("serializing the pack ConfigMap")?;
        out.push_str(&format!("---\n{cm_yaml}"));
    }
    Ok(out)
}

/// The pack ConfigMap: a `binaryData` key holding the
/// [`crucible_contract::pack_tree::PackTree::tarball`] of the pack at `manifest_dir`, and one
/// holding the run's inputs when it has any. Fails with [`RenderError::EmptyPackDir`] when the
/// pack has no files and with [`RenderError::PackOverDeliveryBudget`] when the two tarballs
/// together are over [`DELIVERY_BUDGET_BYTES`].
fn pack_configmap(
    manifest_dir: &Path,
    pack: &PackDelivery,
    namespace: &str,
) -> Result<core::ConfigMap> {
    let tree = walk_dir(manifest_dir)
        .with_context(|| format!("reading the pack at {}", manifest_dir.display()))?
        .tree;
    if tree.is_empty() {
        return Err(RenderError::EmptyPackDir {
            path: manifest_dir.to_path_buf(),
        }
        .into());
    }
    let mut binary_data = BTreeMap::from([(
        PACK_TARBALL_KEY.to_string(),
        tree.tarball().context("encoding the pack tarball")?,
    )]);
    if !pack.inputs.is_empty() {
        binary_data.insert(
            RUN_INPUTS_KEY.to_string(),
            encode_tarball(&pack.inputs).context("encoding the run inputs")?,
        );
    }
    let delivered = binary_data.values().map(Vec::len).sum::<usize>();
    if delivered > DELIVERY_BUDGET_BYTES {
        return Err(RenderError::PackOverDeliveryBudget {
            path: manifest_dir.to_path_buf(),
            bytes: delivered,
        }
        .into());
    }
    Ok(core::ConfigMap {
        metadata: ObjectMeta {
            name: Some(pack.configmap_name.clone()),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        binary_data: Some(
            binary_data
                .into_iter()
                .map(|(key, bytes)| (key, k8s_openapi::ByteString(bytes)))
                .collect(),
        ),
        immutable: Some(true),
        ..Default::default()
    })
}

/// One render's resolved inputs, the shared context every builder method reads, so the helpers stop
/// threading the same six values through their signatures.
struct Renderer<'a> {
    input: RenderInput<'a>,
    /// The domain pack's directory name (where the loop image baked it).
    domain: &'a str,
    /// The manifest's file name (the wrapper passes it to the nested `crucible --manifest`).
    manifest_file: &'a str,
    profile: &'a DeployProfile,
    opts: &'a RenderOpts,
    /// The loop image, digest-resolved when pinning is on.
    image: String,
    /// `[buildit] image`, digest-resolved when pinning is on.
    buildit_image: Option<String>,
    /// The agent's sandbox image. Always present for the openshell-loop template; a playbook
    /// declares one only when a task runs sandboxed.
    sandbox_image: Option<String>,
    /// The compute driver governing sandbox scheduling.
    driver: ComputeDriver,
}

/// The agent pod's security context, shared by the loop pod and the turn pods: privileged ONLY
/// under the podman driver (nested rootless podman needs a privileged outer container). The
/// kubernetes driver runs sandboxes as sibling pods, so this base context is `None` and the pod
/// schedules under a restricted PSA/SCC (OpenShift `restricted-v2` included); the loop pod layers
/// AppArmor on top when the domain builds in-pod (see `loop_security_context`).
pub(crate) fn agent_security_context(driver: ComputeDriver) -> Option<core::SecurityContext> {
    (driver == ComputeDriver::Podman).then(|| core::SecurityContext {
        privileged: Some(true),
        ..Default::default()
    })
}

/// A `RoleBinding` naming `binding_name`, granting `role_kind`/`role_name` in `target_ns` to
/// `subject_sa` (a `ServiceAccount` in `subject_ns`). Shared by the loop pod's cross-namespace `edit`
/// binding and the controller's same-namespace pod-watch `Role` binding, one RBAC render, two callers.
pub(in crate::deploy) fn role_binding(
    binding_name: String,
    target_ns: String,
    role_kind: &str,
    role_name: &str,
    subject_sa: String,
    subject_ns: String,
) -> rbac::RoleBinding {
    rbac::RoleBinding {
        metadata: ObjectMeta {
            name: Some(binding_name),
            namespace: Some(target_ns),
            ..Default::default()
        },
        role_ref: rbac::RoleRef {
            api_group: "rbac.authorization.k8s.io".to_string(),
            kind: role_kind.to_string(),
            name: role_name.to_string(),
        },
        subjects: Some(vec![rbac::Subject {
            kind: "ServiceAccount".to_string(),
            name: subject_sa,
            namespace: Some(subject_ns),
            ..Default::default()
        }]),
    }
}

/// The pod's CPU/memory requests+limits, from the profile's `[resources]`. Shared by the loop pod
/// and a turn pod (both are the same agent-turn shape, resource-wise).
pub(in crate::deploy) fn resources(profile: &DeployProfile) -> core::ResourceRequirements {
    let r = &profile.resources;
    core::ResourceRequirements {
        requests: Some(BTreeMap::from([
            ("cpu".to_string(), Quantity(r.cpu_request.clone())),
            ("memory".to_string(), Quantity(r.mem_request.clone())),
        ])),
        limits: Some(BTreeMap::from([
            ("cpu".to_string(), Quantity(r.cpu_limit.clone())),
            ("memory".to_string(), Quantity(r.mem_limit.clone())),
        ])),
        ..Default::default()
    }
}

/// The profile's generic `secretKeyRef` pod env (e.g. the backend's Vertex ADC). Shared: a turn pod
/// is the same caller as a loop pod, so it needs the same credential env to mint a Vertex token.
pub(super) fn secret_env_vars(profile: &DeployProfile) -> Vec<core::EnvVar> {
    profile
        .secret_env
        .iter()
        .map(|se| core::EnvVar {
            name: se.name.clone(),
            value: None,
            value_from: Some(core::EnvVarSource {
                secret_key_ref: Some(core::SecretKeySelector {
                    name: se.secret.clone(),
                    key: se.key.clone(),
                    optional: None,
                }),
                ..Default::default()
            }),
        })
        .collect()
}

/// The env the runtime `gateway_toml()` reads to build the `[openshell.drivers.kubernetes]` block,
/// so the openshell backend resolves/pulls the sandbox image through the kubelet's
/// `imagePullSecrets` (a real Kubernetes pull) instead of falling back to the podman driver's
/// nested, authfile-based pull. Shared by the loop pod and a turn pod: whichever process boots the
/// gateway, under `sandbox_driver = "kubernetes"` it must see this env, or `ComputeDriver::default()`
/// (`--compute-driver` unset) silently reverts to podman and the sandbox image pull is authenticated
/// with the wrong credential. `status.podIP` (unknowable at render time) is the `host_gateway_ip`
/// that makes sandbox hostAliases work; the rest comes from the profile.
/// The supervisor and sandbox runtime images the gateway's compute driver launches, as the env
/// `gateway::DriverImages::from_env` reads. Shared by the loop and turn renders.
pub(super) fn driver_image_env(profile: &DeployProfile) -> Result<Vec<core::EnvVar>> {
    Ok(driver_env(profile, None)?
        .images_env()
        .into_iter()
        .map(|(k, v)| env_var(k, v))
        .collect())
}

pub(super) fn kubernetes_sandbox_env(
    profile: &DeployProfile,
    sandbox_image: &str,
) -> Result<Vec<core::EnvVar>> {
    let mut env = vec![downward(POD_IP_ENV, "status.podIP")];
    env.extend(
        driver_env(profile, Some(sandbox_image))?
            .sandbox_env()
            .into_iter()
            .map(|(k, v)| env_var(k, v)),
    );
    Ok(env)
}

/// The compute driver's view of the profile. The kubelet pulls the sandbox image, so the pull
/// secret must be a `kubernetes.io/dockerconfigjson` secret: `[secrets].pull_authfile` is NOT
/// one, it is an Opaque secret holding an `auth.json` for the nested podman, and handing it to
/// `imagePullSecrets` yields an ImagePullBackOff complaining about a missing `.dockerconfigjson`
/// key. The SPIFFE socket is left to the agent-server delivery.
fn driver_env(profile: &DeployProfile, sandbox_image: Option<&str>) -> Result<SandboxDriverEnv> {
    fn json<T: serde::Serialize>(what: &str, value: &T) -> Result<String> {
        serde_json::to_string(value).with_context(|| format!("serializing {what}"))
    }
    Ok(SandboxDriverEnv {
        supervisor_image: Some(profile.cluster.supervisor_image.clone()),
        sandbox_runtime_image: Some(profile.cluster.sandbox_runtime_image()?),
        namespace: Some(profile.cluster.sandbox_namespace().to_string()),
        service_account: Some(profile.cluster.sandbox_service_account().to_string()),
        default_image: sandbox_image.map(str::to_string),
        image_pull_secrets: if profile.image.pull_secret.is_empty() {
            Vec::new()
        } else {
            vec![profile.image.pull_secret.clone()]
        },
        host_aliases_json: (!profile.cluster.host_aliases.is_empty())
            .then(|| json("[cluster].host_aliases", &profile.cluster.host_aliases))
            .transpose()?,
        gpu_placement_json: (!profile.cluster.gpu_sandbox.is_empty())
            .then(|| json("[cluster.gpu_sandbox]", &profile.cluster.gpu_sandbox))
            .transpose()?,
        spiffe_socket: None,
    })
}

/// Render an optional `--harness <h>` wrapper flag. The value is clap's own `ValueEnum` name, so
/// the string the wrapper emits is by construction the one the in-pod CLI parses back.
fn harness_flag(harness: Option<crate::knobs::Harness>, sep: char) -> String {
    use clap::ValueEnum as _;
    harness
        .and_then(|h| h.to_possible_value())
        .map(|v| format!(" --harness{sep}{}", v.get_name()))
        .unwrap_or_default()
}

/// Render an optional `--model <m>` wrapper flag.
fn model_flag(model: Option<&String>, sep: char) -> String {
    model
        .map(|m| format!(" --model{sep}{m}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
