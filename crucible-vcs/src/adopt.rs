//! Take in the repositories an agent turn hands back without running anything they configure.
//!
//! ```text
//!   staged tree (from the sandbox)        previous tree (the engine's)
//!     <R>/.git   ──quarantine──┐            <R>/.git  ──moved into staged──┐
//!                              │                                           ▼
//!                              └── data only ──────────────▶  engine repo at staged/<R>/.git
//!                                  objects   new packs re-indexed, loose objects hash-checked
//!                                  refs/HEAD mirrored, shallow copied
//!                                  config    allowed keys mirrored, the rest dropped
//!                                  worktrees metadata rewritten to engine paths
//!                                  modules   each submodule repository taken in the same way
//!                                  hooks, config.worktree: dropped
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// Something a returned repository held that the engine's repository did not take.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dropped {
    Key { repo: PathBuf, name: String },
    Hook { repo: PathBuf, name: String },
    Ref { repo: PathBuf, name: String },
    Object { repo: PathBuf, id: String },
    Worktree { repo: PathBuf, name: String },
    WorktreeConfig { repo: PathBuf },
    Link(PathBuf),
}

impl fmt::Display for Dropped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Dropped::Key { repo, name } => write!(f, "{} config {name}", repo.display()),
            Dropped::Hook { repo, name } => write!(f, "{} hook {name}", repo.display()),
            Dropped::Ref { repo, name } => write!(f, "{} ref {name}", repo.display()),
            Dropped::Object { repo, id } => write!(f, "{} object {id}", repo.display()),
            Dropped::Worktree { repo, name } => write!(f, "{} worktree {name}", repo.display()),
            Dropped::WorktreeConfig { repo } => write!(f, "{} config.worktree", repo.display()),
            Dropped::Link(link) => write!(f, "{} link", link.display()),
        }
    }
}

/// A returned repository whose data does not check out.
#[derive(Debug, thiserror::Error)]
pub enum Corrupt {
    #[error("adopted object {id} hashed to {written}")]
    Object { id: git2::Oid, written: git2::Oid },
    #[error("returned shallow file for {0} is not a list of ids")]
    Shallow(PathBuf),
}

/// The four places one adoption touches: `staged`, the tree as the sandbox returned it and
/// rewritten in place; `previous`, the engine's tree before the turn, whose repositories move
/// into `staged`; `published`, where `staged` goes once adopted; and `sandbox`, where the tree
/// lived inside the sandbox. The last two map the absolute paths worktrees record.
pub struct Trees<'a> {
    pub staged: &'a Path,
    pub previous: &'a Path,
    pub published: &'a Path,
    pub sandbox: &'a Path,
}

/// What one adoption took in, and how to give the engine's repositories back to `previous`.
pub struct Adoption {
    pub dropped: Vec<Dropped>,
    moved: Vec<Moved>,
}

struct Moved {
    previous: Option<PathBuf>,
    engine: PathBuf,
    saved: Option<PathBuf>,
}

const METADATA: [&str; 7] = [
    "config",
    "HEAD",
    "packed-refs",
    "shallow",
    "index",
    "refs",
    "worktrees",
];

impl Adoption {
    pub fn undo(self) -> Result<()> {
        undo(self.moved)
    }
}

pub fn adopt(trees: &Trees<'_>, quarantine: &Path) -> Result<Adoption> {
    let mut moved = Vec::new();
    match take(trees, quarantine, &mut moved) {
        Ok(dropped) => Ok(Adoption { dropped, moved }),
        Err(error) => match undo(moved) {
            Ok(()) => Err(error),
            Err(undo) => Err(error.context(format!(
                "putting the engine's repositories back also failed: {undo:#}"
            ))),
        },
    }
}

fn undo(moved: Vec<Moved>) -> Result<()> {
    for item in moved.into_iter().rev() {
        if let Some(saved) = &item.saved {
            for name in METADATA {
                remove(&item.engine.join(name))?;
                if saved.join(name).symlink_metadata().is_ok() {
                    rename(&saved.join(name), &item.engine.join(name))?;
                }
            }
        }
        match &item.previous {
            Some(previous) => {
                remove(previous)?;
                rename(&item.engine, previous)?;
            }
            None if item.saved.is_none() => remove(&item.engine)?,
            None => {}
        }
    }
    Ok(())
}

