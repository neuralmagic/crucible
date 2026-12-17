use crate::deploy::buildit_cache;
use crate::deploy::profile::{BuilditCacheCfg, DeployProfile};
use crate::deploy::render::pod::{ProfilePod, RestartPolicy, downward, env_var};
use crate::deploy::render::{DigestResolver, pin_image};
use crate::manifest::{AgentCfg, CompositeManifest, DeployCfg, Manifest, MeasureCfg};
use crate::openshell::gateway::{
    AWS_SANDBOX_ROLE_ENV, AWS_WEB_IDENTITY_TOKEN_PATH, ComputeDriver, OTEL_COLLECTOR_PORT,
    POD_IP_ENV,
};
use crate::openshell::grpc::GATEWAY_PORT;
use anyhow::{Context, Result};
use crucible_contract::driver_env::{BrokerEnv, SandboxDriverEnv};
use crucible_contract::pack_tree::{DELIVERY_BUDGET_BYTES, PackFilePath, encode_tarball, walk_dir};
use forge::fleet::ClusterEntry;
use k8s_openapi::api::admissionregistration::v1 as admission;
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::api::networking::v1 as networking;
use k8s_openapi::api::rbac::v1 as rbac;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{
    LabelSelector, LabelSelectorRequirement, ObjectMeta,
};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The loop pod's volume holding the SPIFFE Workload API socket.
const LOOP_SPIFFE_VOLUME: &str = "spiffe-workload-api";
/// The SPIFFE CSI driver, which serves the Workload API socket to a pod.
const SPIFFE_CSI_DRIVER: &str = "csi.spiffe.io";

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
        "[clusters.{cluster}] has a bastion block, but the SSH tunnel is not implemented yet; \
         remove the bastion block or target a routable spoke"
    )]
    BastionUnsupported { cluster: String },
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
pub(super) const PULL_AUTHFILE_PATH: &str = "/etc/containers/auth.json";
pub(super) const FORGE_STORAGE_ROOT: &str = "/var/lib/forge";
const KUBE_API_DIR: &str = "/var/run/kube";
const KUBECONFIG_DIR: &str = "/etc/kube";
const PUSH_AUTHFILE_DIR: &str = "/etc/quay";
/// The in-pod control bridge port (`--control-port`).
const CONTROL_PORT: u16 = 7777;
/// The `crucible ps` selector every rendered loop pod carries, so listing needs no per-domain wiring.
/// The shared `key=value` literal lives in `crucible-contract` (both crates select on it).
pub use crucible_contract::MANAGED_BY_SELECTOR as MANAGED_BY_LABEL;
/// Trace-transport mount: profile jobs write $OUT here and the in-pod broker reads (then deletes)
/// it from the same path, so the loop pod mounts the same claim writable. Must match the broker's
/// BROKER_CODEGEN_ARTIFACTS_MOUNT default.
const ARTIFACTS_MOUNT: &str = "/artifacts";
/// Mount + file for the IRSA web-identity token (publish-on-keep, the gateway's sandbox role).
const AWS_TOKEN_DIR: &str = "/var/run/secrets/aws";
const AWS_TOKEN_PATH: &str = AWS_WEB_IDENTITY_TOKEN_PATH;
/// Mount + file for the spoke kubeconfig Secret (key `kubeconfig`) named by the selected
/// `[clusters.<name>]` entry; the in-pod broker reads it via BROKER_CODEGEN_KUBECONFIG.
const SPOKE_KUBECONFIG_DIR: &str = "/etc/crucible/spoke";
const SPOKE_KUBECONFIG_PATH: &str = "/etc/crucible/spoke/kubeconfig";
/// The label the OpenShell kubernetes driver sets on sandbox pods
/// (`openshell-core::driver_utils::LABEL_MANAGED_BY`). The NetworkPolicy uses it to allow
/// ingress from sandbox pods only.
const OPENSHELL_MANAGED_BY_LABEL: &str = "openshell.ai/managed-by";
const OPENSHELL_MANAGED_BY_VALUE: &str = "openshell";
/// The label the agent-sandbox controller stamps on every pod it creates from a Sandbox CR,
/// the identity CRD-path sandbox pods actually carry (the managed-by label above is
/// SPIFFE-gated in the pinned driver).
const SANDBOX_NAME_HASH_LABEL: &str = "agents.x-k8s.io/sandbox-name-hash";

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
    /// names one). Composite forks ride the manifest's `[[component]].pr_repo`, not this.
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

/// How many times a playbook pod starts its run before leaving it unfinished: the first start
/// and three resumes.
const MAX_PLAYBOOK_STARTS: u32 = 4;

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
/// Where `[buildit] image` holds the binary.
const BUILDIT_IN_IMAGE: &str = "/usr/local/bin/buildit";
/// The pack ConfigMap key holding [`PackDelivery::inputs`] as a gzipped tar, present only when
/// there are inputs.
pub const RUN_INPUTS_KEY: &str = "inputs.tar.gz";

/// POSIX single-quote one argv element for the `/bin/sh -c` wrapper.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The renderer's manifest-derived inputs, factored so a plain [`crate::manifest::Manifest`]
/// (single domain) and a [`crate::manifest::CompositeManifest`] both produce one, a single domain
/// is a degenerate composite of one component. Everything the template needs from the manifest
/// flows through here; `render()` itself no longer knows which shape it came from.
pub struct RenderInput<'a> {
    /// The k8s object name (pod `<name>-loop`, the `issue` label, the RBAC's target-namespace binding).
    /// The composite's `[composite].name` for a composite (may differ from its domain directory, e.g.
    /// an issue overlay); the domain directory name for a single domain.
    pub name: &'a str,
    pub agent: &'a AgentCfg,
    /// `None` for a task-lane manifest (no `[judge]`): BROKER_MEASURE_CMD is omitted entirely,
    /// so the broker's `measure` tool answers with its "measurement not configured" error.
    pub measure_cmd: Option<&'a str>,
    pub apply_cmd: Option<&'a str>,
    /// One deploy target per component (a single domain contributes exactly one, itself).
    pub deploy_targets: Vec<DeployCfg>,
    /// The domain's codegen tool contract (`[measure]`), projected as BROKER_CODEGEN + the
    /// tools-defaults JSON. `None` unless the domain builds + measures a candidate on a GPU.
    pub measure: Option<&'a MeasureCfg>,
    /// The manifest's `[workspace].dir`. Its basename decides the IN-SANDBOX workspace path
    /// (`/sandbox/<basename>`, the openshell driver's upload rule), projected as
    /// BROKER_SANDBOX_WORKDIR so the broker's live-sandbox pull targets the real tree.
    pub workspace_dir: &'a str,
    /// The `[mcp]` servers the loop pod starts, one ingress port apiece.
    pub mcp: &'a BTreeMap<String, crate::manifest::McpCfg>,
    pub interactive_playbook: bool,
}

impl<'a> RenderInput<'a> {
    /// Project a composite manifest: one deploy target per resolved component, the composite's own
    /// name/agent/judge/world.
    pub fn from_composite(composite: &'a CompositeManifest, manifest_dir: &Path) -> Result<Self> {
        let deploy_targets = composite
            .resolve_components(manifest_dir)?
            .iter()
            .filter_map(|c| composite.deploy_for(c))
            .collect();
        Ok(Self {
            name: &composite.composite.name,
            agent: &composite.agent,
            measure_cmd: Some(&composite.judge.measure_cmd),
            apply_cmd: composite.world.apply_cmd.as_deref(),
            deploy_targets,
            measure: composite.measure.as_ref(),
            workspace_dir: &composite.workspace.dir,
            mcp: &composite.mcp,
            interactive_playbook: false,
        })
    }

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
            measure_cmd: manifest.judge.as_ref().map(|j| j.measure_cmd.as_str()),
            apply_cmd: manifest.world.apply_cmd.as_deref(),
            deploy_targets,
            measure: manifest.measure.as_ref(),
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
    // Delegated GPU jobs: the [measure].cluster spoke, resolved + validated up front. Only a
    // measuring domain reads it; a bastioned spoke has no tunnel yet, so refuse it loudly.
    let spoke = match input.measure {
        Some(_) => profile
            .measure_cluster()?
            .map(|(name, entry)| (name.to_string(), entry.clone())),
        None => None,
    };
    if let Some((name, entry)) = &spoke
        && entry.bastion.is_some()
    {
        return Err(RenderError::BastionUnsupported {
            cluster: name.clone(),
        }
        .into());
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
        spoke,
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
    /// The resolved `[measure].cluster` spoke (name + entry), when the domain measures remotely.
    spoke: Option<(String, ClusterEntry)>,
}

/// What in-pod buildah needs when seccomp/SCC is the gate, in the order buildah fails without them:
/// the user namespace and its uid_map, file capabilities on extracted layers, its RLIMIT_NOFILE
/// bump, and chroot isolation itself. Requested only under `[cluster].buildah_capabilities`.
const BUILDAH_CAPABILITIES: [&str; 7] = [
    "SYS_ADMIN",
    "SYS_RESOURCE",
    "SETFCAP",
    "SYS_CHROOT",
    "MKNOD",
    "SETUID",
    "SETGID",
];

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

impl Renderer<'_> {
    /// Whether the loop pod runs buildah itself (`build_epp` / codegen builds). containerd's
    /// default AppArmor profile denies mount syscalls even inside a user namespace, which kills
    /// every in-pod build (storage init, layer extraction, chroot isolation), so those pods need
    /// `appArmorProfile: Unconfined` on the loop container — the same fix forge applies to its
    /// cluster build Jobs. Scoped to building domains only: Unconfined violates baseline PSA, and
    /// plain domains should keep scheduling under restricted PSA/SCC.
    fn builds_in_pod(&self) -> bool {
        self.input
            .deploy_targets
            .iter()
            .any(|d| d.buildah.is_some())
            || self.input.measure.is_some()
    }

    fn loop_security_context(&self) -> Option<core::SecurityContext> {
        let mut sc = agent_security_context(self.driver);
        if self.builds_in_pod() {
            sc.get_or_insert_with(Default::default).app_armor_profile =
                Some(core::AppArmorProfile {
                    type_: "Unconfined".to_string(),
                    localhost_profile: None,
                });
        }
        // The seccomp/SCC half of the same problem (see `Cluster::buildah_capabilities`). AppArmor
        // is not the gate on OpenShift: buildah dies on `unshare`, then `uid_map`, then file caps,
        // then RLIMIT_NOFILE, each needing a capability the restricted default drops.
        if self.profile.cluster.buildah_capabilities {
            let sc = sc.get_or_insert_with(Default::default);
            sc.seccomp_profile = Some(core::SeccompProfile {
                type_: "Unconfined".to_string(),
                localhost_profile: None,
            });
            sc.capabilities = Some(core::Capabilities {
                add: Some(BUILDAH_CAPABILITIES.iter().map(|c| c.to_string()).collect()),
                drop: None,
            });
        }
        sc
    }

    /// Whether a restarted container finds this run's state and resumes from it. A claim holds it
    /// for any run. A delivered pack's domain dir is an emptyDir, which outlives the container, so
    /// a delivered playbook resumes without one; a loop does not, since its exit code reports what
    /// the run achieved and a restart on it would repeat a finished run.
    fn resumable(&self) -> bool {
        self.state_pvc().is_some() || (self.opts.playbook.is_some() && self.opts.pack.is_some())
    }

    /// A non-empty session log means an earlier start of this run already produced rows, so this
    /// start is a continuation, not a fresh run.
    /// How a playbook pod picks up where it left off: `--resume` once a session exists, and for
    /// a rerun, `--rerun-of` the parent's evidence on the controller until then. Returns a line
    /// that sets the shell's arguments, and the flags to append to `crucible plan run`.
    fn playbook_resume(&self, pb: &PlaybookLaunch) -> Result<(String, String), RenderError> {
        let Some(rerun) = &pb.rerun else {
            return Ok((String::new(), self.resume_flag().to_string()));
        };
        if self.profile.cluster.ingest_url.is_none() {
            return Err(RenderError::RerunNeedsControllerUrl);
        }
        let parent = crucible_contract::artifact::path_segment(&rerun.parent);
        let from: String = rerun
            .from
            .iter()
            .map(|task| format!(" --from {}", sh_quote(task)))
            .collect();
        let rerun_args = format!(
            r#"--rerun-of "${{{url}}}/api/evidence/runs/{parent}"{from}"#,
            url = crucible_contract::ENV_CONTROLLER_URL,
        );
        Ok(if self.resumable() {
            (
                format!(
                    "\n  if [ -s \"$D/state/session.jsonl\" ]; then set -- --resume; else set -- {rerun_args}; fi"
                ),
                r#" "$@""#.to_string(),
            )
        } else {
            (String::new(), format!(" {rerun_args}"))
        })
    }

