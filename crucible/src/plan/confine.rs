//! Confine a command task with Landlock so it cannot open the engine's own files or trace the
//! engine's process, while everything else it could reach before stays reachable.
//!
//! ```text
//!   /                       walk only the directories that lead to a denied path
//!   ├── usr      ── granted   (whole subtree)
//!   ├── var
//!   │   ├── lib  ── granted
//!   │   └── run  ── walked
//!   │       └── kube ── denied (no rule)
//!   └── work
//!       ├── state ── denied
//!       │   └── plan-blocks/b ── granted again (the task's own directory)
//!       └── workspace ── granted
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// The engine paths a command task may not open: `denied` always, and each `gated` group unless
/// the task's environment carries the variable that points at it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Confinement {
    denied: Vec<PathBuf>,
    gated: Vec<(String, Vec<PathBuf>)>,
}

/// What [`Confinement::apply`] did to a command.
#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    Confined,
    Unsupported,
    Nothing,
}

impl Confinement {
    pub fn new(denied: impl IntoIterator<Item = PathBuf>) -> Confinement {
        Confinement {
            denied: denied.into_iter().collect(),
            gated: Vec::new(),
        }
    }

    pub fn deny(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Confinement {
        self.denied.extend(paths);
        self
    }

    pub fn gate<'a>(mut self, var: &str, paths: impl IntoIterator<Item = &'a str>) -> Confinement {
        self.gated.push((
            var.to_string(),
            paths.into_iter().map(PathBuf::from).collect(),
        ));
        self
    }

    pub fn for_paths(paths: &crate::paths::Paths) -> Confinement {
        Confinement::engine(
            &paths.engine_state,
            std::env::var_os(crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET)
                .as_deref()
                .map(Path::new),
        )
    }

    pub fn engine(state: &Path, spiffe_socket: Option<&Path>) -> Confinement {
        use crate::deploy::render::kube::{
            AWS_TOKEN_DIR, FORGE_STORAGE_ROOT, KUBE_API_DIR, KUBECONFIG_DIR, PULL_AUTHFILE_PATH,
            PUSH_AUTHFILE_DIR,
        };
        let mut denied = vec![
            state.to_path_buf(),
            PathBuf::from(crate::deploy::buildit_cache::TOKEN_DIR),
            PathBuf::from(crucible_contract::git::SHARED_DIR),
        ];
        denied.extend(crate::openshell::gateway::private_dirs());
        if let Some(extra) = std::env::var_os(crucible_contract::ENV_PRIVATE_PATHS) {
            denied.extend(std::env::split_paths(&extra).filter(|p| !p.as_os_str().is_empty()));
        }
        denied.extend(spiffe_socket.and_then(Path::parent).map(Path::to_path_buf));
        Confinement::new(denied)
            .gate("KUBECONFIG", [KUBE_API_DIR, KUBECONFIG_DIR])
            .gate("FORGE_STORAGE_ROOT", [FORGE_STORAGE_ROOT])
            .gate("REGISTRY_AUTH_FILE", [PULL_AUTHFILE_PATH])
            .gate("FORGE_AUTHFILE", [PUSH_AUTHFILE_DIR])
            .gate("AWS_WEB_IDENTITY_TOKEN_FILE", [AWS_TOKEN_DIR])
    }

    pub fn covers(&self, path: &Path) -> bool {
        self.denied
            .iter()
            .chain(self.gated.iter().flat_map(|(_, paths)| paths))
            .any(|private| path.starts_with(private))
    }

    pub fn apply(
        &self,
        cmd: &mut std::process::Command,
        granted: &[&Path],
        carries: impl Fn(&str) -> bool,
    ) -> Result<Applied> {
        let gated = self
            .gated
            .iter()
            .filter(|(var, _)| !carries(var))
            .flat_map(|(_, paths)| paths);
        let denied: Vec<PathBuf> = self
            .denied
            .iter()
            .chain(gated)
            .filter_map(|p| resolve_denied(p))
            .collect();
        if denied.is_empty() {
            return Ok(Applied::Nothing);
        }
        let mut rules = Rules::default();
        rules.listed.push(PathBuf::from("/"));
        cover(Path::new("/"), &denied, &mut rules)?;
        rules
            .granted
            .extend(granted.iter().filter_map(|p| p.canonicalize().ok()));
        sys::apply(cmd, &rules)
    }
}

fn resolve_denied(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Some(real);
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        cur = cur.parent()?;
        if let Ok(mut base) = cur.canonicalize() {
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return Some(base);
        }
    }
    None
}

/// What a confined command gets: full access beneath each `granted` path, and directory listing
/// beneath `/`, which includes directories on the way to denied paths.
#[derive(Debug, Default)]
struct Rules {
    granted: Vec<PathBuf>,
    listed: Vec<PathBuf>,
}

