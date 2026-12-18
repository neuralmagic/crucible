//! Git-as-memory on the agent's workspace, via libgit2 (no `git` subprocess) except where a
//! partial clone's missing blobs must be fetched, which only the `git` binary does.
//! Wraps the porcelain equivalents of `add -A`, `diff --cached [--shortstat]`,
//! `commit`, `reset --hard`, and `clean -fd -e ...`.

use anyhow::{Context, Result};
use git2::{
    DiffFormat, DiffStatsFormat, IndexAddOption, ObjectType, Repository, ResetType, Status,
    StatusOptions,
};
use std::path::Path;

/// Guarantee `ws` is a git repo with at least one commit AND a commit identity, so the
/// keep/discard memory (commit / staged-diff / reset) actually works. In-pod loop images
/// bake the workspace as a plain source tree, and pre-baked clones carry no local
/// `user.name`/`email`, so both must be seeded here.
pub fn ensure_repo(ws: &Path) -> Result<()> {
    let existed = ws.join(".git").exists();
    let repo = if existed {
        Repository::open(ws).context("open existing workspace repo")?
    } else {
        Repository::init(ws).context("git init workspace")?
    };
    {
        let mut cfg = repo.config().context("open repo config")?;
        if cfg.get_string("user.name").is_err() {
            cfg.set_str("user.name", "autoresearch")
                .context("set user.name")?;
        }
        if cfg.get_string("user.email").is_err() {
            cfg.set_str("user.email", "autoresearch@crucible.local")
                .context("set user.email")?;
        }
    }
    if existed {
        return Ok(());
    }
    let mut index = repo.index().context("open index")?;
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .context("index add_all")?;
    index.write().context("write index")?;
    let tree_oid = index.write_tree().context("write tree")?;
    let tree = repo.find_tree(tree_oid).context("find tree")?;
    let sig = repo.signature().context("repo signature")?;
    repo.commit(
        Some("HEAD"),
        &sig,
        &sig,
        "autoresearch: baseline workspace",
        &tree,
        &[],
    )
    .context("initial commit")?;
    Ok(())
}

/// `git add -A`: stage new, modified, and deleted paths (honoring .gitignore, like porcelain).
pub fn stage_all(ws: &Path) -> Result<()> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let mut index = repo.index().context("open index")?;
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .context("index add_all")?;
    index.write().context("write index")?;
    Ok(())
}

/// The staged change as a unified diff (`git diff --cached`).
pub(crate) fn staged_diff(ws: &Path) -> Result<String> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let index = repo.index().context("open index")?;
    let head_tree = match repo.head() {
        Ok(h) => Some(h.peel_to_tree().context("peel HEAD to tree")?),
        Err(_) => None, // unborn HEAD: diff against the empty tree
    };
    let diff = repo
        .diff_tree_to_index(head_tree.as_ref(), Some(&index), None)
        .context("diff tree to index")?;

    let mut buf = String::new();
    diff.print(DiffFormat::Patch, |_delta, _hunk, line| {
        // Patch lines carry an origin marker for +/-/context; headers don't.
        if matches!(line.origin(), '+' | '-' | ' ') {
            buf.push(line.origin());
        }
        buf.push_str(&String::from_utf8_lossy(line.content()));
        true
    })
    .context("render patch")?;
    Ok(buf)
}

/// The staged change as a binary-safe, apply-able patch (`git diff --cached --binary`): text
/// hunks verbatim, binary deltas in libgit2's literal encoding, which [`apply_patch`] reads
/// back. Unlike [`staged_diff`] this is a carrier format, never a display one.
pub fn staged_patch(ws: &Path) -> Result<Vec<u8>> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let index = repo.index().context("open index")?;
    let head_tree = match repo.head() {
        Ok(h) => Some(h.peel_to_tree().context("peel HEAD to tree")?),
        Err(_) => None, // unborn HEAD: diff against the empty tree
    };
    let mut opts = git2::DiffOptions::new();
    opts.show_binary(true);
    let diff = repo
        .diff_tree_to_index(head_tree.as_ref(), Some(&index), Some(&mut opts))
        .context("diff tree to index")?;
    let mut patch = Vec::new();
    diff.print(DiffFormat::Patch, |_delta, _hunk, line| {
        if matches!(line.origin(), '+' | '-' | ' ') {
            patch.push(line.origin() as u8);
        }
        patch.extend_from_slice(line.content());
        true
    })
    .context("render patch")?;
    Ok(patch)
}

