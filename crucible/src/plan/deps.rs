//! Starlark libraries a pack pins under `[deps]` in its manifest and vendors under
//! `deps/<name>/`, so the pack's own tree carries every file it loads.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use crucible_contract::pack_tree::{PackTree, TreeDigest, TreeError, walk_dir};
use serde::{Deserialize, Serialize};

use crate::errors::FileError;

pub const MANIFEST_FILE: &str = "crucible.toml";
/// The pack directory a library is vendored under, as `deps/<name>/`.
pub const VENDOR_DIR: &str = "deps";

const MAX_NAME_BYTES: usize = 64;
const ALLOWED_PROTOCOLS: &str = "file:https:ssh";
/// The namespace of the built-in `@crucible//` modules.
const RESERVED_NAME: &str = "crucible";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "dependency name {name:?} must start with a lowercase letter and hold only lowercase \
         letters, digits, `-` and `_`, at most {MAX_NAME_BYTES} bytes"
    )]
    InvalidName { name: String },
    #[error(
        "dependency name {RESERVED_NAME:?} is reserved for the built-in `@{RESERVED_NAME}//` modules"
    )]
    ReservedName,
    #[error("dependency \"{name}\": {field} {value:?} may not be empty or start with `-`")]
    InvalidSpec {
        name: DepName,
        field: &'static str,
        value: String,
    },
    #[error(transparent)]
    File(#[from] FileError),
    #[error("parsing {}: {message}", path.display())]
    Parse { path: PathBuf, message: String },
    #[error("running git: {0}")]
    GitSpawn(#[source] std::io::Error),
    #[error("dependency \"{name}\": {operation} failed: {stderr}")]
    Git {
        name: DepName,
        operation: &'static str,
        stderr: String,
    },
    #[error("dependency \"{name}\": {error}")]
    Tree {
        name: DepName,
        #[source]
        error: TreeError,
    },
    #[error("dependency \"{name}\" holds no files at {rev}")]
    Empty { name: DepName, rev: String },
    #[error("dependency \"{name}\" pins no commit and tree; run `crucible deps vendor`")]
    Unpinned { name: DepName },
    #[error(
        "dependency \"{name}\" at {commit} has tree {found}, but {MANIFEST_FILE} pins {pinned}"
    )]
    PinMismatch {
        name: DepName,
        commit: String,
        pinned: TreeDigest,
        found: TreeDigest,
    },
    #[error(
        "dependency \"{name}\" is not vendored at {VENDOR_DIR}/{name}/; run `crucible deps vendor`"
    )]
    NotVendored { name: DepName },
    #[error(
        "{VENDOR_DIR}/{name}/ has tree {found}, but {MANIFEST_FILE} pins {pinned}; run `crucible \
         deps vendor` to restore it"
    )]
    Drifted {
        name: DepName,
        pinned: TreeDigest,
        found: TreeDigest,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

/// The name a pack gives a dependency, as written in `[deps.<name>]` and `@<name>//path`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DepName(String);

impl DepName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DepName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DepName {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self> {
        let mut chars = name.chars();
        let starts = chars.next().is_some_and(|c| c.is_ascii_lowercase());
        let rest =
            chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if name == RESERVED_NAME {
            Err(Error::ReservedName)
        } else if starts && rest && name.len() <= MAX_NAME_BYTES {
            Ok(DepName(name.to_owned()))
        } else {
            Err(Error::InvalidName {
                name: name.to_owned(),
            })
        }
    }
}

impl TryFrom<String> for DepName {
    type Error = Error;

    fn try_from(name: String) -> Result<Self> {
        name.parse()
    }
}

impl From<DepName> for String {
    fn from(name: DepName) -> String {
        name.0
    }
}

/// Which tree a path is resolved in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Root {
    Pack,
    Dep(DepName),
}

/// Split `@name//path` into its dependency and the path under it. `None` when `raw` does not
/// start with `@`.
pub fn split(raw: &str) -> Option<Result<(DepName, &str)>> {
    let rest = raw.strip_prefix('@')?;
    let (name, path) = rest.split_once("//").unwrap_or((rest, ""));
    Some(name.parse().map(|name| (name, path)))
}

