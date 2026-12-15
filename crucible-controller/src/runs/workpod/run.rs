#![allow(clippy::disallowed_macros)]

use crate::client::Db;
use crate::config::ControllerCfg;
#[cfg(feature = "autoresearch")]
use crate::issues::engine;
use crate::playbooks::providers::AgentSelection;
#[cfg(feature = "autoresearch")]
use crate::runs::workpod::spec::{self, TurnSpec as _};
use crate::runs::workpod::*;
use anyhow::{Context, Result, bail};
use crucible::deploy::{
    DigestResolver, PACK_TARBALL_KEY, PackDelivery, PlaybookLaunch, RenderOpts, render_yaml,
};
use crucible_contract::pack_tree::{PackFilePath, TreeDigest};
#[cfg(feature = "autoresearch")]
use crucible_contract::verdict::Ruled;
#[cfg(feature = "autoresearch")]
use crucible_contract::{ArtifactKind, content_digest};
#[cfg(feature = "autoresearch")]
use crucible_contract::{ArtifactRef, Envelope, EnvelopeKind};
use k8s_openapi::api::core::v1::{ConfigMap, Container, EnvVar, Pod};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
#[cfg(feature = "autoresearch")]
use std::time::Duration;

// ---------------------------------------------------------------------------------------------
// WorkKind::Run — the full autoresearch loop pod, folded onto the primitive. Rendered from the pack
// manifest exactly as before, but dispatched + tracked + GC'd through `work_pods`. Its collection is
// out-of-band: the shared pod watch drives the `session.jsonl` ingest, so the dispatch here only ever
// CREATEs the pod (never blocks a reconcile for the run's multi-hour life).
// ---------------------------------------------------------------------------------------------

/// The controller-owned k8s object name for a loop-run pod: `crucible-run-<sanitized-run-id>`,
/// DNS-1123-label safe (lowercase alphanumerics + `-`, ≤63 chars). The controller owns the name
/// (overriding whatever the manifest render emitted) so its `work_pods` PK + the pod's ownerRef both
/// key on a value it chose. The run id already carries a per-launch epoch suffix, so this is unique
/// per launch of an issue.
/// Everything the blocking half of a dispatch needs: render the run's pod and pack ConfigMap, then
/// stamp the pod with what the controller knows about the run.
struct RunPodRender {
    isolated: bool,
    pack: std::path::PathBuf,
    pack_digest: TreeDigest,
    inputs: RunInputs,
    profile: std::path::PathBuf,
    cluster: String,
    pod_name: String,
    issue_key: String,
    run_id: String,
    name: crate::runs::names::RunName,
    opts: RunRenderOpts,
    digests: Option<Arc<dyn DigestResolver>>,
    owner: Option<OwnerReference>,
    overlay: Option<String>,
    public_url: Option<String>,
    git_identity: Option<crate::secrets::github_app::BotIdentity>,
    secret_name: String,
    delivery: crate::secrets::deliver::Delivery,
}

impl RunPodRender {
    fn render(self) -> Result<RunDocs> {
        let RunDocs {
            mut pod,
            pack,
            sandbox_ports,
        } = render_run_docs_for_cluster(
            &self.pack,
            &self.profile,
            Some(&self.cluster),
            &self.pod_name,
            &self.opts,
            self.inputs,
            self.digests,
            self.isolated,
        )?;
        check_delivered_tree(pack.as_ref(), &self.pack_digest)?;
        stamp_run_pod(
            &mut pod,
            &self.pod_name,
            &self.issue_key,
            &self.run_id,
            self.owner,
            self.overlay.as_deref(),
        );
        set_container_env(
            &mut pod,
            crucible_contract::ENV_RUN_DISPLAY_NAME,
            self.name.as_str(),
        );
        if let Some(item) = self.opts.tracker_item(&self.issue_key) {
            set_container_env(&mut pod, crate::runs::engine::ITEM_ENV, item);
        }
        if let Some(url) = self.public_url.as_deref() {
            set_container_env(
                &mut pod,
                crucible_contract::ENV_UI_BASE_URL,
                url.trim_end_matches('/'),
            );
        }
        if let Some(who) = self.git_identity.as_ref() {
            stamp_git_identity(&mut pod, who);
        }
        crate::secrets::deliver::stamp(&mut pod, &self.secret_name, &self.delivery);
        crate::runs::workpod::git_sidecar::add(&mut pod, &self.secret_name, &self.delivery)?;
        crate::runs::workpod::jira_sidecar::add(&mut pod, &self.secret_name, &self.delivery)?;
        Ok(RunDocs {
            pod,
            pack,
            sandbox_ports,
        })
    }
}

pub fn run_pod_name(run_id: &str) -> String {
    let prefix = "crucible-run-";
    let budget = 63 - prefix.len();
    let sani: String = sanitize_dns_label(run_id).chars().take(budget).collect();
    let sani = sani.trim_matches('-');
    format!("{prefix}{sani}")
}

/// What a run pod is launched with, beyond the pack itself. Grouped rather than passed as five
/// adjacent scalars: the loop's knobs and a playbook's are different sets, and the enum is what
/// keeps a playbook from silently inheriting the loop's `--iterations`.
#[derive(Debug, Clone, PartialEq)]
pub enum RunRenderOpts {
    /// The scored autoresearch loop: the controller's iteration + budget knobs, and the fork a
    /// kept candidate opens its draft PR against.
    Loop {
        iterations: u32,
        max_cost: f64,
        pr_repo: Option<String>,
        agent: AgentSelection,
    },
    /// One launch of a playbook pack: the graph runs once, so no iteration budget, and the values
    /// and ceilings come off the stored launch row rather than the controller's config.
    Playbook {
        params: Vec<(String, String)>,
        bounds: crate::model::LaunchBounds,
        agent: AgentSelection,
        /// The finished run this launch reruns.
        rerun: Option<crate::launches::model::RerunOf>,
        /// The manifest variant the run reads.
        variant: Option<crucible::manifest::variant::VariantName>,
        interactive_mux: Option<crucible::deploy::InteractiveMux>,
    },
}

impl RunRenderOpts {
    /// The loop knobs for one issue: the controller's effective iteration + budget knobs, and the
    /// fork its stored repo opens its kept-commits draft PR against, from `pr_repo_map`. The caller
    /// passes the repo explicitly because adopted scenarios have opaque `scenario:{uuid}` keys;
    /// deriving a repo from an issue key works only for GitHub issues. An unmapped repo renders no
    /// `--pr-repo`, so the loop opens a PR only if the pack's own `[publish] pr_repo` names one.
    /// Never upstream.
    pub fn for_loop(cfg: &ControllerCfg, repo: &str, agent: AgentSelection) -> Self {
        let eff = cfg.effective();
        RunRenderOpts::Loop {
            iterations: eff.run_iterations,
            max_cost: eff.run_max_cost,
            pr_repo: cfg.pr_repo_for(repo),
            agent,
        }
    }

    /// The run's wall-clock ceiling in seconds, when it states one.
    pub(crate) fn max_time_secs(&self) -> Option<u64> {
        match self {
            RunRenderOpts::Loop { .. } => None,
            RunRenderOpts::Playbook { bounds, .. } => Some(bounds.max_time.secs()),
        }
    }

    /// The harness + model this run renders with, whichever kind it is.
    pub(crate) fn agent(&self) -> &AgentSelection {
        match self {
            RunRenderOpts::Loop { agent, .. } | RunRenderOpts::Playbook { agent, .. } => agent,
        }
    }

    /// The tracker item this run is parameterized by, exported as
    /// [`crate::runs::engine::ITEM_ENV`]. A playbook launch has no upstream item, so the engine's
    /// `tracker-comment` default resolves to nothing and refuses every write of that kind.
    pub(crate) fn tracker_item<'a>(&self, issue_key: &'a str) -> Option<&'a str> {
        match self {
            RunRenderOpts::Loop { .. } => Some(issue_key),
            RunRenderOpts::Playbook { .. } => None,
        }
    }

    /// The engine's render options for this run: what `crucible deploy render --pack` would parse
    /// off its flags. `pod_name` is the run's pod, which names the run and its pack ConfigMap;
    /// `digests` the image-pinning resolver ([`crate::config::ControllerCfg::digest_resolver`]).
    fn render_opts(
        &self,
        pod_name: &str,
        cluster: Option<&str>,
        inputs: RunInputs,
        digests: Option<Arc<dyn DigestResolver>>,
    ) -> Result<RenderOpts> {
        let pack = Some(PackDelivery {
            configmap_name: format!("{pod_name}-pack"),
            run_name: pod_name.to_string(),
            inputs,
        });
        let agent = self.agent();
        let cluster = cluster.map(str::to_string);
        Ok(match self {
            RunRenderOpts::Loop {
                iterations,
                max_cost,
                pr_repo,
                ..
            } => RenderOpts {
                iterations: *iterations,
                max_cost: *max_cost,
                digests,
                pr_repo: pr_repo.clone().filter(|r| !r.is_empty()),
                pack,
                harness: agent.harness,
                model: agent.model.clone(),
                cluster,
                ..RenderOpts::default()
            },
            RunRenderOpts::Playbook {
                params,
                bounds,
                rerun,
                variant,
                interactive_mux,
                ..
            } => RenderOpts {
                max_cost: bounds.max_cost,
                digests,
                pack,
                playbook: Some(PlaybookLaunch {
                    max_time: bounds.max_time.engine()?,
                    max_cost: bounds.max_cost,
                    params: params.iter().cloned().collect(),
                    rerun: rerun.as_ref().map(|r| crucible::deploy::RerunLaunch {
                        parent: r.run.clone(),
                        from: r.from.clone(),
                    }),
                    variant: variant.clone(),
                    interactive_mux: *interactive_mux,
                }),
                harness: agent.harness,
                model: agent.model.clone(),
                cluster,
                ..RenderOpts::default()
            },
        })
    }
}

