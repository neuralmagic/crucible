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

fn pack_files(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("crucible-checkpoint-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("pack dir");
    for (name, content) in files {
        std::fs::write(dir.join(name), content).expect(name);
    }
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

fn events(path: &Path) -> Vec<serde_json::Value> {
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
    let dir = pack_files(
        "graft",
        &[
            ("crucible.toml", MANIFEST),
            ("workflow.star", WORKFLOW),
            ("graft.sh", GRAFT),
        ],
    );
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
    assert_eq!(tasks, ["first"]);
    assert_eq!(ran(&dir), ["first", "graft-bad"]);

    let head = Command::new("git")
        .arg("-C")
        .arg(dir.join("workspace"))
        .args(["log", "-1", "--format=%s"])
        .output()
        .expect("git log");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "task first");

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
    assert_eq!(result(&session, "first")["reused_from"], "parent-run");
    assert_eq!(result(&session, "graft")["status"], "pass");
    assert_eq!(ran(&dir), ["first", "graft-bad", "graft-good"]);
    let tasks: Vec<String> = serde_json::from_slice(
        &std::fs::read(dir.join("state/git-memory/tasks.json")).expect("rerun git memory"),
    )
    .expect("rerun tasks index");
    assert_eq!(tasks, ["first", "graft"]);
}

const OWN_WORKFLOW: &str = r#"
first = command(name = "first", run = "echo first > a.txt && printf '{}\n'")
own = command(name = "own", depends_on = ["first"], run = "sh ../own.sh")
after = command(name = "after", depends_on = ["own"], run = "echo after > c.txt && echo after >> ../ran.log && printf '{}\n'")
workflow(type = "playbook", tasks = [first, own, after])
"#;

const OWN_SCRIPT: &str = r#"set -e
echo own > b.txt
git add -A
git -c user.email=c@l -c user.name=c -c commit.gpgsign=false -c core.hooksPath=/nonexistent commit -qm "own message, not a task label"
printf '{}\n'
"#;

const AFTER_DEF: &str =
    r#"run = "echo after > c.txt && echo after >> ../ran.log && printf '{}\n'")"#;
const AFTER_FIXED: &str =
    r#"run = "test -f a.txt && test -f b.txt && echo after-good >> ../ran.log && printf '{}\n'")"#;

#[test]
fn a_task_that_commits_with_its_own_message_keeps_the_checkpoint() {
    let dir = pack_files(
        "own-message",
        &[
            ("crucible.toml", MANIFEST),
            ("workflow.star", OWN_WORKFLOW),
            ("own.sh", OWN_SCRIPT),
        ],
    );
    let out = crucible(&dir, "parent-run", &[]);
    assert!(
        out.status.success(),
        "own-message commit must pass\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let tasks: Vec<String> = serde_json::from_slice(
        &std::fs::read(dir.join("state/git-memory/tasks.json")).expect("git memory"),
    )
    .expect("tasks index");
    assert_eq!(tasks, ["first", "own", "after"]);

    std::fs::rename(dir.join("state"), dir.join("parent")).expect("keep the parent");
    let workflow = std::fs::read_to_string(dir.join("workflow.star")).expect("workflow");
    assert!(workflow.contains(AFTER_DEF), "{workflow}");
    std::fs::write(
        dir.join("workflow.star"),
        workflow.replace(AFTER_DEF, AFTER_FIXED),
    )
    .expect("edit the workflow");

    let rerun = crucible(
        &dir,
        "rerun-run",
        &["--rerun-of", "parent", "--from", "after"],
    );
    assert!(
        rerun.status.success(),
        "the rerun must reuse the checkpoint\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    let session = events(&dir.join("state/session.jsonl"));
    assert_eq!(result(&session, "first")["reused_from"], "parent-run");
    assert_eq!(result(&session, "own")["reused_from"], "parent-run");
    assert_eq!(result(&session, "after")["status"], "pass");
    assert_eq!(ran(&dir), ["after", "after-good"]);
}

const RESET_WORKFLOW: &str = r#"
first = command(name = "first", run = "echo first > a.txt && printf '{}\n'")
rewrite = command(name = "rewrite", depends_on = ["first"], run = "sh ../rewrite.sh")
workflow(type = "playbook", tasks = [first, rewrite])
"#;

const REWRITE_SCRIPT: &str = r#"set -e
git reset -q --hard HEAD~1
echo rewrite > b.txt
git add -A
git -c user.email=c@l -c user.name=c -c commit.gpgsign=false -c core.hooksPath=/nonexistent commit -qm "task rewrite"
printf '{}\n'
"#;

const REWRITE_DEF: &str = r#"run = "sh ../rewrite.sh")"#;
const REWRITE_FIXED: &str = r#"run = "echo rewrite-good > b.txt && printf '{}\n'")"#;

#[test]
fn a_task_that_resets_away_the_checkpoint_fails_and_the_rerun_reuses_it() {
    let dir = pack_files(
        "reset",
        &[
            ("crucible.toml", MANIFEST),
            ("workflow.star", RESET_WORKFLOW),
            ("rewrite.sh", REWRITE_SCRIPT),
        ],
    );
    let out = crucible(&dir, "parent-run", &[]);
    assert!(
        !out.status.success(),
        "the resetting run must not be valid\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parent = events(&dir.join("state/session.jsonl"));
    assert_eq!(result(&parent, "first")["status"], "pass");
    assert_eq!(result(&parent, "rewrite")["status"], "fail");
    assert!(
        result(&parent, "rewrite")["note"]
            .as_str()
            .is_some_and(|note| note.contains("rewrote the workspace history")),
        "the reset must say why it failed: {}",
        result(&parent, "rewrite")
    );
    let tasks: Vec<String> = serde_json::from_slice(
        &std::fs::read(dir.join("state/git-memory/tasks.json")).expect("git memory"),
    )
    .expect("tasks index");
    assert_eq!(tasks, ["first"]);
    let head = Command::new("git")
        .arg("-C")
        .arg(dir.join("workspace"))
        .args(["log", "-1", "--format=%s"])
        .output()
        .expect("git log");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "task first");

    std::fs::rename(dir.join("state"), dir.join("parent")).expect("keep the parent");
    let workflow = std::fs::read_to_string(dir.join("workflow.star")).expect("workflow");
    assert!(workflow.contains(REWRITE_DEF), "{workflow}");
    std::fs::write(
        dir.join("workflow.star"),
        workflow.replace(REWRITE_DEF, REWRITE_FIXED),
    )
    .expect("edit the workflow");

    let rerun = crucible(
        &dir,
        "rerun-run",
        &["--rerun-of", "parent", "--from", "rewrite"],
    );
    assert!(
        rerun.status.success(),
        "the rerun must reuse the checkpoint\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    let session = events(&dir.join("state/session.jsonl"));
    assert_eq!(result(&session, "first")["reused_from"], "parent-run");
    assert_eq!(result(&session, "rewrite")["status"], "pass");
    let tasks: Vec<String> = serde_json::from_slice(
        &std::fs::read(dir.join("state/git-memory/tasks.json")).expect("rerun memory"),
    )
    .expect("rerun tasks index");
    assert_eq!(tasks, ["first", "rewrite"]);
}

const BLOCK_ROLLBACK_WORKFLOW: &str = r#"
s1 = command(name = "s1", run = "echo s1 > keep.txt && printf '{}\n'")
s2 = command(name = "s2", depends_on = ["s1"], required = False, run = "echo bad > bad.txt && git add -A && git -c user.email=c@l -c user.name=c -c commit.gpgsign=false -c core.hooksPath=/nonexistent commit -qm 'bad commit' && exit 1")
s3 = command(name = "s3", depends_on = ["s2"], join = "settled", run = "test -f keep.txt && test ! -f bad.txt && printf '{}\n'")
blk = block(name = "blk", worktree = True, tasks = [s1, s2, s3])
workflow(type = "playbook", tasks = [blk])
"#;

#[test]
fn a_failing_task_inside_a_block_worktree_discards_its_commits() {
    let dir = pack_files(
        "block-rollback",
        &[
            ("crucible.toml", MANIFEST),
            ("workflow.star", BLOCK_ROLLBACK_WORKFLOW),
        ],
    );
    let out = crucible(&dir, "block-run", &[]);
    assert!(
        out.status.success(),
        "s3 must see s1's file and not s2's committed file\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let session = events(&dir.join("state/session.jsonl"));
    assert_eq!(result(&session, "blk/s1")["status"], "pass");
    assert_eq!(result(&session, "blk/s2")["status"], "fail");
    assert_eq!(result(&session, "blk/s3")["status"], "pass");
}