/// One `[deps.<name>]` table. `commit` and `tree` are the pin; `crucible deps vendor` writes
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepSpec {
    /// A git URL over https, ssh or file.
    pub git: String,
    /// The branch, tag or commit `crucible deps vendor --update` follows.
    pub rev: String,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub tree: Option<TreeDigest>,
}

pub type DepSpecs = BTreeMap<DepName, DepSpec>;

/// The `[deps]` table of the pack's manifest. A pack with no manifest has none.
pub fn read_specs(pack_dir: &Path) -> Result<DepSpecs> {
    #[derive(Deserialize)]
    struct OnlyDeps {
        #[serde(default)]
        deps: DepSpecs,
    }
    let path = pack_dir.join(MANIFEST_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DepSpecs::new());
        }
        Err(error) => return Err(FileError::at("reading manifest", &path)(error).into()),
    };
    let manifest: OnlyDeps = toml::from_str(&text).map_err(|error| Error::Parse {
        path,
        message: error.to_string(),
    })?;
    Ok(manifest.deps)
}

/// Where `name` is vendored in the pack.
pub fn vendor_dir(pack_dir: &Path, name: &DepName) -> PathBuf {
    pack_dir.join(VENDOR_DIR).join(name.as_str())
}

/// The canonical vendored directory of every dependency the manifest declares, each checked
/// against the tree its pin names.
pub fn locate(pack_dir: &Path) -> Result<BTreeMap<DepName, PathBuf>> {
    let mut located = BTreeMap::new();
    for (name, spec) in read_specs(pack_dir)? {
        let (Some(_), Some(pinned)) = (&spec.commit, &spec.tree) else {
            return Err(Error::Unpinned { name });
        };
        let dir = vendor_dir(pack_dir, &name);
        let found = match vendored_tree(&name, &dir)? {
            Some(found) => found,
            None => return Err(Error::NotVendored { name }),
        };
        if found != *pinned {
            return Err(Error::Drifted {
                name,
                pinned: pinned.clone(),
                found,
            });
        }
        let dir =
            std::fs::canonicalize(&dir).map_err(FileError::at("resolving dependency", &dir))?;
        located.insert(name, dir);
    }
    Ok(located)
}

/// The digest of what is vendored at `dir`, or `None` when nothing is.
fn vendored_tree(name: &DepName, dir: &Path) -> Result<Option<TreeDigest>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let tree = walk_dir(dir)
        .map_err(|error| Error::Tree {
            name: name.clone(),
            error,
        })?
        .tree;
    Ok(Some(tree.digest()))
}

/// What `vendor` pinned for one dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vendored {
    pub name: DepName,
    pub commit: String,
    pub tree: TreeDigest,
}

/// Write every `[deps]` entry under `deps/<name>/` and pin its commit and tree in the manifest.
/// A pinned entry is fetched at its commit and refused when the tree differs from its pin, and
/// left alone when what is vendored already matches. `update` resolves each `rev` again.
pub fn vendor(pack_dir: &Path, update: bool) -> Result<Vec<Vendored>> {
    let mut vendored = Vec::new();
    for (name, spec) in read_specs(pack_dir)? {
        let dir = vendor_dir(pack_dir, &name);
        let pin = match (&spec.commit, &spec.tree) {
            (Some(commit), Some(tree)) if !update => Some((commit, tree)),
            _ => None,
        };
        if let Some((commit, tree)) = pin
            && vendored_tree(&name, &dir)?.as_ref() == Some(tree)
        {
            vendored.push(Vendored {
                name,
                commit: commit.clone(),
                tree: tree.clone(),
            });
            continue;
        }
        let rev = pin.map_or(spec.rev.as_str(), |(commit, _)| commit.as_str());
        let fetched = fetch(&name, &spec.git, rev)?;
        let found = fetched.tree.digest();
        if let Some((_, pinned)) = pin
            && *pinned != found
        {
            return Err(Error::PinMismatch {
                name,
                commit: fetched.commit,
                pinned: pinned.clone(),
                found,
            });
        }
        write_tree(&dir, &fetched.tree)?;
        vendored.push(Vendored {
            name,
            commit: fetched.commit,
            tree: found,
        });
    }
    write_pins(pack_dir, &vendored)?;
    Ok(vendored)
}