    /// Echo each `state/session.jsonl` line into the pod log as it lands, numbered by its line
    /// in the file, so a viewer on a spoke follows the session live. A start that does not resume
    /// begins the file afresh first, so the numbering never runs over a truncation. Returns the
    /// lines that start the echo and the lines that stop it once the engine has exited.
    ///
    /// ```text
    /// read fd 3 ──> line? ──yes──> number it, print it
    ///                 └──no (EOF)──> engine exited? ──yes──> done
    ///                                     └──no──> sleep 0.2s, read again
    /// ```
    fn session_echo(&self) -> (String, String) {
        let clear = if self.resumable() {
            ""
        } else {
            "\n  rm -f \"$D/state/session.jsonl\""
        };
        let marker = crucible_contract::RUN_SESSION_ECHO_MARKER;
        let max = crucible_contract::RUN_SESSION_ECHO_MAX;
        let start = format!(
            r#"{clear}
  touch "$D/state/session.jsonl"
  echo_done="${{TMPDIR:-/tmp}}/crucible-session-echo.$$"; rm -f "$echo_done"
  {{ exec 3< "$D/state/session.jsonl"; i=0; part=
    echo_line() {{ i=$((i+1)); [ ${{#1}} -le {max} ] && printf '%s%s %s\n' '{marker}' "$i" "$1"; }}
    while :; do
      if IFS= read -r l <&3; then echo_line "$part$l"; part=
      else part="$part$l"; [ -e "$echo_done" ] && break; sleep 0.2; fi
    done
    [ -n "$part" ] && echo_line "$part"; }} &
  echo_loop=$!"#
        );
        let stop = r#"
  touch "$echo_done"; wait "$echo_loop"; rm -f "$echo_done""#
            .to_string();
        (start, stop)
    }

    fn resume_flag(&self) -> &'static str {
        if self.resumable() {
            r#" $([ -s "$D/state/session.jsonl" ] && echo --resume)"#
        } else {
            ""
        }
    }

    /// The profile's run-state claim, or None when this render persists nothing.
    fn state_pvc(&self) -> Option<&crate::deploy::profile::StatePvc> {
        self.profile.cluster.state_pvc.as_ref()
    }

    /// The profile-named existing claim, or `<run>-state` when the profile carries a template.
    /// None = no persistence.
    fn state_claim_name(&self) -> Option<String> {
        match self.state_pvc()? {
            crate::deploy::profile::StatePvc::Existing(name) => Some(name.clone()),
            crate::deploy::profile::StatePvc::Template(_) => {
                Some(format!("{}-state", self.input.name))
            }
        }
    }

    /// Where inside the claim this run's state lives. A named existing claim is shared by every run
    /// pointed at it, so each run gets its own `state/<run>` subtree or two runs would interleave
    /// their session.jsonl. A template claim is already per-run, so it mounts at the root.
    fn state_sub_path(&self) -> Option<String> {
        match self.state_pvc()? {
            crate::deploy::profile::StatePvc::Existing(_) => {
                Some(format!("state/{}", self.input.name))
            }
            crate::deploy::profile::StatePvc::Template(_) => None,
        }
    }

    /// The run-state claim mounted over the domain dir's `state/`, or None when this render
    /// persists nothing.
    fn state_mount(&self) -> Option<core::VolumeMount> {
        self.state_pvc()?;
        Some(core::VolumeMount {
            name: "run-state".to_string(),
            mount_path: format!("{}/state", self.domain_dir()),
            sub_path: self.state_sub_path(),
            ..Default::default()
        })
    }

    /// Generated when `state_pvc` is a template. No ownerReferences: a static render has no owner
    /// UID to point at, and the claim outliving the pod is the point.
    fn state_pvc_doc(&self) -> Option<core::PersistentVolumeClaim> {
        let crate::deploy::profile::StatePvc::Template(t) = self.state_pvc()? else {
            return None;
        };
        let mut labels = BTreeMap::from([
            (
                crucible_contract::MANAGED_BY_KEY.to_string(),
                crucible_contract::MANAGED_BY_VALUE.to_string(),
            ),
            ("crucible/run".to_string(), self.input.name.to_string()),
        ]);
        labels.extend(t.labels.clone());
        Some(core::PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: self.state_claim_name(),
                namespace: Some(self.profile.cluster.loop_namespace.clone()),
                labels: Some(labels),
                annotations: (!t.annotations.is_empty()).then(|| t.annotations.clone()),
                ..Default::default()
            },
            spec: Some(core::PersistentVolumeClaimSpec {
                access_modes: Some(
                    t.access_modes
                        .iter()
                        .map(|m| m.as_str().to_string())
                        .collect(),
                ),
                storage_class_name: t.storage_class.clone(),
                resources: Some(core::VolumeResourceRequirements {
                    requests: Some(BTreeMap::from([(
                        "storage".to_string(),
                        k8s_openapi::apimachinery::pkg::api::resource::Quantity(t.size.clone()),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn pod(&self) -> Result<core::Pod> {
        let mut script = self.wrapper_script()?;
        if self.buildit_image.is_some() {
            script.insert_str(0, &format!("export PATH=\"{BUILDIT_BIN_DIR}:$PATH\"\n"));
        }
        let container = core::Container {
            name: "loop".to_string(),
            image: Some(self.image.clone()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
            args: Some(vec![script]),
            security_context: self.loop_security_context(),
            env: Some(self.env()?),
            volume_mounts: Some(self.volume_mounts()),
            resources: Some(self.resources()),
            ..Default::default()
        };

        Ok(ProfilePod {
            profile: self.profile,
            labels: BTreeMap::from([
                ("app".to_string(), "autoresearch-local".to_string()),
                ("issue".to_string(), self.input.name.to_string()),
                // The `crucible ps` selector: every rendered loop pod, regardless of domain/profile.
                (
                    crucible_contract::MANAGED_BY_KEY.to_string(),
                    crucible_contract::MANAGED_BY_VALUE.to_string(),
                ),
                ("crucible/run".to_string(), self.input.name.to_string()),
            ]),
            service_account: self.profile.cluster.service_account.clone(),
            automount_token: Some(false),
            // A resumable run lets the kubelet restart a crashed container: the wrapper finds
            // the session log and passes --resume. Otherwise a restart would start the run over
            // from nothing, so the pod stays one-shot.
            restart: Some(if self.resumable() {
                RestartPolicy::OnFailure
            } else {
                RestartPolicy::Never
            }),
            host_aliases: self.host_aliases(),
        }
        .pod(
            format!("{}-loop", self.input.name),
            self.profile.cluster.loop_namespace.clone(),
            vec![container],
            self.init_containers(),
            Some(self.volumes()),
        ))
    }

    /// The in-pod domain directory the wrapper resolves (`<domains_root>/<domain>`). For a baked domain
    /// this path already exists in the loop image (read-only rootfs content); for a PACK it is a
    /// writable emptyDir the init-container stages the ConfigMap into.
    fn domain_dir(&self) -> String {
        format!(
            "{}/{}",
            self.profile.image.domains_root.trim_end_matches('/'),
            self.domain
        )
    }

    /// The pack-staging init-container, present only under pack delivery: extract the ConfigMap's pack
    /// tarball into the writable domain-dir emptyDir so the main container reads AND writes there
    /// (`STEER.md`, `state/`, the workspace clone). It mounts the run-state claim where the main
    /// container does, so inputs under `state/` land where the run reads them. Reuses the loop
    /// image (it has `/bin/sh`, `tar`, and `gzip`), no extra pull.
    fn init_containers(&self) -> Option<Vec<core::Container>> {
        let init: Vec<core::Container> = self
            .pack_stage()
            .into_iter()
            .chain(self.buildit_bin())
            .collect();
        (!init.is_empty()).then_some(init)
    }

    /// With `[buildit] image`, the init container that copies its `buildit` into the emptyDir the
    /// loop container runs it from. An image named by tag is pulled for every pod, so a moved tag
    /// reaches every node.
    fn buildit_bin(&self) -> Option<core::Container> {
        let image = self.buildit_image.as_ref()?;
        let pull = if image.contains("@sha256:") {
            "IfNotPresent"
        } else {
            "Always"
        };
        Some(core::Container {
            name: BUILDIT_BIN_VOLUME.to_string(),
            image: Some(image.clone()),
            image_pull_policy: Some(pull.to_string()),
            command: Some(vec![
                "cp".to_string(),
                BUILDIT_IN_IMAGE.to_string(),
                format!("{BUILDIT_BIN_DIR}/buildit"),
            ]),
            volume_mounts: Some(vec![core::VolumeMount {
                name: BUILDIT_BIN_VOLUME.to_string(),
                mount_path: BUILDIT_BIN_DIR.to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        })
    }

    fn pack_stage(&self) -> Option<core::Container> {
        let pack = self.opts.pack.as_ref()?;
        let domain_dir = self.domain_dir();
        let mut script = format!(
            "set -e\nmkdir -p {domain_dir}\ntar -xzf {PACK_SRC_DIR}/{PACK_TARBALL_KEY} -C {domain_dir}\n"
        );
        if !pack.inputs.is_empty() {
            script.push_str(&format!(
                "tar -xzf {PACK_SRC_DIR}/{RUN_INPUTS_KEY} -C {domain_dir}\n"
            ));
        }
        Some(core::Container {
            name: "pack-stage".to_string(),
            image: Some(self.image.clone()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
            args: Some(vec![script]),
            volume_mounts: Some(
                [
                    core::VolumeMount {
                        name: PACK_CM_VOLUME.to_string(),
                        mount_path: PACK_SRC_DIR.to_string(),
                        read_only: Some(true),
                        ..Default::default()
                    },
                    core::VolumeMount {
                        name: PACK_WORKDIR_VOLUME.to_string(),
                        mount_path: domain_dir,
                        ..Default::default()
                    },
                ]
                .into_iter()
                .chain(self.state_mount())
                .collect(),
            ),
            ..Default::default()
        })
    }

    /// The broker-child + gate env, projected from the manifest (the source of truth) + the profile. The
    /// engine names only what it itself consumes (`BROKER_*` it reads, forge's `FORGE_*`, the openshell
    /// backend's runtime, mount-path consts); everything domain/environment-specific flows through the
    /// profile's + `[deploy]`'s generic maps, so no domain or Vertex name is baked into the engine.
    /// The directory the loop pod mounts the SPIFFE Workload API at, when the profile says the
    /// cluster gives loop pods an SVID.
    fn loop_spiffe_dir(&self) -> Option<String> {
        if !self
            .profile
            .cluster
            .loop_svid_for(self.opts.cluster.as_deref())
        {
            return None;
        }
        Path::new(self.profile.cluster.spiffe_socket())
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
    }

    fn kueue_tls_enabled(&self) -> bool {
        let Some(kueue) = &self.profile.kueue else {
            return false;
        };
        if !kueue.tls {
            return false;
        }
        match self.opts.cluster.as_deref() {
            Some(cluster) => kueue.serves(cluster),
            None => kueue.serves(crate::deploy::profile::HUB_CLUSTER),
        }
    }

    fn env(&self) -> Result<Vec<core::EnvVar>> {
        let mut env = Vec::new();
        if self.kueue_tls_enabled() {
            env.push(core::EnvVar {
                name: crate::deploy::profile::KueueCfg::ENV_CA_CERT.to_string(),
                value: Some(crate::deploy::profile::KueueCfg::TLS_CA_CERT_PATH.to_string()),
                ..Default::default()
            });
        }
        if self
            .profile
            .cluster
            .loop_svid_for(self.opts.cluster.as_deref())
        {
            env.push(core::EnvVar {
                name: crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET.to_string(),
                value: Some(self.profile.cluster.spiffe_socket().to_string()),
                ..Default::default()
            });
            if let Some(kueue) = &self.profile.kueue
                && let Some(td) = kueue.tunnel_trust_domain_for(self.opts.cluster.as_deref())
            {
                env.push(core::EnvVar {
                    name: crate::openshell::kueue_tunnel::ENV_TUNNEL_TRUST_DOMAIN.to_string(),
                    value: Some(td.to_string()),
                    ..Default::default()
                });
                env.push(core::EnvVar {
                    name: crate::openshell::kueue_tunnel::ENV_TUNNEL_CLUSTER_DOMAIN.to_string(),
                    value: Some(kueue.cluster_domain.clone()),
                    ..Default::default()
                });
                let ns_csv = kueue
                    .workload_namespaces
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                env.push(core::EnvVar {
                    name: crate::openshell::kueue_tunnel::ENV_TUNNEL_NAMESPACES.to_string(),
                    value: Some(ns_csv),
                    ..Default::default()
                });
                if let Some(mode) = &kueue.expose_mode
                    && mode == "ghostunnel"
                {
                    env.push(core::EnvVar {
                        name: crate::openshell::kueue_tunnel::ENV_TUNNEL_BACKEND.to_string(),
                        value: Some("ghostunnel".to_string()),
                        ..Default::default()
                    });
                }
                if let Some(port) = kueue.tunnel_port {
                    env.push(core::EnvVar {
                        name: crate::openshell::kueue_tunnel::ENV_TUNNEL_PORT.to_string(),
                        value: Some(port.to_string()),
                        ..Default::default()
                    });
                }
            }
        }

        // Generic pod env from secrets (e.g. the backend's Vertex ADC), names are the profile's.
        env.extend(secret_env_vars(self.profile));

        // The images the compute driver pairs with every sandbox (the openshell backend's
        // contract, engine-known, not a domain name, so the engine projects them).
        env.extend(driver_image_env(self.profile)?);

        // Broker / composite wiring (manifest-derived, the broker IS the engine, so these are generic).
        // BROKER_BUILD is set by crucible when it spawns the broker (from [agent.broker].build), not here.
        let ws_basename = Path::new(self.input.workspace_dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".to_string());
        let spoke = self.spoke.as_ref().map(|(_, entry)| entry);
        let broker = BrokerEnv {
            composite: self.input.agent.broker.build,
            sandbox_workdir: Some(format!("/sandbox/{ws_basename}")),
            composite_ctx: Some(format!("{FORGE_STORAGE_ROOT}/composite-ctx")),
            measure_cmd: self.input.measure_cmd.map(str::to_string),
            composite_apply_cmd: self.input.apply_cmd.map(str::to_string),
            codegen_kubeconfig: spoke.map(|_| SPOKE_KUBECONFIG_PATH.to_string()),
            codegen_cluster_tier: spoke.map(|entry| entry.tier().as_str().to_string()),
            codegen_proxy_url: spoke.and_then(|entry| entry.proxy_url.clone()),
        };
        env.extend(broker.run_env().into_iter().map(|(k, v)| env_var(k, v)));

        // In-pod buildah can't mount: no /dev/fuse for the image default (overlay+fuse-overlayfs)
        // and no privileges for kernel overlay, so builds run vfs + chroot — the same recipe as
        // forge's cluster build Jobs. Pairs with the Unconfined AppArmor profile
        // (loop_security_context); both halves are needed before a build succeeds.
        if self.builds_in_pod() {
            env.push(forge::buildah::storage_driver_env());
            env.push(forge::buildah::isolation_env());
        }

        // kubectl + forge path consts fixed by the template (the broker's hooks read these).
        env.push(env_var("KUBECONFIG", KUBECONFIG_PATH.to_string()));
        env.push(env_var(
            "FORGE_STORAGE_ROOT",
            FORGE_STORAGE_ROOT.to_string(),
        ));

        // Point every containers/image consumer at the mounted authfiles, rather than shelling out to
        // `podman login`: podman honors REGISTRY_AUTH_FILE above all other lookup paths, so the
        // gateway's inherited `podman system service` pulls a private sandbox (and a private
        // supervisor, on any registry) with whatever auth kind the file carries. Only when the
        // profile actually mounts one, an unset var falls back to podman's own lookup, whereas a
        // var pointing at an absent file is an error on the very first anonymous pull.
        if self.profile.secrets.pull_authfile.is_some() {
            env.push(env_var(
                "REGISTRY_AUTH_FILE",
                PULL_AUTHFILE_PATH.to_string(),
            ));
        }
        if self.profile.secrets.push_authfile.is_some() {
            env.push(env_var("FORGE_AUTHFILE", PUSH_AUTHFILE_PATH.to_string()));
        }

        // Per-component build/deploy targets, from [deploy] (FORGE_* + the hook's own env names).
        for d in &self.input.deploy_targets {
            for (k, v) in d.broker_env() {
                env.push(env_var(&k, v));
            }
        }

        // Codegen tool contract: the domain's [measure] becomes BROKER_CODEGEN_TOOLS_DEFAULTS, the
        // deploy profile's [measure] substrate becomes the BROKER_CODEGEN_* facts. Absent [measure]
        // => none of this is emitted.
        if let Some(measure) = self.input.measure {
            for (k, v) in measure.broker_env().map_err(anyhow::Error::msg)? {
                env.push(env_var(&k, v));
            }
            if let Some(sub) = &self.profile.measure {
                for (k, v) in sub.broker_env() {
                    env.push(env_var(&k, v));
                }
            }
            // Delegated spoke: the mounted kubeconfig path + the tier (named in unreachable-spoke
            // tool errors). BROKER_CODEGEN_CLUSTER itself rides broker_env() above.
            env.extend(broker.spoke_env().into_iter().map(|(k, v)| env_var(k, v)));
        }

        // Publish-on-keep AWS auth (IRSA): the role + the projected sts-token path (region from profile env).
        if let Some(arn) = self.profile.cluster.aws_role_arn.as_deref()
            && !arn.is_empty()
        {
            env.push(env_var("AWS_ROLE_ARN", arn.to_string()));
            env.push(env_var(
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                AWS_TOKEN_PATH.to_string(),
            ));
        }

        // Sandbox S3 reads: the gateway runs as this read-only role via the same projected token
        // and its `aws-s3` provider signs sandbox egress at the proxy (see openshell::run).
        if let Some(arn) = self.profile.cluster.aws_sandbox_role_arn.as_deref()
            && !arn.is_empty()
        {
            env.push(env_var(AWS_SANDBOX_ROLE_ENV, arn.to_string()));
        }

        // Under the kubernetes driver, project the config the runtime `gateway_toml()` reads to
        // build the `[openshell.drivers.kubernetes]` block.
        if self.driver == ComputeDriver::Kubernetes
            && let Some(sandbox_image) = self.sandbox_image.as_deref()
        {
            env.extend(kubernetes_sandbox_env(self.profile, sandbox_image)?);
        }

        // The node's IP, so a profile can address a node-local collector as "$(HOST_IP):4317".
        // MUST precede the profile's own [env] below: kubelet expands $(VAR) only against vars
        // defined earlier in the same container, and an unexpanded reference is passed through as
        // that literal string rather than failing.
        env.push(downward("HOST_IP", "status.hostIP"));

        // The pod's own identity from the downward API: name + uid + namespace let the broker set
        // this pod as its GPU Jobs' owner, so orphaned
        // jobs garbage-collect when the pod dies instead of holding a GPU for nobody. Same ordering
        // constraint as HOST_IP above, so a profile can interpolate these too.
        env.push(downward(crucible_contract::ENV_POD_NAME, "metadata.name"));
        env.push(downward("CRUCIBLE_POD_UID", "metadata.uid"));
        env.push(downward("CRUCIBLE_POD_NAMESPACE", "metadata.namespace"));

        // Stamp the pod onto every span the loop exports. One loop pod is one run, so this is the
        // key that groups a run's turns while it is still going: the run span covers the whole loop
        // and a span only reaches the backend once it ENDS, so until the run finishes there is no
        // exported ancestor to group by. A resource attribute is on each span as it arrives.
        // The SDK reads this via Resource::builder()'s EnvResourceDetector. The profile's [env]
        // below can replace it outright (duplicate names: last wins).
        env.push(env_var(
            "OTEL_RESOURCE_ATTRIBUTES",
            "k8s.pod.name=$(CRUCIBLE_POD_NAME),k8s.namespace.name=$(CRUCIBLE_POD_NAMESPACE)"
                .to_string(),
        ));

        // Run identity for anything that has to name this run to a human (today: the broker's
        // distress page). The broker inherits the loop pod's env wholesale, so naming them here is
        // the whole plumbing. Before the profile's [env] so a profile can override them.
        env.push(env_var(
            crucible_contract::ENV_RUN_NAME,
            self.input.name.to_string(),
        ));
        env.push(env_var(
            "CRUCIBLE_ITERATIONS",
            self.opts.iterations.to_string(),
        ));
        env.push(env_var("CRUCIBLE_LOOP_IMAGE", self.image.clone()));

        // Generic environment env the domain's hooks/gate need, names are the profile's. Last so
        // a profile can override a default if it ever needs to.
        for (k, v) in &self.profile.env {
            env.push(env_var(k, v.clone()));
        }

        // The controller the run uploads its evidence to, with the run token the controller's
        // Secret projects (RFC-0004:C-RUN-EVIDENCE). Absent = no controller to reach; the wrapper
        // dumps the session behind the `SESSION` delimiter instead.
        if let Some(url) = &self.profile.cluster.ingest_url {
            env.push(env_var(crucible_contract::ENV_CONTROLLER_URL, url.clone()));
        }

        Ok(env)
    }

    /// The container args: the openshell-loop wrapper. Captures the pristine per-component base sha
    /// (the upstream sha the candidate diff is relative to), then runs crucible. Registry auth is not
    /// the wrapper's business: `REGISTRY_AUTH_FILE` (see [`Self::env`]) points podman at the mounted
    /// authfile, which the gateway's `podman system service` inherits.
    ///
    /// Session delivery is two-tier: when `CRUCIBLE_CONTROLLER_URL` is set, crucible uploads
    /// `state/session.jsonl` as the run's evidence itself, so the wrapper stops dumping the (up to
    /// 128 MiB) session into the pod logs. When it is absent the wrapper falls back to the
    /// `SESSION (rc=…)` delimiter contract, the controller scrapes everything after the shared
    /// [`crucible_contract::RUN_SESSION_DELIMITER`] line as the run's session log.
    fn wrapper_script(&self) -> Result<String> {
        let domain_dir = self.domain_dir();
        let manifest_file = self.manifest_file;
        let session_delimiter = crucible_contract::RUN_SESSION_DELIMITER;
        let session_undelivered = crucible_contract::RUN_SESSION_UNDELIVERED;
        if let Some(pb) = &self.opts.playbook {
            let max_cost = pb.max_cost;
            let max_time = pb.max_time;
            let param_flags: String = pb
                .params
                .iter()
                .map(|(name, value)| format!(" --param {}", sh_quote(&format!("{name}={value}"))))
                .collect();
            let driver_flag = match self.driver {
                ComputeDriver::Kubernetes => " --compute-driver=kubernetes",
                ComputeDriver::Podman => "",
            };
            let harness_flag = harness_flag(self.opts.harness, '=');
            let model_flag = model_flag(self.opts.model.as_ref(), '=');
            let variant_flag = pb
                .variant
                .as_ref()
                .map(|v| format!(" --variant {v}"))
                .unwrap_or_default();
            let (rerun_setup, resume_flag) = self.playbook_resume(pb)?;
            let interactive_flag = pb
                .interactive_mux
                .or_else(|| {
                    self.input
                        .interactive_playbook
                        .then_some(InteractiveMux::Tmux)
                })
                .map(|mux| match mux {
                    InteractiveMux::Tmux => " --interactive --mux tmux".to_string(),
                    InteractiveMux::Rex { port } => {
                        format!(" --interactive --mux rex --rex-port {port}")
                    }
                })
                .unwrap_or_default();
            let (echo_setup, echo_stop) = self.session_echo();
            let invalid_verdict = crate::plan::INVALID_VERDICT_EXIT;
            return Ok(format!(
                r#"D={domain_dir}
mkdir -p "$D/state"
n=$(( $(cat "$D/state/starts" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$D/state/starts"
if [ "$n" -le {MAX_PLAYBOOK_STARTS} ]; then{rerun_setup}{echo_setup}
  crucible plan run --manifest "$D/{manifest_file}" --max-cost {max_cost} --max-time {max_time}{driver_flag}{harness_flag}{model_flag}{variant_flag}{param_flags}{interactive_flag}{resume_flag} &
  engine=$!
  signalled=
  trap 'signalled=1; kill -TERM "$engine" 2>/dev/null' TERM INT
  wait "$engine"
  rc=$?
  while [ -n "$signalled" ]; do
    signalled=
    wait "$engine"
    settled=$?
    [ "$settled" -eq 127 ] || rc=$settled
  done
  trap - TERM INT{echo_stop}
else
  echo "[crucible] this run has started $n times; leaving it unfinished" >&2
  rc=0
fi
if [ -z "${{CRUCIBLE_CONTROLLER_URL:-}}" ] || [ -e "$D/state/{session_undelivered}" ]; then
  echo "=================== {session_delimiter}$rc) ==================="
  cat "$D/state/session.jsonl" 2>/dev/null
fi
case $rc in 0|{invalid_verdict}) exit 0 ;; esac
exit $rc
"#
            ));
        }
        let sandbox_image = self
            .sandbox_image
            .as_deref()
            .ok_or(RenderError::MissingSandboxImage)?;
        let iterations = self.opts.iterations;
        let max_cost = self.opts.max_cost;
        // Publish-on-keep: when the profile names a bucket, the loop pod publishes its run record.
        let results_bucket_flag = match &self.profile.cluster.results_bucket {
            Some(b) if !b.is_empty() => format!(" --results-bucket={b}"),
            _ => String::new(),
        };
        // Publish-on-keep fork: a manifest's `[publish] pr_repo` still overrides this at run time;
        // the push token rides the profile's secret env (`AUTORESEARCH_PR_TOKEN`).
        let pr_repo_flag = match &self.opts.pr_repo {
            Some(r) if !r.is_empty() => format!(" --pr-repo={r}"),
            _ => String::new(),
        };
        let compute_driver_flag = match self.driver {
            ComputeDriver::Kubernetes => " --compute-driver=kubernetes",
            ComputeDriver::Podman => "",
        };
        let harness_flag = harness_flag(self.opts.harness, '=');
        let model_flag = model_flag(self.opts.model.as_ref(), '=');
        let resume_flag = self.resume_flag();
        let ended = crate::plan::INVALID_VERDICT_EXIT;
        Ok(format!(
            r#"D={domain_dir}
crucible --manifest="$D/{manifest_file}" --ui=stream --agent-backend=openshell \
  --sandbox-image={sandbox_image} --control-port={CONTROL_PORT} --iterations={iterations} --max-cost={max_cost}{results_bucket_flag}{pr_repo_flag}{compute_driver_flag}{harness_flag}{model_flag}{resume_flag} &
engine=$!
signalled=
trap 'signalled=1; kill -TERM "$engine" 2>/dev/null' TERM INT
wait "$engine"
rc=$?
while [ -n "$signalled" ]; do
  signalled=
  wait "$engine"
  settled=$?
  [ "$settled" -eq 127 ] || rc=$settled
done
trap - TERM INT
if [ -z "${{CRUCIBLE_CONTROLLER_URL:-}}" ] || [ -e "$D/state/{session_undelivered}" ]; then
  echo "=================== {session_delimiter}$rc) ==================="
  cat "$D/state/session.jsonl" 2>/dev/null
fi
case $rc in {ended}) exit 0 ;; esac
exit $rc
"#
        ))
    }

    fn volume_mounts(&self) -> Vec<core::VolumeMount> {
        let ro = |name: &str, path: &str, sub: Option<&str>| core::VolumeMount {
            name: name.to_string(),
            mount_path: path.to_string(),
            sub_path: sub.map(str::to_string),
            read_only: Some(true),
            ..Default::default()
        };
        let mut mounts = Vec::new();
        if self.profile.secrets.pull_authfile.is_some() {
            mounts.push(ro("quay-auth", PULL_AUTHFILE_PATH, Some("auth.json")));
        }
        mounts.push(ro("kube-api", KUBE_API_DIR, None));
        mounts.push(ro("kubeconfig", KUBECONFIG_DIR, None));
        if let Some(dir) = self.loop_spiffe_dir() {
            mounts.push(ro(LOOP_SPIFFE_VOLUME, &dir, None));
        }
        if self.kueue_tls_enabled() {
            mounts.push(ro(
                "kueue-ca",
                crate::deploy::profile::KueueCfg::TLS_CA_MOUNT_DIR,
                None,
            ));
        }
        if self.profile.secrets.push_authfile.is_some() {
            mounts.push(ro("quay-push", PUSH_AUTHFILE_DIR, None));
        }
        if buildit_cache::configured(self.profile).is_some() {
            mounts.push(ro("buildit-cache-token", buildit_cache::TOKEN_DIR, None));
        }
        if self.spoke.is_some() {
            mounts.push(ro("spoke-kubeconfig", SPOKE_KUBECONFIG_DIR, None));
        }
        if self.profile.cluster.aws_role_arn.is_some()
            || self.profile.cluster.aws_sandbox_role_arn.is_some()
        {
            mounts.push(ro("aws-token", AWS_TOKEN_DIR, None));
        }
        // Isolated buildah storage + pulled build context + composite ctx; emptyDir = per-run fresh.
        mounts.push(core::VolumeMount {
            name: "forge-storage".to_string(),
            mount_path: FORGE_STORAGE_ROOT.to_string(),
            ..Default::default()
        });
        if self.buildit_image.is_some() {
            mounts.push(ro(BUILDIT_BIN_VOLUME, BUILDIT_BIN_DIR, None));
        }
        // Pack delivery: the staged, writable domain dir (the init-container populated it from the CM).
        if self.opts.pack.is_some() {
            mounts.push(core::VolumeMount {
                name: PACK_WORKDIR_VOLUME.to_string(),
                mount_path: self.domain_dir(),
                ..Default::default()
            });
        }
        // Persistent run state: mounted OVER the domain dir's state/ subdir so session.jsonl and
        // the agent-session files outlive the pod (the wrapper's `--resume` reads them back).
        mounts.extend(self.state_mount());
        // Trace transport: writable, the broker deletes each trace after collecting it.
        if self
            .profile
            .measure
            .as_ref()
            .is_some_and(|m| m.artifacts_pvc.is_some())
        {
            mounts.push(core::VolumeMount {
                name: "artifacts".to_string(),
                mount_path: ARTIFACTS_MOUNT.to_string(),
                ..Default::default()
            });
        }
        mounts
    }

    fn volumes(&self) -> Vec<core::Volume> {
        let mut volumes = Vec::new();

        // The registry PULL authfile, when the profile names one.
        if let Some(secret) = &self.profile.secrets.pull_authfile {
            volumes.push(core::Volume {
                name: "quay-auth".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(secret.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        if self.loop_spiffe_dir().is_some() {
            volumes.push(core::Volume {
                name: LOOP_SPIFFE_VOLUME.to_string(),
                csi: Some(core::CSIVolumeSource {
                    driver: SPIFFE_CSI_DRIVER.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        if self.kueue_tls_enabled() {
            volumes.push(core::Volume {
                name: "kueue-ca".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(
                        crate::deploy::profile::KueueCfg::TLS_CA_SECRET_NAME.to_string(),
                    ),
                    items: Some(vec![core::KeyToPath {
                        key: "ca.crt".to_string(),
                        path: "ca.crt".to_string(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // kubectl auth: a projected, auto-rotating SA token + the cluster CA.
        volumes.push(core::Volume {
            name: "kube-api".to_string(),
            projected: Some(core::ProjectedVolumeSource {
                sources: Some(vec![
                    core::VolumeProjection {
                        service_account_token: Some(core::ServiceAccountTokenProjection {
                            expiration_seconds: Some(3600),
                            path: "token".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    core::VolumeProjection {
                        config_map: Some(core::ConfigMapProjection {
                            name: "kube-root-ca.crt".to_string(),
                            items: Some(vec![core::KeyToPath {
                                key: "ca.crt".to_string(),
                                path: "ca.crt".to_string(),
                                ..Default::default()
                            }]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        });

        volumes.push(core::Volume {
            name: "kubeconfig".to_string(),
            config_map: Some(core::ConfigMapVolumeSource {
                name: self.profile.cluster.kubeconfig_configmap.clone(),
                ..Default::default()
            }),
            ..Default::default()
        });

        // The registry robot PUSH cred (dockerconfigjson) surfaced as /etc/quay/push.json, when named.
        if let Some(secret) = &self.profile.secrets.push_authfile {
            volumes.push(core::Volume {
                name: "quay-push".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(secret.clone()),
                    items: Some(vec![core::KeyToPath {
                        key: ".dockerconfigjson".to_string(),
                        path: "push.json".to_string(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        if let Some((_, cache)) = buildit_cache::configured(self.profile) {
            volumes.push(core::Volume {
                name: "buildit-cache-token".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(cache.token_secret.to_string()),
                    items: Some(vec![core::KeyToPath {
                        key: BuilditCacheCfg::TOKEN_KEY.to_string(),
                        path: BuilditCacheCfg::TOKEN_KEY.to_string(),
                        ..Default::default()
                    }]),
                    optional: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // The spoke kubeconfig Secret (key `kubeconfig`), mounted read-only on the loop pod only;
        // the sandbox never sees it (crucible check asserts the sandbox SA has no Secret read).
        if let Some((_, entry)) = &self.spoke {
            volumes.push(core::Volume {
                name: "spoke-kubeconfig".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(entry.kubeconfig_secret.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Projected SA token audience'd to AWS STS (the role trust requires aud=sts.amazonaws.com).
        if self.profile.cluster.aws_role_arn.is_some()
            || self.profile.cluster.aws_sandbox_role_arn.is_some()
        {
            volumes.push(core::Volume {
                name: "aws-token".to_string(),
                projected: Some(core::ProjectedVolumeSource {
                    sources: Some(vec![core::VolumeProjection {
                        service_account_token: Some(core::ServiceAccountTokenProjection {
                            audience: Some("sts.amazonaws.com".to_string()),
                            expiration_seconds: Some(3600),
                            path: "token".to_string(),
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Ephemeral per-run buildah storage + build context + composite ctx.
        volumes.push(core::Volume {
            name: "forge-storage".to_string(),
            empty_dir: Some(core::EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        if self.buildit_image.is_some() {
            volumes.push(core::Volume {
                name: BUILDIT_BIN_VOLUME.to_string(),
                empty_dir: Some(core::EmptyDirVolumeSource::default()),
                ..Default::default()
            });
        }

        // Pack delivery: the read-only ConfigMap holding the pack tarball + the writable emptyDir the
        // init-container extracts it into.
        if let Some(pack) = &self.opts.pack {
            volumes.push(core::Volume {
                name: PACK_CM_VOLUME.to_string(),
                config_map: Some(core::ConfigMapVolumeSource {
                    name: pack.configmap_name.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            });
            volumes.push(core::Volume {
                name: PACK_WORKDIR_VOLUME.to_string(),
                empty_dir: Some(core::EmptyDirVolumeSource::default()),
                ..Default::default()
            });
        }

        // Persistent run state (see volume_mounts).
        if let Some(claim) = self.state_claim_name() {
            volumes.push(core::Volume {
                name: "run-state".to_string(),
                persistent_volume_claim: Some(core::PersistentVolumeClaimVolumeSource {
                    claim_name: claim,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Trace transport: the same claim the broker mounts on profile jobs (they write $OUT there,
        // the in-pod broker collects it from ARTIFACTS_MOUNT). RWX-backed, shared with the jobs.
        if let Some(pvc) = self
            .profile
            .measure
            .as_ref()
            .and_then(|m| m.artifacts_pvc.as_ref())
        {
            volumes.push(core::Volume {
                name: "artifacts".to_string(),
                persistent_volume_claim: Some(core::PersistentVolumeClaimVolumeSource {
                    claim_name: pvc.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        volumes
    }

    fn resources(&self) -> core::ResourceRequirements {
        resources(self.profile)
    }

    /// Pod-spec `hostAliases` merged from the cluster profile and the spoke entry (if any),
    /// grouped by IP with hostnames sorted (BTreeMap order) so the render is deterministic.
    fn host_aliases(&self) -> Option<Vec<core::HostAlias>> {
        let mut by_ip: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (hostname, ip) in self.profile.cluster.host_aliases.iter() {
            by_ip
                .entry(ip.to_string())
                .or_default()
                .push(hostname.to_string());
        }
        if let Some((_, entry)) = self.spoke.as_ref() {
            for (hostname, ip) in &entry.host_aliases {
                by_ip.entry(ip.clone()).or_default().push(hostname.clone());
            }
        }
        if by_ip.is_empty() {
            return None;
        }
        Some(
            by_ip
                .into_iter()
                .map(|(ip, hostnames)| core::HostAlias {
                    ip,
                    hostnames: Some(hostnames),
                })
                .collect(),
        )
    }

    /// NetworkPolicy on the loop pod. Under `podman` the sandbox is nested inside the loop pod and
    /// reaches the broker over the pod-internal bridge (traffic a NetworkPolicy never sees), so this
    /// is a pure deny-all-ingress lockdown. Under `kubernetes` the sandbox is a sibling pod, so
    /// gateway (:17670), broker (:8849), OTLP collector (:17671), buildit (:8848, with `[buildit]`),
    /// crucible-git (:8853, with `[git]`), and `[mcp]` server traffic becomes
    /// real cluster networking. The policy then allows ingress **only** from sandbox pods (in
    /// `cluster.sandbox_namespace` when it is set), **only** on those ports. Sandbox pods are
    /// matched by either identity they may carry: the OpenShell managed-by label (the driver only
    /// stamps it on SPIFFE-enabled pods since the CRD path landed), or the agent-sandbox
    /// controller's name-hash label, which every Sandbox-CR pod gets. Dropping either selector
    /// silently strands the supervisor's dial-back (the policy-load timeout, not a crash). kubectl
    /// port-forward traffic arrives via the kubelet, which NetworkPolicy does not govern, so it
    /// survives either way. Defense in depth alongside the broker's bearer token. Egress is
    /// untouched (registry, k8s API, forges, Vertex).
    fn netpol(&self) -> networking::NetworkPolicy {
        let mcp_ports = crate::manifest::mcp::ports(self.input.mcp).map(|(_, port)| {
            networking::NetworkPolicyPort {
                port: Some(IntOrString::Int(port.into())),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }
        });
        let cluster = &self.profile.cluster;
        let sandbox_ns =
            (cluster.sandbox_namespace() != cluster.loop_namespace).then(|| LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    "kubernetes.io/metadata.name".to_string(),
                    cluster.sandbox_namespace().to_string(),
                )])),
                ..Default::default()
            });
        let ingress =
            match self.driver {
                ComputeDriver::Podman => None,
                ComputeDriver::Kubernetes => Some(vec![networking::NetworkPolicyIngressRule {
                    from: Some(vec![
                        networking::NetworkPolicyPeer {
                            pod_selector: Some(LabelSelector {
                                match_labels: Some(BTreeMap::from([(
                                    OPENSHELL_MANAGED_BY_LABEL.to_string(),
                                    OPENSHELL_MANAGED_BY_VALUE.to_string(),
                                )])),
                                ..Default::default()
                            }),
                            namespace_selector: sandbox_ns.clone(),
                            ..Default::default()
                        },
                        networking::NetworkPolicyPeer {
                            pod_selector: Some(LabelSelector {
                                match_expressions: Some(vec![LabelSelectorRequirement {
                                    key: SANDBOX_NAME_HASH_LABEL.to_string(),
                                    operator: "Exists".to_string(),
                                    values: None,
                                }]),
                                ..Default::default()
                            }),
                            namespace_selector: sandbox_ns,
                            ..Default::default()
                        },
                    ]),
                    ports: Some(
                        (!crate::deploy::render::gateway::isolated(self.profile))
                            .then_some(networking::NetworkPolicyPort {
                                port: Some(IntOrString::Int(GATEWAY_PORT.into())),
                                protocol: Some("TCP".to_string()),
                                ..Default::default()
                            })
                            .into_iter()
                            .chain([
                                networking::NetworkPolicyPort {
                                    // The manifest's `[agent.broker].bind` port, never a second constant: a
                                    // domain that moves the broker must not silently lose its ingress rule.
                                    port: Some(IntOrString::Int(broker_ingress_port(
                                        &self.input.agent.broker.bind,
                                    ))),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                },
                                networking::NetworkPolicyPort {
                                    // The turn's in-process OTLP collector; the agent's exporter posts here
                                    // from the sandbox. Rendered unconditionally: with telemetry off nothing
                                    // listens and the rule is inert.
                                    port: Some(IntOrString::Int(OTEL_COLLECTOR_PORT.into())),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                },
                            ])
                            .chain(self.profile.buildit.as_ref().map(|b| {
                                networking::NetworkPolicyPort {
                                    port: Some(IntOrString::Int(b.port().into())),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                }
                            }))
                            .chain(self.profile.git.as_ref().map(|g| {
                                networking::NetworkPolicyPort {
                                    port: Some(IntOrString::Int(g.port().into())),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                }
                            }))
                            .chain(
                                (self
                                    .profile
                                    .cluster
                                    .loop_svid_for(self.opts.cluster.as_deref())
                                    && self
                                        .profile
                                        .kueue
                                        .as_ref()
                                        .and_then(|k| {
                                            k.tunnel_trust_domain_for(self.opts.cluster.as_deref())
                                        })
                                        .is_some())
                                .then_some(networking::NetworkPolicyPort {
                                    port: Some(IntOrString::Int(
                                        crate::openshell::kueue_tunnel::DEFAULT_PROXY_PORT.into(),
                                    )),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                }),
                            )
                            .chain(mcp_ports)
                            .collect(),
                    ),
                }]),
            };
        networking::NetworkPolicy {
            metadata: ObjectMeta {
                name: Some(format!("{}-loop-deny-ingress", self.input.name)),
                namespace: Some(self.profile.cluster.loop_namespace.clone()),
                ..Default::default()
            },
            spec: Some(networking::NetworkPolicySpec {
                pod_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "crucible/run".to_string(),
                        self.input.name.to_string(),
                    )])),
                    ..Default::default()
                }),
                policy_types: Some(vec!["Ingress".to_string()]),
                ingress,
                ..Default::default()
            }),
        }
    }

    /// The cross-namespace `edit` RoleBinding: the loop SA (in the loop ns) gets `edit` in the system-under-test namespace so
    /// the broker's kubectl hooks can roll its Deployments.
    fn rbac(&self) -> rbac::RoleBinding {
        role_binding(
            format!("{}-edit", self.profile.cluster.service_account),
            self.profile.cluster.rig_namespace.clone(),
            "ClusterRole",
            "edit",
            self.profile.cluster.service_account.clone(),
            self.profile.cluster.loop_namespace.clone(),
        )
    }

    /// The RBAC the kubernetes sandbox driver needs, matching OpenShell v0.1.2's helm chart for
    /// shared workspace mode with `allowDriverConfig` (`role.yaml`, `clusterrole.yaml`):
    ///
    ///  1. A namespaced `Role` in the sandbox namespace: sandbox CRD verbs, event reads, the
    ///     supervisor pod lifecycle, the boundary Service, bootstrap Secrets, the egress
    ///     NetworkPolicy, and PVC metadata reads for resource admission. Bootstrap Secret
    ///     creation also covers the client-TLS Secret each gateway boot publishes.
    ///  2. A `RoleBinding` granting that Role to the loop SA.
    ///  3. A `ClusterRole`: `tokenreviews` (create), `nodes` (get/list/watch), and the
    ///     `runtimeclasses`/`priorityclasses`/`namespaces` reads admission and UID resolution do.
    ///  4. A `ClusterRoleBinding` granting it to the loop SA.
    fn sandbox_rbac(&self) -> Vec<SandboxRbacObject> {
        let sandbox_ns = self.profile.cluster.sandbox_namespace().to_string();
        let isolated = crate::deploy::render::gateway::isolated(self.profile);
        let gateway_sa = crate::deploy::render::gateway::GATEWAY_SERVICE_ACCOUNT.to_string();
        let (sa, ns) = match isolated {
            true => (&gateway_sa, &sandbox_ns),
            false => (
                &self.profile.cluster.service_account,
                &self.profile.cluster.loop_namespace,
            ),
        };
        let role_name = format!("{sa}-sandbox");
        let cr_name = format!("{sa}-node-reader");

        // 1. Namespaced Role: sandbox CRD + events + the sandbox-runtime companions + the
        //    published client-TLS secret.
        let role = rbac::Role {
            metadata: ObjectMeta {
                name: Some(role_name.clone()),
                namespace: Some(sandbox_ns.clone()),
                ..Default::default()
            },
            rules: Some(vec![
                rbac::PolicyRule {
                    api_groups: Some(vec!["agents.x-k8s.io".to_string()]),
                    resources: Some(vec![
                        "sandboxes".to_string(),
                        "sandboxes/status".to_string(),
                    ]),
                    verbs: vec![
                        "create".to_string(),
                        "delete".to_string(),
                        "get".to_string(),
                        "list".to_string(),
                        "patch".to_string(),
                        "update".to_string(),
                        "watch".to_string(),
                    ],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["events".to_string()]),
                    verbs: vec!["get".to_string(), "list".to_string(), "watch".to_string()],
                    ..Default::default()
                },
                // The driver creates the supervisor pod itself and patches away its bootstrap
                // scheduling gate; the gateway resolves TokenReview pod names via get.
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["pods".to_string()]),
                    verbs: vec![
                        "create".to_string(),
                        "delete".to_string(),
                        "get".to_string(),
                        "list".to_string(),
                        "patch".to_string(),
                        "watch".to_string(),
                    ],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["services".to_string()]),
                    verbs: vec!["create".to_string(), "get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec!["networking.k8s.io".to_string()]),
                    resources: Some(vec!["networkpolicies".to_string()]),
                    verbs: vec!["create".to_string(), "get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["persistentvolumeclaims".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
                // Each in-pod gateway boot creates a fresh client-TLS Secret that sandbox pods
                // mount to dial it back over mTLS; no get or patch on any Secret. The driver's
                // generation-scoped bootstrap Secrets need create and, on recovery, delete.
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["secrets".to_string()]),
                    verbs: vec!["create".to_string(), "delete".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["configmaps".to_string()]),
                    verbs: vec![
                        "create".to_string(),
                        "get".to_string(),
                        "delete".to_string(),
                    ],
                    ..Default::default()
                },
            ]),
        };

        let rb = role_binding(
            role_name.clone(),
            sandbox_ns.clone(),
            "Role",
            &role_name,
            sa.clone(),
            ns.clone(),
        );

        // 3. ClusterRole: tokenreviews (IssueSandboxToken bootstrap) + nodes + the
        //    cluster-scoped reads resource admission and SCC UID resolution make.
        let cr = rbac::ClusterRole {
            metadata: ObjectMeta {
                name: Some(cr_name.clone()),
                ..Default::default()
            },
            rules: Some(vec![
                rbac::PolicyRule {
                    api_groups: Some(vec!["authentication.k8s.io".to_string()]),
                    resources: Some(vec!["tokenreviews".to_string()]),
                    verbs: vec!["create".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["nodes".to_string()]),
                    verbs: vec!["get".to_string(), "list".to_string(), "watch".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec!["node.k8s.io".to_string()]),
                    resources: Some(vec!["runtimeclasses".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec!["scheduling.k8s.io".to_string()]),
                    resources: Some(vec!["priorityclasses".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["namespaces".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let crb = rbac::ClusterRoleBinding {
            metadata: ObjectMeta {
                name: Some(cr_name.clone()),
                ..Default::default()
            },
            role_ref: rbac::RoleRef {
                api_group: "rbac.authorization.k8s.io".to_string(),
                kind: "ClusterRole".to_string(),
                name: cr_name,
            },
            subjects: Some(vec![rbac::Subject {
                kind: "ServiceAccount".to_string(),
                name: sa.clone(),
                namespace: Some(ns.clone()),
                ..Default::default()
            }]),
        };

        let mut objects = Vec::new();
        if isolated {
            let account = |name: &str| {
                SandboxRbacObject::ServiceAccount(core::ServiceAccount {
                    metadata: ObjectMeta {
                        name: Some(name.to_string()),
                        namespace: Some(sandbox_ns.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            };
            objects.push(account(&gateway_sa));
            let sandbox_sa = self.profile.cluster.sandbox_service_account();
            if sandbox_sa != gateway_sa {
                objects.push(account(sandbox_sa));
            }
        }
        objects.extend([
            SandboxRbacObject::Role(role),
            SandboxRbacObject::RoleBinding(rb),
            SandboxRbacObject::ClusterRole(cr),
            SandboxRbacObject::ClusterRoleBinding(crb),
        ]);
        objects.extend(self.sandbox_reader_rbac());
        objects.extend(self.spire_reader_rbac());
        objects
    }

    /// Under isolated gateways, what `cluster.sandbox_readers` reads the cluster's SPIRE with:
    /// its JWT keys through the API server's Service proxy, and the resources discovery reads its
    /// trust domain and JWT issuer from (the operator's on OpenShift, the chart's ConfigMap
    /// elsewhere). The platform is `--platform`, else `[cluster] platform`, else `kubernetes`.
    fn spire_reader_rbac(&self) -> Vec<SandboxRbacObject> {
        let cluster = &self.profile.cluster;
        if !crate::deploy::render::gateway::isolated(self.profile)
            || cluster.sandbox_readers.is_empty()
        {
            return Vec::new();
        }
        let platform = self.opts.platform.or(cluster.platform).unwrap_or_default();
        let at = crate::deploy::spire::discovery_location(platform);
        let rule = |group: &str, resource: &str, names: Vec<String>| rbac::PolicyRule {
            api_groups: Some(vec![group.to_string()]),
            resources: Some(vec![resource.to_string()]),
            resource_names: Some(names),
            verbs: vec!["get".to_string()],
            ..Default::default()
        };
        let mut rules = vec![rule(
            "",
            "services/proxy",
            vec![at.service.to_string(), at.proxy_name()],
        )];
        if platform == forge::fleet::Platform::Kubernetes {
            rules.push(rule(
                "",
                "configmaps",
                vec![crate::deploy::spire::SERVER_CONFIGMAP.to_string()],
            ));
        }
        let mut objects = self.reader_grant(SPIRE_READER, at.namespace, rules);
        if platform == forge::fleet::Platform::Openshift {
            let object = vec![crate::deploy::spire::OPERATOR_OBJECT.to_string()];
            let role = rbac::ClusterRole {
                metadata: ObjectMeta {
                    name: Some(SPIRE_READER.to_string()),
                    ..Default::default()
                },
                rules: Some(vec![
                    rule(
                        crate::deploy::spire::OPERATOR_GROUP,
                        crate::deploy::spire::TRUST_DOMAIN_KIND.1,
                        object.clone(),
                    ),
                    rule(
                        crate::deploy::spire::OPERATOR_GROUP,
                        crate::deploy::spire::JWT_ISSUER_KIND.1,
                        object,
                    ),
                ]),
                ..Default::default()
            };
            let binding = rbac::ClusterRoleBinding {
                metadata: ObjectMeta {
                    name: Some(SPIRE_READER.to_string()),
                    ..Default::default()
                },
                role_ref: rbac::RoleRef {
                    api_group: "rbac.authorization.k8s.io".to_string(),
                    kind: "ClusterRole".to_string(),
                    name: SPIRE_READER.to_string(),
                },
                subjects: Some(self.reader_subjects()),
            };
            objects.extend([
                SandboxRbacObject::ClusterRole(role),
                SandboxRbacObject::ClusterRoleBinding(binding),
            ]);
        }
        objects
    }

    /// get/list on `Sandbox` resources in the sandbox namespace for `cluster.sandbox_readers`,
    /// the identity the controller resolves a bound sandbox's name with; under isolated gateways
    /// also what it starts, adopts, and tears down each run's gateway with. Nothing when either
    /// is unset.
    fn sandbox_reader_rbac(&self) -> Vec<SandboxRbacObject> {
        let cluster = &self.profile.cluster;
        let Some(ns) = cluster.sandbox_namespace.as_ref() else {
            return Vec::new();
        };
        if cluster.sandbox_readers.is_empty() {
            return Vec::new();
        }
        let rule = |group: &str, resources: &[&str], verbs: &[&str]| rbac::PolicyRule {
            api_groups: Some(vec![group.to_string()]),
            resources: Some(resources.iter().map(|r| r.to_string()).collect()),
            verbs: verbs.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        };
        let isolated = crate::deploy::render::gateway::isolated(self.profile);
        let mut sandbox_rules = vec![match isolated {
            true => rule(
                "agents.x-k8s.io",
                &["sandboxes"],
                &["get", "list", "patch", "delete"],
            ),
            false => rule("agents.x-k8s.io", &["sandboxes"], &["get", "list"]),
        }];
        if isolated {
            sandbox_rules.extend([
                rule("", &["pods"], &["get", "list", "create", "delete"]),
                rule("", &["pods/finalizers"], &["update"]),
                rule("", &["services", "secrets"], &["list", "create", "delete"]),
                rule(
                    "networking.k8s.io",
                    &["networkpolicies"],
                    &["list", "create", "delete"],
                ),
            ]);
        }
        let mut objects = self.reader_grant("crucible-sandbox-reader", ns.as_str(), sandbox_rules);
        if isolated {
            objects.extend(self.reader_grant(
                "crucible-gateway-loop-services",
                &cluster.loop_namespace,
                vec![rule("", &["services"], &["list", "create", "delete"])],
            ));
        }
        objects
    }

    fn dispatch_rbac(&self) -> Vec<SandboxRbacObject> {
        let cluster = &self.profile.cluster;
        if cluster.sandbox_readers.is_empty() {
            return Vec::new();
        }
        self.reader_grant(
            crate::deploy::render::dispatch::ROLE,
            &cluster.loop_namespace,
            crate::deploy::render::dispatch::rules(),
        )
    }

    /// With `[buildit]`, the loop account's rights over buildit's builds in buildit's own
    /// namespace: create, watch, cancel and delete their Jobs, create each Job's inputs Secret,
    /// and watch and read the logs of their pods. None in the loop namespace, where they would
    /// reach every run's loop pod and Secret. Beside them, the namespace's default account, which
    /// build pods run as, pushes to the cluster's registry, and every service account pulls the
    /// builds, so workloads anywhere run them.
    fn buildit_rbac(&self) -> Vec<SandboxRbacObject> {
        let Some(buildit) = &self.profile.buildit else {
            return Vec::new();
        };
        let cluster = &self.profile.cluster;
        let name = format!("{}-buildit", cluster.service_account);
        let rule = |group: &str, resources: &[&str], verbs: &[&str]| rbac::PolicyRule {
            api_groups: Some(vec![group.to_string()]),
            resources: Some(resources.iter().map(|r| r.to_string()).collect()),
            verbs: verbs.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        };
        let role = rbac::Role {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            rules: Some(vec![
                rule(
                    "batch",
                    &["jobs"],
                    &["create", "delete", "get", "list", "patch", "watch"],
                ),
                rule("", &["secrets"], &["create"]),
                rule("", &["pods"], &["get", "list", "watch"]),
                rule("", &["pods/log"], &["get"]),
            ]),
        };
        let binding = role_binding(
            name.clone(),
            buildit.namespace.to_string(),
            "Role",
            &name,
            cluster.service_account.clone(),
            cluster.loop_namespace.clone(),
        );
        let pushers = role_binding(
            format!("{name}-image-builders"),
            buildit.namespace.to_string(),
            "ClusterRole",
            "system:image-builder",
            "default".to_string(),
            buildit.namespace.to_string(),
        );
        let pullers = rbac::RoleBinding {
            metadata: ObjectMeta {
                name: Some(format!("{name}-image-pullers")),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            role_ref: rbac::RoleRef {
                api_group: "rbac.authorization.k8s.io".to_string(),
                kind: "ClusterRole".to_string(),
                name: "system:image-puller".to_string(),
            },
            subjects: Some(vec![rbac::Subject {
                api_group: Some("rbac.authorization.k8s.io".to_string()),
                kind: "Group".to_string(),
                name: "system:serviceaccounts".to_string(),
                ..Default::default()
            }]),
        };
        let mut objects = vec![
            SandboxRbacObject::Role(role),
            SandboxRbacObject::RoleBinding(binding),
            SandboxRbacObject::RoleBinding(pushers),
            SandboxRbacObject::RoleBinding(pullers),
        ];
        if !cluster.sandbox_readers.is_empty() {
            objects.extend(self.reader_grant(
                "crucible-buildit-reaper",
                buildit.namespace.as_str(),
                vec![rule("batch", &["jobs"], &["list", "delete"])],
            ));
        }
        objects
    }

    fn kueue_environments_reaper_rbac(&self) -> Vec<SandboxRbacObject> {
        if !cfg!(feature = "kueue-environments") {
            return Vec::new();
        }
        let Some(kueue) = &self.profile.kueue else {
            return Vec::new();
        };
        if self.profile.cluster.sandbox_readers.is_empty() {
            return Vec::new();
        }
        let mut objects = Vec::new();
        for ns in &kueue.workload_namespaces {
            objects.extend(self.reader_grant(
                "crucible-kueue-environments-reaper",
                ns.as_str(),
                vec![rbac::PolicyRule {
                    api_groups: Some(vec!["llm.redhat.com".to_string()]),
                    resources: Some(vec!["llmworkloadenvironments".to_string()]),
                    verbs: vec!["list".to_string(), "delete".to_string()],
                    ..Default::default()
                }],
            ));
        }
        objects
    }

    /// With `[buildit]`, the builder pods' NetworkPolicy in buildit's namespace: no ingress, and
    /// egress only to DNS, the cluster's image registry, and `[buildit] egress`.
    fn builder_netpol(&self) -> Option<networking::NetworkPolicy> {
        let buildit = self.profile.buildit.as_ref()?;
        let unfenced = buildit.unfenced_egress();
        if !unfenced.is_empty() {
            tracing::warn!(
                networks = ?unfenced,
                "[buildit] egress reaches every address with no except: builds can reach the \
                 API server and in-cluster services; except the cluster's pod and service networks"
            );
        }
        let port = |port: u16, protocol: &str| networking::NetworkPolicyPort {
            port: Some(IntOrString::Int(port.into())),
            protocol: Some(protocol.to_string()),
            ..Default::default()
        };
        let dns = networking::NetworkPolicyEgressRule {
            ports: Some(
                [53, 5353]
                    .into_iter()
                    .flat_map(|p| [port(p, "UDP"), port(p, "TCP")])
                    .collect(),
            ),
            to: None,
        };
        let registry = networking::NetworkPolicyEgressRule {
            ports: Some(vec![port(REGISTRY_PORT, "TCP")]),
            to: Some(vec![networking::NetworkPolicyPeer {
                namespace_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "kubernetes.io/metadata.name".to_string(),
                        REGISTRY_NAMESPACE.to_string(),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
        };
        let allowed = buildit
            .egress
            .iter()
            .map(|e| networking::NetworkPolicyEgressRule {
                ports: Some(e.ports.iter().map(|&p| port(p, "TCP")).collect()),
                to: Some(vec![networking::NetworkPolicyPeer {
                    ip_block: Some(networking::IPBlock {
                        cidr: e.cidr.clone(),
                        except: (!e.except.is_empty()).then(|| e.except.clone()),
                    }),
                    ..Default::default()
                }]),
            });
        Some(networking::NetworkPolicy {
            metadata: ObjectMeta {
                name: Some(BUILDER_NETPOL.to_string()),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            spec: Some(networking::NetworkPolicySpec {
                pod_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "buildit.dev/managed-by".to_string(),
                        "mcp".to_string(),
                    )])),
                    ..Default::default()
                }),
                policy_types: Some(vec!["Ingress".to_string(), "Egress".to_string()]),
                ingress: None,
                egress: Some(
                    [dns, registry]
                        .into_iter()
                        .chain(allowed)
                        .chain(buildit_cache::configured(self.profile).map(|_| {
                            buildit_cache::builder_egress(&self.profile.cluster.loop_namespace)
                        }))
                        .collect(),
                ),
            }),
        })
    }

    /// With `[buildit]`, the builder namespace's ResourceQuota, `[buildit] quota`.
    fn builder_quota(&self) -> Option<core::ResourceQuota> {
        let buildit = self.profile.buildit.as_ref()?;
        Some(core::ResourceQuota {
            metadata: ObjectMeta {
                name: Some(BUILDER_NETPOL.to_string()),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            spec: Some(core::ResourceQuotaSpec {
                hard: Some(
                    buildit
                        .quota
                        .iter()
                        .map(|(k, v)| (k.clone(), Quantity(v.clone())))
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// With `[buildit]`, the ValidatingAdmissionPolicy that admits only buildit-shaped builder pods
    /// (`buildit/deploy/builder-admission.yaml`), and its binding to buildit's namespace. Both are
    /// cluster-scoped, named after the namespace.
    fn builder_admission(
        &self,
    ) -> Result<
        Option<(
            admission::ValidatingAdmissionPolicy,
            admission::ValidatingAdmissionPolicyBinding,
        )>,
    > {
        let Some(buildit) = &self.profile.buildit else {
            return Ok(None);
        };
        let name = format!("{}-{BUILDER_ADMISSION}", buildit.namespace);
        let mut policy: admission::ValidatingAdmissionPolicy =
            serde_norway::from_str(BUILDER_ADMISSION_POLICY)
                .context("parsing buildit's builder admission policy")?;
        policy.metadata.name = Some(name.clone());
        let binding = admission::ValidatingAdmissionPolicyBinding {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                ..Default::default()
            },
            spec: Some(admission::ValidatingAdmissionPolicyBindingSpec {
                policy_name: Some(name),
                validation_actions: Some(vec!["Deny".to_string()]),
                match_resources: Some(admission::MatchResources {
                    namespace_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            "kubernetes.io/metadata.name".to_string(),
                            buildit.namespace.to_string(),
                        )])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        Ok(Some((policy, binding)))
    }

    /// A Role named `name` in `namespace` with `rules`, bound to `cluster.sandbox_readers`.
    fn reader_grant(
        &self,
        name: &str,
        namespace: &str,
        rules: Vec<rbac::PolicyRule>,
    ) -> Vec<SandboxRbacObject> {
        let meta = || ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        };
        let role = rbac::Role {
            metadata: meta(),
            rules: Some(rules),
        };
        let binding = rbac::RoleBinding {
            metadata: meta(),
            role_ref: rbac::RoleRef {
                api_group: "rbac.authorization.k8s.io".to_string(),
                kind: "Role".to_string(),
                name: name.to_string(),
            },
            subjects: Some(self.reader_subjects()),
        };
        vec![
            SandboxRbacObject::Role(role),
            SandboxRbacObject::RoleBinding(binding),
        ]
    }

    /// `cluster.sandbox_readers` as RBAC subjects.
    fn reader_subjects(&self) -> Vec<rbac::Subject> {
        self.profile
            .cluster
            .sandbox_readers
            .iter()
            .map(|sa| rbac::Subject {
                kind: "ServiceAccount".to_string(),
                name: sa.name.to_string(),
                namespace: Some(sa.namespace.to_string()),
                ..Default::default()
            })
            .collect()
    }
}

/// The Role (in SPIRE's namespace) and ClusterRole the controller reads a cluster's SPIRE with.
pub const SPIRE_READER: &str = "crucible-spire-reader";

/// The builder pods' NetworkPolicy in `[buildit] namespace`.
pub const BUILDER_NETPOL: &str = "buildit-builders";
/// OpenShift's internal registry, which build pods push to and the kubelet pulls run images from.
const REGISTRY_NAMESPACE: &str = "openshift-image-registry";
const REGISTRY_PORT: u16 = 5000;

/// The suffix of the builder pods' admission policy and binding, after `[buildit] namespace`.
pub const BUILDER_ADMISSION: &str = "buildit-builders";

const BUILDER_ADMISSION_POLICY: &str =
    include_str!("../../../../buildit/deploy/builder-admission.yaml");

/// A typed wrapper so `sandbox_rbac()` can return a mixed vec of RBAC objects and they all
/// serialize through one `serde_norway::to_string` call.
enum SandboxRbacObject {
    ServiceAccount(core::ServiceAccount),
    Role(rbac::Role),
    RoleBinding(rbac::RoleBinding),
    ClusterRole(rbac::ClusterRole),
    ClusterRoleBinding(rbac::ClusterRoleBinding),
}

impl serde::Serialize for SandboxRbacObject {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::ServiceAccount(a) => a.serialize(s),
            Self::Role(r) => r.serialize(s),
            Self::RoleBinding(r) => r.serialize(s),
            Self::ClusterRole(r) => r.serialize(s),
            Self::ClusterRoleBinding(r) => r.serialize(s),
        }
    }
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

/// The broker's ingress port for the NetworkPolicy, parsed from `[agent.broker].bind`. A bind the
/// engine cannot parse falls back to the documented default rather than to `0`, which would render a
/// policy that silently drops every broker call.
fn broker_ingress_port(bind: &str) -> i32 {
    const DEFAULT_BROKER_PORT: i32 = 8849;
    crate::manifest::broker_port(bind)
        .parse()
        .unwrap_or(DEFAULT_BROKER_PORT)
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
mod tests {
    use super::*;
    use crate::deploy::render::turn::{TurnKind, TurnOpts, render_turn};
    use crate::openshell::gateway::{ClientTlsSecret, PublishVerb};

    /// The synthetic gamma composite fixture, the render tests' stand-in for a real composite
    /// domain pack, which lives out of tree.
    fn fixture_gamma_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/domains/gamma")
    }

    fn fixture_profile(overlay: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "tests/fixtures/deploy/gamma/{overlay}/profile.toml"
        ))
    }

    /// A composite overlay manifest + a kubernetes-driver profile must render a valid, fully-projected
    /// loop pod + RBAC from config alone (no engine special-casing). This is the end-to-end canary:
    /// change the manifest/profile shape and it fails here before an operator hits it. Pinning off so
    /// it never touches a registry.
    #[test]
    fn composite_overlay_renders_from_manifest_plus_profile() {
        let dir = fixture_gamma_dir();
        let manifest = dir.join("crucible.delta.toml");
        let composite = CompositeManifest::load(&manifest).expect("composite parses");
        let profile = DeployProfile::load(&fixture_profile("delta")).expect("profile parses");
        let input = RenderInput::from_composite(&composite, &dir).expect("render input");
        let yaml = render(
            input,
            &dir,
            "crucible.delta.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        // This profile runs the kubernetes sandbox driver, so the render also carries the
        // sandbox CRD RBAC (Role + RoleBinding + ClusterRole + ClusterRoleBinding) alongside the base
        // pod + edit RoleBinding + netpol.
        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        assert_eq!(
            docs.len(),
            7,
            "pod + edit RoleBinding + netpol + sandbox Role + sandbox RoleBinding + ClusterRole + \
             ClusterRoleBinding: {yaml}"
        );
        assert!(docs[0].contains("kind: Pod"));
        assert!(docs[1].contains("kind: RoleBinding"));
        assert!(docs[2].contains("kind: NetworkPolicy"));
        assert!(
            docs.iter().any(|d| d.contains("kind: Role")
                && d.contains("sandbox")
                && d.contains("agents.x-k8s.io")),
            "sandbox Role: {yaml}"
        );
        assert!(
            docs.iter().any(|d| d.contains("kind: ClusterRole")
                && !d.contains("ClusterRoleBinding")
                && d.contains("tokenreviews")),
            "sandbox ClusterRole: {yaml}"
        );
        assert!(
            docs.iter().any(|d| d.contains("kind: ClusterRoleBinding")),
            "sandbox ClusterRoleBinding: {yaml}"
        );

        // Manifest-derived env (the broker contract the engine owns).
        assert!(yaml.contains("name: BROKER_MEASURE_CMD"));
        assert!(yaml.contains("value: delta-bench"), "judge.measure_cmd");
        assert!(yaml.contains("value: delta-apply"), "world.apply_cmd");
        assert!(
            yaml.contains("value: '1'"),
            "BROKER_COMPOSITE from broker.build"
        );

        // [deploy]-projected build targets (forge contract + the hook's own names).
        assert!(
            yaml.contains("value: registry.example.com/alpha-candidate"),
            "FORGE_REGISTRY"
        );
        assert!(
            yaml.contains("name: BETA_CANDIDATE_REPO"),
            "beta hook env passed through (the apply hook derives the base ref from it)"
        );
        assert!(
            yaml.contains("name: ALPHA_DEPLOY"),
            "alpha hook env passed through"
        );

        // Profile-projected env + secret env (domain/vendor names live in config, not the engine).
        assert!(yaml.contains("name: GCLOUD_CREDENTIALS"));
        assert!(yaml.contains("secretKeyRef"));
        assert!(yaml.contains("name: RIG_ENDPOINT"));
        assert!(yaml.contains("name: BENCH_MODEL"));

        // The wrapper resolves the domain DIR (gamma), not the composite name (delta).
        assert!(yaml.contains("D=/opt/crucible/domains/gamma"));
        // Publishing is native now (crucible opens the per-fork draft PRs in-process), so the wrapper no
        // longer captures/emits per-component base shas for a downstream log-parsing publisher.
        assert!(
            !yaml.contains("BASE_SHA") && !yaml.contains("base-shas"),
            "no base-sha log-emission hack: {yaml}"
        );

        // Registry auth reaches the gateway's podman as REGISTRY_AUTH_FILE, not a `podman login`, so it
        // is not pinned to the single registry parsed out of the sandbox image.
        assert!(yaml.contains("name: REGISTRY_AUTH_FILE"));
        assert!(!yaml.contains("podman login"));

        // Publish-on-keep: results_bucket -> --results-bucket, plus the IRSA role env + sts-audience token.
        assert!(
            yaml.contains("--results-bucket=s3://"),
            "wrapper passes results_bucket"
        );
        assert!(yaml.contains("name: AWS_ROLE_ARN"), "IRSA role env");
        assert!(
            yaml.contains("audience: sts.amazonaws.com"),
            "sts-audience token projected"
        );

        // RBAC binds the loop SA to edit in the system-under-test namespace.
        assert!(docs[1].contains("name: autoresearch-publisher-edit"));
        assert!(docs[1].contains("name: edit"));

        // The `crucible ps` selector labels, on every rendered loop pod.
        assert!(
            docs[0].contains("app.kubernetes.io/managed-by: crucible"),
            "ps selector label"
        );
        assert!(docs[0].contains("crucible/run: delta"), "run label");

        // The ingress lockdown: selects exactly this run's pod, denies all ingress by default, leaves
        // egress alone (no Egress in policyTypes). Under the kubernetes sandbox driver the sandbox is a
        // real sibling pod, so the netpol carries an explicit allow rule for it on the gateway
        // (17670) and broker (8849) ports, the sandbox->broker path is real cluster networking here,
        // not the podman-bridge traffic a NetworkPolicy never sees.
        assert!(
            docs[2].contains("name: delta-loop-deny-ingress"),
            "netpol named per run"
        );
        assert!(
            docs[2].contains("crucible/run: delta"),
            "netpol selects this run's pod"
        );
        assert!(docs[2].contains("- Ingress"), "policyTypes: [Ingress]");
        assert!(
            !docs[2].contains("- Egress"),
            "no egress lockdown: {}",
            docs[2]
        );
        assert!(
            docs[2].contains("openshell.ai/managed-by: openshell"),
            "sandbox ingress allow rule (kubernetes driver): {}",
            docs[2]
        );

        // Publish-on-keep: with no `pr_repo` opt (the None above), the wrapper emits no `--pr-repo`.
        assert!(
            !yaml.contains("--pr-repo"),
            "no --pr-repo flag when RenderOpts.pr_repo is None"
        );
    }

    /// The controller's per-repo publish default reaches the loop: a `RenderOpts.pr_repo` renders as the
    /// wrapper's `--pr-repo=<fork>`, so a kept candidate opens its draft PR against that fork. An empty
    /// string (a repo with no mapping) must render NO flag, so `crucible run` falls back to the manifest's
    /// own `[publish] pr_repo` (or opens nothing) rather than being handed `--pr-repo=`.
    #[test]
    fn wrapper_emits_pr_repo_flag_when_set() {
        let dir = fixture_gamma_dir();
        let manifest = dir.join("crucible.delta.toml");
        let profile = DeployProfile::load(&fixture_profile("delta")).expect("profile parses");

        let render_with = |pr_repo: Option<&str>| {
            let composite = CompositeManifest::load(&manifest).expect("composite parses");
            let input = RenderInput::from_composite(&composite, &dir).expect("render input");
            render(
                input,
                &dir,
                "crucible.delta.toml",
                &profile,
                &RenderOpts {
                    iterations: 1,
                    max_cost: 0.0,
                    digests: None,
                    pr_repo: pr_repo.map(str::to_string),
                    pack: None,
                    clusters_file: None,
                    harness: None,
                    model: None,
                    playbook: None,
                    platform: None,
                    cluster: None,
                },
            )
            .expect("render")
        };

        let set = render_with(Some("wseaton/relay-testbed"));
        assert!(
            set.contains("--pr-repo=wseaton/relay-testbed"),
            "wrapper forwards the fork as --pr-repo: {set}"
        );

        // An empty mapping renders no flag (not `--pr-repo=`), so the manifest's own publish target wins.
        let empty = render_with(Some(""));
        assert!(
            !empty.contains("--pr-repo"),
            "an empty pr_repo renders no flag: {empty}"
        );
    }

    /// A run-level harness/model reaches the loop wrapper's `crucible` invocation; unset, the
    /// wrapper carries neither flag and the manifest's `[agent].harness` still decides.
    #[test]
    fn wrapper_emits_harness_and_model_flags_when_set() {
        let dir = fixture_gamma_dir();
        let manifest = dir.join("crucible.delta.toml");
        let profile = DeployProfile::load(&fixture_profile("delta")).expect("profile parses");

        let render_with = |harness: Option<crate::knobs::Harness>, model: Option<&str>| {
            let composite = CompositeManifest::load(&manifest).expect("composite parses");
            let input = RenderInput::from_composite(&composite, &dir).expect("render input");
            render(
                input,
                &dir,
                "crucible.delta.toml",
                &profile,
                &RenderOpts {
                    iterations: 1,
                    max_cost: 0.0,
                    digests: None,
                    pr_repo: None,
                    pack: None,
                    clusters_file: None,
                    harness,
                    model: model.map(str::to_string),
                    playbook: None,
                    platform: None,
                    cluster: None,
                },
            )
            .expect("render")
        };

        let set = render_with(Some(crate::knobs::Harness::OpenCode), Some("qwen-3-8-27b"));
        assert!(set.contains("--harness=opencode"), "{set}");
        assert!(set.contains("--model=qwen-3-8-27b"), "{set}");

        let unset = render_with(None, None);
        assert!(!unset.contains("--harness"), "no harness, no flag: {unset}");
        assert!(!unset.contains("--model"), "no model, no flag: {unset}");
    }

    /// A second overlay + a podman-driver profile must render the same way delta does, plus the
    /// overlay's distinguishing piece: the broker's native JIRA Cloud env projected from the profile
    /// (JIRA_URL + JIRA_USERNAME, with the API token sourced from a secretKeyRef, never a literal).
    /// Catches a drift in the overlay manifest/profile shape before an operator hits it. Pinning off
    /// so it never touches a registry.
    #[test]
    fn jira_profile_overlay_renders_from_manifest_plus_profile() {
        let dir = fixture_gamma_dir();
        let manifest = dir.join("crucible.omega.toml");
        let composite = CompositeManifest::load(&manifest).expect("composite parses");
        let profile = DeployProfile::load(&fixture_profile("omega")).expect("profile parses");
        let input = RenderInput::from_composite(&composite, &dir).expect("render input");
        let yaml = render(
            input,
            &dir,
            "crucible.omega.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        assert_eq!(docs.len(), 3, "pod + rbac + netpol");

        // Manifest-derived broker contract (the overlay hooks + gate).
        assert!(yaml.contains("value: gamma-bench"), "judge.measure_cmd");
        assert!(yaml.contains("value: omega-apply"), "world.apply_cmd");

        // [deploy]-projected build targets for BOTH components (the overlay candidate repos + deploy names).
        assert!(
            yaml.contains("value: registry.example.com/alpha-candidate"),
            "alpha FORGE_REGISTRY"
        );
        assert!(yaml.contains("name: ALPHA_DEPLOY"), "alpha hook env");
        assert!(yaml.contains("name: BETA_DEPLOY"), "beta hook env");
        assert!(
            yaml.contains("name: BETA_CANDIDATE_REPO"),
            "beta derive base (the apply hook derives the base ref from it)"
        );

        // The overlay's distinguishing env: the broker's NATIVE JIRA Cloud client switched on via the
        // profile (your-org.atlassian.net basic auth), with the API token sourced from a secret (never a
        // literal in the rendered spec).
        assert!(yaml.contains("name: JIRA_URL"), "JIRA Cloud base URL");
        assert!(
            yaml.contains("name: JIRA_USERNAME"),
            "JIRA Cloud basic-auth user"
        );
        assert!(
            yaml.contains("name: JIRA_API_TOKEN"),
            "Cloud API token env present"
        );
        assert!(
            yaml.contains("name: jira-cloud"),
            "token from a secretKeyRef"
        );
        assert!(
            !yaml.contains("JIRA_PERSONAL_TOKEN") && !yaml.contains("mcp-atlassian"),
            "native Cloud client, not the old Server/DC mcp-atlassian proxy"
        );

        // The overlay's frozen-workload knob the gate reads.
        assert!(yaml.contains("name: BENCH_ADAPTER_MIX"), "adapter mix");

        // The wrapper resolves the domain DIR (gamma), not the composite name (omega).
        assert!(yaml.contains("D=/opt/crucible/domains/gamma"));

        // The `crucible ps` selector labels, on every rendered loop pod.
        assert!(docs[0].contains("app.kubernetes.io/managed-by: crucible"));
        assert!(docs[0].contains("crucible/run: omega"));
    }

    /// A plain single-domain manifest (no `[composite]` table) plus its `[deploy]` block must render the
    /// same loop pod + RBAC shape as a composite, a single domain is a degenerate composite of one
    /// component. Mirrors the two composite render tests above; inline TOML, no fixture file on disk.
    #[test]
    fn single_domain_renders_from_manifest_plus_profile() {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [judge]
            measure_cmd = "./measure.nu"
            direction = "lower"
            [world]
            apply_cmd = "./apply.sh"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
            [deploy.env]
            ALPHA_DEPLOY = "alpha"
        "#,
        )
        .expect("manifest parses");

        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");

        let dir = std::path::Path::new("/opt/crucible/domains/alpha");
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let yaml = render(
            input,
            dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        assert_eq!(docs.len(), 3, "pod + rbac + netpol");
        assert!(docs[0].contains("kind: Pod"));
        assert!(docs[1].contains("kind: RoleBinding"));
        assert!(docs[2].contains("kind: NetworkPolicy"));
        assert!(
            docs[0].contains("name: alpha-loop"),
            "pod named from [deploy]'s name arg"
        );

        assert!(
            yaml.contains("value: registry.example.com/alpha-candidate"),
            "FORGE_REGISTRY from [deploy].buildah"
        );
        assert!(
            yaml.contains("name: ALPHA_DEPLOY"),
            "hook env passed through"
        );
        // This profile names no [secrets]. Nothing may claim a credential that was never mounted:
        // a REGISTRY_AUTH_FILE pointing at an absent path breaks even an anonymous pull.
        assert!(
            !yaml.contains("REGISTRY_AUTH_FILE"),
            "no pull authfile mounted => no REGISTRY_AUTH_FILE"
        );
        assert!(
            !yaml.contains("FORGE_AUTHFILE"),
            "no push authfile mounted => no FORGE_AUTHFILE"
        );
        assert!(
            !yaml.contains("podman login"),
            "registry auth is env, never a login shell-out with a password on argv"
        );
        assert!(
            yaml.contains("value: ./apply.sh"),
            "world.apply_cmd projected as BROKER_COMPOSITE_APPLY_CMD"
        );
        assert!(
            yaml.contains("value: ./measure.nu"),
            "judge.measure_cmd projected as BROKER_MEASURE_CMD"
        );
        assert!(
            yaml.contains("D=/opt/crucible/domains/alpha"),
            "wrapper resolves the domain dir"
        );

        // The `crucible ps` selector labels, on a single-domain render too.
        assert!(docs[0].contains("app.kubernetes.io/managed-by: crucible"));
        assert!(docs[0].contains("crucible/run: alpha"));

        // The default architecture and, with no avoid-list in the profile, nothing else.
        assert!(yaml.contains("key: kubernetes.io/arch") && yaml.contains("- amd64"));
        assert!(
            !yaml.contains("kubernetes.io/hostname"),
            "no avoid-list: {yaml}"
        );
        // Backward compat: a baked-domain render (no pack) emits NO ConfigMap and no pack-staging.
        assert!(
            !yaml.contains("kind: ConfigMap"),
            "a baked-domain render carries no pack ConfigMap: {yaml}"
        );
        assert!(
            !yaml.contains("initContainers") && !yaml.contains("pack-stage"),
            "no pack-staging init-container on a baked-domain render"
        );
    }

    /// A task-lane manifest (no `[judge]`) renders like any single-domain run, minus
    /// BROKER_MEASURE_CMD.
    #[test]
    fn task_manifest_renders_without_broker_measure_cmd() {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "do the chore"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
        "#,
        )
        .expect("manifest parses");

        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");

        let dir = std::path::Path::new("/opt/crucible/domains/alpha");
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let yaml = render(
            input,
            dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        assert!(yaml.contains("kind: Pod"));
        assert!(
            !yaml.contains("BROKER_MEASURE_CMD"),
            "no [judge] -> no BROKER_MEASURE_CMD: {yaml}"
        );
    }

    /// A minimal single-domain loop manifest (openshell backend), shared by the run-session tests.
    fn loop_manifest() -> Manifest {
        toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [judge]
            measure_cmd = "./measure.nu"
            direction = "lower"
            [world]
            apply_cmd = "./apply.sh"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
            [deploy.env]
            ALPHA_DEPLOY = "alpha"
        "#,
        )
        .expect("manifest parses")
    }

    fn render_loop_pod(profile: &DeployProfile) -> String {
        let manifest = loop_manifest();
        let dir = std::path::Path::new("/opt/crucible/domains/alpha");
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        render(
            input,
            dir,
            "crucible.toml",
            profile,
            &RenderOpts {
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
            },
        )
        .expect("render")
    }

    /// A loop pod with `[cluster].ingest_url` set learns the controller's URL, and the wrapper
    /// guards the `SESSION` delimiter behind its absence, since crucible uploads the session as
    /// the run's evidence instead. It mounts no ServiceAccount token: the run token rides the
    /// run's Secret, which the controller stamps at dispatch.
    #[test]
    fn loop_pod_with_ingest_url_uploads_the_session_to_the_controller() {
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            ingest_url = "http://crucible-controller.autoresearch.svc:8080"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");

        let yaml = render_loop_pod(&profile);

        assert!(
            yaml.contains(
                "name: CRUCIBLE_CONTROLLER_URL\n      value: http://crucible-controller.autoresearch.svc:8080"
            ),
            "{yaml}"
        );
        assert!(
            yaml.contains(
                "if [ -z \"${CRUCIBLE_CONTROLLER_URL:-}\" ] || [ -e \"$D/state/session.undelivered\" ]; then"
            ),
            "the SESSION delimiter dump runs without a controller or after a failed upload: {yaml}"
        );
        for gone in [
            "CRUCIBLE_INGEST_URL",
            "CRUCIBLE_INGEST_TOKEN_PATH",
            "crucible-ingest-token",
            "audience: crucible-ingest",
        ] {
            assert!(!yaml.contains(gone), "{gone} in a run pod: {yaml}");
        }
        assert!(yaml.contains("automountServiceAccountToken: false"));
    }

    /// Without a controller URL a loop pod carries no upload env, and the wrapper still emits the
    /// `SESSION` delimiter (guarded, but the guard is TRUE when the env is absent) so an old controller
    /// scrapes the session exactly as before, the fallback the migration keeps until R4.
    #[test]
    fn loop_pod_without_ingest_url_keeps_the_delimiter_and_no_scaffolding() {
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");

        let yaml = render_loop_pod(&profile);

        assert!(
            !yaml.contains("name: CRUCIBLE_CONTROLLER_URL"),
            "no controller env without a URL: {yaml}"
        );
        assert!(
            yaml.contains("SESSION (rc="),
            "the SESSION delimiter is still emitted"
        );
        assert!(yaml.contains(
            "if [ -z \"${CRUCIBLE_CONTROLLER_URL:-}\" ] || [ -e \"$D/state/session.undelivered\" ]; then"
        ));
    }

    /// The manifest + a fake single-domain profile, plus a pack dir on disk with a NESTED
    /// `tools/measure.sh`. A minimal helper the pack tests share.
    fn pack_manifest_and_profile() -> (Manifest, DeployProfile) {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [judge]
            measure_cmd = "./tools/measure.sh"
            direction = "lower"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
            [deploy.env]
            ALPHA_DEPLOY = "alpha"
        "#,
        )
        .expect("manifest parses");
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");
        (manifest, profile)
    }

    /// A self-cleaning scratch dir (crucible has no `tempfile` dep). Unique per call so tests can run
    /// in parallel; the `Drop` best-effort removes the tree.
    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "crucible-render-test-{}-{tag}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("mkdir scratch");
            Scratch(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Write a pack tree with a nested `tools/measure.sh` into `dir`, returning the manifest dir. The
    /// `state/` dir is written too, to prove the walker skips it.
    fn write_pack_dir(root: &Path) {
        std::fs::create_dir_all(root.join("tools")).expect("mkdir tools");
        std::fs::create_dir_all(root.join("state")).expect("mkdir state");
        std::fs::write(root.join("crucible.toml"), "# pack manifest\n").expect("crucible.toml");
        std::fs::write(root.join("goal.md"), "# goal\n").expect("goal.md");
        std::fs::write(root.join("tools/measure.sh"), "#!/bin/sh\necho 1\n").expect("measure.sh");
        std::fs::write(root.join("state/session.jsonl"), "STALE").expect("state file");
    }

    /// A PACK render (the controller path) emits a ConfigMap alongside the pod, carrying every pack
    /// file, and grows the pod a pack-staging init-container + the two pack volumes, so the loop image
    /// that never baked this domain still finds the manifest at the path the wrapper resolves.
    #[test]
    fn pack_render_emits_configmap_and_pod_with_staging() {
        let (manifest, profile) = pack_manifest_and_profile();
        let tmp = Scratch::new("pack-cm");
        let dir = tmp.path().join("llm-d_llm-d-router_1650");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);

        let input =
            RenderInput::from_manifest(&manifest, "llm-d_llm-d-router_1650").expect("render input");
        let yaml = render(
            input,
            &dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
                iterations: 7,
                max_cost: 25.0,
                digests: None,
                pr_repo: None,
                pack: Some(PackDelivery {
                    configmap_name: "crucible-run-llm-d-1650-pack".to_string(),
                    run_name: "alpha".to_string(),
                    inputs: Default::default(),
                }),
                clusters_file: None,
                harness: None,
                model: None,
                playbook: None,
                platform: None,
                cluster: None,
            },
        )
        .expect("render");

        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        assert_eq!(docs.len(), 4, "pod + rbac + netpol + configmap: {yaml}");
        assert!(docs[0].contains("kind: Pod"));
        // The run knobs reach the loop wrapper: a real iteration count + cost budget, not the stale
        // `--iterations=1` / no-`--max-cost` that cut the first dispatched run off.
        assert!(
            docs[0].contains("--iterations=7") && docs[0].contains("--max-cost=25"),
            "the loop wrapper carries the run's iteration + budget knobs: {}",
            docs[0]
        );
        let cm = docs
            .iter()
            .find(|d| d.contains("kind: ConfigMap"))
            .expect("a ConfigMap doc");
        assert!(
            cm.contains("name: crucible-run-llm-d-1650-pack"),
            "CM named from the controller-supplied name: {cm}"
        );
        // The whole pack rides one binary key; no file is spelled out as its own key.
        assert!(
            cm.contains("binaryData:") && cm.contains("pack.tar.gz:"),
            "{cm}"
        );
        assert!(!cm.contains("\ndata:"), "no per-file text keys: {cm}");
        assert!(cm.contains("immutable: true"), "pack CM is immutable");

        // The pod mounts the CM by the same name and stages it into the domain dir the wrapper resolves.
        assert!(
            docs[0].contains("name: crucible-run-llm-d-1650-pack"),
            "pod volume refs the CM"
        );
        assert!(docs[0].contains("pack-stage"), "the staging init-container");
        assert!(
            docs[0].contains(
                "tar -xzf /opt/crucible/pack-src/pack.tar.gz -C /opt/crucible/domains/llm-d_llm-d-router_1650"
            ),
            "init extracts the pack tarball into the writable domain dir: {}",
            docs[0]
        );
        assert!(
            docs[0].contains(
                "- configMap:\n      name: crucible-run-llm-d-1650-pack\n    name: pack-cm\n"
            ),
            "the pack volume mounts the whole ConfigMap, no per-file items: {}",
            docs[0]
        );
        // The main container mounts the writable emptyDir at the domain path (so STEER.md/state writes).
        assert!(docs[0].contains("mountPath: /opt/crucible/domains/llm-d_llm-d-router_1650"));
        assert!(
            !yaml.contains(RUN_INPUTS_KEY),
            "a run without inputs has no inputs key or extraction"
        );
    }

    /// A delivery under ConfigMap name `cm` carrying `inputs`.
    fn delivery(inputs: BTreeMap<PackFilePath, Vec<u8>>) -> PackDelivery {
        PackDelivery {
            configmap_name: "cm".to_string(),
            run_name: "run".to_string(),
            inputs,
        }
    }

    /// Per-run inputs ride their own key, the pack key stays the pack's own tarball, and
    /// `pack-stage` extracts the inputs over the pack, excluded paths included.
    #[test]
    fn run_inputs_ride_beside_the_pack_and_stage_over_it() {
        let (manifest, profile) = pack_manifest_and_profile();
        let tmp = Scratch::new("inputs");
        let dir = tmp.path().join("llm-d_llm-d-router_1650");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);
        let inputs = BTreeMap::from([
            ("goal.md".parse().expect("path"), b"# steered\n".to_vec()),
            ("state/cursor.json".parse().expect("path"), b"{}".to_vec()),
        ]);

        let mut cm = pack_configmap(&dir, &delivery(inputs.clone()), "ns").expect("configmap");
        let mut data = cm.binary_data.take().expect("binary data");
        assert_eq!(
            data.keys().map(String::as_str).collect::<Vec<_>>(),
            vec![RUN_INPUTS_KEY, PACK_TARBALL_KEY]
        );
        let pack = data.remove(PACK_TARBALL_KEY).expect("pack").0;
        assert_eq!(
            pack,
            delivered_tarball(&dir),
            "the pack key ignores the inputs"
        );
        let staged = data.remove(RUN_INPUTS_KEY).expect("inputs").0;
        assert_eq!(
            unpack_delivery(&staged),
            vec![
                ("goal.md".to_string(), 0o755, b"# steered\n".to_vec()),
                ("state/cursor.json".to_string(), 0o755, b"{}".to_vec()),
            ]
        );

        let out = tmp.path().join("domain");
        std::fs::create_dir_all(&out).expect("mkdir domain");
        for (key, bytes) in [(PACK_TARBALL_KEY, &pack), (RUN_INPUTS_KEY, &staged)] {
            let path = tmp.path().join(key);
            std::fs::write(&path, bytes).expect("write");
            let status = std::process::Command::new("tar")
                .arg("-xzf")
                .arg(&path)
                .arg("-C")
                .arg(&out)
                .status()
                .expect("run tar");
            assert!(status.success(), "tar -xzf {key} exits 0");
        }
        assert_eq!(
            std::fs::read(out.join("goal.md")).expect("goal"),
            b"# steered\n"
        );
        assert_eq!(
            std::fs::read(out.join("state/cursor.json")).expect("cursor"),
            b"{}"
        );
        assert_eq!(
            std::fs::read(out.join("tools/measure.sh")).expect("measure"),
            b"#!/bin/sh\necho 1\n"
        );

        let input =
            RenderInput::from_manifest(&manifest, "llm-d_llm-d-router_1650").expect("render input");
        let yaml = render(
            input,
            &dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
                pack: Some(delivery(inputs)),
                ..RenderOpts::default()
            },
        )
        .expect("render");
        let domain = "-C /opt/crucible/domains/llm-d_llm-d-router_1650\n";
        let extract = |key: &str| {
            yaml.find(&format!("tar -xzf /opt/crucible/pack-src/{key} {domain}"))
                .unwrap_or_else(|| panic!("pack-stage extracts {key}: {yaml}"))
        };
        assert!(
            extract(PACK_TARBALL_KEY) < extract(RUN_INPUTS_KEY),
            "the inputs land over the pack"
        );
    }

    /// Under a run-state claim, `pack-stage` mounts the claim where the main container does, so
    /// an input under `state/` is extracted onto the claim the run reads rather than into the
    /// emptyDir the claim hides.
    #[test]
    fn pack_stage_writes_state_inputs_onto_the_run_state_claim() {
        let (manifest, mut profile) = pack_manifest_and_profile();
        profile.cluster.state_pvc = Some(crate::deploy::profile::StatePvc::Existing(
            "shared".to_string(),
        ));
        let tmp = Scratch::new("state-inputs");
        let dir = tmp.path().join("alpha");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let yaml = render(
            input,
            &dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
                pack: Some(delivery(BTreeMap::from([(
                    "state/cursor.json".parse().expect("path"),
                    b"{}".to_vec(),
                )]))),
                ..RenderOpts::default()
            },
        )
        .expect("render");
        let pod: core::Pod = serde_norway::from_str(
            yaml.split("\n---\n")
                .find(|d| d.contains("kind: Pod"))
                .expect("a Pod doc"),
        )
        .expect("pod parses");
        let spec = pod.spec.expect("pod spec");
        let mounts = |c: &core::Container| {
            c.volume_mounts
                .iter()
                .flatten()
                .filter(|m| m.name == "run-state")
                .map(|m| (m.mount_path.clone(), m.sub_path.clone()))
                .collect::<Vec<_>>()
        };
        let claim = vec![(
            "/opt/crucible/domains/alpha/state".to_string(),
            Some("state/alpha".to_string()),
        )];
        let stage = spec
            .init_containers
            .iter()
            .flatten()
            .find(|c| c.name == "pack-stage")
            .expect("pack-stage");
        assert_eq!(mounts(stage), claim, "pack-stage writes onto the claim");
        assert_eq!(
            mounts(&spec.containers[0]),
            claim,
            "the run reads the claim"
        );

        profile.cluster.state_pvc = None;
        let yaml = render(
            RenderInput::from_manifest(&manifest, "alpha").expect("render input"),
            &dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
                pack: Some(delivery(BTreeMap::new())),
                ..RenderOpts::default()
            },
        )
        .expect("render");
        assert!(
            !yaml.contains("run-state"),
            "no claim, no claim mount: {yaml}"
        );
    }

    /// The tarball the pack ConfigMap for `dir` delivers.
    fn delivered_tarball(dir: &Path) -> Vec<u8> {
        let cm = pack_configmap(dir, &delivery(BTreeMap::new()), "ns").expect("configmap");
        cm.binary_data
            .expect("binary data")
            .remove(PACK_TARBALL_KEY)
            .expect("the pack tarball key")
            .0
    }

    /// Unpack a delivery tarball into `(path, mode, bytes)` rows, in archive order.
    fn unpack_delivery(tarball: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
        archive
            .entries()
            .expect("tar entries")
            .map(|entry| {
                let mut entry = entry.expect("tar entry");
                let path = entry
                    .path()
                    .expect("entry path")
                    .to_string_lossy()
                    .into_owned();
                let mode = entry.header().mode().expect("entry mode");
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut bytes).expect("entry bytes");
                (path, mode, bytes)
            })
            .collect()
    }

    /// The delivered tarball holds every pack file at its nested path, executable, and skips the
    /// pod-side `state/` dir, so extraction rebuilds the tree the loop expects.
    #[test]
    fn the_delivered_tarball_round_trips_the_tree() {
        let tmp = Scratch::new("tarball");
        let dir = tmp.path().join("pack");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);

        let rows = unpack_delivery(&delivered_tarball(&dir));

        assert_eq!(
            rows,
            vec![
                (
                    "crucible.toml".to_string(),
                    0o755,
                    b"# pack manifest\n".to_vec()
                ),
                ("goal.md".to_string(), 0o755, b"# goal\n".to_vec()),
                (
                    "tools/measure.sh".to_string(),
                    0o755,
                    b"#!/bin/sh\necho 1\n".to_vec()
                ),
            ]
        );
    }

    /// `pack-stage`'s own command, run with the system `tar`, rebuilds the pack tree with every file
    /// executable, so the gate scripts run without a separate chmod.
    #[test]
    fn pack_stage_tar_extracts_an_executable_tree() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = Scratch::new("extract");
        let (dir, out) = (tmp.path().join("pack"), tmp.path().join("domain"));
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        std::fs::create_dir_all(&out).expect("mkdir domain");
        write_pack_dir(&dir);
        let tarball = tmp.path().join(PACK_TARBALL_KEY);
        std::fs::write(&tarball, delivered_tarball(&dir)).expect("write");

        let status = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(&out)
            .status()
            .expect("run tar");

        assert!(status.success(), "tar -xzf exits 0");
        let measure = out.join("tools/measure.sh");
        assert_eq!(
            std::fs::read(&measure).expect("measure.sh"),
            b"#!/bin/sh\necho 1\n"
        );
        let mode = std::fs::metadata(&measure)
            .expect("stat")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "measure.sh is executable: {mode:o}");
        assert!(!out.join("state").exists(), "state/ is never delivered");
    }

    /// The same tree yields the same bytes whatever the files' timestamps or the walk's timing, so
    /// the in-process and command-line renders agree.
    #[test]
    fn the_delivered_tarball_is_byte_identical_for_the_same_tree() {
        let tmp = Scratch::new("deterministic");
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).expect("mkdir pack");
            write_pack_dir(dir);
        }
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(b.join("goal.md"))
            .expect("open goal.md")
            .set_modified(old)
            .expect("set mtime");

        assert_eq!(delivered_tarball(&a), delivered_tarball(&b));
    }

    /// A pack whose gzipped tarball is over the delivery budget fails the render with the size, so
    /// dispatch refuses it instead of the API server rejecting the ConfigMap.
    #[test]
    fn pack_over_the_delivery_budget_fails_the_render() {
        let tmp = Scratch::new("over-budget");
        let dir = tmp.path().join("pack");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);
        // Incompressible bytes: a xorshift stream, so gzip cannot shrink it under the budget.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let noise: Vec<u8> = (0..DELIVERY_BUDGET_BYTES + 64 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect();
        std::fs::write(dir.join("blob.bin"), noise).expect("blob");

        let err = pack_configmap(&dir, &delivery(BTreeMap::new()), "ns").expect_err("over budget");

        match err.downcast_ref::<RenderError>() {
            Some(RenderError::PackOverDeliveryBudget { bytes, .. }) => {
                assert!(*bytes > DELIVERY_BUDGET_BYTES, "{bytes}");
            }
            other => panic!("expected PackOverDeliveryBudget, got {other:?}: {err:#}"),
        }
    }

    /// A pack holding a symlink is refused at render with the link named, not delivered without it.
    #[test]
    fn a_pack_with_a_symlink_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("pack");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);
        std::os::unix::fs::symlink("crucible.toml", dir.join("link.toml")).expect("symlink");

        let err = pack_configmap(&dir, &delivery(BTreeMap::new()), "ns").expect_err("symlink");

        assert!(format!("{err:#}").contains("link.toml"), "{err:#}");
    }

    #[test]
    fn avoid_nodes_render_the_notin_affinity_on_every_pod() {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [judge]
            measure_cmd = "./measure.nu"
            direction = "lower"
            [deploy]
            deploy_name = "alpha"
        "#,
        )
        .expect("manifest parses");

        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            avoid_nodes = ["g12e022", "g12e099"]
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");

        let assert_notin = |yaml: &str, what: &str| {
            assert!(yaml.contains("nodeAffinity"), "{what}: {yaml}");
            assert!(
                yaml.contains("requiredDuringSchedulingIgnoredDuringExecution"),
                "{what}: required, not preferred"
            );
            assert!(yaml.contains("nodeSelectorTerms"), "{what}");
            assert!(yaml.contains("key: kubernetes.io/hostname"), "{what}");
            assert!(yaml.contains("operator: NotIn"), "{what}");
            assert!(
                yaml.contains("- g12e022") && yaml.contains("- g12e099"),
                "{what}: the exact hostnames: {yaml}"
            );
        };

        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let loop_yaml = render(
            input,
            std::path::Path::new("/opt/crucible/domains/alpha"),
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");
        let docs: Vec<&str> = loop_yaml.split("\n---\n").collect();
        assert_notin(docs[0], "loop pod");
        // Only the pod schedules; the RBAC + netpol don't grow an affinity.
        assert!(!docs[1].contains("affinity") && !docs[2].contains("affinity"));

        let turn_yaml = render_turn(
            &profile,
            &TurnOpts {
                kind: TurnKind::Rank,
                name: "crucible-turn-owner-repo-42-abcd".to_string(),
                issue: "owner/repo#42".to_string(),
                goal_text: None,
                repo_url: "https://github.com/owner/repo.git".to_string(),
                repo_ref: None,
                sandbox_image: "registry.example.com/alpha-sandbox:latest".to_string(),
                max_cost: 5.0,
                digests: None,
                tier: None,
                gaming_refine_rounds: 1,
                skip_gaming_review: false,
                authoritative: false,
                harness: None,
                model: None,
                pack_path: None,
            },
        )
        .expect("render turn");
        assert_notin(&turn_yaml, "turn pod");
    }

    /// The private-registry path: a profile naming both authfiles mounts them and points podman and
    /// forge at the mounted paths. `REGISTRY_AUTH_FILE` is what lets the gateway's inherited `podman
    /// system service` pull a private sandbox *and* a private supervisor, on any number of registries,
    /// with any auth kind podman understands (basic, credHelpers, identitytoken).
    #[test]
    fn authfile_secrets_render_as_env_not_a_podman_login() {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.internal:5000/alpha-sandbox:latest"
            [judge]
            measure_cmd = "./measure.nu"
            direction = "lower"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.internal:5000/alpha-candidate"
            dockerfile = "Dockerfile"
        "#,
        )
        .expect("manifest parses");

        // The supervisor lives on a *different* registry than the sandbox. Under the old
        // `podman login <registry-of-sandbox-image>` this was unpullable; one authfile covers both.
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "ghcr.io/neuralmagic/openshell-supervisor:latest"
            [image]
            loop = "registry.internal:5000/crucible-loop:latest"
            pull_secret = "internal-pull"
            [secrets]
            pull_authfile = "internal-authfile"
            push_authfile = "internal-push"
        "#,
        )
        .expect("profile parses");

        let dir = std::path::Path::new("/opt/crucible/domains/alpha");
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let yaml = render(
            input,
            dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        assert!(yaml.contains("name: REGISTRY_AUTH_FILE"));
        assert!(
            yaml.contains(&format!("value: {PULL_AUTHFILE_PATH}")),
            "REGISTRY_AUTH_FILE points at the mounted authfile"
        );
        assert!(yaml.contains("name: FORGE_AUTHFILE"));
        assert!(yaml.contains("secretName: internal-authfile"), "pull mount");
        assert!(yaml.contains("secretName: internal-push"), "push mount");

        // The credential never passes through a shell, a python one-liner, or a process argv.
        assert!(!yaml.contains("podman login"));
        assert!(!yaml.contains("python3"));
    }

    /// A single-domain manifest with no `[deploy]` block can't be rendered, there's nothing to project
    /// as the build/deploy target, so it must fail loudly with a fix-it, not render a hollow pod.
    #[test]
    fn single_domain_without_deploy_block_fails_with_clear_error() {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "./bump.nu"
            goal = "g"
            [judge]
            measure_cmd = "m"
            direction = "higher"
        "#,
        )
        .expect("manifest parses");
        match RenderInput::from_manifest(&manifest, "alpha") {
            Ok(_) => panic!("expected an error: no [deploy] block"),
            Err(err) => assert!(
                err.to_string().contains("[deploy]"),
                "error names the missing block: {err}"
            ),
        }
    }

    /// A GPU-measured code domain: the manifest's `[measure]` tool contract + the profile's
    /// `[measure]` substrate project the full BROKER_CODEGEN_* env into the loop pod, so onboarding a
    /// codegen domain is declarative (no hand-written codegen JSON in the profile). The tools-defaults
    /// JSON carries the domain's frozen-command contract; the substrate carries the cluster facts.
    #[test]
    fn measure_section_projects_broker_codegen_env() {
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "make the kernel faster"
            sandbox_image = "ghcr.io/neuralmagic/kappa-sandbox:latest"
            [judge]
            measure_cmd = "./gate.py"
            direction = "higher"
            [deploy]
            deploy_name = "kappa"
            [measure]
            gpus = 2
            [measure.build]
            base_image = "ghcr.io/neuralmagic/kappa-base:latest"
            [measure.benchmark]
            cmd = "./bench.sh"
        "#,
        )
        .expect("manifest parses");

        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
            [measure]
            namespace = "crucible-gpu"
            queue = "crucible-measure"
            model_pvc = "prewarmed-weights"
            max_gpus = 8
        "#,
        )
        .expect("profile parses");

        let dir = std::path::Path::new("/opt/crucible/domains/kappa");
        let input = RenderInput::from_manifest(&manifest, "kappa").expect("render input");
        let yaml = render(
            input,
            dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        // The enable flag + the tools-defaults JSON (the frozen-command contract from the manifest).
        assert!(yaml.contains("name: BROKER_CODEGEN"), "enable flag: {yaml}");
        assert!(
            yaml.contains("name: BROKER_CODEGEN_TOOLS_DEFAULTS"),
            "tools-defaults JSON present"
        );
        assert!(
            yaml.contains("ghcr.io/neuralmagic/kappa-base:latest"),
            "build.base_image rides the tools-defaults JSON"
        );
        // The substrate facts (cluster-level) from the profile's [measure].
        assert!(
            yaml.contains("name: BROKER_CODEGEN_NAMESPACE"),
            "substrate namespace"
        );
        assert!(yaml.contains("value: crucible-gpu"), "namespace value");
        assert!(
            yaml.contains("name: BROKER_CODEGEN_QUEUE"),
            "substrate queue"
        );
        assert!(
            yaml.contains("name: BROKER_CODEGEN_MODEL_PVC"),
            "substrate model PVC"
        );
        assert!(
            yaml.contains("name: BROKER_CODEGEN_MAX_GPUS"),
            "substrate GPU ceiling"
        );
        // Never mount the workspace PVC at measure time (a measurement is a function of the digest alone).
        assert!(
            !yaml.contains("BROKER_CODEGEN_WORKSPACE_PVC"),
            "the workspace PVC is deliberately never projected"
        );
        // No [measure].cluster: no spoke mount, env, or hostAliases.
        assert!(!yaml.contains("BROKER_CODEGEN_KUBECONFIG"));
        assert!(!yaml.contains("spoke-kubeconfig"));
        assert!(!yaml.contains("hostAliases"));
    }

    fn spoke_manifest() -> Manifest {
        toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "make the kernel faster"
            sandbox_image = "ghcr.io/neuralmagic/kappa-sandbox:latest"
            [judge]
            measure_cmd = "./gate.py"
            direction = "higher"
            [deploy]
            deploy_name = "kappa"
            [measure]
            gpus = 2
            [measure.build]
            base_image = "ghcr.io/neuralmagic/kappa-base:latest"
            [measure.benchmark]
            cmd = "./bench.sh"
        "#,
        )
        .expect("manifest parses")
    }

    const SPOKE_PROFILE_BASE: &str = r#"
        [cluster]
        loop_namespace = "autoresearch"
        rig_namespace = "rig"
        service_account = "autoresearch-publisher"
        supervisor_image = "registry.example.com/openshell-supervisor:latest"
        [image]
        loop = "registry.example.com/crucible-loop:latest"
        pull_secret = "quay-pull"
        [measure]
        namespace = "crucible-gpu"
        queue = "crucible-measure"
        cluster = "gpu-east"
    "#;

    /// A `[measure].cluster` spoke projects the kubeconfig Secret mount, the spoke env
    /// (BROKER_CODEGEN_KUBECONFIG/CLUSTER/CLUSTER_TIER/PROXY_URL), and the entry's
    /// `host_aliases` as pod-spec hostAliases on the loop pod.
    #[test]
    fn measure_cluster_projects_spoke_mount_env_and_host_aliases() {
        let profile: DeployProfile = toml::from_str(&format!(
            r#"{SPOKE_PROFILE_BASE}
            [clusters.gpu-east]
            kubeconfig_secret = "spoke-gpu-east-kubeconfig"
            proxy_url = "http://10.0.0.9:3128"
            host_aliases = {{ "api.spoke.example" = "10.0.0.1" }}
        "#
        ))
        .expect("profile parses");

        let manifest = spoke_manifest();
        let input = RenderInput::from_manifest(&manifest, "kappa").expect("render input");
        let yaml = render(
            input,
            std::path::Path::new("/opt/crucible/domains/kappa"),
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");

        assert!(yaml.contains("name: BROKER_CODEGEN_CLUSTER"), "{yaml}");
        assert!(yaml.contains("value: gpu-east"));
        assert!(yaml.contains("name: BROKER_CODEGEN_KUBECONFIG"));
        assert!(yaml.contains("value: /etc/crucible/spoke/kubeconfig"));
        assert!(yaml.contains("name: BROKER_CODEGEN_CLUSTER_TIER"));
        assert!(yaml.contains("value: proxy"), "proxy_url wins the tier");
        assert!(yaml.contains("name: BROKER_CODEGEN_PROXY_URL"));
        assert!(yaml.contains("value: http://10.0.0.9:3128"));
        assert!(yaml.contains("secretName: spoke-gpu-east-kubeconfig"));
        assert!(yaml.contains("mountPath: /etc/crucible/spoke"));
        assert!(yaml.contains("hostAliases"));
        assert!(yaml.contains("ip: 10.0.0.1"));
        assert!(yaml.contains("- api.spoke.example"));
    }

    /// A bastioned spoke is schema-accepted but refused at render until the tunnel exists.
    #[test]
    fn bastioned_spoke_is_refused_at_render() {
        let profile: DeployProfile = toml::from_str(&format!(
            r#"{SPOKE_PROFILE_BASE}
            [clusters.gpu-east]
            kubeconfig_secret = "spoke-gpu-east-kubeconfig"
            [clusters.gpu-east.bastion]
            host = "jump.example"
            user = "crucible"
            key_secret = "bastion-key"
        "#
        ))
        .expect("profile parses");

        let manifest = spoke_manifest();
        let input = RenderInput::from_manifest(&manifest, "kappa").expect("render input");
        let err = match render(
            input,
            std::path::Path::new("/opt/crucible/domains/kappa"),
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        ) {
            Err(e) => e,
            Ok(_) => panic!("a bastioned spoke must refuse to render"),
        };
        assert!(err.to_string().contains("not implemented"), "{err:#}");
    }

    /// A domain WITHOUT `[measure]` (the common config-tuning / live-deployment case) emits NO BROKER_CODEGEN_*
    /// env at all, the `if let Some` guard keeps the existing render byte-clean.
    #[test]
    fn no_measure_section_emits_no_broker_codegen_env() {
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");
        let yaml = render_loop_pod(&profile);
        assert!(
            !yaml.contains("BROKER_CODEGEN"),
            "no [measure] => no codegen env: {yaml}"
        );
    }

    // --- kubernetes driver render tests ---

    /// A helper that builds a kubernetes-driver profile from a minimal podman profile string by
    /// injecting `sandbox_driver = "kubernetes"`.
    fn k8s_profile(extra: &str) -> DeployProfile {
        let text = format!(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            sandbox_driver = "kubernetes"
            {extra}
            [image]
            loop = "ghcr.io/neuralmagic/crucible:latest"
            pull_secret = "quay-pull"
            [secrets]
            pull_authfile = "quay-authfile"
        "#
        );
        toml::from_str(&text).expect("k8s profile parses")
    }

    /// buildah's capability set is opt-in per cluster: asking for it where AppArmor is the gate
    /// gets the pod rejected by a restricted PSA/SCC rather than scheduled, so a profile that stays
    /// silent must render exactly as before.
    #[test]
    fn buildah_capabilities_are_opt_in_per_cluster() {
        let with = render_k8s(&k8s_profile("buildah_capabilities = true"));
        assert!(
            with.contains("SYS_ADMIN") && with.contains("SETFCAP") && with.contains("SYS_RESOURCE"),
            "the declared cluster must get the capabilities buildah fails without"
        );
        assert!(
            with.contains("seccompProfile"),
            "seccomp must be Unconfined: RuntimeDefault is what blocks unshare"
        );

        let without = render_k8s(&k8s_profile(""));
        assert!(
            !without.contains("SYS_ADMIN"),
            "an undeclared cluster must not request capabilities it may not hold"
        );
        assert!(
            !without.contains("seccompProfile"),
            "an undeclared cluster keeps the restricted default"
        );
    }

    fn k8s_manifest() -> Manifest {
        loop_manifest()
    }

    fn render_k8s(profile: &DeployProfile) -> String {
        render_k8s_manifest(&k8s_manifest(), profile)
    }

    fn render_k8s_manifest(manifest: &Manifest, profile: &DeployProfile) -> String {
        let dir = std::path::Path::new("/opt/crucible/domains/alpha");
        let input = RenderInput::from_manifest(manifest, "alpha").expect("render input");
        render(
            input,
            dir,
            "crucible.toml",
            profile,
            &RenderOpts {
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
            },
        )
        .expect("render")
    }

    /// The wrapper carries `--compute-driver=kubernetes` and the pod has the `status.podIP`
    /// downward-API env var.
    #[test]
    fn kubernetes_wrapper_passes_compute_driver_flag() {
        let profile = k8s_profile("");
        let yaml = render_k8s(&profile);
        assert!(
            yaml.contains("--compute-driver=kubernetes"),
            "wrapper passes the compute driver: {yaml}"
        );
        assert!(
            !yaml.contains("privileged"),
            "never privileged under the kubernetes driver (sandboxes are sibling pods): {yaml}"
        );
        assert!(
            yaml.contains("name: CRUCIBLE_POD_IP"),
            "downward API pod IP env: {yaml}"
        );
        assert!(
            yaml.contains("fieldPath: status.podIP"),
            "pod IP from downward API: {yaml}"
        );
    }

    /// `state_pvc` makes a run survive its pod: the claim mounts over the domain's state/ dir,
    /// the pod restarts on failure, and the wrapper passes `--resume` when a session log already
    /// exists. Without it the pod stays one-shot (a restart would silently fresh-start a run).
    #[test]
    fn state_pvc_mounts_resumes_and_restarts_on_failure() {
        // String form references an existing claim, never generates one.
        let with = k8s_profile("state_pvc = \"deepgemm-state\"");
        let yaml = render_k8s(&with);
        assert!(yaml.contains("claimName: deepgemm-state"), "{yaml}");
        assert!(
            yaml.contains("mountPath: /opt/crucible/domains/alpha/state"),
            "{yaml}"
        );
        assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");
        assert!(
            yaml.contains(r#"$([ -s "$D/state/session.jsonl" ] && echo --resume)"#),
            "{yaml}"
        );
        assert!(!yaml.contains("kind: PersistentVolumeClaim"), "{yaml}");
        // A named claim is shared, so this run's state is keyed under its own subtree.
        assert!(yaml.contains("subPath: state/alpha"), "{yaml}");

        let without = k8s_profile("");
        let yaml = render_k8s(&without);
        assert!(yaml.contains("restartPolicy: Never"), "{yaml}");
        assert!(!yaml.contains("--resume"), "{yaml}");
        assert!(!yaml.contains("run-state"), "{yaml}");
    }

    /// The subPath keying is for shared claims only, and adding it must not have perturbed the
    /// no-state-pvc render: a profile without the knob renders exactly what it rendered before.
    #[test]
    fn state_subpath_only_for_shared_claims() {
        let dedicated = render_k8s(&k8s_profile(
            r#"[cluster.state_pvc]
            size = "2Gi"
            "#,
        ));
        assert!(dedicated.contains("claimName: alpha-state"), "{dedicated}");
        assert!(
            !dedicated.contains("subPath: state/alpha"),
            "a per-run claim mounts at its root: {dedicated}"
        );

        // Byte-identical: the only mounts carrying a subPath without state_pvc are the pull authfile
        // and (under pack delivery) the staged domain dir, neither of which this profile changes.
        let baseline = render_k8s(&k8s_profile(""));
        let subpaths: Vec<&str> = baseline
            .lines()
            .map(str::trim_start)
            .filter(|l| l.starts_with("subPath:"))
            .collect();
        assert_eq!(
            subpaths,
            vec!["subPath: auth.json"],
            "no state_pvc must render no run-state mount at all: {baseline}"
        );
    }

    /// Table form emits `<run>-state` with the profile's storage class, size, access modes,
    /// labels, and annotations.
    #[test]
    fn state_pvc_template_generates_the_claim() {
        let profile = k8s_profile(
            r#"[cluster.state_pvc]
            storage_class = "shared-vast"
            size = "2Gi"
            access_modes = ["ReadWriteMany"]
            labels = { "cost-center" = "llm-d" }
            annotations = { "backup.example.com/policy" = "none" }
            "#,
        );
        let yaml = render_k8s(&profile);
        assert!(yaml.contains("kind: PersistentVolumeClaim"), "{yaml}");
        assert!(yaml.contains("name: alpha-state"), "{yaml}");
        assert!(yaml.contains("claimName: alpha-state"), "{yaml}");
        assert!(yaml.contains("storageClassName: shared-vast"), "{yaml}");
        assert!(yaml.contains("storage: 2Gi"), "{yaml}");
        assert!(yaml.contains("ReadWriteMany"), "{yaml}");
        assert!(yaml.contains("cost-center: llm-d"), "{yaml}");
        assert!(yaml.contains("backup.example.com/policy: none"), "{yaml}");
        // The render's own labels survive the merge.
        assert!(yaml.contains("crucible/run: alpha"), "{yaml}");
        assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");

        assert!(
            toml::from_str::<DeployProfile>(
                r#"
                [cluster]
                loop_namespace = "a"
                rig_namespace = "a"
                service_account = "a"
                supervisor_image = "img"
                [cluster.state_pvc]
                access_modes = ["ReadWriteTypo"]
                [image]
                loop = "img"
                pull_secret = "s"
                "#
            )
            .is_err(),
            "an unknown access mode must fail at parse"
        );
    }

    /// A domain that builds in-pod (buildah deploy target or `[measure]`) gets AppArmor Unconfined
    /// on the loop container: containerd's default profile denies the mount syscalls buildah needs,
    /// even inside a user namespace. One without stays context-free for restricted PSA/SCC.
    #[test]
    fn kubernetes_loop_apparmor_scoped_to_building_domains() {
        let profile = k8s_profile("");
        // loop_manifest has [deploy.buildah] => the loop pod runs buildah itself.
        let yaml = render_k8s(&profile);
        assert!(
            yaml.contains("appArmorProfile") && yaml.contains("type: Unconfined"),
            "in-pod builds need AppArmor Unconfined on the loop container: {yaml}"
        );
        for (k, v) in [("STORAGE_DRIVER", "vfs"), ("BUILDAH_ISOLATION", "chroot")] {
            assert!(
                yaml.contains(&format!("name: {k}")) && yaml.contains(&format!("value: {v}")),
                "in-pod builds run buildah as {k}={v}: {yaml}"
            );
        }

        // deploy_name only (config tuning, no in-pod buildah) => no securityContext at all.
        let manifest: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [judge]
            measure_cmd = "./measure.nu"
            direction = "lower"
            [deploy]
            deploy_name = "alpha"
        "#,
        )
        .expect("manifest parses");
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let yaml = render(
            input,
            std::path::Path::new("/opt/crucible/domains/alpha"),
            "crucible.toml",
            &profile,
            &RenderOpts {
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
            },
        )
        .expect("render");
        assert!(
            !yaml.contains("appArmorProfile"),
            "no in-pod builds => restricted-PSA-clean loop pod: {yaml}"
        );
        assert!(!yaml.contains("securityContext"), "{yaml}");
        assert!(
            !yaml.contains("STORAGE_DRIVER"),
            "no in-pod builds => no buildah env: {yaml}"
        );
    }

    /// GPU placement rides the loop pod as JSON the engine hands the driver unchanged, and a
    /// profile without it adds nothing.
    #[test]
    fn kubernetes_projects_gpu_sandbox_placement_only_when_configured() {
        let placement = |profile: &DeployProfile| {
            kubernetes_sandbox_env(profile, "sandbox:dev")
                .unwrap()
                .into_iter()
                .find(|e| e.name == crate::openshell::placement::GPU_PLACEMENT_ENV)
                .and_then(|e| e.value)
        };
        assert_eq!(placement(&k8s_profile("")), None);

        let profile = k8s_profile(
            r#"
            [cluster.gpu_sandbox]
            runtime_class_name = "nvidia"
            node_selector = { "nvidia.com/gpu.present" = "true" }
            [[cluster.gpu_sandbox.tolerations]]
            key = "nvidia.com/gpu"
            operator = "Exists"
            effect = "NoSchedule"
            "#,
        );
        let raw = placement(&profile).expect("a configured placement is projected");
        let back: crate::openshell::placement::GpuPlacement =
            serde_json::from_str(&raw).expect("the projection parses back");
        assert_eq!(back, profile.cluster.gpu_sandbox);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).expect("json"),
            serde_json::json!({
                "node_selector": {"nvidia.com/gpu.present": "true"},
                "tolerations": [{"key": "nvidia.com/gpu", "operator": "Exists", "effect": "NoSchedule"}],
                "runtime_class_name": "nvidia",
            }),
            "the keys are the driver's pod config keys and a toleration is the Kubernetes shape"
        );
    }

    fn loop_pod_env(yaml: &str, name: &str) -> Option<String> {
        let pod: core::Pod = serde_norway::from_str(yaml.split("\n---\n").next()?).ok()?;
        pod.spec?
            .containers
            .into_iter()
            .flat_map(|c| c.env.unwrap_or_default())
            .find(|e| e.name == name)?
            .value
    }

    fn loop_pod_service_account(yaml: &str) -> Option<String> {
        let pod: core::Pod = serde_norway::from_str(yaml.split("\n---\n").next()?).ok()?;
        pod.spec?.service_account_name
    }

    /// Sandbox pods run as the loop SA unless the profile names a separate sandbox account, and
    /// naming one moves only the sandbox: the loop pod and the sandbox RBAC the in-pod gateway
    /// uses stay on the loop SA.
    #[test]
    fn sandbox_service_account_defaults_to_the_loop_sa_and_moves_only_the_sandbox() {
        let default = render_k8s(&k8s_profile(""));
        assert_eq!(
            loop_pod_env(&default, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
            Some("autoresearch-publisher")
        );

        let split = render_k8s(&k8s_profile(
            r#"sandbox_service_account = "autoresearch-sandbox""#,
        ));
        assert_eq!(
            loop_pod_env(&split, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
            Some("autoresearch-sandbox")
        );
        assert_eq!(
            loop_pod_service_account(&split).as_deref(),
            Some("autoresearch-publisher")
        );
        assert!(
            split.contains("name: autoresearch-publisher-sandbox"),
            "the gateway's sandbox RBAC stays on the loop SA: {split}"
        );
        assert!(
            !split.contains("name: autoresearch-sandbox\n"),
            "no RBAC object binds the sandbox SA: {split}"
        );
    }

    /// A profile `sandbox_namespace` moves the sandboxes, the gateway's sandbox Role and its
    /// binding there, and the loop pod admits sandbox traffic only from that namespace. The
    /// binding's subject stays the loop SA in the loop namespace.
    /// Isolated sandboxes run as an account of their own in the sandbox namespace, which the
    /// render creates; the loop's account does not exist there.
    #[test]
    fn isolated_sandboxes_get_an_account_of_their_own() {
        let moved = render_k8s(&k8s_profile(r#"sandbox_namespace = "crucible-sandboxes""#));
        assert_eq!(
            loop_pod_env(&moved, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
            Some("crucible-sandbox")
        );
        let accounts: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&moved)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .filter(|d| d["kind"] == "ServiceAccount")
            .collect();
        assert!(
            accounts
                .iter()
                .any(|a| a["metadata"]["name"] == "crucible-sandbox"
                    && a["metadata"]["namespace"] == "crucible-sandboxes"),
            "{moved}"
        );
        let named = render_k8s(&k8s_profile(
            "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_service_account = \"team-sandbox\"",
        ));
        assert_eq!(
            loop_pod_env(&named, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
            Some("team-sandbox")
        );
        assert!(named.contains("name: team-sandbox\n"), "{named}");
    }

    /// The controller discovers each cluster's SPIRE, so its identity on the cluster may read the
    /// resources discovery reads and the keys, and nothing else of SPIRE's.
    #[test]
    fn the_sandbox_reader_may_read_its_clusters_spire() {
        let readers = "sandbox_namespace = \"crucible-sandboxes\"\n\
                       sandbox_readers = [\"crucible-control/crucible-controller\"]";
        let docs = |extra: &str| -> Vec<serde_json::Value> {
            render_k8s(&k8s_profile(extra))
                .split("\n---\n")
                .map(|d| serde_norway::from_str(d).expect("yaml doc"))
                .filter(|d: &serde_json::Value| d["metadata"]["name"] == SPIRE_READER)
                .collect()
        };
        let k8s = docs(readers);
        let role = k8s.iter().find(|d| d["kind"] == "Role").expect("a Role");
        assert_eq!(role["metadata"]["namespace"], "spire-server");
        assert_eq!(
            role["rules"],
            serde_json::json!([
                {"apiGroups": [""], "resources": ["services/proxy"], "verbs": ["get"],
                 "resourceNames": ["spire-spiffe-oidc-discovery-provider",
                                   "http:spire-spiffe-oidc-discovery-provider:80"]},
                {"apiGroups": [""], "resources": ["configmaps"], "verbs": ["get"],
                 "resourceNames": ["spire-server"]},
            ])
        );
        assert!(k8s.iter().all(|d| d["kind"] != "ClusterRole"));
        let binding = k8s.iter().find(|d| d["kind"] == "RoleBinding").unwrap();
        assert_eq!(binding["subjects"][0]["name"], "crucible-controller");

        let ocp = docs(&format!("{readers}\nplatform = \"openshift\""));
        let role = ocp.iter().find(|d| d["kind"] == "Role").unwrap();
        assert_eq!(
            role["metadata"]["namespace"],
            "zero-trust-workload-identity-manager"
        );
        assert_eq!(role["rules"].as_array().unwrap().len(), 1, "keys only");
        let cluster_role = ocp.iter().find(|d| d["kind"] == "ClusterRole").unwrap();
        let resources: Vec<&str> = cluster_role["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["resources"][0].as_str().unwrap())
            .collect();
        assert_eq!(
            resources,
            [
                "zerotrustworkloadidentitymanagers",
                "spireoidcdiscoveryproviders"
            ]
        );
        assert!(ocp.iter().any(|d| d["kind"] == "ClusterRoleBinding"));

        let profile = k8s_profile(&format!("{readers}\nplatform = \"openshift\""));
        let manifest = k8s_manifest();
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let flagged = render(
            input,
            std::path::Path::new("/opt/crucible/domains/alpha"),
            "crucible.toml",
            &profile,
            &RenderOpts {
                platform: Some(forge::fleet::Platform::Kubernetes),
                ..RenderOpts::default()
            },
        )
        .expect("render");
        let role: serde_json::Value = flagged
            .split("\n---\n")
            .map(|d| serde_norway::from_str::<serde_json::Value>(d).expect("yaml doc"))
            .find(|d| d["metadata"]["name"] == SPIRE_READER && d["kind"] == "Role")
            .expect("a Role");
        assert_eq!(
            role["metadata"]["namespace"], "spire-server",
            "--platform wins over the profile's platform"
        );

        assert!(
            docs("sandbox_namespace = \"crucible-sandboxes\"").is_empty(),
            "no reader, no grant"
        );
    }

    #[test]
    fn an_isolated_gateway_leaves_the_loop_sa_no_verbs_in_the_sandbox_namespace() {
        let moved = render_k8s(&k8s_profile(r#"sandbox_namespace = "crucible-sandboxes""#));
        let docs: Vec<serde_json::Value> = moved
            .split("\n---\n")
            .map(|d| serde_norway::from_str(d).expect("yaml doc"))
            .collect();
        let names_loop_sa =
            |d: &serde_json::Value| {
                d["subjects"].as_array().into_iter().flatten().any(|s| {
                    s["name"] == "autoresearch-publisher" && s["namespace"] == "autoresearch"
                })
            };
        for d in &docs {
            let kind = d["kind"].as_str().unwrap_or_default();
            let grants_in_sandbox_ns = (kind == "RoleBinding"
                && d["metadata"]["namespace"] == "crucible-sandboxes")
                || kind == "ClusterRoleBinding";
            assert!(
                !(grants_in_sandbox_ns && names_loop_sa(d)),
                "the loop SA is granted verbs that reach the sandbox namespace: {d}"
            );
        }
        let netpol = docs
            .iter()
            .find(|d| d["kind"] == "NetworkPolicy")
            .expect("netpol");
        let ports: Vec<i64> = netpol["spec"]["ingress"][0]["ports"]
            .as_array()
            .expect("ports")
            .iter()
            .filter_map(|p| p["port"].as_i64())
            .collect();
        assert!(
            !ports.contains(&i64::from(GATEWAY_PORT)),
            "the gateway no longer listens in the loop pod: {ports:?}"
        );

        let shared = render_k8s(&k8s_profile(""));
        assert!(
            shared.contains("name: autoresearch-publisher-sandbox"),
            "without a sandbox namespace the in-pod gateway keeps the loop SA's RBAC"
        );
    }

    /// The controller's signing key Secret sits in the controller's own namespace, the one its
    /// identity in `sandbox_readers` lives in. Nothing the loop render emits may let the loop SA
    /// read Secrets there, or anywhere through a cluster-wide grant.
    #[test]
    fn the_loop_sa_is_never_granted_secrets_in_the_controller_namespace() {
        for extra in [
            "",
            "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_readers = [\"crucible-control/crucible-controller\"]",
        ] {
            let yaml = render_k8s(&k8s_profile(extra));
            let docs: Vec<serde_json::Value> = yaml
                .split("\n---\n")
                .map(|d| serde_norway::from_str(d).expect("yaml doc"))
                .collect();
            let names_loop_sa = |d: &serde_json::Value| {
                d["subjects"].as_array().into_iter().flatten().any(|s| {
                    s["name"] == "autoresearch-publisher" && s["namespace"] == "autoresearch"
                })
            };
            let role_grants_secrets = |kind: &str, name: &serde_json::Value| {
                docs.iter()
                    .filter(|d| d["kind"] == kind && d["metadata"]["name"] == *name)
                    .flat_map(|d| d["rules"].as_array().cloned().unwrap_or_default())
                    .any(|rule| {
                        rule["resources"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|r| r == "secrets" || r == "*")
                    })
            };
            for d in docs.iter().filter(|d| names_loop_sa(d)) {
                let kind = d["kind"].as_str().unwrap_or_default();
                let role_kind = d["roleRef"]["kind"].as_str().unwrap_or_default();
                let role = &d["roleRef"]["name"];
                assert_ne!(
                    d["metadata"]["namespace"], "crucible-control",
                    "a binding for the loop SA in the controller namespace: {d}"
                );
                if kind == "ClusterRoleBinding" || role_kind == "ClusterRole" {
                    assert!(
                        !role_grants_secrets("ClusterRole", role),
                        "a cluster role bound to the loop SA reaches Secrets: {d}"
                    );
                    assert!(
                        !matches!(role.as_str(), Some("admin" | "edit" | "cluster-admin"))
                            || d["metadata"]["namespace"] == "rig",
                        "a built-in role bound to the loop SA outside the rig namespace: {d}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_controller_identity_is_granted_dispatch_in_the_loop_namespace() {
        let none = render_k8s(&k8s_profile(""));
        assert!(!none.contains("name: crucible-dispatch"), "{none}");
        for extra in [
            "sandbox_readers = [\"crucible-control/crucible-controller\"]",
            "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_readers = [\"crucible-control/crucible-controller\"]",
        ] {
            let yaml = render_k8s(&k8s_profile(extra));
            let role = rendered_roles(&yaml)
                .into_iter()
                .find(|r| r.metadata.name.as_deref() == Some("crucible-dispatch"))
                .unwrap_or_else(|| panic!("no dispatch Role: {yaml}"));
            assert_eq!(role.metadata.namespace.as_deref(), Some("autoresearch"));
            let rules = role.rules.unwrap_or_default();
            assert_eq!(rules, crate::deploy::render::dispatch::rules());
            let mut secret_verbs = secret_verbs_granted(&rules);
            secret_verbs.sort();
            assert_eq!(secret_verbs, ["create", "delete", "list", "patch"]);
            let binding: rbac::RoleBinding = serde_norway::from_str(
                docs_of_kind(&yaml, "RoleBinding")
                    .find(|d| d.contains("name: crucible-dispatch\n"))
                    .expect("dispatch RoleBinding"),
            )
            .expect("RoleBinding parses");
            assert_eq!(binding.metadata.namespace.as_deref(), Some("autoresearch"));
            assert_eq!(binding.role_ref.name, "crucible-dispatch");
            let subjects = binding.subjects.expect("subjects");
            assert_eq!(subjects.len(), 1);
            assert_eq!(subjects[0].name, "crucible-controller");
            assert_eq!(subjects[0].namespace.as_deref(), Some("crucible-control"));
        }
    }

    #[test]
    fn the_render_leaves_the_spiffe_socket_to_the_agent_delivery() {
        let with = render_k8s(&k8s_profile(
            r#"sandbox_spiffe_socket = "/run/spire/agent.sock""#,
        ));
        assert_eq!(loop_pod_env(&with, "CRUCIBLE_SANDBOX_SPIFFE_SOCKET"), None);
    }

    #[test]
    fn a_sandbox_namespace_moves_the_sandboxes_and_their_rbac() {
        let default = render_k8s(&k8s_profile(""));
        assert_eq!(
            loop_pod_env(&default, "CRUCIBLE_SANDBOX_NAMESPACE").as_deref(),
            Some("autoresearch")
        );
        assert!(
            !default.contains("kubernetes.io/metadata.name"),
            "{default}"
        );

        let moved = render_k8s(&k8s_profile(r#"sandbox_namespace = "crucible-sandboxes""#));
        assert_eq!(
            loop_pod_env(&moved, "CRUCIBLE_SANDBOX_NAMESPACE").as_deref(),
            Some("crucible-sandboxes")
        );
        let docs: Vec<serde_json::Value> = moved
            .split("\n---\n")
            .map(|d| serde_norway::from_str(d).expect("yaml doc"))
            .collect();
        let named = |kind: &str| {
            docs.iter()
                .find(|d| {
                    d["kind"] == kind
                        && d["metadata"]["name"] == "crucible-openshell-gateway-sandbox"
                })
                .unwrap_or_else(|| panic!("no {kind}: {moved}"))
        };
        assert_eq!(named("Role")["metadata"]["namespace"], "crucible-sandboxes");
        let binding = named("RoleBinding");
        assert_eq!(binding["metadata"]["namespace"], "crucible-sandboxes");
        assert_eq!(
            binding["subjects"][0],
            serde_json::json!({"kind": "ServiceAccount", "name": "crucible-openshell-gateway", "namespace": "crucible-sandboxes"})
        );
        assert!(
            docs.iter().any(|d| d["kind"] == "ServiceAccount"
                && d["metadata"]["name"] == "crucible-openshell-gateway"
                && d["metadata"]["namespace"] == "crucible-sandboxes"),
            "{moved}"
        );
        let netpol = docs
            .iter()
            .find(|d| d["kind"] == "NetworkPolicy")
            .expect("netpol");
        assert!(
            !moved.contains("crucible-sandbox-reader"),
            "no readers named, no reader RBAC: {moved}"
        );
        let read = render_k8s(&k8s_profile(
            "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_readers = [\"crucible-control/crucible-controller\"]",
        ));
        let read_docs: Vec<serde_json::Value> = read
            .split("\n---\n")
            .map(|d| serde_norway::from_str(d).expect("yaml doc"))
            .collect();
        let reader = |kind: &str| {
            read_docs
                .iter()
                .find(|d| d["kind"] == kind && d["metadata"]["name"] == "crucible-sandbox-reader")
                .unwrap_or_else(|| panic!("no reader {kind}: {read}"))
        };
        assert_eq!(
            reader("Role")["metadata"]["namespace"],
            "crucible-sandboxes"
        );
        assert_eq!(
            reader("Role")["rules"],
            serde_json::json!([
                {"apiGroups": ["agents.x-k8s.io"], "resources": ["sandboxes"], "verbs": ["get", "list", "patch", "delete"]},
                {"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list", "create", "delete"]},
                {"apiGroups": [""], "resources": ["pods/finalizers"], "verbs": ["update"]},
                {"apiGroups": [""], "resources": ["services", "secrets"], "verbs": ["list", "create", "delete"]},
                {"apiGroups": ["networking.k8s.io"], "resources": ["networkpolicies"], "verbs": ["list", "create", "delete"]}
            ]),
            "the controller starts and tears down each run's gateway there"
        );
        let loop_services = read_docs
            .iter()
            .find(|d| {
                d["kind"] == "Role" && d["metadata"]["name"] == "crucible-gateway-loop-services"
            })
            .unwrap_or_else(|| panic!("no loop Service Role: {read}"));
        assert_eq!(loop_services["metadata"]["namespace"], "autoresearch");
        assert_eq!(
            loop_services["rules"],
            serde_json::json!([{"apiGroups": [""], "resources": ["services"], "verbs": ["list", "create", "delete"]}])
        );
        assert_eq!(
            reader("RoleBinding")["subjects"][0],
            serde_json::json!({"kind": "ServiceAccount", "name": "crucible-controller", "namespace": "crucible-control"})
        );
        for peer in netpol["spec"]["ingress"][0]["from"]
            .as_array()
            .expect("peers")
        {
            assert_eq!(
                peer["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
                "crucible-sandboxes",
                "{peer}"
            );
        }
    }

    /// The sandbox driver config env vars are projected: namespace, service account, default
    /// image, image pull secrets, app armor profile.
    #[test]
    fn kubernetes_projects_sandbox_driver_config_env() {
        let profile = k8s_profile("");
        let yaml = render_k8s(&profile);
        assert!(
            yaml.contains("name: CRUCIBLE_SANDBOX_NAMESPACE"),
            "sandbox namespace env: {yaml}"
        );
        assert!(
            yaml.contains("name: CRUCIBLE_SANDBOX_SERVICE_ACCOUNT"),
            "sandbox SA env: {yaml}"
        );
        assert!(
            yaml.contains("name: CRUCIBLE_SANDBOX_DEFAULT_IMAGE"),
            "sandbox default image env: {yaml}"
        );
        assert!(
            yaml.contains("name: CRUCIBLE_SANDBOX_IMAGE_PULL_SECRETS"),
            "sandbox pull secrets env: {yaml}"
        );
        assert!(
            !yaml.contains("CRUCIBLE_SANDBOX_APP_ARMOR_PROFILE"),
            "v0.1.2's kubernetes driver has no app_armor_profile key: {yaml}"
        );
        assert!(
            yaml.contains("name: OPENSHELL_SANDBOX_RUNTIME_IMAGE"),
            "sandbox runtime image env: {yaml}"
        );
    }

    /// `HOST_IP` carries the node IP from the downward API so a profile can point at a node-local
    /// collector, and it MUST be emitted before the profile's own `[env]`. kubelet expands `$(VAR)`
    /// only against vars defined earlier in the same container and passes an unresolvable reference
    /// through as its literal text, so the wrong order yields an endpoint of `http://$(HOST_IP):4317`
    /// that fails at the exporter instead of at render.
    #[test]
    fn host_ip_precedes_the_profile_env_that_expands_it() {
        let profile = k8s_profile(
            r#"
            [env]
            OTEL_EXPORTER_OTLP_ENDPOINT = "http://$(HOST_IP):4317"
        "#,
        );
        let yaml = render_k8s(&profile);

        assert!(
            yaml.contains("fieldPath: status.hostIP"),
            "HOST_IP comes from the downward API: {yaml}"
        );

        let host_ip = yaml
            .find("name: HOST_IP")
            .expect("HOST_IP env on the loop pod");
        let endpoint = yaml
            .find("name: OTEL_EXPORTER_OTLP_ENDPOINT")
            .expect("profile env on the loop pod");
        assert!(
            host_ip < endpoint,
            "HOST_IP must precede the profile env referencing it ({host_ip} vs {endpoint}): {yaml}"
        );
    }

    /// Every loop-pod span carries `k8s.pod.name`, which is what groups one run's turns while the
    /// run is still going (the run span only reaches the backend when it ends). The value
    /// interpolates `CRUCIBLE_POD_NAME`/`CRUCIBLE_POD_NAMESPACE`, so both must be defined ahead of
    /// it or kubelet passes the reference through as literal text and the backend gets a pod named
    /// `$(CRUCIBLE_POD_NAME)`.
    #[test]
    fn resource_attrs_follow_the_pod_identity_they_interpolate() {
        let yaml = render_k8s(&k8s_profile(""));

        let attrs = yaml
            .find("name: OTEL_RESOURCE_ATTRIBUTES")
            .expect("resource attrs on the loop pod");
        for var in ["CRUCIBLE_POD_NAME", "CRUCIBLE_POD_NAMESPACE"] {
            let defined = yaml
                .find(&format!("name: {var}"))
                .unwrap_or_else(|| panic!("{var} env on the loop pod: {yaml}"));
            assert!(
                defined < attrs,
                "{var} must precede OTEL_RESOURCE_ATTRIBUTES ({defined} vs {attrs}): {yaml}"
            );
        }
        assert!(
            yaml.contains("k8s.pod.name=$(CRUCIBLE_POD_NAME)"),
            "pod name is the grouping key: {yaml}"
        );
    }

    /// The run-identity stamps the broker's distress page prints. The broker inherits the loop
    /// pod's env, so rendering them here is the entire plumbing; the profile's own [env] must
    /// still be able to override them, which means they render BEFORE it.
    #[test]
    fn run_identity_env_renders_before_the_profile_env_that_can_override_it() {
        let profile = k8s_profile(
            r#"
            [env]
            CRUCIBLE_RUN_NAME = "override"
        "#,
        );
        let yaml = render_k8s(&profile);
        for var in [
            "CRUCIBLE_RUN_NAME",
            "CRUCIBLE_ITERATIONS",
            "CRUCIBLE_LOOP_IMAGE",
        ] {
            assert!(
                yaml.contains(&format!("name: {var}")),
                "{var} missing: {yaml}"
            );
        }
        let default = yaml
            .find("name: CRUCIBLE_RUN_NAME")
            .expect("the rendered default");
        let overridden = yaml
            .rfind("name: CRUCIBLE_RUN_NAME")
            .expect("the profile override");
        assert!(
            default < overridden,
            "the profile's value must come last (last one wins): {yaml}"
        );
        assert!(
            yaml.contains("name: CRUCIBLE_ITERATIONS\n      value: '1'"),
            "the iteration cap renders as its own value: {yaml}"
        );
    }

    /// A profile setting `OTEL_RESOURCE_ATTRIBUTES` itself wins: duplicate env names resolve
    /// last-one-wins, and the profile's block is emitted after the default.
    #[test]
    fn profile_resource_attrs_override_the_default() {
        let profile = k8s_profile(
            r#"
            [env]
            OTEL_RESOURCE_ATTRIBUTES = "deployment.environment=bespoke"
        "#,
        );
        let yaml = render_k8s(&profile);
        let first = yaml
            .find("name: OTEL_RESOURCE_ATTRIBUTES")
            .expect("default resource attrs");
        let last = yaml
            .rfind("name: OTEL_RESOURCE_ATTRIBUTES")
            .expect("profile resource attrs");
        assert!(first < last, "the profile's copy comes last: {yaml}");
        assert!(
            yaml[last..].contains("deployment.environment=bespoke"),
            "the profile's value is the winning one: {yaml}"
        );
    }

    /// Under kubernetes the Role, RoleBinding, ClusterRole, and ClusterRoleBinding for the
    /// sandbox CRD + tokenreviews + nodes are emitted alongside the existing edit RoleBinding.
    #[test]
    fn kubernetes_emits_sandbox_rbac() {
        let profile = k8s_profile("");
        let yaml = render_k8s(&profile);
        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        // pod + edit RoleBinding + netpol + Role + sandbox RoleBinding + ClusterRole + ClusterRoleBinding
        assert_eq!(docs.len(), 7, "7 docs for kubernetes: {yaml}");

        // The sandbox Role with the CRD verbs.
        let role_doc = docs
            .iter()
            .find(|d| d.contains("kind: Role") && d.contains("sandbox"))
            .expect("sandbox Role doc");
        assert!(
            role_doc.contains("agents.x-k8s.io"),
            "sandbox CRD apiGroup: {role_doc}"
        );
        assert!(role_doc.contains("sandboxes"), "sandboxes resource");
        assert!(
            role_doc.contains("sandboxes/status"),
            "sandboxes/status resource"
        );
        for verb in &[
            "create", "delete", "get", "list", "patch", "update", "watch",
        ] {
            assert!(
                role_doc.contains(&format!("- {verb}")),
                "verb {verb} in sandbox Role: {role_doc}"
            );
        }
        assert!(role_doc.contains("events"), "events resource");
        assert!(role_doc.contains("pods"), "pods resource");
        assert!(
            role_doc.contains("secrets"),
            "secrets resource (the published client-TLS Secret): {role_doc}"
        );
        assert!(
            !role_doc.contains("resourceNames"),
            "the gateway creates a fresh Secret per boot, so no Secret name is pinned: {role_doc}"
        );
        let secrets_create_unscoped = role_doc.split("- apiGroups").any(|rule| {
            rule.contains("secrets") && rule.contains("create") && !rule.contains("resourceNames")
        });
        assert!(
            secrets_create_unscoped,
            "secrets create rule must not carry resourceNames: {role_doc}"
        );

        // The sandbox RoleBinding.
        let sandbox_rb = docs
            .iter()
            .find(|d| {
                d.contains("kind: RoleBinding") && d.contains("sandbox") && d.contains("kind: Role")
            })
            .expect("sandbox RoleBinding doc");
        assert!(
            sandbox_rb.contains("autoresearch-publisher-sandbox"),
            "binding name: {sandbox_rb}"
        );

        // The ClusterRole: tokenreviews + nodes.
        let cr_doc = docs
            .iter()
            .find(|d| d.contains("kind: ClusterRole") && !d.contains("Binding"))
            .expect("ClusterRole doc");
        assert!(
            cr_doc.contains("authentication.k8s.io"),
            "tokenreviews apiGroup: {cr_doc}"
        );
        assert!(cr_doc.contains("tokenreviews"), "tokenreviews resource");
        assert!(
            cr_doc.contains("- create"),
            "tokenreviews create verb: {cr_doc}"
        );
        assert!(cr_doc.contains("nodes"), "nodes resource: {cr_doc}");
        for verb in &["get", "list", "watch"] {
            assert!(
                cr_doc.contains(&format!("- {verb}")),
                "verb {verb} in ClusterRole: {cr_doc}"
            );
        }

        // The ClusterRoleBinding.
        let crb_doc = docs
            .iter()
            .find(|d| d.contains("kind: ClusterRoleBinding"))
            .expect("ClusterRoleBinding doc");
        assert!(
            crb_doc.contains("node-reader"),
            "ClusterRoleBinding name: {crb_doc}"
        );
        assert!(
            crb_doc.contains("autoresearch-publisher"),
            "subject SA: {crb_doc}"
        );
    }

    fn docs_of_kind<'a>(yaml: &'a str, kind: &str) -> impl Iterator<Item = &'a str> {
        let line = format!("kind: {kind}");
        yaml.split("\n---\n")
            .filter(move |d| d.lines().any(|l| l == line))
    }

    fn rendered_roles(yaml: &str) -> Vec<rbac::Role> {
        docs_of_kind(yaml, "Role")
            .map(|d| serde_norway::from_str(d).expect("Role parses"))
            .collect()
    }

    fn secret_verbs_granted(rules: &[rbac::PolicyRule]) -> Vec<String> {
        rules
            .iter()
            .filter(|rule| rule.resources.iter().flatten().any(|res| res == "secrets"))
            .flat_map(|rule| rule.verbs.iter().cloned())
            .collect()
    }

    fn env_value(env: &[core::EnvVar], name: &str) -> Option<String> {
        env.iter().find(|e| e.name == name)?.value.clone()
    }

    fn downward_field(env: &[core::EnvVar], name: &str) -> Option<String> {
        env.iter()
            .find(|e| e.name == name)?
            .value_from
            .as_ref()?
            .field_ref
            .as_ref()
            .map(|f| f.field_path.clone())
    }

    #[test]
    fn a_turn_pod_is_granted_exactly_the_secret_access_its_gateway_publishes_with() {
        let profile = k8s_profile("");
        let rbac_yaml = render_k8s(&profile);
        let turn_name = "crucible-turn-owner-repo-42-abcd";
        let mut opts = TurnOpts::new(
            TurnKind::Scope,
            turn_name,
            "owner/repo#42",
            "https://github.com/owner/repo.git",
            "registry.example.com/alpha-sandbox:latest",
        );
        opts.max_cost = 1.0;
        let turn: core::Pod =
            serde_norway::from_str(&render_turn(&profile, &opts).expect("render turn"))
                .expect("turn Pod parses");
        let spec = turn.spec.as_ref().expect("turn spec");
        let env = spec
            .containers
            .iter()
            .find(|c| c.name == "turn")
            .and_then(|c| c.env.clone())
            .expect("turn env");

        assert_eq!(
            downward_field(&env, crucible_contract::ENV_POD_NAME).as_deref(),
            Some("metadata.name"),
            "without its pod name the gateway falls back to the shared, applied Secret"
        );
        assert_eq!(
            downward_field(&env, "CRUCIBLE_POD_UID").as_deref(),
            Some("metadata.uid")
        );
        let published =
            ClientTlsSecret::for_pod(turn_name.to_string(), "uid".to_string(), "000000000001");
        assert_eq!(published.verb(), PublishVerb::Create);
        let publish_ns = env_value(&env, "CRUCIBLE_SANDBOX_NAMESPACE").expect("sandbox namespace");

        let roles = rendered_roles(&rbac_yaml);
        let sandbox_role = roles
            .iter()
            .find(|r| r.metadata.name.as_deref() == Some("autoresearch-publisher-sandbox"))
            .expect("sandbox Role");
        assert_eq!(
            sandbox_role.metadata.namespace.as_deref(),
            Some(publish_ns.as_str())
        );
        let rules = sandbox_role.rules.clone().unwrap_or_default();
        let mut verbs = secret_verbs_granted(&rules);
        verbs.sort();
        assert_eq!(
            verbs,
            vec!["create".to_string(), "delete".to_string()],
            "a fresh per-boot Secret needs only create; no get or patch: {rbac_yaml}"
        );
        assert!(
            rules
                .iter()
                .filter(|r| r.resources.iter().flatten().any(|res| res == "secrets"))
                .all(|r| r.resource_names.is_none()),
            "the per-boot name can't be pinned, and create can't be name-scoped anyway"
        );

        let binding: rbac::RoleBinding = serde_norway::from_str(
            docs_of_kind(&rbac_yaml, "RoleBinding")
                .find(|d| d.contains("name: autoresearch-publisher-sandbox\n"))
                .expect("sandbox RoleBinding"),
        )
        .expect("RoleBinding parses");
        assert_eq!(binding.role_ref.name, "autoresearch-publisher-sandbox");
        let subjects = binding.subjects.expect("subjects");
        assert_eq!(subjects.len(), 1);
        assert_eq!(
            Some(subjects[0].name.as_str()),
            spec.service_account_name.as_deref(),
            "the grant must bind the account the turn pod runs as"
        );
        assert_eq!(subjects[0].namespace.as_deref(), Some(publish_ns.as_str()));

        let cluster_roles: Vec<rbac::ClusterRole> = docs_of_kind(&rbac_yaml, "ClusterRole")
            .map(|d| serde_norway::from_str(d).expect("ClusterRole parses"))
            .collect();
        for cr in &cluster_roles {
            assert!(
                secret_verbs_granted(&cr.rules.clone().unwrap_or_default()).is_empty(),
                "no cluster-wide Secret access: {rbac_yaml}"
            );
        }
    }

    /// Every `(apiGroup, resource, resourceNames) -> verbs` grant in one rendered RBAC doc.
    fn rbac_grants(
        rules: &[rbac::PolicyRule],
    ) -> BTreeMap<(String, String, Vec<String>), Vec<String>> {
        let mut grants = BTreeMap::new();
        for rule in rules {
            for group in rule.api_groups.iter().flatten() {
                for resource in rule.resources.iter().flatten() {
                    let mut verbs = rule.verbs.clone();
                    verbs.sort();
                    grants.insert(
                        (
                            group.clone(),
                            resource.clone(),
                            rule.resource_names.clone().unwrap_or_default(),
                        ),
                        verbs,
                    );
                }
            }
        }
        grants
    }

    /// The Role and ClusterRole grant exactly what OpenShell v0.1.2's helm chart grants its
    /// gateway in shared mode with `allowDriverConfig`.
    #[test]
    fn the_sandbox_rbac_matches_the_openshell_chart() {
        let yaml = render_k8s(&k8s_profile(""));
        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        let role: rbac::Role = docs
            .iter()
            .find(|d| d.starts_with("apiVersion: rbac.authorization.k8s.io/v1\nkind: Role\n"))
            .map(|d| serde_norway::from_str(d).expect("Role parses"))
            .expect("Role doc");
        let cluster_role: rbac::ClusterRole = docs
            .iter()
            .find(|d| {
                d.starts_with("apiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRole\n")
            })
            .map(|d| serde_norway::from_str(d).expect("ClusterRole parses"))
            .expect("ClusterRole doc");
        let grant = |group: &str, resource: &str, names: &[&str], verbs: &[&str]| {
            let mut verbs: Vec<String> = verbs.iter().map(|v| v.to_string()).collect();
            verbs.sort();
            (
                (
                    group.to_string(),
                    resource.to_string(),
                    names.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
                ),
                verbs,
            )
        };
        let crud = [
            "create", "delete", "get", "list", "patch", "update", "watch",
        ];
        assert_eq!(
            rbac_grants(role.rules.as_deref().unwrap_or_default()),
            BTreeMap::from([
                grant("agents.x-k8s.io", "sandboxes", &[], &crud),
                grant("agents.x-k8s.io", "sandboxes/status", &[], &crud),
                grant("", "events", &[], &["get", "list", "watch"]),
                grant(
                    "",
                    "pods",
                    &[],
                    &["create", "delete", "get", "list", "patch", "watch"]
                ),
                grant("", "services", &[], &["create", "get"]),
                grant(
                    "networking.k8s.io",
                    "networkpolicies",
                    &[],
                    &["create", "get"]
                ),
                grant("", "persistentvolumeclaims", &[], &["get"]),
                grant("", "secrets", &[], &["create", "delete"]),
                grant("", "configmaps", &[], &["create", "delete", "get"]),
            ])
        );
        assert_eq!(
            rbac_grants(cluster_role.rules.as_deref().unwrap_or_default()),
            BTreeMap::from([
                grant("authentication.k8s.io", "tokenreviews", &[], &["create"]),
                grant("", "nodes", &[], &["get", "list", "watch"]),
                grant("node.k8s.io", "runtimeclasses", &[], &["get"]),
                grant("scheduling.k8s.io", "priorityclasses", &[], &["get"]),
                grant("", "namespaces", &[], &["get"]),
            ])
        );
    }

    /// The NetworkPolicy under kubernetes allows ingress from sandbox pods (the openshell
    /// managed-by label) on the gateway port (17670), broker port (8849), OTLP collector port
    /// (17671), and each `[mcp]` server's port.
    #[test]
    fn kubernetes_netpol_allows_sandbox_ingress_on_the_engines_ports() {
        let profile = k8s_profile("");
        let mut manifest = k8s_manifest();
        manifest.mcp.insert(
            "buildit".into(),
            crate::manifest::McpCfg {
                bin: "buildit".into(),
                ..Default::default()
            },
        );
        let yaml = render_k8s_manifest(&manifest, &profile);
        let docs: Vec<&str> = yaml.split("\n---\n").collect();
        let netpol = docs
            .iter()
            .find(|d| d.contains("kind: NetworkPolicy"))
            .expect("netpol doc");

        // Ingress rules exist (under podman there are none).
        assert!(
            netpol.contains("ingress:"),
            "kubernetes netpol has ingress rules: {netpol}"
        );
        // The selector uses the openshell managed-by label.
        assert!(
            netpol.contains("openshell.ai/managed-by: openshell"),
            "sandbox podSelector: {netpol}"
        );
        assert!(
            netpol.contains("port: 17670"),
            "gateway port in netpol: {netpol}"
        );
        assert!(
            netpol.contains("port: 8849"),
            "broker port in netpol: {netpol}"
        );
        assert!(
            netpol.contains("port: 17671"),
            "otel collector port in netpol: {netpol}"
        );
        assert!(
            netpol.contains("port: 8850"),
            "mcp port in netpol: {netpol}"
        );
        assert!(
            !netpol.contains("port: 8848"),
            "no buildit port without [buildit]: {netpol}"
        );
        let with_buildit = k8s_profile("[buildit]\nnamespace = \"crucible-builds\"\n");
        let yaml = render_k8s_manifest(&manifest, &with_buildit);
        let docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&yaml)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .collect();
        let named = |kind: &str| {
            docs.iter()
                .find(|d| {
                    d["kind"] == kind && d["metadata"]["name"] == "autoresearch-publisher-buildit"
                })
                .unwrap_or_else(|| panic!("a buildit {kind}: {yaml}"))
        };
        let role = named("Role");
        assert_eq!(
            role["metadata"]["namespace"], "crucible-builds",
            "builder pod rights never land in the loop namespace"
        );
        assert_eq!(
            role["rules"],
            serde_json::json!([
                {"apiGroups": ["batch"], "resources": ["jobs"], "verbs": ["create", "delete", "get", "list", "patch", "watch"]},
                {"apiGroups": [""], "resources": ["secrets"], "verbs": ["create"]},
                {"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list", "watch"]},
                {"apiGroups": [""], "resources": ["pods/log"], "verbs": ["get"]},
            ])
        );
        let images = |suffix: &str| {
            docs.iter()
                .find(|d| {
                    d["kind"] == "RoleBinding"
                        && d["metadata"]["name"]
                            == format!("autoresearch-publisher-buildit-image-{suffix}").as_str()
                })
                .unwrap_or_else(|| panic!("the image {suffix} binding: {yaml}"))
        };
        assert_eq!(
            images("builders")["roleRef"]["name"],
            "system:image-builder"
        );
        assert_eq!(images("builders")["subjects"][0]["name"], "default");
        assert_eq!(
            images("builders")["subjects"][0]["namespace"],
            "crucible-builds"
        );
        assert_eq!(images("pullers")["roleRef"]["name"], "system:image-puller");
        assert_eq!(
            images("pullers")["subjects"][0]["name"],
            "system:serviceaccounts"
        );
        let binding = named("RoleBinding");
        assert_eq!(binding["metadata"]["namespace"], "crucible-builds");
        assert_eq!(binding["roleRef"]["kind"], "Role");
        assert_eq!(binding["subjects"][0]["name"], "autoresearch-publisher");
        assert_eq!(binding["subjects"][0]["namespace"], "autoresearch");
        assert!(
            !render_k8s_manifest(&manifest, &k8s_profile("")).contains("-buildit"),
            "no buildit rights without [buildit]"
        );
        assert!(
            !yaml.contains("crucible-buildit-reaper"),
            "no reaper grant without sandbox_readers"
        );
        let with_readers = k8s_profile(
            "sandbox_readers = [\"crucible-control/crucible-controller\"]\n\
             [buildit]\nnamespace = \"crucible-builds\"\n",
        );
        let reaper_yaml = render_k8s_manifest(&manifest, &with_readers);
        let reaper_docs: Vec<serde_json::Value> =
            serde_norway::Deserializer::from_str(&reaper_yaml)
                .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
                .collect();
        let reaper_role = reaper_docs
            .iter()
            .find(|d| d["kind"] == "Role" && d["metadata"]["name"] == "crucible-buildit-reaper")
            .unwrap_or_else(|| panic!("buildit reaper Role: {reaper_yaml}"));
        assert_eq!(reaper_role["metadata"]["namespace"], "crucible-builds");
        assert_eq!(
            reaper_role["rules"],
            serde_json::json!([
                {"apiGroups": ["batch"], "resources": ["jobs"], "verbs": ["list", "delete"]},
            ])
        );
        let reaper_binding = reaper_docs
            .iter()
            .find(|d| {
                d["kind"] == "RoleBinding" && d["metadata"]["name"] == "crucible-buildit-reaper"
            })
            .unwrap_or_else(|| panic!("buildit reaper RoleBinding: {reaper_yaml}"));
        assert_eq!(reaper_binding["metadata"]["namespace"], "crucible-builds");
        assert_eq!(reaper_binding["subjects"][0]["name"], "crucible-controller");
        assert_eq!(
            reaper_binding["subjects"][0]["namespace"],
            "crucible-control"
        );
        let builders = docs
            .iter()
            .find(|d| d["kind"] == "NetworkPolicy" && d["metadata"]["name"] == BUILDER_NETPOL)
            .unwrap_or_else(|| panic!("the builder pods' NetworkPolicy: {yaml}"));
        assert_eq!(builders["metadata"]["namespace"], "crucible-builds");
        assert_eq!(
            builders["spec"]["podSelector"]["matchLabels"]["buildit.dev/managed-by"],
            "mcp"
        );
        assert_eq!(
            builders["spec"]["policyTypes"],
            serde_json::json!(["Ingress", "Egress"])
        );
        assert!(
            builders["spec"].get("ingress").is_none(),
            "no ingress at all"
        );
        let egress = builders["spec"]["egress"].as_array().unwrap();
        assert_eq!(egress[0].get("to"), None, "DNS anywhere");
        assert_eq!(
            egress[1],
            serde_json::json!({
                "ports": [{"port": 5000, "protocol": "TCP"}],
                "to": [{"namespaceSelector": {"matchLabels": {
                    "kubernetes.io/metadata.name": "openshift-image-registry"
                }}}]
            }),
            "the cluster's image registry, which builds push to"
        );
        assert_eq!(
            egress[2]["to"][0]["ipBlock"]["cidr"], "0.0.0.0/0",
            "by default, TCP 443 anywhere"
        );
        assert_eq!(
            egress[2]["ports"],
            serde_json::json!([{"port": 443, "protocol": "TCP"}])
        );
        let narrowed = render_k8s_manifest(
            &manifest,
            &k8s_profile(
                "[buildit]\nnamespace = \"crucible-builds\"\n\
                 egress = [{ cidr = \"203.0.113.0/24\", except = [\"203.0.113.8/29\"] }]\n",
            ),
        );
        let narrowed: serde_json::Value = serde_norway::Deserializer::from_str(&narrowed)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .find(|d| d["metadata"]["name"] == BUILDER_NETPOL)
            .unwrap();
        assert_eq!(
            narrowed["spec"]["egress"][2]["to"][0]["ipBlock"],
            serde_json::json!({"cidr": "203.0.113.0/24", "except": ["203.0.113.8/29"]})
        );
        assert_eq!(narrowed["spec"]["egress"].as_array().unwrap().len(), 3);
        let netpol = yaml
            .split("\n---\n")
            .find(|d| d.contains("kind: NetworkPolicy"))
            .expect("netpol doc");
        assert!(netpol.contains("port: 8848"), "buildit port: {netpol}");
        // policyTypes still declares Ingress.
        assert!(netpol.contains("- Ingress"), "policyTypes: {netpol}");
        // No Egress lockdown.
        assert!(!netpol.contains("- Egress"), "no egress: {netpol}");
    }

    /// With `[buildit.cache]` and any writers, the loop pod mounts the token Secret, optional since a
    /// cluster without the cache has none; builder pods may reach the cache either way. A run
    /// learns the cache itself from its buildit site, not the pod.
    #[test]
    fn a_cluster_that_gives_loop_pods_an_svid_mounts_the_workload_api() {
        let manifest = k8s_manifest();
        let pod = |profile: &DeployProfile| -> serde_json::Value {
            let yaml = render_k8s_manifest(&manifest, profile);
            serde_norway::Deserializer::from_str(&yaml)
                .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
                .find(|d| d["kind"] == "Pod")
                .unwrap()
        };
        let named = |items: &serde_json::Value, name: &str| -> Option<serde_json::Value> {
            items
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["name"] == name)
                .cloned()
        };
        let socket_env = crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET;

        let mut profile = k8s_profile("");
        let plain = pod(&profile);
        assert!(named(&plain["spec"]["volumes"], "spiffe-workload-api").is_none());
        assert!(named(&plain["spec"]["containers"][0]["env"], socket_env).is_none());

        profile.cluster.loop_svid = true;
        let with = pod(&profile);
        assert_eq!(
            named(&with["spec"]["volumes"], "spiffe-workload-api").unwrap()["csi"],
            serde_json::json!({"driver": "csi.spiffe.io", "readOnly": true})
        );
        let container = &with["spec"]["containers"][0];
        let mount = named(&container["volumeMounts"], "spiffe-workload-api").unwrap();
        assert_eq!(mount["mountPath"], "/spiffe-workload-api");
        assert_eq!(mount["readOnly"], true);
        assert_eq!(
            named(&container["env"], socket_env).unwrap()["value"],
            "/spiffe-workload-api/spire-agent.sock"
        );

        profile.cluster.sandbox_spiffe_socket = Some("/run/spire/agent.sock".into());
        let moved = pod(&profile);
        let container = &moved["spec"]["containers"][0];
        assert_eq!(
            named(&container["volumeMounts"], "spiffe-workload-api").unwrap()["mountPath"],
            "/run/spire"
        );
        assert_eq!(
            named(&container["env"], socket_env).unwrap()["value"],
            "/run/spire/agent.sock"
        );
    }

    #[test]
    fn loop_svid_clusters_and_tunnel_trust_domains_apply_only_to_matching_clusters() {
        let manifest = k8s_manifest();
        let profile = k8s_profile(
            "[kueue]\nclusters = [\"pirate\", \"pirate2\"]\nworkload_namespaces = [\"crucible-kueue-e2e\"]\ntunnel_trust_domains = { pirate = \"pirate.crucible\" }\n",
        );
        let mut profile = profile;
        profile.cluster.loop_svid_clusters = vec!["pirate".into()];

        let render_for = |cluster: &str| -> serde_json::Value {
            let dir = std::path::Path::new("/opt/crucible/domains/alpha");
            let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
            let opts = RenderOpts {
                cluster: Some(cluster.into()),
                ..RenderOpts::default()
            };
            let yaml = render(input, dir, "crucible.toml", &profile, &opts).expect("render");
            let docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&yaml)
                .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
                .collect();
            docs.into_iter().find(|d| d["kind"] == "Pod").unwrap()
        };
        let named = |arr: &serde_json::Value, name: &str| -> Option<serde_json::Value> {
            arr.as_array()
                .and_then(|items| items.iter().find(|i| i["name"] == name).cloned())
        };
        let socket_env = crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET;
        let td_env = crate::openshell::kueue_tunnel::ENV_TUNNEL_TRUST_DOMAIN;

        let pirate = render_for("pirate");
        assert!(named(&pirate["spec"]["volumes"], "spiffe-workload-api").is_some());
        assert_eq!(
            named(&pirate["spec"]["containers"][0]["env"], socket_env).unwrap()["value"],
            "/spiffe-workload-api/spire-agent.sock"
        );
        assert_eq!(
            named(&pirate["spec"]["containers"][0]["env"], td_env).unwrap()["value"],
            "pirate.crucible"
        );

        let pirate2 = render_for("pirate2");
        assert!(named(&pirate2["spec"]["volumes"], "spiffe-workload-api").is_none());
        assert!(named(&pirate2["spec"]["containers"][0]["env"], socket_env).is_none());
        assert!(named(&pirate2["spec"]["containers"][0]["env"], td_env).is_none());
    }

    #[test]
    fn the_shared_buildit_cache_s_token_and_port_reach_the_loop_and_builder_pods() {
        let manifest = k8s_manifest();
        let docs = |extra: &str| -> Vec<serde_json::Value> {
            let profile = k8s_profile(&format!(
                "[buildit]\nnamespace = \"crucible-builds\"\n{extra}"
            ));
            let yaml = render_k8s_manifest(&manifest, &profile);
            serde_norway::Deserializer::from_str(&yaml)
                .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
                .collect()
        };
        let pod = |docs: &[serde_json::Value]| -> serde_json::Value {
            docs.iter().find(|d| d["kind"] == "Pod").unwrap().clone()
        };
        let mounted = |docs: &[serde_json::Value]| -> bool {
            let pod = pod(docs);
            let mounts = pod["spec"]["containers"][0]["volumeMounts"]
                .as_array()
                .unwrap();
            let volumes = pod["spec"]["volumes"].as_array().unwrap();
            let mount = mounts.iter().find(|m| m["name"] == "buildit-cache-token");
            let volume = volumes.iter().find(|v| v["name"] == "buildit-cache-token");
            if let (Some(m), Some(v)) = (mount, volume) {
                assert_eq!(m["mountPath"], "/etc/buildit-cache");
                assert_eq!(m["readOnly"], true);
                assert_eq!(
                    v["secret"],
                    serde_json::json!({
                        "secretName": "buildit-cache-token",
                        "items": [{"key": "token", "path": "token"}],
                        "optional": true
                    })
                );
            }
            assert_eq!(mount.is_some(), volume.is_some());
            mount.is_some()
        };
        let no_cache_env = |docs: &[serde_json::Value]| {
            let env = pod(docs)["spec"]["containers"][0]["env"].clone();
            let names: Vec<&str> = env
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["name"].as_str())
                .collect();
            assert!(
                !names.iter().any(|n| n.starts_with("MCP_CACHE")),
                "{names:?}"
            );
        };
        let builder_egress = |docs: &[serde_json::Value]| -> Vec<serde_json::Value> {
            let netpol = docs
                .iter()
                .find(|d| d["metadata"]["name"] == BUILDER_NETPOL && d["kind"] == "NetworkPolicy")
                .unwrap();
            netpol["spec"]["egress"].as_array().unwrap().clone()
        };
        let none = docs("");
        let unshared = builder_egress(&none);

        let writes = docs("[buildit.cache]\ntoken_secret = \"buildit-cache-token\"\n");
        assert!(mounted(&writes));
        no_cache_env(&writes);
        let egress = builder_egress(&writes);
        assert_eq!(egress[..unshared.len()], unshared[..]);
        assert_eq!(egress.len(), unshared.len() + 1);
        assert_eq!(
            egress[unshared.len()],
            serde_json::json!({
                "ports": [{"port": 8850, "protocol": "TCP"}],
                "to": [{
                    "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "autoresearch"}},
                    "podSelector": {"matchLabels": {"app.kubernetes.io/name": "buildit-cache"}}
                }]
            })
        );

        let reads =
            docs("[buildit.cache]\ntoken_secret = \"buildit-cache-token\"\nwriters = \"none\"\n");
        assert!(
            mounted(&reads),
            "buildit uploads contexts and archives results even when builds only read"
        );
        assert_eq!(
            builder_egress(&reads),
            egress,
            "readers reach the cache too"
        );

        assert!(!mounted(&none));
        no_cache_env(&none);
        assert!(!unshared.iter().any(|r| r["ports"][0]["port"] == 8850));
    }

    /// With `[buildit] image`, an init container copies that image's `buildit` into an emptyDir the
    /// loop container mounts read-only and puts first on its PATH; without it, none of that.
    #[test]
    fn a_pinned_buildit_image_puts_its_binary_first_on_the_loop_container_s_path() {
        let manifest = k8s_manifest();
        let pod = |extra: &str| -> serde_json::Value {
            let profile = k8s_profile(&format!(
                "[buildit]\nnamespace = \"crucible-builds\"\n{extra}"
            ));
            serde_norway::Deserializer::from_str(&render_k8s_manifest(&manifest, &profile))
                .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
                .find(|d| d["kind"] == "Pod")
                .unwrap()
        };
        let named = |list: &serde_json::Value, name: &str| -> Option<serde_json::Value> {
            list.as_array()?.iter().find(|i| i["name"] == name).cloned()
        };

        let spec = pod("image = \"ghcr.io/example/crucible-buildit@sha256:abc\"\n")["spec"].clone();
        let init = named(&spec["initContainers"], "buildit-bin").expect("the buildit-bin init");
        assert_eq!(init["image"], "ghcr.io/example/crucible-buildit@sha256:abc");
        assert_eq!(init["imagePullPolicy"], "IfNotPresent");
        let floating = pod("image = \"ghcr.io/example/crucible-buildit:stable\"\n")["spec"].clone();
        let init_by_tag = named(&floating["initContainers"], "buildit-bin").unwrap();
        assert_eq!(
            init_by_tag["image"],
            "ghcr.io/example/crucible-buildit:stable"
        );
        assert_eq!(
            init_by_tag["imagePullPolicy"], "Always",
            "a moved tag reaches a node that holds the old image"
        );
        assert_eq!(
            init["command"],
            serde_json::json!([
                "cp",
                "/usr/local/bin/buildit",
                "/opt/crucible/buildit/bin/buildit"
            ])
        );
        assert_eq!(
            init["volumeMounts"],
            serde_json::json!([{"name": "buildit-bin", "mountPath": "/opt/crucible/buildit/bin"}])
        );
        assert_eq!(
            named(&spec["volumes"], "buildit-bin").expect("the volume")["emptyDir"],
            serde_json::json!({})
        );
        let main = &spec["containers"][0];
        let mount = named(&main["volumeMounts"], "buildit-bin").expect("the loop mount");
        assert_eq!(mount["mountPath"], BUILDIT_BIN_DIR);
        assert_eq!(mount["readOnly"], true);
        let script = main["args"][0].as_str().unwrap().to_string();

        let spec = pod("")["spec"].clone();
        assert!(named(&spec["initContainers"], "buildit-bin").is_none());
        assert!(named(&spec["volumes"], "buildit-bin").is_none());
        assert!(named(&spec["containers"][0]["volumeMounts"], "buildit-bin").is_none());
        let unpinned = spec["containers"][0]["args"][0].as_str().unwrap();
        assert_eq!(
            script,
            format!("export PATH=\"/opt/crucible/buildit/bin:$PATH\"\n{unpinned}")
        );
        assert!(!unpinned.contains(BUILDIT_BIN_DIR));
    }

    /// With `[buildit]`, the builder namespace gets the admission policy buildit ships, bound to
    /// that namespace alone; without it, no policy.
    #[test]
    fn builder_pods_are_admitted_by_buildits_policy_in_its_namespace_only() {
        let manifest = k8s_manifest();
        let yaml = render_k8s_manifest(
            &manifest,
            &k8s_profile("[buildit]\nnamespace = \"crucible-builds\"\n"),
        );
        let docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&yaml)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .collect();
        let kind = |k: &str| {
            docs.iter()
                .find(|d| d["kind"] == k)
                .unwrap_or_else(|| panic!("no {k}: {yaml}"))
        };
        let policy = kind("ValidatingAdmissionPolicy");
        let shipped: serde_json::Value = serde_norway::from_str(BUILDER_ADMISSION_POLICY).unwrap();
        assert_eq!(
            policy["metadata"]["name"],
            "crucible-builds-buildit-builders"
        );
        assert_eq!(
            policy["spec"], shipped["spec"],
            "buildit's policy, unchanged"
        );
        assert_eq!(policy["spec"]["failurePolicy"], "Fail");
        let binding = kind("ValidatingAdmissionPolicyBinding");
        assert_eq!(
            binding["metadata"]["name"],
            "crucible-builds-buildit-builders"
        );
        assert_eq!(
            binding["spec"],
            serde_json::json!({
                "policyName": "crucible-builds-buildit-builders",
                "validationActions": ["Deny"],
                "matchResources": {"namespaceSelector": {"matchLabels": {
                    "kubernetes.io/metadata.name": "crucible-builds"}}},
            })
        );
        assert!(
            !render_k8s_manifest(&manifest, &k8s_profile("")).contains("ValidatingAdmissionPolicy"),
            "no policy without [buildit]"
        );
        let quota = kind("ResourceQuota");
        assert_eq!(quota["metadata"]["namespace"], "crucible-builds");
        assert_eq!(
            quota["spec"]["hard"],
            serde_json::json!({"pods": "16", "requests.amd.com/gpu": "0", "requests.nvidia.com/gpu": "0"}),
            "a few pods and no GPUs by default"
        );
        let sized = render_k8s_manifest(
            &manifest,
            &k8s_profile(
                "[buildit]\nnamespace = \"crucible-builds\"\n\
                 quota = { pods = \"4\" }\n",
            ),
        );
        let sized: serde_json::Value = serde_norway::Deserializer::from_str(&sized)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .find(|d| d["kind"] == "ResourceQuota")
            .unwrap();
        assert_eq!(sized["spec"]["hard"], serde_json::json!({"pods": "4"}));
    }

    /// Under podman the render is byte-identical to before: no `--compute-driver` flag, no
    /// downward-API pod IP env, no sandbox RBAC, and the netpol is pure deny-all with no
    /// ingress rules.
    /// The sandbox-read role ALONE projects the sts-audience token and the gateway env, a
    /// profile can grant sandbox S3 reads without publish-on-keep.
    #[test]
    fn sandbox_role_alone_projects_token_and_gateway_env() {
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            aws_sandbox_role_arn = "arn:aws:iam::1:role/sandbox-ro"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");
        let yaml = render_loop_pod(&profile);
        assert!(yaml.contains("name: CRUCIBLE_AWS_SANDBOX_ROLE_ARN"));
        assert!(yaml.contains("value: arn:aws:iam::1:role/sandbox-ro"));
        assert!(
            !yaml.contains("CRUCIBLE_AWS_SANDBOX_TOKEN_FILE"),
            "the gateway reads the token from its own AWS_WEB_IDENTITY_TOKEN_FILE"
        );
        assert!(yaml.contains("mountPath: /var/run/secrets/aws"), "{yaml}");
        assert!(
            yaml.contains("audience: sts.amazonaws.com"),
            "sts token projected without aws_role_arn: {yaml}"
        );
        assert!(
            !yaml.contains("name: AWS_ROLE_ARN"),
            "publisher role env absent when only the sandbox role is set"
        );
    }

    #[test]
    fn podman_render_unchanged_by_kubernetes_code() {
        let profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
        )
        .expect("profile parses");
        let yaml = render_loop_pod(&profile);
        let docs: Vec<&str> = yaml.split("\n---\n").collect();

        // Nested rootless podman still needs the privileged outer pod.
        assert!(yaml.contains("privileged: true"));
        // Still 3 docs (pod + rbac + netpol), no sandbox RBAC.
        assert_eq!(docs.len(), 3, "podman is still 3 docs: {yaml}");
        // No --compute-driver flag in the wrapper (podman is default).
        assert!(
            !yaml.contains("--compute-driver"),
            "no compute-driver flag under podman: {yaml}"
        );
        // No downward-API pod IP env.
        assert!(
            !yaml.contains("CRUCIBLE_POD_IP"),
            "no pod IP env under podman"
        );
        // No sandbox driver config env.
        assert!(
            !yaml.contains("CRUCIBLE_SANDBOX_NAMESPACE"),
            "no sandbox namespace env under podman"
        );
        // The netpol is pure deny-all: no ingress rules.
        assert!(
            !docs[2].contains("ingress:"),
            "no ingress rules under podman: {}",
            docs[2]
        );
        // No sandbox RBAC objects.
        assert!(
            !yaml.contains("kind: ClusterRoleBinding"),
            "no ClusterRoleBinding under podman"
        );
        assert!(
            !yaml.contains("agents.x-k8s.io"),
            "no sandbox CRD apiGroup under podman"
        );
    }

    /// The emitted `[openshell.drivers.kubernetes]` table round-trips as TOML and only carries
    /// field names accepted by the real `KubernetesComputeConfig` (which uses
    /// `deny_unknown_fields`).
    #[test]
    fn kubernetes_driver_config_round_trips_as_valid_toml() {
        use crate::openshell::gateway::{
            DriverImages, KubernetesDriverConfig, UPSTREAM_KUBERNETES_COMPUTE_CONFIG_FIELDS,
        };

        let mut cfg = KubernetesDriverConfig::new(&DriverImages {
            supervisor: Some("registry.example.com/supervisor:latest".to_string()),
            sandbox_runtime: Some("registry.example.com/sandbox:latest".to_string()),
        });
        cfg.namespace = Some("autoresearch".to_string());
        cfg.service_account_name = Some("autoresearch-publisher".to_string());
        cfg.default_image = Some("registry.example.com/alpha-sandbox:latest".to_string());
        cfg.image_pull_secrets = vec!["quay-pull".to_string()];
        cfg.host_gateway_ip = Some(std::net::IpAddr::from([10, 0, 0, 1]));

        let toml_str = toml::to_string(&cfg).expect("serialize to TOML");
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str(&toml_str).expect("re-parse as TOML table");

        for key in table.keys() {
            assert!(
                UPSTREAM_KUBERNETES_COMPUTE_CONFIG_FIELDS.contains(&key.as_str()),
                "emitted field `{key}` is not in KubernetesComputeConfig (deny_unknown_fields \
                 would reject it)"
            );
        }

        assert_eq!(table["allow_driver_config"].as_bool(), Some(true));
        assert_eq!(
            table["sandbox_runtime_image"].as_str(),
            Some("registry.example.com/sandbox:latest")
        );
        assert_eq!(table["namespace"].as_str(), Some("autoresearch"));
        assert_eq!(table["host_gateway_ip"].as_str(), Some("10.0.0.1"));
    }

    /// `sandbox_driver = "kubernetes"` parses in a profile, default is still podman.
    #[test]
    fn profile_sandbox_driver_parses() {
        let podman_profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "sa"
            supervisor_image = "img"
            [image]
            loop = "loop"
            pull_secret = "pull"
        "#,
        )
        .expect("podman profile");
        assert_eq!(
            podman_profile.cluster.sandbox_driver(),
            ComputeDriver::Podman,
            "default is podman"
        );

        let k8s_profile: DeployProfile = toml::from_str(
            r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "sa"
            supervisor_image = "img"
            sandbox_driver = "kubernetes"
            [image]
            loop = "loop"
            pull_secret = "pull"
        "#,
        )
        .expect("k8s profile");
        assert_eq!(
            k8s_profile.cluster.sandbox_driver(),
            ComputeDriver::Kubernetes,
        );
    }

    /// The `imagePullSecrets` flows into the sandbox driver config env when the profile names
    /// a pull_authfile secret. Smoke-tests the image-pull path end to end.
    #[test]
    fn kubernetes_image_pull_secrets_reaches_driver_config() {
        let profile = k8s_profile("");
        let yaml = render_k8s(&profile);
        // The pull secret name reaches the sandbox config env.
        assert!(
            yaml.contains("name: CRUCIBLE_SANDBOX_IMAGE_PULL_SECRETS"),
            "image pull secrets env projected"
        );
        assert!(
            yaml.contains("value: quay-pull"),
            "the pull secret name is the value: {yaml}"
        );
    }

    /// `imagePullSecrets` must name a `kubernetes.io/dockerconfigjson` secret. `[secrets].pull_authfile`
    /// is an Opaque `auth.json` for the nested podman; handing it to the kubelet is an ImagePullBackOff.
    /// A real profile sets BOTH keys to different names, which is why the fixture does too.
    #[test]
    fn kubernetes_pull_secret_is_the_dockerconfigjson_not_the_authfile() {
        let profile = k8s_profile("");
        assert_eq!(
            profile.secrets.pull_authfile.as_deref(),
            Some("quay-authfile")
        );
        let yaml = render_k8s(&profile);
        let env_line = yaml
            .lines()
            .skip_while(|l| !l.contains("name: CRUCIBLE_SANDBOX_IMAGE_PULL_SECRETS"))
            .nth(1)
            .unwrap_or_default()
            .to_string();
        assert!(
            env_line.contains("quay-pull"),
            "sandbox imagePullSecrets must be the dockerconfigjson secret, got: {env_line}"
        );
        assert!(
            !env_line.contains("quay-authfile"),
            "the Opaque authfile must never be used as an imagePullSecret: {env_line}"
        );
    }

    /// The netpol's broker port comes from `[agent.broker].bind`, not a second constant. A domain that
    /// moves its broker must not silently lose the ingress rule that lets the sandbox reach it.
    #[test]
    fn kubernetes_netpol_broker_port_follows_the_manifest_bind() {
        assert_eq!(broker_ingress_port("0.0.0.0:8849"), 8849);
        assert_eq!(broker_ingress_port("0.0.0.0:9999"), 9999);
        // A bind the engine cannot parse falls back to the default, never to 0 (which would render a
        // policy that drops every broker call).
        assert_eq!(broker_ingress_port("garbage"), 8849);
    }

    /// A judge-free playbook pack, the shape the packs in `examples/` actually take: no `[deploy]`
    /// block (a playbook builds and deploys nothing) and no `[judge]`. `[workflow] type` is here
    /// only to keep the fixture honest, the renderer is told the mode by `RenderOpts::playbook`.
    fn playbook_manifest() -> Manifest {
        toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "draft the roundup"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [workflow]
            type = "playbook"
            file = "workflow.star"
        "#,
        )
        .expect("playbook manifest parses")
    }

    /// The other shape the controller admits in Pod mode: a `command`-backend pack, which declares
    /// no sandbox image because no task runs sandboxed.
    fn sandboxless_playbook_manifest() -> Manifest {
        toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "./role.sh"
            goal = "draft the roundup"
            [workflow]
            type = "playbook"
            file = "workflow.star"
        "#,
        )
        .expect("playbook manifest parses")
    }

    fn playbook_launch() -> PlaybookLaunch {
        PlaybookLaunch {
            max_time: "30m".parse().expect("30m is a duration"),
            max_cost: 4.5,
            params: BTreeMap::from([
                ("topic".to_string(), "attention sinks".to_string()),
                ("depth".to_string(), "--deep".to_string()),
            ]),
            rerun: None,
            variant: None,
            interactive_mux: None,
        }
    }

    #[test]
    fn interactive_playbook_emits_mux_flags_and_non_interactive_omits_them() {
        let plain = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(!plain.contains("--interactive"), "{plain}");

        let forced_rex = render_playbook(
            &k8s_profile(""),
            PlaybookLaunch {
                interactive_mux: Some(InteractiveMux::Rex { port: 7297 }),
                ..playbook_launch()
            },
        );
        assert!(
            forced_rex.contains("--interactive --mux rex --rex-port 7297"),
            "{forced_rex}"
        );

        let forced_tmux = render_playbook(
            &k8s_profile(""),
            PlaybookLaunch {
                interactive_mux: Some(InteractiveMux::Tmux),
                ..playbook_launch()
            },
        );
        assert!(
            forced_tmux.contains("--interactive --mux tmux"),
            "{forced_tmux}"
        );
        assert!(!forced_tmux.contains("--rex-port"), "{forced_tmux}");

        let manifest = playbook_manifest();
        let mut input = RenderInput::from_playbook_manifest(&manifest, "alpha");
        input.interactive_playbook = true;
        let auto = render(
            input,
            Path::new("/tmp/alpha"),
            "crucible.toml",
            &k8s_profile(""),
            &RenderOpts {
                playbook: Some(playbook_launch()),
                ..RenderOpts::default()
            },
        )
        .expect("interactive playbook renders");
        assert!(auto.contains("--interactive --mux tmux"), "{auto}");
    }

    fn render_playbook(profile: &DeployProfile, playbook: PlaybookLaunch) -> String {
        render_playbook_manifest(&playbook_manifest(), profile, playbook)
    }

    fn render_playbook_manifest(
        manifest: &Manifest,
        profile: &DeployProfile,
        playbook: PlaybookLaunch,
    ) -> String {
        let input = RenderInput::from_playbook_manifest(manifest, "alpha");
        render(
            input,
            std::path::Path::new("/opt/crucible/domains/alpha"),
            "crucible.toml",
            profile,
            &RenderOpts {
                iterations: 1,
                max_cost: 0.0,
                digests: None,
                pr_repo: None,
                pack: None,
                clusters_file: None,
                harness: None,
                model: None,
                playbook: Some(playbook),
                platform: None,
                cluster: None,
            },
        )
        .expect("render")
    }

    /// The compute driver is a substrate fact the pod cannot infer. Without it the plan runner
    /// takes clap's podman default, hunts for a socket no work pod has, and the first agent task
    /// dies on transport retries.
    #[test]
    fn playbook_wrapper_passes_the_compute_driver() {
        let yaml = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(
            yaml.contains("crucible plan run --manifest")
                && yaml.contains("--compute-driver=kubernetes"),
            "a kubernetes render must tell the plan runner which driver to use: {yaml}"
        );
    }

    /// A run-level harness/model reaches the playbook wrapper the same way it reaches the loop's:
    /// as `plan run` flags, ahead of the params so a param value can never read as one.
    #[test]
    fn playbook_wrapper_emits_harness_and_model_flags_when_set() {
        let manifest = playbook_manifest();
        let render_with = |harness: Option<crate::knobs::Harness>, model: Option<&str>| {
            let input = RenderInput::from_playbook_manifest(&manifest, "alpha");
            render(
                input,
                std::path::Path::new("/opt/crucible/domains/alpha"),
                "crucible.toml",
                &k8s_profile(""),
                &RenderOpts {
                    iterations: 1,
                    max_cost: 0.0,
                    digests: None,
                    pr_repo: None,
                    pack: None,
                    clusters_file: None,
                    harness,
                    model: model.map(str::to_string),
                    playbook: Some(playbook_launch()),
                    platform: None,
                    cluster: None,
                },
            )
            .expect("render")
        };
        let set = render_with(Some(crate::knobs::Harness::Codex), Some("gpt-5.6-luna"));
        assert!(
            set.contains(
                "--compute-driver=kubernetes --harness=codex --model=gpt-5.6-luna --param"
            ),
            "{set}"
        );
        let unset = render_with(None, None);
        assert!(!unset.contains("--harness"), "no harness, no flag: {unset}");
        assert!(!unset.contains("--model"), "no model, no flag: {unset}");
    }

    /// The whole point: a playbook pod runs the plan runner, not the agent loop. Every loop-only
    /// flag `plan run` would reject as an unexpected argument is absent.
    #[test]
    fn playbook_render_runs_plan_run_not_the_loop() {
        let yaml = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(
            yaml.contains(r#"crucible plan run --manifest "$D/crucible.toml""#),
            "{yaml}"
        );
        for loop_only in [
            "--ui=stream",
            "--agent-backend",
            "--iterations",
            "--control-port",
        ] {
            assert!(
                !yaml.contains(loop_only),
                "{loop_only} in a playbook: {yaml}"
            );
        }
    }

    /// The ceilings ride as `plan run` spells them: space-separated, the duration canonicalized to
    /// seconds by the CLI's own parse.
    #[test]
    fn playbook_wrapper_carries_the_ceilings() {
        let yaml = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(yaml.contains("--max-cost 4.5"), "{yaml}");
        assert!(yaml.contains("--max-time 1800s"), "{yaml}");
    }

    /// Params are operator text landing in a `/bin/sh -c` string: single-quoted, glued before
    /// quoting so a `-`-leading value cannot read as a flag, and emitted in map order.
    #[test]
    fn playbook_params_are_single_quoted_in_deterministic_order() {
        let yaml = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(
            yaml.contains("--param 'depth=--deep' --param 'topic=attention sinks'"),
            "{yaml}"
        );

        let hostile = PlaybookLaunch {
            params: BTreeMap::from([("name".to_string(), "it's".to_string())]),
            ..playbook_launch()
        };
        let yaml = render_playbook(&k8s_profile(""), hostile);
        assert!(yaml.contains(r#"--param 'name=it'\''s'"#), "{yaml}");
    }

    /// A profile that would make a loop render emit every optional flag must still render a
    /// playbook command carrying none of them.
    #[test]
    fn playbook_render_omits_every_loop_only_flag() {
        let profile = k8s_profile(r#"results_bucket = "s3://crucible-results""#);
        let yaml = render_playbook(&profile, playbook_launch());
        for loop_only in ["--results-bucket", "--pr-repo", "--harness", "--model"] {
            assert!(
                !yaml.contains(loop_only),
                "{loop_only} in a playbook: {yaml}"
            );
        }
    }

    /// The ingest contract: a playbook pod publishes its session at the same path a loop pod does,
    /// under the same two paths (an upload when the profile names a controller, the delimiter
    /// otherwise).
    #[test]
    fn playbook_pod_keeps_the_session_path_and_delimiter() {
        let yaml = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(yaml.contains(r#"cat "$D/state/session.jsonl""#), "{yaml}");
        assert!(
            yaml.contains(crucible_contract::RUN_SESSION_DELIMITER),
            "{yaml}"
        );
        assert!(
            yaml.contains(r#"if [ -z "${CRUCIBLE_CONTROLLER_URL:-}" ] || [ -e "$D/state/session.undelivered" ]; then"#),
            "{yaml}"
        );

        let uploading = k8s_profile(r#"ingest_url = "https://controller.example""#);
        let yaml = render_playbook(&uploading, playbook_launch());
        assert!(
            yaml.contains(r#"if [ -z "${CRUCIBLE_CONTROLLER_URL:-}" ] || [ -e "$D/state/session.undelivered" ]; then"#),
            "the delimiter stays guarded, never unconditional: {yaml}"
        );
        assert!(
            yaml.contains("name: CRUCIBLE_CONTROLLER_URL\n      value: https://controller.example"),
            "{yaml}"
        );
    }

    fn rerun_launch() -> PlaybookLaunch {
        PlaybookLaunch {
            rerun: Some(RerunLaunch {
                parent: "acme_x_7-1700000000".to_string(),
                from: vec!["triage".to_string(), "it's".to_string()],
            }),
            ..playbook_launch()
        }
    }

    /// A rerun pod fetches its parent's evidence from the controller it was given, by the parent's
    /// run id, and dispatches the named tasks again.
    #[test]
    fn a_rerun_pod_names_its_parent_on_the_controller() {
        let profile = k8s_profile(r#"ingest_url = "https://controller.example""#);
        let yaml = render_playbook(&profile, rerun_launch());
        assert!(
            yaml.contains(
                r#"--rerun-of "${CRUCIBLE_CONTROLLER_URL}/api/evidence/runs/acme_x_7-1700000000" --from 'triage' --from 'it'\''s'"#
            ),
            "{yaml}"
        );
        assert!(
            !yaml.contains("--resume"),
            "a one-shot pod never resumes: {yaml}"
        );
    }

    /// A run id is escaped as one URL path segment.
    #[test]
    fn a_rerun_parent_id_is_one_path_segment() {
        let profile = k8s_profile(r#"ingest_url = "https://controller.example""#);
        let launch = PlaybookLaunch {
            rerun: Some(RerunLaunch {
                parent: "a/b c?d".to_string(),
                from: vec!["t".to_string()],
            }),
            ..playbook_launch()
        };
        let yaml = render_playbook(&profile, launch);
        assert!(
            yaml.contains("/api/evidence/runs/a%2Fb%20c%3Fd\""),
            "{yaml}"
        );
    }

    /// With persistent state, a restarted rerun pod resumes the rerun its claim holds rather than
    /// seeding it from the parent again.
    #[test]
    fn a_restarted_rerun_pod_resumes() {
        let profile = k8s_profile(
            r#"ingest_url = "https://controller.example"
            state_pvc = "deepgemm-state""#,
        );
        let yaml = render_playbook(&profile, rerun_launch());
        assert!(
            yaml.contains(
                r#"if [ -s "$D/state/session.jsonl" ]; then set -- --resume; else set -- --rerun-of "${CRUCIBLE_CONTROLLER_URL}/api/evidence/runs/acme_x_7-1700000000" --from 'triage' --from 'it'\''s'; fi"#
            ),
            "{yaml}"
        );
        assert!(
            yaml.contains(r#"--param 'topic=attention sinks' "$@""#),
            "{yaml}"
        );
    }

    /// Without a controller to fetch from, a rerun cannot render.
    #[test]
    fn a_rerun_needs_a_controller_url() {
        let manifest = playbook_manifest();
        let input = RenderInput::from_playbook_manifest(&manifest, "alpha");
        let err = render(
            input,
            std::path::Path::new("/opt/crucible/domains/alpha"),
            "crucible.toml",
            &k8s_profile(""),
            &RenderOpts {
                playbook: Some(rerun_launch()),
                ..RenderOpts::default()
            },
        )
        .expect_err("a rerun with no controller url");
        assert!(err.to_string().contains("[cluster].ingest_url"), "{err:#}");
    }

    /// With persistent state a playbook pod survives a crash the way a loop pod does: the kubelet
    /// restarts it and the wrapper resumes the run the claim holds. Without it the pod stays
    /// one-shot, since a restart would find nothing to resume.
    #[test]
    fn a_playbook_pod_with_persistent_state_restarts_and_resumes() {
        let profile = k8s_profile(r#"state_pvc = "deepgemm-state""#);
        let yaml = render_playbook(&profile, playbook_launch());
        assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");
        assert!(yaml.contains("claimName: deepgemm-state"), "{yaml}");
        assert!(yaml.contains("subPath: state/alpha"), "{yaml}");
        assert!(
            yaml.contains(r#" $([ -s "$D/state/session.jsonl" ] && echo --resume)"#),
            "{yaml}"
        );

        let templated = k8s_profile(
            r#"[cluster.state_pvc]
            storage_class = "shared-vast"
            size = "2Gi"
            "#,
        );
        let yaml = render_playbook(&templated, playbook_launch());
        assert!(yaml.contains("kind: PersistentVolumeClaim"), "{yaml}");
        assert!(yaml.contains("claimName: alpha-state"), "{yaml}");

        let yaml = render_playbook(&k8s_profile(""), playbook_launch());
        assert!(yaml.contains("restartPolicy: Never"), "{yaml}");
        assert!(!yaml.contains("--resume"), "{yaml}");
        assert!(!yaml.contains("run-state"), "{yaml}");
    }

    /// The two shapes a playbook pack actually takes must render: no `[deploy]` block, and (for a
    /// non-sandboxed backend) no `[agent].sandbox_image`. Both are loop-deployment concepts.
    #[test]
    fn playbook_renders_without_a_deploy_block_or_a_sandbox_image() {
        let profile = k8s_profile("");
        for manifest in [playbook_manifest(), sandboxless_playbook_manifest()] {
            assert!(manifest.deploy.is_none());
            let yaml = render_playbook_manifest(&manifest, &profile, playbook_launch());
            assert!(yaml.contains("crucible plan run --manifest"), "{yaml}");
        }

        let sandboxless = sandboxless_playbook_manifest();
        assert!(
            RenderInput::from_manifest(&sandboxless, "alpha").is_err(),
            "the loop path still needs [deploy]"
        );
    }

    /// `CRUCIBLE_SANDBOX_DEFAULT_IMAGE` is what the in-pod gateway resolves an openshell task's
    /// sandbox from: emitted when the pack declares one, absent (never empty) when it does not.
    #[test]
    fn playbook_projects_the_sandbox_env_only_when_the_pack_declares_an_image() {
        let profile = k8s_profile("");
        let with = render_playbook_manifest(&playbook_manifest(), &profile, playbook_launch());
        assert!(with.contains("CRUCIBLE_SANDBOX_DEFAULT_IMAGE"), "{with}");
        let without = render_playbook_manifest(
            &sandboxless_playbook_manifest(),
            &profile,
            playbook_launch(),
        );
        assert!(
            !without.contains("CRUCIBLE_SANDBOX_DEFAULT_IMAGE"),
            "{without}"
        );
    }

    /// Delivery (`--pack`) and command (`--playbook`) are orthogonal, and the controller sends both.
    #[test]
    fn playbook_composes_with_pack_delivery() {
        let (_, profile) = pack_manifest_and_profile();
        let tmp = Scratch::new("playbook-pack");
        let dir = tmp.path().join("alpha");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);

        let manifest = playbook_manifest();
        let input = RenderInput::from_playbook_manifest(&manifest, "alpha");
        let yaml = render(
            input,
            &dir,
            "crucible.toml",
            &profile,
            &RenderOpts {
                iterations: 1,
                max_cost: 0.0,
                digests: None,
                pr_repo: None,
                pack: Some(PackDelivery {
                    configmap_name: "alpha-pack".to_string(),
                    run_name: "alpha".to_string(),
                    inputs: Default::default(),
                }),
                clusters_file: None,
                harness: None,
                model: None,
                playbook: Some(playbook_launch()),
                platform: None,
                cluster: None,
            },
        )
        .expect("render");

        assert!(yaml.contains("kind: ConfigMap"), "{yaml}");
        assert!(yaml.contains("pack-stage"), "{yaml}");
        assert!(yaml.contains(PACK_WORKDIR_VOLUME), "{yaml}");
        assert!(yaml.contains("crucible plan run --manifest"), "{yaml}");
    }

    fn delivered(
        profile: &DeployProfile,
        manifest: &Manifest,
        playbook: Option<PlaybookLaunch>,
    ) -> String {
        let tmp = Scratch::new("delivered");
        let dir = tmp.path().join("pack");
        std::fs::create_dir_all(&dir).expect("mkdir pack");
        write_pack_dir(&dir);
        let input = match playbook {
            Some(_) => RenderInput::from_playbook_manifest(manifest, "pack"),
            None => RenderInput::from_manifest(manifest, "pack").expect("loop input"),
        };
        render(
            input,
            &dir,
            "crucible.toml",
            profile,
            &RenderOpts {
                pack: Some(PackDelivery {
                    configmap_name: "crucible-run-7-pack".to_string(),
                    run_name: "crucible-run-7".to_string(),
                    inputs: Default::default(),
                }),
                playbook,
                ..RenderOpts::default()
            },
        )
        .expect("render")
    }

    /// A delivered pack's state lives on the pod's emptyDir, which a container restart keeps, so a
    /// delivered playbook resumes with no claim. A loop does not: its exit code reports what the
    /// run achieved, and a restart would repeat a finished run.
    #[test]
    fn a_delivered_playbook_restarts_and_resumes_without_a_claim() {
        let (loop_manifest, profile) = pack_manifest_and_profile();
        let yaml = delivered(&profile, &playbook_manifest(), Some(playbook_launch()));
        assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");
        assert!(
            yaml.contains(r#" $([ -s "$D/state/session.jsonl" ] && echo --resume)"#),
            "{yaml}"
        );
        assert!(!yaml.contains("claimName"), "{yaml}");

        let yaml = delivered(&profile, &loop_manifest, None);
        assert!(yaml.contains("restartPolicy: Never"), "{yaml}");
        assert!(!yaml.contains("--resume"), "{yaml}");
    }

    fn wrapper_of(yaml: &str) -> String {
        use serde::Deserialize;
        serde_norway::Deserializer::from_str(yaml)
            .map(|doc| serde_norway::Value::deserialize(doc).expect("yaml doc"))
            .find(|doc| doc.get("kind").and_then(|k| k.as_str()) == Some("Pod"))
            .and_then(|pod| {
                pod["spec"]["containers"][0]["args"][0]
                    .as_str()
                    .map(str::to_owned)
            })
            .expect("the pod carries its wrapper")
    }

    /// Each call is one container start of the same pod: the stand-in `crucible` records its
    /// arguments, appends a row to the session log, and exits with `FAKE_RC`.
    struct Starts {
        _tmp: Scratch,
        script: String,
        domain: std::path::PathBuf,
        path: std::ffi::OsString,
    }

    impl Starts {
        fn new(yaml: &str) -> Self {
            Self::with_engine(
                yaml,
                "#!/bin/sh\necho \"$*\" >> \"$FAKE_DIR/calls\"\necho row >> \"$FAKE_DIR/state/session.jsonl\"\nexit \"$FAKE_RC\"\n",
            )
        }

        /// The wrapper with `engine` as its `crucible`.
        fn with_engine(yaml: &str, engine: &str) -> Self {
            let tmp = Scratch::new("wrapper");
            let domain = tmp.path().join("domain");
            let bin = tmp.path().join("bin");
            std::fs::create_dir_all(&domain).expect("mkdir domain");
            std::fs::create_dir_all(&bin).expect("mkdir bin");
            let fake = bin.join("crucible");
            std::fs::write(&fake, engine).expect("fake crucible");
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");

            let wrapper = wrapper_of(yaml);
            let (first, rest) = wrapper.split_once('\n').expect("a D= line");
            assert!(first.starts_with("D="), "{wrapper}");
            let mut path = bin.into_os_string();
            path.push(":");
            path.push(std::env::var_os("PATH").unwrap_or_default());
            Starts {
                script: format!("D={}\n{rest}", domain.display()),
                domain,
                path,
                _tmp: tmp,
            }
        }

        fn start(&self, rc: i32) -> Option<i32> {
            self.run(rc).0
        }

        /// One start's exit code and stdout.
        fn run(&self, rc: i32) -> (Option<i32>, String) {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(&self.script)
                .env("PATH", &self.path)
                .env("FAKE_RC", rc.to_string())
                .env("FAKE_DIR", &self.domain)
                .env("CRUCIBLE_INGEST_URL", "https://ingest.example")
                .output()
                .expect("run the wrapper");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            )
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.domain.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    #[test]
    fn the_playbook_wrapper_resumes_a_crash_and_exits_clean_on_any_verdict() {
        let starts = Starts::new(&render_playbook(
            &k8s_profile(r#"state_pvc = "shared""#),
            playbook_launch(),
        ));
        assert_eq!(starts.start(137), Some(137), "a killed engine restarts");
        assert_eq!(starts.start(101), Some(101), "so does a panic");
        assert_eq!(
            starts.start(i32::from(crate::plan::INVALID_VERDICT_EXIT)),
            Some(0),
            "an invalid verdict is in the log; restarting would repeat it"
        );
        let calls = starts.calls();
        assert!(!calls[0].contains("--resume"), "{calls:?}");
        assert!(calls[1].ends_with("--resume"), "{calls:?}");
        assert!(calls[2].ends_with("--resume"), "{calls:?}");

        let clean = Starts::new(&render_playbook(&k8s_profile(""), playbook_launch()));
        assert_eq!(clean.start(0), Some(0));
        assert_eq!(clean.start(1), Some(1), "an engine error is still an error");
        assert!(
            clean.calls().iter().all(|call| !call.contains("--resume")),
            "a pod that cannot resume never asks to"
        );
    }

    #[test]
    fn the_playbook_wrapper_reports_the_code_of_an_engine_that_settles_at_once() {
        let starts = Starts::with_engine(
            &render_playbook(&k8s_profile(""), playbook_launch()),
            "#!/bin/sh\ntrap 'exit 3' TERM\ntouch \"$FAKE_DIR/started\"\nwhile :; do sleep 0.01; done\n",
        );
        let script = starts.script.replace(
            "kill -TERM \"$engine\" 2>/dev/null'",
            "kill -TERM \"$engine\" 2>/dev/null; sleep 0.5'",
        );
        assert_ne!(script, starts.script);
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("PATH", &starts.path)
            .env("FAKE_DIR", &starts.domain)
            .env("CRUCIBLE_INGEST_URL", "https://ingest.example")
            .spawn()
            .expect("spawn the wrapper");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !starts.domain.join("started").exists() {
            assert!(std::time::Instant::now() < deadline, "no engine");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("pid fits"));
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal the wrapper");
        let out = child.wait_with_output().expect("wait");
        assert_eq!(out.status.code(), Some(0), "a verdict of 3 exits clean");
    }

    #[test]
    fn the_playbook_wrapper_forwards_a_termination_and_waits_for_the_engine() {
        let starts = Starts::with_engine(
            &render_playbook(&k8s_profile(""), playbook_launch()),
            "#!/bin/sh\ntouch \"$FAKE_DIR/started\"\ntrap 'echo stopped > \"$FAKE_DIR/stopped\"; exit 0' TERM\nwhile :; do sleep 0.05; done\n",
        );
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(&starts.script)
            .env("PATH", &starts.path)
            .env("FAKE_RC", "0")
            .env("FAKE_DIR", &starts.domain)
            .env("CRUCIBLE_INGEST_URL", "https://ingest.example")
            .spawn()
            .expect("spawn the wrapper");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !starts.domain.join("started").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the engine never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("pid fits"));
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal the wrapper");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the wrapper did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(status.success(), "{status:?}");
        assert!(
            starts.domain.join("stopped").exists(),
            "the engine never saw the termination"
        );
    }

    #[test]
    fn the_loop_wrapper_ends_a_run_its_log_already_closed() {
        let starts = Starts::new(&render_loop_pod(&k8s_profile(r#"state_pvc = "shared""#)));
        assert_eq!(
            starts.start(i32::from(crate::plan::INVALID_VERDICT_EXIT)),
            Some(0),
            "a setup failure is in the log; restarting would repeat it"
        );
        assert_eq!(
            starts.start(1),
            Some(1),
            "an engine error is still an error"
        );
        assert_eq!(starts.start(137), Some(137), "a killed engine restarts");
    }

    /// The echoed lines of one start's stdout, as `(index, line)`.
    fn echoed(stdout: &str) -> Vec<(u64, String)> {
        stdout
            .lines()
            .filter_map(crucible_contract::parse_session_echo)
            .map(|(seq, line)| (seq, line.to_string()))
            .collect()
    }

    #[test]
    fn the_playbook_wrapper_echoes_session_lines_by_their_index_in_the_file() {
        let long = "x".repeat(crucible_contract::RUN_SESSION_ECHO_MAX + 1);
        let starts = Starts::with_engine(
            &render_playbook(&k8s_profile(""), playbook_launch()),
            &format!(
                "#!/bin/sh\ns=\"$FAKE_DIR/state/session.jsonl\"\n\
                 echo '{{\"n\":1}}' >> \"$s\"\nsleep 1\n\
                 printf '{{\"n\":' >> \"$s\"\nsleep 1\necho '2}}' >> \"$s\"\necho '{long}' >> \"$s\"\necho 'a b  c' >> \"$s\"\n\
                 sleep 1\nexit \"$FAKE_RC\"\n"
            ),
        );
        std::fs::create_dir_all(starts.domain.join("state")).expect("state dir");
        std::fs::write(starts.domain.join("state/session.jsonl"), "stale\n").expect("stale log");

        let (rc, stdout) = starts.run(0);
        assert_eq!(rc, Some(0));
        assert_eq!(
            echoed(&stdout),
            vec![
                (1, r#"{"n":1}"#.to_string()),
                (2, r#"{"n":2}"#.to_string()),
                (4, "a b  c".to_string()),
            ],
            "a start that cannot resume drops the old log, a line written in two pieces is echoed \
             whole, and an over-long line keeps its index without being echoed: {stdout}"
        );
    }

    #[test]
    fn a_resumed_playbook_echoes_the_lines_before_it_under_their_own_indices() {
        let starts = Starts::new(&render_playbook(
            &k8s_profile(r#"state_pvc = "shared""#),
            playbook_launch(),
        ));
        let (_, first) = starts.run(137);
        assert_eq!(echoed(&first), vec![(1, "row".to_string())]);
        let (_, second) = starts.run(0);
        assert_eq!(
            echoed(&second),
            vec![(1, "row".to_string()), (2, "row".to_string())]
        );
    }

    #[test]
    fn the_playbook_wrapper_stops_resuming_after_its_bound() {
        let starts = Starts::new(&render_playbook(
            &k8s_profile(r#"state_pvc = "shared""#),
            playbook_launch(),
        ));
        for n in 1..=MAX_PLAYBOOK_STARTS {
            assert_eq!(starts.start(137), Some(137), "start {n}");
        }
        assert_eq!(
            starts.start(137),
            Some(0),
            "the run is left unfinished for the controller to park"
        );
        assert_eq!(starts.calls().len(), MAX_PLAYBOOK_STARTS as usize);
        assert_eq!(
            std::fs::read_to_string(starts.domain.join("state/starts"))
                .expect("starts")
                .trim(),
            (MAX_PLAYBOOK_STARTS + 1).to_string()
        );
    }
}