/// Render one loop-run pod through the linked engine (`crucible::deploy::render_yaml` with pack
/// delivery, the library form of `crucible deploy render --pack`), returning the parsed, unstamped
/// [`Pod`] AND the pack [`ConfigMap`] the pod mounts (the pack lives only on the controller PVC,
/// never baked into the loop image). Blocking (pack + profile reads, image pinning), so the caller
/// runs it under `spawn_blocking`. `pod_name` is the run's pod: the render names the run after it,
/// so its state is its own, and names the pack ConfigMap `<pod>-pack`, so the CM and
/// the pod volume that references it never drift. `opts` carries the per-kind run knobs
/// ([`RunRenderOpts`]), and `inputs` the per-run files delivered beside the pack. `isolated` reads the
/// sandbox ports an isolated gateway's loop Service needs.
pub fn render_run_docs(
    pack_out: &Path,
    profile_path: &Path,
    pod_name: &str,
    opts: &RunRenderOpts,
    inputs: RunInputs,
    digests: Option<Arc<dyn DigestResolver>>,
    isolated: bool,
) -> Result<RunDocs> {
    render_run_docs_for_cluster(
        pack_out,
        profile_path,
        None,
        pod_name,
        opts,
        inputs,
        digests,
        isolated,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_run_docs_for_cluster(
    pack_out: &Path,
    profile_path: &Path,
    cluster: Option<&str>,
    pod_name: &str,
    opts: &RunRenderOpts,
    inputs: RunInputs,
    digests: Option<Arc<dyn DigestResolver>>,
    isolated: bool,
) -> Result<RunDocs> {
    let manifest = pack_out.join("crucible.toml");
    let yaml = render_yaml(
        &manifest,
        profile_path,
        &opts.render_opts(pod_name, cluster, inputs, digests)?,
    )?;
    extract_run_docs(&yaml, isolated)
}

/// Per-run files delivered beside a pack's tree, keyed by the pack-relative path a run reads them
/// at.
pub type RunInputs = BTreeMap<PackFilePath, Vec<u8>>;

/// The per-run inputs a run of `issue_key` receives beside the pack written at `pack_dir`: its
/// steering, as the `STEER.md` the run reads, and the cursor file of the schedule that fired it.
pub(crate) async fn run_inputs(db: &Db, issue_key: &str, pack_dir: &Path) -> Result<RunInputs> {
    let mut inputs = RunInputs::new();
    if let Some(steer) = crate::playbooks::packs::steer_md(db.pool(), issue_key, pack_dir).await? {
        inputs.insert(crate::playbooks::packs::STEER_MD.parse()?, steer);
    }
    if let Some((path, body)) = crate::launches::schedules::ScheduleStore::new(db.clone())
        .cursor_file(issue_key)
        .await?
    {
        inputs.insert(path, body);
    }
    Ok(inputs)
}

/// Refuse a render whose pack ConfigMap does not deliver exactly the tree stored under `expected`
/// (RFC-0002:C-PACK-BASE).
fn check_delivered_tree(cm: Option<&ConfigMap>, expected: &TreeDigest) -> Result<()> {
    let tarball = cm
        .and_then(|cm| cm.binary_data.as_ref())
        .and_then(|data| data.get(PACK_TARBALL_KEY))
        .context("the render produced no pack ConfigMap to deliver the pack in")?;
    let delivered = crucible_contract::pack_tree::read_tar_gz(&tarball.0)
        .context("reading back the rendered pack tarball")?
        .tree
        .digest();
    if &delivered != expected {
        bail!(
            "the rendered pack delivers tree {delivered}, not the stored tree {expected} this \
             launch runs; refusing to dispatch it"
        );
    }
    Ok(())
}

/// What the controller takes from a loop-run render.
#[derive(Debug)]
pub struct RunDocs {
    pub pod: Pod,
    /// The pack ConfigMap, under pack delivery.
    pub pack: Option<ConfigMap>,
    /// The ports the loop pod's NetworkPolicy admits sandbox traffic on.
    pub sandbox_ports: Vec<u16>,
}

/// Pull the `Pod`, (optional) `ConfigMap`, and, when `isolated`, the loop NetworkPolicy's ingress
/// ports out of a (possibly multi-doc) rendered manifest — the loop pod, its RBAC/NetworkPolicy,
/// and, under pack delivery, the pack ConfigMap. A baked-domain render carries no ConfigMap, so
/// `None` is the backward-compatible case. The Pod is required; its absence is a render bug.
fn extract_run_docs(yaml: &str, isolated: bool) -> Result<RunDocs> {
    let mut pod = None;
    let mut cm = None;
    let mut sandbox_ports = Vec::new();
    for doc in serde_norway::Deserializer::from_str(yaml) {
        let value = serde_norway::Value::deserialize(doc).context("parsing a rendered YAML doc")?;
        match value.get("kind").and_then(|k| k.as_str()) {
            Some("Pod") => {
                pod = Some(
                    serde_norway::from_value::<Pod>(value)
                        .context("decoding the rendered loop Pod")?,
                );
            }
            Some("ConfigMap") => {
                cm = Some(
                    serde_norway::from_value::<ConfigMap>(value)
                        .context("decoding the rendered pack ConfigMap")?,
                );
            }
            Some("NetworkPolicy") if isolated => {
                let policy = serde_norway::from_value::<
                    k8s_openapi::api::networking::v1::NetworkPolicy,
                >(value)
                .context("decoding the rendered loop NetworkPolicy")?;
                sandbox_ports.extend(ingress_ports(&policy)?);
            }
            _ => {}
        }
    }
    let pod = pod.context("the rendered manifest contained no Pod document")?;
    sandbox_ports.sort_unstable();
    sandbox_ports.dedup();
    Ok(RunDocs {
        pod,
        pack: cm,
        sandbox_ports,
    })
}

fn ingress_ports(policy: &k8s_openapi::api::networking::v1::NetworkPolicy) -> Result<Vec<u16>> {
    use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
    policy
        .spec
        .iter()
        .flat_map(|s| s.ingress.iter().flatten())
        .flat_map(|rule| rule.ports.iter().flatten())
        .filter_map(|p| p.port.as_ref())
        .map(|port| match port {
            IntOrString::Int(n) => u16::try_from(*n)
                .with_context(|| format!("the loop NetworkPolicy admits port {n}, out of range")),
            IntOrString::String(name) => {
                bail!("the loop NetworkPolicy admits the named port {name:?}; only numbered ports are served")
            }
        })
        .collect()
}

/// Stamp the controller-owned metadata onto the rendered pack ConfigMap so it is GC'd, selectable, and
/// attributable exactly like the pod it feeds: the managed-by pod-watch selector, the exact issue key
/// as an annotation, and — critically — an ownerReference to the POD (not the controller Deployment).
/// The k8s garbage collector then cascade-deletes the CM the instant the pod is deleted, at every
/// current and future pod-delete site (collection, the failed-pod sweeps, namespace teardown) with no
/// bespoke cleanup — the CM's lifetime is glued to the pod's. The render already set the CM's name +
/// namespace to the run-unique values, so this only adds ownership + selectors.
fn stamp_run_configmap(cm: &mut ConfigMap, pod: &Pod, issue_key: &str) {
    stamp_managed_meta(
        &mut cm.metadata,
        issue_key,
        crate::runs::workpod::gateway::owner_reference_to_pod(pod),
    );
}

/// Stamp the controller-owned metadata onto a rendered loop-run pod: override its object name with
/// the controller-chosen [`run_pod_name`] (so the `work_pods` PK + ownerRef key on it), the exact
/// issue key + run id as annotations (both round-trip verbatim), the lossy issue-key label hint, the
/// `work-kind = run` label a sweep reconciles on, the managed-by pod-watch selector, and — when the
/// controller knows its own identity — an ownerReference for k8s cascade GC. `deploy render` set none
/// of these (it knows nothing of work kinds), so unlike the turn's [`stamp_pod`] this stamps them all.
///
/// `codegen_contract` is the resolved contract JSON for a broker-measured issue, projected onto the
/// loop container as `BROKER_CODEGEN_TOOLS_OVERLAY`. It is stamped here rather than passed to
/// `crucible deploy render` because the contract is a controller-side, per-issue fact: the render CLI
/// is shared with hand-run deploys and knows nothing about adopted scenarios.
pub fn stamp_run_pod(
    pod: &mut Pod,
    pod_name: &str,
    issue_key: &str,
    run_id: &str,
    owner: Option<OwnerReference>,
    codegen_contract: Option<&str>,
) {
    pod.metadata.name = Some(pod_name.to_string());
    apply_managed_meta(pod, issue_key, owner);
    pod.metadata
        .labels
        .get_or_insert_with(Default::default)
        .insert(
            WORK_KIND_LABEL.to_string(),
            WorkKind::Run.label_value().to_string(),
        );
    pod.metadata
        .annotations
        .get_or_insert_with(Default::default)
        .insert(
            crate::daemon::RUN_ID_ANNOTATION.to_string(),
            run_id.to_string(),
        );
    set_container_env(pod, crucible_contract::ENV_RUN_NAME, run_id);
    if let Some(contract) = codegen_contract {
        set_container_env(pod, CODEGEN_OVERLAY_ENV, contract);
    }
}

/// The env var the broker reads its per-scenario tool contract from, merged over
/// `BROKER_CODEGEM_TOOLS_DEFAULTS` (the deploy profile's cluster-wide default).
const CODEGEN_OVERLAY_ENV: &str = "BROKER_CODEGEN_TOOLS_OVERLAY";

/// Set one variable on every main container, replacing any pre-existing copy so a re-stamp is
/// idempotent. Init containers are left alone: they clone and stage, they don't run the engine.
pub(crate) fn set_container_env(pod: &mut Pod, name: &str, value: &str) {
    let Some(spec) = pod.spec.as_mut() else {
        return;
    };
    for c in spec.containers.iter_mut() {
        let env = c.env.get_or_insert_with(Default::default);
        env.retain(|v| v.name != name);
        env.push(EnvVar {
            name: name.to_string(),
            value: Some(value.to_string()),
            value_from: None,
        });
    }
}

/// The default identity a run's commits are authored and committed as. The env form outranks
/// `user.name`/`user.email` config, including the `-c` a pack's `setup_cmd` passes.
///
/// All four or none, per container: a container that sets any one of them is left alone, since
/// half a name and half an email is a commit by nobody.
pub(crate) fn stamp_git_identity(pod: &mut Pod, who: &crate::secrets::github_app::BotIdentity) {
    const VARS: [&str; 4] = [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
    ];
    let Some(spec) = pod.spec.as_mut() else {
        return;
    };
    for container in spec.containers.iter_mut() {
        let env = container.env.get_or_insert_with(Default::default);
        if env.iter().any(|v| VARS.contains(&v.name.as_str())) {
            continue;
        }
        for (var, value) in [
            ("GIT_AUTHOR_NAME", &who.name),
            ("GIT_AUTHOR_EMAIL", &who.email),
            ("GIT_COMMITTER_NAME", &who.name),
            ("GIT_COMMITTER_EMAIL", &who.email),
        ] {
            env.push(EnvVar {
                name: var.to_string(),
                value: Some(value.to_string()),
                value_from: None,
            });
        }
    }
}

/// Override a rendered loop pod's container images with the pinned digests of the scope's succeeded
/// builds (the freshness guarantee): a container whose image REPO (registry/repo, tag or digest
/// stripped) matches a build's `image` is rewritten to that build's `registry/repo@sha256:…`, so the
/// run never executes on a stale or half-built image. Applies to both init and main containers. A
/// no-op when no container matches — the static manifest image stands, exactly as before the feature.
pub(crate) fn apply_build_digests(pod: &mut Pod, build_digests: &BTreeMap<String, String>) {
    if build_digests.is_empty() {
        return;
    }
    let Some(spec) = pod.spec.as_mut() else {
        return;
    };
    let mut containers: Vec<&mut Container> = spec.containers.iter_mut().collect();
    if let Some(init) = spec.init_containers.as_mut() {
        containers.extend(init.iter_mut());
    }
    for c in containers {
        if let Some(image) = &c.image
            && let Some(digest) = build_digests.get(image_repo(image))
        {
            c.image = Some(digest.clone());
        }
    }
}

/// The repo of an image ref: the registry/repo with any `@sha256:…` digest or `:tag` stripped
/// (`ghcr.io/org/x:m1` → `ghcr.io/org/x`, `ghcr.io/org/x@sha256:…` → `ghcr.io/org/x`). A registry
/// port (`localhost:5000/x`) is preserved because the `:` before the last `/` isn't a tag.
fn image_repo(image: &str) -> &str {
    let no_digest = image.split('@').next().unwrap_or(image);
    match no_digest.rfind('/') {
        Some(slash) => match no_digest[slash..].find(':') {
            Some(colon) => &no_digest[..slash + colon],
            None => no_digest,
        },
        None => no_digest.split(':').next().unwrap_or(no_digest),
    }
}

/// Whether a loop run was launched onto a fresh pod, or declined because the per-kind concurrency cap
/// (`max_concurrent_pods`) is full. Unlike a turn, a declined run never queues a `work_pods` row: the
/// issue itself stays at `awaiting-approval` — the durable, dedupe-per-issue queue the reconcile
/// re-drives when a slot frees — so a second work-pod queue would only double-track it.
#[derive(Debug)]
pub enum RunAdmission {
    Launched {
        pod_name: String,
        name: crate::runs::names::RunName,
        /// The cluster and namespace the pod was actually created on, for the run row to record.
        location: crate::runs::model::RunLocation,
    },
    Capped,
    /// The scope's bindings did not resolve for this launcher. Nothing was written and no pod was
    /// created; the caller parks the issue with `reason` so a human can bind or re-bind.
    SecretsRefused {
        reason: String,
    },
    /// The loop image or the pack's sandbox image carries another contract version. The issue is
    /// already ledgered and parked; nothing was written and no pod was created.
    ContractRejected,
    /// The issue left the status it was dispatched from before the dispatch could claim it.
    /// Nothing was written and no pod was created.
    ClaimLost,
}

/// Whether the hub can only receive pushes from a cluster, and so cannot create a run's gateway
/// there: it holds a push token for it and no client of its own.
pub(crate) fn push_only(pushes: bool, reaches: bool) -> bool {
    pushes && !reaches
}

/// What a dispatch needs to resolve the run's secrets: the scope whose bindings apply, who is
/// launching, and what content the launch runs. `None` at a call site means the launch resolves no
/// bindings at all — an import test-fire, which has no scope to bind against.
#[derive(Debug, Clone)]
pub struct LaunchSecrets {
    pub scope: crate::secrets::launch::Scope,
    pub launcher: crate::authz::model::Principals,
    /// The published revision the bindings must match, or `Draft` for a test-fire, which only
    /// unpinned bindings follow.
    pub revision: crate::secrets::launch::OwnedRevision,
    /// Where the bound values are read from at dispatch, to be written into the run.s Secret
    /// ([[ADR-0036]]). `None` leaves a scope that binds nothing launchable and one that binds
    /// something refused, rather than started without what it declared.
    pub provider: Option<Arc<dyn crate::secrets::provider::SecretProvider>>,
    /// The models this dispatch resolved, one per role, rendered as the run's inference document
    /// with each registered key projected alongside the scope's own bindings. Empty for a dispatch
    /// that resolved no provider, which is every dispatch under an empty registry.
    pub inference: Vec<crate::playbooks::providers::ResolvedModel>,
    /// The stored exposure of the exact revision being launched; a binding the agent can read has
    /// to be disclosed by it. `None` is absent-legacy, where the check is skipped.
    pub exposure: Option<crate::playbooks::exposure::Exposure>,
}

/// Record the refusal against the run's metrics and hand back the admission it resolves to.
fn secrets_refused(db: &Db, reason: String) -> RunAdmission {
    if let Some(m) = db.metrics() {
        m.record_turn(WorkKind::Run.label_value(), "secrets-refused");
    }
    RunAdmission::SecretsRefused { reason }
}

/// Dispatch one loop run onto the WorkPod primitive: check the concurrency cap (`max_concurrent_pods`
/// vs the in-flight run count, under the global daily ceiling the reconcile already holds), then
/// render the pack's loop pod through the linked engine, stamp it controller-owned, and CREATE it —
/// non-blocking. A run is hours long, so unlike a grounded turn it is never watched in-band here: its
/// completion arrives out-of-band on the shared pod watch, which ingests `session.jsonl`. Once every
/// refusal is decided, `claim` moves the issue to `running` and records the run and its `work_pods`
/// row (kind `run`) in one transaction BEFORE the pod is created, so a restart mid-create finds the
/// issue claimed and its run's completion edge settles the pod; a failure after that releases the
/// claim ([`crate::runs::claim::RunClaim::release`]). The run's cost is booked exactly once by that
/// session ingest — never by this primitive.
///
/// The pack ConfigMap delivers exactly `pack`'s tree, refused unless it reads back to
/// `pack`'s digest, with the run's steering and cursor file beside it ([`RunInputs`]).
///
/// The cap counts `issues` at `running` (`count_running`, one run per running issue — today's
/// authoritative concurrent-run count), not the `work_pods` rows: gating on the existing count
/// preserves the exact bound and handles pre-primitive runs (which carry no `work_pods` row) with no
/// drift between two sources of truth. The `work_pods` row is the tracking/GC ledger on top.
// PRODUCER so Tempo's service-graph processor pairs this dispatch with the loop pod's CONSUMER
// `run` span and draws the async controller → crucible edge.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    skip(db, cfg, dispatcher, claim, pack, build_digests),
    fields(otel.kind = "producer", issue_key = %claim.key, run_id = %claim.run_id)
)]
pub(crate) async fn dispatch_run(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: Arc<dyn PodDispatcher>,
    claim: &crate::runs::claim::RunClaim<'_>,
    pack: &crate::playbooks::packs::MaterializedPack,
    build_digests: &BTreeMap<String, String>,
    codegen_contract: Option<&str>,
    opts: RunRenderOpts,
    secrets: Option<&LaunchSecrets>,
) -> Result<RunAdmission> {
    let (issue_key, run_id) = (claim.key, claim.run_id);
    // The concurrency cap first — a declined launch needs no render config. The cap counts `issues`
    // at `running` (one run per running issue, the authoritative concurrent-run count today), under
    // the global daily ceiling the reconcile already enforced.
    let eff = cfg.effective();
    let active =
        u32::try_from(crate::runs::store::count_running(db.pool()).await?).unwrap_or(u32::MAX);
    if active >= eff.max_concurrent_pods {
        if let Some(m) = db.metrics() {
            m.record_turn(WorkKind::Run.label_value(), "capped");
        }
        return Ok(RunAdmission::Capped);
    }

    let profile = cfg.deploy_profile.clone().context(
        "dispatch_run needs a deploy profile: set CONTROLLER_DEPLOY_PROFILE (or --deploy-profile) \
         to the profile the loop-pod render reads",
    )?;
    let loaded = cfg.profile().await?;
    let agent_servers = match loaded.as_ref() {
        Some(p) => p
            .agent_servers()
            .context("reading the deploy profile's agent servers")?,
        None => Vec::new(),
    };
    let isolated = loaded
        .as_deref()
        .filter(|p| crucible::deploy::render::gateway::isolated(p));

    let targets: Vec<crate::runs::contract::DispatchTarget> =
        crate::runs::contract::profile_target(&profile)
            .into_iter()
            .collect();
    if let Err(failure) = cfg
        .runtime
        .admit_contract(WorkKind::Run.into(), &targets)
        .await
    {
        let rejection = failure.into_rejection()?;
        crate::issues::transitions::refuse(db, issue_key, &rejection).await?;
        return Ok(RunAdmission::ContractRejected);
    }

    // Resolve the issue's contract NAME to the configured JSON here, before any row is written: a
    // name that no longer resolves (a redeploy dropped it from CONTROLLER_BROKER_CONTRACTS) must
    // fail the dispatch loudly. Silently launching would run a broker-measured pack against the
    // cluster-wide defaults, which measure a different workload entirely.
    let overlay = match codegen_contract {
        Some(name) => Some(cfg.broker_contracts.get(name).map(str::to_string).with_context(|| {
            format!(
                "issue names codegen contract {name:?}, which this controller does not have \
                 configured: set it in CONTROLLER_BROKER_CONTRACTS"
            )
        })?),
        None => None,
    };

    let inputs = run_inputs(db, issue_key, pack.path()).await?;

    // Resolve the scope's bindings BEFORE anything is written: a refusal must leave no work-pod
    // row, no Secret, and no pod behind.
    let variant = crate::launches::store::launch_variant(db.pool(), issue_key).await?;
    let mints = match secrets {
        Some(ls) => {
            let declared =
                crate::secrets::manifest::declared_secrets(pack.path(), variant.as_ref())?;
            match crate::secrets::launch::resolve(
                db.pool(),
                &*cfg.runtime.policy()?,
                &ls.scope,
                &declared,
                &ls.launcher,
                ls.revision.as_revision(),
                ls.exposure.as_ref(),
            )
            .await?
            {
                Ok(mints) => mints,
                Err(refusal) => return Ok(secrets_refused(db, refusal.to_string())),
            }
        }
        None => Vec::new(),
    };

    let cluster = crate::runs::workpod::issue_dispatch_cluster(db, cfg, issue_key).await?;
    let jira_scopes = crate::runs::workpod::jira_sidecar::of_pack(pack.path(), variant.as_ref())?;
    let agent_servers = match crucible::deploy::servers::narrow_jira_scopes(
        agent_servers,
        &cluster,
        jira_scopes.as_deref(),
    ) {
        Ok(servers) => servers,
        Err(refusal) => return Ok(secrets_refused(db, refusal.to_string())),
    };
    let tokens = crate::runs::workpod::agent_servers::AgentTokens::from_cfg(cfg)?;
    let granted = match &tokens {
        Some(tokens) => {
            crate::runs::workpod::agent_servers::granted(&agent_servers, &cluster, tokens)
        }
        None => Vec::new(),
    };
    let registries = crate::runs::workpod::registries::of_pack(pack.path(), variant.as_ref())?
        .resolve(&mints)
        .and_then(|resolved| {
            resolved.check_served(&granted, &cluster)?;
            Ok(resolved)
        });
    let registries = match registries {
        Ok(resolved) => resolved,
        Err(refusal) => return Ok(secrets_refused(db, refusal.to_string())),
    };
    if isolated.is_some()
        && push_only(
            crate::runs::cluster_push::PushTokens::from_env()?.pushes_for(&cluster),
            crate::runs::clusters::ClusterClients::new(cfg.clusters_dir.clone()).reaches(&cluster),
        )
    {
        return Err(
            crate::runs::workpod::gateway::DispatchError::PushOnlyCluster { cluster }.into(),
        );
    }
    // The inference document and the models' keys, resolved and read before the row insert so a
    // refusal leaves no work-pod row behind; a variable the scope's own bindings also claim is
    // refused the same way once both are known.
    let provider_extra = match secrets.filter(|s| !s.inference.is_empty()) {
        None => None,
        Some(secrets) => {
            let reader = secrets.provider.as_ref();
            match crate::secrets::deliver::inference_delivery(db.pool(), reader, &secrets.inference)
                .await?
            {
                Ok(extra) => {
                    let taken =
                        extra
                            .env
                            .iter()
                            .chain(extra.plain_env.iter())
                            .find_map(|(var, _)| {
                                mints
                                    .iter()
                                    .find(|m| {
                                        m.item.projection_kind
                                            == crate::secrets::ProjectionKind::Env
                                            && m.item.projection == *var
                                    })
                                    .map(|m| (var.clone(), m.secret_name.clone()))
                            });
                    if let Some((var, bound)) = taken {
                        return Ok(secrets_refused(
                            db,
                            format!(
                                "the run's model providers set {var}, which this scope's binding \
                                 of {bound} already holds; one of the two would be overwritten"
                            ),
                        ));
                    }
                    Some(extra)
                }
                Err(refusal) => return Ok(secrets_refused(db, refusal.to_string())),
            }
        }
    };
    let namespace = dispatcher
        .pod_namespace(&cluster, &cfg.pod_namespace)
        .await?;
    if let Some(isolated) = isolated {
        let mut spire: Vec<crate::agent_auth::cluster_spire::ClusterSpire> =
            crate::agent_auth::issuer::parse_list(cfg.agent_spire.as_deref().unwrap_or_default())
                .context("reading CONTROLLER_AGENT_SPIRE")?;
        spire.extend(cfg.spire.ready());
        crate::agent_auth::placement::check_loop_namespace(
            &cluster,
            &namespace,
            isolated,
            &spire,
            crate::agent_auth::placement::controller_namespace().as_deref(),
        )?;
    }
    let name = crate::runs::names::reserve(db.pool()).await?;
    let pod_name = run_pod_name(name.as_str());
    let location = crate::runs::model::RunLocation::new(cluster.clone(), Some(namespace.clone()));
    let claimed = claim
        .claim(
            db,
            &crate::runs::claim::RunPlacement {
                name: &name,
                dispatch: crate::runs::model::RunDispatch::Pod,
                location: &location,
                work_pod: Some(&NewWorkPod {
                    pod_name: pod_name.clone(),
                    kind: WorkKind::Run.label_value().to_string(),
                    issue_key: Some(issue_key.to_string()),
                    state: WorkPodState::Running,
                    cost_tag: WorkKind::Run.cost_tag().to_string(),
                    cluster: cluster.clone(),
                }),
                stamp_dispatcher: cfg.issues_run_tokens(),
            },
        )
        .await?;
    if !claimed {
        return Ok(RunAdmission::ClaimLost);
    }

    let created: Result<()> = async {
        let mut minted_at = jiff::Timestamp::now();
        // The bound values, read from Vault here so a run that cannot get them fails before it
        // costs a pod. They reach the pod as one mounted Secret; the spec names it and carries
        // nothing else.
        let (mut delivery, pushes_as_the_app) = match mints.is_empty() {
            true => (crate::secrets::deliver::Delivery::default(), false),
            false => {
                let reader = secrets
                    .and_then(|s| s.provider.clone())
                    .context("this scope binds a secret and this deployment can read no values")?;
                let mut rows = Vec::with_capacity(mints.len());
                let mut values = Vec::with_capacity(mints.len());
                minted_at = jiff::Timestamp::now();
                for mint in &mints {
                    let row = crate::secrets::store::get(db.pool(), &mint.item.secret_id)
                        .await?
                        .with_context(|| {
                            format!(
                                "the binding for {} names no secret",
                                mint.item.declared_name
                            )
                        })?;
                    let value = reader.value_of(&row).await?;
                    // A reference-mode secret's far end can rotate into a controller key after the
                    // binding was made, and this is the last stop before the value reaches a pod.
                    crate::secrets::check_agent_visible_value(
                        row.visibility,
                        &crate::secrets::SecretValue::new(&value),
                    )
                    .with_context(|| format!("redeeming {} for this run", row.name))?;
                    rows.push(row);
                    values.push(value);
                }
                let by_the_app = crate::secrets::minter::any_github_app(&rows);
                (
                    crate::secrets::deliver::assemble(&mints, &rows, &values)?,
                    by_the_app,
                )
            }
        };
        if let Some(extra) = provider_extra {
            delivery.merge(extra).map_err(|e| {
                anyhow::anyhow!("folding the provider's delivery into the run's: {e}")
            })?;
        }
        let pull_secrets = registries.pull_secret_objects(&granted, &delivery, &pod_name)?;
        let run_servers: Vec<crucible::deploy::servers::ServerSpec> = {
            let brought = registries.for_pod(&pod_name);
            agent_servers.iter().map(|s| s.for_run(&brought)).collect()
        };
        if let Some(tokens) = tokens.as_ref()
            && let Some(access) = crate::runs::workpod::agent_servers::access(
                &run_servers,
                &cluster,
                tokens,
                loaded
                    .as_deref()
                    .map_or(crucible::deploy::profile::DEFAULT_SPIFFE_SOCKET, |p| {
                        p.cluster.spiffe_socket()
                    }),
            )?
        {
            delivery.merge(access).map_err(|e| {
                anyhow::anyhow!("folding the agent servers' access into the run's: {e}")
            })?;
            crate::runs::agent_tools::grant(
                db,
                &run_servers,
                run_id,
                &pod_name,
                &cluster,
                tokens,
            )
                .await
                .context("recording the run's agent tools")?;
        }
        if let Some(endpoint) = crate::runs::workpod::agent_servers::task_endpoint(cfg)?
            && let Some(access) = crate::runs::workpod::agent_servers::task_access(
                &agent_servers,
                &cluster,
                &endpoint,
            )?
        {
            delivery.merge(access).map_err(|e| {
                anyhow::anyhow!("folding the task servers' access into the run's: {e}")
            })?;
        }
        if crate::runs::workpod::git_sidecar::granted(&delivery)?.is_some() {
            for var in delivery.absorb_github()? {
                tracing::warn!(
                    %issue_key,
                    variable = %var,
                    "an agent-visible GitHub token reaches the sandbox as bound, outside crucible-git"
                );
            }
        }
        if crate::runs::workpod::jira_sidecar::granted(&delivery)?.is_some() {
            for var in delivery.absorb_jira()? {
                tracing::warn!(
                    %issue_key,
                    variable = %var,
                    "an agent-visible Jira credential reaches the sandbox as bound, outside crucible-jira"
                );
            }
        }
        let reads_run = match &opts {
            RunRenderOpts::Playbook {
                rerun: Some(rerun), ..
            } => Some(rerun.run.as_str()),
            _ => None,
        };
        let lifetime = crate::runs::completion::run_pod_deadline(db, cfg, issue_key, Default::default()).await?;
        let token = crate::runs::pod_token::mint(
            db.pool(),
            &crate::runs::pod_token::Subject::Run(run_id.to_string()),
            reads_run,
            lifetime,
        )
        .await?;
        delivery
            .merge(crate::secrets::deliver::pod_token(token))
            .map_err(|e| anyhow::anyhow!("folding the run token into the run's delivery: {e}"))?;
        // A run pushing as the App has to have the identity, so a failed resolve fails the
        // dispatch. Everywhere else it is a default, and a failure degrades to the pack's own.
        let git_identity = match cfg.github_app.as_ref() {
            Some(app) => match app.identity().await {
                Ok(who) => Some(who),
                Err(e) if pushes_as_the_app => {
                    return Err(e)
                        .context("resolving the App's git identity for a run that pushes as it");
                }
                Err(e) => {
                    tracing::warn!(
                        error = format!("{e:#}"),
                        "could not resolve the App's git identity; this run's commits keep \
                         whatever identity its pack sets"
                    );
                    None
                }
            },
            None => None,
        };
        let secret_name = crate::secrets::deliver::secret_name(&pod_name);

        // An isolated gateway's Service address goes into its server certificate, and the loop
        // pod's client material into the run Secret, so both precede the render.
        let gateway = match isolated {
            Some(gateway_profile) => {
                let reserved = crate::runs::workpod::gateway::RunGateway::reserve(
                    dispatcher.as_ref(),
                    &cluster,
                    gateway_profile,
                    &pod_name,
                    opts.max_time_secs(),
                )
                .await?;
                delivery.merge(reserved.loop_delivery()).map_err(|e| {
                    anyhow::anyhow!("folding the gateway client material into the run's: {e}")
                })?;
                Some(reserved)
            }
            None => None,
        };
        let job = RunPodRender {
            isolated: isolated.is_some(),
            pack: pack.path().to_path_buf(),
            pack_digest: pack.digest().clone(),
            inputs,
            profile,
            cluster: cluster.clone(),
            pod_name: pod_name.clone(),
            issue_key: issue_key.to_string(),
            run_id: run_id.to_string(),
            name: name.clone(),
            opts,
            digests: cfg.digest_resolver(),
            owner: owner_reference_from_env(),
            overlay,
            public_url: cfg.public_url.clone(),
            git_identity,
            secret_name: secret_name.clone(),
            delivery: delivery.clone(),
        };
        // The render reads the pack and pins images, so it stays on a blocking thread; the pod + CM
        // creates are plain async kube calls awaited here.
        let RunDocs {
            mut pod,
            pack: cm,
            sandbox_ports,
        } = tokio::task::spawn_blocking(move || job.render())
            .await
            .context("joining the loop-run render task")??;

        // Create the pod FIRST (so its UID exists to owner-ref the CM to), then the CM. A pack pod
        // waits in ContainerCreating on its init-container's ConfigMap mount until the CM lands a
        // beat later; the CM owner-ref'd to the pod means k8s cascade-GCs it whenever the pod is
        // deleted, so no delete site needs to know the CM exists.
        //
        // Pin the run pod's image(s) to the digests the pack's builds produced, so the measurement
        // can never run on a stale or half-built image. A no-op for a build-free pack (empty map)
        // — the static manifest image stands.
        apply_build_digests(&mut pod, build_digests);
        // Inject this dispatch's W3C trace context so the loop pod's engine re-roots its `run`
        // span under it (a no-op when the controller isn't exporting spans).
        crate::runs::workpod::trace::inject_dispatch_context(&mut pod);
        if let Some(gateway) = gateway.as_ref() {
            gateway
                .start(
                    dispatcher.as_ref(),
                    &cluster,
                    &namespace,
                    &pod,
                    &sandbox_ports,
                )
                .await?;
            match cfg.runtime.vault.as_deref() {
                Some(vault) => {
                    gateway
                        .record(
                            db.pool(),
                            vault,
                            &crate::runs::workpod::gateway::RunRef {
                                run_id,
                                issue_key,
                                cluster: &cluster,
                                loop_namespace: &namespace,
                            },
                        )
                        .await?
                }
                None => tracing::warn!(
                    run_id,
                    pod = %pod_name,
                    reason = "VAULT_ADDR is unset",
                    "the run's gateway CA key is not kept, so time queued cannot renew its \
                     certificates"
                ),
            }
        }
        crate::runs::workpod::registries::write(
            db.pool(),
            dispatcher.as_ref(),
            &cluster,
            &pod_name,
            pull_secrets,
        )
        .await?;
        let created_pod = dispatcher
            .create(&cluster, &namespace, pod)
            .await
            .context("creating the loop-run pod")?;
        if let Some(uid) = created_pod
            .metadata
            .uid
            .as_deref()
            .filter(|uid| !uid.is_empty())
        {
            crate::runs::work_pods::set_work_pod_uid(db.pool(), &pod_name, uid).await?;
        }
        // The values, owner-referenced to the pod that just came back so the cluster collects them
        // with it. The pod waits in ContainerCreating on the mount until this lands, the same beat
        // the pack ConfigMap takes.
        if !delivery.is_empty() {
            let object = crate::secrets::deliver::secret_object(
                &secret_name,
                &namespace,
                &delivery,
                &created_pod,
            );
            if object.metadata.owner_references.is_none() {
                bail!(
                    "the pod create response carried no UID, so its Secret would outlive every \
                     run that could have used it"
                )
            }
            dispatcher
                .create_secret(&cluster, &namespace, object)
                .await
                .context("creating the run Secret")?;
            if let Some(token) = delivery.git_token.as_ref().filter(|t| t.minted) {
                crate::secrets::refresh::record(
                    db.pool(),
                    &pod_name,
                    &cluster,
                    &namespace,
                    token,
                    minted_at,
                )
                .await
                    .context("recording the run's GitHub token for refresh")?;
            }
        }
        if let Some(mut cm) = cm {
            stamp_run_configmap(&mut cm, &created_pod, issue_key);
            dispatcher
                .create_configmap(&cluster, &namespace, cm)
                .await
                .context("creating the pack ConfigMap")?;
        }
        Ok(())
    }
    .await;

    match created {
        Ok(()) => {
            if let Some(m) = db.metrics() {
                m.record_turn(WorkKind::Run.label_value(), "launched");
            }
            Ok(RunAdmission::Launched {
                pod_name,
                name,
                location,
            })
        }
        Err(e) => {
            crate::runs::workpod::registries::remove_logged(
                db.pool(),
                dispatcher.as_ref(),
                &pod_name,
            )
            .await;
            if let Some(profile) = isolated
                && let Err(cleanup) = crate::runs::workpod::gateway::teardown(
                    dispatcher.as_ref(),
                    &cluster,
                    profile,
                    &pod_name,
                    &namespace,
                )
                .await
            {
                tracing::warn!(
                    error = format!("{cleanup:#}"),
                    pod_name,
                    "a failed launch left its gateway; the gateway sweep removes it"
                );
            }
            if let Err(revoke) = crate::runs::pod_token::revoke(
                db.pool(),
                &crate::runs::pod_token::Subject::Run(run_id.to_string()),
            )
            .await
            {
                tracing::warn!(
                    error = format!("{revoke:#}"),
                    run_id,
                    "revoking a failed launch's run token failed"
                );
            }
            let released = claim.release(db, Some(&pod_name), e).await;
            sweep_failed_pod_overflow(
                db,
                dispatcher.as_ref(),
                &cfg.pod_namespace,
                cfg.effective().failed_pod_keep,
            )
            .await;
            if let Some(m) = db.metrics() {
                m.record_turn(WorkKind::Run.label_value(), "failed");
            }
            Err(released.context("dispatching the loop run"))
        }
    }
}

