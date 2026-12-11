//! Every example source that compiles keeps its compiled JSON byte for byte, and the plan a run of
//! it admits keeps its digest, against the fixtures under `tests/fixtures/example-plans`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crucible::plan::ir::ValidPlan;
use crucible::plan::resume::plan_digest;
use crucible::plan::starlark::compile_file_with;
use crucible::plan::template::iteration_template;
use crucible::plan::workflow::{WorkflowCaps, WorkflowCfg, WorkflowType};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate sits in the workspace")
        .to_path_buf()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/example-plans")
}

fn files(dir: &Path, keep: &dyn Fn(&Path) -> bool, found: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            files(&path, keep, found);
        } else if keep(&path) {
            found.push(path);
        }
    }
}

fn admitted(workflow: &WorkflowCfg) -> ValidPlan {
    match workflow.workflow_type {
        WorkflowType::Playbook => workflow.playbook_plan().unwrap(),
        lane => iteration_template(
            Some(workflow),
            &WorkflowCaps::for_lane(lane).with_persistent_sessions(),
        )
        .unwrap(),
    }
}

const PARAMS: [(&str, &str, &str); 4] = [
    ("action-pins", "repo", "example/repo"),
    ("git-smoke", "repo", "example/repo"),
    ("paper", "paper_url", "https://arxiv.org/abs/2401.00001"),
    ("triage", "repo", "example/repo"),
];

struct Compiled {
    json: String,
    digest: String,
}

fn compiled_examples() -> BTreeMap<String, Compiled> {
    let examples = repo().join("examples");
    let mut found = Vec::new();
    files(
        &examples,
        &|path| path.file_name().is_some_and(|name| name == "workflow.star"),
        &mut found,
    );
    found
        .into_iter()
        .filter_map(|source| {
            let pack = source.parent().unwrap();
            let name = pack
                .strip_prefix(&examples)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let params: BTreeMap<String, String> = PARAMS
                .iter()
                .filter(|(example, _, _)| *example == name)
                .map(|(_, param, value)| ((*param).to_owned(), (*value).to_owned()))
                .collect();
            let compiled = compile_file_with(&source, pack, &params).ok()?;
            let digest = plan_digest(&admitted(&compiled.workflow));
            Some((
                name,
                Compiled {
                    json: compiled.canonical_json,
                    digest,
                },
            ))
        })
        .collect()
}

#[test]
fn every_compiling_example_keeps_its_compiled_json_and_plan_digest() {
    let compiled = compiled_examples();
    let digests_path = fixtures().join("digests.json");
    let digests: BTreeMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(&digests_path).unwrap()).unwrap();
    assert_eq!(
        compiled.keys().collect::<Vec<_>>(),
        digests.keys().collect::<Vec<_>>(),
        "the examples that compile are the examples with a digest"
    );
    let mut goldens = Vec::new();
    files(
        &fixtures(),
        &|path| path.extension().is_some_and(|ext| ext == "json") && path != digests_path,
        &mut goldens,
    );
    let golden_names: std::collections::BTreeSet<String> = goldens
        .iter()
        .map(|path| {
            path.strip_prefix(fixtures())
                .unwrap()
                .with_extension("")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        compiled.keys().collect::<Vec<_>>(),
        golden_names.iter().collect::<Vec<_>>(),
        "the examples that compile are the examples with compiled JSON"
    );
    for (name, example) in &compiled {
        let path = fixtures().join(format!("{name}.json"));
        let golden = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{name}: reading {}: {e}", path.display()));
        assert!(
            example.json == golden,
            "{name}: the compiled JSON differs from {}:\n{}",
            path.display(),
            example.json
        );
        assert_eq!(
            example.digest, digests[name],
            "{name}: the admitted plan's digest changed"
        );
    }
}
