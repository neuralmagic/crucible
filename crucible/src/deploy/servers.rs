//! The MCP servers that take agent tokens, as the deploy profile describes them: what each is
//! called, where it is, which clusters' runs get it, what a token for it must carry, and what bounds
//! it. `[kueue]`, `[buildit]` and each `[[agent_servers]]` entry describe one; the issuer and
//! dispatch read only these descriptions.

use crate::deploy::profile::{BuilditCacheCfg, DeployProfile};
use crucible_contract::agent_servers::{
    BuilderPods, BuilditSite, GitSite, JiraSite, LocalServer, NotServerName, ServerName,
    SharedCache, Transport,
};
use crucible_contract::oauth::Scope;
use std::collections::BTreeMap;

/// One MCP server that takes agent tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSpec {
    pub name: ServerName,
    /// The canonical MCP URL, a token's `aud`.
    pub url: String,
    /// The scopes its tokens are minted with.
    pub scopes: Vec<String>,
    /// The dispatch clusters whose runs get the server.
    pub clusters: Vec<String>,
    /// The namespaces a token for the server names, the first as the default. Empty: none.
    pub namespaces: Vec<String>,
    pub hosting: Hosting,
    /// The namespace the controller writes a run's own pull secrets into, for the server to copy
    /// beside the run's workloads (`[kueue] run_pull_secrets`); none, it takes none.
    pub pull_secret_namespace: Option<String>,
    /// What bounds it beyond its scopes, as the run page shows it.
    pub limits: BTreeMap<String, String>,
}

/// The registry credentials a run brings, from its pack's `[buildit]` and `[kueue]` tables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunRegistries {
    pub push: Option<RunPush>,
    pub pull_secrets: Vec<RunPullSecret>,
}

/// Where a run's buildit pushes, over the profile's push repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPush {
    pub repo: String,
    /// The file in the loop pod that holds the authfile.
    pub authfile: String,
}

/// A pull Secret the controller writes for one run, and the images it pulls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPullSecret {
    /// The Secret's name in the server's pull secret namespace.
    pub name: String,
    /// A registry host, or a host/path prefix.
    pub registry: String,
}

impl std::fmt::Display for RunPullSecret {
    /// `name=registry`, as crucible-kueue's `--pull-secret` reads one.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}={}", self.name, self.registry)
    }
}

const PUSH_REPO_LIMIT: &str = "push_repo";
const PULL_SECRETS_LIMIT: &str = "pull_secrets";

/// Where a server runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hosting {
    /// Somewhere sandboxes reach over the network.
    Remote,
    /// `buildit mcp` in the loop pod, building in `namespace`, submitting to Kueue's `queue`, and
    /// pushing to `push_repo` only.
    Buildit {
        namespace: String,
        queue: Option<String>,
        push_repo: Option<String>,
        /// The file in the loop pod that holds a run's own push authfile; none, the loop pod's.
        push_authfile: Option<String>,
        /// Where it fetches the agent issuer's keys, when not from the issuer itself.
        run_jwks_uri: Option<url::Url>,
        /// What it runs with on each of the server's clusters.
        sites: BTreeMap<String, ClusterSite>,
    },
    /// `crucible-git serve` in the loop pod.
    Git {
        /// Where it fetches the agent issuer's keys, when not from the issuer itself.
        run_jwks_uri: Option<url::Url>,
    },
    Jira {
        run_jwks_uri: Option<url::Url>,
    },
}

/// buildit on one cluster: its builder pods, and the shared cache there if there is one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterSite {
    pub builders: BuilderPods,
    pub cache: Option<SharedCache>,
}

impl ServerSpec {
    /// Whether runs on `cluster` get this server.
    pub fn serves(&self, cluster: &str) -> bool {
        self.clusters.iter().any(|c| c == cluster)
    }

    /// Where the server runs, as a loop pod on `cluster` is told, trusting `issuer`, the
    /// controller's agent issuer.
    pub fn transport(&self, issuer: &str, cluster: &str) -> Result<Transport, url::ParseError> {
        Ok(match &self.hosting {
            Hosting::Remote => Transport::Remote,
            Hosting::Buildit {
                namespace,
                queue,
                push_repo,
                push_authfile,
                run_jwks_uri,
                sites,
            } => {
                let jwks = crate::deploy::profile::jwks_uri(issuer, run_jwks_uri.as_ref())?;
                let site = sites.get(cluster).cloned().unwrap_or_default();
                Transport::Local(LocalServer::Buildit(Box::new(BuilditSite {
                    run_issuer: format!("{issuer}={jwks}"),
                    namespace: namespace.clone(),
                    push_repo: push_repo.clone(),
                    push_authfile: push_authfile.clone(),
                    queue: queue.clone(),
                    builders: site.builders,
                    cache: site.cache,
                })))
            }
            Hosting::Git { run_jwks_uri } => {
                let jwks = crate::deploy::profile::jwks_uri(issuer, run_jwks_uri.as_ref())?;
                Transport::Local(LocalServer::Git(Box::new(GitSite {
                    run_issuer: format!("{issuer}={jwks}"),
                })))
            }
            Hosting::Jira { run_jwks_uri } => {
                let jwks = crate::deploy::profile::jwks_uri(issuer, run_jwks_uri.as_ref())?;
                Transport::Local(LocalServer::Jira(Box::new(JiraSite {
                    run_issuer: format!("{issuer}={jwks}"),
                })))
            }
        })
    }