/// `git apply` to the working tree: apply `patch` (from [`staged_patch`] or
/// [`commits_since`]) without touching the index or committing.
pub fn apply_patch(ws: &Path, patch: &[u8]) -> Result<()> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let diff = git2::Diff::from_buffer(patch).context("parse patch")?;
    repo.apply(&diff, git2::ApplyLocation::WorkDir, None)
        .context("apply patch")?;
    Ok(())
}

/// `git clone --local`: a clone whose object store is hard-linked to the source's (libgit2
/// applies the same optimization as the CLI), with the workdir checked out at HEAD. A
/// hard-link failure (source and destination on different devices) is an error, not a
/// fallback: the caller decides whether to re-clone through the `git` binary with
/// `--no-hardlinks`.
pub fn clone_local(src: &Path, dst: &Path) -> Result<()> {
    let url = src
        .to_str()
        .with_context(|| format!("clone source {} is not UTF-8", src.display()))?;
    Repository::clone(url, dst).context("local clone for a task worktree")?;
    Ok(())
}

/// Does the index differ from HEAD? Counts deltas instead of checking shortstat text: some libgit2 builds
/// render a clean diff as `"0 files changed, …"`, so a string-emptiness check spuriously
/// commits empty snapshots.
pub(crate) fn has_staged_changes(ws: &Path) -> Result<bool> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let index = repo.index().context("open index")?;
    let head_tree = match repo.head() {
        Ok(h) => Some(h.peel_to_tree().context("peel HEAD to tree")?),
        Err(_) => None, // unborn HEAD: any staged path is a change
    };
    let diff = repo
        .diff_tree_to_index(head_tree.as_ref(), Some(&index), None)
        .context("diff tree to index")?;
    Ok(diff.stats().context("diff stats")?.files_changed() > 0)
}

/// One-line `git diff --cached --shortstat` (e.g. "3 files changed, 12 insertions(+)").
pub(crate) fn staged_shortstat(ws: &Path) -> Result<String> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let index = repo.index().context("open index")?;
    let head_tree = match repo.head() {
        Ok(h) => Some(h.peel_to_tree().context("peel HEAD to tree")?),
        Err(_) => None,
    };
    let diff = repo
        .diff_tree_to_index(head_tree.as_ref(), Some(&index), None)
        .context("diff tree to index")?;
    let stats = diff.stats().context("diff stats")?;
    let buf = stats
        .to_buf(DiffStatsFormat::SHORT, 80)
        .context("format shortstat")?;
    Ok(String::from_utf8_lossy(&buf).trim().to_string())
}

/// `git commit -m <msg>` of the current index onto HEAD. Returns the new commit's SHA.
pub(crate) fn commit_all(ws: &Path, msg: &str) -> Result<git2::Oid> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let mut index = repo.index().context("open index")?;
    let tree_oid = index.write_tree().context("write tree")?;
    let tree = repo.find_tree(tree_oid).context("find tree")?;
    let sig = repo
        .signature()
        .context("repo signature (user.name/email)")?;
    let parent = repo
        .head()
        .context("HEAD")?
        .peel_to_commit()
        .context("peel HEAD to commit")?;
    let oid = repo
        .commit(Some("HEAD"), &sig, &sig, msg, &tree, &[&parent])
        .context("commit")?;
    Ok(oid)
}

/// `git reset --hard <sha>`: roll the working tree + index to a specific commit.
pub(crate) fn reset_to(ws: &Path, sha: &str) -> Result<()> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let oid = git2::Oid::from_str(sha).with_context(|| format!("parse sha {sha}"))?;
    let obj = repo
        .find_object(oid, Some(ObjectType::Commit))
        .with_context(|| format!("find commit {sha}"))?;
    repo.reset(&obj, ResetType::Hard, None)
        .context("reset --hard <sha>")?;
    Ok(())
}

/// Whether `error` reports an object the repository does not hold.
fn missing_object(error: &git2::Error) -> bool {
    error.class() == git2::ErrorClass::Odb && error.code() == git2::ErrorCode::NotFound
}