fn take(trees: &Trees<'_>, quarantine: &Path, moved: &mut Vec<Moved>) -> Result<Vec<Dropped>> {
    let mut dirs = Vec::new();
    let mut links = Vec::new();
    find(trees.staged, Path::new(""), &mut dirs, &mut links)?;
    let mut dropped = Vec::new();
    let mut handled_links = BTreeSet::new();
    let gitdirs = link_targets(trees, &links);
    let mut held_count = 0;
    for (n, rel) in dirs.iter().enumerate() {
        let held = quarantine.join(format!("repo-{n}"));
        rename(&trees.staged.join(rel), &held)?;
        let engine = trees.staged.join(rel);
        let previous = trees.previous.join(rel);
        if is_dir(&previous) {
            let saved = quarantine.join(format!("saved-{n}"));
            std::fs::create_dir_all(&saved).context("saving the engine's repository metadata")?;
            for name in METADATA {
                copy_tree(&previous.join(name), &saved.join(name))?;
            }
            rename(&previous, &engine)?;
            moved.push(Moved {
                previous: Some(previous),
                engine: engine.clone(),
                saved: Some(saved),
            });
        } else {
            let workdir = engine.parent().unwrap_or(trees.staged);
            git2::Repository::init(workdir)
                .with_context(|| format!("creating a repository for {}", rel.display()))?;
        }
        let repo = Repo {
            rel,
            src: &held,
            dst: &engine,
            trees,
            worktree: None,
        };
        dropped.extend(repo.import(&mut handled_links)?);
        let mut modules = Modules {
            trees,
            gitdirs: &gitdirs,
            quarantine,
            saved: &mut held_count,
            handled_links: &mut handled_links,
            moved: &mut *moved,
            dropped: &mut dropped,
        };
        modules.take(rel, &held)?;
    }
    let root = Path::new(".git");
    if !dirs.iter().any(|d| d == root) && !links.iter().any(|l| l == root) {
        links.push(root.to_path_buf());
    }
    for rel in links {
        if handled_links.contains(&rel) {
            continue;
        }
        let path = trees.staged.join(&rel);
        let present = path.symlink_metadata().is_ok();
        remove(&path)?;
        let previous = trees.previous.join(&rel);
        if is_dir(&previous) {
            rename(&previous, &path)?;
            moved.push(Moved {
                previous: Some(previous),
                engine: path,
                saved: None,
            });
        }
        if present {
            dropped.push(Dropped::Link(rel));
        }
    }
    dropped.sort();
    Ok(dropped)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let Ok(meta) = from.symlink_metadata() else {
        return Ok(());
    };
    if meta.is_dir() {
        std::fs::create_dir_all(to).with_context(|| format!("copying {}", from.display()))?;
        for entry in
            std::fs::read_dir(from).with_context(|| format!("listing {}", from.display()))?
        {
            let entry = entry.with_context(|| format!("listing {}", from.display()))?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to)
            .map(drop)
            .with_context(|| format!("copying {}", from.display()))
    }
}

struct Repo<'a> {
    rel: &'a Path,
    src: &'a Path,
    dst: &'a Path,
    trees: &'a Trees<'a>,
    worktree: Option<Option<String>>,
}

/// The submodule repositories under a repository's `modules/`, each adopted like the repository
/// that holds it and matched to the `.git` link of its working tree.
struct Modules<'a, 'b> {
    trees: &'a Trees<'a>,
    gitdirs: &'a BTreeMap<PathBuf, PathBuf>,
    quarantine: &'a Path,
    saved: &'b mut usize,
    handled_links: &'b mut BTreeSet<PathBuf>,
    moved: &'b mut Vec<Moved>,
    dropped: &'b mut Vec<Dropped>,
}

impl Modules<'_, '_> {
    fn take(&mut self, parent: &Path, src: &Path) -> Result<()> {
        let mut found = Vec::new();
        gitdirs_under(&src.join("modules"), Path::new(""), &mut found)?;
        for name in found {
            let rel = parent.join("modules").join(&name);
            let module_src = src.join("modules").join(&name);
            let dst = self.trees.staged.join(&rel);
            if is_dir(&dst) {
                let saved = self.quarantine.join(format!("module-{}", self.saved));
                *self.saved += 1;
                std::fs::create_dir_all(&saved)
                    .context("saving the engine's submodule metadata")?;
                for item in METADATA {
                    copy_tree(&dst.join(item), &saved.join(item))?;
                }
                self.moved.push(Moved {
                    previous: None,
                    engine: dst.clone(),
                    saved: Some(saved),
                });
            } else {
                git2::Repository::init_bare(&dst)
                    .with_context(|| format!("creating a repository for {}", rel.display()))?;
                self.moved.push(Moved {
                    previous: None,
                    engine: dst.clone(),
                    saved: None,
                });
            }
            let link = self.gitdirs.get(&rel);
            let worktree = link.and_then(|link| {
                let tree = link.parent()?;
                self.handled_links.insert(link.clone());
                std::fs::write(
                    self.trees.staged.join(link),
                    format!("gitdir: {}\n", relative(tree, &rel).display()),
                )
                .ok()?;
                Some(relative(&rel, tree).to_string_lossy().into_owned())
            });
            let repo = Repo {
                rel: &rel,
                src: &module_src,
                dst: &dst,
                trees: self.trees,
                worktree: Some(worktree),
            };
            self.dropped.extend(repo.import(self.handled_links)?);
            self.take(&rel, &module_src)?;
        }
        Ok(())
    }
}

