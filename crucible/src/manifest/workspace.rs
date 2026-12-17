use crate::manifest::error::ManifestError;
use crate::manifest::git_ref::{GitRef, RepoOverridesCfg};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Component, Path};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, rename = "ref")]
    pub git_ref: Option<GitRef>,
    /// A partial clone: every commit, with file contents fetched as they are needed.
    #[serde(default)]
    pub filter: Option<CloneFilter>,
    /// The refs a launch may check out instead of `ref`.
    #[serde(default)]
    pub overrides: RepoOverridesCfg,
}

/// The `git clone --filter` a `[repo]` may ask for.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloneFilter {
    #[serde(rename = "blob:none")]
    BlobNone,
}

impl CloneFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            CloneFilter::BlobNone => "blob:none",
        }
    }
}

impl Repo {
    /// The clone source, `url` over `path`; `None` for a repo-less playbook.
    pub fn source(&self) -> Option<&str> {
        self.url.as_deref().or(self.path.as_deref())
    }

    pub(crate) fn validate(
        &self,
        playbook: bool,
        workspace: &Workspace,
    ) -> Result<(), ManifestError> {
        match (&self.url, &self.path) {
            (Some(_), Some(_)) => return Err(ManifestError::RepoNeedsOneSource),
            (None, None) if !playbook => return Err(ManifestError::RepoRequired),
            _ => {}
        }
        if self.overrides.is_empty() {
            return Ok(());
        }
        if self.source().is_none() {
            return Err(ManifestError::RepoOverridesWithoutSource);
        }
        if workspace.setup_cmd.is_some() {
            return Err(ManifestError::RepoOverridesWithSetup);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    #[serde(default = "default_workspace_dir")]
    pub dir: String,
    #[serde(default)]
    pub setup_cmd: Option<String>,
    /// Baked files copied into the workspace clone after setup, the generic frozen-judge primitive
    /// (a T1 scoring harness, a seeded fixture). See [`InjectSpec`].
    #[serde(default)]
    pub inject: Vec<InjectSpec>,
    /// Workspace-relative paths holding derived pipeline output (code traces, a codegen tree) that a
    /// discard must NOT delete, so iteration N+1 doesn't re-derive what iteration N already paid
    /// for. Each entry is added to `.git/info/exclude` and spared by the discard's clean, so carried
    /// content is invisible to candidate identity: a turn that only regenerates it still reads as no
    /// change. Absent (the default) = today's fresh-start behavior exactly; methodology-sensitive
    /// campaigns simply omit the key.
    ///
    /// Constraints and known gaps:
    /// - A path the repo TRACKS is not protected: git excludes only apply to untracked files, and
    ///   the discard's `reset --hard` reverts tracked content regardless. Carry pipeline output the
    ///   repo doesn't track.
    /// - A path that doesn't exist yet is fine; the exclude is prospective.
    /// - Wide-tournament worktrees are fresh checkouts with no untracked carried dirs, so the wide
    ///   round doesn't benefit.
    /// - Composite manifests reject the key: per-component carry-forward is a non-goal.
    #[serde(default)]
    pub carry_forward: Vec<String>,
    /// Carried like `carry_forward`, and also published. See [`Artifact`].
    #[serde(default)]
    pub artifact: Vec<Artifact>,
}

impl Workspace {
    /// Every carried path: `carry_forward` plus each declared artifact's path. This is the one
    /// list the git memory excludes from candidate identity and spares on a discard's clean.
    pub fn carried_paths(&self) -> Vec<String> {
        let mut all = self.carry_forward.clone();
        for a in &self.artifact {
            if !all.contains(&a.path) {
                all.push(a.path.clone());
            }
        }
        all
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            dir: default_workspace_dir(),
            setup_cmd: None,
            inject: Vec::new(),
            carry_forward: Vec::new(),
            artifact: Vec::new(),
        }
    }
}

/// Derived pipeline output worth publishing: the path is carried (never in a candidate commit
/// or diff), and publish surfaces the newest file matching `embed`/`upload` so a reviewer sees
/// the pipeline's report without it shipping in the PR diff.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// Workspace-relative file or directory, same rules as `carry_forward` entries.
    pub path: String,
    /// Bare file name: newest match under `path` is inlined in the PR body + uploaded.
    #[serde(default)]
    pub embed: Option<String>,
    /// Bare file name: newest match is uploaded only (binaries a PR body can't inline).
    #[serde(default)]
    pub upload: Option<String>,
    /// PR-body section heading for the embed. Default: the `path`.
    #[serde(default)]
    pub title: Option<String>,
}

