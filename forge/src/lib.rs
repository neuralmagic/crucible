//! OCI registry auth, cluster-side image builds, fleet cluster wiring, GitHub Actions dispatch,
//! and typed Kubernetes operations shared by `crucible` and `crucible-controller`.

use std::path::PathBuf;

pub mod build;
pub mod buildah;
pub mod fleet;
pub mod github;
pub mod kube;
pub mod oci;
pub mod spec;

const DEFAULT_STORAGE_ROOT: &str = "/var/lib/forge";

pub fn storage_root() -> PathBuf {
    PathBuf::from(
        std::env::var("FORGE_STORAGE_ROOT").unwrap_or_else(|_| DEFAULT_STORAGE_ROOT.to_string()),
    )
}