    /// This server as a run that brings `registries` gets it: buildit pushes where the run says,
    /// and a server that takes run pull secrets lists the run's.
    pub fn for_run(&self, registries: &RunRegistries) -> ServerSpec {
        let mut spec = self.clone();
        if let (
            Hosting::Buildit {
                push_repo,
                push_authfile,
                ..
            },
            Some(push),
        ) = (&mut spec.hosting, &registries.push)
        {
            *push_repo = Some(push.repo.clone());
            *push_authfile = Some(push.authfile.clone());
            spec.limits
                .insert(PUSH_REPO_LIMIT.to_string(), push.repo.clone());
        }
        if spec.pull_secret_namespace.is_some() && !registries.pull_secrets.is_empty() {
            let own = registries.pull_secrets.iter().map(ToString::to_string);
            let all: Vec<String> = spec
                .limits
                .remove(PULL_SECRETS_LIMIT)
                .into_iter()
                .chain(own)
                .collect();
            spec.limits
                .insert(PULL_SECRETS_LIMIT.to_string(), all.join(","));
        }
        spec
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum JiraScopeError {
    #[error("pack declares [jira], but cluster {cluster:?} has no [jira] server configured")]
    NotConfigured { cluster: String },
    #[error(
        "pack requests Jira scope {requested:?}, which is outside the cluster's allowed scopes ({allowed})"
    )]
    Disallowed { requested: String, allowed: String },
}

pub fn narrow_jira_scopes(
    servers: Vec<ServerSpec>,
    cluster: &str,
    requested: Option<&[String]>,
) -> Result<Vec<ServerSpec>, JiraScopeError> {
    let Some(req) = requested else {
        return Ok(servers
            .into_iter()
            .filter(|s| !matches!(s.hosting, Hosting::Jira { .. }))
            .collect());
    };
    let mut found = false;
    let mut out = Vec::with_capacity(servers.len());
    for mut spec in servers {
        if matches!(spec.hosting, Hosting::Jira { .. }) && spec.serves(cluster) {
            found = true;
            let mut narrowed = Vec::new();
            for scope in req {
                if !spec.scopes.iter().any(|allowed| allowed == scope) {
                    return Err(JiraScopeError::Disallowed {
                        requested: scope.clone(),
                        allowed: spec.scopes.join(", "),
                    });
                }
                if !narrowed.iter().any(|s| s == scope) {
                    narrowed.push(scope.clone());
                }
            }
            spec.scopes = narrowed;
        }
        out.push(spec);
    }
    if !found {
        return Err(JiraScopeError::NotConfigured {
            cluster: cluster.to_string(),
        });
    }
    Ok(out)
}

/// An MCP resource people's clients may get tokens for, on one cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeopleResource {
    /// The URL people's clients reach it at, a person's token's `aud`.
    pub url: String,
    pub cluster: String,
    pub scopes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ServerSpecError {
    #[error(transparent)]
    Name(#[from] NotServerName),
    #[error("agent server {name}'s URL {url:?} is not an http(s) URL with a host")]
    Url { name: ServerName, url: String },
    #[error("an agent server may not be named broker: its gateway provider would be the broker's")]
    Broker,
    #[error("two agent servers are named {0}")]
    DuplicateName(ServerName),
    #[error(
        "people would reach {url} on clusters {first} and {second}; a person's token names its \
         cluster by its URL, so give each cluster its own ([kueue] people_urls for crucible-kueue)"
    )]
    PeopleUrlTwice {
        url: String,
        first: String,
        second: String,
    },
    #[error("[kueue] people_urls names cluster {0}, which is not one of [kueue] clusters")]
    PeopleUrlCluster(String),
    #[error("[buildit] cluster_builders names cluster {0}, which is not one of [buildit] clusters")]
    BuilderCluster(String),
    #[error("[buildit.cache] clusters names cluster {0}, which is not one of [buildit] clusters")]
    CacheCluster(String),
    #[error("agent servers {first} and {second} both serve {url} on cluster {cluster}")]
    DuplicateUrl {
        first: ServerName,
        second: ServerName,
        url: String,
        cluster: String,
    },
}

