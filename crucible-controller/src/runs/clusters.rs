//! Shared per-cluster kube clients for hub-spoke dispatch.
//!
//! One client per target cluster, built on first use and cloned by every caller
//! (`kube::Client` clones share one connection stack). The hub is the ambient in-cluster
//! identity; spokes are kubeconfigs mounted under a clusters directory:
//!
//! ```text
//! <clusters_dir>/<cluster-name>/kubeconfig
//! ```
//!
//! A spoke kubeconfig must authenticate via `token_file`, not an inline `token`: kube-client
//! re-reads the file at least once a minute, which is required for a projected,
//! kubelet-rotated ServiceAccount token to keep working after rotation. The chart mounts the
//! projected token next to the kubeconfig. The kubeconfig's context namespace is also used as
//! the spoke's loop-pod namespace.

#![allow(clippy::disallowed_macros)]

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::Arc;

/// The reserved cluster name for the controller's own cluster.
pub const HUB_CLUSTER: &str = "hub";

/// Resolves a personal dispatch target (`personal:<secret id>`) to its kubeconfig YAML: look the
/// secret up by the id inside the target name and read its current bytes with the hub's Vault
/// identity.
///
/// The bytes come out of Vault and are handed straight to `kube`'s in-memory kubeconfig parser —
/// they are never written to the controller's disk, and never leave through a run API. Deleting the
/// registry row is the revocation: the lookup misses, the resolver answers `None`, and
/// [`ClusterClients::evict`] drops whatever client the target had cached.
pub struct RegistryKubeconfigs {
    pool: sqlx::PgPool,
    vault: Arc<crate::secrets::vault::VaultClient>,
}

impl RegistryKubeconfigs {
    pub fn new(pool: sqlx::PgPool, vault: Arc<crate::secrets::vault::VaultClient>) -> Self {
        RegistryKubeconfigs { pool, vault }
    }

    async fn kubeconfig(&self, target: &str) -> Result<Option<String>> {
        let Some(id) = personal_secret_id(target) else {
            return Ok(None);
        };
        let Some(secret) = crate::secrets::store::get(&self.pool, id).await? else {
            return Ok(None);
        };
        // The kind and consumer are re-checked at resolution, not just at listing: a row whose
        // kind was changed out from under a pinned target must stop resolving, not keep working.
        if secret.kind != crate::secrets::SecretKind::Kubeconfig
            || secret.consumer != crate::secrets::ConsumerClass::Hub
        {
            bail!(
                "secret {} is not a hub-consumed kubeconfig, so it is not a dispatch target",
                secret.name
            );
        }
        let owner = secret.owner.clone();
        let name = secret.name.to_string();
        let (value, version) = crate::secrets::read::current_value(&self.vault, &secret).await?;
        let mut conn = self.pool.acquire().await?;
        crate::secrets::store::audit(
            &mut conn,
            &crate::secrets::store::NewAudit {
                secret_id: Some(id),
                secret_name: &name,
                owner: &owner,
                action: crate::secrets::AuditAction::HubRead,
                actor: None,
                subject: None,
                detail: Some(&format!("dispatch target resolved at version {version}")),
            },
        )
        .await?;
        Ok(Some(value))
    }
}

/// The shared client registry; clients are built lazily. Shared via [`std::sync::Arc`].
pub struct ClusterClients {
    clusters_dir: Option<PathBuf>,
    cache: moka::future::Cache<String, kube::Client>,
    /// How a `personal:` target's kubeconfig is fetched. `None` on a deployment with no secrets
    /// registry, where personal targets cannot exist at all.
    personal: Option<RegistryKubeconfigs>,
    metrics: Option<crate::metrics::Metrics>,
}

impl ClusterClients {
    pub fn new(clusters_dir: Option<PathBuf>) -> Self {
        Self {
            clusters_dir,
            cache: moka::future::Cache::builder().build(),
            personal: None,
            metrics: None,
        }
    }

