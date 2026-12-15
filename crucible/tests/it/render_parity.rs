//! Every render the controller links (RFC-0004 C-LINKED-RENDER) produces, for the same inputs,
//! exactly the bytes the `crucible` command line prints. Each test drives both paths.

use crucible::deploy::{
    DeployProfile, PackDelivery, PackPath, PlaybookLaunch, RenderOpts, RerunLaunch, TurnKind,
    TurnOpts, render_turn, render_yaml,
};
use crucible::flow::{FlowFormat, FlowInput, render};
use crucible::knobs::Harness;
use crucible::plan::starlark::{compile_file_with, declared_params, parent_or_cwd};
use crucible_contract::Tier;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture(rel: &str) -> PathBuf {
    crate_dir().join("tests/fixtures").join(rel)
}

fn delta_profile() -> PathBuf {
    fixture("deploy/gamma/delta/profile.toml")
}

/// Run the binary and return its stdout; a non-zero exit fails the test with stderr.
fn cli(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(args)
        .output()
        .expect("spawn crucible");
    assert!(
        out.status.success(),
        "crucible {args:?} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout is UTF-8")
}

fn scratch(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("crucible-render-parity-{name}-"))
        .tempdir()
        .expect("tempdir")
}

#[test]
fn deploy_render_matches_render_yaml() {
    let manifest = fixture("domains/gamma/crucible.delta.toml");
    let profile = delta_profile();
    let from_cli = cli(&[
        "deploy",
        "render",
        "--manifest",
        manifest.to_str().unwrap(),
        "--profile",
        profile.to_str().unwrap(),
        "--no-pin",
        "--iterations",
        "3",
        "--max-cost",
        "12.5",
        "--pr-repo",
        "example/fork",
        "--harness",
        "opencode",
        "--model",
        "qwen-3-8-27b",
    ]);
    let from_lib = render_yaml(
        &manifest,
        &profile,
        &RenderOpts {
            iterations: 3,
            max_cost: 12.5,
            digests: None,
            pr_repo: Some("example/fork".to_string()),
            pack: None,
            clusters_file: None,
            harness: Some(Harness::OpenCode),
            model: Some("qwen-3-8-27b".to_string()),
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("library render");
    assert!(from_lib.contains("kind: Pod"));
    assert_eq!(from_cli, from_lib);
}

fn write_playbook_pack(dir: &Path) {
    std::fs::write(
        dir.join("crucible.toml"),
        r#"
[repo]
path = "."
[agent]
backend = "openshell"
goal = "draft the roundup"
sandbox_image = "registry.example.com/alpha-sandbox:latest"
[workflow]
type = "playbook"
file = "workflow.star"
"#,
    )
    .expect("crucible.toml");
    std::fs::write(
        dir.join("workflow.star"),
        r#"
params = {
    "topic": {"type": "string", "required": True, "doc": "what to write up"},
    "depth": {"type": "string", "default": "--shallow", "doc": "how far to dig"},
}

draft = command(
    name = "draft",
    run = "echo " + param("topic") + " " + param("depth"),
)
"#,
    )
    .expect("workflow.star");
}

#[test]
fn deploy_render_pack_playbook_matches_render_yaml() {
    let tmp = scratch("pack");
    let pack = tmp.path().join("roundup");
    std::fs::create_dir_all(&pack).expect("mkdir pack");
    write_playbook_pack(&pack);
    let manifest = pack.join("crucible.toml");
    let profile = delta_profile();
    let from_cli = cli(&[
        "deploy",
        "render",
        "--manifest",
        manifest.to_str().unwrap(),
        "--profile",
        profile.to_str().unwrap(),
        "--no-pin",
        "--pack",
        "--pack-configmap-name",
        "crucible-run-42-pack",
        "--playbook",
        "--max-cost",
        "4.5",
        "--max-time",
        "30m",
        "--param",
        "topic=attention sinks",
        "--param",
        "depth=--deep",
    ]);
    let from_lib = render_yaml(
        &manifest,
        &profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 4.5,
            digests: None,
            pr_repo: None,
            pack: Some(PackDelivery {
                configmap_name: "crucible-run-42-pack".to_string(),
                run_name: "roundup".to_string(),
                inputs: Default::default(),
            }),
            clusters_file: None,
            harness: None,
            model: None,
            playbook: Some(PlaybookLaunch {
                max_time: "30m".parse().expect("30m is a duration"),
                max_cost: 4.5,
                params: BTreeMap::from([
                    ("topic".to_string(), "attention sinks".to_string()),
                    ("depth".to_string(), "--deep".to_string()),
                ]),
                rerun: None,
                variant: None,
                interactive_mux: None,
            }),
            platform: None,
            cluster: None,
        },
    )
    .expect("library render");
    assert!(from_lib.contains("kind: ConfigMap"));
    assert!(from_lib.contains("plan run"));
    assert_eq!(from_cli, from_lib);
}

/// A variant renders the same through the command line as through the library: the pod reads
/// the variant's `[agent]`, and its `plan run` names the variant.
#[test]
fn deploy_render_variant_matches_render_yaml() {
    let tmp = scratch("variant");
    let pack = tmp.path().join("roundup");
    std::fs::create_dir_all(&pack).expect("mkdir pack");
    write_playbook_pack(&pack);
    let manifest = pack.join("crucible.toml");
    let mut text = std::fs::read_to_string(&manifest).expect("manifest");
    text.push_str(
        "[variant.offline.agent]\nbackend = \"openshell\"\ngoal = \"draft the roundup\"\n\
         sandbox_image = \"registry.example.com/offline-sandbox:latest\"\n",
    );
    std::fs::write(&manifest, text).expect("manifest");
    let profile = delta_profile();
    let from_cli = cli(&[
        "deploy",
        "render",
        "--manifest",
        manifest.to_str().unwrap(),
        "--profile",
        profile.to_str().unwrap(),
        "--no-pin",
        "--pack",
        "--pack-configmap-name",
        "crucible-run-44-pack",
        "--playbook",
        "--max-cost",
        "4.5",
        "--max-time",
        "30m",
        "--variant",
        "offline",
        "--param",
        "topic=t",
    ]);
    let from_lib = render_yaml(
        &manifest,
        &profile,
        &RenderOpts {
            max_cost: 4.5,
            pack: Some(PackDelivery {
                configmap_name: "crucible-run-44-pack".to_string(),
                run_name: "roundup".to_string(),
                inputs: Default::default(),
            }),
            playbook: Some(PlaybookLaunch {
                max_time: "30m".parse().expect("30m is a duration"),
                max_cost: 4.5,
                params: BTreeMap::from([("topic".to_string(), "t".to_string())]),
                rerun: None,
                variant: Some("offline".parse().expect("variant name")),
                interactive_mux: None,
            }),
            ..RenderOpts::default()
        },
    )
    .expect("library render");
    assert!(
        from_lib.contains(" --variant offline --param"),
        "{from_lib}"
    );
    assert!(from_lib.contains("offline-sandbox"), "{from_lib}");
    assert!(!from_lib.contains("alpha-sandbox"), "{from_lib}");
    assert_eq!(from_cli, from_lib);
}

/// A rerun renders the same through the command line as through the library: the parent's
/// evidence URL on the controller and the tasks dispatched again.
#[test]
fn deploy_render_rerun_matches_render_yaml() {
    let tmp = scratch("rerun");
    let pack = tmp.path().join("roundup");
    std::fs::create_dir_all(&pack).expect("mkdir pack");
    write_playbook_pack(&pack);
    let manifest = pack.join("crucible.toml");
    let profile = tmp.path().join("profile.toml");
    let delta = std::fs::read_to_string(delta_profile()).expect("delta profile");
    std::fs::write(
        &profile,
        delta.replacen(
            "[cluster]\n",
            "[cluster]\ningest_url = \"http://crucible-controller.ns.svc:8080\"\n",
            1,
        ),
    )
    .expect("profile");
    let from_cli = cli(&[
        "deploy",
        "render",
        "--manifest",
        manifest.to_str().unwrap(),
        "--profile",
        profile.to_str().unwrap(),
        "--no-pin",
        "--pack",
        "--pack-configmap-name",
        "crucible-run-43-pack",
        "--playbook",
        "--max-cost",
        "4.5",
        "--max-time",
        "30m",
        "--param",
        "topic=t",
        "--rerun-of",
        "acme_x_7-1700",
        "--from",
        "draft",
    ]);
    let from_lib = render_yaml(
        &manifest,
        &profile,
        &RenderOpts {
            max_cost: 4.5,
            pack: Some(PackDelivery {
                configmap_name: "crucible-run-43-pack".to_string(),
                run_name: "roundup".to_string(),
                inputs: Default::default(),
            }),
            playbook: Some(PlaybookLaunch {
                max_time: "30m".parse().expect("30m is a duration"),
                max_cost: 4.5,
                params: BTreeMap::from([("topic".to_string(), "t".to_string())]),
                rerun: Some(RerunLaunch {
                    parent: "acme_x_7-1700".to_string(),
                    from: vec!["draft".to_string()],
                }),
                variant: None,
                interactive_mux: None,
            }),
            ..RenderOpts::default()
        },
    )
    .expect("library render");
    assert!(
        from_lib.contains(
            r#"--rerun-of "${CRUCIBLE_CONTROLLER_URL}/api/evidence/runs/acme_x_7-1700" --from 'draft'"#
        ),
        "{from_lib}"
    );
    assert_eq!(from_cli, from_lib);
}

#[test]
fn deploy_render_turn_matches_render_turn() {
    let tmp = scratch("turn");
    let goal = tmp.path().join("goal.md");
    std::fs::write(&goal, "# Make the router faster\n\nOne p99 at a time.\n").expect("goal.md");
    let profile = delta_profile();
    let from_cli = cli(&[
        "deploy",
        "render-turn",
        "--profile",
        profile.to_str().unwrap(),
        "--name",
        "crucible-scope-7",
        "--issue",
        "example/router#7",
        "--goal-file",
        goal.to_str().unwrap(),
        "--repo-url",
        "https://github.com/example/router.git",
        "--sandbox-image",
        "registry.example.com/router-sandbox:latest",
        "--max-cost",
        "2.5",
        "--no-pin",
        "--turn-kind",
        "scope",
        "--tier",
        "t1",
        "--gaming-refine-rounds",
        "2",
        "--authoritative",
        "--harness",
        "codex",
        "--model",
        "gpt-5.6-sol",
    ]);
    let from_lib = render_turn(
        &DeployProfile::load(&profile).expect("profile parses"),
        &TurnOpts {
            kind: TurnKind::Scope,
            name: "crucible-scope-7".to_string(),
            issue: "example/router#7".to_string(),
            goal_text: Some(std::fs::read_to_string(&goal).expect("goal")),
            repo_url: "https://github.com/example/router.git".to_string(),
            repo_ref: None,
            sandbox_image: "registry.example.com/router-sandbox:latest".to_string(),
            max_cost: 2.5,
            digests: None,
            tier: Some(Tier::T1),
            gaming_refine_rounds: 2,
            skip_gaming_review: false,
            authoritative: true,
            harness: Some(Harness::Codex),
            model: Some("gpt-5.6-sol".to_string()),
            pack_path: None,
        },
    )
    .expect("library render");
    assert!(from_lib.contains("- --tier\n    - t1\n"), "{from_lib}");
    assert_eq!(from_cli, from_lib);
}

/// `--pack-path` renders the same pack turn through the CLI as through the library, so a caller
/// that still shells the binary and one that links it dispatch the same pod.
#[test]
fn pack_path_renders_the_same_through_cli_and_library() {
    let profile = delta_profile();
    let from_cli = cli(&[
        "deploy",
        "render-turn",
        "--profile",
        profile.to_str().unwrap(),
        "--name",
        "crucible-scope-8",
        "--issue",
        "example/router#8",
        "--repo-url",
        "https://github.com/example/router.git",
        "--sandbox-image",
        "registry.example.com/router-sandbox:latest",
        "--no-pin",
        "--turn-kind",
        "scope",
        "--pack-path",
        "examples/selfhost",
    ]);
    let from_lib = render_turn(
        &DeployProfile::load(&profile).expect("profile parses"),
        &TurnOpts {
            kind: TurnKind::Scope,
            name: "crucible-scope-8".to_string(),
            issue: "example/router#8".to_string(),
            goal_text: None,
            repo_url: "https://github.com/example/router.git".to_string(),
            repo_ref: None,
            sandbox_image: "registry.example.com/router-sandbox:latest".to_string(),
            max_cost: 5.0,
            digests: None,
            tier: None,
            gaming_refine_rounds: 0,
            skip_gaming_review: false,
            authoritative: false,
            harness: None,
            model: None,
            pack_path: Some(PackPath::parse("examples/selfhost").expect("valid")),
        },
    )
    .expect("library render");
    assert!(
        from_lib.contains("- --pack\n    - /checkout/examples/selfhost\n"),
        "{from_lib}"
    );
    assert!(!from_lib.contains("--propose"));
    assert_eq!(from_cli, from_lib);
}

fn paper_workflow() -> PathBuf {
    crate_dir().join("../examples/paper/workflow.star")
}

#[test]
fn plan_params_matches_declared_params() {
    let file = paper_workflow();
    let from_cli = cli(&["plan", "params", "--file", file.to_str().unwrap()]);
    let source = std::fs::read_to_string(&file).expect("workflow source");
    let schema = declared_params(&source, &file).expect("declared params");
    let from_lib = format!(
        "{}\n",
        serde_json::to_string_pretty(&schema).expect("schema serializes")
    );
    assert!(from_lib.contains("paper_url"));
    assert_eq!(from_cli, from_lib);
}

#[test]
fn plan_compile_workflow_matches_compile_file_with() {
    let file = paper_workflow();
    let from_cli = cli(&[
        "plan",
        "compile-workflow",
        "--file",
        file.to_str().unwrap(),
        "--param",
        "paper_url=https://arxiv.org/abs/2309.17453",
    ]);
    let params = BTreeMap::from([(
        "paper_url".to_string(),
        "https://arxiv.org/abs/2309.17453".to_string(),
    )]);
    let compiled = compile_file_with(&file, parent_or_cwd(&file), &params).expect("compiles");
    assert!(compiled.declares_params);
    assert_eq!(from_cli, compiled.canonical_json);
}

#[test]
fn flow_matches_render() {
    let session = crate_dir().join("testdata/flow/run7-session.jsonl");
    let input = FlowInput {
        session_log: std::fs::read_to_string(&session).expect("session log"),
        spans_json: None,
    };
    let tmp = scratch("flow");
    for (ext, format) in [
        ("json", FlowFormat::Json),
        ("dot", FlowFormat::Dot),
        ("mmd", FlowFormat::Mermaid),
        ("html", FlowFormat::Html),
    ] {
        let out = tmp.path().join(format!("flow.{ext}"));
        cli(&[
            "flow",
            "--session",
            session.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]);
        let from_cli = std::fs::read_to_string(&out).expect("the CLI wrote --out");
        let from_lib = render(&input, format).expect("library render");
        assert_eq!(from_cli, from_lib, "{ext}");
    }
}

/// The controller unpacks every pack into a directory named `pack`, so a render that named the
/// run after its directory would give every run the same state subtree, and a run resuming from
/// it would continue whichever run wrote there last.
#[test]
fn a_delivered_pack_renders_under_its_run_name_not_its_directory() {
    let tmp = scratch("run-name");
    let pack = tmp.path().join("pack");
    std::fs::create_dir_all(&pack).expect("mkdir pack");
    write_playbook_pack(&pack);
    let profile = tmp.path().join("profile.toml");
    std::fs::write(
        &profile,
        std::fs::read_to_string(delta_profile())
            .expect("profile fixture")
            .replacen(
                "[cluster]\n",
                "[cluster]\nstate_pvc = \"shared-state\"\n",
                1,
            ),
    )
    .expect("profile");
    let yaml = render_yaml(
        &pack.join("crucible.toml"),
        &profile,
        &RenderOpts {
            pack: Some(PackDelivery {
                configmap_name: "crucible-run-7-pack".to_string(),
                run_name: "crucible-run-7".to_string(),
                inputs: Default::default(),
            }),
            playbook: Some(PlaybookLaunch {
                max_time: "30m".parse().expect("30m is a duration"),
                max_cost: 1.0,
                params: BTreeMap::from([("topic".to_string(), "t".to_string())]),
                rerun: None,
                variant: None,
                interactive_mux: None,
            }),
            ..RenderOpts::default()
        },
    )
    .expect("render");
    assert!(yaml.contains("subPath: state/crucible-run-7"), "{yaml}");
    assert!(
        yaml.contains("name: CRUCIBLE_RUN_NAME\n      value: crucible-run-7"),
        "{yaml}"
    );
    assert!(!yaml.contains("state/pack"), "{yaml}");
}

/// A delivered pack may inject a file only its run inputs carry (steering, a cursor under
/// `state/`): the render resolves the inject against the inputs, and still refuses one that
/// neither the pack nor the inputs provide.
#[test]
fn an_inject_resolves_through_the_run_inputs() {
    let tmp = scratch("inputs-inject");
    let pack = tmp.path().join("pack");
    std::fs::create_dir_all(&pack).expect("mkdir pack");
    write_playbook_pack(&pack);
    let manifest = pack.join("crucible.toml");
    let declared = std::fs::read_to_string(&manifest).expect("manifest");
    std::fs::write(
        &manifest,
        format!("{declared}[workspace]\ninject = [\"STEER.md\", \"state/cursor.json\"]\n"),
    )
    .expect("manifest");
    let render_with = |inputs: &[&str]| {
        render_yaml(
            &manifest,
            &delta_profile(),
            &RenderOpts {
                pack: Some(PackDelivery {
                    configmap_name: "crucible-run-7-pack".to_string(),
                    run_name: "crucible-run-7".to_string(),
                    inputs: inputs
                        .iter()
                        .map(|path| (path.parse().expect("pack path"), b"x".to_vec()))
                        .collect(),
                }),
                playbook: Some(PlaybookLaunch {
                    max_time: "30m".parse().expect("30m is a duration"),
                    max_cost: 1.0,
                    params: BTreeMap::from([("topic".to_string(), "t".to_string())]),
                    rerun: None,
                    variant: None,
                    interactive_mux: None,
                }),
                ..RenderOpts::default()
            },
        )
    };

    let yaml = render_with(&["STEER.md", "state/cursor.json"]).expect("render");
    assert!(yaml.contains("inputs.tar.gz"), "{yaml}");
    let err = render_with(&["STEER.md"]).expect_err("an inject nothing provides");
    assert!(format!("{err:#}").contains("state/cursor.json"), "{err:#}");
    assert!(!format!("{err:#}").contains("STEER.md ->"), "{err:#}");
}