fn namespace_limit(namespaces: &[String]) -> BTreeMap<String, String> {
    match namespaces.is_empty() {
        true => BTreeMap::new(),
        false => BTreeMap::from([("namespace".to_string(), namespaces.join(","))]),
    }
}

impl DeployProfile {
    /// Every MCP server the profile describes. Names are unique, and no two servers share a URL
    /// on a cluster.
    pub fn agent_servers(&self) -> Result<Vec<ServerSpec>, ServerSpecError> {
        let mut servers = Vec::new();
        if let Some(k) = &self.kueue {
            let namespaces: Vec<String> = k
                .workload_namespaces
                .iter()
                .map(ToString::to_string)
                .collect();
            let mut limits = namespace_limit(&namespaces);
            if !k.pull_secrets.is_empty() {
                limits.insert(PULL_SECRETS_LIMIT.to_string(), k.pull_secrets.join(","));
            }
            servers.push(ServerSpec {
                name: ServerName::parse("kueue")?,
                url: k.url(),
                scopes: [Scope::KueueRead.as_str(), Scope::KueueSubmit.as_str()]
                    .map(String::from)
                    .to_vec(),
                clusters: k.clusters.clone(),
                namespaces,
                hosting: Hosting::Remote,
                pull_secret_namespace: k.run_pull_secrets.then(|| k.namespace.to_string()),
                limits,
            });
        }
        if let Some(b) = &self.buildit {
            if let Some(stray) = b.cluster_builders.keys().find(|c| !b.serves(c)) {
                return Err(ServerSpecError::BuilderCluster(stray.clone()));
            }
            if let Some(cache) = &b.cache
                && let Some(stray) = cache.clusters.iter().find(|c| !b.serves(c))
            {
                return Err(ServerSpecError::CacheCluster(stray.clone()));
            }
            let cache_on = |cluster: &String| {
                let cache = b.cache.as_ref().filter(|c| c.clusters.contains(cluster))?;
                Some(SharedCache {
                    url: BuilditCacheCfg::url(&self.cluster.loop_namespace),
                    writers: cache.writers,
                })
            };
            servers.push(ServerSpec {
                name: ServerName::parse("buildit")?,
                url: b.url(),
                scopes: [Scope::BuilditRead.as_str(), Scope::BuilditBuild.as_str()]
                    .map(String::from)
                    .to_vec(),
                clusters: b.clusters.clone(),
                namespaces: Vec::new(),
                hosting: Hosting::Buildit {
                    namespace: b.namespace.to_string(),
                    queue: b.queue.as_ref().map(ToString::to_string),
                    push_repo: b.push_repo.clone(),
                    push_authfile: None,
                    run_jwks_uri: b.run_jwks_uri.clone(),
                    sites: b
                        .clusters
                        .iter()
                        .map(|c| {
                            let site = ClusterSite {
                                builders: b.builders_on(c),
                                cache: cache_on(c),
                            };
                            (c.clone(), site)
                        })
                        .collect(),
                },
                pull_secret_namespace: None,
                limits: [
                    (PUSH_REPO_LIMIT, b.push_repo.clone()),
                    ("queue", b.queue.as_ref().map(ToString::to_string)),
                ]
                .into_iter()
                .filter_map(|(k, v)| Some((k.to_string(), v?)))
                .collect(),
            });
        }
        if let Some(g) = &self.git {
            servers.push(ServerSpec {
                name: ServerName::parse("git")?,
                url: g.url(),
                scopes: Scope::GIT.map(|s| s.as_str().to_string()).to_vec(),
                clusters: g.clusters.clone(),
                namespaces: Vec::new(),
                hosting: Hosting::Git {
                    run_jwks_uri: g.run_jwks_uri.clone(),
                },
                pull_secret_namespace: None,
                limits: BTreeMap::new(),
            });
        }
        if let Some(j) = &self.jira {
            servers.push(ServerSpec {
                name: ServerName::parse("jira")?,
                url: j.url(),
                scopes: j.scopes.clone(),
                clusters: j.clusters.clone(),
                namespaces: Vec::new(),
                hosting: Hosting::Jira {
                    run_jwks_uri: j.run_jwks_uri.clone(),
                },
                pull_secret_namespace: None,
                limits: BTreeMap::new(),
            });
        }
        for s in &self.agent_servers {
            let namespaces: Vec<String> = s.namespaces.iter().map(ToString::to_string).collect();
            servers.push(ServerSpec {
                name: s.name.clone(),
                url: s.url.to_string(),
                scopes: s.scopes.clone(),
                clusters: s.clusters.clone(),
                limits: namespace_limit(&namespaces),
                namespaces,
                hosting: Hosting::Remote,
                pull_secret_namespace: None,
            });
        }
        for s in &servers {
            let ok = url::Url::parse(&s.url).is_ok_and(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.host_str().is_some_and(|h| !h.is_empty())
            });
            if !ok {
                return Err(ServerSpecError::Url {
                    name: s.name.clone(),
                    url: s.url.clone(),
                });
            }
        }
        if servers.iter().any(|s| s.name.as_str() == "broker") {
            return Err(ServerSpecError::Broker);
        }
        for (i, a) in servers.iter().enumerate() {
            for b in &servers[i + 1..] {
                if a.name == b.name {
                    return Err(ServerSpecError::DuplicateName(a.name.clone()));
                }
                if let Some(cluster) = a.clusters.iter().find(|c| a.url == b.url && b.serves(c)) {
                    return Err(ServerSpecError::DuplicateUrl {
                        first: a.name.clone(),
                        second: b.name.clone(),
                        url: a.url.clone(),
                        cluster: cluster.clone(),
                    });
                }
            }
        }
        Ok(servers)
    }
}

