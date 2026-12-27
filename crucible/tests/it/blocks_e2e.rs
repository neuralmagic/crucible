use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn to_toml(value: &Value) -> toml::Value {
    match value {
        Value::Bool(b) => toml::Value::Boolean(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => toml::Value::Integer(i),
            None => toml::Value::Float(n.as_f64().unwrap()),
        },
        Value::String(s) => toml::Value::String(s.clone()),
        Value::Array(items) => toml::Value::Array(items.iter().map(to_toml).collect()),
        Value::Object(map) => {
            toml::Value::Table(map.iter().map(|(k, v)| (k.clone(), to_toml(v))).collect())
        }
        Value::Null => panic!("TOML has no null"),
    }
}

fn manifest(tasks: Value) -> String {
    toml::to_string(&to_toml(&json!({
        "edition": 2,
        "repo": {"path": "."},
        "workspace": {
            "dir": "workspace",
            "setup_cmd": "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline",
        },
        "agent": {"backend": "command", "agent_cmd": "true", "goal": "run the blocks"},
        "workflow": {"type": "playbook", "task": tasks},
    })))
    .unwrap()
}

fn pack(tag: &str, tasks: impl FnOnce(&Path) -> Value) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crucible-blocks-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("crucible.toml"), manifest(tasks(&dir))).unwrap();
    dir
}

fn run(dir: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "plan",
            "run",
            "--manifest",
            "crucible.toml",
            "--max-cost",
            "1",
            "--max-time",
            "5m",
        ])
        .args(extra)
        .current_dir(dir)
        .output()
        .expect("run crucible")
}