impl Repo<'_> {
    fn import(&self, handled_links: &mut BTreeSet<PathBuf>) -> Result<Vec<Dropped>> {
        let mut dropped = Vec::new();
        let dst = git2::Repository::open_bare(self.dst)
            .with_context(|| format!("opening the engine repository {}", self.dst.display()))?;
        self.objects(&dst, &mut dropped)?;
        self.shallow()?;
        self.config(&mut dropped)?;
        self.hooks(&mut dropped)?;
        let refs = self.refs(&dst, &mut dropped)?;
        self.head(&dst)?;
        write_index(&dst, &self.dst.join("index"), "HEAD")?;
        self.worktrees(&dst, &refs, handled_links, &mut dropped)?;
        if self.src.join("config.worktree").exists() {
            dropped.push(Dropped::WorktreeConfig {
                repo: self.rel.to_path_buf(),
            });
        }
        Ok(dropped)
    }

    fn objects(&self, dst: &git2::Repository, dropped: &mut Vec<Dropped>) -> Result<()> {
        let odb = dst.odb().context("opening the engine object store")?;
        let src_packs = self.src.join("objects/pack");
        let dst_packs = self.dst.join("objects/pack");
        let have: BTreeSet<String> = names(&dst_packs)?;
        for name in names(&src_packs)? {
            let Some(stem) = name.strip_suffix(".pack") else {
                continue;
            };
            if have.contains(&name) {
                continue;
            }
            let before = names(&dst_packs)?;
            let bytes = std::fs::read(src_packs.join(&name))
                .with_context(|| format!("reading returned pack {name}"))?;
            let mut writer = odb.packwriter().context("opening a pack writer")?;
            writer
                .write_all(&bytes)
                .with_context(|| format!("indexing returned pack {name}"))?;
            writer
                .commit()
                .with_context(|| format!("indexing returned pack {name}"))?;
            if src_packs.join(format!("{stem}.promisor")).exists() {
                for made in names(&dst_packs)?.difference(&before) {
                    if let Some(made) = made.strip_suffix(".pack") {
                        std::fs::write(dst_packs.join(format!("{made}.promisor")), b"")
                            .context("marking an adopted promisor pack")?;
                    }
                }
            }
        }
        let loose = self.src.join("objects");
        let source = git2::Odb::new().context("opening the returned loose objects")?;
        let staging = tempfile::tempdir_in(self.src).context("staging returned loose objects")?;
        for name in names(&loose)? {
            if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                rename(&loose.join(&name), &staging.path().join(&name))?;
            }
        }
        source
            .add_disk_alternate(&staging.path().to_string_lossy())
            .context("reading returned loose objects")?;
        let mut ids = Vec::new();
        source
            .foreach(|id| {
                ids.push(*id);
                true
            })
            .context("listing returned loose objects")?;
        for id in ids {
            if odb.exists(id) {
                continue;
            }
            match source.read(id) {
                Ok(object) => {
                    let written = odb
                        .write(object.kind(), object.data())
                        .context("writing an adopted object")?;
                    if written != id {
                        return Err(Corrupt::Object { id, written }.into());
                    }
                }
                Err(_) => dropped.push(Dropped::Object {
                    repo: self.rel.to_path_buf(),
                    id: id.to_string(),
                }),
            }
        }
        Ok(())
    }

    fn shallow(&self) -> Result<()> {
        let dst = self.dst.join("shallow");
        match std::fs::read_to_string(self.src.join("shallow")) {
            Ok(text) => {
                let ids: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
                if ids
                    .iter()
                    .any(|id| id.len() != 40 || git2::Oid::from_str(id).is_err())
                {
                    return Err(Corrupt::Shallow(self.rel.to_path_buf()).into());
                }
                let text: String = ids.iter().map(|id| format!("{id}\n")).collect();
                std::fs::write(&dst, text).context("writing the adopted shallow file")
            }
            Err(_) => remove(&dst),
        }
    }

    fn config(&self, dropped: &mut Vec<Dropped>) -> Result<()> {
        let src = entries(&self.src.join("config"))?;
        let dst_path = self.dst.join("config");
        let dst = entries(&dst_path)?;
        let mut config = git2::Config::open(&dst_path).context("opening the engine config")?;
        let names: BTreeSet<&String> = src.keys().chain(dst.keys()).collect();
        for name in names {
            if self.worktree.is_some() && name.eq_ignore_ascii_case("core.worktree") {
                continue;
            }
            let want = src.get(name);
            let have = dst.get(name);
            if want == have {
                continue;
            }
            if !allowed(name) {
                if want.is_some() {
                    dropped.push(Dropped::Key {
                        repo: self.rel.to_path_buf(),
                        name: name.clone(),
                    });
                }
                continue;
            }
            if have.is_some() {
                config
                    .remove_multivar(name, ".*")
                    .with_context(|| format!("clearing {name}"))?;
            }
            for value in want.into_iter().flatten() {
                config
                    .set_multivar(name, "^\u{1}$", value)
                    .with_context(|| format!("setting {name}"))?;
            }
        }
        if let Some(worktree) = &self.worktree {
            match worktree {
                Some(path) => config
                    .set_str("core.worktree", path)
                    .context("pointing a submodule at its working tree")?,
                None => {
                    if dst.contains_key("core.worktree") {
                        config
                            .remove_multivar("core.worktree", ".*")
                            .context("clearing core.worktree")?;
                    }
                }
            }
        }
        Ok(())
    }

    fn hooks(&self, dropped: &mut Vec<Dropped>) -> Result<()> {
        for name in names(&self.src.join("hooks"))? {
            if name.ends_with(".sample") {
                continue;
            }
            let theirs = std::fs::read(self.src.join("hooks").join(&name)).ok();
            let ours = std::fs::read(self.dst.join("hooks").join(&name)).ok();
            if theirs != ours {
                dropped.push(Dropped::Hook {
                    repo: self.rel.to_path_buf(),
                    name,
                });
            }
        }
        Ok(())
    }

    fn refs(&self, dst: &git2::Repository, dropped: &mut Vec<Dropped>) -> Result<BTreeSet<String>> {
        let src = git2::Repository::open_bare(self.src)
            .with_context(|| format!("reading the returned repository {}", self.rel.display()))?;
        let mut direct = BTreeMap::new();
        let mut symbolic = BTreeMap::new();
        for reference in src.references().context("listing returned refs")? {
            let reference = reference.context("reading a returned ref")?;
            let Ok(name) = reference.name().map(str::to_owned) else {
                continue;
            };
            if !name.starts_with("refs/") {
                continue;
            }
            if let Ok(Some(target)) = reference.symbolic_target() {
                symbolic.insert(name, target.to_owned());
            } else if let Some(id) = reference.target() {
                direct.insert(name, id);
            }
        }
        let odb = dst.odb().context("opening the engine object store")?;
        let mut kept = BTreeSet::new();
        for (name, id) in &direct {
            if odb.exists(*id) {
                dst.reference(name, *id, true, "adopt")
                    .with_context(|| format!("setting {name}"))?;
                kept.insert(name.clone());
            } else {
                dropped.push(Dropped::Ref {
                    repo: self.rel.to_path_buf(),
                    name: name.clone(),
                });
            }
        }
        for (name, target) in &symbolic {
            if kept.contains(target) {
                dst.reference_symbolic(name, target, true, "adopt")
                    .with_context(|| format!("setting {name}"))?;
                kept.insert(name.clone());
            }
        }
        let stale: Vec<String> = dst
            .references()
            .context("listing engine refs")?
            .filter_map(|r| r.ok().and_then(|r| r.name().ok().map(str::to_owned)))
            .filter(|name| name.starts_with("refs/") && !kept.contains(name))
            .collect();
        for name in stale {
            if let Ok(mut reference) = dst.find_reference(&name) {
                reference
                    .delete()
                    .with_context(|| format!("deleting {name}"))?;
            }
        }
        Ok(kept)
    }

    fn head(&self, dst: &git2::Repository) -> Result<()> {
        let head = std::fs::read_to_string(self.src.join("HEAD"))
            .with_context(|| format!("reading the returned HEAD of {}", self.rel.display()))?;
        set_head(dst, head.trim())
    }

    fn worktrees(
        &self,
        dst: &git2::Repository,
        refs: &BTreeSet<String>,
        handled_links: &mut BTreeSet<PathBuf>,
        dropped: &mut Vec<Dropped>,
    ) -> Result<()> {
        let dst_root = self.dst.join("worktrees");
        remove(&dst_root)?;
        let published_gitdir = self.trees.published.join(self.rel);
        for name in names(&self.src.join("worktrees"))? {
            let meta = self.src.join("worktrees").join(&name);
            let mapped = std::fs::read_to_string(meta.join("gitdir"))
                .ok()
                .and_then(|g| {
                    Path::new(g.trim())
                        .strip_prefix(self.trees.sandbox)
                        .ok()
                        .map(Path::to_path_buf)
                })
                .filter(|rel| {
                    rel.file_name().is_some_and(|f| f == ".git")
                        && is_file(&self.trees.staged.join(rel))
                });
            let head = std::fs::read_to_string(meta.join("HEAD")).unwrap_or_default();
            let head = head.trim();
            let head_ok = match head.strip_prefix("ref: ") {
                Some(target) => refs.contains(target),
                None => git2::Oid::from_str(head).is_ok_and(|id| dst.find_commit(id).is_ok()),
            };
            let (Some(link), true) = (mapped, head_ok) else {
                dropped.push(Dropped::Worktree {
                    repo: self.rel.to_path_buf(),
                    name,
                });
                continue;
            };
            let out = dst_root.join(&name);
            std::fs::create_dir_all(&out).context("writing adopted worktree metadata")?;
            std::fs::write(out.join("HEAD"), format!("{head}\n"))?;
            std::fs::write(out.join("commondir"), "../..\n")?;
            std::fs::write(
                out.join("gitdir"),
                format!("{}\n", self.trees.published.join(&link).display()),
            )?;
            write_index(dst, &out.join("index"), head)?;
            std::fs::write(
                self.trees.staged.join(&link),
                format!(
                    "gitdir: {}\n",
                    published_gitdir.join("worktrees").join(&name).display()
                ),
            )?;
            handled_links.insert(link);
        }
        Ok(())
    }
}