impl DeployProfile {
    /// Every resource people's MCP clients may get tokens for: each `[kueue]` cluster's server
    /// under `people = true`, and each `[[agent_servers]]` entry with `people`, on each of its
    /// clusters. No two share a URL.
    pub fn people_resources(&self) -> Result<Vec<PeopleResource>, ServerSpecError> {
        let mut resources = Vec::new();
        if let Some(k) = &self.kueue {
            if let Some(stray) = k.people_urls.keys().find(|c| !k.serves(c)) {
                return Err(ServerSpecError::PeopleUrlCluster(stray.clone()));
            }
            if k.people {
                for cluster in &k.clusters {
                    resources.push(PeopleResource {
                        url: k.people_url(cluster),
                        cluster: cluster.clone(),
                        scopes: [Scope::KueueRead.as_str(), Scope::KueueSubmit.as_str()]
                            .map(String::from)
                            .to_vec(),
                    });
                }
            }
        }
        for s in self.agent_servers.iter().filter(|s| s.people) {
            for cluster in &s.clusters {
                resources.push(PeopleResource {
                    url: s.url.to_string(),
                    cluster: cluster.clone(),
                    scopes: s.scopes.clone(),
                });
            }
        }
        for (i, a) in resources.iter().enumerate() {
            if let Some(b) = resources[i + 1..].iter().find(|b| b.url == a.url) {
                return Err(ServerSpecError::PeopleUrlTwice {
                    url: a.url.clone(),
                    first: a.cluster.clone(),
                    second: b.cluster.clone(),
                });
            }
        }
        Ok(resources)
    }
}

#[cfg(test)]
mod tests {
    use crate::deploy::profile::DeployProfile;
    use crate::deploy::servers::*;

    const BASE: &str = r#"
        [cluster]
        loop_namespace = "loops"
        rig_namespace = "rig"
        service_account = "crucible-spoke"
        supervisor_image = "registry.example.com/openshell-supervisor:latest"
        [image]
        loop = "registry.example.com/crucible-loop:latest"
        pull_secret = "pull"
    "#;

    const KUEUE_AND_BUILDIT: &str = r#"
        [kueue]
        image = "registry.example.com/crucible-kueue:latest"
        clusters = ["ocp", "k8s"]
        namespace = "kueue-server"
        workload_namespaces = ["team-a", "team-b"]
        kube_authz = "openshift"
        pull_secrets = ["quay-pull"]
        [buildit]
        cluster = "ocp"
        namespace = "builds"
        queue = "builders"
        push_repo = "quay.io/team/agent"
    "#;

    fn profile(tables: &str) -> DeployProfile {
        toml::from_str(&format!("{BASE}{tables}")).unwrap()
    }

    fn name(raw: &str) -> ServerName {
        ServerName::parse(raw).unwrap()
    }

    #[test]
    fn a_profile_without_server_tables_describes_no_server() {
        assert!(profile("").agent_servers().unwrap().is_empty());
    }