/// The change `commit` made to `parent`, as a binary-safe patch. A partial clone holds every
/// commit and tree but not every blob; libgit2 cannot fetch them, so the `git` binary renders
/// the patch and lazily fetches what it needs from the promisor remote.
fn commit_patch(
    ws: &Path,
    repo: &Repository,
    parent: &git2::Commit<'_>,
    commit: &git2::Commit<'_>,
) -> Result<Vec<u8>> {
    let mut opts = git2::DiffOptions::new();
    opts.show_binary(true);
    let diff = repo
        .diff_tree_to_tree(
            Some(&parent.tree().context("parent tree")?),
            Some(&commit.tree().context("commit tree")?),
            Some(&mut opts),
        )
        .context("diff commit against its parent")?;
    let mut patch = Vec::new();
    match diff.print(DiffFormat::Patch, |_, _, line| {
        if matches!(line.origin(), '+' | '-' | ' ') {
            patch.push(line.origin() as u8);
        }
        patch.extend_from_slice(line.content());
        true
    }) {
        Ok(()) => Ok(patch),
        Err(e) if missing_object(&e) => {
            let parent = parent.id().to_string();
            let commit = commit.id().to_string();
            crate::cli::git(
                ws,
                [
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--binary",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &parent,
                    &commit,
                ],
            )
            .read_bytes()
            .context("render patch")
        }
        Err(e) => Err(e).context("render patch"),
    }
}

/// Whether `descendant` is reachable from `ancestor` in the workspace's commit graph.
pub fn descends(ws: &Path, descendant: &str, ancestor: &str) -> Result<bool> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let descendant =
        git2::Oid::from_str(descendant).with_context(|| format!("parse sha {descendant}"))?;
    let ancestor =
        git2::Oid::from_str(ancestor).with_context(|| format!("parse sha {ancestor}"))?;
    repo.graph_descendant_of(descendant, ancestor)
        .context("walking the workspace's commit graph")
}

/// The net change from `from` to `to`, as a binary-safe patch.
pub fn patch_between(ws: &Path, from: &str, to: &str) -> Result<Vec<u8>> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let from_id = git2::Oid::from_str(from).with_context(|| format!("parse sha {from}"))?;
    let to_id = git2::Oid::from_str(to).with_context(|| format!("parse sha {to}"))?;
    let from = repo
        .find_commit(from_id)
        .with_context(|| format!("find commit {from_id}"))?;
    let to = repo
        .find_commit(to_id)
        .with_context(|| format!("find commit {to_id}"))?;
    commit_patch(ws, &repo, &from, &to)
}

/// A commit on the walk to `base` whose parent object the workspace does not hold.
#[derive(Debug, thiserror::Error)]
#[error("the workspace does not hold the parent of commit {0}")]
struct MissingParent(git2::Oid);

/// How many ancestry fetches one walk may make before it gives up.
const ANCESTRY_FETCHES: usize = 3;

/// Fetch the ancestry a shallow or grafted workspace is missing, so the walk can reach `base`.
/// A shallow boundary is removed with `--unshallow`: libgit2 keeps treating a boundary commit as
/// parentless even after its parent object arrives. Otherwise the parent is fetched by id with a
/// negotiation-free fetch, which does not require the local history to be connected and brings
/// the parent's ancestors with it.
fn fetch_ancestry(ws: &Path, parent: git2::Oid) -> Result<()> {
    let remotes = crate::cli::git(ws, ["remote"])
        .read()
        .context("listing the workspace's remotes")?;
    let remote = remotes
        .lines()
        .map(str::trim)
        .find(|remote| !remote.is_empty())
        .context("the workspace has no remote to fetch its missing ancestry from")?;
    let repo = Repository::open(ws).context("open workspace repo")?;
    if repo.path().join("shallow").is_file() {
        let deepened = crate::cli::git(
            ws,
            [
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--recurse-submodules=no",
                "--unshallow",
                remote,
            ],
        )
        .read();
        if deepened.is_ok() {
            return Ok(());
        }
    }
    crate::cli::git(
        ws,
        [
            "-c",
            "fetch.negotiationAlgorithm=noop",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
            "--stdin",
            remote,
        ],
    )
    .stdin_bytes(parent.to_string().into_bytes())
    .read()
    .context("fetching the commit the workspace is missing")?;
    Ok(())
}

