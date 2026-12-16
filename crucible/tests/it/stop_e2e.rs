use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MANIFEST: &str = r#"
[repo]
path = "."
[workspace]
dir = "workspace"
setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
[agent]
backend = "command"
agent_cmd = "true"
goal = "stop a run"
[workflow]
type = "playbook"
file = "workflow.star"
"#;

const WORKFLOW: &str = r#"
slow = command(name = "slow", run = "echo slow >> ../ran.log && sleep 30 && printf '{}\n'", required = False)
fast = command(name = "fast", run = "echo fast >> ../ran.log && printf '{}\n'")
workflow(type = "playbook", tasks = [slow, fast])
"#;

fn pack(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crucible-stop-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("crucible.toml"), MANIFEST).unwrap();
    std::fs::write(dir.join("workflow.star"), WORKFLOW).unwrap();
    dir
}

fn start(dir: &Path) -> Child {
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
        .current_dir(dir)
        .env("FORGE_STORAGE_ROOT", dir.join("storage"))
        .env("CRUCIBLE_RUN_NAME", "crucible-run-stopped")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn crucible")
}

fn wait_for(path: &Path, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> std::process::ExitStatus {
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("wait on the engine") {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("the engine did not settle after the stop signal");
}

#[test]
fn a_stopped_playbook_settles_with_a_shutdown_and_stays_a_rerun_parent() {
    let dir = pack("settled");
    let mut child = start(&dir);
    assert!(
        wait_for(
            &dir.join("ran.log"),
            Instant::now() + Duration::from_secs(20)
        ),
        "the run never dispatched its first task"
    );
    std::thread::sleep(Duration::from_millis(200));
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("pid fits"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal the engine");

    let status = wait_for_exit(&mut child, Instant::now() + Duration::from_secs(20));
    let session = std::fs::read_to_string(dir.join("state/session.jsonl")).expect("session log");
    let events: Vec<serde_json::Value> = session
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "shutdown" && event["outcome"] == "stopped"),
        "status {status:?}; the run did not shut down stopped:\n{session}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("ran.log"))
            .expect("dispatch log")
            .lines()
            .collect::<Vec<_>>(),
        ["slow"],
        "the stop must not dispatch the next task"
    );
    let parent =
        crucible::plan::rerun::ParentDir::read(&dir.join("state")).expect("a finished parent");
    assert_eq!(parent.start.run, "crucible-run-stopped");
}