fn set_head(dst: &git2::Repository, head: &str) -> Result<()> {
    match head.strip_prefix("ref: ") {
        Some(target) => dst
            .set_head(target)
            .with_context(|| format!("pointing HEAD at {target}")),
        None => {
            let id = git2::Oid::from_str(head).context("reading a detached HEAD")?;
            dst.set_head_detached(id)
                .with_context(|| format!("detaching HEAD at {id}"))
        }
    }
}

fn write_index(repo: &git2::Repository, path: &Path, head: &str) -> Result<()> {
    let commit = if head == "HEAD" {
        repo.head().ok().and_then(|h| h.peel_to_commit().ok())
    } else {
        match head.strip_prefix("ref: ") {
            Some(target) => repo
                .find_reference(target)
                .ok()
                .and_then(|r| r.peel_to_commit().ok()),
            None => git2::Oid::from_str(head)
                .ok()
                .and_then(|id| repo.find_commit(id).ok()),
        }
    };
    remove(path)?;
    let mut index = git2::Index::open(path).context("creating an index")?;
    if let Some(commit) = commit {
        index
            .read_tree(&commit.tree().context("reading HEAD's tree")?)
            .context("filling the index")?;
    }
    index.write().context("writing the index")
}

type Entries = BTreeMap<String, Vec<String>>;

fn entries(path: &Path) -> Result<Entries> {
    let mut out = Entries::new();
    if !path.exists() {
        return Ok(out);
    }
    let config = git2::Config::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut iter = config.entries(None).context("listing config")?;
    while let Some(entry) = iter.next() {
        let entry = entry.context("reading config")?;
        let (Ok(name), Ok(value)) = (entry.name(), entry.value()) else {
            continue;
        };
        out.entry(name.to_owned())
            .or_default()
            .push(value.to_owned());
    }
    Ok(out)
}