/// One file copied into the workspace clone. `src` is relative to the manifest dir (the baked
/// artifact lives with the domain), `dst` to the workspace dir (into the agent's clone). A `frozen`
/// inject is re-copied before EVERY scored measurement, so the agent can't edit the judge to game
/// the gate; a non-frozen inject is a one-time fixture the agent may then modify. This is the
/// generic alternative to hand-chaining an `install` into `setup_cmd`.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Inject {
    pub src: String,
    pub dst: String,
    #[serde(default = "default_true")]
    pub frozen: bool,
}

/// One `[workspace].inject` entry as authored: a table, or a string that stands for a frozen
/// table whose `dst` equals its `src`. A string naming a directory or carrying a glob
/// metacharacter expands to every regular file it matches under the manifest dir.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum InjectSpec {
    Path(String),
    Entry(Inject),
}

fn default_true() -> bool {
    true
}

impl Workspace {
    /// Expand every `[workspace].inject` entry into concrete `(src, dst, frozen)` triples, in
    /// declaration order with each pattern's matches sorted by path. Shorthand entries are confined
    /// to the manifest dir; a table may point outside it.
    pub fn injects(&self, manifest_dir: &Path) -> Result<Vec<Inject>, ManifestError> {
        let mut out = Vec::new();
        for spec in &self.inject {
            match spec {
                InjectSpec::Entry(inject) => out.push(inject.clone()),
                InjectSpec::Path(src) => expand_shorthand(src, manifest_dir, &mut out)?,
            }
        }
        Ok(out)
    }
}

fn expand_shorthand(
    src: &str,
    manifest_dir: &Path,
    out: &mut Vec<Inject>,
) -> Result<(), ManifestError> {
    let escapes = Path::new(src).is_absolute()
        || Path::new(src)
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)));
    if escapes || src.is_empty() {
        return Err(ManifestError::InjectShorthandEscapes {
            src: src.to_string(),
        });
    }
    let frozen = |rel: String| Inject {
        src: rel.clone(),
        dst: rel,
        frozen: true,
    };
    let rel = src.trim_start_matches("./").trim_end_matches('/');
    let is_glob = rel.contains(['*', '?', '[']);
    if !is_glob && !manifest_dir.join(rel).is_dir() {
        out.push(frozen(rel.to_string()));
        return Ok(());
    }
    let pattern = if is_glob {
        rel.to_string()
    } else {
        format!("{rel}/**/*")
    };
    let root =
        std::path::absolute(manifest_dir).map_err(|e| ManifestError::InjectPatternInvalid {
            pattern: src.to_string(),
            reason: format!("resolving {}: {e}", manifest_dir.display()),
        })?;
    let full = format!(
        "{}/{pattern}",
        glob::Pattern::escape(&root.to_string_lossy())
    );
    let options = glob::MatchOptions {
        require_literal_leading_dot: true,
        ..glob::MatchOptions::default()
    };
    let paths =
        glob::glob_with(&full, options).map_err(|e| ManifestError::InjectPatternInvalid {
            pattern: src.to_string(),
            reason: e.msg.to_string(),
        })?;
    let mut matched: Vec<String> = paths
        .filter_map(Result::ok)
        .filter(|p| p.is_file())
        .filter_map(|p| {
            p.strip_prefix(&root)
                .ok()
                .map(|r| r.to_string_lossy().into_owned())
        })
        .collect();
    if matched.is_empty() {
        return Err(ManifestError::InjectPatternMatchesNothing {
            pattern: src.to_string(),
            manifest_dir: manifest_dir.to_path_buf(),
        });
    }
    matched.sort();
    out.extend(matched.into_iter().map(frozen));
    Ok(())
}

fn default_workspace_dir() -> String {
    "workspace".to_string()
}