/// How a loop run ended, as the completion edge observed it. Collection outlives the pod, so the
/// `work_pods` note it leaves is the ledger's last word on the run and has to agree with the
/// outcome the session carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunDisposition {
    Finished,
    Errored,
}

impl RunDisposition {
    /// The `work_pods` note collection records for a run that ended this way.
    fn collection_note(self) -> &'static str {
        match self {
            Self::Finished => "loop run finished; session ingested",
            Self::Errored => "loop run errored; session ingested",
        }
    }
}

/// Collect a terminal loop run's pod: mark its `work_pods` row `collected` with the note
/// `disposition` calls for, and GC the pod. Its `session.jsonl` result was already ingested and its
/// cost booked once by the reconcile completion edge — this only closes the work-pod ledger +
/// deletes the pod. A no-op if the run has no `work_pods` row (a pre-primitive run) or was already
/// collected/swept. The delete is best-effort: a leaked pod is swept later, never fatal to the
/// completion.
pub async fn collect_run_pod(
    db: &Db,
    dispatcher: &dyn PodDispatcher,
    hub_namespace: &str,
    profile: Option<&crucible::deploy::DeployProfile>,
    pod_name: &str,
    disposition: RunDisposition,
) -> Result<()> {
    let Some(row) = crate::runs::work_pods::get_work_pod(db.pool(), pod_name).await? else {
        return Ok(());
    };
    if matches!(row.state, WorkPodState::Collected | WorkPodState::Swept) {
        return Ok(());
    }
    crate::runs::work_pods::set_work_pod_state(
        db.pool(),
        pod_name,
        WorkPodState::Collected,
        Some(disposition.collection_note()),
        None,
    )
    .await?;
    let ns = crate::runs::workpod::row_namespace(dispatcher, &row.cluster, hub_namespace).await;
    if let Some(ns) = ns.as_deref() {
        let _ = dispatcher.delete(&row.cluster, ns, pod_name).await;
    }
    teardown_run_resources(dispatcher, &row.cluster, profile, pod_name, ns.as_deref()).await;
    crate::runs::workpod::registries::remove_logged(db.pool(), dispatcher, pod_name).await;
    Ok(())
}