    #[test]
    fn kueue_names_its_namespaces_and_buildit_runs_in_the_loop_pod() {
        let servers = profile(KUEUE_AND_BUILDIT).agent_servers().unwrap();
        assert_eq!(
            servers,
            [
                ServerSpec {
                    name: name("kueue"),
                    url: "http://crucible-kueue.kueue-server.svc.cluster.local:8850/mcp".into(),
                    scopes: vec!["kueue.read".into(), "kueue.submit".into()],
                    clusters: vec!["ocp".into(), "k8s".into()],
                    namespaces: vec!["team-a".into(), "team-b".into()],
                    hosting: Hosting::Remote,
                    pull_secret_namespace: None,
                    limits: BTreeMap::from([
                        ("namespace".into(), "team-a,team-b".into()),
                        ("pull_secrets".into(), "quay-pull".into()),
                    ]),
                },
                ServerSpec {
                    name: name("buildit"),
                    url: crucible_contract::buildit::URL.into(),
                    scopes: vec!["buildit.read".into(), "buildit.build".into()],
                    clusters: vec!["ocp".into()],
                    namespaces: vec![],
                    hosting: Hosting::Buildit {
                        namespace: "builds".into(),
                        queue: Some("builders".into()),
                        push_repo: Some("quay.io/team/agent".into()),
                        push_authfile: None,
                        run_jwks_uri: None,
                        sites: BTreeMap::from([("ocp".into(), ClusterSite::default())]),
                    },
                    pull_secret_namespace: None,
                    limits: BTreeMap::from([
                        ("push_repo".into(), "quay.io/team/agent".into()),
                        ("queue".into(), "builders".into()),
                    ]),
                },
            ]
        );
        assert!(servers[0].serves("k8s") && !servers[1].serves("k8s"));
    }

    fn registries() -> RunRegistries {
        RunRegistries {
            push: Some(RunPush {
                repo: "quay.io/mine/smoke".into(),
                authfile: "/etc/registry/auth.json".into(),
            }),
            pull_secrets: vec![RunPullSecret {
                name: "crucible-run-a-pull-0".into(),
                registry: "quay.io/mine".into(),
            }],
        }
    }

    #[test]
    fn a_runs_buildit_pushes_where_its_pack_says_with_its_own_authfile() {
        let servers = profile(KUEUE_AND_BUILDIT).agent_servers().unwrap();
        let buildit = servers[1].for_run(&registries());
        assert_eq!(buildit.limits["push_repo"], "quay.io/mine/smoke");
        let Transport::Local(LocalServer::Buildit(site)) = buildit
            .transport("https://crucible.hub.example", "ocp")
            .unwrap()
        else {
            panic!("buildit runs in the loop pod");
        };
        assert_eq!(site.push_repo.as_deref(), Some("quay.io/mine/smoke"));
        assert_eq!(
            site.push_authfile.as_deref(),
            Some("/etc/registry/auth.json")
        );
        assert_eq!(servers[1].for_run(&RunRegistries::default()), servers[1]);
    }

    #[test]
    fn a_runs_pull_secrets_are_listed_only_by_a_server_that_takes_them() {
        let servers = profile(KUEUE_AND_BUILDIT).agent_servers().unwrap();
        assert_eq!(servers[0].pull_secret_namespace, None);
        assert_eq!(servers[0].for_run(&registries()), servers[0]);
        let taking = profile(&KUEUE_AND_BUILDIT.replace(
            "pull_secrets = [\"quay-pull\"]",
            "pull_secrets = [\"quay-pull\"]\nrun_pull_secrets = true",
        ))
        .agent_servers()
        .unwrap();
        assert_eq!(
            taking[0].pull_secret_namespace.as_deref(),
            Some("kueue-server")
        );
        assert_eq!(
            taking[0].for_run(&registries()).limits["pull_secrets"],
            "quay-pull,crucible-run-a-pull-0=quay.io/mine"
        );
        assert_eq!(
            taking[1].for_run(&registries()).limits.get("pull_secrets"),
            None
        );
    }

    /// buildit trusts the controller's agent issuer, which the controller supplies: the profile
    /// names it nowhere, and a key set route overrides only where its keys are fetched.
    #[test]
    fn buildit_trusts_the_issuer_it_is_handed() {
        let issuer = "https://crucible.hub.example";
        let servers = profile(KUEUE_AND_BUILDIT).agent_servers().unwrap();
        assert_eq!(
            servers[0].transport(issuer, "ocp").unwrap(),
            Transport::Remote
        );
        assert_eq!(
            servers[1].transport(issuer, "ocp").unwrap(),
            Transport::Local(LocalServer::Buildit(Box::new(BuilditSite {
                run_issuer: format!("{issuer}={issuer}/.well-known/jwks.json"),
                namespace: "builds".into(),
                push_repo: Some("quay.io/team/agent".into()),
                push_authfile: None,
                queue: Some("builders".into()),
                builders: BuilderPods::default(),
                cache: None,
            })))
        );
        let routed = profile(&KUEUE_AND_BUILDIT.replace(
            "push_repo = ",
            "run_jwks_uri = \"https://route.example/jwks.json\"\npush_repo = ",
        ))
        .agent_servers()
        .unwrap();
        let Transport::Local(LocalServer::Buildit(site)) =
            routed[1].transport(issuer, "ocp").unwrap()
        else {
            panic!("buildit runs in the loop pod")
        };
        assert_eq!(
            site.run_issuer,
            format!("{issuer}=https://route.example/jwks.json")
        );
    }

