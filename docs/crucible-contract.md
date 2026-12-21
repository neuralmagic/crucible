# Crucible implementation contract (frozen interface)

This is the specification of the interface between the engine (`crucible`) and a
pack. The engine implements it, and a pack satisfies it. A minimal example
(`examples/counter/`) tests it end to end without a cluster.

Trust line (frozen evaluation boundary): [ADR-0001](./adr/ADR-0001.md).

> **Contract status: NORMATIVE.** Words like *must* / *exactly one* are binding. The engine
> and every pack conform to this; tests assert it.

---

## 1. The manifest (`crucible.toml`)

The engine reads exactly one manifest per run. Default path `./crucible.toml` (override
`--manifest <path>`). The **manifest directory** = `dirname(manifest)`; it anchors all
config-relative paths below.

```toml
edition = 3                                   # pack contract edition; absent = 1 (§3)

[repo]
# Exactly one of url|path. Optional: omit the whole table for an empty workspace populated by
# [workspace].inject.
url  = "https://github.com/owner/name.git"   # OR
path = "."                                    # local path, relative to manifest dir
ref  = "main"                                 # optional; default: clone default branch
filter = "blob:none"                          # optional: a partial clone, every commit, file contents on demand

[workspace]
dir       = "workspace"                       # checkout dir, relative to manifest dir. default "workspace"
setup_cmd = "git clone ... && git checkout"   # optional; default: engine git clone+checkout of [repo]

# Frozen fixture injection (optional). After setup, the engine copies each `src` (relative to the
# manifest dir) to `dst` (relative to the workspace), then commits the result as the baseline. A
# `frozen` inject (default true) is ALSO re-copied before every plan task, so a task cannot edit
# a frozen script or evaluation harness to game it; set `frozen = false` for a one-time fixture
# that tasks may edit. This is the generic alternative to hand-chaining an install into `setup_cmd`.
#
# A string entry is a frozen copy to the same path. A directory or a glob (`*`, `?`, `[`) expands
# to every regular file under it, sorted; it must stay under the manifest dir and must match
# something. Use the table form to rename, to unfreeze, or to reach outside the manifest dir.
inject = [
  "measure.sh",                                                                    # -> measure.sh, frozen
  "tools/*.py",                                                                    # every script, frozen
  { src = "eval/harness_test.go", dst = "pkg/.../harness_test.go" },
  { src = "fixtures/seed.json", dst = "testdata/seed.json", frozen = false },
]

[agent]
model         = "claude-opus-4-6"             # default engine constant
method_prompt = "method.md"                   # manifest-relative file; template, {{GOAL}}/{{STATUS}}/{{STEER}}
goal          = "raise the score"             # OR goal_file = "goals/x.md" (manifest-relative)
toolbox_dir   = "commands"                    # optional; copied into <workspace>/.claude/skills
backend       = "local"                       # local | openshell | command   (see §4)
sandbox_image = "ghcr.io/<org>/<domain>-sandbox:<tag>"  # openshell backend only
allow_unverified_image = false            # launch on an image the controller's catalog cannot vouch for

[agent.requires]                          # what the sandbox image must provide; the controller refuses a launch otherwise
"toolchain.go" = ">=1.25"

[agent.prefers]                           # ranks compatible images in the controller's picker
"toolchain.go" = ">=1.26"

[agent.resources]                         # openshell backend only: what the sandbox is scheduled with
gpus   = 1                                # nvidia.com/gpu; the deploy profile's [cluster.gpu_sandbox] says where
cpu    = "8"                              # Kubernetes quantities, requested and limited alike
memory = "32Gi"
node_selector = { "nvidia.com/gpu.product" = "NVIDIA-H100-80GB-HBM3" }  # node labels, passed to the pod as written
agent_cmd     = "..."                          # command backend only (§4)
[agent.env]                                   # injected into the agent process (creds, Vertex, etc.)
ANTHROPIC_VERTEX_PROJECT_ID = "my-gcp-project"

[[agent.tool_plugins]]                        # optional; absent = repeat_guard(25), classify, tool_stats
plugin = "repeat_guard"                       # see tool-plugins.md
limit  = 25

[workflow]
file = "workflow.star"                        # playbook source; compiled to [[workflow.task]]
env  = ["KUBECONFIG", "ENDPOINT?"]            # edition 2+: engine env command/evaluate tasks receive (§3); NAME? only when set

[dispatch]                                    # optional. Read by the controller, never by the engine.
target = "cluster-a"                          # the one shared cluster every launch of this pack dispatches to

[buildit]                                     # optional. Read by the controller, never by the engine.
push_repo   = "quay.io/team/app"              # the one repository this pack's runs push builds to
push_secret = "registry"                      # the [[secret]] (kind registry_authfile) that pushes to it

[kueue]                                       # optional. Read by the controller, never by the engine.
pull_secrets = [                              # registry credentials this pack's workloads pull with
  { secret = "registry", registry = "quay.io/team" },
]
```

Rules:
- **Required:** `[agent]`. `[repo]` (url xor path) is optional; omitting it gives an empty
  workspace populated by `[workspace].inject`.
- `[dispatch].target`, if present, is a shared cluster name (`hub` or a clusters-directory
  entry: letters, digits, `.`, `-`, `_`). A personal target cannot be pinned. The controller sends
  every launch of the pack there (draft test-fire, registered launch, schedule, one-shot, watch,
  webhook) and refuses a launch that names a different `dispatch_target`, a caller the cluster
  policy fences off the pinned cluster, a pin the controller cannot reach, and local mode. A
  draft whose pin names a cluster the controller cannot reach carries a `dispatch` diagnostic on
  `crucible.toml`.
- `[buildit]`, if present, names both `push_repo` (`<registry>/<path>`, lowercase, no scheme or
  tag) and `push_secret`, a `[[secret]]` of kind `registry_authfile`. The run's buildit then
  pushes to that repository with the bound authfile, read from the path the binding projects it
  to, instead of the deployment's own push repository. Give the secret a credential that
  reaches that one repository: the push runs in the pod the agent's build steps ran in.
- `[kueue].pull_secrets` entries each name a `[[secret]]` of kind `registry_authfile` and the
  `registry` (a host, or a host/path prefix) whose images pull with it; a registry appears once.
  For the run's lifetime the controller keeps each as an image pull Secret beside crucible-kueue,
  which copies it next to any workload the run submits whose image is on that registry. The copy
  belongs to the workload and is deleted with it, so a Deployment that outlives the run keeps
  pulling. The deployment must take them (`[kueue] run_pull_secrets` in the deploy profile).
- A launch whose scope binds no secret for a name either table uses, or whose cluster has no
  buildit (for `[buildit]`) or no crucible-kueue that takes run pull secrets (for `[kueue]`), is
  refused before anything is created.
- **Edition.** `edition` is 1 when absent; 1, 2, and 3 are the editions this engine runs, and any
  other value fails the parse naming them. An `env` list in `[workflow]` needs edition 2 or later
  and fails the parse of an edition-1 manifest (§3).
- Unknown keys are an error (typo protection), not silently ignored.
- **Frozen loading (`load_frozen`).** When the manifest file lives *inside* the workspace it
  targets (the BYO on-ramp: `crucible init` scaffolds `[repo] path = "."`), the engine parses it
  from the workspace's pristine base commit, not the current working tree (so an in-flight agent
  edit to `crucible.toml` cannot retarget its own manifest mid-run). Before any base commit exists
  (the very first run), it hard-warns and trusts the working tree for that run only; later runs
  freeze to the base commit. A manifest that lives outside the workspace (any out-of-workspace pack)
  is unaffected.
