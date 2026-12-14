use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use crucible_contract::pack_tree::{PackTree, TreeDigest, walk_dir};

use crate::manifest::Manifest;
use crate::manifest::edition::Edition;
use crate::manifest::variant;
use crate::plan::starlark::{CompileRoot, compile_source_in, migrate, parent_or_cwd};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Target {
    #[value(name = "3")]
    Three,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{} is a pinned library entry; migrate that library in its own source repository", .file.display())]
    LibraryEntry { file: PathBuf },
    #[error("{} declares dependencies different from crucible.toml; align the pack's dependency declarations before migrating", .path.display())]
    Dependencies { path: PathBuf },
    #[error("{} is outside the pack root {}", .file.display(), .root.display())]
    Outside { file: PathBuf, root: PathBuf },
    #[error("{} changed while preparing its migration; rerun without concurrent edits", .root.display())]
    Changed { root: PathBuf },
    #[error("{message}")]
    Verification { message: String },
    #[error("migrating {} changes its canonical workflow graph; refusing to write", .file.display())]
    IrChanged { file: PathBuf },
    #[error("installing migration for {}: {cause}; rollback failures: {rollback}", .path.display())]
    Install {
        path: PathBuf,
        #[source]
        cause: std::io::Error,
        rollback: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    HostEnvironment {
        variant: Option<variant::VariantName>,
    },
}

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::HostEnvironment {
            variant: Some(variant),
        } = self
        {
            write!(f, "variant {variant}: ")?;
        }
        f.write_str("edition 1 to 3 stops inheriting undeclared host environment variables for workflow commands and evaluate tasks, judge commands, and world hooks; scripts relying on inherited credentials, proxy settings, or tool configuration may break; declare needed variables in [workflow].env, [judge].env, or [world].env (NAME required, NAME? optional); the base environment and engine-provided task variables remain available")
    }
}

struct Change {
    path: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
}

pub struct Migration {
    root: PathBuf,
    digest: TreeDigest,
    changes: Vec<Change>,
    warnings: Vec<Warning>,
}

impl Migration {
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.changes.iter().map(|change| change.path.as_path())
    }

    pub fn changed(&self) -> bool {
        !self.changes.is_empty()
    }

    pub fn apply(self) -> Result<()> {
        if walk_dir(&self.root)
            .context("checking pack before migration")?
            .tree
            .digest()
            != self.digest
        {
            return Err(Error::Changed { root: self.root }.into());
        }
        let mut staged = Vec::new();
        for change in self.changes {
            let path = self.root.join(&change.path);
            let permissions = std::fs::metadata(&path)
                .with_context(|| format!("reading permissions of {}", path.display()))?
                .permissions();
            let stage = |bytes: &[u8]| -> Result<tempfile::NamedTempFile> {
                let mut file = tempfile::NamedTempFile::new_in(parent_or_cwd(&path))
                    .with_context(|| format!("staging migration beside {}", path.display()))?;
                file.as_file()
                    .set_permissions(permissions.clone())
                    .with_context(|| format!("preserving permissions of {}", path.display()))?;
                file.write_all(bytes)
                    .with_context(|| format!("staging migration for {}", path.display()))?;
                file.as_file()
                    .sync_all()
                    .with_context(|| format!("syncing migration for {}", path.display()))?;
                Ok(file)
            };
            staged.push((path.clone(), stage(&change.before)?, stage(&change.after)?));
        }
        let mut installed: Vec<(PathBuf, tempfile::NamedTempFile)> = Vec::new();
        for (path, backup, replacement) in staged {
            if let Err(error) = replacement.persist(&path) {
                let mut failures = Vec::new();
                for (prior, backup) in installed.into_iter().rev() {
                    if let Err(rollback) = backup.persist(&prior) {
                        let reason = rollback.error.to_string();
                        let recovery = match rollback.file.keep() {
                            Ok((_, path)) => format!("recover from {}", path.display()),
                            Err(error) => format!("retaining recovery failed: {}", error.error),
                        };
                        failures.push(format!("{}: {reason}; {recovery}", prior.display()));
                    }
                }
                return Err(Error::Install {
                    path,
                    cause: error.error,
                    rollback: if failures.is_empty() {
                        "none".to_owned()
                    } else {
                        failures.join("; ")
                    },
                }
                .into());
            }
            installed.push((path, backup));
        }
        Ok(())
    }
}

