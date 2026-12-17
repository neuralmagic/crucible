use anyhow::{Context, Result};
use std::path::{Component, Path, PathBuf};

/// Shared tail of `Manifest`/`CompositeManifest`'s `load_frozen`: given the initial working-tree
/// parse (needed only to learn where the workspace is) and that workspace's path, decide whether
/// a frozen (base-commit) source should override it, and reparse if so.
///
/// - Manifest lives outside the workspace (the default `domains/` packs): `None` from
///   [`frozen_manifest_source`], working tree stands, no log noise (this is the unaffected case).
/// - Manifest lives inside the workspace and it's already a git repo with a commit: reparse from
///   that commit's blob, logging which SHA won.
/// - Manifest lives inside the workspace but there's no commit yet (the very first run, nothing
///   converged to pin to): hard-warn and fall back to the working tree for this run only.
pub(crate) fn load_frozen_generic<T>(
    manifest_path: &Path,
    working_tree: T,
    workspace: &Path,
    reparse: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    match frozen_manifest_source(manifest_path, workspace) {
        None => Ok(working_tree),
        Some(Ok((sha, text))) => {
            eprintln!(
                "[crucible] manifest {} lives inside the workspace repo — loading its content \
                 from base commit {sha}, not the working tree",
                manifest_path.display()
            );
            reparse(&text)
        }
        Some(Err(_)) => {
            eprintln!(
                "[crucible] WARNING: manifest {} lives inside the workspace-to-be ({}), but no \
                 base commit exists yet to pin it to — this run trusts the working tree. Once \
                 the workspace has a first commit, later runs freeze to it.",
                manifest_path.display(),
                workspace.display()
            );
            Ok(working_tree)
        }
    }
}

/// The exact manifest text [`Manifest::load_frozen`]/[`CompositeManifest::load_frozen`] actually
/// parsed, the working tree, or the frozen base-commit blob when the manifest lives inside
/// `workspace` and the workspace already has a HEAD. The identity digest hashes this content, not
/// the reparsed struct, so it stays in step with whichever source `load_frozen` picked.
pub fn frozen_manifest_text(manifest_path: &Path, workspace: &Path) -> Result<String> {
    let working_tree = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading manifest {}", manifest_path.display()))?;
    match frozen_manifest_source(manifest_path, workspace) {
        None => Ok(working_tree),
        Some(Ok((_, text))) => Ok(text),
        Some(Err(_)) => Ok(working_tree),
    }
}

/// `None` when `manifest_path` doesn't resolve inside `workspace` (the normal, unaffected case).
/// `Some(Ok((sha, text)))` when it does and the workspace repo already has a HEAD to read the
/// manifest's blob from. `Some(Err(_))` when it does but there's no commit yet, the caller
/// treats that as "nothing to freeze against yet", not a hard failure.
fn frozen_manifest_source(
    manifest_path: &Path,
    workspace: &Path,
) -> Option<Result<(String, String)>> {
    let manifest_abs = absolute(manifest_path);
    let workspace_abs = absolute(workspace);
    let rel = match manifest_abs.strip_prefix(&workspace_abs) {
        Ok(rel) if manifest_abs != workspace_abs => rel.to_path_buf(),
        _ => return None,
    };
    Some(git_show_head(&workspace_abs, &rel))
}