    fn builders(spec: &ServerSpec, cluster: &str) -> BuilderPods {
        match spec
            .transport("https://crucible.hub.example", cluster)
            .unwrap()
        {
            Transport::Local(LocalServer::Buildit(site)) => site.builders,
            other => panic!("buildit runs in the loop pod, not {other:?}"),
        }
    }

    /// A mixed-architecture cluster pins its builder pods' architecture while every cluster
    /// shares the rest of `builders`; a cluster setting replaces the default one whole.
    #[test]
    fn builder_pods_come_from_builders_and_each_cluster_s_overrides() {
        use crucible_contract::agent_servers::{
            Builder, LayerCache, LayerCompression, NodeArch, StorageDriver,
        };
        use std::num::NonZeroU32;
        let servers = profile(
            r#"
            [buildit]
            clusters = ["east", "west", "north"]
            [buildit.builders]
            max_builds = 2
            pod_deadline_secs = 3600
            requests = { cpu = "8" }
            limits = { cpu = "32" }
            storage_driver = "overlay"
            bud_args = ["--retry", "5"]
            [buildit.cluster_builders.west]
            node_arch = "amd64"
            builder = "buildkit"
            bud_args = []
            layer_cache = "off"
            layer_compression = "gzip"
            [buildit.cluster_builders.north]
            node_arch = "arm64"
            limits = { cpu = "16", memory = "32Gi" }
            storage_driver = "vfs"
            bud_args = []
            "#,
        )
        .agent_servers()
        .unwrap();
        let shared = BuilderPods {
            node_arch: None,
            max_builds: NonZeroU32::new(2),
            pod_deadline_secs: NonZeroU32::new(3600),
            requests: Some(BTreeMap::from([("cpu".into(), "8".into())])),
            limits: Some(BTreeMap::from([("cpu".into(), "32".into())])),
            builder: None,
            storage_driver: Some(StorageDriver::Overlay),
            bud_args: Some(vec!["--retry".into(), "5".into()]),
            layer_cache: None,
            layer_compression: None,
        };
        assert_eq!(builders(&servers[0], "east"), shared);
        assert_eq!(
            builders(&servers[0], "west"),
            BuilderPods {
                node_arch: Some(NodeArch::Amd64),
                builder: Some(Builder::Buildkit),
                bud_args: Some(Vec::new()),
                layer_cache: Some(LayerCache::Off),
                layer_compression: Some(LayerCompression::Gzip),
                ..shared.clone()
            }
        );
        assert_eq!(
            builders(&servers[0], "north"),
            BuilderPods {
                node_arch: Some(NodeArch::Arm64),
                limits: Some(BTreeMap::from([
                    ("cpu".into(), "16".into()),
                    ("memory".into(), "32Gi".into()),
                ])),
                storage_driver: Some(StorageDriver::Vfs),
                bud_args: Some(Vec::new()),
                ..shared.clone()
            }
        );
        assert_eq!(builders(&servers[0], "south"), BuilderPods::default());
    }

    #[test]
    fn the_shared_cache_serves_only_its_own_clusters_which_must_be_buildit_s() {
        let cache = |clusters: &str| {
            profile(&format!(
                "[buildit]\nclusters = [\"east\", \"west\"]\n\
                 [buildit.cache]\ntoken_secret = \"buildit-cache-token\"\n{clusters}"
            ))
            .agent_servers()
        };
        let Hosting::Buildit { sites, .. } = &cache("clusters = [\"west\"]\n").unwrap()[0].hosting
        else {
            panic!("buildit runs in the loop pod")
        };
        let cached: Vec<&String> = sites
            .iter()
            .filter_map(|(c, site)| site.cache.as_ref().map(|_| c))
            .collect();
        assert_eq!(cached, ["west"]);
        assert_eq!(sites.keys().collect::<Vec<_>>(), ["east", "west"]);
        assert!(matches!(
            cache("cluster = \"north\"\n"),
            Err(ServerSpecError::CacheCluster(c)) if c == "north"
        ));
        assert!(
            matches!(cache(""), Err(ServerSpecError::CacheCluster(c)) if c == "hub"),
            "the default is the hub, which a spoke-only buildit does not serve"
        );
    }

    #[test]
    fn builder_pods_refuse_strays_and_bad_values() {
        assert!(matches!(
            profile(
                "[buildit]\nclusters = [\"east\"]\n\
                 [buildit.cluster_builders.west]\nnode_arch = \"amd64\"\n"
            )
            .agent_servers(),
            Err(ServerSpecError::BuilderCluster(c)) if c == "west"
        ));
        for bad in [
            "node_arch = \"x86_64\"",
            "max_builds = 0",
            "pod_deadline_secs = 0",
            "max_builds = -1",
            "cpu = \"8\"",
            "requests = { cpu = 8 }",
        ] {
            let raw = format!("{BASE}[buildit]\n[buildit.builders]\n{bad}\n");
            assert!(toml::from_str::<DeployProfile>(&raw).is_err(), "{bad}");
        }
    }