- **Variants.** One manifest can carry per-environment variants as `[variant.<name>]` tables:

  ```toml
  [agent]
  backend = "openshell"

  [variant.offline.agent]
  backend = "command"
  agent_cmd = "./stand-in.sh"
  ```

  `plan run --variant offline`, `check --variant offline` and `deploy render --playbook
  --variant offline` read the variant: each top-level table it names replaces the base table of
  the same name whole (`[variant.offline.agent]` replaces all of `[agent]`; nothing is merged
  below the top level). Without `--variant` the base is read, without any `[variant]` table.
  Every declared variant is validated on every load, and `crucible check` compiles every
  variant's graph, so a broken variant fails whichever one runs. A resume must name the variant
  the run started with.

### 1.1 Authored workflows (`workflow.star`)

A pack may include `workflow.star` beside `crucible.toml`. It is authoring syntax, not a
runtime interpreter: `crucible plan compile-workflow` compiles it to `[[workflow.task]]` manifest
IR before validation. The generated TOML is the runtime authority.

Topology is authorable; authority is not. A workflow declares `type = "playbook"` (or omits
`type`), and an engine or outer orchestrator admits it only when it advertises the matching
workflow capability. It adds `agent.session.persist` only when the selected backend and harness
can honor an opaque continuation.

Ready isolated siblings run concurrently. `evaluate` tasks expect a JSON object on their last
stdout line: `pass = false` vetoes a result, malformed `pass` fails closed, and paired
`threshold`/`direction` fields grade numeric `score`. Without a threshold, omitted `pass` means
success.

`session = "solver"` binds agent tasks to a durable logical conversation. Tasks sharing a session
must be dependency-ordered and cannot be isolated; parallel reviewers should stay fresh or use
distinct sessions. Admission requires `agent.session.persist`. A missing `session` runs a fresh
turn.

Sessions can also be declared first-class with `task.Session(...)` (or `session(...)` in editions
1 and 2) and bound by value:

```python
solver = task.Session(name = "solver", model = "claude-opus-4-6", effort = "high")
draft = task.Agent(name = "draft", prompt = pack.prompt("prompts/draft.md"), session = solver)
refine = task.Agent(name = "refine", prompt = pack.prompt("prompts/refine.md"), session = solver,
                    depends_on = [draft])
```

Declarations are compile-time only; the generated manifest carries the same per-task `session`,
`harness`, `model`, and `effort` fields as before. The rules:

- A declaration's `harness` / `model` / `effort` are defaults that materialize onto every agent
  task bound to it. A bound task may repeat a value but not contradict it: one session is one
  serial conversation under one agent config.
- Duplicate declarations of one name, and declarations never bound to a task, are compile errors.
- While a file declares no sessions, bare strings keep pass-through behavior. Once any session
  declaration exists, every string `session = "x"` must name a declared session (declared before
  use), so a typo cannot silently open a second fresh conversation.

