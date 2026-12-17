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

const STUBBORN: &str = r#"
stubborn = command(name = "stubborn", run = "trap '' TERM; echo stubborn >> ../ran.log; sleep 20; printf '{}\n'")
workflow(type = "playbook", tasks = [stubborn])
"#;

fn send(child: &Child, signal: nix::sys::signal::Signal) {
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("pid fits"));
    nix::sys::signal::kill(pid, signal).expect("signal the engine");
}

#[test]
fn a_second_signal_exits_a_run_whose_task_ignores_the_first() {
    use nix::sys::signal::Signal;
    for (signal, code) in [(Signal::SIGINT, 130), (Signal::SIGTERM, 143)] {
        let dir = pack(&format!("second-{code}"));
        std::fs::write(dir.join("workflow.star"), STUBBORN).unwrap();
        let mut child = start(&dir);
        assert!(
            wait_for(
                &dir.join("ran.log"),
                Instant::now() + Duration::from_secs(60)
            ),
            "the task never started"
        );
        send(&child, signal);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            child.try_wait().expect("wait on the engine").is_none(),
            "the first signal waits for the task"
        );
        send(&child, signal);
        let status = wait_for_exit(&mut child, Instant::now() + Duration::from_secs(10));
        assert_eq!(status.code(), Some(code));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_run_started_with_hangups_ignored_outlives_one() {
    let dir = pack("hangup");
    let mut child = Command::new("sh")
        .args(["-c", "trap '' HUP; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_crucible"))
        .args(["plan", "run", "--manifest", "crucible.toml"])
        .args(["--max-cost", "1", "--max-time", "5m"])
        .current_dir(&dir)
        .env("FORGE_STORAGE_ROOT", dir.join("storage"))
        .env("CRUCIBLE_RUN_NAME", "crucible-run-hangup")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn crucible");
    assert!(
        wait_for(
            &dir.join("ran.log"),
            Instant::now() + Duration::from_secs(60)
        ),
        "the task never started"
    );
    send(&child, nix::sys::signal::Signal::SIGHUP);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        child.try_wait().expect("wait on the engine").is_none(),
        "the hangup stopped the run"
    );
    send(&child, nix::sys::signal::Signal::SIGTERM);
    wait_for_exit(&mut child, Instant::now() + Duration::from_secs(20));
    let _ = std::fs::remove_dir_all(&dir);
}