pub(crate) async fn teardown_run_resources(
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    profile: Option<&crucible::deploy::DeployProfile>,
    pod_name: &str,
    loop_namespace: Option<&str>,
) {
    let Some(profile) = profile else {
        return;
    };
    if let Some(ns) = loop_namespace
        && crucible::deploy::render::gateway::isolated(profile)
        && let Err(e) =
            crate::runs::workpod::gateway::teardown(dispatcher, cluster, profile, pod_name, ns)
                .await
    {
        tracing::warn!(
            error = format!("{e:#}"),
            cluster,
            pod_name,
            "deleting the run's gateway failed; the gateway sweep removes it"
        );
    }
    let resources: [&dyn crate::runs::workpod::run_resources::RunResource; 3] = [
        &crate::runs::workpod::buildit::BuilditJobs,
        &crate::runs::workpod::environments::KueueEnvironments,
        &crate::runs::workpod::kueue_workloads::KueueWorkloads,
    ];
    for resource in resources {
        if let Err(e) = crate::runs::workpod::run_resources::teardown(
            resource, dispatcher, cluster, profile, pod_name,
        )
        .await
        {
            tracing::warn!(
                resource = resource.name(),
                error = format!("{e:#}"),
                cluster,
                pod_name,
                "deleting the run's resources failed; the orphan sweep removes them"
            );
        }
    }
}