/// Replace `dir` with exactly the files of `tree`.
fn write_tree(dir: &Path, tree: &PackTree) -> Result<()> {
    let parent = dir.parent().unwrap_or(dir);
    std::fs::create_dir_all(parent).map_err(FileError::at("creating vendor directory", parent))?;
    let staged = tempfile::Builder::new()
        .prefix(".vendor-")
        .tempdir_in(parent)
        .map_err(FileError::at("creating staging directory", parent))?;
    for (path, bytes) in tree.files() {
        let file = staged.path().join(path.as_str());
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(FileError::at("creating dependency directory", parent))?;
        }
        std::fs::write(&file, bytes).map_err(FileError::at("writing dependency file", &file))?;
    }
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(FileError::at("removing vendored dependency", dir))?;
    }
    let staged = staged.keep();
    std::fs::rename(&staged, dir).map_err(FileError::at("moving dependency into place", dir))?;
    Ok(())
}

/// Set `commit` and `tree` on each `[deps.<name>]`, keeping the rest of the manifest as written.
fn write_pins(pack_dir: &Path, vendored: &[Vendored]) -> Result<()> {
    if vendored.is_empty() {
        return Ok(());
    }
    let path = pack_dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).map_err(FileError::at("reading manifest", &path))?;
    let mut doc: toml_edit::DocumentMut =
        text.parse()
            .map_err(|error: toml_edit::TomlError| Error::Parse {
                path: path.clone(),
                message: error.to_string(),
            })?;
    for pin in vendored {
        let entry = &mut doc["deps"][pin.name.as_str()];
        entry["commit"] = toml_edit::value(pin.commit.as_str());
        entry["tree"] = toml_edit::value(pin.tree.as_str());
    }
    let updated = doc.to_string();
    if updated != text {
        std::fs::write(&path, updated).map_err(FileError::at("writing manifest", &path))?;
    }
    Ok(())
}

struct Fetched {
    commit: String,
    tree: PackTree,
}