Tasks may also declare their output contract: `emits = ["score", "pass"]` on an agent, command, or
evaluate task names fields the task's JSON output promises to include. Compilation rejects a
thresholded `evaluate` whose declared emits omits `score`; at runtime a passing attempt missing a
declared field becomes a measured failure at the producing task instead of a mystery downstream.
An absent `emits` declares nothing. A dict, `emits = {"score": "number", "tier": ["high", "low"]}`,
also promises each field's type; a wrongly typed field fails the producing task the same way, and
compilation checks the types against `over`, score readers, and output-decided routes. A type may
also be `pack.schema("path")` (`schema_file("path")` in editions 1 and 2), a JSON Schema the value
must satisfy, and `emits_files` takes a dict from path to `pack.schema(...)` or `None`. See
[Work graphs](./work-graphs.md#schema-types).

Compile errors carry `file:line:col` and a did-you-mean suggestion for unknown functions,
kwargs, variables, and session names. A task constructed in `workflow.star` but omitted from the
workflow's task list is a compile error naming the construction site. Delete the assignment or
include the task.

Crucible's private ledger contains only the logical name, an opaque harness cursor, and a
completed-turn count. It never copies that cursor or Claude's native transcript into
`session.jsonl`; the live harness event policy, including streamed thinking events, is unchanged.
Claude Code implements native start/resume for both the local and Vertex/OpenShell paths. Because
OpenShell sandboxes are per-turn-fresh, Crucible saves Claude's native transcript as mode-0600
private engine state and restores it at the exact pinned config path in the next sandbox; that
file is never included in the published run record. The other harnesses have no equivalent
continuation store, so they fail closed for a persistent binding; none silently degrades the
binding to a fresh prompt.

This is Starlark over a constructor-only global surface: assignments, strings, numbers, booleans,
lists, `def`, `if`/`else`, `for`, comprehensions, and calls to the functions below, at the top
level or inside a `def`. `load()` resolves against the pack directory, or a library it vendors.
Task, session, and workflow values are opaque and immutable, so they can be referenced directly in
`depends_on` and `result` without repeating names, and a library cannot mutate one after handing
it back.

Every constructor and its arguments are listed in the [DSL reference](./dsl-reference.md),
generated from the compiler's own tables:

- `task.Agent(...)` (`agent(...)`) creates an agent task. `isolated = True` gives it a disposable
  worktree for concurrent read-only work; leave it false when edits must survive.
  `session = "name"` opts into an engine-managed durable conversation.
- `task.Session(name = ..., harness = ?, model = ?, effort = ?)` (`session(...)`) declares a
  durable conversation with optional agent defaults, bindable as the `session =` value on agent
  tasks.
- `task.Command(...)` (`command(...)`) creates a deterministic shell task in the workspace.
- `task.Evaluate(...)` (`evaluate(...)`) creates a typed measurement command with optional
  threshold grading.
- `task.Block(...)` (`block(...)`) groups a subgraph and supports bounded repetition via
  `loop = task.Loop(...)`.
- `pack.prompt(path)` (`prompt_file(path)`) reads a regular UTF-8 file below the pack directory
  and embeds its contents in the generated manifest. Absolute paths, `..`, symlinks, non-files,
  and oversized inputs are rejected.
- `repair = N` on `task.Agent` and `task.Skill` resumes the task's conversation up to N times (at
  most 3) to fix a passing turn whose output breaks its declared fields or files. See
  [Work graphs](./work-graphs.md#repair).
- `pack.schema(path)` (`schema_file(path)`) reads a JSON Schema (draft 2020-12) below the pack
  directory, under the same path policy, and embeds its content as a field type in `emits` or a
  file's schema in `emits_files`. A file that is not a valid 2020-12 schema, or references a
  remote `$ref`, is rejected.
- `load(path, name, ...)` pulls symbols from another `.star` file under the pack, resolved by the
  same policy as `pack.prompt` and refused for absolute paths, `..`, symlinks, non-files, and
  cycles. Loaded modules run before the root against the same globals and the same compile state:
  their `pack.prompt()` and `pack.schema()` calls resolve against the pack root and charge the
  same byte budget, their session declarations precede every root reference, and a task they
  construct at module level must still appear in the workflow. Re-export is off, so a symbol a
  library loads is not visible through it.
- `@name//path` in `load()`, `pack.prompt()`, or `pack.schema()` names a file in a vendored
  library. `[deps.<name>]` in the manifest gives its `git` URL and the `rev` to follow;
  `crucible deps vendor` writes the library's tree to `deps/<name>/` and pins its `commit` and
  `tree1:` digest in the same table (`--update` resolves `rev` again). Compiling checks each
  vendored directory against its pin and never fetches. A plain path written in a library's
  file resolves against that library, never the pack, and a pack path into `deps/<name>/` is
  refused. The name `crucible` is reserved for `@crucible//`.
- `workflow.Playbook(tasks = ..., result = ...)` is the final expression. A list of tasks is
  accepted anywhere a list of task names is, in `tasks` and in `depends_on` alike, so a list
  never needs wrapping to be passed.

Five kwargs govern how a task runs and what its failure costs. They are independent:

| kwarg | values | what it decides |
| --- | --- | --- |
| `required` | `True` (default), `False` | whether this task's failure invalidates the run. An advisory task's failure blocks only its dependents. |
| `join` | `"all"` (default), `"passed"` | what this task needs of its dependencies. `"all"` needs every one to have passed; `"passed"` runs on whatever survived. |
| `isolated` | `False` (default), `True` | whether the task gets a disposable worktree. This is also what buys concurrency, because non-isolated peers would race on the shared result file. |
| `needs` | `"any"` (default), a capability name | a capability the run must have before this task is dispatched. |
| `stage` | `"iteration"` (default), `"epilogue"` | whether the task is in the main graph, or runs once after it settles. |

Agent tasks receive upstream results in their prompt and write one JSON object to
`PLAN_TASK_RESULT.json`. Required failures invalidate the run; advisory tasks use
`required = False`. `join = "passed"` waits for all dependencies, then receives their non-empty
set of successful results. No passing input blocks the task.

`required = False` and `join = "all"` do not compose: a required task may not depend, through a
path of `"all"`-join edges, on an advisory one. Validation rejects that graph before dispatch,
naming both tasks. Consume advisory work through a `join = "passed"` task, which is exempt along
with everything reachable only through it.

For local review, `crucible plan compile-workflow --file workflow.star` prints stable canonical
JSON. Add `--manifest crucible.toml` to also replace the generated `[workflow]` block. Compilation
applies source-size, loaded-module, task-count, constructed-task, evaluation-tick, heap, call-depth,
and prompt- and schema-size ceilings. The compiler exposes no filesystem API except `pack.prompt`,
`pack.schema`, and `load`, and no process, environment, network, clock, or randomness API.

---

### 1.2 `[outputs]` and `[capabilities]`: declared writes and disclosed reach

`[outputs]` bounds the run's mediated writes (RFC-0001:C-OUTPUTS). The kind vocabulary is closed
and engine-defined; a kind outside it is a manifest error.

```toml
# A declaration carries a per-run count, and a target for a kind that addresses one.
[outputs.image-push]
count = 20
target = { fixed = "quay.io/aipcc" }

# An OPEN target names a scope narrower than the kind's whole address space, and may bind that
# scope to a workflow parameter. The target must then equal that parameter's run value, which is
# how a run fanned out per tracker item confines its writes to the item that parameterized it.
[outputs.tracker-comment]
count = 3
target = { open = { scope = "PROJ-*", param = "issue_key" } }

# A count may bind an int workflow parameter, with a ceiling: the run's count is that
# parameter's value for the run, and `max` is the count before launch.
[outputs.draft-pr]
count = { max = 8, param = "batch_size" }
target = { fixed = "neuralmagic/vllm" }
```

A parameter-bound count must name a parameter the workflow declares, and its value for the run
(what the launch's `--params` or a schedule's params set, else the declared default) must be a
whole number from 0 to `max`; otherwise the run is refused before it starts. `crucible check`
checks the default the same way, prints `count <batch_size, max 8>`, and the exposure JSON carries
`"count": 8, "count_param": "batch_size"`. The broker, `crucible-git`, and the engine's own tally
see the run's number. A dispatch outside a run (`crucible build`) uses `max`.

A scope that admits any target (`"*"`, `"**"`, `""`) is rejected at validation. `gpu-capture`
addresses nothing, so it takes a count and no target; every other kind requires one.

A kind the pack does not declare resolves to the engine default table. Every default carries a
count and none carries an open target, so a pack shipping no `[outputs]` gets the conservative
posture. A default whose target does not resolve refuses every write of that kind.

| kind | default count | default target |
| --- | --- | --- |
| `draft-pr` | 2 | `[publish].pr_repo`, else `$AUTORESEARCH_PR_REPO` |
| `tracker-comment` | 2 | the run's parameterizing item (`$CRUCIBLE_ITEM`) |
| `chat-message` | 8 | the engine's operator channel |
| `image-push` | 100 | `$FORGE_REGISTRY` |
| `deploy` | 100 | `$FORGE_DEPLOY_NAMESPACE/$FORGE_DEPLOY_NAME` |
| `workflow-dispatch` | 20 | the single `[build.*.github].repo`, when unambiguous |
| `gpu-capture` | 100 | addresses nothing |
| `issue` | 1 | none: only a declaration opens an issue |

Bounds are enforced in the broker, at one chokepoint every mutating tool routes through. They are
projected there from the frozen manifest as `BROKER_OUTPUTS` (with `BROKER_OUTPUT_PARAMS` and
`BROKER_SESSION_LOG`), handed to the broker child only, so nothing inside the sandbox can alter
one. The engine writes two kinds itself, not through a broker tool: the draft PRs that
publish-on-keep opens, and the `workflow_dispatch` that a `github-actions` build fires. The
engine mediates these against the same resolved value. A write over a count or outside a scope fails that
write naming the bound, writes an `output_refused` row on the session log, and does not terminate
the run: publishing skips the remaining candidates and the run completes.

`[[capabilities.secret]]` states what a credential authorizes; a name alone does not.

```toml
[[capabilities.secret]]
name    = "JIRA_API_TOKEN"
context = "broker"            # or "agent": whether the value enters the sandbox
system  = "jira"
scope   = "read + comment on PROJ"
```

The rest of the disclosure is read from what the manifest already declares: the resolved egress
allowlist (each entry labelled `builtin` or `manifest`), every `[agent].env` name, every
`[[agent.relay]]` destination, a substituted `[agent.broker].bin`, and whether the pack runs
commands outside the sandbox (workflow `command` and `evaluate` tasks). At run
start, an agent-visible env value or a relay file the disclosure does not cover is refused, naming
the grant and what is missing.

`crucible check` prints the resolved bounds and the disclosure; `crucible plan exposure --manifest
crucible.toml` emits the same as JSON (`{version, outputs, capabilities}`) for the controller to
extract. Both compute it without executing pack content.

---

## 2. Path resolution (portable, never `CARGO_MANIFEST_DIR`)

| Thing | Resolves to |
| --- | --- |
| config: `method_prompt`, `goal_file`, `toolbox_dir` | **manifest-relative** |
| workspace (the checkout) | `manifest_dir / [workspace].dir` |
| runtime state (`session.jsonl`, `admissions.jsonl`, `control.json`) | `--state-dir`, default `manifest_dir/state` |
| `STEER.md` | `--steer`, default `manifest_dir/STEER.md` |
| `ESCALATION.json` (agent's harness-blocker marker, ADR-0001) | `<workspace>/ESCALATION.json`: written by `escalate`, consumed by the engine post-turn |

The binary's own install location is **never** used to resolve anything. A target repo is
self-describing: drop a `crucible.toml` at its root and run `crucible` inside it.

---

## 3. The command protocol

Every command (`setup_cmd`, `command` tasks, and `evaluate` tasks) is a
**string executed via `sh -c "<cmd>"`**, with:

- **cwd** = the workspace (`manifest_dir/[workspace].dir`).
- **PATH inherited**, so a command may be a bare installed tool (`bench`) or a workspace-relative
  script (`./measure.sh`).
- **env**, edition 2+ = `PATH`, `HOME`, `LANG`, `TMPDIR`, the run's identity
  (`CRUCIBLE_RUN_NAME`, `CRUCIBLE_RUN_DISPLAY_NAME`, `CRUCIBLE_UI_BASE_URL`) when the engine has
  it, the task's injected variables (`CRUCIBLE_INPUTS_FILE`, etc.), and what `[workflow].env`
  declares. A declared `NAME` the engine's environment does not set refuses the run; a declared
  `NAME?` is passed when set and left out when not.
- **env**, edition 1 = the engine's env plus the task's injected variables. `crucible check` and
  run start warn about it, and the capability disclosure states it.
- `setup_cmd` gets the engine's env in every edition.

### `setup_cmd` (prepare the workspace): optional
- **The one cwd exception:** runs with **cwd = manifest dir** (the workspace does not exist
  yet, it's what setup creates). Every other command runs with cwd = workspace.
- Default when omitted: engine does `git clone [repo] <workspace> && git checkout [ref]`; with
  no `[repo]`, it creates `<workspace>` empty. Either way the injects land next
  and the engine `git init`s the workspace and commits the result as the baseline when setup
  left no repo behind, so a `setup_cmd` only has to produce the tree, never the commit. A
  `setup_cmd` that commits before returning freezes a baseline without the injects.

---

## 4. Agent transport (`AgentSource`)

The engine renders a prompt (`method_prompt` with `{{GOAL}}`/`{{STATUS}}`/`{{STEER}}` filled) and
hands it with the workspace to an agent that edits the workspace (ADR-0001). Backends, selected by
`[agent].backend`:

- **`local`**: direct `claude --output-format stream-json` with `[agent].env`
  (real Claude/Vertex turn).
- **`openshell`**: sandboxed pod turn driven by the in-Rust OpenShell driver
  (`backend = "openshell"`, `sandbox_image`). `[agent.resources]` sets the sandbox's GPUs, CPU and
  memory, and `node_selector` picks the nodes by label. It takes effect only where sandboxes are
  Kubernetes pods (deploy profile
  `[cluster] sandbox_driver = "kubernetes"`); the controller refuses a launch anywhere else, and
  the engine refuses the table on any other backend. The deployment's `[cluster.gpu_sandbox]`
  (node selector, tolerations, runtime class) is added to every GPU sandbox, and a selector key it
  sets keeps its value over the pack's.
- **`command`**: run `[agent].agent_cmd` via `sh -c` in the workspace. A *deterministic* stand-in
  with no LLM cost. Use it to test a playbook end to end without token cost.

### One vs two execution environments (the only backend fact a pack must know)

**The engine and its `setup_cmd`, `command`, and `evaluate` tasks always run where
`crucible` runs.** Only the *agent turn* is sandboxed under `openshell`. So:

- **`local` / `command`**: one environment. Agent and engine share the host PATH + filesystem;
  the agent edits the workspace in place. Provide one toolbox on PATH. Nothing else.
- **`openshell`**: two environments. (1) the engine/runner-image PATH runs `setup_cmd`, `command`,
  and `evaluate` tasks; (2) a **separate sandbox image** runs the agent's skills. The OpenShell
  driver uploads the workspace into the sandbox and syncs edits back, so anything the agent needs
  to reach the outside (kubeconfig, tokens) must be **relayed via `[[agent.relay]]` or provided in
  `[agent].env`** (the sandbox is network/fs-isolated). A pack therefore ships *two* tool surfaces
  under openshell: host commands on the runner PATH, agent skills baked into `sandbox_image`.

The manifest `[agent]` block (`backend`, `sandbox_image`, `env`, `relay`, `openshell`) *selects and
configures* the backend. A change between `local` and `openshell` is a configuration change.
It needs no code change. The manifest cannot *build* the sandbox image or supply credentials.
The pack must do this for a sandbox. Only the agent runs in the sandbox.

### 4.1 Sandbox egress (`[agent.openshell]`)

The sandbox is deny-by-default. Two lists open it back up, and a flag decides whether they
extend the engine's built-ins or replace them:

```toml
[agent.openshell]
endpoints = ["api.example.com:443:full"]  # host:port:access[:proto[:enforcement]]
binaries  = ["/usr/local/bin/claude"]     # only these may open a socket
inherit_defaults = true                   # default
```

With `inherit_defaults = true` (the default) the lists are appended, de-duplicated, to the
built-ins: the public forges, PyPI, Vertex, Anthropic, and the agent CLIs. Appending can never
*remove* a built-in.

Set `inherit_defaults = false` and the resolved allowlist is exactly what the manifest names,
binaries included. This is the only way to subtract a default, and it is required for two cases:

- **Air-gapped or private-registry runs**, where the public internet is not reachable (or not
  permitted) and the agent must talk to an in-cluster model endpoint and registry instead.
- **Contamination control.** An agent evaluated on an upstream issue can, with the default
  allowlist, read the upstream *fix* for that issue on `github.com`. An evaluation that must
  not be polluted by the open web has to drop that endpoint, and dropping it means opting out.

The broker endpoint is **auto-appended** by the engine when `[agent.broker].enabled` is true
(ADR-0015). The engine first resolves the broker URL (an explicit `[agent.broker].url`
override, or derived from the active compute driver's hostname), then derives the egress
`host:port:full` entry from that URL's authority. When no explicit port is present, the scheme
default applies (`http` = 80, `https` = 443). Both values come from the same resolved URL, so
the allowlist entry and the address that the sandbox contacts are always the same. The engine
appends the broker endpoint for every value of `inherit_defaults`, because the pack enabled
the broker. A pack cannot remove it as it removes a built-in. A configuration without a
broker and with both lists empty is a valid total air-gap: no host resolves, and no binary can
open a socket.

### 4.2 MCP token file (`MCP_TOKENS_FILE`)

An `[mcp]` server authenticates sandboxes against the file `MCP_TOKENS_FILE` names. The engine
replaces it by rename on every grant and revoke; the server re-reads it on every request. One line
per sandbox, fields separated by whitespace:

```text
<token> <sandbox> <workdir>
```

`<token>` is the bearer the sandbox's requests carry, `<sandbox>` the gateway's name for the
sandbox, and `<workdir>` the absolute path its agent runs in (`/sandbox/workspace` for a shared
workspace turn, `/sandbox/task-<sha256>` for an isolated plan task). A two-field `<token> <sandbox>`
line parses with the workdir unknown. A request whose bearer is in no line gets 401.

---

## 5. Session wire format (compatibility)

The NDJSON session log (`state/session.jsonl`) keeps its compatibility event kinds
(`start`/`phase`/`budget`/`summary`/`finished`) and field names unchanged, plus the plan and
lifecycle events below.

A `phase` event's `phase` is one of `starting`/`paused`/`parked`/`distressed`/`escalated`/
`epilogue`/`finished`, matching the control bridge's `status` reply.

A `task_result` event whose `status` is `blocked` carries an additive `blocked` object:
`{ reason, task? }` with `reason` one of `required_task_failed`/`budget_ceiling`/
`wall_clock_ceiling`/`dependency_did_not_pass`/`staging_refused` and `task` naming the required
task whose failure short-circuited the plan (present only for `required_task_failed`). `note`
stays the rendered form of the same reason. `report.json`'s per-task entries carry the same
object.

A `task_result` event whose `status` is `transport` carries an additive `transport` token
(contract 1.4.0): what the last attempt died on, one of `gateway`/`sandbox`/`agent`/`provider`/
`workspace`/`command`/`other`. `note` stays the retry summary with the last attempt's detail.
`report.json`'s per-task entries carry the same token.

A `task_result` event's `status` may be `not_taken` (contract 1.6.0): the task's `when` was not
satisfied, or it joins `all` on a task that settled that way. It was never dispatched, cost
nothing, and is not a failure. A `plan_admitted` task carries an additive `when` string,
`route.question in a|b`, empty when the task is unconditional.

A `plan_admitted` task carries `optional` (contract 1.20.0), the dependencies declared with
`optional(...)`, omitted when there are none. A task joining `all` dispatches past such a
dependency that settled `not_taken`, and its inputs carry no entry for it. An engine older than
1.20.0 ignores `optional` in a compiled graph and settles the task `not_taken` instead.

A `task_result` event carries an additive `links` array (contract 1.12.0), omitted when empty:
the external results the task reported, one object per url with `url`, `provider`
(`github`/`gitlab`/`jira`/`other`), `kind` (`pull_request`/`merge_request`/`branch`/`commit`/
`compare`/`issue`/`page`) and a short `label`. The engine fills it from the output fields the
task declared `link` or `links`, so every url in it is an http(s) url it validated. A reader
renders these rather than reading urls out of `output`.

A `plan_admitted` task carries `definition` (contract 1.17.0), the digest of the compiled task
with its parameters bound and of its dependencies' definitions. A `task_result` event carries
`reused_from` when a rerun reused the row instead of dispatching it, naming the run that settled
it; omitted otherwise. A playbook run delivers its git memory as the `run-commits` artifact: a
gzipped tar of one patch per task commit, `tasks.json` naming each commit's task in order, and
`playbook-run.json`, the record of where the run started.

A `plan_admitted` task carries `keyed` (contract 1.16.0), each `producer.field` a mapped task
narrows to its own item's entry, empty when it declares none. A mapped node's folded output and its
`task_result` fan-out summary count the instances that settled not taken under `not_taken`; a
reader that predates it reads the count as zero. A route may declare `over`, and its instances
settle as `route[K]`, each with the decision for item `K` as its output. A score question's answer
carries `score`, its expected level position in [0, 1], and `asked_as`, `score` or `choice`, the form
the decision API was asked in.

A route question may be a `dynamic_choice` (contract 1.22.0), whose `options_from = {task, field}`
names a dependency field the options are read from at each decision: the list itself, or for a
route with `over` the item's entry in an object keyed by item. Each entry is a label or
`{value, description}`, at most 64, a repeated label keeps its first entry, and fewer than two
fails that decision before it is asked. A model-decided route asks it as a `choice`; a
human-decided route opens its request with the resolved `choice` in `questions`. Its answer
carries `options`, the
`{label, description?}` list it was asked over, whatever the label; no other answer carries it.
A `when` on such a question may carry `any_option = true`, satisfied by any label but
`uncertain`, and a `plan_admitted` task's `when` string spells it `*`, as in
`match.package in *|uncertain`.

A `plan_admitted` task carries `emits_files` (contract 1.14.0): each declared path, as a string,
or `{path, schema}` when the declaration gave a schema. A field typed by a schema carries
`{"schema": "<JSON Schema text>"}` as its `type`. A `task_result` event carries `repairs` (contract 1.14.0), one
`{label, round, of, cost_usd, notes}` per repair turn an agent task took, omitted when there were
none; their cost is already part of `cost_usd`.

A `task_result` event carries an additive `agent` object (contract 1.13.0) on an `agent` task,
omitted on every task that runs no agent: `harness`, `model` and
`effort`, as the executor resolved them for the attempts it made. The task's own knobs have
already been applied over the CLI flags and the manifest's `[agent]` defaults, so a task that
pinned its own model reports that model rather than the run's, and `model` is what the harness
hands the turn, which for a harness carrying a model slot of its own is not always
`[agent].model`. `effort` is empty when nothing pinned one. Every field defaults, so a reader
older than the writer keeps the fields it knows.

A `plan_admitted` task carries an additive `timeout` string (contract 1.8.0), the task's own
per-attempt limit in the `--max-time` syntax (`90s`, `20m`, `2h`), empty when only the run's
wall-clock ceiling bounds it. A task killed at its deadline settles `fail` with a `note` naming
the limit that ended it.

A `plan_admitted` task's `revise` (contract 1.11.0) is a list of task names when the task reviews
a chain, and stays a single name, or empty, otherwise. A reader should accept both.

An orchestrator tells the engine where models are reached through one JSON document in
`CRUCIBLE_INFERENCE` (contract 1.7.0), typed as `crucible_contract::inference::ResolvedInference`:
`{"version":1,"bindings":[{"role","protocol","url"?,"model","key_env"?,"price"?,"limits"?}]}`. `role` is `agent` or
`decision`; `protocol` is `messages`, `chat_completions`, `responses`, `system_one`, or
`decisions` (contract 1.15.0, the OpenAI Decisions API, at `https://api.openai.com/v1/decisions`
when `url` is absent). A `decision` binding speaks `system_one` or `decisions`. `key_env`
names the variable holding the credential and the document never holds the value. An unknown
field or version fails the run before any task. A `decision` binding is what a model-decided
route asks. An `agent` binding is the whole answer for agent turns: its model is the run's model,
its protocol keeps the selected harness when that harness speaks it and otherwise selects the one
that does, its key replaces `[agent.codex]`'s own, and the ambient `ANTHROPIC_API_KEY`,
`ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, and `CRUCIBLE_INFERENCE_WIRE_API` are not consulted.
Each replacement is logged. With no `agent` binding those ambient variables and the manifest
decide, which is how a run from an operator's shell works.

An `agent` binding may carry `price` (contract 1.19.0):
`{"input","output","cache_read","cache_write"}`, each a finite, non-negative USD rate per million
tokens. With a price, every agent turn of the run costs its largest token sample times those
rates, for any model, and whatever cost the harness or OTEL reports is ignored. Without one, a
vendor-billed model (an Anthropic or OpenAI name) costs what the harness reports, or the engine's
table estimate when it reports nothing, and any other model costs nothing whatever the harness
reports. A `price` on a `decision` binding fails the run. An engine older than 1.19.0 refuses a
document that carries a price as an unknown field.

An `agent` binding may carry `limits` (contract 1.25.0):
`{"context_window","max_output_tokens"}`, each a positive whole number of tokens, the second no
larger than the first. The engine gives them to a harness that sets a model's limits in its own
configuration, which today is pi. Without them that harness keeps its defaults. They do not change
what a turn costs. `limits` on a `decision` binding fails the run. An engine older than 1.25.0
refuses a document that carries limits as an unknown field.

An orchestrator that starts a run of a launch series supplies the series' earlier terminal runs
as one JSON document in `CRUCIBLE_HISTORY` (contract 1.9.0), typed as
`crucible_contract::history::SuppliedHistory`: `{"version":1,"records":[record]}`, the most
recent runs by end time, at most 30. A record is exactly
`{"run","started_at","ended_at","outcome","verdict","revision","link","entry":{"task","status",
"output"}}`: the run's identifier, its RFC 3339 start and end, its shutdown `outcome` token or
null where it wrote none, its verdict (`valid`/`invalid`) or null, the pack revision it ran, a
controller-owned link to it, and the history entry it recorded (below). Every field is present,
nullable ones as null. An unknown field or token, a missing field, a version other than 1, more
than 30 records, a repeated or empty `run`, an unparseable time, or an end before its start
fails the run before any task. With no `CRUCIBLE_HISTORY` the run belongs to no series.

The engine orders the records by end time, oldest first, and gives a task declaring
`history = N` the reserved input `history`: `{"records": [...], "dropped": k}`, the last `N`
records exactly as supplied, less whole records from the oldest end until the compact JSON
encoding of that object fits `CRUCIBLE_HISTORY_MAX_BYTES` (default 65536), with `k` the number
removed. A run outside a series gives such a task `{"records": [], "dropped": 0}`. A command or
evaluate task reads it from the inputs file `CRUCIBLE_INPUTS_FILE` names; an agent task reads it in its prompt, inside the
external-input markers, and never in its upstream-results JSON. `crucible check` prints the
bound a playbook's run will apply, and refuses a malformed one.

A `plan_admitted` event carries an additive `history_record`, the task a playbook records for
its series or empty when it names none, and each task an additive `history_depth`, zero when it
reads no history (contract 1.9.0).

A `plan_admitted` task carries an additive `command` (contract 1.24.0): what a `command` or
`evaluate` task runs, as the pack wrote it. It is omitted for other kinds.

Additive event kinds beyond the compat set include:

- **`identity`**: the run's `RunIdentity` (below), emitted once at setup and again on
  `--resume` (the freshly recomputed identity). A mismatch against the original run's identity is
  a hard-warning `note` event, never an abort.
- **`history_entry`**: `{ entry: { task, status, output } }`, emitted once by a playbook run,
  just before `shutdown` (contract 1.9.0). `task` is the playbook's `history_record`, empty when
  it names none. `status` is that task's `task_result` status, and `output` its JSON output cut
  down to the fields it declares in `emits`, null unless it passed. A revise target or reviewer
  records its final result, not a round's. Both are null when the task never settled: the run
  stopped early, or a ceiling left it undispatched. An orchestrator copies this object into the
  `entry` of the record later runs of the series receive.
- **`shutdown`**: `{ outcome, reason }`, emitted **exactly once**, as the **last** line of every
  run (after `finished`/`summary`). `outcome` is one of `finished`/`complete`/`budget`/`stopped`/
  `escalated`/`stalled`/`error`. Session-log consumers key a run's terminal state off this line; a
  dead stream with **no** `shutdown` line means the pod likely died mid-run, not a clean exit.
  `--resume` depends on this invariant: a resumed run classifies the log
  tail (see `recovery` below) and a trailing `shutdown` is the "exited on purpose" signal. In a
  resumed (appended) log, only the **trailing** `shutdown` counts; one followed by more events
  belongs to an earlier process.
- **`agent_session`**: `{ session, action, turn }`, emitted before a persistent agent turn so a
  viewer can draw continuation chains and distinguish `started` from `resumed`. It deliberately
  contains neither the provider cursor nor native transcript content.
- **`recovery`**: `{ class, iter, detail }`, emitted once per `--resume` right after the resume
  note: how the resumed process classified its predecessor's end. `class` is one of
  `clean_exit`/`died_mid_turn`/`died_in_plan_task`/`died_awaiting_approval`; `detail` is a
  human-readable evidence summary. Purely a record: the engine acts on the in-process
  classification, never by re-reading this line.

**`RunIdentity`** (`crucible/src/identity.rs`) is a hash-of-hashes (`v1:<hex>`) over `[repo]`
(`url`/`path`), the workspace's pristine base commit SHA, the frozen manifest text's hash, and a
hash over every `[[workspace.inject]]`'s source content plus destination path. It is computed once
at run setup and does not change within a run.

---

## 5.1 Admission ledger (`state/admissions.jsonl`) and the control-bridge `id`

Every external input into a run (steer, approve, deny, set-budget, pause, resume,
stop, abort) is recorded in a second NDJSON file, `state/admissions.jsonl`, before it takes
effect. Same envelope shape as the session log (`{"v":1,"kind":…}`, blank/torn lines skipped),
two kinds:

- **`admitted`**: `{ key, seq, ts, input, …payload }`. `input` is the command token, and the
  payload fields are at the same level.
- **`settled`**: `{ key, outcome, ts, note }` with `outcome` one of `applied`/`superseded`/
  `rejected`.

Contract, per idempotency key: exactly one `admitted`, then at most one `settled`, and the
**first** terminal outcome wins. A key with no `settled` line is an input the run still owes;
`--resume` re-arms exactly those (an un-delivered steer, the live budget cap, the pause level)
and closes out the ones a resume overrides (stop/abort become `superseded`, as do approvals that
died before their grant was recorded).

**Precedence:** `admissions.jsonl` is authoritative for what an operator asked for; the session
log is authoritative for what the run was waiting on.

Control-bridge commands gain an optional **`id`** (string, non-empty, ≤256 bytes) on every
mutating object-form command:

```json
{"cmd":"steer","text":"…","id":"pr-comment:owner/repo#7:12345"}
```

Redelivering the same `id` with the same payload converges on the original admission
(`{"ok":true,"cmd":"steer","key":"…","dup":true}`, plus `"outcome"` when it already settled)
rather than acting twice; the same `id` with a *different* payload is refused
(`{"ok":false,…,"error":"idempotency conflict: …"}`) and nothing is written. Omitting `id` is
the original behavior: the server generates a key and every delivery is a fresh input, so
old clients and old servers interoperate unchanged. A `stop`/`abort` whose record cannot be
written still stops the run and says so with `"unrecorded":true`; every other command fails
closed (no effect) if its admission can't be recorded.

Two consequences worth knowing: the bridge does not write `STEER.md` (a `steer` command goes
straight into the ledger, and the engine reads both the ledger and whatever the file channel
accumulated), and "applied" for a steer means *delivered into a turn's prompt*, not heeded.

---

## 6. What a pack author writes (the whole surface)

1. a `crucible.toml`,
2. a `workflow.star` task graph,
3. any scripts, prompts, or frozen injects the tasks run,
4. agent credentials in `[agent].env` (when using an LLM backend).

Everything else (task scheduling, budget ceilings, git commits, reporters, steer/stop/resume,
session log, escalation) is the engine's. The litmus example (`examples/counter/`) exercises a
looping playbook on the `command` backend with no Rust and no model cost.

---

## 7. CLI surface (non-normative pointer)

The manifest/protocol above is the contract; these subcommands are mechanical consumers of it,
noted here tersely so this doc stays the map of what's authoritative:

- **`crucible init [--dir <path>]`**: scaffolds an edition 3 `crucible.toml` (`[repo] path = "."`,
  `[agent]`, `[workflow] file = "workflow.star"`) and a starter `workflow.star` with one agent
  task and one evaluate task. Refuses to overwrite existing files.
- **`crucible check --manifest <path>`**: validates a manifest with no agent turn (parses it,
  unknown keys are a parse error, resolves referenced files, and compiles the workflow for the
  base manifest and every variant). Exit nonzero with findings on failure; warnings never fail it.
- **`crucible ps [--namespace <ns>] [--json]`**: lists run pods across the cluster, selecting on
  the `app.kubernetes.io/managed-by=crucible` label every rendered pod carries. `ITER` ships
  as `-` (reserved, see `crucible/src/cli/ps.rs`'s module doc).
- **`crucible deploy render|apply --manifest <path> --profile <path> [--max-cost USD] [--no-pin]
  [--pack [--pack-configmap-name <name>]] [--clusters <path>] [--playbook --max-time <dur>
  [--param NAME=VALUE]…]`**: renders (or renders-then-applies) the runner pod + a cross-namespace
  RoleBinding from the manifest + a deploy profile, image tags resolved to `@sha256:…` digests.
  `--playbook` runs `crucible plan run` over the manifest's `[workflow]` under the given ceilings
  and parameters. It requires a positive `--max-cost` and `--max-time`, and needs neither a
  `[deploy]` block nor `[agent].sandbox_image`. `--pack` controls delivery, `--playbook`
  controls the command, and a controller-dispatched playbook passes both.
- **`crucible watch-pr --pr <url> [--pr <url> ...] (--control-addr <host:port> | --reseed <path>)
  [--once] [--poll-secs N] [--bot-user <login>] [--allow-user <login> ...]`**: watches one or
  more draft PRs' review comments and either steers a live run over its control bridge or appends
  to a reseed file the next run's first turn reads. `--once` fetches and exits instead of polling.