/// Prefer the kubelet-captured termination-message envelope, falling back to the marker log scrape
/// (compat: a new controller reads either an old engine image's marker or a new image's envelope —
/// both directions). A parseable verdict envelope is authoritative, INCLUDING its `{"error":…}`
/// no-verdict payload, so only an absent/unparseable/wrong-kind message reaches the marker scrape.
#[cfg(feature = "autoresearch")]
pub(crate) fn collect_verdict(message: Option<&str>, logs: &str) -> Result<Ruled> {
    if let Some(result) = message.and_then(verdict_from_termination) {
        return result;
    }
    parse_verdict_logs(logs)
}

/// Decode a verdict from the termination message: `Some` once the message parses to a verdict-kind
/// envelope (the inner `Result` then carries the verdict or the no-verdict error), `None` when the
/// message isn't our envelope at all (empty, old-image marker text, or a wrong-kind envelope) so the
/// caller can fall back to the marker scrape.
#[cfg(feature = "autoresearch")]
fn verdict_from_termination(message: &str) -> Option<Result<Ruled>> {
    let env: Envelope = serde_json::from_str(message.trim()).ok()?;
    if env.kind != EnvelopeKind::Verdict {
        return None;
    }
    let line = serde_json::to_string(&env.payload).ok()?;
    Some(engine::verdict_from_json_line(&line))
}