    #[test]
    fn buildits_url_comes_from_its_table() {
        let servers = profile(&KUEUE_AND_BUILDIT.replace(
            "push_repo = ",
            "url = \"http://host.openshell.internal:9000/mcp\"\npush_repo = ",
        ))
        .agent_servers()
        .unwrap();
        assert_eq!(servers[1].url, "http://host.openshell.internal:9000/mcp");
    }

    #[test]
    fn a_third_server_needs_only_an_agent_servers_entry() {
        let servers = profile(
            r#"
            [[agent_servers]]
            name = "vault-mcp"
            url = "https://vault-mcp.tools.svc:8443/mcp"
            scopes = ["vault.read"]
            clusters = ["ocp"]
            namespaces = ["team-a"]
            [[agent_servers]]
            name = "docs"
            url = "http://docs.example/mcp"
            scopes = []
            "#,
        )
        .agent_servers()
        .unwrap();
        assert_eq!(
            servers[0],
            ServerSpec {
                name: name("vault-mcp"),
                url: "https://vault-mcp.tools.svc:8443/mcp".into(),
                scopes: vec!["vault.read".into()],
                clusters: vec!["ocp".into()],
                namespaces: vec!["team-a".into()],
                hosting: Hosting::Remote,
                pull_secret_namespace: None,
                limits: BTreeMap::from([("namespace".into(), "team-a".into())]),
            }
        );
        assert_eq!(servers[1].clusters, ["hub"]);
        assert!(servers[1].namespaces.is_empty());
    }

    #[test]
    fn names_are_unique_and_no_two_servers_share_a_url_on_a_cluster() {
        let twice = profile(&format!(
            "{KUEUE_AND_BUILDIT}[[agent_servers]]\nname = \"kueue\"\nurl = \"http://x/mcp\"\nscopes = []\n"
        ));
        assert!(matches!(
            twice.agent_servers(),
            Err(ServerSpecError::DuplicateName(n)) if n.as_str() == "kueue"
        ));
        let shared = profile(&format!(
            "{KUEUE_AND_BUILDIT}[[agent_servers]]\nname = \"other\"\ncluster = \"k8s\"\n\
             url = \"http://crucible-kueue.kueue-server.svc.cluster.local:8850/mcp\"\n"
        ));
        assert!(matches!(
            shared.agent_servers(),
            Err(ServerSpecError::DuplicateUrl { cluster, .. }) if cluster == "k8s"
        ));
        let elsewhere = profile(&format!(
            "{KUEUE_AND_BUILDIT}[[agent_servers]]\nname = \"other\"\ncluster = \"east\"\n\
             url = \"http://crucible-kueue.kueue-server.svc.cluster.local:8850/mcp\"\n"
        ));
        assert!(
            elsewhere.agent_servers().is_ok(),
            "same URL, another cluster"
        );
        let broker = profile(&format!(
            "{KUEUE_AND_BUILDIT}[[agent_servers]]\nname = \"broker\"\nurl = \"http://b.example/mcp\"\n"
        ));
        assert!(matches!(
            broker.agent_servers(),
            Err(ServerSpecError::Broker)
        ));
        let ftp = profile(&format!(
            "{KUEUE_AND_BUILDIT}[[agent_servers]]\nname = \"files\"\nurl = \"ftp://files.example/mcp\"\n"
        ));
        assert!(matches!(
            ftp.agent_servers(),
            Err(ServerSpecError::Url { .. })
        ));
        let bad_name = format!(
            "{BASE}[[agent_servers]]\nname = \"Docs\"\nurl = \"http://x/mcp\"\nscopes = []\n"
        );
        assert!(toml::from_str::<DeployProfile>(&bad_name).is_err());
    }

