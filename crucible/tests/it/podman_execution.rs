use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

fn fixture(task: Value) -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dir = tempfile::Builder::new()
        .prefix(".podman-test-")
        .tempdir_in(root)
        .unwrap();
    std::fs::create_dir(dir.path().join("app")).unwrap();
    std::fs::write(dir.path().join("app/seed"), "fixture").unwrap();
    std::fs::write(
        dir.path().join("crucible.toml"),
        r#"
edition = 2
[workspace]
inject = ["app"]
[agent]
backend = "command"
agent_cmd = "true"
goal = "Exercise container tasks"
[workflow]
type = "playbook"
env = ["PODMAN_ALLOWED?", "PODMAN_SECRET?"]
[[workflow.task]]
name = "placeholder"
kind = "command"
command = "true"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("workflow.json"),
        serde_json::to_vec(&json!({"type":"playbook","task":[task]})).unwrap(),
    )
    .unwrap();
    dir
}

fn task() -> Value {
    json!({"name":"container", "kind":"command", "command":"printf '{\"pass\":true}\n'", "execution":{"kind":"container","image":"docker.io/library/alpine:3","working_dir":"app", "resources":{"limits":{"cpu_millis":500,"memory_mib":128}}}})
}

fn launch(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crucible"));
    command.current_dir(dir).args([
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
    ]);
    command.env("PODMAN_ALLOWED", "enabled");
    command.env("PODMAN_FORBIDDEN", "not-forwarded");
    command.env("PODMAN_SECRET", "private-container-test-value");
    command
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn events(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("state/session.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn result(events: &[Value]) -> &Value {
    events
        .iter()
        .find(|event| event["kind"] == "task_result" && event["task"] == "container")
        .unwrap()
}

fn stand_in(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let script = bin.join("podman");
    std::fs::write(&script, r#"#!/usr/bin/env python3
import json, os, pathlib, stat, sys, time
args = sys.argv[1:]
record = {'args': args, 'connection': os.environ.get('CONTAINER_HOST')}
if args[0] == 'create':
    path = pathlib.Path(args[args.index('--env-file') + 1])
    record['mode'] = stat.S_IMODE(path.stat().st_mode)
    values = dict(line.split('=', 1) for line in path.read_text().splitlines())
    record['allowed'] = values.get('PODMAN_ALLOWED') == 'enabled'
    record['forbidden'] = 'PODMAN_FORBIDDEN' in values
    record['host_path'] = 'PATH' in values
    record['input_file'] = values.get('CRUCIBLE_INPUTS_FILE')
    record['input_dir'] = values.get('CRUCIBLE_INPUTS_DIR')
    record['legacy_inputs'] = 'CRUCIBLE_INPUTS' in values
    record['env_file'] = str(path)
if args[0] == 'cp':
    record['inputs'] = json.loads(pathlib.Path(args[1]).read_text())
with open(os.environ['PODMAN_TEST_LOG'], 'a') as log:
    log.write(json.dumps(record) + '\n')
case = os.environ.get('PODMAN_TEST_CASE', '')
if args[0] == 'info':
    print(json.dumps({'cgroupVersion':'v2', 'cgroupControllers':None if case == 'null-controllers' else [] if case == 'no-controller' else ['cpu','memory'], 'security':{'rootless':False}}))
elif args[0] == 'create':
    if case == 'create-fails': sys.exit(125)
    print('container-id')
elif args[0] == 'start':
    if case == 'start-hangs': time.sleep(30)
    if case == 'echo-secret':
        print(os.environ['PODMAN_SECRET'], file=sys.stderr)
        print('plain ' + os.environ['PODMAN_SECRET'])
        print(json.dumps({'pass':True, 'secret':os.environ['PODMAN_SECRET']}))
    elif case == 'echo-input-dir':
        records = [json.loads(line) for line in pathlib.Path(os.environ['PODMAN_TEST_LOG']).read_text().splitlines()]
        directory = next(r['input_dir'] for r in records if r['args'][0] == 'create')
        print(json.dumps({'pass':True, 'input_dir':directory}))
    else:
        print('{"pass":true,"score":7}')
elif args[0] == 'rm' and case == 'cleanup-fails':
    sys.exit(125)
elif args[0] not in ['cp','rm']:
    sys.exit(64)
"#).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn fake_launch(dir: &Path, case: &str) -> (Output, Vec<Value>) {
    let bin = stand_in(dir);
    let log = dir.join("podman.jsonl");
    let paths = std::iter::once(bin)
        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let mut command = launch(dir);
    if case == "tunnel" {
        command
            .env("CRUCIBLE_KUEUE_TUNNEL_TRUST_DOMAIN", "test.invalid")
            .env("CRUCIBLE_LOOP_SPIFFE_SOCKET", "/missing/test-spiffe.sock")
            .env("HOSTNAME", "test-container-run");
    }
    let output = command
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("PODMAN_TEST_LOG", &log)
        .env("PODMAN_TEST_CASE", case)
        .env("OPENSHELL_PODMAN_SOCKET", "/tmp/crucible-test-podman.sock")
        .output()
        .unwrap();
    let calls = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (output, calls)
}

#[test]
fn container_tasks_pass_only_declared_environment_and_clean_up_their_container() {
    let dir = fixture(task());
    let (output, calls) = fake_launch(dir.path(), "");
    success(&output);
    assert_eq!(
        calls
            .iter()
            .map(|call| call["args"][0].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["info", "create", "cp", "start", "rm"]
    );
    assert!(
        calls
            .iter()
            .all(|call| call["connection"] == "unix:///tmp/crucible-test-podman.sock")
    );
    let create = &calls[1];
    assert_eq!(create["mode"], 0o600);
    assert_eq!(create["allowed"], true);
    assert_eq!(create["forbidden"], false);
    assert_eq!(create["host_path"], false);
    assert_eq!(create["input_file"], "/crucible-inputs.json");
    assert!(!Path::new(create["env_file"].as_str().unwrap()).exists());
    let args = create["args"].as_array().unwrap();
    for flag in [
        "--cpu-period=1000000",
        "--cpu-quota=500000",
        "--memory=134217728",
        "--memory-swap=134217728",
    ] {
        assert!(args.contains(&json!(flag)));
    }
    assert!(
        !create["args"]
            .to_string()
            .contains("PODMAN_ALLOWED=enabled")
    );
    assert_eq!(result(&events(dir.path()))["status"], "pass");
}

#[test]
fn missing_controllers_and_failed_launches_never_run_a_host_command() {
    for case in ["no-controller", "create-fails", "start-hangs"] {
        let mut task = task();
        if case == "start-hangs" {
            task["timeout"] = json!("2s");
        }
        let dir = fixture(task.clone());
        let marker = dir.path().join("host-fallback");
        task["command"] = json!({"executable":"touch", "args":[marker]});
        std::fs::write(
            dir.path().join("workflow.json"),
            serde_json::to_vec(&json!({"type":"playbook", "task":[task]})).unwrap(),
        )
        .unwrap();
        let (output, calls) = fake_launch(dir.path(), case);
        assert!(!output.status.success());
        assert!(!marker.exists());
        let event = result(&events(dir.path())).clone();
        assert_eq!(event["status"], "fail");
        if case == "no-controller" {
            assert_eq!(calls.len(), 1);
            assert!(event["note"].as_str().unwrap().contains("cgroup v2 cpu"));
        } else {
            assert_eq!(calls.last().unwrap()["args"][0], "rm");
        }
        if case == "start-hangs" {
            assert!(event["note"].as_str().unwrap().contains("timed out"));
        }
    }
}

#[test]
#[ignore = "requires Podman with a running service and docker.io/library/alpine:3"]
fn real_podman_enforces_limits_and_preserves_arguments_outputs_and_isolation() {
    for isolated in [false, true] {
        let mut task = task();
        task["kind"] = json!("evaluate");
        task["threshold"] = json!(5);
        task["direction"] = json!("higher");
        task["emits_files"] = json!(["app/receipt.txt"]);
        task["command"] =
            json!({"executable":"sh", "args":["probe.sh", "a b $HOME $(touch escaped)", ""]});
        if isolated {
            task["isolation"] = json!("worktree");
        }
        let dir = fixture(task);
        std::fs::write(dir.path().join("app/probe.sh"), r#"test "$1" = 'a b $HOME $(touch escaped)' || exit 10
test "$2" = '' || exit 11
test "$PODMAN_ALLOWED" = enabled || exit 12
test -z "${PODMAN_FORBIDDEN+x}" || exit 13
test -s "$CRUCIBLE_INPUTS_FILE" || exit 14
printf receipt > receipt.txt
printf '{"score":7,"cpu":"%s","memory":"%s","cwd":"%s","cid":"%s"}\n' "$(cat /sys/fs/cgroup/cpu.max)" "$(cat /sys/fs/cgroup/memory.max)" "$PWD" "$HOSTNAME"
"#).unwrap();
        success(&launch(dir.path()).output().unwrap());
        let events = events(dir.path());
        let event = result(&events);
        assert_eq!(event["status"], "pass");
        assert_eq!(event["output"]["cpu"], "500000 1000000");
        assert_eq!(event["output"]["memory"], "134217728");
        assert_eq!(event["output"]["cwd"], "/workspace/app");
        assert!(
            dir.path()
                .join("state/files/container/app/receipt.txt")
                .exists()
        );
        assert_eq!(
            dir.path().join("workspace/app/receipt.txt").exists(),
            !isolated
        );
        assert!(!dir.path().join("workspace/app/escaped").exists());
        let id = event["output"]["cid"].as_str().unwrap();
        let listed = Command::new("podman")
            .args([
                "ps",
                "--all",
                "--filter",
                &format!("id={id}"),
                "--format",
                "{{.ID}}",
            ])
            .output()
            .unwrap();
        success(&listed);
        assert!(listed.stdout.is_empty());
    }
}

#[test]
#[ignore = "requires Podman with a running service and docker.io/library/alpine:3"]
fn real_podman_timeouts_remove_the_container_and_its_child_processes() {
    let mut task = task();
    task["timeout"] = json!("3s");
    task["command"] =
        json!("printf '{\"cid\":\"%s\"}\\n' \"$HOSTNAME\"; (sleep 30; touch leaked) & wait");
    let dir = fixture(task);
    let output = launch(dir.path()).output().unwrap();
    assert!(!output.status.success());
    let events = events(dir.path());
    assert!(
        result(&events)["note"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
    let id = events
        .iter()
        .filter(|event| event["kind"] == "task_output")
        .filter_map(|event| event["lines"].as_array())
        .flatten()
        .filter_map(|line| serde_json::from_str::<Value>(line.as_str()?).ok())
        .find_map(|value| value["cid"].as_str().map(str::to_owned))
        .expect("the container started and reported its ID");
    let listed = Command::new("podman")
        .args([
            "ps",
            "--all",
            "--filter",
            &format!("id={id}"),
            "--format",
            "{{.ID}}",
        ])
        .output()
        .unwrap();
    success(&listed);
    assert!(listed.stdout.is_empty());
    assert!(!dir.path().join("workspace/app/leaked").exists());
}

#[test]
fn container_environment_values_are_masked_in_streams_results_and_session_evidence() {
    let dir = fixture(task());
    let (output, _) = fake_launch(dir.path(), "echo-secret");
    success(&output);
    let evidence = std::fs::read_to_string(dir.path().join("state/session.jsonl")).unwrap();
    for text in [
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        evidence,
    ] {
        assert!(!text.contains("private-container-test-value"));
    }
    let events = events(dir.path());
    assert_eq!(result(&events)["output"]["secret"], "[REDACTED]");
    assert!(
        events.iter().any(|event| event["kind"] == "task_output"
            && event.to_string().contains("plain [REDACTED]"))
    );
}

#[test]
fn absent_controllers_only_refuse_tasks_that_declare_limits() {
    for limits in [false, true] {
        let mut task = task();
        if !limits {
            task["execution"]
                .as_object_mut()
                .unwrap()
                .remove("resources");
        }
        let dir = fixture(task);
        let (output, calls) = fake_launch(dir.path(), "null-controllers");
        if limits {
            assert!(!output.status.success());
            assert_eq!(calls.len(), 1);
            assert!(
                result(&events(dir.path()))["note"]
                    .as_str()
                    .unwrap()
                    .contains("cgroup v2 cpu")
            );
        } else {
            success(&output);
        }
    }
}

#[test]
fn cleanup_failures_are_recorded_without_repeating_the_removal() {
    let dir = fixture(task());
    let (output, calls) = fake_launch(dir.path(), "cleanup-fails");
    assert!(!output.status.success());
    assert_eq!(
        calls.iter().filter(|call| call["args"][0] == "rm").count(),
        1
    );
    assert!(
        result(&events(dir.path()))["note"]
            .as_str()
            .unwrap()
            .contains("could not be removed")
    );
}

#[test]
fn transport_named_images_are_passed_to_podman_as_registry_references() {
    for (source, reference) in [
        (
            "docker-archive:payload.tar",
            "docker://docker.io/library/docker-archive:payload.tar",
        ),
        (
            "docker-archive:5000/payload.tar",
            "docker://docker-archive:5000/payload.tar:latest",
        ),
    ] {
        let mut task = task();
        task["execution"]["image"] = json!(source);
        let dir = fixture(task);
        let (output, calls) = fake_launch(dir.path(), "");
        success(&output);
        let create = calls
            .iter()
            .find(|call| call["args"][0] == "create")
            .unwrap();
        assert!(
            create["args"]
                .as_array()
                .unwrap()
                .contains(&json!(reference))
        );
        assert!(!create["args"].as_array().unwrap().contains(&json!(source)));
    }
}

#[test]
fn configured_host_tunnels_are_refused_before_podman_or_transport_retries() {
    let dir = fixture(task());
    let (output, calls) = fake_launch(dir.path(), "tunnel");
    assert!(!output.status.success());
    assert!(calls.is_empty());
    let events = events(dir.path());
    assert!(
        result(&events)["note"]
            .as_str()
            .unwrap()
            .contains("Kueue tunnel")
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["kind"] == "task_result")
            .count(),
        1
    );
}

#[test]
fn named_inputs_use_a_read_only_mount_and_omit_legacy_container_delivery() {
    let mut named = task();
    named["inputs"] = json!({});
    let dir = fixture(named);
    let (output, calls) = fake_launch(dir.path(), "");
    success(&output);
    let create = calls.iter().find(|c| c["args"][0] == "create").unwrap();
    let input_dir = create["input_dir"].as_str().unwrap();
    assert!(input_dir.starts_with("/workspace/.crucible-inputs-"));
    assert!(create["input_file"].is_null());
    assert_eq!(create["legacy_inputs"], false);
    assert!(create["args"].as_array().unwrap().iter().any(|arg| {
        arg.as_str()
            .is_some_and(|arg| arg.contains(input_dir) && arg.contains("readonly"))
    }));
    assert!(!calls.iter().any(|c| c["args"][0] == "cp"));
    assert!(calls.iter().any(|c| c["args"][0] == "rm"));
}

#[test]
fn named_input_directories_are_not_redacted_as_credentials() {
    let mut t = task();
    t["inputs"] = json!({});
    let dir = fixture(t);
    let (output, records) = fake_launch(dir.path(), "echo-input-dir");
    success(&output);
    let directory = &records.iter().find(|r| r["args"][0] == "create").unwrap()["input_dir"];
    assert_eq!(
        &result(&events(dir.path()))["output"]["input_dir"],
        directory
    );
}