    pub fn with_metrics(mut self, metrics: crate::metrics::Metrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Install the personal-target resolver. Separate from [`ClusterClients::new`] because the
    /// registry it reads needs a database pool and a Vault client, neither of which exists when the
    /// shared clients are first built.
    pub fn with_personal(mut self, personal: RegistryKubeconfigs) -> Self {
        self.personal = Some(personal);
        self
    }

    /// Forget a target's cached client, so the next caller rebuilds it. Called when a personal
    /// target is revoked or its kubeconfig rotated: without this, a cached client would keep
    /// working off credentials the registry no longer holds.
    pub async fn evict(&self, cluster: &str) {
        self.cache.invalidate(cluster).await;
    }

    /// The client for `cluster`, building and caching it on first use. Concurrent first uses
    /// share one build.
    pub async fn client(&self, cluster: &str) -> Result<kube::Client> {
        self.cache
            .try_get_with_by_ref(cluster, async {
                crate::install_crypto_provider();
                let config = match personal_secret_id(cluster) {
                    Some(_) => self.personal_config(cluster).await?,
                    None => self.target(cluster)?.config().await.with_context(|| {
                        format!("building the kube client for cluster `{cluster}`")
                    })?,
                };
                crate::runs::kube_telemetry::client(config, cluster, self.metrics.as_ref())
                    .with_context(|| format!("building the kube client for `{cluster}`"))
            })
            .await
            .map_err(|e: std::sync::Arc<anyhow::Error>| anyhow::anyhow!("{e:#}"))
    }

    /// Whether the controller has a client of its own for `cluster`: the hub, a personal target, or
    /// a clusters-directory entry carrying a kubeconfig.
    pub fn reaches(&self, cluster: &str) -> bool {
        personal_secret_id(cluster).is_some() || self.names().iter().any(|n| n == cluster)
    }

    /// Every connected cluster: `hub`, then each clusters-directory entry that carries a
    /// kubeconfig, sorted. Directory presence is the registration — the same rule `target`
    /// resolves by.
    pub fn names(&self) -> Vec<String> {
        let mut names = vec![HUB_CLUSTER.to_string()];
        if let Some(dir) = &self.clusters_dir
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            let mut spokes: Vec<String> = entries
                .flatten()
                .filter(|e| e.path().join("kubeconfig").is_file())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            spokes.sort();
            names.extend(spokes);
        }
        names
    }

    /// Resolve a personal target's connection config from its Vault-held kubeconfig. The YAML is parsed in
    /// memory and the resolved context's namespace becomes the target's namespace, exactly as a
    /// mounted spoke's does — a personal target is scoped to the namespace its owner pointed at,
    /// never to a namespace a launch names.
    async fn personal_config(&self, cluster: &str) -> Result<kube::Config> {
        let Some(resolver) = &self.personal else {
            bail!(
                "dispatch target `{cluster}` is a personal cluster credential, and this deployment \
                 has no secrets registry to resolve one"
            );
        };
        let Some(yaml) = resolver.kubeconfig(cluster).await? else {
            bail!("dispatch target `{cluster}` is no longer registered");
        };
        let parsed = kube::config::Kubeconfig::from_yaml(&yaml)
            .with_context(|| format!("parsing the kubeconfig for `{cluster}`"))?;
        kube::Config::from_custom_kubeconfig(parsed, &Default::default())
            .await
            .with_context(|| format!("resolving the kubeconfig for `{cluster}`"))
    }

    /// The loop-pod namespace on `cluster`: the hub uses the controller's configured
    /// `pod_namespace`; a spoke uses the namespace declared by its kubeconfig's context.
    pub async fn pod_namespace(&self, cluster: &str, hub_namespace: &str) -> Result<String> {
        if cluster == HUB_CLUSTER {
            return Ok(hub_namespace.to_string());
        }
        Ok(self.client(cluster).await?.default_namespace().to_string())
    }

    /// `cluster`'s platform: what `profile` states for it, else what its API server serves.
    pub async fn platform(
        &self,
        profile: &crucible::deploy::DeployProfile,
        cluster: &str,
    ) -> Result<forge::fleet::Platform> {
        if let Some(stated) = profile.platform(cluster) {
            return Ok(stated);
        }
        let groups = self
            .client(cluster)
            .await?
            .list_api_groups()
            .await
            .with_context(|| format!("listing the API groups of `{cluster}`"))?;
        Ok(platform_of(groups.groups.iter().map(|g| g.name.as_str())))
    }

    fn target(&self, cluster: &str) -> Result<forge::kube::KubeTarget> {
        if cluster == HUB_CLUSTER {
            return Ok(forge::kube::KubeTarget::Ambient);
        }
        let Some(dir) = &self.clusters_dir else {
            bail!(
                "cluster `{cluster}` requested but no clusters directory is configured \
                 (set CONTROLLER_CLUSTERS_DIR)"
            );
        };
        let path = dir.join(cluster).join("kubeconfig");
        if !path.is_file() {
            bail!(
                "cluster `{cluster}` has no kubeconfig at {} — every non-hub cluster needs one \
                 mounted there",
                path.display()
            );
        }
        Ok(forge::kube::KubeTarget::Kubeconfig {
            path: Some(path),
            context: None,
            proxy_url: None,
        })
    }
}

/// The API group only OpenShift serves: its SecurityContextConstraints.
const OPENSHIFT_GROUP: &str = "security.openshift.io";

/// The distribution a cluster serving the API `groups` runs.
pub fn platform_of<'a>(groups: impl IntoIterator<Item = &'a str>) -> forge::fleet::Platform {
    match groups.into_iter().any(|g| g == OPENSHIFT_GROUP) {
        true => forge::fleet::Platform::Openshift,
        false => forge::fleet::Platform::Kubernetes,
    }
}

