//! Ephemeral bare-repository bridge for Postgres-backed draft git stores: hydrates stored objects
//! and refs into a scratch bare repo, builds commits from file maps, checks ancestry, extracts
//! trees, and harvests newly written objects after `git receive-pack`.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum BareStoreError {
    #[error("unsupported git object type {0}")]
    UnsupportedObjectType(String),
    #[error("unknown git object kind {0:?}")]
    UnknownObjectKind(String),
    #[error("stored git object {expected} hashed to {actual} on hydration")]
    ObjectTampered { expected: String, actual: String },
    #[error("empty path in git tree")]
    EmptyPath,
    #[error("path conflict at {0:?}: both file and directory")]
    PathConflict(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitObjectKind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl GitObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }

    fn to_git2(self) -> git2::ObjectType {
        match self {
            Self::Commit => git2::ObjectType::Commit,
            Self::Tree => git2::ObjectType::Tree,
            Self::Blob => git2::ObjectType::Blob,
            Self::Tag => git2::ObjectType::Tag,
        }
    }

    fn from_git2(kind: git2::ObjectType) -> Result<Self> {
        match kind {
            git2::ObjectType::Commit => Ok(Self::Commit),
            git2::ObjectType::Tree => Ok(Self::Tree),
            git2::ObjectType::Blob => Ok(Self::Blob),
            git2::ObjectType::Tag => Ok(Self::Tag),
            other => Err(BareStoreError::UnsupportedObjectType(other.to_string()).into()),
        }
    }
}