/// What one [`dispatch_grounded_rank`] call decided/produced. The caller's obligations differ per
/// variant, so this is a real enum instead of a lossy `Option`:
///   * [`DispatchOutcome::Verdict`] — use it; its cost is ALREADY ledgered (single-booking
///     invariant, see the collection site below). The caller must NOT ledger it again.
///   * [`DispatchOutcome::Launched`] — a turn pod was created (fresh, non-blocking) OR one was
///     already in flight for this issue: either way NO verdict exists yet. The caller defers exactly
///     like `Queued` (no tier finalize, no text fallback); the completion watch re-drives the issue
///     on the pod's terminal edge, where the adopt-first pre-pass collects it through the same tail.
///   * [`DispatchOutcome::Queued`] — the turn is deferred behind the per-kind cap/budget, never
///     dropped: the caller must NOT finalize a rank from the text verdict; the next reconcile pass
///     re-enters dispatch and drains the queued row when a slot/budget frees.
///   * [`DispatchOutcome::Failed`] — the turn ran and produced nothing usable (real error recorded
///     on the `work_pods` row); the caller keeps the text tier, exactly as the local arm on failure.
///   * [`DispatchOutcome::AlreadyCollected`] — a concurrent collector (a timeout sweep or a
///     re-drive) won the row's terminal CAS and is booking the cost + applying the verdict; this
///     caller must do NOTHING (not finalize, not keep the text tier), the winner owns it.
#[cfg(feature = "autoresearch")]
#[derive(Debug, Clone)]
pub enum DispatchOutcome {
    Verdict(Ruled),
    Launched,
    Queued,
    Failed,
    AlreadyCollected,
}

/// Dispatch one grounded-rank turn on the WorkPod primitive: check the per-kind cap + daily budget
/// (under the global ceiling the reconcile already holds), then either queue the turn (backpressure —
/// deduped per issue, drained on a later dispatch, never dropped) or spawn a pod and RETURN
/// [`DispatchOutcome::Launched`] without awaiting it. See [`DispatchOutcome`] for the caller's
/// contract.
///
/// NON-BLOCKING: the turn pod runs 5-40 minutes; the single serial queue worker must never park on
/// one, or the per-kind concurrency cap can't fan out (at most one turn would ever run). So dispatch
/// creates the pod and returns; the completion watch re-drives the issue on the pod's terminal edge,
/// where the adopt-first reconcile pre-pass collects it through the shared tail. A hung pod is reaped
/// out-of-band by [`sweep_timed_out_turns`].
///
/// The `dispatcher` is the cluster boundary (production [`KubePodDispatcher`], a fake in tests). The
/// render (pack + profile reads, image pinning) runs under `spawn_blocking`; the pod create is a
/// single async kube call.
// PRODUCER so Tempo's service-graph processor pairs this dispatch with the turn pod's CONSUMER
// `rank_grounded` span and draws the async controller → crucible edge.
#[tracing::instrument(
    skip(db, cfg, dispatcher),
    fields(otel.kind = "producer", %issue_key)
)]
#[cfg(feature = "autoresearch")]
pub(crate) async fn dispatch_grounded_rank(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: Arc<dyn PodDispatcher>,
    issue_key: &str,
    repo_url: &str,
    git_ref: Option<&str>,
    dispatch: Option<&crate::playbooks::providers::ResolvedDispatch>,
) -> Result<DispatchOutcome> {
    let kind = WorkKind::AgentTurn(TurnKind::GroundedRank);
    let profile = cfg.deploy_profile.clone().context(
        "dispatch_grounded_rank needs a deploy profile (grounded_executor = pod); validated at startup",
    )?;
    let sandbox_image = cfg.grounded_sandbox_image.clone().context(
        "dispatch_grounded_rank needs a sandbox image (grounded_executor = pod); validated at startup",
    )?;

    // ADOPTION (non-blocking): a turn already `running` for this issue must never be double-launched.
    // PEEK its pod first ([`turn_pod_adoptable`], a 1s poll) so the worker never parks on a live turn:
    //   * terminal (or vanished): COLLECT it on the shared tail — the peek guarantees the bounded
    //     await inside resolves on its first poll, so it never actually waits.
    //   * still running: return `Launched` — a turn is in flight, defer to its completion edge.
    // The adopt-first reconcile pre-pass already collects a terminal orphan before any gate; this is
    // the guard for a turn that went (or stayed) running past it in the same reconcile pass.
    if let Some(running) =
        crate::runs::work_pods::find_running_work_pod(db.pool(), kind.label_value(), issue_key)
            .await?
    {
        let running_ns = dispatcher
            .pod_namespace(&running.cluster, &cfg.pod_namespace)
            .await?;
        if !turn_pod_adoptable(
            dispatcher.as_ref(),
            &running.cluster,
            &running_ns,
            &running.pod_name,
        )
        .await
        {
            return Ok(DispatchOutcome::Launched);
        }
        if let Some(outcome) = adopt_grounded_turn(db, cfg, dispatcher.clone(), issue_key).await? {
            return Ok(outcome);
        }
        // The row vanished between the peek and the collect (a concurrent sweep won it); fall through
        // to a fresh admission below.
    }

    let targets: Vec<_> = crate::runs::contract::profile_target(&profile)
        .into_iter()
        .collect();
    if let Err(failure) = cfg.runtime.admit_contract(kind.into(), &targets).await {
        let rejection = failure.into_rejection()?;
        crate::issues::transitions::refuse(db, issue_key, &rejection).await?;
        return Ok(DispatchOutcome::Failed);
    }

    // The model's key, read before anything is written: a turn that cannot pay for the service
    // it was pointed at must leave no work-pod row and no pod behind.
    let models: Vec<_> = dispatch.iter().map(|d| d.inference()).collect();
    let delivery = match crate::secrets::deliver::inference_delivery(
        db.pool(),
        cfg.secret_provider.as_ref(),
        &models,
    )
    .await?
    {
        Ok(delivery) => delivery,
        Err(refusal) => {
            tracing::warn!(%issue_key, %refusal, "grounded rank refused its provider");
            return Ok(DispatchOutcome::Failed);
        }
    };

    // Resolve the overridable caps once (default < env < override).
    let eff = cfg.effective();
    // Cap + budget check, layered under the global ceiling the reconcile already enforced.
    let active =
        crate::runs::work_pods::count_active_work_pods(db.pool(), kind.label_value()).await?;
    let today = crate::clock::today_utc();
    let turns_today =
        crate::runs::work_pods::count_work_pod_turns_on_day(db.pool(), kind.label_value(), &today)
            .await?;

    let cluster = crate::runs::workpod::issue_dispatch_cluster(db, cfg, issue_key).await?;
    // An earlier over-cap dispatch may have left a queued row for this issue: reuse its reserved
    // pod name (so queue → spawn consumes ONE row) and never insert a duplicate.
    let queued_row =
        crate::runs::work_pods::find_queued_work_pod(db.pool(), kind.label_value(), issue_key)
            .await?;
    let pod_name = queued_row
        .as_ref()
        .map(|r| r.pod_name.clone())
        .unwrap_or_else(|| grounded_rank_pod_name(issue_key));
    let spec = WorkPodSpec::grounded_rank(
        pod_name,
        issue_key.to_string(),
        repo_url.to_string(),
        eff.per_reconcile_cost,
        sandbox_image,
        git_ref.map(str::to_string),
    )
    .with_agent(crate::playbooks::providers::AgentSelection::from_resolved(
        dispatch,
    ));

    if admit(
        active,
        eff.grounded_rank_pod_cap,
        turns_today,
        eff.grounded_rank_daily_turns,
    ) == Admission::Queue
    {
        // Backpressure: persist a queued row (no TTL, one per issue) so the turn isn't lost, and
        // defer. The reconcile re-drives the issue later; the dispatch above drains the row when a
        // slot/budget frees.
        if queued_row.is_none() {
            crate::runs::work_pods::insert_work_pod(
                db.pool(),
                &spec.new_row(WorkPodState::Queued, &cluster),
            )
            .await?;
        }
        if let Some(m) = db.metrics() {
            m.record_turn(kind.label_value(), "queued");
        }
        return Ok(DispatchOutcome::Queued);
    }

    // Spawn: record the running row BEFORE creating the pod, so a crash mid-create still leaves a row
    // the startup sweep can reconcile against the cluster. A queued row is promoted in place
    // (consuming it — nothing stays `queued` once its turn actually runs); its `created_at` resets to
    // now, so the daily turn budget counts the day the turn actually dispatched, not the day it queued.
    if let Some(queued) = &queued_row {
        crate::runs::work_pods::promote_queued_work_pod(db.pool(), &spec.pod_name).await?;
        // The drain is where the queue wait is observable — the row's age is how long it waited.
        if let Some(m) = db.metrics()
            && let Ok(waited) = elapsed_secs_since(&queued.created_at)
        {
            m.observe_queue_wait(waited);
        }
    } else {
        crate::runs::work_pods::insert_work_pod(
            db.pool(),
            &spec.new_row(WorkPodState::Running, &cluster),
        )
        .await?;
    }

    // Non-blocking launch: render + create the pod, then RETURN `Launched`. The running row is
    // already persisted (above), so a crash mid-create leaves a row the startup sweep reconciles.
    // The render/create/launch-failure machinery is the shared turn-dispatch tail
    // ([`spec::spawn_turn_pod`]/[`spec::fail_launch`]) — only the admission/queue block above stays
    // bespoke to grounded rank (scope has none).
    let namespace = dispatcher
        .pod_namespace(&cluster, &cfg.pod_namespace)
        .await?;
    match spec::spawn_turn_pod(
        dispatcher.as_ref(),
        &spec,
        spec::GroundedRankSpec.pod_noun(),
        &profile,
        &cfg.profile_cache,
        cfg.digest_resolver(),
        &cluster,
        &namespace,
        &delivery,
        GROUNDED_RANK_TIMEOUT,
    )
    .await?
    {
        Ok(()) => {
            if let Some(m) = db.metrics() {
                m.record_turn(kind.label_value(), "launched");
            }
            Ok(DispatchOutcome::Launched)
        }
        Err(e) => {
            spec::fail_launch(
                db,
                dispatcher.as_ref(),
                kind,
                &spec.pod_name,
                &cfg.pod_namespace,
                &e,
                eff.failed_pod_keep,
                issue_key,
            )
            .await;
            Ok(DispatchOutcome::Failed)
        }
    }
}

