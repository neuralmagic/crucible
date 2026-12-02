//! `crucible deploy`: crucible renders its own deployment instead of hand-writing the loop-pod /
//! RBAC YAML. The renderer projects the *manifest* (the run: components, broker, judge, world,
//! `[deploy]` targets) + a thin per-cluster *deploy profile* (the environment: namespaces, secret
//! names, resources, the loop image, generic hook/gate env), resolving image tags to digests.
//!
//! `render` emits the YAML for review/gitops (the default, the renderer stays declarative); `apply`
//! is a thin convenience that pipes it through `kubectl apply -f -` (same emit-vs-apply split as
//! engine-side build-vs-deploy). Both a composite manifest and a plain single-domain manifest render,
//! a single domain is a degenerate composite of one component, so it needs its own `[deploy]` block
//! naming that one target (see [`render::RenderInput::from_manifest`]).

pub mod buildit_cache;
pub mod cluster_link;
mod controller;
pub mod kueue;
pub mod podman_kueue;
pub mod profile;
pub mod render;
pub mod servers;
pub mod spire;

pub use profile::DeployProfile;
pub use render::{
    DigestResolver, MANAGED_BY_LABEL, PACK_TARBALL_KEY, PackDelivery, PackPath, PackPathError,
    PlaybookLaunch, RUN_INPUTS_KEY, RegistryDigests, RenderOpts, RerunLaunch, TurnKind, TurnOpts,
    render_turn,
};

use crate::manifest::{self, CompositeManifest, Manifest};
use anyhow::{Context, Result};
use render::RenderInput;
use std::path::Path;

/// Render the deployment YAML for a manifest (composite or single-domain) + a deploy profile:
/// the library form of `crucible deploy render` (`deploy apply` server-side applies the same
/// YAML). Reads only the manifest, its pack dir, the profile, and its fleet file; image pinning
/// happens through [`RenderOpts::digests`] or not at all.
#[tracing::instrument(skip_all, fields(manifest = %manifest_path.display(), pinned = opts.digests.is_some()), err)]
pub fn render_yaml(manifest_path: &Path, profile_path: &Path, opts: &RenderOpts) -> Result<String> {
    let manifest_dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let manifest_file = manifest_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("manifest path has a file name")?;
    let profile = DeployProfile::load_with_fleet(profile_path, opts.clusters_file.as_deref())?;

    if manifest::is_composite(manifest_path) {
        let composite = CompositeManifest::load(manifest_path)?;
        let mut input = RenderInput::from_composite(&composite, manifest_dir)?;
        if let Some(pack) = &opts.pack {
            input.name = &pack.run_name;
        }
        render::render(input, manifest_dir, manifest_file, &profile, opts)
    } else {
        let variant = opts.playbook.as_ref().and_then(|p| p.variant.as_ref());
        let manifest = Manifest::load_variant(manifest_path, variant)?;
        if manifest.is_task() {
            eprintln!(
                "[crucible deploy] WARNING: task mode: no [judge] — this pod keeps and \
                 publishes every completed turn unscored"
            );
        }
        let staged: Vec<&str> = opts
            .pack
            .iter()
            .flat_map(|pack| pack.inputs.keys())
            .map(|path| path.as_str())
            .collect();
        manifest::ensure_injects_resolve(&manifest, manifest_dir, &staged)?;
        let name = match &opts.pack {
            Some(pack) => pack.run_name.as_str(),
            None => manifest_dir
                .file_name()
                .and_then(|n| n.to_str())
                .context("manifest dir has a name")?,
        };
        let input = match opts.playbook {
            Some(_) => RenderInput::from_playbook_manifest(&manifest, name),
            None => RenderInput::from_manifest(&manifest, name)?,
        };
        render::render(input, manifest_dir, manifest_file, &profile, opts)
    }
}

/// Emit the rendered YAML to stdout (review / gitops / `kubectl apply -f -` by hand).
pub fn render_cmd(manifest_path: &Path, profile_path: &Path, opts: &RenderOpts) -> Result<()> {
    let yaml = render_yaml(manifest_path, profile_path, opts)?;
    print!("{yaml}");
    Ok(())
}

