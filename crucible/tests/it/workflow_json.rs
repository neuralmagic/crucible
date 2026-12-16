use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn workflow() -> Value {
    json!({"type":"playbook", "task":[{
        "name":"bundle", "kind":"block",
        "task":[{"name":"measure", "kind":"command", "command":"echo '{\"score\":7}'", "emits":{"score":"number"}}],
        "exports":{"score":{"task":"measure", "field":"score"}},
        "ensure":[{"name":"cleanup", "kind":"command", "command":"echo cleaned > cleaned.txt; echo '{}'"}]
    }]})
}

fn write_workflow(dir: &Path, value: &Value) {
    std::fs::write(
        dir.join("workflow.json"),
        serde_json::to_vec_pretty(value).unwrap(),
    )
    .unwrap();
}

fn manifest(dir: &Path) {
    std::fs::write(dir.join("seed.txt"), "fixture\n").unwrap();
    std::fs::write(
        dir.join("crucible.toml"),
        r#"
edition = 2
[workspace]
inject = ["seed.txt"]
[agent]
backend = "command"
agent_cmd = "true"
goal = "Exercise JSON authoring"
[workflow]
type = "playbook"
env = ["PATH"]
[[workflow.task]]
name = "placeholder"
kind = "command"
command = "echo '{}'"
"#,
    )
    .unwrap();
}

#[test]
fn workflow_json_can_be_validated_inspected_and_executed_with_launch_bounds() {
    let dir = tempfile::tempdir().unwrap();
    write_workflow(dir.path(), &workflow());
    let checked = cli(
        dir.path(),
        &["plan", "validate", "--file", "workflow.json", "--json"],
    );
    success(&checked);
    let checked: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(checked["valid"], true);
    assert_eq!(checked["tasks"], 3);
    for command in ["show", "explain"] {
        let output = cli(dir.path(), &["plan", command, "--file", "workflow.json"]);
        success(&output);
        assert!(String::from_utf8_lossy(&output.stdout).contains("bundle/measure"));
    }
    let missing = cli(dir.path(), &["plan", "run", "--file", "workflow.json"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--max-cost and --max-time"));
    assert!(!dir.path().join("cleaned.txt").exists());
    success(&cli(
        dir.path(),
        &[
            "plan",
            "run",
            "--file",
            "workflow.json",
            "--max-cost",
            "1",
            "--max-time",
            "30s",
        ],
    ));
    assert!(dir.path().join("cleaned.txt").exists());
}

#[test]
fn invalid_json_returns_structured_diagnostics_and_never_dispatches() {
    let dir = tempfile::tempdir().unwrap();
    let mut authored = workflow();
    authored["task"][0]["task"][0]["requried"] = json!(false);
    write_workflow(dir.path(), &authored);
    let output = cli(
        dir.path(),
        &["plan", "validate", "--file", "workflow.json", "--json"],
    );
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["valid"], false);
    assert_eq!(
        report["diagnostics"][0]["pointer"],
        "/task/0/task/0/requried"
    );
    assert_eq!(report["diagnostics"][0]["suggestion"], "required");
    let output = cli(
        dir.path(),
        &[
            "plan",
            "run",
            "--file",
            "workflow.json",
            "--max-cost",
            "1",
            "--max-time",
            "30s",
        ],
    );
    assert!(!output.status.success());
    assert!(!dir.path().join("cleaned.txt").exists());
}

#[test]
fn importing_json_preserves_manifest_authority_and_runs_the_same_graph() {
    let dir = tempfile::tempdir().unwrap();
    manifest(dir.path());
    write_workflow(dir.path(), &workflow());
    let output = cli(
        dir.path(),
        &[
            "plan",
            "compile-workflow",
            "--file",
            "workflow.json",
            "--manifest",
            "crucible.toml",
        ],
    );
    success(&output);
    let imported: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(imported["type"], "playbook");
    let text = std::fs::read_to_string(dir.path().join("crucible.toml")).unwrap();
    let imported: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(imported["workflow"]["env"][0].as_str(), Some("PATH"));
    assert!(imported["workflow"].get("file").is_none());
    success(&cli(
        dir.path(),
        &[
            "plan",
            "run",
            "--manifest",
            "crucible.toml",
            "--max-cost",
            "1",
            "--max-time",
            "30s",
        ],
    ));
    let log = std::fs::read_to_string(dir.path().join("state/session.jsonl")).unwrap();
    assert!(
        log.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|event| event["kind"] == "task_result"
                && event["task"] == "bundle"
                && event["output"]["score"] == 7)
    );
}