fn events(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("state/session.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn of_kind(dir: &Path, kind: &str) -> Vec<Value> {
    events(dir)
        .into_iter()
        .filter(|event| event["kind"] == kind)
        .collect()
}

fn row(dir: &Path, task: &str) -> Value {
    of_kind(dir, "task_result")
        .into_iter()
        .find(|event| event["task"] == task)
        .unwrap_or_else(|| panic!("no row for {task}"))
}

fn rows(dir: &Path) -> Vec<String> {
    of_kind(dir, "task_result")
        .iter()
        .map(|event| event["task"].as_str().unwrap().to_owned())
        .collect()
}

fn frames(dir: &Path) -> Vec<String> {
    of_kind(dir, "frame_started")
        .iter()
        .map(|event| event["task"].as_str().unwrap().to_owned())
        .collect()
}

fn shutdown(dir: &Path) -> Value {
    let lines = of_kind(dir, "shutdown");
    assert_eq!(lines.len(), 1, "{lines:?}");
    lines[0].clone()
}

fn command(name: &str, run: &str) -> Value {
    json!({"name": name, "kind": "command", "command": run})
}

fn python(name: &str, script: &str) -> Value {
    command(
        name,
        &format!(
            "python3 -c 'import json, os; i = json.loads(os.environ[\"CRUCIBLE_INPUTS\"]); {script}'"
        ),
    )
}

fn with(mut task: Value, extra: Value) -> Value {
    if let (Some(task), Value::Object(extra)) = (task.as_object_mut(), extra) {
        task.extend(extra);
    }
    task
}

fn ok(out: &std::process::Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn counter() -> Value {
    with(
        python(
            "step",
            "p = i.get(\"prev\") or {}; n = p.get(\"n\", 0) + 1; print(json.dumps({\"n\": n, \"go\": n < 3, \"round\": i[\"round\"]}))",
        ),
        json!({"emits": {"go": "boolean", "n": "number"}}),
    )
}

#[test]
fn a_loop_of_real_commands_reads_the_round_before_under_prev() {
    let dir = pack("loop", |_| {
        json!([
            {
                "name": "count",
                "kind": "block",
                "task": [counter()],
                "loop": {"again": {"task": "step", "field": "go"}, "rounds": 5},
                "result": "step",
            },
            with(
                python("tip", "print(json.dumps({\"total\": i[\"count\"][\"n\"]}))"),
                json!({"depends_on": ["count"]}),
            ),
        ])
    });
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    for n in 1..=3 {
        let step = row(&dir, &format!("count[round-{n}]/step"));
        assert_eq!(step["status"], "pass");
        assert_eq!(step["output"]["n"], n);
        assert_eq!(step["output"]["round"], n);
    }
    assert!(!rows(&dir).iter().any(|r| r.starts_with("count[round-4]")));
    assert_eq!(row(&dir, "count")["output"]["n"], 3);
    let stops = of_kind(&dir, "loop_stopped");
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["reason"], "condition");
    assert_eq!(stops[0]["round"], 3);
    assert_eq!(row(&dir, "tip")["output"]["total"], 3);
    assert_eq!(
        frames(&dir),
        ["count[round-1]", "count[round-2]", "count[round-3]"]
    );
    assert_eq!(shutdown(&dir)["dispatches"], 7);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_mapped_block_of_real_commands_runs_one_frame_per_item() {
    let dir = pack("mapped", |_| {
        json!([
            {
                "name": "each",
                "kind": "block",
                "over": ["a", "b"],
                "task": [python("mark", "print(json.dumps({\"item\": i[\"item\"]}))")],
            },
            with(command("after", "echo '{}'"), json!({"depends_on": ["each"]})),
        ])
    });
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    for item in ["a", "b"] {
        let mark = row(&dir, &format!("each[{item}]/mark"));
        assert_eq!(mark["status"], "pass");
        assert_eq!(mark["output"]["item"], item);
    }
    assert_eq!(row(&dir, "each")["status"], "pass");
    assert_eq!(frames(&dir), ["each[a]", "each[b]"]);
    let shutdown = shutdown(&dir);
    assert_eq!(shutdown["outcome"], "finished");
    assert_eq!(shutdown["dispatches"], 5);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn catch_and_ensure_run_real_commands_after_a_body_that_failed() {
    let dir = pack("handlers", |_| {
        json!([{
            "name": "b",
            "kind": "block",
            "task": [command("fail", "echo '{\"why\": \"broke\"}'; exit 1")],
            "catch": [python("undo", "print(json.dumps({\"saw\": i[\"outcome\"]}))")],
            "ensure": [command("tidy", "echo '{\"tidied\": true}'")],
        }])
    });
    let out = run(&dir, &[]);
    assert_eq!(out.status.code(), Some(3), "{}", ok(&out));
    assert_eq!(row(&dir, "b/fail")["status"], "fail");
    assert_eq!(row(&dir, "b/undo")["status"], "pass");
    assert!(row(&dir, "b/undo")["output"]["saw"].is_object());
    assert_eq!(row(&dir, "b/tidy")["output"]["tidied"], true);
    assert_eq!(row(&dir, "b")["status"], "fail");
    let order = rows(&dir);
    assert_eq!(order, ["b/fail", "b/undo", "b/tidy", "b"]);
    let shutdown = shutdown(&dir);
    assert_eq!(shutdown["outcome"], "error");
    assert_eq!(shutdown["dispatches"], 4, "the body frame and three tasks");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_loop_with_no_bound_stops_on_the_dispatch_ceiling() {
    let dir = pack("ceiling", |_| {
        json!([
            {
                "name": "spin",
                "kind": "block",
                "task": [with(
                    command("step", "echo '{\"go\": true}'"),
                    json!({"emits": {"go": "boolean"}}),
                )],
                "loop": {"again": {"task": "step", "field": "go"}},
                "result": "step",
            },
            with(command("after", "echo '{}'"), json!({"depends_on": ["spin"]})),
        ])
    });
    let out = run(&dir, &["--max-dispatches", "5"]);
    assert_eq!(out.status.code(), Some(3), "{}", ok(&out));
    let shutdown = shutdown(&dir);
    assert_eq!(shutdown["outcome"], "budget");
    assert_eq!(shutdown["reason"], "dispatch ceiling reached");
    assert_eq!(shutdown["dispatches"], 5);
    assert_eq!(row(&dir, "spin[round-2]/step")["status"], "pass");
    assert_eq!(
        row(&dir, "spin[round-3]/step")["blocked"]["reason"],
        "dispatch_ceiling"
    );
    assert_eq!(row(&dir, "after")["blocked"]["reason"], "dispatch_ceiling");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exported_fields_cross_the_block_boundary_without_exposing_its_body() {
    let dir = pack("exports", |_| {
        json!([
            {"name": "bundle", "kind": "block", "exports": {"score": {"task": "measure", "field": "score"}, "ready": {"task": "check", "field": "ready"}}, "task": [
                with(command("measure", "echo '{\"score\":7}'"), json!({"emits": {"score": "number"}})),
                with(command("check", "echo '{\"ready\":true}'"), json!({"emits": {"ready": "boolean"}}))
            ]},
            with(python("consume", "assert \"measure\" not in i; print(json.dumps(i[\"bundle\"]))"), json!({"depends_on": ["bundle"]}))
        ])
    });
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    assert_eq!(
        row(&dir, "bundle")["output"],
        json!({"score": 7, "ready": true})
    );
    assert_eq!(
        row(&dir, "consume")["output"],
        json!({"score": 7, "ready": true})
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_export_from_an_advisory_failed_source_fails_the_block() {
    let dir = pack("exports-failed", |_| {
        json!([
            {"name": "bundle", "kind": "block", "exports": {"score": {"task": "measure", "field": "score"}}, "task": [
                with(command("measure", "exit 1"), json!({"required": false, "emits": {"score": "number"}}))
            ]}
        ])
    });
    let _out = run(&dir, &[]);
    let result = row(&dir, "bundle");
    assert_eq!(result["status"], "fail");
    assert!(result["note"].as_str().unwrap().contains("export"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unavailable_exports_run_both_their_own_and_enclosing_catch_handlers() {
    for conditional in [false, true] {
        let dir = pack(
            if conditional {
                "exports-not-taken"
            } else {
                "exports-catch"
            },
            |_| {
                let measure = if conditional {
                    with(
                        command("measure", "echo '{\"score\":7}'"),
                        json!({"emits":{"score":"number"}, "depends_on":["gate"], "when":{"task":"gate","field":"ready"}}),
                    )
                } else {
                    with(
                        command("measure", "exit 1"),
                        json!({"required":false,"emits":{"score":"number"}}),
                    )
                };
                json!([{"name":"outer","kind":"block","task":[
                {"name":"bundle","kind":"block","exports":{"score":{"task":"measure","field":"score"}},"task":[
                    with(command("gate", "echo '{\"ready\":false}'"),json!({"emits":{"ready":"boolean"}})), measure
                ],"catch":[command("diagnose_inner","echo '{}'" )],"ensure":[command("cleanup","echo '{}'" )]}
            ],"catch":[command("diagnose","echo '{}'" )]}])
            },
        );
        let _out = run(&dir, &[]);
        for task in ["outer/bundle", "outer"] {
            assert_eq!(row(&dir, task)["status"], "fail");
        }
        for task in [
            "outer/bundle/diagnose_inner",
            "outer/bundle/cleanup",
            "outer/diagnose",
        ] {
            assert_eq!(row(&dir, task)["status"], "pass");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_isolated_dependent_releases_a_slow_sibling_before_the_join() {
    let dir = pack("refill", |dir| {
        let signal = dir.join("release");
        let wait = format!(
            "for i in $(seq 1 200); do if test -e '{}' ; then echo '{{}}'; exit 0; fi; sleep 0.025; done; exit 1",
            signal.display()
        );
        let release = format!(
            "test -s inputs/fast/value && touch '{}' && echo '{{}}'",
            signal.display()
        );
        json!([
            with(
                command("fast", "echo ok > value && echo '{}'"),
                json!({"isolation":"worktree","emits_files":["value"]})
            ),
            with(command("held", &wait), json!({"isolation":"worktree"})),
            with(
                command("release", &release),
                json!({"isolation":"worktree","depends_on":["fast"]})
            ),
            with(
                command("join", "echo '{}'"),
                json!({"depends_on":["held","release"]})
            )
        ])
    });
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    assert_eq!(rows(&dir).last().unwrap(), "join");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_isolated_mapped_pipeline_advances_the_first_finished_item() {
    let dir = pack("pipeline", |dir| {
        let signal = dir.join("advance");
        let wait = format!(
            r#"import time, pathlib; p = pathlib.Path("{}"); assert i["item"] == "fast" or any(p.exists() or time.sleep(0.025) for _ in range(200)); print("{{}}")"#,
            signal.display()
        );
        let advance = format!(
            r#"import pathlib; pathlib.Path("{}").touch(); print("{{}}")"#,
            signal.display()
        );
        json!([{
            "kind": "block", "name": "jobs", "over": ["fast","slow"], "isolation": "worktree",
            "task": [python("first", &wait), with(python("second", &advance), json!({"depends_on":["first"]}))]
        }])
    });
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    assert_eq!(row(&dir, "jobs[slow]/second")["status"], "pass");
    let _ = std::fs::remove_dir_all(dir);
}

fn observer_pack(tag: &str) -> PathBuf {
    let dir = pack(tag, |_| json!([command("placeholder", "true")]));
    std::fs::write(
        dir.join("crucible.toml"),
        r#"edition = 3
[agent]
backend = "command"
agent_cmd = "true"
goal = "observe"
[workflow]
type = "playbook"
file = "workflow.star"
"#,
    )
    .unwrap();
    dir
}

#[test]
fn an_observer_reads_only_passed_peers_without_waiting_for_later_work() {
    let dir = observer_pack("observe");
    let source = r#"
first = task.Command(name="first", run="echo '{\"number\":7}'", emits={"number":"integer"})
ready = task.Command(name="ready", depends_on=[first], run="echo '{}'")
peek = task.Command(name="peek", isolated=True, depends_on=[ready], observe=["first", "last"],
                    run="python3 -c 'import os,json; d=json.loads(os.environ[\"CRUCIBLE_INPUTS\"]); assert \"last\" not in d; print(json.dumps(d[\"first\"]))'", emits={"number":"integer"})
last = task.Command(name="last", depends_on=[peek], run="echo '{}'")
workflow.Playbook(tasks=[first, ready, peek, last])
"#;
    std::fs::write(dir.join("workflow.star"), source).unwrap();
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    assert_eq!(row(&dir, "peek")["output"]["number"], 7);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn isolated_loops_advance_and_observe_each_other_before_either_finishes() {
    let dir = observer_pack("overlap");
    let source = r#"
def worker(name, peer):
    tick = task.Command(name="tick", isolated=True, observe=[peer],
                        run="python3 tick.py " + name, emits={"more":"boolean","number":"integer"})
    return task.Block(name=name, tasks=[tick], result=tick, isolated=True,
                      loop=task.Loop(again=tick.more, rounds=2))
workflow.Playbook(tasks=[worker("first","second"),worker("second","first")])
"#;
    let script = r#"import json,os,sys,time
from pathlib import Path
i = json.loads(os.environ["CRUCIBLE_INPUTS"])
root = Path("ROOT")
def wait(name):
    assert any((root / name).exists() or time.sleep(0.02) for _ in range(250))
if sys.argv[1] == "first":
    if i["round"] == 2:
        (root / "advanced").touch()
        wait("seen")
elif i["round"] == 1:
    wait("advanced")
else:
    assert i["first"]["number"] == 1
    (root / "seen").touch()
print(json.dumps({"number":i["round"],"more":i["round"]==1}))
"#;
    let manifest = dir.join("crucible.toml");
    let config = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{config}\n[workspace]\ninject = ['tick.py']\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("tick.py"),
        script.replace("ROOT", &dir.to_string_lossy()),
    )
    .unwrap();
    std::fs::write(dir.join("workflow.star"), source).unwrap();
    let out = run(&dir, &[]);
    assert!(out.status.success(), "{}", ok(&out));
    assert_eq!(shutdown(&dir)["dispatches"], 8);
    let _ = std::fs::remove_dir_all(dir);
}