/// The adopt-only entry for a grounded turn: if a `running` work-pod row exists for this issue,
/// re-enter the watch/collect on its existing pod and fold the result through the single shared
/// collection tail ([`crate::runs::workpod::spec::TurnSpec::adopt`]). `None` = no running row (the caller
/// decides whether to dispatch fresh; the adopt-first reconcile pre-pass then does NOTHING — this
/// entry never renders, creates, or queues a pod, so calling it can never turn into new spend).
///
/// Traced: the caller only reaches it once the pod is terminal, so entering here means a real
/// collection (scrape the pod's logs, parse the verdict, book the cost), never an idle poll.
#[cfg(feature = "autoresearch")]
#[tracing::instrument(skip(db, cfg, dispatcher), fields(%issue_key))]
pub(crate) async fn adopt_grounded_turn(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: Arc<dyn PodDispatcher>,
    issue_key: &str,
) -> Result<Option<DispatchOutcome>> {
    Ok(spec::GroundedRankSpec
        .adopt(db, cfg, dispatcher, issue_key)
        .await?
        .map(grounded_into_dispatch_outcome))
}

/// [`spec::TurnCollected`] → [`DispatchOutcome`]: `Failed` drops the reason (the unit variant here
/// keeps the caller on the text tier without a string to thread), `AlreadyCollected` maps straight
/// across.
#[cfg(feature = "autoresearch")]
fn grounded_into_dispatch_outcome(collected: spec::TurnCollected<Ruled>) -> DispatchOutcome {
    match collected {
        spec::TurnCollected::Result { result, .. } => DispatchOutcome::Verdict(result),
        spec::TurnCollected::Failed { .. } => DispatchOutcome::Failed,
        spec::TurnCollected::AlreadyCollected => DispatchOutcome::AlreadyCollected,
    }
}

/// The outcome of a scope turn dispatched on the WorkPod primitive.
#[cfg(feature = "autoresearch")]
#[derive(Debug, Clone)]
pub enum ScopeOutcome {
    /// The scope turn completed and produced a ScopeReport, with its cost already booked.
    /// `pod_name` is the turn pod that ran it, so the caller can persist the report with the
    /// operator's handle for cluster-log correlation.
    Report {
        report: Box<engine::Scraped>,
        pod_name: String,
    },
    /// The turn failed (no usable report), with the reason. The caller events it on the issue.
    Failed(String),
    /// A scope turn pod was created (fresh, non-blocking) OR one was already in flight for this
    /// issue: no report exists yet. The caller does NOTHING and leaves the issue at its current
    /// status — the completion watch re-drives it on the pod's terminal edge, where the adopt-first
    /// pre-pass collects the report and transitions the issue.
    Launched,
    /// A concurrent collector (a timeout sweep, or another re-drive of the key) won the row's
    /// terminal CAS and is folding the report + booking the cost; this caller must do NOTHING (the
    /// winner persists the report and transitions the issue).
    AlreadyCollected,
}

/// Dispatch one scope-propose turn on the WorkPod primitive: render a turn pod that runs
/// `crucible scope --propose --json --marker` and CREATE it, then RETURN [`ScopeOutcome::Launched`]
/// without awaiting. Same non-blocking discipline as [`dispatch_grounded_rank`]: a scope turn runs
/// 40-120+ minutes (longer with gaming-review cycles), so the single serial worker must never park
/// on one. Collection is out-of-band — the completion watch re-drives the issue on the pod's terminal
/// edge and the adopt-first pre-pass scrapes the report off the logs. A hung pod is reaped by
/// [`sweep_timed_out_turns`], whose scope deadline scales with the gaming allowance ([`scope_deadline`]).
///
/// Unlike grounded ranking, scope turns have no per-kind concurrency cap or daily turn budget (those
/// gates are enforced by the reconcile cascade: scopes/day, daily ceiling, etc.), so there is no
/// admission/queue step here — scope IS the generic no-queue dispatcher,
/// [`spec::dispatch_turn`]`(&ScopeSpec, ...)`.
// PRODUCER so Tempo's service-graph processor pairs this dispatch with the turn pod's CONSUMER
// `scope` span and draws the async controller → crucible edge.
#[tracing::instrument(
    skip(db, cfg, dispatcher, inputs),
    fields(otel.kind = "producer", %issue_key)
)]
#[cfg(feature = "autoresearch")]
pub async fn dispatch_scope(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: Arc<dyn PodDispatcher>,
    issue_key: &str,
    repo_url: &str,
    max_cost: f64,
    inputs: TurnInputs,
) -> Result<ScopeOutcome> {
    Ok(scope_dispatch_into_outcome(
        spec::dispatch_turn(
            &spec::ScopeSpec,
            db,
            cfg,
            dispatcher,
            issue_key,
            repo_url,
            max_cost,
            inputs,
        )
        .await?,
    ))
}

/// [`spec::TurnDispatch`] → [`ScopeOutcome`]: `Launched` maps straight across, `Collected` folds
/// through the existing [`scope_into_outcome`] tail mapper, `Failed{reason}` keeps the reason
/// (`ScopeOutcome::Failed` carries a `String`, matching the launch-fail create-context string
/// surviving into the reconcile event).
#[cfg(feature = "autoresearch")]
fn scope_dispatch_into_outcome(dispatch: spec::TurnDispatch<engine::Scraped>) -> ScopeOutcome {
    match dispatch {
        spec::TurnDispatch::Launched => ScopeOutcome::Launched,
        spec::TurnDispatch::Collected(collected) => scope_into_outcome(collected),
        spec::TurnDispatch::Failed { reason } => ScopeOutcome::Failed(reason),
    }
}

/// The reconcile adopt-first pre-pass's PEEK: is there a `running` work-pod row for this
/// `(kind, issue_key)` whose pod can be adopted right now — already terminal, or vanished —
/// without blocking the single queue worker on a still-running turn? Folds
/// `find_running_work_pod` + [`turn_pod_adoptable`] into the one guard both the scope and
/// grounded pre-pass blocks repeated. `Some(row)` only when adoption is safe NOW; a still-running
/// orphan (or no orphan at all) is `None` — left for the shared pod-completion watch to re-drive
/// this key when the pod goes terminal.
#[cfg(feature = "autoresearch")]
pub(crate) async fn peek_running_adoptable(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: &dyn PodDispatcher,
    kind: &str,
    issue_key: &str,
) -> Result<Option<WorkPodRow>> {
    let Some(row) =
        crate::runs::work_pods::find_running_work_pod(db.pool(), kind, issue_key).await?
    else {
        return Ok(None);
    };
    let ns = dispatcher
        .pod_namespace(&row.cluster, &cfg.pod_namespace)
        .await?;
    if turn_pod_adoptable(dispatcher, &row.cluster, &ns, &row.pod_name).await {
        Ok(Some(row))
    } else {
        Ok(None)
    }
}