fn copy_tree(tree: &PackTree, root: &Path) -> Result<()> {
    for (name, bytes) in tree.files() {
        let path = root.join(name.as_str());
        std::fs::create_dir_all(parent_or_cwd(&path))
            .with_context(|| format!("creating migration directory {}", path.display()))?;
        std::fs::write(&path, bytes)
            .with_context(|| format!("staging pack file {}", path.display()))?;
    }
    Ok(())
}

fn compile(file: &Path, directory: &Path, manifest: &Manifest) -> Result<String> {
    let edition = manifest.edition;
    let source = std::fs::read_to_string(file)
        .with_context(|| format!("reading workflow {}", file.display()))?;
    let supplied = migrate::probe_params(&source, file);
    let compiled = compile_source_in(&source, file, CompileRoot { directory, edition }, &supplied)
        .map_err(|error| Error::Verification {
            message: crate::errors::report(&error),
        })?;
    if let Some(declared) = &manifest.workflow
        && declared.workflow_type != compiled.workflow.workflow_type
    {
        return Err(crate::manifest::ManifestError::WorkflowTypeMismatch {
            declared: declared.workflow_type,
            compiled: compiled.workflow.workflow_type,
        }
        .into());
    }
    manifest.admit_workflow(compiled.workflow)?;
    Ok(compiled.canonical_json)
}

fn set_edition(item: &mut toml_edit::Item) {
    let mut value = toml_edit::Value::from(3);
    if let Some(previous) = item.as_value() {
        *value.decor_mut() = previous.decor().clone();
    }
    *item = toml_edit::Item::Value(value);
}