/// The first parent recorded in `commit`'s object, read from the raw commit so a shallow
/// workspace's graft does not hide it.
fn raw_parent(ws: &Path, commit: git2::Oid) -> Result<Option<git2::Oid>> {
    let raw = crate::cli::git(ws, ["cat-file", "-p", &commit.to_string()])
        .read()
        .context("reading the commit whose parent the workspace lacks")?;
    let headers = raw
        .split_once("\n\n")
        .map_or(raw.as_str(), |(headers, _)| headers);
    let Some(parent) = headers
        .lines()
        .find_map(|line| line.strip_prefix("parent "))
    else {
        return Ok(None);
    };
    Ok(Some(
        git2::Oid::from_str(parent.trim()).context("parse the missing parent's sha")?,
    ))
}

fn commits_since_once(ws: &Path, base: git2::Oid) -> Result<Vec<(String, Vec<u8>)>> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let mut commit = repo
        .head()
        .context("HEAD")?
        .peel_to_commit()
        .context("peel HEAD to commit")?;
    let mut out = Vec::new();
    while commit.id() != base {
        let parent = match commit.parent(0) {
            Ok(parent) => parent,
            Err(e) => {
                if e.code() == git2::ErrorCode::NotFound
                    && let Some(parent) = raw_parent(ws, commit.id())?
                {
                    return Err(MissingParent(parent).into());
                }
                return Err(e)
                    .with_context(|| format!("{} does not descend from {base}", commit.id()));
            }
        };
        let patch = commit_patch(ws, &repo, &parent, &commit)?;
        let summary =
            String::from_utf8_lossy(commit.summary_bytes().unwrap_or_default()).into_owned();
        out.push((summary, patch));
        commit = parent;
    }
    out.reverse();
    Ok(out)
}

/// The commits from `base` (exclusive) to `HEAD`, oldest first, following first parents, each as
/// its summary line and its change as a binary-safe patch.
pub(crate) fn commits_since(ws: &Path, base: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let base = git2::Oid::from_str(base).with_context(|| format!("parse sha {base}"))?;
    let mut fetched = 0;
    loop {
        match commits_since_once(ws, base) {
            Ok(out) => return Ok(out),
            Err(error) => {
                if let Some(missing) = error.downcast_ref::<MissingParent>()
                    && fetched < ANCESTRY_FETCHES
                {
                    fetch_ancestry(ws, missing.0)?;
                    fetched += 1;
                    continue;
                }
                return Err(error);
            }
        }
    }
}

/// Apply `patch` to the working tree and index, then commit it as `msg`.
pub(crate) fn apply_and_commit(ws: &Path, patch: &[u8], msg: &str) -> Result<git2::Oid> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let diff = git2::Diff::from_buffer(patch).context("parse patch")?;
    repo.apply(&diff, git2::ApplyLocation::Both, None)
        .context("apply patch")?;
    commit_all(ws, msg)
}

/// The tree `sha` points at, when the repository has that commit.
pub(crate) fn commit_tree(ws: &Path, sha: &str) -> Result<Option<String>> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let Ok(oid) = git2::Oid::from_str(sha) else {
        return Ok(None);
    };
    Ok(repo
        .find_commit(oid)
        .ok()
        .map(|commit| commit.tree_id().to_string()))
}

/// The current `HEAD` commit sha (the snapshot token when nothing changed to commit).
pub fn head_sha(ws: &Path) -> Result<String> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let commit = repo
        .head()
        .context("HEAD")?
        .peel_to_commit()
        .context("peel HEAD to commit")?;
    Ok(commit.id().to_string())
}

/// `git clean -fd -e <keep> ...`: remove untracked (not ignored) files and fully-untracked
/// directories, preserving the given workspace-relative paths (at any depth); leaves dirs that
/// still hold tracked files.
pub(crate) fn clean_untracked(ws: &Path, keep: &[&str]) -> Result<()> {
    let repo = Repository::open(ws).context("open workspace repo")?;
    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(false) // fully-untracked dirs collapse to one entry
        .include_ignored(false);
    let statuses = repo.statuses(Some(&mut opts)).context("status")?;
    for entry in statuses.iter() {
        if !entry.status().contains(Status::WT_NEW) {
            continue;
        }
        let Ok(raw) = entry.path() else { continue };
        let rel = raw.trim_end_matches('/'); // untracked dirs carry a trailing slash
        if is_kept(rel, keep) {
            continue;
        }
        remove_unless_kept(&ws.join(rel), rel, keep);
    }
    Ok(())
}

