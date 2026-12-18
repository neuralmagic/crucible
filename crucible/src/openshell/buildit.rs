//! The run's buildit, started in the loop pod when the controller granted the run a server served
//! there by `buildit mcp`: it runs builder pods in the profile's buildit namespace from the run's
//! own sandboxes, through the run's gateway, and takes only run tokens the controller issued for
//! this run. Its grant, egress and `.mcp.json` entry are any agent server's.

use crate::openshell::sidecar::Sidecar;
use anyhow::{Context, Result};
use crucible_contract::agent_servers::{BuilditSite, CacheWriters, NodeArch};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const POLICY: &str = include_str!("../../../buildit/deploy/buildit-policy.toml");

const SIDECAR: Sidecar = Sidecar {
    name: "buildit",
    boot_timeout: Duration::from_secs(10),
    poll: Duration::from_millis(100),
};

/// The loop pod's push authfile (`[secrets] push_authfile`), for a run that brings none.
const ENV_PUSH_AUTHFILE: &str = "FORGE_AUTHFILE";

/// Where the run's own command and evaluate tasks reach its buildit: a unix socket in the run's
/// state dir, whose builds read their contexts from the run's workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSocket {
    pub path: PathBuf,
    pub workdir: PathBuf,
    pub extra_roots: Vec<PathBuf>,
    pub local_run_id: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("buildit's run issuer {0:?} is not <issuer>=<jwks uri>")]
pub struct BadIssuer(String);

/// `buildit mcp` for one run: what the controller granted, served at `url` on `port`.
pub struct Buildit<'a> {
    pub site: &'a BuilditSite,
    pub url: &'a str,
    /// The name sandboxes reach the loop pod by.
    pub host: &'a str,
    pub port: u16,
    pub socket: Option<&'a RunSocket>,
}

/// What `buildit mcp` runs as for this run.
#[derive(Debug, PartialEq, Eq)]
pub struct RunSite<'a> {
    /// The run pod's name, the `run_id` claim of this run's tokens.
    pub run_id: &'a str,
    pub push_authfile: Option<&'a str>,
    /// The loop pod's architecture, where builder pods run unless the site names one.
    pub arch: Option<NodeArch>,
}

