use std::io::Read;
use std::path::Path;

use crate::errors::FileError;
use crate::manifest::edition::Edition;
use crate::plan::deps::MANIFEST_FILE;
use crate::plan::starlark::error::{CompileError, MAX_SOURCE_BYTES};
use crate::plan::starlark::state::{CompileContext, PathKind, Result};

pub(crate) fn read(directory: &Path) -> Result<Edition> {
    read_manifest(&directory.join(MANIFEST_FILE))
}

pub(crate) fn read_manifest(path: &Path) -> Result<Edition> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Edition::One),
        Err(error) => {
            return Err(FileError::at("reading edition manifest metadata", path)(error).into());
        }
    };
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CompileError::EditionManifest {
            path: path.to_path_buf(),
            line: 1,
            column: 1,
            message: "manifest filename must be UTF-8".to_owned(),
        })?;
    let (_, canonical) = CompileContext::resolve_under(
        crate::plan::starlark::parent_or_cwd(path),
        name,
        PathKind::Manifest,
    )
    .map_err(|error| error.at(PathKind::Manifest, &path.display().to_string()))?;
    let maximum = u64::try_from(MAX_SOURCE_BYTES).map_err(|_| CompileError::EditionManifest {
        path: path.to_path_buf(),
        line: 1,
        column: 1,
        message: "manifest byte limit cannot be represented".to_owned(),
    })?;
    let too_large = || CompileError::EditionManifest {
        path: path.to_path_buf(),
        line: 1,
        column: 1,
        message: format!("edition manifest exceeds the {MAX_SOURCE_BYTES}-byte limit"),
    };
    if metadata.len() > maximum {
        return Err(too_large());
    }
    let mut text = String::new();
    std::fs::File::open(&canonical)
        .and_then(|file| file.take(maximum + 1).read_to_string(&mut text))
        .map_err(FileError::at("reading edition manifest", path))?;
    if text.len() > MAX_SOURCE_BYTES {
        return Err(too_large());
    }
    #[derive(serde::Deserialize)]
    struct Manifest {
        #[serde(default)]
        edition: Edition,
    }
    toml::from_str::<Manifest>(&text)
        .map(|manifest| manifest.edition)
        .map_err(|error| {
            let offset = error.span().map_or(0, |span| span.start).min(text.len());
            let prefix = &text.as_bytes()[..offset];
            let (line, column) = prefix.iter().fold((1, 1), |(line, column), byte| {
                if *byte == b'\n' {
                    (line + 1, 1)
                } else {
                    (line, column + 1)
                }
            });
            CompileError::EditionManifest {
                path: path.to_path_buf(),
                line,
                column,
                message: error.message().to_owned(),
            }
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use crate::manifest::edition::Edition;
    use crate::plan::deps::Root;
    use crate::plan::starlark::editions::read;
    use crate::plan::starlark::{CompileRoot, compile_launch_file_in, compile_source};

    fn pin(pack: &Path, edition: &str, libraries: &[&str]) {
        let mut manifest = edition.to_owned();
        for name in libraries {
            let digest = crucible_contract::pack_tree::walk_dir(&pack.join("deps").join(name))
                .unwrap()
                .tree
                .digest();
            manifest.push_str(&format!("\n[deps.{name}]\ngit = \"https://example.invalid/{name}\"\nrev = \"main\"\ncommit = \"{}\"\ntree = \"{digest}\"\n", "1".repeat(40)));
        }
        std::fs::write(pack.join("crucible.toml"), manifest).unwrap();
    }

    #[test]
    fn nested_loads_use_their_pinned_root_editions_and_preserve_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        for name in ["old", "new"] {
            std::fs::create_dir_all(pack.join("deps").join(name).join("lib")).unwrap();
        }
        std::fs::create_dir_all(pack.join("lib")).unwrap();
        std::fs::write(
            pack.join("deps/old/helper.star"),
            "def make():\n    return command(\"one\", run = \"true\")\n",
        )
        .unwrap();
        std::fs::write(pack.join("deps/new/crucible.toml"), "edition = 2\n").unwrap();
        std::fs::write(pack.join("deps/new/lib/crucible.toml"), "edition = 99\n").unwrap();
        std::fs::write(
            pack.join("deps/new/lib/helper.star"),
            "load(\"@old//helper.star\", \"make\")\ndef wrapped():\n    return make()\n",
        )
        .unwrap();
        std::fs::write(
            pack.join("deps/new/main.star"),
            "load(\"lib/helper.star\", \"wrapped\")\ndef exported():\n    return wrapped()\n",
        )
        .unwrap();
        std::fs::write(pack.join("lib/crucible.toml"), "edition = 99\n").unwrap();
        std::fs::write(
            pack.join("lib/local.star"),
            "load(\"@new//main.star\", \"exported\")\ndef local():\n    return exported()\n",
        )
        .unwrap();
        pin(pack, "edition = 2\n", &["old", "new"]);
        let source = "load(\"lib/local.star\", \"local\")\nworkflow.Playbook([local()])\n";
        let compiled = compile_source(source, &pack.join("workflow.star"), pack).unwrap();
        assert_eq!(
            compiled.source_editions,
            BTreeMap::from([
                (Root::Pack, Edition::Two),
                (Root::Dep("old".parse().unwrap()), Edition::One),
                (Root::Dep("new".parse().unwrap()), Edition::Two),
            ])
        );
        assert_eq!(compiled.workflow.edition, Edition::Two);
        let direct = compile_source(
            "t = task.Command(\"one\", run = \"true\")\nworkflow.Playbook([t])\n",
            &pack.join("workflow.star"),
            pack,
        )
        .unwrap();
        assert_eq!(compiled.canonical_json, direct.canonical_json);
        std::fs::write(pack.join("deps/old/crucible.toml"), "edition = 1\n").unwrap();
        pin(pack, "edition = 1\n", &["old", "new"]);
        let older = compile_source(source, &pack.join("workflow.star"), pack).unwrap();
        assert_eq!(older.workflow.edition, Edition::One);
        assert_eq!(
            older.source_editions[&Root::Dep("new".parse().unwrap())],
            Edition::Two
        );
        assert_eq!(compiled.canonical_json, older.canonical_json);
    }

    #[test]
    fn a_pinned_invalid_library_edition_reports_the_manifest_and_cannot_be_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        std::fs::create_dir_all(pack.join("deps/bad")).unwrap();
        std::fs::write(pack.join("deps/bad/helper.star"), "value = 1\n").unwrap();
        let source = "load(\"@bad//helper.star\", \"value\")\nworkflow.Playbook([])\n";
        for declaration in [
            "edition = 99",
            "edition = 4",
            "edition = -1",
            "edition = \"2\"",
            "edition = [",
        ] {
            std::fs::write(
                pack.join("deps/bad/crucible.toml"),
                format!("# library\n{declaration}\n"),
            )
            .unwrap();
            pin(pack, "edition = 2\n", &["bad"]);
            let error = compile_source(source, &pack.join("workflow.star"), pack).unwrap_err();
            let shown = crate::errors::report(&error);
            assert!(shown.contains("deps/bad/crucible.toml:2:"), "{shown}");
            assert!(
                error
                    .anchor()
                    .unwrap()
                    .file
                    .ends_with("deps/bad/crucible.toml"),
                "{error}"
            );
        }
        std::fs::write(pack.join("deps/bad/crucible.toml"), "edition = 1\n").unwrap();
        let error = compile_source(source, &pack.join("workflow.star"), pack).unwrap_err();
        assert!(error.message().contains("tree"), "{error}");
    }

    #[test]
    fn a_library_edition_does_not_widen_the_consuming_lane() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        std::fs::create_dir_all(pack.join("deps/old")).unwrap();
        std::fs::write(pack.join("deps/old/crucible.toml"), "edition = 1\n").unwrap();
        std::fs::write(
            pack.join("deps/old/helper.star"),
            "t = route(name = \"gate\")\n",
        )
        .unwrap();
        pin(pack, "edition = 2\n", &["old"]);
        let error = compile_source(
            "load(\"@old//helper.star\", \"t\")\nworkflow.Autoresearch([])\n",
            &pack.join("workflow.star"),
            pack,
        )
        .unwrap_err();
        let shown = crate::errors::report(&error);
        assert!(shown.contains("helper.star:1:"), "{shown}");
        assert!(shown.contains("route"), "{shown}");
        assert!(shown.contains("unknown workflow DSL function"), "{shown}");
    }

    #[test]
    fn an_explicit_manifest_edition_controls_launches_instead_of_the_conventional_file() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        std::fs::write(pack.join("crucible.toml"), "edition = 1\n").unwrap();
        let source = pack.join("workflow.star");
        std::fs::write(
            &source,
            "t = task.Command(\"one\", run = \"true\")\nworkflow.Playbook([t])\n",
        )
        .unwrap();
        let compiled = compile_launch_file_in(
            &source,
            CompileRoot {
                directory: pack,
                edition: Edition::Two,
            },
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(compiled.workflow.edition, Edition::Two);
        assert_eq!(compiled.source_editions[&Root::Pack], Edition::Two);
    }

    #[test]
    fn alternate_manifest_names_supply_the_authoring_edition() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        std::fs::write(pack.join("crucible.toml"), "edition = 1\n").unwrap();
        let manifest = pack.join("custom.toml");
        std::fs::write(&manifest, "edition = 2\n[agent]\ngoal = \"test\"\n[workflow]\ntype = \"playbook\"\nfile = \"workflow.star\"\n").unwrap();
        let source = pack.join("workflow.star");
        std::fs::write(
            &source,
            "t = task.Command(\"one\", run = \"true\")\nworkflow.Playbook([t])\n",
        )
        .unwrap();
        let compiled =
            crate::plan::starlark::materialize_manifest(&source, &manifest, &BTreeMap::new())
                .unwrap();
        assert_eq!(compiled.workflow.edition, Edition::Two);
        assert_eq!(compiled.source_editions[&Root::Pack], Edition::Two);
    }

    #[test]
    fn repeated_spellings_share_one_library_evaluation_and_edition() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        std::fs::create_dir_all(pack.join("deps/old")).unwrap();
        std::fs::write(
            pack.join("deps/old/helper.star"),
            "built = command(\"once\", run = \"true\")\n",
        )
        .unwrap();
        std::fs::write(
            pack.join("deps/old/bridge.star"),
            "load(\"helper.star\", \"built\")\nexported = built\n",
        )
        .unwrap();
        pin(pack, "edition = 2\n", &["old"]);
        let compiled = compile_source("load(\"@old//bridge.star\", \"exported\")\nload(\"@old//./helper.star\", \"built\")\nworkflow.Playbook([exported])\n", &pack.join("workflow.star"), pack).unwrap();
        assert_eq!(compiled.workflow.tasks.len(), 1);
        assert_eq!(compiled.source_editions.len(), 2);
        assert_eq!(
            compiled.source_editions[&Root::Dep("old".parse().unwrap())],
            Edition::One
        );
    }

    #[test]
    fn edition_manifests_are_bounded_and_errors_do_not_echo_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()).unwrap(), Edition::One);
        let manifest = dir.path().join("crucible.toml");
        std::fs::write(
            &manifest,
            "edition = 99 # secret-value\npassword = \"secret-value\"\n",
        )
        .unwrap();
        let error = crate::errors::report(&read(dir.path()).unwrap_err());
        assert!(!error.contains("secret-value"), "{error}");
        assert!(error.contains("supports 1 and 2 and 3"), "{error}");
        std::fs::write(
            &manifest,
            " ".repeat(crate::plan::starlark::error::MAX_SOURCE_BYTES + 1),
        )
        .unwrap();
        assert!(
            read(dir.path())
                .unwrap_err()
                .message()
                .contains("byte limit")
        );
    }

    #[cfg(unix)]
    #[test]
    fn edition_manifests_cannot_follow_symbolic_or_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(outside.path(), "edition = 2\n").unwrap();
        let manifest = dir.path().join("crucible.toml");
        std::os::unix::fs::symlink(outside.path(), &manifest).unwrap();
        assert!(read(dir.path()).unwrap_err().message().contains("symlinks"));
        std::fs::remove_file(&manifest).unwrap();
        std::fs::hard_link(outside.path(), &manifest).unwrap();
        assert!(read(dir.path()).unwrap_err().message().contains("names"));
    }

    #[test]
    fn edition_three_preserves_graph_bytes_and_exposes_collision_safe_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.star");
        let old = "read = command(\"read\", run = \"true\", emits = {\"ready\": \"boolean\"})\ngate = route(\"gate\", decider = output(read), questions = {\"ready\": noul(ask = \"ready?\", drop = [\"no\", \"uncertain\"])})\na = command(\"a\", run = \"true\", when = gate.ready.any_of(\"yes\"), emits = [\"optional\"])\nb = command(\"b\", run = \"true\", depends_on = [optional(a)], over = repeat(times = 2))\nworkflow.Playbook([read, gate, a, b])\n";
        let before = compile_source(old, &file, dir.path()).unwrap();
        std::fs::write(dir.path().join("crucible.toml"), "edition = 3\n").unwrap();
        let modern = old
            .replace("command(", "task.Command(")
            .replace("optional(a)", "task.Optional(a)")
            .replace("route(", "task.Route(")
            .replace("output(", "route.Output(")
            .replace("noul(", "route.Noul(")
            .replace("repeat(", "task.Repeat(");
        let after = compile_source(&modern, &file, dir.path()).unwrap();
        assert_eq!(before.canonical_json, after.canonical_json);
        assert_eq!(after.workflow.edition, Edition::Three);
        let error = compile_source(
            &modern.replace("task.Optional(a)", "a.optional()"),
            &file,
            dir.path(),
        )
        .unwrap_err();
        assert!(error.message().contains("task.Optional"), "{error}");
    }

    #[test]
    fn edition_three_rejects_legacy_calls_keywords_and_dynamic_destinations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("crucible.toml"), "edition = 3\n").unwrap();
        let file = dir.path().join("workflow.star");
        for (source, expected) in [
            (
                "a = command(\"a\", run = \"true\")\nworkflow.Playbook([a])",
                "task.Command",
            ),
            (
                "workflow(type = \"playbook\", tasks = [])",
                "workflow.Playbook",
            ),
            (
                "def unused():\n    task.Command(\"a\", max_rounds = 2)\nworkflow.Playbook([])",
                "task.SendBack",
            ),
            (
                "kw = {\"max_rounds\": 2}\na = task.Command(\"a\", run = \"true\", **kw)\nworkflow.Playbook([a])",
                "max_rounds",
            ),
            (
                "dest = {\"kind\": \"slack\"}\na = task.Report(\"a\", destination = dest)\nworkflow.Playbook([a])",
                "report.Slack",
            ),
            (
                "f = report\na = f(\"a\")\nworkflow.Playbook([a])",
                "task.Report",
            ),
        ] {
            let error = compile_source(source, &file, dir.path()).unwrap_err();
            let report = crate::errors::report(&error);
            assert!(report.contains(expected), "{report}");
            assert!(report.contains("workflow.star:"), "{report}");
        }
    }

    #[test]
    fn deferred_library_calls_validate_arguments_in_their_defining_edition() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("deps/lib")).unwrap();
        let helper = "def make():\n    a = task.Command(\"a\", run = \"true\")\n    kw = {\"max_rounds\": 2}\n    b = task.Command(\"b\", run = \"true\", depends_on = [a], revise = a, **kw)\n    return [a, b]\n";
        std::fs::write(root.join("deps/lib/helper.star"), helper).unwrap();
        let source =
            "load(\"@lib//helper.star\", renamed = \"make\")\nworkflow.Playbook(renamed())\n";
        pin(root, "edition = 3\n", &["lib"]);
        let legacy = compile_source(source, &root.join("workflow.star"), root).unwrap();
        assert_eq!(legacy.workflow.edition, Edition::Three);
        assert_eq!(
            legacy.source_editions[&Root::Dep("lib".parse().unwrap())],
            Edition::One
        );
        std::fs::write(root.join("deps/lib/crucible.toml"), "edition = 3\n").unwrap();
        pin(root, "edition = 1\n", &["lib"]);
        let error = compile_source(source, &root.join("workflow.star"), root).unwrap_err();
        let report = crate::errors::report(&error);
        assert!(report.contains("max_rounds"), "{report}");
        assert!(report.contains("deps/lib/helper.star:4:"), "{report}");
        let caller = "load(\"@lib//helper.star\", \"make\")\na = command(\"root\", run = \"true\")\nb = command(\"root2\", run = \"true\", depends_on = [a], revise = a, max_rounds = 2)\nworkflow.Playbook([a,b] + make())\n";
        let report = crate::errors::report(
            &compile_source(caller, &root.join("workflow.star"), root).unwrap_err(),
        );
        assert!(report.contains("deps/lib/helper.star:4:"), "{report}");

        std::fs::write(
            root.join("deps/lib/helper.star"),
            helper.replace("revise = a, **kw", "revise = task.SendBack(a, rounds = 2)"),
        )
        .unwrap();
        pin(root, "edition = 1\n", &["lib"]);
        let modern = compile_source(source, &root.join("workflow.star"), root).unwrap();
        assert_eq!(legacy.canonical_json, modern.canonical_json);
    }
}