/// True when `rel` is a keep entry or lives under one.
fn is_kept(rel: &str, keep: &[&str]) -> bool {
    keep.iter()
        .any(|k| rel == *k || rel.starts_with(&format!("{k}/")))
}

/// True when `rel` is a strict ancestor of some keep entry, i.e. deleting it would take a kept
/// path with it.
fn holds_kept(rel: &str, keep: &[&str]) -> bool {
    keep.iter().any(|k| k.starts_with(&format!("{rel}/")))
}

/// Delete `full` (workspace-relative `rel`), except that a directory holding a nested keep entry
/// is descended into instead: status collapses a fully-untracked dir to a single entry, so a keep
/// like `out/traces` arrives here as the parent `out`, and `remove_dir_all` would take the kept
/// artifacts with it (it bypasses git, so the exclude buys nothing).
fn remove_unless_kept(full: &Path, rel: &str, keep: &[&str]) {
    if !full.is_dir() {
        let _ = std::fs::remove_file(full);
        return;
    }
    if !holds_kept(rel, keep) {
        let _ = std::fs::remove_dir_all(full);
        return;
    }
    let Ok(children) = std::fs::read_dir(full) else {
        return;
    };
    for child in children.flatten() {
        let name = child.file_name();
        let Some(name) = name.to_str() else { continue };
        let child_rel = format!("{rel}/{name}");
        if is_kept(&child_rel, keep) {
            continue;
        }
        remove_unless_kept(&child.path(), &child_rel, keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn init_repo(dir: &Path) -> Repository {
        let repo = Repository::init(dir).expect("init");
        {
            let mut cfg = repo.config().expect("config");
            cfg.set_str("user.name", "test").expect("name");
            cfg.set_str("user.email", "test@test").expect("email");
        }
        repo
    }

    fn commit_initial(repo: &Repository, ws: &Path) {
        fs::write(ws.join("tracked.txt"), "v1\n").expect("write");
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("find");
        let sig = repo.signature().expect("sig");
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .expect("commit");
    }

    /// Run git in `dir` with a fixed identity, no hooks, and return its trimmed stdout.
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@test",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/nonexistent",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn a_partial_clone_fetches_the_blobs_a_commit_patch_needs() {
        let tmp = tempdir();
        let origin = tmp.as_path().join("origin");
        std::fs::create_dir_all(origin.join("cmake")).expect("origin dirs");
        git(&origin, &["init", "-q", "-b", "main"]);
        git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        git(
            &origin,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        fs::write(origin.join("cmake/utils.cmake"), "v1\n").expect("text");
        fs::write(origin.join("blob.bin"), [0u8, 1, 2, 3]).expect("binary");
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "base"]);
        let base = git(&origin, &["rev-parse", "HEAD"]);
        fs::write(origin.join("cmake/utils.cmake"), "v2\n").expect("text");
        fs::write(origin.join("blob.bin"), [9u8, 8, 7, 6, 5]).expect("binary");
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "later"]);
        let tree = git(&origin, &["rev-parse", "HEAD^{tree}"]);

        let src = format!("file://{}", origin.display());
        let ws = tmp.as_path().join("workspace");
        git(
            tmp.as_path(),
            &[
                "clone",
                "-q",
                "--filter=blob:none",
                "--no-checkout",
                &src,
                ws.to_str().expect("utf-8"),
            ],
        );
        // A commit whose tree is the remote tip's, made without a checkout, so its blobs were
        // never fetched: what a task committing a fetched tree leaves behind.
        git(&ws, &["update-ref", "--no-deref", "HEAD", &base]);
        let commit = git(&ws, &["commit-tree", &tree, "-p", &base, "-m", "task edit"]);
        git(&ws, &["update-ref", "--no-deref", "HEAD", &commit]);

        let commits = commits_since(&ws, &base).expect("render through the git binary");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].0, "task edit");

        let fresh = tmp.as_path().join("fresh");
        git(
            tmp.as_path(),
            &["clone", "-q", &src, fresh.to_str().expect("utf-8")],
        );
        git(&fresh, &["checkout", "-q", &base]);
        apply_patch(&fresh, &commits[0].1).expect("the rendered patch applies");
        assert_eq!(
            fs::read_to_string(fresh.join("cmake/utils.cmake")).expect("text"),
            "v2\n"
        );
        assert_eq!(
            fs::read(fresh.join("blob.bin")).expect("binary"),
            [9u8, 8, 7, 6, 5]
        );
    }

    #[test]
    fn a_shallow_workspace_fetches_the_ancestry_a_commit_walk_needs() {
        let tmp = tempdir();
        let origin = tmp.as_path().join("origin");
        std::fs::create_dir_all(&origin).expect("origin dirs");
        git(&origin, &["init", "-q", "-b", "main"]);
        git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        fs::write(origin.join("tracked.txt"), "v1\n").expect("text");
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "base"]);
        let base = git(&origin, &["rev-parse", "HEAD"]);
        fs::write(origin.join("tracked.txt"), "v2\n").expect("text");
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "task edit"]);

        let src = format!("file://{}", origin.display());
        let ws = tmp.as_path().join("workspace");
        git(
            tmp.as_path(),
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                "--filter=blob:none",
                &src,
                ws.to_str().expect("utf-8"),
            ],
        );
        assert!(
            ws.join(".git/shallow").is_file(),
            "the workspace starts shallow"
        );

        let commits = commits_since(&ws, &base).expect("the walk fetches the ancestry it lacks");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].0, "task edit");

        let fresh = tmp.as_path().join("fresh");
        git(
            tmp.as_path(),
            &["clone", "-q", &src, fresh.to_str().expect("utf-8")],
        );
        git(&fresh, &["checkout", "-q", &base]);
        apply_patch(&fresh, &commits[0].1)
            .expect("the fetched ancestry renders an applicable patch");
        assert_eq!(
            fs::read_to_string(fresh.join("tracked.txt")).expect("text"),
            "v2\n"
        );
    }

    #[test]
    fn a_workspace_missing_a_parent_fetches_it_by_id() {
        let tmp = tempdir();
        let origin = tmp.as_path().join("origin");
        std::fs::create_dir_all(&origin).expect("origin dirs");
        git(&origin, &["init", "-q", "-b", "main"]);
        git(
            &origin,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        fs::write(origin.join("tracked.txt"), "v1\n").expect("text");
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "base"]);
        let base = git(&origin, &["rev-parse", "HEAD"]);
        fs::write(origin.join("tracked.txt"), "v2\n").expect("text");
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "task edit"]);

        let src = format!("file://{}", origin.display());
        let ws = tmp.as_path().join("workspace");
        assert!(
            std::process::Command::new("cp")
                .arg("-R")
                .arg(&origin)
                .arg(&ws)
                .status()
                .expect("cp runs")
                .success(),
            "the fixture copies the origin's loose objects"
        );
        git(&ws, &["remote", "add", "origin", &src]);
        git(&ws, &["config", "remote.origin.promisor", "true"]);
        git(
            &ws,
            &["config", "remote.origin.partialclonefilter", "blob:none"],
        );
        git(&ws, &["config", "core.repositoryformatversion", "1"]);
        let object = ws.join(".git/objects").join(&base[..2]).join(&base[2..]);
        assert!(object.is_file(), "the base commit is a loose object");
        fs::remove_file(&object).expect("remove the base commit");
        assert!(
            !object.exists(),
            "the workspace starts without the base commit"
        );
        assert!(!ws.join(".git/shallow").exists(), "not a shallow clone");

        let commits = commits_since(&ws, &base).expect("the walk fetches the parent by id");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].0, "task edit");

        let fresh = tmp.as_path().join("fresh");
        git(
            tmp.as_path(),
            &["clone", "-q", &src, fresh.to_str().expect("utf-8")],
        );
        git(&fresh, &["checkout", "-q", &base]);
        apply_patch(&fresh, &commits[0].1).expect("the fetched parent renders an applicable patch");
        assert_eq!(
            fs::read_to_string(fresh.join("tracked.txt")).expect("text"),
            "v2\n"
        );
    }

    #[test]
    fn clean_removes_untracked_but_keeps_excludes_and_tracked() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        let repo = init_repo(ws);
        commit_initial(&repo, ws);

        fs::write(ws.join("junk.txt"), "x").expect("junk");
        fs::create_dir_all(ws.join("scratch/nested")).expect("scratch");
        fs::write(ws.join("scratch/nested/a.txt"), "x").expect("nested");
        fs::create_dir_all(ws.join(".claude/skills")).expect("claude");
        fs::write(ws.join(".claude/skills/s.md"), "keep").expect("skill");
        fs::write(ws.join("RESULTS.md"), "keep").expect("results");

        clean_untracked(ws, &[".claude", "RESULTS.md"]).expect("clean");

        assert!(!ws.join("junk.txt").exists(), "untracked file removed");
        assert!(!ws.join("scratch").exists(), "untracked dir removed");
        assert!(ws.join(".claude/skills/s.md").exists(), ".claude kept");
        assert!(ws.join("RESULTS.md").exists(), "RESULTS.md kept");
        assert!(ws.join("tracked.txt").exists(), "tracked file kept");
    }

    #[test]
    fn clean_keeps_a_nested_path_inside_an_otherwise_doomed_dir() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        let repo = init_repo(ws);
        commit_initial(&repo, ws);

        // `out/` is fully untracked, so status collapses it to one entry even though only
        // `out/traces` is kept.
        fs::create_dir_all(ws.join("out/traces/deep")).expect("traces");
        fs::write(ws.join("out/traces/deep/t.json"), "trace").expect("trace");
        fs::write(ws.join("out/junk.txt"), "x").expect("junk");
        fs::create_dir_all(ws.join("out/build")).expect("build");
        fs::write(ws.join("out/build/o.a"), "x").expect("obj");

        clean_untracked(ws, &["out/traces"]).expect("clean");

        assert_eq!(
            fs::read_to_string(ws.join("out/traces/deep/t.json")).expect("kept"),
            "trace"
        );
        assert!(!ws.join("out/junk.txt").exists(), "sibling file removed");
        assert!(!ws.join("out/build").exists(), "sibling dir removed");
    }

    #[test]
    fn ensure_repo_inits_baked_tree_and_enables_commits() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        fs::write(ws.join("go.mod"), "module x\n").expect("write");
        assert!(!ws.join(".git").exists());

        ensure_repo(ws).expect("ensure_repo");
        assert!(ws.join(".git").exists(), "repo initialized");

        fs::write(ws.join("go.mod"), "module x\n// edit\n").expect("edit");
        stage_all(ws).expect("stage");
        let oid = commit_all(ws, "iter 1: keep").expect("commit on top of root");
        assert!(!oid.is_zero(), "got a real commit sha");

        ensure_repo(ws).expect("idempotent");
    }

    /// A same-size edit landing in the same second as the previous index write. libgit2
    /// compares mtime at one-second granularity unless built with USE_NSEC, so a stat-cache
    /// hit here would skip re-hashing and the edit would be staged as nothing.
    #[test]
    fn same_size_edit_in_the_same_second_is_still_staged() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        fs::write(ws.join("value.txt"), "1\n").expect("write");
        ensure_repo(ws).expect("baseline commit");
        for want in ["2", "3", "4", "5"] {
            fs::write(ws.join("value.txt"), format!("{want}\n")).expect("edit");
            stage_all(ws).expect("stage");
            assert!(
                has_staged_changes(ws).expect("dirty check"),
                "a same-size edit to {want} must be seen as a staged change"
            );
            commit_all(ws, "keep").expect("commit");
        }
    }

    #[test]
    fn has_staged_changes_is_false_on_a_clean_tree() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        fs::write(ws.join("f.txt"), "v0\n").expect("write");
        ensure_repo(ws).expect("ensure_repo commits the baked tree");
        stage_all(ws).expect("stage");
        assert!(
            !has_staged_changes(ws).expect("clean check"),
            "clean tree has no staged changes"
        );
        fs::write(ws.join("f.txt"), "v0\nedit\n").expect("edit");
        stage_all(ws).expect("stage");
        assert!(
            has_staged_changes(ws).expect("dirty check"),
            "an edit is a staged change"
        );
    }

    #[test]
    fn a_staged_patch_round_trips_through_apply_with_text_and_binary_files() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        let repo = init_repo(ws);
        commit_initial(&repo, ws);
        fs::write(
            ws.join("gone.txt"),
            "bye
",
        )
        .expect("seed");
        stage_all(ws).expect("stage");
        commit_all(ws, "seed gone").expect("commit");

        fs::write(
            ws.join("tracked.txt"),
            "v2
",
        )
        .expect("edit");
        fs::remove_file(ws.join("gone.txt")).expect("delete");
        fs::write(
            ws.join("new.txt"),
            "added
",
        )
        .expect("add");
        fs::write(ws.join("blob.bin"), [0u8, 159, 146, 150, 255, 0, 7, 42]).expect("binary");
        stage_all(ws).expect("stage");
        let patch = staged_patch(ws).expect("patch");
        assert!(
            patch.windows(4).any(|w| w == b"diff"),
            "the patch carries a diff header: {:?}",
            String::from_utf8_lossy(&patch[..patch.len().min(200)])
        );

        // A fresh clone at HEAD is the patch's base, the state a fan-out worktree starts from.
        let fresh = tmp.as_path().parent().map(|p| {
            p.join(format!(
                "{}-fresh",
                tmp.as_path().file_name().unwrap().to_string_lossy()
            ))
        });
        let fresh = fresh.expect("parent");
        let _ = std::fs::remove_dir_all(&fresh);
        Repository::clone(ws.to_str().expect("utf-8 path"), &fresh).expect("clone at HEAD");

        apply_patch(&fresh, &patch).expect("apply");
        assert_eq!(
            fs::read_to_string(fresh.join("tracked.txt")).expect("text"),
            "v2\n"
        );
        assert!(!fresh.join("gone.txt").exists(), "deletion applied");
        assert_eq!(
            fs::read_to_string(fresh.join("new.txt")).expect("new"),
            "added\n"
        );
        assert_eq!(
            fs::read(fresh.join("blob.bin")).expect("binary"),
            [0u8, 159, 146, 150, 255, 0, 7, 42],
            "the binary file's bytes survive the round trip"
        );
        let _ = std::fs::remove_dir_all(&fresh);
    }

    #[cfg(unix)]
    #[test]
    fn a_local_clone_hard_links_objects_and_checks_out_the_workdir() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        let repo = init_repo(ws);
        commit_initial(&repo, ws);
        let object = ws.join(".git/objects");
        let source = walk_one(&object).expect("an object file");

        let dst = tmp.as_path().parent().map(|p| {
            p.join(format!(
                "{}-dst",
                tmp.as_path().file_name().unwrap().to_string_lossy()
            ))
        });
        let dst = dst.expect("parent");
        let _ = std::fs::remove_dir_all(&dst);
        clone_local(ws, &dst).expect("clone");
        assert!(dst.join("tracked.txt").exists(), "workdir checked out");
        let cloned = dst
            .join(".git/objects")
            .join(source.strip_prefix(&object).expect("under objects"));
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            source.metadata().expect("stat").ino(),
            cloned.metadata().expect("stat").ino(),
            "the clone's objects are the source's, by hard link"
        );
        let _ = std::fs::remove_dir_all(&dst);
    }

    /// The first regular file under `dir`, any depth.
    fn walk_one(dir: &Path) -> Option<std::path::PathBuf> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(dir).ok()?;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_none() {
                    return Some(path);
                }
            }
        }
        None
    }

    #[test]
    fn commit_then_reset_hard_round_trips() {
        let tmp = tempdir();
        let ws = tmp.as_path();
        let repo = init_repo(ws);
        commit_initial(&repo, ws);

        fs::write(ws.join("tracked.txt"), "v2\n").expect("modify");
        stage_all(ws).expect("stage");
        let stat = staged_shortstat(ws).expect("shortstat");
        assert!(stat.contains("1 file changed"), "shortstat: {stat}");
        let diff = staged_diff(ws).expect("diff");
        assert!(diff.contains("-v1") && diff.contains("+v2"), "diff: {diff}");

        let head = head_sha(ws).expect("head sha");
        reset_to(ws, &head).expect("reset");
        assert_eq!(fs::read_to_string(ws.join("tracked.txt")).unwrap(), "v1\n");
    }

    /// Minimal unique temp dir without pulling in a crate.
    fn tempdir() -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "epp-vcs-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&base).expect("mkdir tmp");
        TempDir(base)
    }

    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn as_path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