pub fn prepare(manifest: &Path, file: &Path) -> Result<Migration> {
    crate::plan::starlark::editions::read_manifest(manifest)?;
    let manifest = std::fs::canonicalize(manifest)
        .with_context(|| format!("resolving manifest {}", manifest.display()))?;
    let root = parent_or_cwd(&manifest).to_path_buf();
    let file = std::fs::canonicalize(file)
        .with_context(|| format!("resolving workflow {}", file.display()))?;
    let entry = file
        .strip_prefix(&root)
        .map_err(|_| Error::Outside {
            file: file.clone(),
            root: root.clone(),
        })?
        .to_path_buf();
    let manifest_name = manifest
        .strip_prefix(&root)
        .context("locating manifest in pack")?
        .to_path_buf();
    let text = std::fs::read_to_string(&manifest)
        .with_context(|| format!("reading manifest {}", manifest.display()))?;
    let variants = std::iter::once(None)
        .chain(
            variant::declared(&text)
                .context("reading pack variants")?
                .into_iter()
                .map(Some),
        )
        .collect::<Vec<_>>();
    let dependencies =
        crate::plan::deps::read_specs(&root).context("reading migration dependency authority")?;
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for variant in &variants {
        let parsed = Manifest::load_variant(&manifest, variant.as_ref())
            .context("validating manifest before migration")?;
        if parsed.deps != dependencies {
            return Err(Error::Dependencies {
                path: manifest.clone(),
            }
            .into());
        }
        if parsed.edition == Edition::One {
            warnings.push(Warning::HostEnvironment {
                variant: variant.clone(),
            });
        }
        let mut entrypoints = BTreeSet::new();
        if variant.is_none()
            || parsed
                .workflow
                .as_ref()
                .and_then(|workflow| workflow.file.as_ref())
                .is_none()
        {
            entrypoints.insert(entry.clone());
        }
        if let Some(workflow) = &parsed.workflow
            && let Some(name) = &workflow.file
        {
            let (_, path) = crate::plan::starlark::state::CompileContext::resolve_under(
                &root,
                name,
                crate::plan::starlark::state::PathKind::Module,
            )
            .map_err(|error| error.at(crate::plan::starlark::state::PathKind::Module, name))?;
            entrypoints.insert(
                path.strip_prefix(&root)
                    .context("locating workflow in pack")?
                    .to_path_buf(),
            );
        }
        entries.push((entrypoints, parsed));
    }
    let libraries =
        crate::plan::deps::locate(&root).context("verifying pinned libraries before migration")?;
    let library_paths: BTreeSet<_> = libraries
        .keys()
        .map(|name| PathBuf::from("deps").join(name.as_str()))
        .collect();
    if entries.iter().flat_map(|(paths, _)| paths).any(|path| {
        library_paths
            .iter()
            .any(|library| path.starts_with(library))
    }) {
        return Err(Error::LibraryEntry { file: file.clone() }.into());
    }
    let tree = walk_dir(&root).context("reading pack for migration")?.tree;
    if tree
        .files()
        .iter()
        .find(|(name, _)| Path::new(name.as_str()) == manifest_name)
        .is_none_or(|(_, bytes)| bytes != text.as_bytes())
    {
        return Err(Error::Changed { root }.into());
    }
    let staged = tempfile::Builder::new()
        .prefix("crucible-edition-migration-")
        .tempdir()
        .context("creating migration staging directory")?;
    copy_tree(&tree, staged.path())?;
    let mut before = Vec::new();
    for (paths, manifest) in &entries {
        for entry in paths {
            before.push((
                entry.clone(),
                compile(&staged.path().join(entry), staged.path(), manifest).map_err(|error| {
                    Error::Verification {
                        message: format!("{error:#}").replace(
                            &staged.path().display().to_string(),
                            &root.display().to_string(),
                        ),
                    }
                })?,
            ));
        }
    }
    let mut changes = Vec::new();
    for (name, bytes) in tree.files() {
        let path = PathBuf::from(name.as_str());
        if path.extension().is_none_or(|extension| extension != "star")
            || library_paths
                .iter()
                .any(|library| path.starts_with(library))
        {
            continue;
        }
        let source = std::str::from_utf8(bytes)
            .with_context(|| format!("reading UTF-8 source {}", root.join(&path).display()))?;
        let migrated = migrate::migrate_edition_three(source, &root.join(&path))?;
        let ast = starlark_syntax::syntax::AstModule::parse(
            &root.join(&path).display().to_string(),
            migrated.source.clone(),
            &crate::plan::starlark::dialect(),
        )
        .map_err(crate::plan::starlark::parse_error)?;
        migrate::validate_edition_three(&ast, crate::plan::workflow::WorkflowType::Custom)?;
        if entries
            .iter()
            .any(|(_, manifest)| manifest.edition != Edition::Three)
        {
            migrate::validate_migration_arguments(&ast)?;
        }
        use starlark::analysis::AstModuleLint;
        let globals = crate::plan::starlark::edition_globals(
            crate::plan::workflow::WorkflowType::Custom,
            Edition::Three,
        )
        .names()
        .map(|name| name.as_str().to_owned())
        .collect();
        if let Some(lint) = ast
            .lint(Some(&globals))
            .into_iter()
            .find(|lint| lint.short_name == "using-undefined")
        {
            return Err(crate::plan::starlark::error::CompileError::At {
                at: lint.location,
                inner: Box::new(crate::plan::starlark::error::CompileError::Eval(format!(
                    "{}; use edition-3 namespaces or an explicit import",
                    lint.problem
                ))),
            }
            .into());
        }
        if migrated.source.as_bytes() != bytes {
            std::fs::write(staged.path().join(&path), &migrated.source)
                .with_context(|| format!("staging migrated source {}", path.display()))?;
            changes.push(Change {
                path,
                before: bytes.clone(),
                after: migrated.source.into_bytes(),
            });
        }
    }
    let mut document: toml_edit::DocumentMut = text
        .parse()
        .context("parsing manifest for edition migration")?;
    set_edition(&mut document["edition"]);
    if let Some(variants) = document
        .get_mut("variant")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (_, variant) in variants.iter_mut() {
            if let Some(table) = variant.as_table_like_mut()
                && let Some(edition) = table.get_mut("edition")
            {
                set_edition(edition);
            }
        }
    }
    let updated = document.to_string();
    let staged_manifest = staged.path().join(&manifest_name);
    std::fs::write(&staged_manifest, &updated).context("staging edition-3 manifest")?;
    for variant in &variants {
        Manifest::load_variant(&staged_manifest, variant.as_ref())
            .context("validating edition-3 manifest")?;
    }
    let mut before = before.into_iter();
    for (paths, mut manifest) in entries {
        manifest.edition = Edition::Three;
        for entry in paths {
            let (_, previous) = before.next().context("matching migration entry points")?;
            let after = compile(&staged.path().join(&entry), staged.path(), &manifest).map_err(
                |error| Error::Verification {
                    message: format!("{error:#}").replace(
                        &staged.path().display().to_string(),
                        &root.display().to_string(),
                    ),
                },
            )?;
            if previous != after {
                return Err(Error::IrChanged {
                    file: root.join(&entry),
                }
                .into());
            }
        }
    }
    if updated != text {
        changes.push(Change {
            path: manifest_name,
            before: text.into_bytes(),
            after: updated.into_bytes(),
        });
    }
    Ok(Migration {
        root,
        digest: tree.digest(),
        changes,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::migrate_pack::{Error, prepare};
    use crucible_contract::pack_tree::walk_dir;
    use std::path::Path;

    fn pack(root: &Path) {
        std::fs::write(root.join("crucible.toml"), "edition = 2 # preserve me\n[agent]\nbackend = \"command\"\nagent_cmd = \"true\"\ngoal = \"test\"\n[workflow]\ntype = \"playbook\"\nfile = \"workflow.star\"\n").unwrap();
        std::fs::write(
            root.join("helper.star"),
            "def make():\n    return command(\"a\", run = \"true\")\n",
        )
        .unwrap();
        std::fs::write(
            root.join("workflow.star"),
            "load(\"helper.star\", \"make\")\nworkflow(type = \"playbook\", tasks = [make()])\n",
        )
        .unwrap();
    }

    #[test]
    fn a_verified_pack_migration_is_comment_preserving_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let file = dir.path().join("workflow.star");
        let before = walk_dir(dir.path()).unwrap().tree.digest();
        let migration = prepare(&manifest, &file).unwrap();
        assert_eq!(migration.files().count(), 3);
        assert_eq!(walk_dir(dir.path()).unwrap().tree.digest(), before);
        migration.apply().unwrap();
        assert!(
            std::fs::read_to_string(&manifest)
                .unwrap()
                .starts_with("edition = 3 # preserve me")
        );
        assert!(
            std::fs::read_to_string(dir.path().join("helper.star"))
                .unwrap()
                .contains("task.Command")
        );
        assert!(!prepare(&manifest, &file).unwrap().changed());
    }

    #[test]
    fn ambiguous_and_unused_legacy_helpers_block_the_whole_migration() {
        for source in [
            "def unused():\n    return command\n",
            "def unused():\n    p = param\n    return p(\"x\")\n",
            "def unused():\n    c = condition\n    return c.All()\n",
            "def unused():\n    f = report\n    return f(\"r\", destination = {\"kind\": \"slack\"})\n",
            "def unused():\n    t = task\n    return t.Command(\"a\", run = \"true\", max_rounds = 2)\n",
            "def unused():\n    destination = {\"kind\": \"slack\"}\n    return task.Report(\"r\", destination = destination)\n",
            "def unused():\n    f = task.Command\n    return f(\"a\", max_rounds = 2)\n",
            "def unused():\n    kw = {\"max_rounds\": 2}\n    return task.Command(\"a\", **kw)\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            pack(dir.path());
            std::fs::write(dir.path().join("unused.star"), source).unwrap();
            let before = walk_dir(dir.path()).unwrap().tree.digest();
            let result = prepare(
                &dir.path().join("crucible.toml"),
                &dir.path().join("workflow.star"),
            );
            assert!(result.is_err(), "accepted {source}");
            let error = format!("{:#}", result.err().unwrap());
            assert!(error.contains("unused.star:"), "{error}");
            assert_eq!(walk_dir(dir.path()).unwrap().tree.digest(), before);
        }
    }

    #[test]
    fn migrations_refuse_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let file = dir.path().join("workflow.star");
        let migration = prepare(&manifest, &file).unwrap();
        std::fs::write(dir.path().join("helper.star"), "changed = True\n").unwrap();
        assert!(matches!(
            migration.apply().unwrap_err().downcast_ref::<Error>(),
            Some(Error::Changed { .. })
        ));
    }

    #[test]
    fn edition_one_migrates_with_an_environment_warning_without_an_adoption_step() {
        for edition in ["", "edition = 1\n"] {
            let dir = tempfile::tempdir().unwrap();
            pack(dir.path());
            let manifest = dir.path().join("crucible.toml");
            let file = dir.path().join("workflow.star");
            let text = std::fs::read_to_string(&manifest)
                .unwrap()
                .replace("edition = 2 # preserve me\n", edition);
            std::fs::write(&manifest, &text).unwrap();
            let migration = prepare(&manifest, &file).unwrap();
            assert_eq!(
                migration.warnings(),
                &[crate::plan::starlark::migrate_pack::Warning::HostEnvironment { variant: None }]
            );
            let warning = migration.warnings()[0].to_string();
            assert!(warning.contains("undeclared host environment"));
            assert!(warning.contains("[workflow].env"));
            assert_eq!(std::fs::read_to_string(&manifest).unwrap(), text);
            migration.apply().unwrap();
            assert_eq!(
                crate::manifest::Manifest::load(&manifest).unwrap().edition,
                crate::manifest::edition::Edition::Three
            );
            let second = prepare(&manifest, &file).unwrap();
            assert!(!second.changed());
            assert!(second.warnings().is_empty());
        }
    }

    #[test]
    fn edition_one_variants_warn_without_blocking_the_pack_migration() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            &manifest,
            format!("{text}\n[variant.legacy]\nedition = 1\n"),
        )
        .unwrap();
        let migration = prepare(&manifest, &dir.path().join("workflow.star")).unwrap();
        assert_eq!(migration.warnings().len(), 1);
        assert!(
            migration.warnings()[0]
                .to_string()
                .starts_with("variant legacy:")
        );
        migration.apply().unwrap();
        assert!(
            prepare(&manifest, &dir.path().join("workflow.star"))
                .unwrap()
                .warnings()
                .is_empty()
        );
    }

    #[test]
    fn pinned_legacy_libraries_are_neither_migrated_nor_rehashed() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let library = dir.path().join("deps/old");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(
            library.join("helper.star"),
            "def make():\n    return command(\"a\", run = \"true\")\n",
        )
        .unwrap();
        let digest = walk_dir(&library).unwrap().tree.digest();
        let manifest = dir.path().join("crucible.toml");
        let text = format!(
            "{}\n[deps.old]\ngit = \"https://example.invalid/old\"\nrev = \"main\"\ncommit = \"{}\"\ntree = \"{digest}\"\n",
            std::fs::read_to_string(&manifest).unwrap(),
            "1".repeat(40)
        );
        std::fs::write(&manifest, text).unwrap();
        let file = dir.path().join("workflow.star");
        std::fs::write(&file, "load(\"@old//helper.star\", \"make\")\nworkflow(type = \"playbook\", tasks = [make()])\n").unwrap();
        prepare(&manifest, &file).unwrap().apply().unwrap();
        assert_eq!(walk_dir(&library).unwrap().tree.digest(), digest);
        assert!(!prepare(&manifest, &file).unwrap().changed());
    }

    #[test]
    fn every_variant_is_verified_and_literal_list_fanout_retains_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let file = dir.path().join("workflow.star");
        let text = format!(
            "{}\n[variant.second]\nedition = 2 # variant\n[variant.second.workflow]\ntype = \"playbook\"\nfile = \"second.star\"\n",
            std::fs::read_to_string(&manifest).unwrap()
        );
        std::fs::write(&manifest, text).unwrap();
        std::fs::write(dir.path().join("second.star"), "c = command(\"c\", run = \"true\", over = each([\"a\", \"b\"], max = 2))\nworkflow.Playbook([c])\n").unwrap();
        prepare(&manifest, &file).unwrap().apply().unwrap();
        assert!(
            std::fs::read_to_string(dir.path().join("second.star"))
                .unwrap()
                .contains("task.Each([\"a\", \"b\"], max = 2)")
        );
        assert!(
            std::fs::read_to_string(&manifest)
                .unwrap()
                .contains("edition = 3 # variant")
        );
        assert!(!prepare(&manifest, &file).unwrap().changed());
    }

    #[cfg(unix)]
    #[test]
    fn migration_preserves_file_modes_and_refuses_linked_manifests() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let file = dir.path().join("workflow.star");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        prepare(&manifest, &file).unwrap().apply().unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o750
        );
        let linked = dir.path().join("linked.toml");
        std::os::unix::fs::symlink(&manifest, &linked).unwrap();
        assert!(prepare(&linked, &file).is_err());
    }

    #[test]
    fn variants_verify_their_own_workflow_lanes() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let mut text = std::fs::read_to_string(&manifest).unwrap();
        text.push_str("\n[repo]\npath = \".\"\n[variant.custom.judge]\nmeasure_cmd = \"true\"\ndirection = \"higher\"\nobjective = \"score\"\n[variant.custom.workflow]\ntype = \"custom\"\nfile = \"custom.star\"\n");
        std::fs::write(&manifest, text).unwrap();
        std::fs::write(dir.path().join("custom.star"),"p = propose(\"p\")\na = apply(\"a\", depends_on = [p])\nm = measure(\"m\", depends_on = [a])\nd = decide(\"d\", measurement = m)\nworkflow.Custom(tasks = [p,a,m,d])\n").unwrap();
        prepare(&manifest, &dir.path().join("workflow.star"))
            .unwrap()
            .apply()
            .unwrap();
        assert!(
            !prepare(&manifest, &dir.path().join("workflow.star"))
                .unwrap()
                .changed()
        );
    }

    #[test]
    fn typed_parameters_and_compound_conditions_survive_edition_migration() {
        let dir = tempfile::tempdir().unwrap();
        pack(dir.path());
        let manifest = dir.path().join("crucible.toml");
        let file = dir.path().join("workflow.star");
        let source = r#"params = {"attempts": param.Int(default = 3)}
a = task.Command("a", run = "true", emits = {"ready": "boolean"})
b = task.Command("b", run = "true", emits = {"ready": "boolean"})
c = task.Command("c", run = "true", when = condition.All(a.ready, b.ready))
workflow.Playbook([a, b, c])
"#;
        std::fs::write(&file, source).unwrap();
        prepare(&manifest, &file).unwrap().apply().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
        assert!(!prepare(&manifest, &file).unwrap().changed());
    }
}