/// Render then server-side apply via the typed kube client (no `kubectl`). The renderer stays
/// declarative; applying is the thin wrapper.
pub fn apply_cmd(manifest_path: &Path, profile_path: &Path, opts: &RenderOpts) -> Result<()> {
    let yaml = render_yaml(manifest_path, profile_path, opts)?;
    forge::kube::apply_yaml(&yaml).context("applying the rendered deployment")
}

/// Render the outer-loop controller's Deployment/PVC/Service/RBAC from the profile's `[controller]`
/// table alone, there is no per-run manifest, the controller watches many repos.
///
/// Deprecated: the `crucible-controller` Helm chart is the canonical packaging path now. Kept this
/// release for existing profile-native gitops; slated for removal.
pub fn render_controller_yaml(profile_path: &Path, opts: &RenderOpts) -> Result<String> {
    let profile = DeployProfile::load(profile_path)?;
    controller::render(&profile, opts)
}

/// Emit the rendered controller YAML to stdout.
pub fn render_controller_cmd(profile_path: &Path, opts: &RenderOpts) -> Result<()> {
    let yaml = render_controller_yaml(profile_path, opts)?;
    print!("{yaml}");
    Ok(())
}

/// Render one grounded-rank turn pod from a deploy profile + the per-turn issue/repo/sandbox, and
/// emit it to stdout. The controller shells this (the `PodDispatcher` subprocess render pattern),
/// then stamps the work-pod labels + its ownerReference before creating the pod.
pub fn render_turn_cmd(profile_path: &Path, opts: &render::TurnOpts) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    let yaml = render_turn(&profile, opts)?;
    print!("{yaml}");
    Ok(())
}

/// Emit the crucible-kueue server's YAML, rendered from the profile's `[kueue]` table.
pub fn render_kueue_cmd(
    profile_path: &Path,
    opts: &RenderOpts,
    target: &kueue::KueueTarget,
) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    print!("{}", kueue::render(&profile, opts, target)?);
    Ok(())
}

/// Render the crucible-kueue server then server-side apply it.
pub fn apply_kueue_cmd(
    profile_path: &Path,
    opts: &RenderOpts,
    target: &kueue::KueueTarget,
) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    let yaml = kueue::render(&profile, opts, target)?;
    forge::kube::apply_yaml(&yaml).context("applying the rendered crucible-kueue deployment")
}

pub fn render_podman_kueue_cmd(profile_path: &Path, opts: &RenderOpts, issuer: &str) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    print!("{}", podman_kueue::render(&profile, opts, issuer)?);
    Ok(())
}

pub fn apply_podman_kueue_cmd(profile_path: &Path, opts: &RenderOpts, issuer: &str) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    let yaml = podman_kueue::render(&profile, opts, issuer)?;
    forge::kube::apply_yaml(&yaml).context("applying the rendered crucible-podman-kueue deployment")
}

/// Emit the shared buildit cache's YAML, rendered from the profile's `[buildit.cache]` table.
pub fn render_buildit_cache_cmd(profile_path: &Path, opts: &RenderOpts) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    print!("{}", buildit_cache::render(&profile, opts)?);
    Ok(())
}

/// Render the shared buildit cache then server-side apply it.
pub fn apply_buildit_cache_cmd(profile_path: &Path, opts: &RenderOpts) -> Result<()> {
    let profile = DeployProfile::load(profile_path)?;
    let yaml = buildit_cache::render(&profile, opts)?;
    forge::kube::apply_yaml(&yaml).context("applying the rendered buildit cache")
}

/// Emit the controller's `OAuthClient` for `cluster`, from the profile's `[cluster_link]` table. It
/// is cluster-scoped on `cluster`, so it is never applied from here.
pub fn render_cluster_link_cmd(
    profile_path: &Path,
    clusters_file: Option<&Path>,
    cluster: &str,
    issuer: Option<&str>,
) -> Result<()> {
    let profile = DeployProfile::load_with_fleet(profile_path, clusters_file)?;
    print!("{}", cluster_link::render(&profile, cluster, issuer)?);
    Ok(())
}

/// Render the controller then server-side apply it (same emit-vs-apply split as the run's `deploy apply`).
pub fn apply_controller_cmd(profile_path: &Path, opts: &RenderOpts) -> Result<()> {
    let yaml = render_controller_yaml(profile_path, opts)?;
    forge::kube::apply_yaml(&yaml).context("applying the rendered controller deployment")
}