/// Fetch `rev` of `url` into a scratch directory and read its tree.
fn fetch(name: &DepName, url: &str, rev: &str) -> Result<Fetched> {
    for (field, value) in [("git", url), ("rev", rev)] {
        if value.trim().is_empty() || value.starts_with('-') {
            return Err(Error::InvalidSpec {
                name: name.clone(),
                field,
                value: value.to_owned(),
            });
        }
    }
    let checkout = tempfile::Builder::new()
        .prefix("crucible-dep-")
        .tempdir()
        .map_err(FileError::at(
            "creating fetch directory",
            &std::env::temp_dir(),
        ))?;
    let git = |operation: &'static str, args: &[&str]| -> Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(checkout.path())
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", ALLOWED_PROTOCOLS)
            .output()
            .map_err(Error::GitSpawn)?;
        if !output.status.success() {
            return Err(Error::Git {
                name: name.clone(),
                operation,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    git("git init", &["init", "--quiet"])?;
    git(
        "git fetch",
        &["fetch", "--quiet", "--depth", "1", "--", url, rev],
    )?;
    let commit = git("git rev-parse", &["rev-parse", "FETCH_HEAD^{commit}"])?;
    git(
        "git checkout",
        &["checkout", "--quiet", "--detach", &commit],
    )?;
    let tree = walk_dir(checkout.path())
        .map_err(|error| Error::Tree {
            name: name.clone(),
            error,
        })?
        .tree;
    if tree.is_empty() {
        return Err(Error::Empty {
            name: name.clone(),
            rev: rev.to_owned(),
        });
    }
    Ok(Fetched { commit, tree })
}

#[cfg(test)]
mod tests {
    use crate::plan::deps::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A library repo with a `v1` tag, and a later commit on the branch that changes it.
    fn library(root: &Path) -> (String, String) {
        let repo = root.join("library");
        std::fs::create_dir_all(repo.join("prompts")).unwrap();
        git(&repo, &["init", "--quiet", "--initial-branch", "main"]);
        std::fs::write(repo.join("gate.star"), "VERSION = 1\n").unwrap();
        std::fs::write(repo.join("prompts/review.md"), "Review it.\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "--quiet", "-m", "one"]);
        git(&repo, &["tag", "v1"]);
        let v1 = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("gate.star"), "VERSION = 2\n").unwrap();
        git(&repo, &["commit", "--quiet", "-am", "two"]);
        (format!("file://{}", repo.display()), v1)
    }

    const MANIFEST_HEAD: &str = "# The pack's manifest.\n[workflow]\nfile = \"workflow.star\"\n\n";

    fn pack(root: &Path, url: &str, rev: &str) -> PathBuf {
        let pack = root.join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(
            pack.join(MANIFEST_FILE),
            format!("{MANIFEST_HEAD}[deps.gates]\ngit = \"{url}\"\nrev = \"{rev}\"\n"),
        )
        .unwrap();
        pack
    }

    fn gates() -> DepName {
        "gates".parse().unwrap()
    }

    #[test]
    fn vendoring_writes_the_tree_and_pins_it_in_the_manifest() {
        let root = tempfile::tempdir().unwrap();
        let (url, v1) = library(root.path());
        let pack = pack(root.path(), &url, "v1");

        let [pinned] = vendor(&pack, false).unwrap().try_into().unwrap();
        assert_eq!(pinned.name, gates());
        assert_eq!(pinned.commit, v1);

        let dir = vendor_dir(&pack, &gates());
        assert_eq!(
            std::fs::read_to_string(dir.join("gate.star")).unwrap(),
            "VERSION = 1\n"
        );
        assert!(!dir.join(".git").exists());
        assert_eq!(walk_dir(&dir).unwrap().tree.digest(), pinned.tree);

        let manifest = std::fs::read_to_string(pack.join(MANIFEST_FILE)).unwrap();
        assert!(manifest.starts_with(MANIFEST_HEAD), "{manifest}");
        let spec = &read_specs(&pack).unwrap()[&gates()];
        assert_eq!(spec.rev, "v1");
        assert_eq!(spec.commit.as_deref(), Some(v1.as_str()));
        assert_eq!(spec.tree.as_ref(), Some(&pinned.tree));

        let located = locate(&pack).unwrap();
        assert_eq!(located[&gates()], std::fs::canonicalize(&dir).unwrap());
        let leftovers: Vec<_> = std::fs::read_dir(pack.join(VENDOR_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_pinned_entry_stays_on_its_commit_until_updated() {
        let root = tempfile::tempdir().unwrap();
        let (url, v1) = library(root.path());
        let pack = pack(root.path(), &url, "main");
        let first = vendor(&pack, false).unwrap();
        assert_ne!(first[0].commit, v1);

        let again = vendor(&pack, false).unwrap();
        assert_eq!(again, first);

        let manifest = std::fs::read_to_string(pack.join(MANIFEST_FILE)).unwrap();
        std::fs::write(
            pack.join(MANIFEST_FILE),
            manifest.replace("rev = \"main\"", "rev = \"v1\""),
        )
        .unwrap();
        assert_eq!(vendor(&pack, false).unwrap(), first);
        let updated = vendor(&pack, true).unwrap();
        assert_eq!(updated[0].commit, v1);
        assert_ne!(updated[0].tree, first[0].tree);
        assert_eq!(
            std::fs::read_to_string(vendor_dir(&pack, &gates()).join("gate.star")).unwrap(),
            "VERSION = 1\n"
        );
    }

    #[test]
    fn a_vendored_tree_that_drifted_is_refused_and_restored() {
        let root = tempfile::tempdir().unwrap();
        let (url, _) = library(root.path());
        let pack = pack(root.path(), &url, "v1");
        let pinned = vendor(&pack, false).unwrap();
        let gate = vendor_dir(&pack, &gates()).join("gate.star");
        std::fs::write(&gate, "VERSION = 99\n").unwrap();

        assert!(matches!(locate(&pack), Err(Error::Drifted { .. })));
        assert_eq!(vendor(&pack, false).unwrap(), pinned);
        assert_eq!(std::fs::read_to_string(&gate).unwrap(), "VERSION = 1\n");
        assert!(locate(&pack).is_ok());

        std::fs::remove_dir_all(vendor_dir(&pack, &gates())).unwrap();
        assert!(matches!(locate(&pack), Err(Error::NotVendored { .. })));
    }

    #[test]
    fn a_pin_the_fetched_tree_does_not_match_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (url, v1) = library(root.path());
        let pack = pack(root.path(), &url, "v1");
        vendor(&pack, false).unwrap();
        let manifest = std::fs::read_to_string(pack.join(MANIFEST_FILE)).unwrap();
        let wrong = format!("tree1:{}", "0".repeat(64));
        let tree = read_specs(&pack).unwrap()[&gates()].tree.clone().unwrap();
        std::fs::write(
            pack.join(MANIFEST_FILE),
            manifest.replace(tree.as_str(), &wrong),
        )
        .unwrap();
        let error = vendor(&pack, false).unwrap_err();
        assert!(
            matches!(&error, Error::PinMismatch { commit, .. } if *commit == v1),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(vendor_dir(&pack, &gates()).join("gate.star")).unwrap(),
            "VERSION = 1\n"
        );
    }

    #[test]
    fn an_unpinned_entry_is_refused_at_locate() {
        let root = tempfile::tempdir().unwrap();
        let (url, _) = library(root.path());
        let pack = pack(root.path(), &url, "v1");
        assert!(matches!(locate(&pack), Err(Error::Unpinned { .. })));
        let none = tempfile::tempdir().unwrap();
        assert!(locate(none.path()).unwrap().is_empty());
    }

    #[test]
    fn a_missing_rev_and_an_option_shaped_value_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let (url, _) = library(root.path());
        let missing = pack(root.path(), &url, "no-such-ref");
        assert!(matches!(
            vendor(&missing, false),
            Err(Error::Git {
                operation: "git fetch",
                ..
            })
        ));
        for (url, rev, field) in [
            (url.as_str(), "--upload-pack=touch /tmp/x", "rev"),
            ("--upload-pack=x", "main", "git"),
            (url.as_str(), "", "rev"),
        ] {
            let pack = pack(root.path(), url, rev);
            match vendor(&pack, false) {
                Err(Error::InvalidSpec { field: got, .. }) => assert_eq!(got, field),
                other => panic!("{url} {rev}: {other:?}"),
            }
        }
        assert!(!vendor_dir(&missing, &gates()).exists());
    }

    #[test]
    fn a_repo_holding_a_symlink_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (url, _) = library(root.path());
        let repo = root.path().join("library");
        std::os::unix::fs::symlink("gate.star", repo.join("alias.star")).unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "--quiet", "-m", "link"]);
        let pack = pack(root.path(), &url, "main");
        assert!(matches!(vendor(&pack, false), Err(Error::Tree { .. })));
        assert!(!vendor_dir(&pack, &gates()).exists());
    }

    #[test]
    fn names_and_references_parse_strictly() {
        for name in ["gates", "a", "team-lib_2", "crucible-lib"] {
            assert!(name.parse::<DepName>().is_ok(), "{name}");
        }
        for name in ["", "Gates", "2x", "a/b", "a.b", "-a", &"a".repeat(65)] {
            assert!(
                matches!(name.parse::<DepName>(), Err(Error::InvalidName { .. })),
                "{name}"
            );
        }
        assert!(matches!(
            "crucible".parse::<DepName>(),
            Err(Error::ReservedName)
        ));
        assert!(split("lib/gate.star").is_none());
        let (name, path) = split("@gates//lib/gate.star").unwrap().unwrap();
        assert_eq!((name.as_str(), path), ("gates", "lib/gate.star"));
        assert_eq!(split("@gates").unwrap().unwrap().1, "");
        assert!(split("@Bad//x.star").unwrap().is_err());
        assert!(matches!(
            split("@crucible//calls.star").unwrap(),
            Err(Error::ReservedName)
        ));
    }

    #[test]
    fn an_unknown_field_in_a_deps_table_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(MANIFEST_FILE),
            "[deps.gates]\ngit = \"https://example.com/g\"\nrev = \"main\"\nbranch = \"x\"\n",
        )
        .unwrap();
        assert!(matches!(read_specs(root.path()), Err(Error::Parse { .. })));
    }
}