/// Resolve `p` against the current directory (if relative) and collapse `.`/`..` components,
/// without requiring the path to exist (the workspace may not be cloned yet), so it's a plain
/// component-wise normalization rather than [`std::fs::canonicalize`].
pub(crate) fn absolute(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Read `rel`'s blob out of `repo_dir`'s HEAD commit via libgit2 (no `git show` subprocess).
fn git_show_head(repo_dir: &Path, rel: &Path) -> Result<(String, String)> {
    let repo = git2::Repository::open(repo_dir)
        .with_context(|| format!("opening workspace repo at {}", repo_dir.display()))?;
    let head = repo
        .head()
        .context("workspace repo has no HEAD yet")?
        .peel_to_commit()
        .context("peel HEAD to commit")?;
    let tree = head.tree().context("HEAD tree")?;
    let entry = tree
        .get_path(rel)
        .with_context(|| format!("{} not found at HEAD", rel.display()))?;
    let obj = entry.to_object(&repo).context("resolve tree entry")?;
    let blob = obj
        .as_blob()
        .context("manifest path in workspace repo is not a blob")?;
    let text = std::str::from_utf8(blob.content())
        .context("manifest blob is not utf8")?
        .to_string();
    Ok((head.id().to_string(), text))
}

#[cfg(test)]
mod tests {
    use crate::manifest::tests::{VARIANTS, offline, tempdir};
    use crate::manifest::*;

    fn init_and_commit(dir: &Path, files: &[(&str, &str)]) {
        let repo = git2::Repository::init(dir).expect("git init");
        {
            let mut cfg = repo.config().expect("config");
            cfg.set_str("user.name", "t").expect("name");
            cfg.set_str("user.email", "t@t").expect("email");
        }
        for (name, content) in files {
            std::fs::write(dir.join(name), content).expect("write tracked file");
        }
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .expect("add");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("find tree");
        let sig = repo.signature().expect("sig");
        repo.commit(Some("HEAD"), &sig, &sig, "baseline", &tree, &[])
            .expect("commit");
    }

    const GOOD_MANIFEST: &str = r#"
        [repo]
        path = "."
        [workspace]
        dir = "."
        [agent]
        backend = "command"
        agent_cmd = "true"
        goal = "committed goal"
    "#;

    #[test]
    fn load_frozen_prefers_base_commit_over_a_dirty_working_tree() {
        // The BYO case: `[workspace].dir = "."` puts the manifest INSIDE the git repo it
        // describes. An uncommitted edit sitting in the working tree (a leftover from an
        // interrupted turn, or tampering) must not be trusted, load_frozen must read the
        // manifest blob at HEAD instead.
        let dir = tempdir("dirty");
        init_and_commit(&dir, &[("crucible.toml", GOOD_MANIFEST)]);
        std::fs::write(
            dir.join("crucible.toml"),
            GOOD_MANIFEST.replace("committed goal", "TAMPERED goal"),
        )
        .expect("dirty the working tree");

        let m = Manifest::load_frozen(&dir.join("crucible.toml")).expect("load_frozen");
        assert_eq!(
            m.agent.goal.as_deref(),
            Some("committed goal"),
            "must read the committed blob, not the dirty working tree"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_frozen_falls_back_to_working_tree_before_any_commit_exists() {
        // First run: the workspace repo doesn't exist yet, so there's nothing to freeze
        // against. load_frozen must not fail, it hard-warns and trusts the working tree.
        let dir = tempdir("fresh");
        std::fs::write(dir.join("crucible.toml"), GOOD_MANIFEST).expect("write manifest");
        let m = Manifest::load_frozen(&dir.join("crucible.toml")).expect("load_frozen");
        assert_eq!(m.agent.goal.as_deref(), Some("committed goal"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_frozen_is_a_no_op_when_the_manifest_lives_outside_the_workspace() {
        // The default shape (every `domains/` pack): the manifest sits next to the workspace
        // dir, never inside it. load_frozen must behave exactly like plain load.
        let dir = tempdir("outside");
        let manifest = r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "committed goal"
        "#;
        std::fs::write(dir.join("crucible.toml"), manifest).expect("write manifest");
        let m = Manifest::load_frozen(&dir.join("crucible.toml")).expect("load_frozen");
        assert_eq!(m.agent.goal.as_deref(), Some("committed goal"));
        assert_eq!(m.workspace.dir, "workspace");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_frozen_load_reads_the_selected_variant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible.toml");
        std::fs::write(&path, VARIANTS).unwrap();
        let m = Manifest::load_frozen_variant(&path, Some(&offline())).unwrap();
        assert_eq!(m.agent.backend, AgentBackend::Command);
        assert_eq!(m.variant, Some(offline()));
        assert_eq!(Manifest::load_frozen(&path).unwrap().variant, None);
    }
}