fn cover(dir: &Path, denied: &[PathBuf], rules: &mut Rules) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        let path = entry.path();
        let Ok(real) = path.canonicalize() else {
            continue;
        };
        if denied.iter().any(|d| real.starts_with(d)) {
            continue;
        }
        if denied.iter().any(|d| d.starts_with(&real)) {
            let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
            if !is_link {
                rules.listed.push(path.clone());
                cover(&path, denied, rules)?;
            }
            continue;
        }
        rules.granted.push(path);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod sys {
    use crate::plan::confine::{Applied, Rules};
    use anyhow::{Context as _, Result};
    use nix::libc;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::path::Path;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    const CREATE_RULESET_VERSION: u32 = 1;
    const RULE_PATH_BENEATH: libc::c_int = 1;
    const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
    const SCOPE_SIGNAL: u64 = 1 << 1;
    const FILE_ACCESS: u64 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 14) | (1 << 15);
    const READ_DIR: u64 = 1 << 3;
    const DROPPED_CAPS: [u32; 4] = [2, 19, 21, 38];
    const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    fn drop_caps() -> std::io::Result<()> {
        let mut header = CapHeader {
            version: CAPABILITY_VERSION_3,
            pid: 0,
        };
        let mut data = [CapData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }; 2];
        if unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for cap in DROPPED_CAPS {
            let (word, bit) = ((cap / 32) as usize, !(1u32 << (cap % 32)));
            data[word].effective &= bit;
            data[word].permitted &= bit;
            data[word].inheritable &= bit;
        }
        for cap in DROPPED_CAPS {
            let dropped =
                unsafe { libc::prctl(libc::PR_CAPBSET_DROP, libc::c_ulong::from(cap), 0, 0, 0) };
            if dropped != 0 {
                let error = std::io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::EPERM | libc::EINVAL)) {
                    return Err(error);
                }
            }
        }
        if unsafe { libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn fs_access(abi: i64) -> u64 {
        let mut access = (1u64 << 13) - 1;
        if abi >= 2 {
            access |= 1 << 13;
        }
        if abi >= 3 {
            access |= 1 << 14;
        }
        if abi >= 5 {
            access |= 1 << 15;
        }
        access
    }

    fn abi() -> i64 {
        unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
        }
    }

    fn open_path(path: &Path) -> Option<OwnedFd> {
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.push(0);
        let fd = unsafe { libc::open(bytes.as_ptr().cast(), libc::O_PATH | libc::O_CLOEXEC) };
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub fn apply(cmd: &mut std::process::Command, rules: &Rules) -> Result<Applied> {
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("making the engine process non-dumpable");
        }
        let abi = abi();
        if abi < 1 {
            unsafe {
                cmd.pre_exec(move || {
                    drop_caps()?;
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            return Ok(Applied::Unsupported);
        }
        let access = fs_access(abi);
        let attr = RulesetAttr {
            handled_access_fs: access,
            handled_access_net: 0,
            scoped: if abi >= 6 {
                SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
            } else {
                0
            },
        };
        let ruleset = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if ruleset < 0 {
            return Err(std::io::Error::last_os_error()).context("creating a Landlock ruleset");
        }
        let ruleset_fd = i32::try_from(ruleset).context("Landlock ruleset descriptor")?;
        let ruleset = unsafe { OwnedFd::from_raw_fd(ruleset_fd) };
        let granted = rules.granted.iter().map(|p| (p, false));
        let listed = rules.listed.iter().map(|p| (p, true));
        for (path, list_only) in granted.chain(listed) {
            let Some(fd) = open_path(path) else {
                continue;
            };
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            let is_dir = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } == 0
                && (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            let allowed_access = match (list_only, is_dir) {
                (true, _) => READ_DIR,
                (false, true) => access,
                (false, false) => access & FILE_ACCESS,
            };
            let rule = PathBeneathAttr {
                allowed_access,
                parent_fd: fd.as_raw_fd(),
            };
            let added = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset.as_raw_fd(),
                    RULE_PATH_BENEATH,
                    &rule as *const PathBeneathAttr,
                    0u32,
                )
            };
            if added < 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("granting {} to a command task", path.display()));
            }
        }
        unsafe {
            cmd.pre_exec(move || {
                drop_caps()?;
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Applied::Confined)
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use crate::plan::confine::{Applied, Rules};
    use anyhow::Result;

    pub fn apply(_cmd: &mut std::process::Command, _rules: &Rules) -> Result<Applied> {
        Ok(Applied::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::confine::*;

    #[test]
    fn cover_grants_siblings_and_skips_what_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["a/b/secret", "a/b/open", "a/c", "d"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("a/b/file"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("a/b"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("a/c"), root.join("ok-link")).unwrap();
        let mut rules = Rules::default();
        cover(&root, &[root.join("a/b/secret")], &mut rules).unwrap();
        rules.granted.sort();
        assert_eq!(rules.listed, vec![root.join("a"), root.join("a/b")]);
        assert_eq!(
            rules.granted,
            vec![
                root.join("a/b/file"),
                root.join("a/b/open"),
                root.join("a/c"),
                root.join("d"),
                root.join("ok-link"),
            ]
        );
    }

    #[test]
    fn resolve_denied_retains_not_yet_created_paths_and_cover_walks_their_existing_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("home/.config")).unwrap();
        std::fs::create_dir_all(root.join("home/.cache")).unwrap();
        std::fs::write(root.join("home/.config/git"), "ok").unwrap();
        let future = root.join("home/.config/openshell");
        let resolved = resolve_denied(&future).expect("existing ancestor resolves");
        assert_eq!(resolved, future);
        let mut rules = Rules::default();
        cover(&root, &[resolved], &mut rules).unwrap();
        rules.granted.sort();
        assert_eq!(
            rules.listed,
            vec![root.join("home"), root.join("home/.config")]
        );
        assert_eq!(
            rules.granted,
            vec![root.join("home/.cache"), root.join("home/.config/git")]
        );
    }

    #[test]
    fn worktree_paths_keep_denying_the_top_level_engine_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let engine_state = root.join("state");
        let worktree = engine_state.join("plan-blocks/b");
        let paths = crate::paths::Paths::for_worktree(worktree, engine_state.clone(), None);
        let confinement = Confinement::engine(&paths.engine_state, None);
        assert!(confinement.covers(&engine_state.join("session.jsonl")));
        assert!(confinement.covers(&engine_state.join("files/a/out.txt")));
        assert!(confinement.covers(Path::new(crate::deploy::render::gateway::CLIENT_TLS_DIR)));
        assert!(confinement.covers(Path::new(crucible_contract::git::SHARED_DIR)));
        if let Ok(gw_state) = crate::openshell::gateway::state_dir() {
            assert!(confinement.covers(&gw_state.join("tls/tls.key")));
        }
    }

    #[cfg(target_os = "linux")]
    fn run(confinement: &Confinement, granted: &[&Path], script: &str) -> (bool, String) {
        run_carrying(confinement, granted, script, &[])
    }

    #[cfg(target_os = "linux")]
    fn run_carrying(
        confinement: &Confinement,
        granted: &[&Path],
        script: &str,
        vars: &[&str],
    ) -> (bool, String) {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        let applied = confinement
            .apply(&mut cmd, granted, |var| vars.contains(&var))
            .unwrap();
        assert_eq!(applied, Applied::Confined, "this kernel has no Landlock");
        let out = cmd.output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_confined_command_cannot_open_the_denied_tree_but_keeps_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let block = state.join("plan-blocks/b");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&block).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(state.join("token"), "secret").unwrap();
        std::fs::write(workspace.join("in.txt"), "data").unwrap();
        let confinement = Confinement::new([state.clone()]);
        let w = workspace.display();
        let s = state.display();
        let b = block.display();

        let (ok, out) = run(
            &confinement,
            &[&block],
            &format!(
                "cat {w}/in.txt && echo out > {w}/out.txt && mkdir {w}/d && mv {w}/out.txt {w}/d/ \
                 && echo blk > {b}/f && cat {b}/f && ls / >/dev/null && ls {s} >/dev/null \
                 && cat /etc/os-release >/dev/null"
            ),
        );
        assert!(ok, "{out}");
        assert!(out.contains("data") && out.contains("blk"), "{out}");

        for probe in [
            format!("cat {s}/token"),
            format!("echo x > {s}/planted"),
            format!("echo x > {s}/token"),
            format!("rm {s}/token"),
            format!("ln {s}/token {w}/stolen"),
            format!("mv {s}/token {w}/stolen"),
            format!("cat /proc/{}/environ", std::process::id()),
        ] {
            let (ok, out) = run(&confinement, &[&block], &probe);
            assert!(!ok, "{probe} succeeded: {out}");
        }
        assert!(!state.join("planted").exists());
        assert_eq!(
            std::fs::read_to_string(state.join("token")).unwrap(),
            "secret"
        );
        assert!(!workspace.join("stolen").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gated_path_opens_only_for_a_task_that_carries_its_variable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let kube = root.join("kube");
        std::fs::create_dir_all(&kube).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(kube.join("token"), "sa-token").unwrap();
        let confinement =
            Confinement::new([root.join("state")]).gate("KUBECONFIG", [kube.to_str().unwrap()]);
        let read = format!("cat {}/token", kube.display());
        let (ok, out) = run_carrying(&confinement, &[], &read, &["KUBECONFIG"]);
        assert!(ok && out.contains("sa-token"), "{out}");
        let (ok, out) = run_carrying(&confinement, &[], &read, &[]);
        assert!(!ok, "{out}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_confined_command_still_reaches_the_engine_socket_handed_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().canonicalize().unwrap().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let socket = state.join("buildit.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            std::io::Write::write_all(&mut conn, b"pong").unwrap();
        });
        let (ok, out) = run(
            &Confinement::new([state.clone()]),
            &[],
            &format!(
                "python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); \
                 s.connect(\"{}\"); print(s.recv(4).decode())'",
                socket.display()
            ),
        );
        assert!(ok && out.contains("pong"), "{out}");
        server.join().unwrap();
    }
}