/// The prefix every personal target's name carries. It is not a legal cluster directory entry, so
/// a personal name can never collide with a mounted spoke, and a stored `issues.dispatch_target`
/// says which resolver owns it by inspection.
pub const PERSONAL_PREFIX: &str = "personal:";

/// The personal target name for a registered kubeconfig secret. The secret id, not the secret name:
/// ids are stable across a rename and say nothing about who registered them.
pub fn personal_name(secret_id: &str) -> String {
    format!("{PERSONAL_PREFIX}{secret_id}")
}

/// The secret id inside a personal target name, or `None` for a shared cluster.
pub fn personal_secret_id(target: &str) -> Option<&str> {
    target.strip_prefix(PERSONAL_PREFIX)
}

#[cfg(test)]
mod tests {
    use crate::runs::clusters::*;

    #[test]
    fn a_cluster_with_a_kubeconfig_is_reached_directly_even_when_it_also_pushes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ocp")).unwrap();
        std::fs::write(dir.path().join("ocp/kubeconfig"), "apiVersion: v1\n").unwrap();
        std::fs::create_dir_all(dir.path().join("pushonly")).unwrap();
        let clients = ClusterClients::new(Some(dir.path().to_path_buf()));
        assert!(clients.reaches("hub"));
        assert!(clients.reaches("ocp"));
        assert!(
            !clients.reaches("pushonly"),
            "a directory without a kubeconfig is no client"
        );
        assert!(!clients.reaches("elsewhere"));
        assert!(!ClusterClients::new(None).reaches("ocp"));
    }

    #[tokio::test]
    async fn unknown_cluster_without_dir_errors() {
        let cc = ClusterClients::new(None);
        let err = cc
            .client("wharf")
            .await
            .err()
            .expect("no client")
            .to_string();
        assert!(err.contains("no clusters directory"), "{err}");
    }

    #[tokio::test]
    async fn unknown_cluster_with_dir_names_the_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let cc = ClusterClients::new(Some(dir.path().to_path_buf()));
        let err = cc
            .client("wharf")
            .await
            .err()
            .expect("no client")
            .to_string();
        assert!(err.contains("wharf/kubeconfig"), "{err}");
    }

    #[tokio::test]
    async fn names_lists_hub_then_sorted_spokes_with_kubeconfigs() {
        let dir = tempfile::tempdir().unwrap();
        for spoke in ["wharf", "pike"] {
            let d = dir.path().join(spoke);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("kubeconfig"), "x").unwrap();
        }
        // A directory without a kubeconfig is not a cluster.
        std::fs::create_dir_all(dir.path().join("scratch")).unwrap();
        let cc = ClusterClients::new(Some(dir.path().to_path_buf()));
        assert_eq!(cc.names(), vec!["hub", "pike", "wharf"]);
        assert_eq!(ClusterClients::new(None).names(), vec!["hub"]);
    }

    #[tokio::test]
    async fn hub_namespace_passes_through() {
        let cc = ClusterClients::new(None);
        let ns = cc.pod_namespace(HUB_CLUSTER, "autoresearch").await.unwrap();
        assert_eq!(ns, "autoresearch");
    }

    #[tokio::test]
    async fn spoke_namespace_comes_from_the_kubeconfig_context() {
        let dir = tempfile::tempdir().unwrap();
        let spoke = dir.path().join("wharf");
        std::fs::create_dir_all(&spoke).unwrap();
        // kube-client reads the token file when it builds the client, so the fixture needs real
        // bytes there — the same projected-token file the chart mounts next to the kubeconfig.
        let token = spoke.join("token");
        std::fs::write(&token, "fake-projected-token").unwrap();
        std::fs::write(
            spoke.join("kubeconfig"),
            format!(
                r#"
apiVersion: v1
kind: Config
clusters:
  - name: wharf
    cluster: {{ server: "https://wharf.example:6443" }}
users:
  - name: fed
    user: {{ tokenFile: {} }}
contexts:
  - name: wharf
    context: {{ cluster: wharf, user: fed, namespace: crucible-loops }}
current-context: wharf
"#,
                token.display()
            ),
        )
        .unwrap();
        let cc = ClusterClients::new(Some(dir.path().to_path_buf()));
        let ns = cc.pod_namespace("wharf", "autoresearch").await.unwrap();
        assert_eq!(ns, "crucible-loops");
    }

    /// A cluster serving OpenShift's SCC group is OpenShift; anything else is Kubernetes.
    #[test]
    fn the_platform_is_what_the_api_server_serves() {
        use forge::fleet::Platform;
        assert_eq!(
            platform_of(["apps", "security.openshift.io", "route.openshift.io"]),
            Platform::Openshift
        );
        assert_eq!(
            platform_of(["apps", "kueue.x-k8s.io"]),
            Platform::Kubernetes
        );
        assert_eq!(platform_of([]), Platform::Kubernetes);
    }
}
