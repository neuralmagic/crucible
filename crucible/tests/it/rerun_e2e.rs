use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MANIFEST: &str = r#"
[repo]
path = "."
[workspace]
dir = "workspace"
setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
[agent]
backend = "command"
agent_cmd = "true"
goal = "rerun from a failed task"
[workflow]
type = "playbook"
file = "workflow.star"
"#;

/// once -> produce -> edit -> check -> consume, and a report in the epilogue. Every task appends
/// to a ledger outside the workspace, so a task that ran in both runs shows up twice. `check`
/// fails until it is edited.
const WORKFLOW: &str = r#"
once = command(name = "once", run = "echo once >> ../ran.log && printf '{}\n'")
produce = command(
    name = "produce",
    run = "echo produce >> ../ran.log && echo carried > out.txt && printf '{}\n'",
    depends_on = [once],
    emits_files = ["out.txt"],
)
edit = command(
    name = "edit",
    run = "echo edit >> ../ran.log && echo kept > edited.txt && printf '{}\n'",
    depends_on = [produce],
)
check = command(
    name = "check",
    run = "echo check >> ../ran.log && exit 1",
    depends_on = [edit],
)
consume = command(
    name = "consume",
    run = "echo consume >> ../ran.log && cp inputs/produce/out.txt ../consumed.txt && printf '{}\n'",
    depends_on = [check],
)
report = command(name = "report", run = "echo report >> ../ran.log && printf '{}\n'", stage = "epilogue")
workflow(type = "playbook", tasks = [once, produce, edit, check, consume, report])
"#;

const FIXED_CHECK: &str =
    r#"run = "echo check >> ../ran.log && cat edited.txt > ../seen.log && printf '{}\n'","#;

fn pack(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crucible-rerun-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("crucible.toml"), MANIFEST).unwrap();
    std::fs::write(dir.join("workflow.star"), WORKFLOW).unwrap();
    dir
}

fn run(dir: &Path, name: &str, rerun: &[&str]) -> Output {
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
    args.extend_from_slice(rerun);
    Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(args)
        .current_dir(dir)
        .env("FORGE_STORAGE_ROOT", dir.join("storage"))
        .env("CRUCIBLE_RUN_NAME", name)
        .output()
        .expect("run crucible")
}

fn edit_workflow(dir: &Path, from: &str, to: &str) {
    let path = dir.join("workflow.star");
    let src = std::fs::read_to_string(&path).unwrap();
    assert!(src.contains(from), "{from}");
    std::fs::write(path, src.replace(from, to)).unwrap();
}

/// Set the parent's state aside, as a launcher hands a rerun its parent's evidence.
fn keep_parent(dir: &Path) {
    std::fs::rename(dir.join("state"), dir.join("parent")).unwrap();
}