#[test]
fn a_supplied_graph_cannot_name_a_sandbox_the_manifest_does_not_declare() {
    let dir = tempfile::tempdir().unwrap();
    manifest(dir.path());
    write_workflow(
        dir.path(),
        &json!({"type":"playbook", "task":[{"name":"agent", "kind":"agent", "prompt":"hello", "sandbox":"undeclared"}]}),
    );
    let output = cli(
        dir.path(),
        &[
            "plan",
            "run",
            "--manifest",
            "crucible.toml",
            "--file",
            "workflow.json",
            "--max-cost",
            "1",
            "--max-time",
            "30s",
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("undeclared"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn an_invalid_import_leaves_the_manifest_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    manifest(dir.path());
    let path = dir.path().join("crucible.toml");
    let before = std::fs::read(&path).unwrap();
    write_workflow(
        dir.path(),
        &json!({"type":"playbook", "budget":{"usd":100}, "task":[]}),
    );
    let output = cli(
        dir.path(),
        &[
            "plan",
            "compile-workflow",
            "--file",
            "workflow.json",
            "--manifest",
            "crucible.toml",
        ],
    );
    assert!(!output.status.success());
    assert_eq!(before, std::fs::read(&path).unwrap());
}

#[test]
fn image_metadata_survives_import_and_unsupported_requests_are_recorded() {
    for isolated in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path());
        let mut task = json!({
            "name":"container", "kind":"command", "command":"touch executed; echo '{}'",
            "execution":{"kind":"container", "image":"alpine:3.21", "working_dir":".", "resources":{"requests":{"cpu_millis":250}, "limits":{"cpu_millis":1000,"memory_mib":4096}}}
        });
        if isolated {
            task["isolation"] = json!("worktree");
        }
        write_workflow(dir.path(), &json!({"type":"playbook", "task":[task]}));
        let explained = cli(dir.path(), &["plan", "explain", "--file", "workflow.json"]);
        success(&explained);
        assert!(String::from_utf8_lossy(&explained.stdout).contains("image=alpine:3.21"));
        success(&cli(
            dir.path(),
            &[
                "plan",
                "compile-workflow",
                "--file",
                "workflow.json",
                "--manifest",
                "crucible.toml",
            ],
        ));
        let imported: toml::Value =
            toml::from_str(&std::fs::read_to_string(dir.path().join("crucible.toml")).unwrap())
                .unwrap();
        assert_eq!(
            imported["workflow"]["task"][0]["execution"]["image"].as_str(),
            Some("alpine:3.21")
        );
        let output = cli(
            dir.path(),
            &[
                "plan",
                "run",
                "--manifest",
                "crucible.toml",
                "--max-cost",
                "1",
                "--max-time",
                "30s",
            ],
        );
        assert!(!output.status.success());
        let log = std::fs::read_to_string(dir.path().join("state/session.jsonl")).unwrap();
        let admitted = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["kind"] == "plan_admitted")
            .unwrap();
        assert_eq!(admitted["tasks"][0]["execution"]["image"], "alpine:3.21");
        assert_eq!(
            admitted["tasks"][0]["execution"]["resources"]["limits"]["memory_mib"],
            4096
        );
        let failure = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["kind"] == "task_result" && event["task"] == "container")
            .unwrap();
        assert_eq!(failure["status"], "fail");
        assert!(
            failure["note"]
                .as_str()
                .unwrap()
                .contains("requires scheduling requests")
        );
        assert!(!dir.path().join("workspace/executed").exists());
    }
}

#[test]
fn imported_exec_commands_keep_literal_arguments_and_manifest_environment_rules() {
    for isolated in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path());
        let command = json!({"executable":"python3", "args":["-c", "import json,os,sys; print(json.dumps({'literal':sys.argv[1], 'leaked':'CRUCIBLE_UNDECLARED_EXEC_TEST' in os.environ}))", "$(touch escaped) a b $HOME"]});
        write_workflow(
            dir.path(),
            &json!({"type":"playbook","task":[{
                "name":"literal", "kind":"command", "command":command,
                "execution":{"kind":"process","working_dir":"."},
            "isolation": if isolated { json!("worktree") } else { Value::Null }
            }]}),
        );
        success(&cli(
            dir.path(),
            &[
                "plan",
                "compile-workflow",
                "--file",
                "workflow.json",
                "--manifest",
                "crucible.toml",
            ],
        ));
        let output = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args([
                "plan",
                "run",
                "--manifest",
                "crucible.toml",
                "--max-cost",
                "1",
                "--max-time",
                "30s",
            ])
            .env("CRUCIBLE_UNDECLARED_EXEC_TEST", "must-not-leak")
            .current_dir(dir.path())
            .output()
            .unwrap();
        success(&output);
        let log = std::fs::read_to_string(dir.path().join("state/session.jsonl")).unwrap();
        let events: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let admitted = events
            .iter()
            .find(|event| event["kind"] == "plan_admitted")
            .unwrap();
        assert_eq!(admitted["tasks"][0]["command"], command);
        let result = events
            .iter()
            .find(|event| event["kind"] == "task_result" && event["task"] == "literal")
            .unwrap();
        assert_eq!(result["output"]["literal"], "$(touch escaped) a b $HOME");
        assert_eq!(result["output"]["leaked"], false);
        assert!(!dir.path().join("workspace/escaped").exists());
    }
}