/// Copy one inject `src` -> `dst`, creating parent dirs. Used at setup (all injects) and before each
/// scored measure (frozen injects), so the frozen judge the gate runs is always the baked one.
pub fn apply_inject(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating inject dir {}", parent.display()))?;
    }
    // Replace the entry: copying through an agent-created symlink could escape `dst`.
    let dst_meta = std::fs::symlink_metadata(dst);
    let same_file = matches!(
        (std::fs::canonicalize(src), std::fs::canonicalize(dst)),
        (Ok(src), Ok(dst)) if src == dst
    );
    if dst_meta
        .as_ref()
        .is_ok_and(|meta| !meta.file_type().is_symlink())
        && same_file
    {
        return Ok(());
    }
    match dst_meta {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
            return Err(ManifestError::InjectDestIsDir {
                path: dst.to_path_buf(),
            }
            .into());
        }
        Ok(_) => std::fs::remove_file(dst)
            .with_context(|| format!("removing old inject destination {}", dst.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("inspecting inject destination {}", dst.display()));
        }
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("inject {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

/// `[workspace].carry_forward` entries name paths inside the workspace, so an absolute path or one
/// climbing out via `..` would have the discard spare something outside the tree it owns. A `.`
/// component is rejected rather than normalized: entries are compared literally against git's
/// workspace-relative status paths and written verbatim as exclude patterns, and `./out` matches
/// neither, so it would silently carry nothing.
pub(crate) fn validate_carry_forward(entries: &[String]) -> Result<()> {
    for entry in entries {
        let trimmed = entry.trim_end_matches('/');
        let bad = trimmed.is_empty()
            || Path::new(entry).is_absolute()
            || Path::new(entry)
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir));
        if bad {
            return Err(ManifestError::BadCarryForward {
                entry: entry.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// Paths obey the carry_forward rules; `embed`/`upload` are matched against file names, so a
/// separator in them could never match.
pub(crate) fn validate_artifacts(artifacts: &[Artifact]) -> Result<()> {
    validate_carry_forward(&artifacts.iter().map(|a| a.path.clone()).collect::<Vec<_>>())?;
    for a in artifacts {
        for name in [&a.embed, &a.upload].into_iter().flatten() {
            if name.is_empty() || name.contains('/') || name.contains('\\') {
                return Err(ManifestError::BadArtifactEmbed {
                    embed: name.clone(),
                }
                .into());
            }
        }
    }
    Ok(())
}

/// Every `[[workspace.inject]].src` must resolve under `manifest_dir` or among `staged`, the
/// pack-relative files the run receives beside it, as a hard error rather than a `crucible check`
/// finding. `deploy render` calls this: a dangling inject renders a perfectly valid-looking pack
/// whose missing file only surfaces inside the sandbox, mid-turn, as whatever the agent was supposed
/// to read not being there.
pub fn ensure_injects_resolve(
    workspace: &Workspace,
    manifest_dir: &Path,
    staged: &[&str],
) -> Result<(), ManifestError> {
    let is_staged = |src: &str| {
        let src = src.trim_start_matches("./").trim_end_matches('/');
        staged.iter().any(|path| {
            path.strip_prefix(src)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    };
    let missing: Vec<String> = workspace
        .injects(manifest_dir)?
        .iter()
        .filter(|inject| !manifest_dir.join(&inject.src).exists() && !is_staged(&inject.src))
        .map(|inject| format!("  {} -> {}", inject.src, inject.dst))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(ManifestError::InjectSrcMissing {
        manifest_dir: manifest_dir.to_path_buf(),
        missing,
    })
}

#[cfg(test)]
mod tests {
    use crate::manifest::tests::tempdir;
    use crate::manifest::workspace::*;
    use crate::manifest::*;
    use std::path::PathBuf;

    #[test]
    fn parses_and_validates_workspace_carry_forward() {
        let manifest = |carry: &str| {
            format!(
                r#"
            [repo]
            path = "."
            [workspace]
            carry_forward = {carry}
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
        "#
            )
        };
        let dir = tempdir("carry-forward");
        let path = dir.join("crucible.toml");

        std::fs::write(
            &path,
            manifest(r#"["codegen-out/", "traces", "target/codegen"]"#),
        )
        .unwrap();
        let m = Manifest::load(&path).expect("valid carry_forward loads");
        assert_eq!(
            m.workspace.carry_forward,
            ["codegen-out/", "traces", "target/codegen"]
        );

        // An absolute path or a `..` escape would have the discard spare files outside the
        // workspace; an empty entry would spare everything. `.` components are rejected too:
        // entries are matched literally against git's relative paths, so `./out` would carry
        // nothing at all.
        for bad in [
            r#"["/etc"]"#,
            r#"["../secrets"]"#,
            r#"["out/../.."]"#,
            r#"["/"]"#,
            r#"["./codegen-out"]"#,
            r#"["."]"#,
        ] {
            std::fs::write(&path, manifest(bad)).unwrap();
            let err = match Manifest::load(&path) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{bad} must be rejected"),
            };
            assert!(err.contains("carry_forward"), "{bad}: {err}");
        }

        // Absent key = today's fresh-start behavior.
        std::fs::write(&path, manifest("[]").replace("carry_forward = []", "")).unwrap();
        let no_key = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => panic!("absent key must load: {e}"),
        };
        assert!(
            no_key.workspace.carry_forward.is_empty(),
            "absent key = fresh start"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_validates_and_carries_workspace_artifacts() {
        let manifest = |artifact: &str| {
            format!(
                r#"
            [repo]
            path = "."
            [workspace]
            carry_forward = ["cross-trace/"]
            {artifact}
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
        "#
            )
        };
        let dir = tempdir("workspace-artifact");
        let path = dir.join("crucible.toml");

        std::fs::write(
            &path,
            manifest(
                r#"[[workspace.artifact]]
                path = "codegen-out/runtime"
                embed = "summary.txt"
                title = "Runtime investigation"
                [[workspace.artifact]]
                path = "cross-trace/"
        "#,
            ),
        )
        .unwrap();
        let m = Manifest::load(&path).expect("valid artifact loads");
        assert_eq!(m.workspace.artifact.len(), 2);
        assert_eq!(
            m.workspace.artifact[0].embed.as_deref(),
            Some("summary.txt")
        );
        assert!(m.workspace.artifact[1].embed.is_none());
        // Artifact paths join the carried set, deduped against carry_forward.
        assert_eq!(
            m.workspace.carried_paths(),
            ["cross-trace/", "codegen-out/runtime"]
        );

        // Artifact paths obey the carry_forward path rules; embed must be a bare file name
        // (it is matched against file names while walking, so a separator can never match).
        for (bad, needle) in [
            (
                "[[workspace.artifact]]\npath = \"../secrets\"\n",
                "carry_forward",
            ),
            (
                "[[workspace.artifact]]\npath = \"out\"\nembed = \"a/b.txt\"\n",
                "embed",
            ),
            (
                "[[workspace.artifact]]\npath = \"out\"\nembed = \"\"\n",
                "embed",
            ),
        ] {
            std::fs::write(&path, manifest(bad)).unwrap();
            let err = match Manifest::load(&path) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{bad} must be rejected"),
            };
            assert!(err.contains(needle), "{bad}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_inject_and_resolves_paths() {
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
            [workspace]
            dir = "ws"
            [[workspace.inject]]
            src = "judges/h_test.go"
            dst = "pkg/x/h_test.go"
            [[workspace.inject]]
            src = "fixtures/seed.json"
            dst = "testdata/seed.json"
            frozen = false
        "#,
        )
        .unwrap();
        let md = Path::new("/repo");
        let ws = Path::new("/repo/ws");
        let injects = m.workspace.injects(md).unwrap();
        assert_eq!(injects.len(), 2);
        assert!(injects[0].frozen, "frozen defaults to true");
        assert!(!injects[1].frozen);
        let resolved = m.resolved_injects(md, ws).unwrap();
        assert_eq!(
            resolved[0],
            (
                PathBuf::from("/repo/judges/h_test.go"),
                PathBuf::from("/repo/ws/pkg/x/h_test.go"),
                true,
            )
        );
    }

    #[test]
    fn apply_inject_copies_and_creates_parents() {
        let tmp = std::env::temp_dir().join(format!("inject-test-{}", std::process::id()));
        let src = tmp.join("src.txt");
        let dst = tmp.join("nested/deeper/dst.txt");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&src, b"frozen-judge").unwrap();
        apply_inject(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"frozen-judge");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn apply_inject_replaces_a_destination_symlink_without_following_it() {
        use std::os::unix::fs::symlink;

        let tmp = std::env::temp_dir().join(format!("inject-symlink-test-{}", std::process::id()));
        let src = tmp.join("src.txt");
        let outside = tmp.join("outside.txt");
        let dst = tmp.join("dst.txt");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&src, b"frozen-judge").unwrap();
        std::fs::write(&outside, b"do-not-touch").unwrap();
        symlink(&outside, &dst).unwrap();

        apply_inject(&src, &dst).unwrap();

        assert!(
            !std::fs::symlink_metadata(&dst)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"frozen-judge");
        assert_eq!(std::fs::read(&outside).unwrap(), b"do-not-touch");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn repo_overrides_need_a_clone_to_apply_to() {
        let with = |repo: &str, workspace: &str| {
            toml::from_str::<Manifest>(&format!(
                "{repo}\n[repo.overrides]\nrefs = [\"feature/*\"]\n{workspace}\n\
                 [agent]\nbackend = \"command\"\nagent_cmd = \"true\"\ngoal = \"g\"\n\
                 [workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\n"
            ))
            .expect("parses")
            .validate()
        };
        with("[repo]\nurl = \"https://example.com/r.git\"", "").expect("a cloned repo");
        let err = with("[repo]", "").expect_err("nothing to clone");
        assert!(err.to_string().contains("url or path to clone"), "{err:#}");
        let err = with(
            "[repo]\nurl = \"https://example.com/r.git\"",
            "[workspace]\nsetup_cmd = \"make\"",
        )
        .expect_err("setup_cmd replaces the clone");
        assert!(err.to_string().contains("setup_cmd"), "{err:#}");
        assert!(
            toml::from_str::<Manifest>(
                "[repo]\nurl = \"u\"\nref = \"HEAD~1\"\n[agent]\ngoal = \"g\"\n"
            )
            .is_err(),
            "a written ref is held to the same grammar"
        );
    }

    /// A dangling inject must stop `deploy render`, not ride along: the missing file would only
    /// show up inside the sandbox, mid-turn, as content the agent was told to read but cannot.
    #[test]
    fn ensure_injects_resolve_rejects_a_dangling_src() {
        let dir = tempdir("inject-dangling");
        std::fs::write(dir.join("present.txt"), "x").expect("write");
        let manifest_path = dir.join("crucible.toml");
        std::fs::write(
            &manifest_path,
            r#"
[repo]
path = "."
[agent]
backend = "command"
agent_cmd = "./bump.nu"
goal = "raise it"
[[workspace.inject]]
src = "present.txt"
dst = "present.txt"
[[workspace.inject]]
src = "traces/median_block.txt"
dst = "traces/median_block.txt"
"#,
        )
        .expect("write manifest");
        let m = Manifest::load(&manifest_path).expect("manifest parses");

        let err =
            ensure_injects_resolve(&m.workspace, &dir, &[]).expect_err("a missing src must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("traces/median_block.txt"),
            "the error must name the missing file: {msg}"
        );
        assert!(
            !msg.contains("present.txt"),
            "a resolvable src must not be reported: {msg}"
        );

        for near in ["traces/median_block.txt.bak", "traces/median", "trace"] {
            ensure_injects_resolve(&m.workspace, &dir, &[near])
                .expect_err("a staged file at another path does not resolve the src");
        }
        ensure_injects_resolve(&m.workspace, &dir, &["traces/median_block.txt"])
            .expect("a staged file resolves its src");
        ensure_injects_resolve(&m.workspace, &dir, &["traces/median_block.txt/inner"])
            .expect("a staged file under a directory src resolves it");

        std::fs::create_dir_all(dir.join("traces")).expect("mkdir");
        std::fs::write(dir.join("traces/median_block.txt"), "y").expect("write");
        ensure_injects_resolve(&m.workspace, &dir, &[]).expect("all srcs present now");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn playbook_manifest(extra: &str) -> Manifest {
        toml::from_str(&format!(
            r#"
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
            [workflow]
            type = "playbook"
            file = "workflow.star"
            {extra}
            "#
        ))
        .unwrap()
    }

    #[test]
    fn a_string_inject_stands_for_a_frozen_copy_to_the_same_path() {
        let m = playbook_manifest(
            r#"
            [workspace]
            inject = ["roundup.py", "./tools/apply.py"]
            "#,
        );
        let injects = m.workspace.injects(Path::new("/nowhere")).unwrap();
        assert_eq!(
            injects,
            vec![
                Inject {
                    src: "roundup.py".into(),
                    dst: "roundup.py".into(),
                    frozen: true
                },
                Inject {
                    src: "tools/apply.py".into(),
                    dst: "tools/apply.py".into(),
                    frozen: true
                },
            ]
        );
    }

    #[test]
    fn a_glob_or_directory_inject_expands_to_its_sorted_files() {
        let dir = tempdir("inject-glob");
        std::fs::write(dir.join("b.py"), "").unwrap();
        std::fs::write(dir.join("a.py"), "").unwrap();
        std::fs::write(dir.join("notes.md"), "").unwrap();
        std::fs::create_dir_all(dir.join("inbox/deep")).unwrap();
        std::fs::write(dir.join("inbox/deep/2.md"), "").unwrap();
        std::fs::write(dir.join("inbox/1.md"), "").unwrap();
        std::fs::write(dir.join("inbox/.hidden"), "").unwrap();
        let m = playbook_manifest(
            r#"
            [workspace]
            inject = ["*.py", "inbox/", { src = "notes.md", dst = "doc/notes.md", frozen = false }]
            "#,
        );
        let injects = m.workspace.injects(&dir).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let ups = cwd.components().count() - cwd.components().count().min(1);
        let mut relative = PathBuf::new();
        for _ in 0..ups {
            relative.push("..");
        }
        relative.push(dir.strip_prefix("/").unwrap_or(&dir));
        assert_eq!(m.workspace.injects(&relative).unwrap(), injects);
        let paths: Vec<(&str, &str, bool)> = injects
            .iter()
            .map(|i| (i.src.as_str(), i.dst.as_str(), i.frozen))
            .collect();
        assert_eq!(
            paths,
            vec![
                ("a.py", "a.py", true),
                ("b.py", "b.py", true),
                ("inbox/1.md", "inbox/1.md", true),
                ("inbox/deep/2.md", "inbox/deep/2.md", true),
                ("notes.md", "doc/notes.md", false),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pattern_inject_matching_nothing_is_rejected_by_name() {
        let dir = tempdir("inject-glob-empty");
        let m = playbook_manifest(
            r#"
            [workspace]
            inject = ["*.rs"]
            "#,
        );
        let err = m.workspace.injects(&dir).unwrap_err();
        assert!(
            matches!(&err, ManifestError::InjectPatternMatchesNothing { pattern, .. } if pattern == "*.rs"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shorthand_inject_may_not_leave_the_manifest_dir_but_a_table_may() {
        for bad in ["../sibling.py", "/etc/hosts", "tools/../../x", ""] {
            let m = playbook_manifest(&format!("[workspace]\ninject = [{bad:?}]"));
            let err = m.workspace.injects(Path::new("/nowhere")).unwrap_err();
            assert!(
                matches!(&err, ManifestError::InjectShorthandEscapes { src } if src == bad),
                "{bad}: {err}"
            );
        }
        let m = playbook_manifest(
            r#"
            [workspace]
            inject = [{ src = "../../shared/bench.rs", dst = "benches/bench.rs" }]
            "#,
        );
        let injects = m.workspace.injects(Path::new("/nowhere")).unwrap();
        assert_eq!(injects[0].src, "../../shared/bench.rs");
    }

    #[test]
    fn a_playbook_may_omit_repo_but_a_scored_manifest_may_not() {
        playbook_manifest("")
            .validate()
            .expect("repo-less playbook");

        let scored: Manifest = toml::from_str(
            r#"
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
            "#,
        )
        .unwrap();
        let err = scored.validate().unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<ManifestError>(),
                Some(ManifestError::RepoRequired)
            ),
            "{err:#}"
        );

        let both = playbook_manifest(
            r#"
            [repo]
            url = "https://example.invalid/x.git"
            path = "."
            "#,
        );
        let err = both.validate().unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<ManifestError>(),
                Some(ManifestError::RepoNeedsOneSource)
            ),
            "{err:#}"
        );
    }

    #[test]
    fn a_repo_filter_is_blob_none_or_refused() {
        let repo =
            |filter: &str| toml::from_str::<Repo>(&format!("url = \"x\"\nfilter = {filter:?}"));
        assert_eq!(
            repo("blob:none").expect("parses").filter,
            Some(CloneFilter::BlobNone)
        );
        for other in ["tree:0", "--upload-pack=x", ""] {
            assert!(repo(other).is_err(), "{other:?}");
        }
    }
}