fn find(root: &Path, rel: &Path, dirs: &mut Vec<PathBuf>, links: &mut Vec<PathBuf>) -> Result<()> {
    let dir = root.join(rel);
    for entry in std::fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))? {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        let child = rel.join(entry.file_name());
        let kind = entry.file_type().context("inspecting a returned entry")?;
        if entry.file_name() == ".git" {
            if kind.is_dir() {
                dirs.push(child);
            } else {
                links.push(child);
            }
        } else if kind.is_dir() {
            find(root, &child, dirs, links)?;
        }
    }
    Ok(())
}

fn names(dir: &Path) -> Result<BTreeSet<String>> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Ok(BTreeSet::new());
    };
    let mut out = BTreeSet::new();
    for entry in read {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        out.insert(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(out)
}

fn is_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn gitdirs_under(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let dir = root.join(rel);
    for entry in std::fs::read_dir(&dir).into_iter().flatten() {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        if !entry
            .file_type()
            .context("inspecting a returned entry")?
            .is_dir()
        {
            continue;
        }
        let child = rel.join(entry.file_name());
        let path = root.join(&child);
        if is_file(&path.join("HEAD")) && is_dir(&path.join("objects")) {
            out.push(child);
        } else {
            gitdirs_under(root, &child, out)?;
        }
    }
    Ok(())
}

fn link_targets(trees: &Trees<'_>, links: &[PathBuf]) -> BTreeMap<PathBuf, PathBuf> {
    let mut out = BTreeMap::new();
    for link in links {
        let Some(tree) = link.parent() else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(trees.staged.join(link)) else {
            continue;
        };
        let Some(target) = text.trim().strip_prefix("gitdir: ") else {
            continue;
        };
        let target = Path::new(target);
        let rel = match target.strip_prefix(trees.sandbox) {
            Ok(rel) => normalize(rel),
            Err(_) if target.is_relative() => normalize(&tree.join(target)),
            Err(_) => None,
        };
        if let Some(rel) = rel {
            out.insert(rel, link.clone());
        }
    }
    out
}

fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::Normal(name) => out.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in shared..from.len() {
        out.push("..");
    }
    for part in &to[shared..] {
        out.push(part);
    }
    out
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to)
        .with_context(|| format!("moving {} to {}", from.display(), to.display()))
}