impl Buildit<'_> {
    /// `buildit mcp`'s arguments for `run`, reading its tool policy from `policy`.
    pub fn args(&self, run: &RunSite<'_>, policy: &str) -> Result<Vec<String>, BadIssuer> {
        let jwks = self
            .site
            .run_issuer
            .split_once('=')
            .and_then(|(_, jwks)| url::Url::parse(jwks).ok())
            .ok_or_else(|| BadIssuer(self.site.run_issuer.clone()))?;
        let bind = if self.local_run_id().is_some() {
            "127.0.0.1:0".to_owned()
        } else {
            format!("0.0.0.0:{}", self.port)
        };
        let mut args: Vec<String> = [
            "mcp",
            "--bind",
            &bind,
            "--run-issuer",
            &self.site.run_issuer,
            "--resource",
            self.url,
            "--allowed-host",
            self.host,
            "--tool-policy",
            policy,
            "--run-id",
            run.run_id,
            "--namespace",
            &self.site.namespace,
        ]
        .map(String::from)
        .to_vec();
        if jwks.scheme() == "http" {
            args.push("--insecure-jwks-http".to_string());
        }
        if let Some(queue) = &self.site.queue {
            args.extend(["--queue", queue].map(String::from));
        }
        if let (Some(repo), Some(authfile)) = (&self.site.push_repo, run.push_authfile) {
            args.extend(["--push-repo", repo, "--push-authfile", authfile].map(String::from));
        }
        let pods = &self.site.builders;
        if let Some(arch) = pods.node_arch.or(run.arch) {
            args.extend(["--node-arch".to_string(), arch.to_string()]);
        }
        if let Some(n) = pods.max_builds {
            args.extend(["--max-builds".to_string(), n.to_string()]);
        }
        if let Some(secs) = pods.pod_deadline_secs {
            args.extend(["--pod-deadline".to_string(), secs.to_string()]);
        }
        for (flag, resources) in [("--request", &pods.requests), ("--limit", &pods.limits)] {
            for (key, qty) in resources.iter().flatten() {
                args.extend([flag.to_string(), format!("{key}={qty}")]);
            }
        }
        if let Some(builder) = pods.builder {
            args.extend(["--builder".to_string(), builder.to_string()]);
        }
        if let Some(driver) = pods.storage_driver {
            args.extend(["--storage-driver".to_string(), driver.to_string()]);
        }
        for arg in pods.bud_args.iter().flatten() {
            args.push(format!("--bud-arg={arg}"));
        }
        if let Some(cache) = pods.layer_cache {
            args.extend(["--layer-cache".to_string(), cache.to_string()]);
        }
        if let Some(compression) = pods.layer_compression {
            args.extend(["--layer-compression".to_string(), compression.to_string()]);
        }
        if let Some(cache) = &self.site.cache {
            args.extend(["--cache-url", &cache.url].map(String::from));
            let writers = match cache.writers {
                CacheWriters::None => "none",
                CacheWriters::Run => "run",
                CacheWriters::All => "all",
            };
            args.extend(
                [
                    "--cache-token-file",
                    crucible_contract::buildit::CACHE_TOKEN_FILE,
                    "--cache-writers",
                    writers,
                ]
                .map(String::from),
            );
        }
        if let Some(socket) = self.socket {
            for (flag, path) in [
                ("--socket", &socket.path),
                ("--socket-workdir", &socket.workdir),
            ] {
                args.extend([flag.to_string(), path.to_string_lossy().into_owned()]);
            }
            for root in &socket.extra_roots {
                args.extend([
                    "--socket-extra-root".to_string(),
                    root.to_string_lossy().into_owned(),
                ]);
            }
        }
        Ok(args)
    }

    /// The authfile `push` reads: the run's own, else the loop pod's.
    fn push_authfile(&self, loop_pod: Option<String>) -> Option<String> {
        self.site.push_authfile.clone().or(loop_pod)
    }

    fn local_run_id(&self) -> Option<&str> {
        self.socket.and_then(|s| s.local_run_id.as_deref())
    }

    fn listening(&self, probe: &str) -> bool {
        if let Some(socket) = self.socket.filter(|s| s.local_run_id.is_some()) {
            return accepts(&socket.path);
        }
        crate::openshell::port_open(probe) && self.socket.is_none_or(|s| accepts(&s.path))
    }

    /// Start buildit for this run unless it is already listening, and wait until it accepts
    /// connections. It is the loop pod's child for the run's lifetime, like the broker.
    pub fn ensure_running(&self) -> Result<()> {
        let probe = format!("127.0.0.1:{}", self.port);
        if self.listening(&probe) {
            return Ok(());
        }
        let local_socket = self.socket.filter(|s| s.local_run_id.is_some());
        let _startup = if let Some(socket) = local_socket {
            let path = socket.path.with_extension("lock");
            let lock = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .with_context(|| format!("opening buildit startup lock {}", path.display()))?;
            lock.lock()
                .with_context(|| format!("locking {}", path.display()))?;
            if accepts(&socket.path) {
                return Ok(());
            }
            Some(lock)
        } else {
            None
        };
        let run_id = match self.local_run_id() {
            Some(id) => id.to_owned(),
            None => std::env::var(crucible_contract::ENV_POD_NAME)
                .context("buildit needs the run pod's name to know its run")?,
        };
        let push_authfile = self.push_authfile(std::env::var(ENV_PUSH_AUTHFILE).ok());
        if self.site.push_repo.is_some() && push_authfile.is_none() {
            tracing::warn!(
                "buildit has a push repository but the loop pod has no push authfile; it pushes nothing"
            );
        }
        let policy = local_socket.map_or_else(
            || std::env::temp_dir().join("buildit-policy.toml"),
            |socket| socket.path.with_extension("policy.toml"),
        );
        std::fs::write(&policy, POLICY).with_context(|| format!("writing {}", policy.display()))?;
        let run = RunSite {
            run_id: &run_id,
            push_authfile: push_authfile.as_deref(),
            arch: NodeArch::host(),
        };
        let mut child = Command::new("buildit")
            .args(self.args(&run, &policy.to_string_lossy())?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("spawning buildit")?;
        let shown = match self.socket {
            Some(socket) if socket.local_run_id.is_some() => socket.path.display().to_string(),
            Some(socket) => format!("{probe} and {}", socket.path.display()),
            None => probe.clone(),
        };
        let started = SIDECAR.wait_listening(&shown, || self.listening(&probe));
        if started.is_err() && local_socket.is_some() {
            child
                .kill()
                .context("stopping buildit after its socket timed out")?;
            child
                .wait()
                .context("reaping buildit after its socket timed out")?;
        }
        Ok(started?)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("buildit's URL {url:?} is not an http(s) URL with a host and port: {reason}")]
struct BadUrl {
    url: String,
    reason: String,
}

/// Start the buildit the controller granted this run and serve the run's own tasks on `socket`.
/// None when the controller granted the run no buildit in this pod.
pub fn serve_tasks(socket: &RunSocket) -> Result<Option<PathBuf>> {
    use crucible_contract::agent_servers::{ENV_AGENT_SERVERS, LocalServer, Transport, decode};
    let granted = decode(&std::env::var(ENV_AGENT_SERVERS).unwrap_or_default())
        .with_context(|| format!("{ENV_AGENT_SERVERS} is not a list of servers"))?;
    let Some((server, site)) = granted.iter().find_map(|s| match &s.transport {
        Transport::Local(LocalServer::Buildit(site)) => Some((s, site)),
        _ => None,
    }) else {
        return Ok(None);
    };
    let (host, port) = crate::openshell::http_host_port(&server.url).map_err(|reason| BadUrl {
        url: server.url.clone(),
        reason,
    })?;
    Buildit {
        site,
        url: &server.url,
        host: &host,
        port,
        socket: Some(socket),
    }
    .ensure_running()
    .with_context(|| format!("starting the run's {}", server.name))?;
    Ok(Some(socket.path.clone()))
}

fn accepts(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

#[cfg(test)]
mod tests {
    use crate::openshell::buildit::*;
    use crucible_contract::agent_servers::{
        Builder, BuilderPods, LayerCache, LayerCompression, SharedCache, StorageDriver,
    };
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;

    const ISSUER: &str =
        "https://crucible.hub.example=https://crucible-ext.hub.example/.well-known/jwks.json";
    const URL: &str = "http://host.openshell.internal:8848/mcp";

    fn site(issuer: &str, push: Option<&str>) -> BuilditSite {
        BuilditSite {
            run_issuer: issuer.into(),
            namespace: "crucible-builds".into(),
            push_repo: push.map(str::to_string),
            push_authfile: None,
            queue: None,
            builders: BuilderPods::default(),
            cache: None,
        }
    }

    fn buildit(site: &BuilditSite) -> Buildit<'_> {
        Buildit {
            site,
            url: URL,
            host: "host.openshell.internal",
            port: 8848,
            socket: None,
        }
    }

    #[test]
    fn buildit_serves_this_run_alone_and_pushes_only_with_a_repo_and_an_authfile() {
        let run = RunSite {
            run_id: "crucible-run-brave-otter",
            push_authfile: Some("/etc/quay/push.json"),
            arch: None,
        };
        let plain = site(ISSUER, None);
        let args = buildit(&plain).args(&run, "/tmp/policy.toml").unwrap();
        let flag = |args: &[String], f: &str| {
            args.iter()
                .position(|a| a == f)
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(
            flag(&args, "--run-id").as_deref(),
            Some("crucible-run-brave-otter")
        );
        assert_eq!(flag(&args, "--run-issuer").as_deref(), Some(ISSUER));
        assert_eq!(flag(&args, "--resource").as_deref(), Some(URL));
        assert_eq!(
            flag(&args, "--allowed-host").as_deref(),
            Some("host.openshell.internal")
        );
        assert_eq!(
            flag(&args, "--namespace").as_deref(),
            Some("crucible-builds")
        );
        assert_eq!(flag(&args, "--bind").as_deref(), Some("0.0.0.0:8848"));
        assert!(
            !args.contains(&"--push-repo".to_string()),
            "no repo: {args:?}"
        );
        assert!(!args.contains(&"--insecure-jwks-http".to_string()));
        assert!(!args.contains(&"--queue".to_string()), "no queue: {args:?}");
        assert!(
            !args.iter().any(|a| a.starts_with("--cache")),
            "no cache: {args:?}"
        );
        let url = "http://buildit-cache.crucible-system.svc:8850";
        let cached = |writers| BuilditSite {
            cache: Some(SharedCache {
                url: url.into(),
                writers,
            }),
            ..plain.clone()
        };
        let args = buildit(&cached(CacheWriters::None))
            .args(&run, "/p")
            .unwrap();
        assert_eq!(flag(&args, "--cache-url").as_deref(), Some(url));
        assert_eq!(
            flag(&args, "--cache-token-file").as_deref(),
            Some("/etc/buildit-cache/token"),
            "buildit uploads contexts and its pods archive results with the token"
        );
        assert_eq!(flag(&args, "--cache-writers").as_deref(), Some("none"));
        let args = buildit(&cached(CacheWriters::Run))
            .args(&run, "/p")
            .unwrap();
        assert_eq!(
            flag(&args, "--cache-token-file").as_deref(),
            Some("/etc/buildit-cache/token")
        );
        assert_eq!(flag(&args, "--cache-writers").as_deref(), Some("run"));
        let args = buildit(&cached(CacheWriters::All))
            .args(&run, "/p")
            .unwrap();
        assert_eq!(flag(&args, "--cache-writers").as_deref(), Some("all"));
        let queued = BuilditSite {
            queue: Some("builders".into()),
            ..plain.clone()
        };
        assert_eq!(
            flag(&buildit(&queued).args(&run, "/p").unwrap(), "--queue").as_deref(),
            Some("builders")
        );

        let pushing = site(ISSUER, Some("quay.io/example/crucible-smoke"));
        let args = buildit(&pushing).args(&run, "/p").unwrap();
        assert_eq!(
            flag(&args, "--push-repo").as_deref(),
            Some("quay.io/example/crucible-smoke")
        );
        assert_eq!(
            flag(&args, "--push-authfile").as_deref(),
            Some("/etc/quay/push.json")
        );
        let no_authfile = RunSite {
            push_authfile: None,
            ..run
        };
        assert!(
            !buildit(&pushing)
                .args(&no_authfile, "/p")
                .unwrap()
                .contains(&"--push-repo".to_string())
        );

        let over_http = site(
            "http://ctl.ns.svc:8080=http://ctl.ns.svc:8080/.well-known/jwks.json",
            None,
        );
        assert!(
            buildit(&over_http)
                .args(&no_authfile, "/p")
                .unwrap()
                .contains(&"--insecure-jwks-http".to_string())
        );
    }

    #[test]
    fn a_runs_own_authfile_is_read_over_the_loop_pods() {
        let loop_pod = || Some("/etc/quay/push.json".to_string());
        let shared = site(ISSUER, Some("quay.io/example/crucible-smoke"));
        assert_eq!(buildit(&shared).push_authfile(loop_pod()), loop_pod());
        assert_eq!(buildit(&shared).push_authfile(None), None);
        let own = BuilditSite {
            push_authfile: Some("/etc/registry/auth.json".into()),
            ..site(ISSUER, Some("quay.io/mine/smoke"))
        };
        for from_pod in [loop_pod(), None] {
            assert_eq!(
                buildit(&own).push_authfile(from_pod).as_deref(),
                Some("/etc/registry/auth.json")
            );
        }
    }

    #[test]
    fn its_port_and_url_are_the_granted_ones() {
        let s = site(ISSUER, None);
        let elsewhere = Buildit {
            site: &s,
            url: "http://host.openshell.internal:9000/mcp",
            host: "host.openshell.internal",
            port: 9000,
            socket: None,
        };
        let args = elsewhere
            .args(
                &RunSite {
                    run_id: "r",
                    push_authfile: None,
                    arch: None,
                },
                "/p",
            )
            .unwrap();
        assert!(args.windows(2).any(|w| w == ["--bind", "0.0.0.0:9000"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--resource", "http://host.openshell.internal:9000/mcp"])
        );
    }

    #[test]
    fn the_runs_own_socket_sits_in_its_state_dir_and_builds_from_its_workspace() {
        let dir = std::path::Path::new("/runs/r1/pack");
        let paths = crate::paths::Paths::for_manifest(dir.join("ws"), dir.join("state"), dir, None);
        let socket = paths.buildit_socket();
        assert_eq!(socket.path, dir.join("state/buildit.sock"));
        assert_eq!(socket.workdir, dir.join("ws"));
        assert_eq!(socket.extra_roots, vec![dir.join("state/plan-blocks")]);
        let s = site(ISSUER, None);
        let run = RunSite {
            run_id: "r",
            push_authfile: None,
            arch: None,
        };
        let served = Buildit {
            socket: Some(&socket),
            ..buildit(&s)
        };
        let args = served.args(&run, "/p").unwrap();
        assert!(
            args.windows(2)
                .any(|w| w == ["--socket", "/runs/r1/pack/state/buildit.sock"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--socket-workdir", "/runs/r1/pack/ws"])
        );
        let args = buildit(&s).args(&run, "/p").unwrap();
        assert!(!args.iter().any(|a| a.starts_with("--socket")), "{args:?}");
    }

    #[test]
    fn concurrent_local_builders_bind_independent_ports_and_wait_for_their_own_socket() {
        use std::net::TcpListener;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let run = RunSite {
            run_id: "child",
            push_authfile: None,
            arch: None,
        };
        let s = site(ISSUER, None);
        let parent = TcpListener::bind("127.0.0.1:0").unwrap();
        let probe = parent.local_addr().unwrap().to_string();
        let open = |id: &str| {
            let socket = RunSocket {
                path: dir.path().join(id),
                workdir: dir.path().to_owned(),
                extra_roots: Vec::new(),
                local_run_id: Some(id.to_owned()),
            };
            let b = Buildit {
                socket: Some(&socket),
                ..buildit(&s)
            };
            let args = b.args(&run, "/p").unwrap();
            let bind = &args[args.iter().position(|a| a == "--bind").unwrap() + 1];
            assert_eq!(bind, "127.0.0.1:0");
            assert!(args.windows(2).any(|w| w == ["--resource", URL]));
            let listener = TcpListener::bind(bind).unwrap();
            assert!(!b.listening(&probe));
            let unix = UnixListener::bind(&socket.path).unwrap();
            assert!(b.listening(&probe));
            (listener, unix)
        };
        let (first, _first_socket) = open("parent");
        let (second, _second_socket) = open("child");
        assert_ne!(first.local_addr().unwrap(), second.local_addr().unwrap());
    }

    #[test]
    fn only_a_socket_something_listens_on_counts() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("buildit.sock");
        assert!(!accepts(&socket));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(accepts(&socket));
        drop(listener);
        assert!(
            socket.exists() && !accepts(&socket),
            "a dead server's socket"
        );
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(!accepts(&file));
    }

    #[test]
    fn an_issuer_without_a_key_set_uri_is_refused() {
        let s = site("https://crucible.hub.example", None);
        let run = RunSite {
            run_id: "r",
            push_authfile: None,
            arch: None,
        };
        assert_eq!(
            buildit(&s).args(&run, "/p"),
            Err(BadIssuer("https://crucible.hub.example".into()))
        );
    }

    fn builder_flags(args: &[String]) -> Vec<&str> {
        let at = args
            .iter()
            .position(|a| a == "--namespace")
            .map_or(args.len(), |i| i + 2);
        args[at..]
            .iter()
            .map(String::as_str)
            .filter(|a| *a != "--insecure-jwks-http")
            .collect()
    }

    #[test]
    fn builder_pods_run_on_the_site_s_arch_with_its_limits() {
        let mut s = site(ISSUER, None);
        s.builders = BuilderPods {
            node_arch: Some(NodeArch::Amd64),
            max_builds: NonZeroU32::new(2),
            pod_deadline_secs: NonZeroU32::new(3600),
            requests: Some(BTreeMap::from([
                ("cpu".into(), "8".into()),
                ("memory".into(), "16Gi".into()),
            ])),
            limits: Some(BTreeMap::from([("cpu".into(), "32".into())])),
            builder: Some(Builder::Buildah),
            storage_driver: Some(StorageDriver::Overlay),
            bud_args: Some(vec!["--retry".into(), "5".into()]),
            layer_cache: Some(LayerCache::Off),
            layer_compression: Some(LayerCompression::Gzip),
        };
        let on_arm = RunSite {
            run_id: "r",
            push_authfile: None,
            arch: Some(NodeArch::Arm64),
        };
        let args = buildit(&s).args(&on_arm, "/p").unwrap();
        assert_eq!(
            builder_flags(&args),
            [
                "--node-arch",
                "amd64",
                "--max-builds",
                "2",
                "--pod-deadline",
                "3600",
                "--request",
                "cpu=8",
                "--request",
                "memory=16Gi",
                "--limit",
                "cpu=32",
                "--builder",
                "buildah",
                "--storage-driver",
                "overlay",
                "--bud-arg=--retry",
                "--bud-arg=5",
                "--layer-cache",
                "off",
                "--layer-compression",
                "gzip",
            ],
            "the site's arch wins over the loop pod's"
        );
    }

    #[test]
    fn builder_pods_default_to_the_loop_pod_s_arch_and_buildit_s_limits() {
        let s = site(ISSUER, None);
        let run = |arch| RunSite {
            run_id: "r",
            push_authfile: None,
            arch,
        };
        let args = buildit(&s).args(&run(Some(NodeArch::Arm64)), "/p").unwrap();
        assert_eq!(builder_flags(&args), ["--node-arch", "arm64"]);
        let args = buildit(&s).args(&run(None), "/p").unwrap();
        assert!(builder_flags(&args).is_empty(), "{args:?}");

        let mut unbounded = site(ISSUER, None);
        unbounded.builders.requests = Some(BTreeMap::new());
        let args = buildit(&unbounded).args(&run(None), "/p").unwrap();
        assert!(builder_flags(&args).is_empty(), "{args:?}");
    }
}
