//! Starlark libraries, end to end through the binary: a library in a real git repository,
//! vendored into a pack, and loaded from the pack's own tree.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LIBRARY_GATES: &str = r#"
load("lib/names.star", "suffix")

def review(topic):
    return agent(
        name = "review-" + topic + suffix,
        prompt = prompt_file("prompts/review.md"),
        isolated = True,
    )
"#;

const WORKFLOW: &str = r#"
load("@gates//gates.star", "review")

own = agent(name = "own", prompt = prompt_file("prompts/review.md"), isolated = True)
direct = agent(name = "direct", prompt = prompt_file("@gates//prompts/review.md"), isolated = True)
workflow([review("api"), own, direct])
"#;

struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let world = World {
            root: tempfile::tempdir().unwrap(),
        };
        let library = world.library();
        std::fs::create_dir_all(library.join("lib")).unwrap();
        std::fs::create_dir_all(library.join("prompts")).unwrap();
        git(&library, &["init", "--quiet", "--initial-branch", "main"]);
        std::fs::write(library.join("gates.star"), LIBRARY_GATES).unwrap();
        std::fs::write(library.join("lib/names.star"), "suffix = \"-v1\"\n").unwrap();
        std::fs::write(library.join("prompts/review.md"), "Library review one.\n").unwrap();
        world.commit("one");

        let pack = world.pack();
        std::fs::create_dir_all(pack.join("prompts")).unwrap();
        std::fs::write(pack.join("prompts/review.md"), "Pack review.\n").unwrap();
        std::fs::write(pack.join("workflow.star"), WORKFLOW).unwrap();
        std::fs::write(
            pack.join("crucible.toml"),
            format!(
                "[deps.gates]\ngit = \"file://{}\"\nrev = \"main\"\n",
                library.display()
            ),
        )
        .unwrap();
        world
    }

    fn library(&self) -> PathBuf {
        self.root.path().join("library")
    }

    fn pack(&self) -> PathBuf {
        self.root.path().join("pack")
    }

    fn commit(&self, message: &str) {
        git(&self.library(), &["add", "."]);
        git(&self.library(), &["commit", "--quiet", "-m", message]);
    }

    fn crucible(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args(args)
            .current_dir(self.pack())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.crucible(args);
        assert!(
            output.status.success(),
            "crucible {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let output = self.crucible(args);
        assert!(!output.status.success(), "crucible {args:?} succeeded");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn compile(&self) -> Vec<(String, String)> {
        prompts(&self.ok(&COMPILE))
    }

    fn manifest(&self) -> String {
        std::fs::read_to_string(self.pack().join("crucible.toml")).unwrap()
    }

    fn workflow(&self, source: &str) {
        std::fs::write(self.pack().join("workflow.star"), source).unwrap();
    }
}

const COMPILE: [&str; 4] = ["plan", "compile-workflow", "--file", "workflow.star"];

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn prompts(json: &str) -> Vec<(String, String)> {
    let compiled: serde_json::Value = serde_json::from_str(json).unwrap();
    compiled["task"]
        .as_array()
        .unwrap_or_else(|| panic!("no tasks in {json}"))
        .iter()
        .map(|task| {
            (
                task["name"].as_str().unwrap().to_owned(),
                task["prompt"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pair(name: &str, prompt: &str) -> (String, String) {
    (name.to_owned(), prompt.to_owned())
}

const VENDOR: [&str; 2] = ["deps", "vendor"];
const UPDATE: [&str; 3] = ["deps", "vendor", "--update"];

#[test]
fn a_pack_loads_a_vendored_library_and_each_tree_reads_its_own_files() {
    let world = World::new();

    let unpinned = world.fails(&COMPILE);
    assert!(
        unpinned
            .contains("dependency \"gates\" pins no commit and tree; run `crucible deps vendor`"),
        "{unpinned}"
    );

    let vendored = world.ok(&VENDOR);
    assert!(vendored.starts_with("gates "), "{vendored}");
    assert!(vendored.contains(" tree1:"), "{vendored}");
    let manifest = world.manifest();
    assert!(manifest.contains("commit = \""), "{manifest}");
    assert!(manifest.contains("tree = \"tree1:"), "{manifest}");
    assert!(world.pack().join("deps/gates/gates.star").is_file());
    assert!(!world.pack().join("deps/gates/.git").exists());

    std::fs::remove_dir_all(world.library()).unwrap();
    let output = world.crucible(&COMPILE);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("embedded prompt: @gates//prompts/review.md"),
        "{stderr}"
    );
    assert!(
        stderr.contains("embedded prompt: prompts/review.md"),
        "{stderr}"
    );
    assert_eq!(
        world.compile(),
        [
            pair("review-api-v1", "Library review one.\n"),
            pair("own", "Pack review.\n"),
            pair("direct", "Library review one.\n"),
        ]
    );
}

#[test]
fn the_pin_holds_until_it_is_updated() {
    let world = World::new();
    world.ok(&VENDOR);
    let pinned = world.compile();
    let manifest = world.manifest();

    std::fs::write(
        world.library().join("prompts/review.md"),
        "Library review two.\n",
    )
    .unwrap();
    world.commit("two");
    assert_eq!(world.compile(), pinned);
    world.ok(&VENDOR);
    assert_eq!(world.manifest(), manifest);
    assert_eq!(world.compile(), pinned);

    world.ok(&UPDATE);
    assert_ne!(world.manifest(), manifest);
    assert_eq!(
        world.compile()[0],
        pair("review-api-v1", "Library review two.\n")
    );
}

#[test]
fn an_edited_vendored_file_fails_the_compile_until_restored() {
    let world = World::new();
    world.ok(&VENDOR);
    let pinned = world.compile();
    let prompt = world.pack().join("deps/gates/prompts/review.md");
    std::fs::write(&prompt, "Edited in place.\n").unwrap();

    let drifted = world.fails(&COMPILE);
    assert!(drifted.contains("deps/gates/ has tree tree1:"), "{drifted}");
    assert!(
        drifted.contains("run `crucible deps vendor` to restore it"),
        "{drifted}"
    );

    world.ok(&VENDOR);
    assert_eq!(
        std::fs::read_to_string(&prompt).unwrap(),
        "Library review one.\n"
    );
    assert_eq!(world.compile(), pinned);

    std::fs::remove_dir_all(world.pack().join("deps/gates")).unwrap();
    let missing = world.fails(&COMPILE);
    assert!(
        missing.contains("dependency \"gates\" is not vendored at deps/gates/"),
        "{missing}"
    );
}

#[test]
fn a_reference_cannot_leave_its_tree_or_name_an_undeclared_library() {
    let world = World::new();
    std::fs::write(world.pack().join("prompts/pack-only.md"), "Pack only.\n").unwrap();
    std::fs::write(
        world.library().join("reach.star"),
        "stolen = prompt_file(\"prompts/pack-only.md\")\n",
    )
    .unwrap();
    std::fs::write(
        world.library().join("climb.star"),
        "load(\"../workflow.star\", \"own\")\n",
    )
    .unwrap();
    world.commit("probes");
    world.ok(&VENDOR);

    let cases = [
        (
            "load(\"@gates//reach.star\", \"stolen\")\nworkflow([])\n",
            "reading prompt metadata",
            "reach.star:1:",
        ),
        (
            "load(\"@gates//climb.star\", \"own\")\nworkflow([])\n",
            "may not contain `..` or escape the pack",
            "climb.star:1:",
        ),
        (
            "load(\"@gates//../../workflow.star\", \"own\")\nworkflow([])\n",
            "may not contain `..` or escape the pack",
            "workflow.star:1:",
        ),
        (
            "load(\"deps/gates/gates.star\", \"review\")\nworkflow([])\n",
            "reaches into vendored dependency \"gates\"; write @gates//path",
            "workflow.star:1:",
        ),
        (
            "load(\"@other//gates.star\", \"review\")\nworkflow([])\n",
            "names dependency \"other\", which crucible.toml does not declare",
            "workflow.star:1:",
        ),
        (
            "load(\"@Gates//gates.star\", \"review\")\nworkflow([])\n",
            "dependency name \"Gates\" must start with a lowercase letter",
            "workflow.star:1:",
        ),
        (
            "x = prompt_file(\"@crucible//prompts/review.md\")\nworkflow([])\n",
            "dependency name \"crucible\" is reserved",
            "workflow.star:1:",
        ),
        (
            "load(\"@gates\", \"review\")\nworkflow([])\n",
            "must be a non-empty pack-relative path",
            "workflow.star:1:",
        ),
    ];
    for (source, expected, at) in cases {
        world.workflow(source);
        let error = world.fails(&COMPILE);
        assert!(error.contains(expected), "{source}: {error}");
        assert!(error.contains(at), "{source}: {error}");
    }
}

#[test]
fn a_dependency_cannot_take_the_builtin_name() {
    let world = World::new();
    std::fs::write(
        world.pack().join("crucible.toml"),
        format!(
            "[deps.crucible]\ngit = \"file://{}\"\nrev = \"main\"\n",
            world.library().display()
        ),
    )
    .unwrap();
    let error = world.fails(&VENDOR);
    assert!(
        error.contains("dependency name \"crucible\" is reserved"),
        "{error}"
    );
    assert!(!world.pack().join("deps").exists());
}

const RUN_MANIFEST: &str = r#"
[repo]
path = "."
[workspace]
dir = "workspace"
setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
[agent]
backend = "command"
agent_cmd = "true"
goal = "run a library task"
[workflow]
type = "playbook"
file = "workflow.star"
"#;

#[test]
fn a_run_loads_a_vendored_library_with_no_access_to_its_repository() {
    let world = World::new();
    std::fs::write(
        world.library().join("steps.star"),
        "def mark(name):\n    return command(name = name, run = \"echo \" + name + \" >> ../ran.log && printf '{}\\n'\")\n",
    )
    .unwrap();
    world.commit("steps");
    let manifest = world.manifest();
    std::fs::write(
        world.pack().join("crucible.toml"),
        format!("{RUN_MANIFEST}{manifest}"),
    )
    .unwrap();
    world.workflow(
        "load(\"@gates//steps.star\", \"mark\")\nstep = mark(\"from-library\")\nworkflow(type = \"playbook\", tasks = [step], result = step)\n",
    );
    world.ok(&VENDOR);
    std::fs::remove_dir_all(world.library()).unwrap();

    let run = Command::new(env!("CARGO_BIN_EXE_crucible"))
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
        .current_dir(world.pack())
        .env("FORGE_STORAGE_ROOT", world.pack().join("storage"))
        .env("CRUCIBLE_RUN_NAME", "crucible-run-deps")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(world.pack().join("ran.log")).unwrap(),
        "from-library\n"
    );
}

const LIBRARY_CALLS: &str = r#"
load("@crucible//calls", "playbook")

shared = playbook("shared")

def gated(name, target):
    return call(name = name, target = target, params = {"repo": "acme/app"})
"#;

fn write_calls_lock(pack: &Path, aliases: &[&str]) {
    use crucible_contract::calls::{
        CallAlias, CallsLock, LOCK_FILE, LOCK_VERSION, LockedCall, Pin, ProgressGraph,
        TargetInterface,
    };
    let interface = TargetInterface {
        params: serde_json::json!({
            "type": "object",
            "properties": {"repo": {"type": "string"}},
            "required": ["repo"],
        }),
        result: vec![],
        result_files: vec![],
        graph: ProgressGraph::default(),
    };
    let lock = CallsLock {
        version: LOCK_VERSION,
        calls: aliases
            .iter()
            .map(|alias| {
                (
                    CallAlias::parse(alias).unwrap(),
                    LockedCall::new(
                        Pin::Revision {
                            playbook: (*alias).into(),
                            digest: "sha256:aa".into(),
                        },
                        interface.clone(),
                    )
                    .unwrap(),
                )
            })
            .collect(),
    };
    std::fs::write(pack.join(LOCK_FILE), lock.render().unwrap()).unwrap();
}

#[test]
fn a_library_wraps_a_call_whose_target_the_pack_declares() {
    let world = World::new();
    std::fs::write(world.library().join("calls.star"), LIBRARY_CALLS).unwrap();
    world.commit("calls");
    world.ok(&VENDOR);
    write_calls_lock(&world.pack(), &["triage", "shared"]);

    world.workflow(
        "load(\"@crucible//calls\", \"playbook\")\n\
         load(\"@gates//calls.star\", \"gated\")\n\
         triage = playbook(\"triage\")\n\
         workflow(type = \"playbook\", tasks = [gated(\"t\", triage)])\n",
    );
    let compiled: serde_json::Value = serde_json::from_str(&world.ok(&COMPILE)).unwrap();
    let tasks = compiled["task"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{compiled}");
    assert_eq!(tasks[0]["name"], "t", "{compiled}");
    let call = tasks[0].to_string();
    assert!(call.contains("triage"), "{call}");
    assert!(call.contains("acme/app"), "{call}");

    world.workflow(
        "load(\"@gates//calls.star\", \"gated\", \"shared\")\n\
         workflow(type = \"playbook\", tasks = [gated(\"s\", shared)])\n",
    );
    let error = world.fails(&COMPILE);
    assert!(
        error.contains(
            "call \"s\" cannot target \"playbook\": this target is not declared in workflow.star"
        ),
        "{error}"
    );
    assert!(error.contains("deps/gates/calls.star:7:"), "{error}");
}

#[test]
fn an_edition_one_library_cannot_restore_host_env_for_a_modern_pack() {
    for edition in [2, 3] {
        let world = World::new();
        std::fs::write(world.library().join("crucible.toml"), "edition = 1\n").unwrap();
        std::fs::write(
        world.library().join("steps.star"),
        "def mark():\n    return command(\"check-env\", run = \"test -z \\\"$CRUCIBLE_LIBRARY_EDITION_PROBE\\\" && printf '{}\\n'\")\n",
    ).unwrap();
        world.commit("declare library edition");
        std::fs::write(
            world.pack().join("crucible.toml"),
            format!("edition = {edition}\n{RUN_MANIFEST}{}", world.manifest()),
        )
        .unwrap();
        world.workflow(
            "load(\"@gates//steps.star\", \"mark\")\nt = mark()\nworkflow.Playbook([t])\n",
        );
        world.ok(&VENDOR);
        let run = Command::new(env!("CARGO_BIN_EXE_crucible"))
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
            .current_dir(world.pack())
            .env("FORGE_STORAGE_ROOT", world.pack().join("storage"))
            .env("CRUCIBLE_RUN_NAME", "crucible-run-library-edition")
            .env("CRUCIBLE_LIBRARY_EDITION_PROBE", "must-not-reach-the-task")
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}