/// The adopt-only entry for a scope turn: if a `running` work-pod row exists for this issue,
/// re-enter the watch/collect on its existing pod and fold the result through the single shared
/// collection tail ([`crate::runs::workpod::spec::TurnSpec::adopt`]). `None` = no running row. Same
/// contract as [`adopt_grounded_turn`]: never renders, creates, or queues a pod.
///
/// Traced for the same reason as [`adopt_grounded_turn`]: reaching it means collecting a finished
/// scope turn, which is work worth a trace.
#[cfg(feature = "autoresearch")]
#[tracing::instrument(skip(db, cfg, dispatcher), fields(%issue_key))]
pub(crate) async fn adopt_scope_turn(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: Arc<dyn PodDispatcher>,
    issue_key: &str,
) -> Result<Option<ScopeOutcome>> {
    Ok(spec::ScopeSpec
        .adopt(db, cfg, dispatcher, issue_key)
        .await?
        .map(scope_into_outcome))
}

/// [`spec::TurnCollected`] → [`ScopeOutcome`]: `Failed` keeps the reason (`ScopeOutcome::Failed`
/// carries a `String`, unlike the grounded mapper's unit variant), `AlreadyCollected` maps straight
/// across.
#[cfg(feature = "autoresearch")]
fn scope_into_outcome(collected: spec::TurnCollected<engine::Scraped>) -> ScopeOutcome {
    match collected {
        spec::TurnCollected::Result { result, pod_name } => ScopeOutcome::Report {
            report: Box::new(result),
            pod_name,
        },
        spec::TurnCollected::Failed { reason } => ScopeOutcome::Failed(reason),
        spec::TurnCollected::AlreadyCollected => ScopeOutcome::AlreadyCollected,
    }
}

/// Prefer the kubelet-captured termination-message envelope for the scope report, falling back to
/// the marker log scrape (compat, exactly as [`collect_verdict`]). A parseable scope-report envelope
/// is authoritative; only an absent/unparseable/wrong-kind message reaches the marker scrape.
#[cfg(feature = "autoresearch")]
pub(crate) fn collect_scope_report(message: Option<&str>, logs: &str) -> Result<engine::Scraped> {
    if let Some(result) = message.and_then(|m| scope_report_from_termination(m, logs)) {
        return result;
    }
    parse_scope_report_logs(logs)
}

/// Decode a scope report from the termination message: `Some` once the message parses to a
/// scope-report envelope, `None` when it isn't our envelope so the caller falls back to the marker.
#[cfg(feature = "autoresearch")]
fn scope_report_from_termination(message: &str, logs: &str) -> Option<Result<engine::Scraped>> {
    let env: Envelope = serde_json::from_str(message.trim()).ok()?;
    if env.kind != EnvelopeKind::ScopeReport {
        return None;
    }
    Some(scope_report_from_envelope(env, logs))
}

/// Reconstruct the scope report from the kubelet-captured envelope: the report core rides the
/// termination message, but the pack + transcript are log markers, so they attach from the logs
/// exactly as [`parse_scope_report_logs`] does. `raw` is the report's own JSON (what the
/// `scope_reports` store keeps), matching the marker path where `raw` is the marker line body.
#[cfg(feature = "autoresearch")]
fn scope_report_from_envelope(env: Envelope, logs: &str) -> Result<engine::Scraped> {
    let raw = serde_json::to_string(&env.payload)
        .context("re-serializing the scope report from the termination envelope")?;
    let report = serde_json::from_value(env.payload)
        .context("parsing the scope report from the termination envelope")?;
    let (pack_tgz, pack_error) = parse_scope_pack_logs(logs);
    Ok(engine::Scraped {
        report,
        raw,
        transcript_gz: parse_scope_transcript_logs(logs),
        pack_tgz,
        pack_error,
    })
}

/// The Tier 1 artifacts manifest carried by a scope-report termination message, or empty when the
/// message is absent/unparseable/not our envelope (the old-engine marker path — no manifest, so the
/// uploaded artifacts are not consulted and the log-scraped payloads stand).
#[cfg(feature = "autoresearch")]
pub(crate) fn manifest_from_message(message: Option<&str>) -> Vec<ArtifactRef> {
    let Some(m) = message else {
        return Vec::new();
    };
    let Ok(env) = serde_json::from_str::<Envelope>(m.trim()) else {
        return Vec::new();
    };
    if env.kind != EnvelopeKind::ScopeReport {
        return Vec::new();
    }
    env.artifacts
}

/// Prefer the turn's uploaded artifacts over log-scraped payloads, validating each against its
/// manifest digest. The controller trusts the kubelet-authenticated manifest, then checks what the
/// turn uploaded against it, so a missing, undelivered, or digest-mismatched artifact is caught
/// without trusting the upload path at all.
///
/// A surviving scope's PACK is required: if the manifest lists it but the store can't hand back
/// the exact bytes, this returns `Err` with a loud reason (→ a NoReport that lands on the work_pods
/// row). The transcript is best-effort — a problem there is logged, not fatal, matching the marker
/// path's long-standing discipline (a garbled transcript never failed a report).
#[cfg(feature = "autoresearch")]
pub(crate) async fn apply_turn_artifacts(
    report: &mut engine::Scraped,
    manifest: &[ArtifactRef],
    blobs: &crate::runs::blob_store::BlobStore,
    pod: &str,
) -> Result<(), String> {
    let survived = report.survived();
    for art in manifest {
        match art.kind {
            ArtifactKind::ScopePack => match resolve_turn_artifact(blobs, pod, art).await {
                Ok(bytes) => {
                    report.pack_tgz = Some(bytes);
                    report.pack_error = None;
                }
                Err(problem) => {
                    // A dead proposal has no pack to deliver; only a survival's missing pack is fatal.
                    if survived {
                        return Err(format!(
                            "scope pack not recovered from the turn's upload: {problem}"
                        ));
                    }
                }
            },
            ArtifactKind::ScopeTranscript => match resolve_turn_artifact(blobs, pod, art).await {
                Ok(bytes) => report.transcript_gz = Some(bytes),
                Err(problem) => {
                    tracing::warn!(
                        pod,
                        %problem,
                        "scope transcript not recovered from the turn's upload (best-effort)"
                    );
                }
            },
            // A scope turn never uploads a loop run's evidence or (in R2) an otel-log; ignore any
            // stray entry.
            ArtifactKind::RunSession
            | ArtifactKind::RunFiles
            | ArtifactKind::RunCommits
            | ArtifactKind::OtelLog => {}
        }
    }
    Ok(())
}

#[cfg(feature = "autoresearch")]
const TURN_READ_RETRIES: u32 = 12;
#[cfg(feature = "autoresearch")]
const TURN_READ_DELAY: Duration = Duration::from_secs(10);

/// Resolve one manifest entry to the bytes the turn uploaded, validating the content digest. `Err` when the
/// pod marked it undelivered, no artifact is stored, or the stored digest doesn't match the
/// manifest.
#[cfg(feature = "autoresearch")]
async fn resolve_turn_artifact(
    blobs: &crate::runs::blob_store::BlobStore,
    pod: &str,
    art: &ArtifactRef,
) -> Result<Vec<u8>, String> {
    if !art.delivered {
        return Err(format!(
            "the manifest marks {} delivered:false (the pod's upload failed after retries)",
            art.kind
        ));
    }
    let owner = crate::runs::blob_store::ArtifactOwner::PodEvidence {
        pod: pod.to_string(),
    };
    let mut attempt = 0;
    let read = loop {
        let read = crate::runs::blob_store::get_artifact(blobs, &owner, art.kind.as_str()).await;
        match &read {
            Err(e)
                if e.is::<crate::runs::blob_store::objects::StorageUnavailable>()
                    && attempt < TURN_READ_RETRIES =>
            {
                attempt += 1;
                tracing::warn!(
                    pod,
                    attempt,
                    error = format!("{e:#}"),
                    "reading a turn's upload, retrying"
                );
                tokio::time::sleep(TURN_READ_DELAY).await;
            }
            _ => break read,
        }
    };
    let payload = read
        .map_err(|e| format!("reading the uploaded {}: {e:#}", art.kind))?
        .ok_or_else(|| format!("the turn uploaded no {}", art.kind))?;
    let digest = content_digest(&payload.data);
    if digest != art.digest {
        return Err(format!(
            "{} digest {digest} != manifest {} (integrity mismatch)",
            art.kind, art.digest
        ));
    }
    Ok(payload.data)
}

/// Seconds elapsed since an RFC3339 `…Z` stamp (the ledger's format), for observing how long a
/// queued turn waited before it drained. Never negative (a clock skew clamps to zero).
#[cfg(feature = "autoresearch")]
pub(crate) fn elapsed_secs_since(ts: &str) -> Result<f64> {
    let then = parse_ts(ts)?;
    Ok(std::time::SystemTime::now()
        .duration_since(then)
        .unwrap_or(Duration::ZERO)
        .as_secs_f64())
}

/// A turn's wall-clock duration at collection, from its running row's `created_at` dispatch stamp —
/// the turn-duration metric's source now that collection is out-of-band (the start isn't on this
/// stack). A skewed or unparseable stamp yields 0 rather than a bogus negative/huge sample.
#[cfg(feature = "autoresearch")]
pub(crate) fn turn_age_secs(created_at: &str) -> f64 {
    elapsed_secs_since(created_at).unwrap_or(0.0)
}
