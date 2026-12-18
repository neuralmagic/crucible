#![allow(clippy::disallowed_macros)]

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

pub const EXCLUDED: [&str; 5] = [".mcp.json", ".claude", ".buildit", ".kube", ".jira"];

const GIT_DIR: &str = ".git";

/// What a context keeps of a `.git` directory: enough for git to read the history, none of the
/// config, hooks or logs.
const GIT_KEPT: [&str; 6] = ["HEAD", "index", "objects", "packed-refs", "refs", "shallow"];

pub const RESULTS_DIR: &str = ".buildit";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxName(String);

/// A Kubernetes label value: at most 63 characters of alphanumerics, `-`, `_`, `.`, alphanumeric
/// at both ends.
pub fn is_label_value(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    raw.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl SandboxName {
    pub fn parse(raw: &str) -> Result<Self> {
        if !is_label_value(raw) {
            bail!("invalid sandbox name {raw:?}");
        }
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelPath(String);

impl RelPath {
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.chars().any(char::is_control) {
            bail!("path {raw:?} must not contain control characters");
        }
        let mut parts = Vec::new();
        for comp in Path::new(raw).components() {
            match comp {
                Component::Normal(part) => {
                    let part = part
                        .to_str()
                        .ok_or_else(|| anyhow!("path {raw:?} is not utf-8"))?;
                    if EXCLUDED.contains(&part) {
                        bail!("path {raw:?} goes through {part}, which is never shipped");
                    }
                    if part == GIT_DIR {
                        bail!("path {raw:?} goes into a .git directory");
                    }
                    parts.push(part);
                }
                Component::CurDir => {}
                Component::ParentDir => bail!("path {raw:?} must not contain `..`"),
                Component::RootDir | Component::Prefix(_) => bail!("path {raw:?} must be relative"),
            }
        }
        if parts.is_empty() {
            bail!("path {raw:?} must name a subdirectory, not the root");
        }
        Ok(Self(parts.join("/")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxDir(String);

impl SandboxDir {
    pub fn parse(raw: &str) -> Result<Self> {
        let rest = raw.trim_end_matches('/');
        let ok = rest.starts_with('/')
            && rest[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
            && !raw.chars().any(|c| c.is_whitespace() || c.is_control());
        if !ok {
            bail!("invalid sandbox workdir {raw:?}: must be an absolute, normal path");
        }
        Ok(Self(rest.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    Openshell {
        workdir: SandboxDir,
    },
    // a local directory standing in for the sandbox, for tests and dev
    Local {
        dir: PathBuf,
        extra_roots: Vec<PathBuf>,
    },
}

/// A validated build context resolved against either the primary workspace or an explicit extra
/// root (such as a block worktree root).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedContext {
    Primary(RelPath),
    Extra { root: PathBuf, rel: RelPath },
}

impl ResolvedContext {
    pub fn rel(&self) -> &RelPath {
        match self {
            Self::Primary(rel) | Self::Extra { rel, .. } => rel,
        }
    }

    pub fn as_str(&self) -> &str {
        self.rel().as_str()
    }
}

impl Workspace {
    pub fn local(dir: PathBuf) -> Self {
        Self::Local {
            dir,
            extra_roots: Vec::new(),
        }
    }

    pub fn resolve_context(&self, raw: &str) -> Result<ResolvedContext> {
        let path = Path::new(raw);
        let (Workspace::Local { dir, extra_roots }, true) = (self, path.is_absolute()) else {
            return Ok(ResolvedContext::Primary(RelPath::parse(raw)?));
        };
        if let Ok(rel) = strip_local_root(dir, path, raw) {
            return Ok(ResolvedContext::Primary(rel));
        }
        for root in extra_roots {
            if let Ok(rel) = strip_local_root(root, path, raw) {
                return Ok(ResolvedContext::Extra {
                    root: root.clone(),
                    rel,
                });
            }
        }
        bail!("context {raw} is outside the workspace {}", dir.display())
    }

    pub fn fetch_context(&self, name: &SandboxName, ctx: &RelPath, dest: &Path) -> Result<()> {
        match self {
            Workspace::Openshell { workdir } => {
                fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
                openshell(&[
                    "sandbox",
                    "download",
                    name.as_str(),
                    &format!("{}/{}", workdir.0, ctx.as_str()),
                    &dest.to_string_lossy(),
                ])?;
                sanitize(dest)
            }
            Workspace::Local { dir, .. } => fetch_local_context(dir, ctx, dest),
        }
    }

    pub fn fetch_resolved_context(
        &self,
        name: &SandboxName,
        ctx: &ResolvedContext,
        dest: &Path,
    ) -> Result<()> {
        match ctx {
            ResolvedContext::Primary(rel) => self.fetch_context(name, rel, dest),
            ResolvedContext::Extra { root, rel } => fetch_local_context(root, rel, dest),
        }
    }

    // `results` is a directory named for the build id; it lands at .buildit/<id>
    pub fn publish(&self, name: &SandboxName, results: &Path) -> Result<()> {
        match self {
            Workspace::Openshell { workdir } => openshell(&[
                "sandbox",
                "upload",
                "--no-git-ignore",
                name.as_str(),
                &results.to_string_lossy(),
                &format!("{}/{RESULTS_DIR}/", workdir.0),
            ]),
            Workspace::Local { dir, .. } => {
                let id = results
                    .file_name()
                    .ok_or_else(|| anyhow!("results dir {} has no name", results.display()))?;
                let dest = dir.join(RESULTS_DIR).join(id);
                for d in [dir.join(RESULTS_DIR), dest.clone()] {
                    match fs::symlink_metadata(&d) {
                        Ok(m) if m.is_dir() => {}
                        Ok(_) => bail!("{} is not a directory", d.display()),
                        Err(_) => fs::create_dir(&d)
                            .with_context(|| format!("creating {}", d.display()))?,
                    }
                }
                copy_tree(results, &dest)
            }
        }
    }
}

fn strip_local_root(root: &Path, path: &Path, raw: &str) -> Result<RelPath> {
    let real = root.canonicalize().ok();
    let rel = path
        .strip_prefix(root)
        .ok()
        .or_else(|| real.as_deref().and_then(|r| path.strip_prefix(r).ok()))
        .ok_or_else(|| anyhow!("context {raw} is outside the workspace {}", root.display()))?;
    RelPath::parse(
        rel.to_str()
            .ok_or_else(|| anyhow!("path {raw:?} is not utf-8"))?,
    )
}

fn fetch_local_context(root: &Path, ctx: &RelPath, dest: &Path) -> Result<()> {
    let mut at = root.to_path_buf();
    for part in ctx.as_str().split('/') {
        at.push(part);
        if fs::symlink_metadata(&at)
            .with_context(|| format!("reading {}", ctx.as_str()))?
            .is_symlink()
        {
            bail!("the context {} goes through a symlink", ctx.as_str());
        }
    }
    stage_local(&at, dest)
}

fn openshell(args: &[&str]) -> Result<()> {
    let out = Command::new("openshell")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running openshell (is it on PATH?)")?;
    if !out.status.success() {
        bail!(
            "openshell {} failed ({}): {}",
            args[..2].join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Stages the local directory `src` as a build context at `dest`: copied, then sanitized.
pub fn stage_local(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    copy_tree(src, dest)?;
    sanitize(dest)
}

// copies files, dirs and links; never writes through a link already in `dest`
fn copy_tree(src: &Path, dest: &Path) -> Result<()> {
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry.with_context(|| format!("reading {}", src.display()))?;
        let (from, to) = (entry.path(), dest.join(entry.file_name()));
        let ft = entry.file_type()?;
        let existing = fs::symlink_metadata(&to).ok();
        if ft.is_dir() {
            match existing {
                Some(m) if m.is_dir() => {}
                Some(_) => bail!("{} is not a directory", to.display()),
                None => {
                    fs::create_dir(&to).with_context(|| format!("creating {}", to.display()))?
                }
            }
            copy_tree(&from, &to)?;
            continue;
        }
        if existing.is_some() {
            fs::remove_file(&to).with_context(|| format!("replacing {}", to.display()))?;
        }
        if ft.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)
                .with_context(|| format!("copying link {}", to.display()))?;
        } else if ft.is_file() {
            fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
        }
    }
    Ok(())
}

// drops excluded names, special files, links that resolve outside `root`, and all of a .git
// directory but GIT_KEPT
pub fn sanitize(root: &Path) -> Result<()> {
    let real_root = root
        .canonicalize()
        .with_context(|| format!("resolving {}", root.display()))?;
    sanitize_in(&real_root, root)
}

fn sanitize_in(real_root: &Path, dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let path = entry.path();
        let ft = entry.file_type()?;
        let name = entry.file_name();
        let excluded = name.to_str().is_some_and(|n| EXCLUDED.contains(&n));
        if ft.is_dir() && name.to_str() == Some(GIT_DIR) {
            trim_git(&path)?;
            sanitize_in(real_root, &path)?;
        } else if ft.is_dir() && !excluded {
            sanitize_in(real_root, &path)?;
        } else if ft.is_dir() {
            fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
        } else if excluded
            || (ft.is_symlink()
                && !path
                    .canonicalize()
                    .is_ok_and(|real| real.starts_with(real_root)))
            || !(ft.is_file() || ft.is_symlink())
        {
            tracing::info!("dropping {} from the build context", path.display());
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(())
}

fn trim_git(git: &Path) -> Result<()> {
    for entry in fs::read_dir(git).with_context(|| format!("reading {}", git.display()))? {
        let entry = entry.with_context(|| format!("reading {}", git.display()))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| GIT_KEPT.contains(&n))
        {
            continue;
        }
        let path = entry.path();
        tracing::info!("dropping {} from the build context", path.display());
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        }
        .with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::sandbox::ResolvedContext;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::process::Command;

    use crate::sandbox::{RelPath, SandboxDir, SandboxName, Workspace};

    fn touch(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn names_and_paths_stay_inside_their_bounds() {
        assert_eq!(RelPath::parse("./svc/api/").unwrap().as_str(), "svc/api");
        for bad in [
            "",
            ".",
            "/",
            "/abs",
            "..",
            "svc/../..",
            ".git",
            "a/.claude/x",
            "out/a\nb",
            "out\t",
        ] {
            assert!(RelPath::parse(bad).is_err(), "{bad:?}");
        }
        assert!(SandboxName::parse("ci-1_a.b").is_ok());
        for bad in ["", "-x", "--gateway=x", "a b", "a/b", &"x".repeat(64)] {
            assert!(SandboxName::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(SandboxDir::parse("/sandbox/w/").unwrap().0, "/sandbox/w");
        for bad in ["rel", "/", "/a/../b", "/a//b", "/a b"] {
            assert!(SandboxDir::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_local_workspace_takes_absolute_contexts_inside_it_alone() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let real = w.canonicalize().unwrap();
        let local = Workspace::local(w.to_path_buf());
        let at = |raw: &str| local.resolve_context(raw).map(|r| r.as_str().to_string());
        assert_eq!(at("svc/api").unwrap(), "svc/api");
        assert_eq!(at(&format!("{}/svc/api", w.display())).unwrap(), "svc/api");
        assert_eq!(
            at(&format!("{}/svc/./api/", real.display())).unwrap(),
            "svc/api"
        );
        for bad in [
            "/elsewhere/svc".to_string(),
            w.display().to_string(),
            format!("{}/svc/../../x", w.display()),
            format!("{}/svc/.git", w.display()),
            format!("{}-sibling/svc", w.display()),
        ] {
            assert!(at(&bad).is_err(), "{bad:?}");
        }
        let e = at("/elsewhere/svc").unwrap_err();
        assert!(format!("{e:#}").contains("outside the workspace"), "{e:#}");

        let sandbox = Workspace::Openshell {
            workdir: SandboxDir::parse("/sandbox/w").unwrap(),
        };
        assert_eq!(sandbox.resolve_context("svc").unwrap().as_str(), "svc");
        assert!(sandbox.resolve_context("/sandbox/w/svc").is_err());
    }

    #[test]
    fn local_fetch_keeps_inner_links_and_drops_exclusions_and_outer_links() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        touch(&w.join("svc/Dockerfile"), "FROM x");
        for git in [
            "config",
            "HEAD",
            "hooks/pre-commit",
            "logs/HEAD",
            "FETCH_HEAD",
            "refs/heads/main",
        ] {
            touch(&w.join("svc/.git").join(git), "x");
        }
        touch(&w.join("svc/sub/.mcp.json"), "x");
        touch(&w.join("secret"), "x");
        symlink("Dockerfile", w.join("svc/inner")).unwrap();
        symlink("../secret", w.join("svc/up")).unwrap();
        symlink(w.join("secret"), w.join("svc/abs")).unwrap();
        symlink("up", w.join("svc/via-up")).unwrap();
        symlink("svc", w.join("linked")).unwrap();
        let ws = Workspace::local(w.to_path_buf());
        let name = SandboxName::parse("sb").unwrap();
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("ctx");
        ws.fetch_context(&name, &RelPath::parse("svc").unwrap(), &dest)
            .unwrap();
        let mut names: Vec<String> = fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [".git", "Dockerfile", "inner", "sub"]);
        let mut git: Vec<String> = fs::read_dir(dest.join(".git"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        git.sort();
        assert_eq!(git, ["HEAD", "refs"]);
        assert_eq!(
            fs::read_link(dest.join("inner")).unwrap(),
            Path::new("Dockerfile")
        );
        assert_eq!(fs::read_dir(dest.join("sub")).unwrap().count(), 0);

        let err = ws
            .fetch_context(&name, &RelPath::parse("linked").unwrap(), &dest)
            .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
    }

    #[test]
    fn a_checkout_in_the_context_keeps_its_history_and_loses_its_credentials() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let repo = w.join("svc/repo");
        touch(&repo.join("setup.py"), "print('hi')\n");
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        git(&repo, &["tag", "v1.2.3"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://u:s3cret@example.com/r.git",
            ],
        );
        git(
            &repo,
            &["config", "http.extraHeader", "Authorization: Bearer s3cret"],
        );
        touch(
            &repo.join(".git/FETCH_HEAD"),
            "abc\t\tbranch 'main' of s3cret\n",
        );
        touch(&repo.join(".git/hooks/post-checkout"), "s3cret");
        let head = git(&repo, &["rev-parse", "HEAD"]);

        let ws = Workspace::local(w.to_path_buf());
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("ctx");
        ws.fetch_context(
            &SandboxName::parse("sb").unwrap(),
            &RelPath::parse("svc").unwrap(),
            &dest,
        )
        .unwrap();

        let shipped = dest.join("repo");
        assert_eq!(git(&shipped, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&shipped, &["describe", "--tags"]), "v1.2.3");
        assert_eq!(git(&shipped, &["status", "--porcelain"]), "");
        let mut stack = vec![shipped.join(".git")];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let body = fs::read(&path).unwrap();
                    assert!(
                        !body.windows(6).any(|w| w == b"s3cret"),
                        "{} carries the secret",
                        path.display()
                    );
                }
            }
        }
    }

    #[test]
    fn local_publish_never_writes_through_links() {
        let elsewhere = tempfile::tempdir().unwrap();
        let victim = elsewhere.path().join("victim");
        fs::write(&victim, "original").unwrap();
        let stage = tempfile::tempdir().unwrap();
        let results = stage.path().join("buildit-1");
        touch(&results.join("out/a.txt"), "new");
        let name = SandboxName::parse("sb").unwrap();

        for at in [".buildit", ".buildit/buildit-1", ".buildit/buildit-1/out"] {
            let work = tempfile::tempdir().unwrap();
            fs::create_dir_all(work.path().join(at).parent().unwrap()).unwrap();
            symlink(elsewhere.path(), work.path().join(at)).unwrap();
            let ws = Workspace::local(work.path().to_path_buf());
            assert!(ws.publish(&name, &results).is_err(), "{at}");
            assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 1, "{at}");
        }

        let work = tempfile::tempdir().unwrap();
        let planted = work.path().join(".buildit/buildit-1/out/a.txt");
        fs::create_dir_all(planted.parent().unwrap()).unwrap();
        symlink(&victim, &planted).unwrap();
        let ws = Workspace::local(work.path().to_path_buf());
        ws.publish(&name, &results).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
        assert_eq!(fs::read_to_string(&planted).unwrap(), "new");
    }

    #[test]
    fn extra_roots_admit_block_worktrees_without_exposing_sibling_state() {
        let pack = tempfile::tempdir().unwrap();
        let ws_dir = pack.path().join("workspace");
        let state_dir = pack.path().join("state");
        let blocks_dir = state_dir.join("plan-blocks");
        let block_ctx = blocks_dir.join("block-abc/svc");
        touch(&ws_dir.join("svc/Dockerfile"), "FROM main");
        touch(&block_ctx.join("Dockerfile"), "FROM block");
        touch(&state_dir.join("session.jsonl"), "secret");
        touch(&pack.path().join("crucible.toml"), "manifest");

        let ws = Workspace::Local {
            dir: ws_dir.clone(),
            extra_roots: vec![blocks_dir.clone()],
        };
        let resolved = ws.resolve_context(&block_ctx.to_string_lossy()).unwrap();
        assert_eq!(
            resolved,
            ResolvedContext::Extra {
                root: blocks_dir,
                rel: RelPath::parse("block-abc/svc").unwrap(),
            }
        );
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("ctx");
        ws.fetch_resolved_context(&SandboxName::parse("loop").unwrap(), &resolved, &dest)
            .unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("Dockerfile")).unwrap(),
            "FROM block"
        );

        for forbidden in [
            state_dir.to_string_lossy().into_owned(),
            state_dir.join("files").to_string_lossy().into_owned(),
            pack.path().to_string_lossy().into_owned(),
        ] {
            assert!(ws.resolve_context(&forbidden).is_err(), "{forbidden}");
        }
    }
}
