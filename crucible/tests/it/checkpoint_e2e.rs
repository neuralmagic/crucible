use std::path::{Path, PathBuf};
use std::process::Command;

const MANIFEST: &str = r#"
[repo]
path = "."
[workspace]
dir = "workspace"
setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
[agent]
backend = "command"
agent_cmd = "true"
goal = "keep a checkpoint"
[workflow]
type = "playbook"
file = "workflow.star"
"#;

const WORKFLOW: &str = r#"
first = command(name = "first", run = "echo first >> ../ran.log && echo first > note.txt && printf '{}\n'")
graft = command(name = "graft", depends_on = ["first"], run = "sh ../graft.sh")
workflow(type = "playbook", tasks = [first, graft])
"#;

const FIXED_GRAFT: &str =
    r#"run = "echo graft-good > graft.txt && echo graft-good >> ../ran.log && printf '{}\n'")"#;
const GRAFTED: &str = r#"run = "sh ../graft.sh")"#;

const GRAFT: &str = r#"set -e
echo graft-bad >> ../ran.log
echo graft >> note.txt
git add -A
git -c user.email=c@l -c user.name=c -c commit.gpgsign=false -c core.hooksPath=/nonexistent commit -qm "task graft"
tree=$(git rev-parse HEAD^{tree})
root=$(git -c user.email=c@l -c user.name=c -c commit.gpgsign=false -c core.hooksPath=/nonexistent commit-tree "$tree" -m "task graft")
git update-ref "refs/heads/$(git symbolic-ref --short HEAD)" "$root"
printf '{}\n'
"#;

fn pack() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crucible-checkpoint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("pack dir");
    std::fs::write(dir.join("crucible.toml"), MANIFEST).expect("manifest");
    std::fs::write(dir.join("workflow.star"), WORKFLOW).expect("workflow");
    std::fs::write(dir.join("graft.sh"), GRAFT).expect("graft script");
    dir
}

fn crucible(dir: &Path, name: &str, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "plan",
        "run",
        "--manifest",
        "crucible.toml",
        "--max-cost",
        "1",
        "--max-time",
        "5m",
    ];
    args.extend_from_slice(extra);
    Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(args)
        .current_dir(dir)
        .env("FORGE_STORAGE_ROOT", dir.join("storage"))
        .env("CRUCIBLE_RUN_NAME", name)
        .output()
        .expect("run crucible")
}

fn events(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .expect("session log")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn result<'a>(events: &'a [serde_json::Value], task: &str) -> &'a serde_json::Value {
    events
        .iter()
        .find(|event| event["kind"] == "task_result" && event["task"] == task)
        .unwrap_or_else(|| panic!("no result for {task}"))
}

fn ran(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("ran.log"))
        .expect("ran.log")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_task_that_rewrites_history_fails_and_the_rerun_reuses_the_prior_checkpoint() {
    let dir = pack();
    let out = crucible(&dir, "parent-run", &[]);
    assert!(
        !out.status.success(),
        "the grafted run must not be valid\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let parent = events(&dir.join("state/session.jsonl"));
    assert_eq!(result(&parent, "first")["status"], "pass");
    assert_eq!(result(&parent, "graft")["status"], "fail");
    assert!(
        result(&parent, "graft")["note"]
            .as_str()
            .is_some_and(|note| note.contains("rewrote the workspace history")),
        "the graft must say why it failed: {}",
        result(&parent, "graft")
    );
    let tasks: Vec<String> = serde_json::from_slice(
        &std::fs::read(dir.join("state/git-memory/tasks.json")).expect("git memory"),
    )
    .expect("tasks index");
    assert_eq!(tasks, ["first"], "only the settled task is recorded");
    assert_eq!(
        ran(&dir),
        ["first", "graft-bad"],
        "the failed task's rewrite is discarded after it ran"
    );

    let head = Command::new("git")
        .arg("-C")
        .arg(dir.join("workspace"))
        .args(["log", "-1", "--format=%s"])
        .output()
        .expect("git log");
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        "task first",
        "the workspace is back on the last checkpoint"
    );

    std::fs::rename(dir.join("state"), dir.join("parent")).expect("keep the parent");
    let workflow = std::fs::read_to_string(dir.join("workflow.star")).expect("workflow");
    assert!(workflow.contains(GRAFTED), "{workflow}");
    std::fs::write(
        dir.join("workflow.star"),
        workflow.replace(GRAFTED, FIXED_GRAFT),
    )
    .expect("edit the workflow");

    let rerun = crucible(
        &dir,
        "rerun-run",
        &["--rerun-of", "parent", "--from", "graft"],
    );
    assert!(
        rerun.status.success(),
        "the rerun must reuse the checkpoint and pass\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    let session = events(&dir.join("state/session.jsonl"));
    assert_eq!(result(&session, "first")["status"], "pass");
    assert_eq!(
        result(&session, "first")["reused_from"],
        "parent-run",
        "the settled task is reused from the parent"
    );
    assert_eq!(result(&session, "graft")["status"], "pass");
    assert_eq!(
        ran(&dir),
        ["first", "graft-bad", "graft-good"],
        "the first task did not run again"
    );
    let tasks: Vec<String> = serde_json::from_slice(
        &std::fs::read(dir.join("state/git-memory/tasks.json")).expect("rerun git memory"),
    )
    .expect("rerun tasks index");
    assert_eq!(
        tasks,
        ["first", "graft"],
        "the rerun's memory carries the reused task and the new one"
    );
}