fn events(dir: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("state/session.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn ran(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("ran.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn describe(out: &Output) -> String {
    format!(
        "status {:?}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

const RERUN_CHECK: &[&str] = &["--rerun-of", "parent", "--from", "check"];

#[test]
fn a_rerun_from_an_edited_task_reuses_upstream_work_and_its_commits() {
    let dir = pack("edited");
    let first = run(&dir, "crucible-run-parent", &[]);
    assert!(!first.status.success(), "{}", describe(&first));
    assert_eq!(ran(&dir), ["once", "produce", "edit", "check", "report"]);
    let parent_memory: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.join("state/git-memory/tasks.json")).unwrap())
            .unwrap();
    assert_eq!(parent_memory, ["produce", "edit"]);

    keep_parent(&dir);
    edit_workflow(
        &dir,
        r#"run = "echo check >> ../ran.log && exit 1","#,
        FIXED_CHECK,
    );
    // A fresh checkout of the same base: the baseline commit differs, its tree does not.
    std::fs::remove_dir_all(dir.join("workspace")).unwrap();

    let rerun = run(&dir, "crucible-run-child", RERUN_CHECK);
    assert!(rerun.status.success(), "{}", describe(&rerun));
    assert_eq!(
        &ran(&dir)[5..],
        ["check", "consume", "report"],
        "upstream tasks are not dispatched again"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("seen.log")).unwrap(),
        "kept\n",
        "the reused edit's commit is in the rerun's workspace"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("consumed.txt")).unwrap(),
        "carried\n",
        "the reused producer's captured file is staged downstream"
    );

    let log = events(&dir);
    let reused: Vec<(&str, &str)> = log
        .iter()
        .filter(|e| e["kind"] == "task_result")
        .filter_map(|e| Some((e["task"].as_str()?, e["reused_from"].as_str()?)))
        .collect();
    assert_eq!(
        reused,
        [
            ("once", "crucible-run-parent"),
            ("produce", "crucible-run-parent"),
            ("edit", "crucible-run-parent"),
        ]
    );
    let admitted = log.iter().find(|e| e["kind"] == "plan_admitted").unwrap();
    assert!(
        admitted["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["definition"]
                .as_str()
                .is_some_and(|d| d.starts_with("sha256:"))),
        "{admitted}"
    );
    let memory: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.join("state/git-memory/tasks.json")).unwrap())
            .unwrap();
    assert_eq!(
        memory,
        ["produce", "edit"],
        "replayed commits are the rerun's own git memory"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rerun_refuses_an_edit_upstream_of_its_selection() {
    let dir = pack("upstream");
    let first = run(&dir, "crucible-run-parent", &[]);
    assert!(!first.status.success(), "{}", describe(&first));
    keep_parent(&dir);
    edit_workflow(&dir, "echo kept > edited.txt", "echo changed > edited.txt");

    let refused = run(&dir, "crucible-run-child", RERUN_CHECK);
    assert!(!refused.status.success(), "{}", describe(&refused));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("edit changed since the parent run"),
        "{}",
        describe(&refused)
    );
    assert_eq!(ran(&dir).len(), 5, "nothing dispatched");

    let from_edit = run(
        &dir,
        "crucible-run-child",
        &["--rerun-of", "parent", "--from", "edit"],
    );
    assert!(
        !from_edit.status.success(),
        "check still fails: {}",
        describe(&from_edit)
    );
    assert_eq!(&ran(&dir)[5..], ["edit", "check", "report"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rerun_needs_a_finished_parent() {
    let dir = pack("unfinished");
    let first = run(&dir, "crucible-run-parent", &[]);
    assert!(!first.status.success(), "{}", describe(&first));
    keep_parent(&dir);
    let log = std::fs::read_to_string(dir.join("parent/session.jsonl")).unwrap();
    let open: Vec<&str> = log
        .lines()
        .filter(|line| !line.contains(r#""kind":"shutdown""#))
        .collect();
    std::fs::write(dir.join("parent/session.jsonl"), open.join("\n")).unwrap();

    let refused = run(&dir, "crucible-run-child", RERUN_CHECK);
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("has not shut down"),
        "{}",
        describe(&refused)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pack whose workspace is only its injected files: editing the script the failing task runs
/// changes the workspace's starting tree, and a rerun on a fresh workspace still starts.
#[test]
fn a_rerun_of_a_repo_less_workspace_starts_from_its_own_injects() {
    let dir = pack("injected");
    std::fs::write(
        dir.join("crucible.toml"),
        r#"
[workspace]
inject = ["check.sh"]
[agent]
backend = "command"
agent_cmd = "true"
goal = "rerun with an edited script"
[workflow]
type = "playbook"
file = "workflow.star"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("workflow.star"),
        r#"
make = command(name = "make", run = "echo make >> ../ran.log && echo built > built.txt && printf '{}\n'")
check = command(name = "check", run = "echo check >> ../ran.log && sh check.sh", depends_on = [make])
workflow(type = "playbook", tasks = [make, check])
"#,
    )
    .unwrap();
    std::fs::write(dir.join("check.sh"), "exit 1\n").unwrap();

    let first = run(&dir, "crucible-run-parent", &[]);
    assert!(!first.status.success(), "{}", describe(&first));
    keep_parent(&dir);
    std::fs::write(
        dir.join("check.sh"),
        "cat built.txt > ../seen.log && printf '{}\\n'\n",
    )
    .unwrap();
    std::fs::remove_dir_all(dir.join("workspace")).unwrap();

    let rerun = run(&dir, "crucible-run-child", &["--rerun-of", "parent"]);
    assert!(rerun.status.success(), "{}", describe(&rerun));
    assert_eq!(
        ran(&dir),
        ["make", "check", "check"],
        "with nothing named, only what failed runs again"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("seen.log")).unwrap(),
        "built\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=c",
            "-c",
            "user.email=c@l",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", describe(&out));
}

/// An origin that serves partial clones: `main`, and a `release` branch holding a file `main`
/// does not.
fn partial_clone_origin(dir: &Path) -> PathBuf {
    let origin = dir.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    std::fs::write(origin.join("a.txt"), "main\n").unwrap();
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-q", "-m", "main"]);
    git(&origin, &["checkout", "-q", "-b", "release"]);
    std::fs::write(origin.join("release.txt"), "only on release\n").unwrap();
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-q", "-m", "release"]);
    git(&origin, &["checkout", "-q", "main"]);
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    git(
        &origin,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    origin
}

/// A blobless clone holds file contents only once something fetches them. A reused task fetched
/// some in the parent, origin has moved on since, and the task that runs again reads them where
/// origin is out of reach, as in a sandbox.
#[test]
fn a_rerun_holds_the_file_contents_its_reused_tasks_fetched() {
    let dir = pack("fetched");
    let origin = partial_clone_origin(&dir);
    std::fs::write(
        dir.join("crucible.toml"),
        format!(
            r#"
[repo]
url = "file://{}"
filter = "blob:none"
[workspace]
dir = "workspace"
[agent]
backend = "command"
agent_cmd = "true"
goal = "rerun a task that reads what an earlier one fetched"
[workflow]
type = "playbook"
file = "workflow.star"
"#,
            origin.display()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("workflow.star"),
        r#"
warm = command(
    name = "warm",
    run = "echo warm >> ../ran.log && git cat-file -p origin/release:release.txt > /dev/null && printf '{}\n'",
)
check = command(name = "check", run = "echo check >> ../ran.log && exit 1", depends_on = [warm])
workflow(type = "playbook", tasks = [warm, check])
"#,
    )
    .unwrap();

    let first = run(&dir, "crucible-run-parent", &[]);
    assert!(!first.status.success(), "{}", describe(&first));
    assert_eq!(ran(&dir), ["warm", "check"]);

    keep_parent(&dir);
    edit_workflow(
        &dir,
        r#"run = "echo check >> ../ran.log && exit 1","#,
        r#"run = "echo check >> ../ran.log && cat a.txt > ../base.log && git -c url./nonexistent/.insteadOf=file:// cat-file -p origin/release:release.txt > ../seen.log && printf '{}\n'","#,
    );
    std::fs::remove_dir_all(dir.join("workspace")).unwrap();
    std::fs::write(origin.join("a.txt"), "moved on\n").unwrap();
    git(&origin, &["commit", "-q", "-a", "-m", "moved on"]);

    let rerun = run(&dir, "crucible-run-child", RERUN_CHECK);
    assert!(rerun.status.success(), "{}", describe(&rerun));
    assert_eq!(&ran(&dir)[2..], ["check"], "warm is not dispatched again");
    assert_eq!(
        std::fs::read_to_string(dir.join("seen.log")).unwrap(),
        "only on release\n",
        "what the reused task fetched is in the rerun's workspace"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("base.log")).unwrap(),
        "main\n",
        "the rerun starts from the parent's commit, not origin's newer one"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rerun_rebuilds_a_worktree_block_even_after_an_earlier_task_dispatches() {
    let dir = pack("worktree-liveness");
    let log = dir.join("ran.log");
    let seen = dir.join("seen.log");
    let flag = dir.join("fail-b");
    std::fs::write(&flag, "1").unwrap();
    let workflow = format!(
        r#"
discover = command(
    name = "discover",
    run = "echo discover >> '{log}' && printf '{{\"targets\":[\"a\",\"b\"]}}\n'",
    emits = ["targets"],
)
side = command(
    name = "side",
    run = "echo side >> '{log}' && printf '{{}}\n'",
    depends_on = [discover],
)
rel = block(
    name = "rel",
    over = discover.targets,
    worktree = True,
    depends_on = [discover],
    tasks = [
        command(
            name = "write",
            run = "echo \"$CRUCIBLE_TASK\" >> '{log}' && printf '%s' \"$CRUCIBLE_TASK\" > mine.txt && printf '{{}}\n'",
        ),
        command(
            name = "check",
            run = "echo \"$CRUCIBLE_TASK\" >> '{log}' && if [ \"$CRUCIBLE_TASK\" = 'rel[b]/check' ] && [ -f '{flag}' ]; then exit 1; fi && cat mine.txt >> '{seen}' && printf '\n' >> '{seen}' && printf '{{}}\n'",
            depends_on = ["write"],
        ),
    ],
)
finish = command(
    name = "finish",
    run = "echo finish >> '{log}' && printf '{{}}\n'",
    depends_on = [side, rel],
)
workflow(type = "playbook", tasks = [discover, side, rel, finish])
"#,
        log = log.display(),
        seen = seen.display(),
        flag = flag.display(),
    );
    std::fs::write(dir.join("workflow.star"), workflow).unwrap();

    let first = run(&dir, "crucible-run-1", &[]);
    assert!(!first.status.success(), "{}", describe(&first));

    keep_parent(&dir);
    std::fs::remove_file(&flag).unwrap();
    std::fs::write(&log, "").unwrap();
    std::fs::write(&seen, "").unwrap();

    let rerun = run(
        &dir,
        "crucible-run-2",
        &[
            "--rerun-of",
            "parent",
            "--from",
            "side",
            "--from",
            "rel[b]/check",
        ],
    );
    assert!(rerun.status.success(), "{}", describe(&rerun));
    assert_eq!(ran(&dir), ["side", "rel[b]/check", "finish"]);
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        "rel[b]/write\n",
        "rebuilt rel[b] worktree must survive side's keep_worktrees call and keep rel[b]/write's commit"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_chained_rerun_rebuilds_a_worktree_instance_that_the_middle_run_skipped() {
    let dir = pack("worktree-chain");
    let log = dir.join("ran.log");
    let seen = dir.join("seen.log");
    let flag = dir.join("fail-b");
    std::fs::write(&flag, "1").unwrap();
    let workflow = format!(
        r#"
discover = command(
    name = "discover",
    run = "echo discover >> '{log}' && printf '{{\"targets\":[\"a\",\"b\"]}}\n'",
    emits = ["targets"],
)
rel = block(
    name = "rel",
    over = discover.targets,
    worktree = True,
    depends_on = [discover],
    tasks = [
        command(
            name = "write",
            run = "echo \"$CRUCIBLE_TASK\" >> '{log}' && printf '%s' \"$CRUCIBLE_TASK\" > mine.txt && printf '{{}}\n'",
        ),
        command(
            name = "check",
            run = "echo \"$CRUCIBLE_TASK\" >> '{log}' && if [ \"$CRUCIBLE_TASK\" = 'rel[b]/check' ] && [ -f '{flag}' ]; then exit 1; fi && cat mine.txt >> '{seen}' && printf '\n' >> '{seen}' && printf '{{}}\n'",
            depends_on = ["write"],
        ),
    ],
)
workflow(type = "playbook", tasks = [discover, rel])
"#,
        log = log.display(),
        seen = seen.display(),
        flag = flag.display(),
    );
    std::fs::write(dir.join("workflow.star"), workflow).unwrap();

    let run1 = run(&dir, "crucible-run-1", &[]);
    assert!(!run1.status.success(), "{}", describe(&run1));
    std::fs::rename(dir.join("state"), dir.join("run1")).unwrap();
    std::fs::remove_file(&flag).unwrap();
    std::fs::write(&log, "").unwrap();
    std::fs::write(&seen, "").unwrap();

    let run2 = run(&dir, "crucible-run-2", &["--rerun-of", "run1"]);
    assert!(run2.status.success(), "{}", describe(&run2));
    assert_eq!(ran(&dir), ["rel[b]/check"]);
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "rel[b]/write\n");

    std::fs::rename(dir.join("state"), dir.join("run2")).unwrap();
    std::fs::write(&log, "").unwrap();
    std::fs::write(&seen, "").unwrap();

    let run3 = run(
        &dir,
        "crucible-run-3",
        &["--rerun-of", "run2", "--from", "rel[a]/check"],
    );
    assert!(run3.status.success(), "{}", describe(&run3));
    assert_eq!(ran(&dir), ["rel[a]/check"]);
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        "rel[a]/write\n",
        "rel[a]'s worktree git memory must be carried from run1 through run2 into run3"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