impl TryFrom<&str> for GitObjectKind {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self> {
        match value {
            "commit" => Ok(Self::Commit),
            "tree" => Ok(Self::Tree),
            "blob" => Ok(Self::Blob),
            "tag" => Ok(Self::Tag),
            other => Err(BareStoreError::UnknownObjectKind(other.to_string()).into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitObject {
    pub oid: String,
    pub kind: GitObjectKind,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CommitSpec<'a> {
    pub author_name: &'a str,
    pub author_email: &'a str,
    pub message: &'a str,
    pub parents: &'a [&'a str],
    pub timestamp_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub oid: String,
    pub parents: Vec<String>,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub timestamp_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedEntry {
    pub path: String,
    pub content: Vec<u8>,
    pub is_symlink: bool,
    pub is_submodule: bool,
}

/// Scratch bare repository hydrated from a database-backed object and ref set.
pub struct BareRepo {
    dir: tempfile::TempDir,
}

impl BareRepo {
    /// Create a scratch bare repository populated with `objects`, `refs`, and `HEAD` pointing at
    /// `refs/heads/{head_branch}`. Refuses any object whose bytes no longer hash to its recorded
    /// OID.
    pub fn hydrate(
        objects: &[GitObject],
        refs: &[(String, String)],
        head_branch: &str,
    ) -> Result<Self> {
        let dir = tempfile::tempdir().context("creating scratch bare git repo")?;
        let repo = git2::Repository::init_bare(dir.path()).context("initializing bare git repo")?;
        {
            let odb = repo.odb().context("opening bare repo odb")?;
            for obj in objects {
                let written = odb
                    .write(obj.kind.to_git2(), &obj.content)
                    .with_context(|| format!("writing git {} {}", obj.kind.as_str(), obj.oid))?;
                if written.to_string() != obj.oid {
                    return Err(BareStoreError::ObjectTampered {
                        expected: obj.oid.clone(),
                        actual: written.to_string(),
                    }
                    .into());
                }
            }
        }
        for (ref_name, oid_hex) in refs {
            let oid = git2::Oid::from_str(oid_hex)
                .with_context(|| format!("parsing oid {oid_hex:?} for ref {ref_name}"))?;
            repo.reference(ref_name, oid, true, "hydrate")
                .with_context(|| format!("setting ref {ref_name}"))?;
        }
        repo.set_head(&format!("refs/heads/{head_branch}"))
            .with_context(|| format!("setting HEAD to refs/heads/{head_branch}"))?;
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Re-open the bare repository from disk so objects written by an external `git` subprocess
    /// (such as `git receive-pack`) are visible to libgit2.
    fn reopen(&self) -> Result<git2::Repository> {
        git2::Repository::open_bare(self.dir.path()).context("reopening scratch bare git repo")
    }

    /// Write `files` as a tree, create a commit with `spec`, and advance `refs/heads/{branch}` to
    /// the new commit OID.
    pub fn commit_files(
        &self,
        branch: &str,
        files: &BTreeMap<String, Vec<u8>>,
        spec: &CommitSpec<'_>,
    ) -> Result<String> {
        let repo = self.reopen()?;
        let tree_oid = write_nested_tree(&repo, files)?;
        let tree = repo.find_tree(tree_oid).context("loading built git tree")?;
        let mut parent_commits = Vec::with_capacity(spec.parents.len());
        for parent_hex in spec.parents {
            let parent_oid = git2::Oid::from_str(parent_hex)
                .with_context(|| format!("parsing parent commit oid {parent_hex:?}"))?;
            let commit = repo
                .find_commit(parent_oid)
                .with_context(|| format!("loading parent commit {parent_hex}"))?;
            parent_commits.push(commit);
        }
        let parent_refs: Vec<&git2::Commit<'_>> = parent_commits.iter().collect();
        let time = git2::Time::new(spec.timestamp_secs, 0);
        let sig = git2::Signature::new(spec.author_name, spec.author_email, &time)
            .context("building git commit signature")?;
        let ref_name = format!("refs/heads/{branch}");
        let oid = repo
            .commit(None, &sig, &sig, spec.message, &tree, &parent_refs)
            .context("creating git commit")?;
        repo.reference(&ref_name, oid, true, "commit")
            .with_context(|| format!("advancing {ref_name}"))?;
        Ok(oid.to_string())
    }

    /// Return every object in the repository whose OID is not in `known_oids`.
    pub fn harvest_new_objects(&self, known_oids: &HashSet<String>) -> Result<Vec<GitObject>> {
        let repo = self.reopen()?;
        let odb = repo.odb().context("opening bare repo odb for harvest")?;
        let mut oids = Vec::new();
        odb.foreach(|oid| {
            let hex = oid.to_string();
            if !known_oids.contains(&hex) {
                oids.push((*oid, hex));
            }
            true
        })
        .context("enumerating bare repo objects")?;
        let mut out = Vec::with_capacity(oids.len());
        for (oid, hex) in oids {
            let obj = odb
                .read(oid)
                .with_context(|| format!("reading git object {hex}"))?;
            out.push(GitObject {
                oid: hex,
                kind: GitObjectKind::from_git2(obj.kind())?,
                content: obj.data().to_vec(),
            });
        }
        Ok(out)
    }

    /// Return all direct references in the repository as `ref_name -> oid`.
    pub fn list_refs(&self) -> Result<BTreeMap<String, String>> {
        let repo = self.reopen()?;
        let mut out = BTreeMap::new();
        for reference in repo.references().context("listing bare repo references")? {
            let reference = reference.context("reading bare repo reference")?;
            let Ok(name) = reference.name() else {
                continue;
            };
            if let Some(target) = reference.target() {
                out.insert(name.to_string(), target.to_string());
            }
        }
        Ok(out)
    }

    /// Whether `ancestor_oid` is equal to or an ancestor of `descendant_oid`.
    pub fn is_ancestor(&self, ancestor_oid: &str, descendant_oid: &str) -> Result<bool> {
        if ancestor_oid == descendant_oid {
            return Ok(true);
        }
        let repo = self.reopen()?;
        let anc = git2::Oid::from_str(ancestor_oid)
            .with_context(|| format!("parsing ancestor oid {ancestor_oid:?}"))?;
        let desc = git2::Oid::from_str(descendant_oid)
            .with_context(|| format!("parsing descendant oid {descendant_oid:?}"))?;
        repo.graph_descendant_of(desc, anc)
            .with_context(|| format!("checking ancestry {ancestor_oid} -> {descendant_oid}"))
    }

    /// Metadata of a stored commit.
    pub fn commit_info(&self, commit_oid: &str) -> Result<CommitInfo> {
        let repo = self.reopen()?;
        let oid = git2::Oid::from_str(commit_oid)
            .with_context(|| format!("parsing commit oid {commit_oid:?}"))?;
        let commit = repo
            .find_commit(oid)
            .with_context(|| format!("loading commit {commit_oid}"))?;
        let author = commit.author();
        Ok(CommitInfo {
            oid: commit.id().to_string(),
            parents: commit.parent_ids().map(|p| p.to_string()).collect(),
            message: commit.message().unwrap_or_default().to_string(),
            author_name: author.name().unwrap_or_default().to_string(),
            author_email: author.email().unwrap_or_default().to_string(),
            timestamp_secs: author.when().seconds(),
        })
    }

    /// Walk `commit_oid`'s tree recursively and return every file entry.
    pub fn extract_tree(&self, commit_oid: &str) -> Result<Vec<ExtractedEntry>> {
        let repo = self.reopen()?;
        let oid = git2::Oid::from_str(commit_oid)
            .with_context(|| format!("parsing commit oid {commit_oid:?}"))?;
        let commit = repo
            .find_commit(oid)
            .with_context(|| format!("loading commit {commit_oid}"))?;
        let tree = commit.tree().context("loading commit tree")?;
        let mut entries = Vec::new();
        walk_tree(&repo, &tree, "", &mut entries)?;
        Ok(entries)
    }
}

enum DirNode {
    File(Vec<u8>),
    Dir(BTreeMap<String, DirNode>),
}

fn write_nested_tree(
    repo: &git2::Repository,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<git2::Oid> {
    let mut root = BTreeMap::new();
    for (path, content) in files {
        let segments: Vec<&str> = path.split('/').collect();
        insert_node(&mut root, &segments, content)?;
    }
    build_tree_node(repo, &root)
}

fn insert_node(
    dir: &mut BTreeMap<String, DirNode>,
    segments: &[&str],
    content: &[u8],
) -> Result<()> {
    let Some((&head, tail)) = segments.split_first() else {
        return Err(BareStoreError::EmptyPath.into());
    };
    if tail.is_empty() {
        dir.insert(head.to_string(), DirNode::File(content.to_vec()));
        return Ok(());
    }
    let child = dir
        .entry(head.to_string())
        .or_insert_with(|| DirNode::Dir(BTreeMap::new()));
    let DirNode::Dir(map) = child else {
        return Err(BareStoreError::PathConflict(head.to_string()).into());
    };
    insert_node(map, tail, content)
}

fn build_tree_node(repo: &git2::Repository, dir: &BTreeMap<String, DirNode>) -> Result<git2::Oid> {
    let mut builder = repo.treebuilder(None).context("creating git treebuilder")?;
    for (name, node) in dir {
        match node {
            DirNode::File(bytes) => {
                let blob_oid = repo.blob(bytes).context("writing git blob")?;
                builder
                    .insert(name, blob_oid, 0o100644)
                    .with_context(|| format!("inserting blob {name}"))?;
            }
            DirNode::Dir(children) => {
                let sub_oid = build_tree_node(repo, children)?;
                builder
                    .insert(name, sub_oid, 0o040000)
                    .with_context(|| format!("inserting subtree {name}"))?;
            }
        }
    }
    builder.write().context("writing git tree")
}

fn walk_tree(
    repo: &git2::Repository,
    tree: &git2::Tree<'_>,
    prefix: &str,
    out: &mut Vec<ExtractedEntry>,
) -> Result<()> {
    for entry in tree.iter() {
        let name = entry.name().context("non-utf8 entry name in git tree")?;
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        match entry.filemode() {
            0o040000 => {
                let sub = repo
                    .find_tree(entry.id())
                    .with_context(|| format!("loading subtree {path}"))?;
                walk_tree(repo, &sub, &path, out)?;
            }
            0o120000 => {
                let blob = repo
                    .find_blob(entry.id())
                    .with_context(|| format!("loading symlink blob {path}"))?;
                out.push(ExtractedEntry {
                    path,
                    content: blob.content().to_vec(),
                    is_symlink: true,
                    is_submodule: false,
                });
            }
            0o160000 => {
                out.push(ExtractedEntry {
                    path,
                    content: Vec::new(),
                    is_symlink: false,
                    is_submodule: true,
                });
            }
            _ => {
                let blob = repo
                    .find_blob(entry.id())
                    .with_context(|| format!("loading blob {path}"))?;
                out.push(ExtractedEntry {
                    path,
                    content: blob.content().to_vec(),
                    is_symlink: false,
                    is_submodule: false,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::bare_store::*;

    #[test]
    fn commit_harvest_and_rehydrate_roundtrips_nested_files() {
        let bare = BareRepo::hydrate(&[], &[], "main").expect("init");
        let files = BTreeMap::from([
            ("crucible.toml".to_string(), b"[agent]\n".to_vec()),
            ("skills/review.md".to_string(), b"# Review\n".to_vec()),
        ]);
        let oid = bare
            .commit_files(
                "main",
                &files,
                &CommitSpec {
                    author_name: "wren",
                    author_email: "wren@crucible.local",
                    message: "initial",
                    parents: &[],
                    timestamp_secs: 1_700_000_000,
                },
            )
            .expect("commit");
        let harvested = bare.harvest_new_objects(&HashSet::new()).expect("harvest");
        let refs: Vec<(String, String)> = bare.list_refs().expect("refs").into_iter().collect();

        let rehydrated = BareRepo::hydrate(&harvested, &refs, "main").expect("rehydrate");
        let extracted = rehydrated.extract_tree(&oid).expect("extract");
        let back: BTreeMap<String, Vec<u8>> =
            extracted.into_iter().map(|e| (e.path, e.content)).collect();
        assert_eq!(back, files);
        let info = rehydrated.commit_info(&oid).expect("info");
        assert_eq!(info.message, "initial");
        assert_eq!(info.author_name, "wren");
    }
}