    /// The tables an operator writes name only clusters, workload namespaces, people and the push
    /// repository; namespaces, URLs and hosting are derived.
    #[test]
    fn the_minimal_tables_derive_the_rest() {
        let minimal = r#"
        [kueue]
        clusters = ["pirate", "waldorf"]
        workload_namespaces = ["crucible-kueue-e2e"]
        people = true
        people_urls = { pirate = "https://kueue.pirate.example/mcp" }
        [buildit]
        clusters = ["pirate", "waldorf"]
        push_repo = "quay.io/example/crucible-smoke"
        "#;
        let p = profile(minimal);
        let servers = p.agent_servers().unwrap();
        assert_eq!(
            servers[0].url,
            "http://crucible-kueue.crucible-kueue.svc.cluster.local:8850/mcp"
        );
        assert_eq!(servers[0].clusters, ["pirate", "waldorf"]);
        assert_eq!(
            servers[1].hosting,
            Hosting::Buildit {
                namespace: "crucible-builds".into(),
                queue: None,
                push_repo: Some("quay.io/example/crucible-smoke".into()),
                push_authfile: None,
                run_jwks_uri: None,
                sites: servers[1]
                    .clusters
                    .iter()
                    .map(|c| (c.clone(), ClusterSite::default()))
                    .collect(),
            }
        );
        assert_eq!(p.people_resources().unwrap().len(), 2);
        let one_url = profile(&minimal.replace(
            "people_urls = { pirate = \"https://kueue.pirate.example/mcp\" }\n",
            "",
        ));
        assert!(
            matches!(
                one_url.people_resources(),
                Err(ServerSpecError::PeopleUrlTwice { .. })
            ),
            "every cluster's server has the same Service URL, so people on two clusters need \
             people_urls to tell them apart"
        );
    }

    /// People reach crucible-kueue on each of its clusters at its Service URL, or where
    /// `people_urls` says; two clusters at one URL would be one resource, so that is refused.
    #[test]
    fn people_resources_come_from_the_tables_that_serve_people() {
        assert!(
            profile(KUEUE_AND_BUILDIT)
                .people_resources()
                .unwrap()
                .is_empty()
        );
        let one = profile(&KUEUE_AND_BUILDIT.replace(
            "clusters = [\"ocp\", \"k8s\"]",
            "clusters = [\"ocp\"]\npeople = true",
        ));
        assert_eq!(
            one.people_resources().unwrap(),
            [PeopleResource {
                url: "http://crucible-kueue.kueue-server.svc.cluster.local:8850/mcp".into(),
                cluster: "ocp".into(),
                scopes: vec!["kueue.read".into(), "kueue.submit".into()],
            }]
        );
        let both = KUEUE_AND_BUILDIT.replace(
            "clusters = [\"ocp\", \"k8s\"]",
            "clusters = [\"ocp\", \"k8s\"]\npeople = true",
        );
        assert!(matches!(
            profile(&both).people_resources(),
            Err(ServerSpecError::PeopleUrlTwice { .. })
        ));
        let routed = profile(&both.replace(
            "people = true",
            "people = true\npeople_urls = { ocp = \"https://kueue.ocp.example/mcp\" }",
        ));
        let urls: Vec<(String, String)> = routed
            .people_resources()
            .unwrap()
            .into_iter()
            .map(|r| (r.cluster, r.url))
            .collect();
        assert_eq!(
            urls,
            [
                ("ocp".into(), "https://kueue.ocp.example/mcp".into()),
                (
                    "k8s".into(),
                    "http://crucible-kueue.kueue-server.svc.cluster.local:8850/mcp".into()
                ),
            ]
        );
        assert!(matches!(
            profile(&both.replace(
                "people = true",
                "people = true\npeople_urls = { east = \"https://kueue.east.example/mcp\" }",
            ))
            .people_resources(),
            Err(ServerSpecError::PeopleUrlCluster(c)) if c == "east"
        ));
        let docs = profile(
            "[[agent_servers]]\nname = \"docs\"\nurl = \"https://docs.example/mcp\"\n\
             scopes = [\"docs.read\"]\npeople = true\n",
        );
        assert_eq!(
            docs.people_resources().unwrap(),
            [PeopleResource {
                url: "https://docs.example/mcp".into(),
                cluster: "hub".into(),
                scopes: vec!["docs.read".into()],
            }]
        );
    }

    #[test]
    fn narrow_jira_scopes_omits_narrows_and_refuses_above_ceiling() {
        let servers = profile("[jira]\nscopes = [\"jira.read\", \"jira.comment\"]\n")
            .agent_servers()
            .unwrap();
        assert!(
            narrow_jira_scopes(servers.clone(), "hub", None)
                .unwrap()
                .is_empty()
        );

        let narrowed =
            narrow_jira_scopes(servers.clone(), "hub", Some(&["jira.read".to_string()])).unwrap();
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].scopes, vec!["jira.read"]);

        let disallowed = narrow_jira_scopes(
            servers.clone(),
            "hub",
            Some(&["jira.read".to_string(), "jira.write".to_string()]),
        )
        .unwrap_err();
        assert!(matches!(
            disallowed,
            JiraScopeError::Disallowed { requested, .. } if requested == "jira.write"
        ));

        let unconfigured =
            narrow_jira_scopes(Vec::new(), "hub", Some(&["jira.read".to_string()])).unwrap_err();
        assert!(matches!(
            unconfigured,
            JiraScopeError::NotConfigured { cluster } if cluster == "hub"
        ));
    }
}