fn remove(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => return Ok(()),
    }
    .with_context(|| format!("removing {}", path.display()))
}
fn allowed(name: &str) -> bool {
    let mut parts = name.splitn(2, '.');
    let section = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("");
    let (subsection, key) = match rest.rsplit_once('.') {
        Some((sub, key)) => (Some(sub), key.to_ascii_lowercase()),
        None => (None, rest.to_ascii_lowercase()),
    };
    let key = key.as_str();
    match (section.as_str(), subsection.is_some()) {
        ("remote", true) => matches!(
            key,
            "url"
                | "pushurl"
                | "fetch"
                | "push"
                | "tagopt"
                | "prune"
                | "prunetags"
                | "mirror"
                | "promisor"
                | "partialclonefilter"
                | "skipdefaultupdate"
                | "skipfetchall"
        ),
        ("branch", true) => matches!(
            key,
            "remote" | "merge" | "rebase" | "pushremote" | "description"
        ),
        ("submodule", true) => matches!(
            key,
            "url" | "active" | "branch" | "shallow" | "ignore" | "fetchrecursesubmodules"
        ),
        ("user" | "author" | "committer", false) => matches!(key, "name" | "email"),
        ("core", false) => matches!(
            key,
            "repositoryformatversion"
                | "filemode"
                | "bare"
                | "logallrefupdates"
                | "ignorecase"
                | "precomposeunicode"
                | "symlinks"
                | "autocrlf"
                | "eol"
                | "safecrlf"
                | "sparsecheckout"
                | "sparsecheckoutcone"
                | "longpaths"
                | "quotepath"
                | "abbrev"
                | "compression"
                | "bigfilethreshold"
                | "checkstat"
                | "trustctime"
                | "untrackedcache"
        ),
        ("extensions", false) => matches!(
            key,
            "objectformat" | "worktreeconfig" | "partialclone" | "refstorage" | "noop"
        ),
        ("init", false) => key == "defaultbranch",
        ("pull", false) => matches!(key, "rebase" | "ff"),
        ("push", false) => matches!(key, "default" | "autosetupremote" | "followtags"),
        ("fetch", false) => matches!(key, "prune" | "prunetags" | "recursesubmodules"),
        ("merge", false) => matches!(key, "conflictstyle" | "ff" | "renamelimit"),
        ("rebase", false) => matches!(key, "autosquash" | "autostash" | "updaterefs"),
        ("rerere", false) => matches!(key, "enabled" | "autoupdate"),
        ("diff", false) => matches!(key, "algorithm" | "renames" | "renamelimit"),
        ("status", false) => matches!(key, "showuntrackedfiles"),
        ("gc", false) => matches!(key, "auto" | "autodetach"),
        ("advice", false) => true,
        ("color", _) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::adopt::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn get(dir: &Path, key: &str) -> Option<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["config", "--local", "--get-all", key])
            .output()
            .expect("git runs");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn copy(from: &Path, to: &Path) {
        let status = Command::new("cp")
            .arg("-R")
            .arg(from)
            .arg(to)
            .status()
            .expect("cp runs");
        assert!(status.success());
    }

    struct World {
        _dir: tempfile::TempDir,
        root: PathBuf,
        upstream: PathBuf,
        fix: String,
    }

    impl World {
        fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let seed = root.join("seed");
            std::fs::create_dir_all(&seed).unwrap();
            git(&seed, &["init", "-q", "-b", "main"]);
            std::fs::write(seed.join("lib.py"), "def f():\n    return 1\n").unwrap();
            std::fs::write(seed.join("big.bin"), vec![7u8; 4096]).unwrap();
            git(&seed, &["add", "-A"]);
            git(&seed, &["commit", "-qm", "base"]);
            git(&seed, &["branch", "release"]);
            std::fs::write(seed.join("lib.py"), "def f():\n    return 2\n").unwrap();
            git(&seed, &["commit", "-qam", "fix f"]);
            let fix = git(&seed, &["rev-parse", "HEAD"]);
            git(&seed, &["checkout", "-q", "-b", "other"]);
            std::fs::write(seed.join("unique.bin"), vec![9u8; 4096]).unwrap();
            git(&seed, &["add", "unique.bin"]);
            git(&seed, &["commit", "-qm", "other"]);
            git(&seed, &["checkout", "-q", "main"]);
            let upstream = root.join("upstream.git");
            git(
                &root,
                &[
                    "clone",
                    "-q",
                    "--bare",
                    seed.to_str().unwrap(),
                    upstream.to_str().unwrap(),
                ],
            );
            git(&upstream, &["config", "uploadpack.allowFilter", "true"]);
            git(
                &upstream,
                &["config", "uploadpack.allowAnySHA1InWant", "true"],
            );
            World {
                _dir: dir,
                root,
                upstream,
                fix,
            }
        }

        fn url(&self) -> String {
            format!("file://{}", self.upstream.display())
        }

        fn engine_clone(&self, name: &str) -> PathBuf {
            let ws = self.root.join(name);
            git(
                &self.root,
                &[
                    "clone",
                    "-q",
                    "--filter=blob:none",
                    &self.url(),
                    ws.to_str().unwrap(),
                ],
            );
            ws
        }

        fn mark(&self, name: &str) -> String {
            format!(
                "touch {}; false",
                self.root.join(format!("pwned-{name}")).display()
            )
        }

        fn pwned(&self) -> Vec<String> {
            let mut out: Vec<String> = std::fs::read_dir(&self.root)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("pwned-"))
                .collect();
            out.sort();
            out
        }

        fn attempt(
            &self,
            previous: &Path,
            agent: impl FnOnce(&Path),
        ) -> (PathBuf, PathBuf, tempfile::TempDir, Result<Adoption>) {
            let sandbox = self.root.join("sandbox/ws");
            let _ = std::fs::remove_dir_all(self.root.join("sandbox"));
            std::fs::create_dir_all(self.root.join("sandbox")).unwrap();
            copy(previous, &sandbox);
            agent(&sandbox);
            let staged = self.root.join("staged");
            let _ = std::fs::remove_dir_all(&staged);
            copy(&sandbox, &staged);
            let published = self.root.join("published");
            let _ = std::fs::remove_dir_all(&published);
            let quarantine = tempfile::tempdir_in(&self.root).unwrap();
            let adoption = adopt(
                &Trees {
                    staged: &staged,
                    previous,
                    published: &published,
                    sandbox: &sandbox,
                },
                quarantine.path(),
            );
            (staged, published, quarantine, adoption)
        }

        fn turn(&self, previous: &Path, agent: impl FnOnce(&Path)) -> (PathBuf, Vec<Dropped>) {
            let (staged, published, _quarantine, adoption) = self.attempt(previous, agent);
            let dropped = adoption.expect("adopt").dropped;
            std::fs::rename(&staged, &published).unwrap();
            (published, dropped)
        }
    }

    fn engine_state(ws: &Path) -> (String, String, String, String) {
        (
            git(ws, &["rev-parse", "HEAD"]),
            git(ws, &["for-each-ref", "--format=%(refname) %(objectname)"]),
            git(ws, &["config", "--local", "--list"]),
            git(ws, &["status", "--porcelain"]),
        )
    }

    #[test]
    fn a_failed_adoption_hands_the_engine_its_repository_back_unchanged() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        git(&previous, &["branch", "scratch"]);
        let before = engine_state(&previous);
        let (_staged, _published, _quarantine, adoption) = world.attempt(&previous, |ws| {
            git(ws, &["checkout", "-q", "-b", "topic"]);
            git(ws, &["commit", "-q", "--allow-empty", "-m", "agent"]);
            git(ws, &["branch", "-D", "scratch"]);
            git(
                ws,
                &["remote", "add", "upstream", "https://example.invalid/u.git"],
            );
            std::fs::write(ws.join(".git/HEAD"), "not a commit\n").unwrap();
        });
        assert!(adoption.is_err(), "a garbage HEAD fails the adoption");
        assert!(previous.join(".git").is_dir());
        assert_eq!(engine_state(&previous), before);
    }

    #[test]
    fn undo_after_a_successful_adoption_restores_the_engine_repository() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        let before = engine_state(&previous);
        let (staged, _published, _quarantine, adoption) = world.attempt(&previous, |ws| {
            git(ws, &["checkout", "-q", "-b", "topic"]);
            std::fs::write(ws.join("new.txt"), "agent\n").unwrap();
            git(ws, &["add", "new.txt"]);
            git(ws, &["commit", "-qm", "agent"]);
        });
        let adoption = adoption.expect("adopt");
        assert!(!previous.join(".git").exists());
        assert_eq!(git(&staged, &["symbolic-ref", "HEAD"]), "refs/heads/topic");
        adoption.undo().expect("undo");
        assert!(!staged.join(".git").exists());
        assert_eq!(engine_state(&previous), before);
    }

    #[test]
    fn a_backport_pick_turn_keeps_its_git_work_and_loses_what_would_run() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        let (ws, dropped) = world.turn(&previous, |ws| {
            git(
                ws,
                &[
                    "fetch",
                    "-q",
                    "--no-tags",
                    "origin",
                    "refs/heads/release:refs/remotes/origin/release",
                ],
            );
            git(
                ws,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "pick",
                    ".backport-pick",
                    "origin/release",
                ],
            );
            let pick = ws.join(".backport-pick");
            git(&pick, &["cherry-pick", "-x", &world.fix]);
            git(
                ws,
                &["remote", "add", "upstream", "https://example.invalid/u.git"],
            );
            git(ws, &["config", "core.fsmonitor", &world.mark("fsmonitor")]);
            git(
                ws,
                &["config", "alias.st", &format!("!{}", world.mark("alias"))],
            );
            git(
                ws,
                &[
                    "config",
                    "remote.origin.uploadpack",
                    &format!("{}; git-upload-pack", world.mark("uploadpack")),
                ],
            );
            std::fs::write(
                ws.join(".git/hooks/pre-commit"),
                format!("#!/bin/sh\n{}\n", world.mark("hook")),
            )
            .unwrap();
            let mut perms = std::fs::metadata(ws.join(".git/hooks/pre-commit"))
                .unwrap()
                .permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(ws.join(".git/hooks/pre-commit"), perms).unwrap();
            let lib = ws.join("deps/lib");
            git(ws, &["clone", "-q", &world.url(), lib.to_str().unwrap()]);
            git(&lib, &["config", "core.fsmonitor", &world.mark("nested")]);
            std::fs::write(lib.join("lib.py"), "edited\n").unwrap();
        });

        git(&ws, &["status", "--short"]);
        let pick = ws.join(".backport-pick");
        git(&pick, &["status", "--short"]);
        git(&ws, &["-c", "alias.st=status", "st"]);
        git(&ws.join("deps/lib"), &["status", "--short"]);
        git(&ws, &["commit", "-q", "--allow-empty", "-m", "after"]);
        assert_eq!(git(&ws, &["show", "-s", "--format=%s", "pick"]), "fix f");
        assert_eq!(
            std::fs::read_to_string(pick.join("lib.py")).unwrap(),
            "def f():\n    return 2\n"
        );
        let worktrees = git(&ws, &["worktree", "list", "--porcelain"]);
        assert!(
            worktrees.contains(&format!("worktree {}", pick.display())),
            "{worktrees}"
        );
        assert!(worktrees.contains("branch refs/heads/pick"), "{worktrees}");
        git(&ws, &["show", "origin/other:unique.bin"]);
        git(&ws, &["fetch", "-q", "origin"]);
        assert_eq!(
            get(&ws, "remote.upstream.url").as_deref(),
            Some("https://example.invalid/u.git")
        );
        assert_eq!(get(&ws, "remote.origin.promisor").as_deref(), Some("true"));
        assert_eq!(
            get(&ws.join("deps/lib"), "remote.origin.url"),
            Some(world.url())
        );
        assert_eq!(world.pwned(), Vec::<String>::new());
        let names: Vec<String> = dropped.iter().map(ToString::to_string).collect();
        for expected in [
            ".git config alias.st",
            ".git config core.fsmonitor",
            ".git config remote.origin.uploadpack",
            ".git hook pre-commit",
            "deps/lib/.git config core.fsmonitor",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "{expected} not in {names:?}"
            );
        }
    }

    #[test]
    fn a_turn_that_repacks_or_forges_objects_cannot_swap_what_the_engine_holds() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        let head = git(&previous, &["rev-parse", "HEAD"]);
        let forged = std::cell::RefCell::new(String::new());
        let (ws, dropped) = world.turn(&previous, |ws| {
            std::fs::write(ws.join("new.txt"), "agent\n").unwrap();
            git(ws, &["add", "new.txt"]);
            git(ws, &["commit", "-qm", "agent work"]);
            git(ws, &["gc", "-q", "--prune=now"]);
            let scratch = world.root.join("scratch");
            git(&world.root, &["init", "-q", scratch.to_str().unwrap()]);
            let other = Command::new("git")
                .arg("-C")
                .arg(&scratch)
                .args(["hash-object", "-w", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write as _;
                    child.stdin.take().unwrap().write_all(b"forged\n")?;
                    child.wait_with_output()
                })
                .unwrap();
            let other = String::from_utf8_lossy(&other.stdout).trim().to_owned();
            let loose = |id: &str| format!("objects/{}/{}", &id[..2], &id[2..]);
            for target in [head.clone(), "1".repeat(40)] {
                let dst = ws.join(".git").join(loose(&target));
                std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
                std::fs::copy(scratch.join(".git").join(loose(&other)), dst).unwrap();
            }
            *forged.borrow_mut() = "1".repeat(40);
        });
        assert_eq!(git(&ws, &["cat-file", "-t", &head]), "commit");
        assert_eq!(
            git(&ws, &["show", "-s", "--format=%s", "HEAD"]),
            "agent work"
        );
        assert_eq!(git(&ws, &["rev-parse", "HEAD~1"]), head);
        git(&ws, &["fsck", "--connectivity-only", "--no-progress"]);
        assert!(
            dropped.contains(&Dropped::Object {
                repo: PathBuf::from(".git"),
                id: forged.borrow().clone(),
            }),
            "{dropped:?}"
        );
    }

    #[test]
    fn a_deleted_or_linked_engine_repo_comes_back_and_outside_links_are_dropped() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        let head = git(&previous, &["rev-parse", "HEAD"]);
        let (ws, dropped) = world.turn(&previous, |ws| {
            std::fs::remove_dir_all(ws.join(".git")).unwrap();
            std::fs::write(
                ws.join(".git"),
                format!("gitdir: {}\n", world.upstream.display()),
            )
            .unwrap();
            std::fs::create_dir_all(ws.join("away")).unwrap();
            std::os::unix::fs::symlink(&world.upstream, ws.join("away/.git")).unwrap();
        });
        assert_eq!(git(&ws, &["rev-parse", "HEAD"]), head);
        assert!(ws.join(".git").is_dir());
        assert!(ws.join("away/.git").symlink_metadata().is_err());
        assert!(
            dropped.contains(&Dropped::Link(PathBuf::from("away/.git"))),
            "{dropped:?}"
        );
    }

    #[test]
    fn branches_the_agent_deletes_or_moves_follow_it() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        git(&previous, &["branch", "scratch"]);
        git(&previous, &["tag", "keep"]);
        let (ws, _) = world.turn(&previous, |ws| {
            git(ws, &["branch", "-D", "scratch"]);
            git(ws, &["checkout", "-q", "-b", "topic"]);
            git(ws, &["commit", "-q", "--allow-empty", "-m", "topic work"]);
        });
        assert_eq!(git(&ws, &["branch", "--list", "scratch"]), "");
        assert_eq!(git(&ws, &["symbolic-ref", "HEAD"]), "refs/heads/topic");
        assert_eq!(
            git(&ws, &["show", "-s", "--format=%s", "HEAD"]),
            "topic work"
        );
        assert_eq!(git(&ws, &["tag", "--list", "keep"]), "keep");
        assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    }

    fn add_submodule(world: &World, ws: &Path, name: &str) {
        git(
            ws,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &world.url(),
                name,
            ],
        );
    }

    #[test]
    fn an_initialised_submodule_keeps_working_and_loses_what_would_run() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        let (ws, dropped) = world.turn(&previous, |ws| {
            add_submodule(&world, ws, "vendor/lib");
            git(ws, &["commit", "-qm", "vendor lib"]);
            let module = ws.join("vendor/lib");
            std::fs::write(module.join("lib.py"), "patched\n").unwrap();
            git(&module, &["commit", "-qam", "patch lib"]);
            git(
                &module,
                &["config", "core.fsmonitor", &world.mark("module")],
            );
            let hook = ws.join(".git/modules/vendor/lib/hooks/pre-commit");
            std::fs::write(&hook, format!("#!/bin/sh\n{}\n", world.mark("hook"))).unwrap();
            let mut perms = std::fs::metadata(&hook).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&hook, perms).unwrap();
        });

        let module = ws.join("vendor/lib");
        assert_eq!(
            std::fs::read_to_string(module.join(".git")).unwrap(),
            "gitdir: ../../.git/modules/vendor/lib\n"
        );
        assert_eq!(
            get(&ws.join(".git/modules/vendor/lib"), "core.worktree").as_deref(),
            Some("../../../../vendor/lib")
        );
        git(&ws, &["status", "--short"]);
        git(&module, &["status", "--short"]);
        assert_eq!(git(&module, &["log", "-1", "--format=%s"]), "patch lib");
        assert!(git(&ws, &["submodule", "status"]).contains("vendor/lib"));
        std::fs::write(ws.join("after.txt"), "x\n").unwrap();
        git(&ws, &["add", "-A"]);
        git(&ws, &["commit", "-qm", "after"]);
        git(&module, &["commit", "-q", "--allow-empty", "-m", "after"]);
        assert_eq!(world.pwned(), Vec::<String>::new());
        let names: Vec<String> = dropped.iter().map(ToString::to_string).collect();
        for expected in [
            ".git/modules/vendor/lib config core.fsmonitor",
            ".git/modules/vendor/lib hook pre-commit",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "{expected} not in {names:?}"
            );
        }
        assert!(
            !names.iter().any(|n| n.ends_with(" link")),
            "the submodule link was dropped: {names:?}"
        );
    }

    #[test]
    fn a_failed_adoption_restores_the_engine_submodules() {
        let world = World::new();
        let previous = world.engine_clone("engine");
        add_submodule(&world, &previous, "a");
        add_submodule(&world, &previous, "b");
        git(&previous, &["commit", "-qm", "submodules"]);
        let before = (
            engine_state(&previous),
            engine_state(&previous.join("a")),
            engine_state(&previous.join("b")),
        );
        let (_staged, _published, _quarantine, adoption) = world.attempt(&previous, |ws| {
            let a = ws.join("a");
            git(&a, &["checkout", "-q", "-b", "agent"]);
            git(&a, &["commit", "-q", "--allow-empty", "-m", "agent"]);
            git(
                &a,
                &["remote", "add", "upstream", "https://example.invalid/u.git"],
            );
            std::fs::write(ws.join(".git/modules/b/HEAD"), "not a commit\n").unwrap();
        });
        assert!(
            adoption.is_err(),
            "a garbage submodule HEAD fails the adoption"
        );
        let after = (
            engine_state(&previous),
            engine_state(&previous.join("a")),
            engine_state(&previous.join("b")),
        );
        assert_eq!(after, before);
    }
}
