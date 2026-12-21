# Your first playbook

A playbook is a graph that runs once. This page builds a playbook from an empty directory.
An agent writes a haiku, and a command counts its lines. If the count is wrong, the command
sends the draft back for a second round. The first run uses a stand-in for the agent and
costs nothing. The second run uses a real agent.

You need a `crucible` binary on `PATH` ([installation](https://github.com/neuralmagic/crucible#installation)).

## The pack

A pack is a directory that holds all the files a run needs:

```text
haiku/
├── crucible.toml    the manifest: the agent, the workspace, which graph to run
├── workflow.star    the graph
├── count.sh         the reviewer
└── stand-in.sh      a fake agent, for runs without a model
```

<ol class="cru-steps">
<li>

**The manifest.** `crucible.toml` sets the backend for agent turns and the initial content
of the workspace. Without `[repo]`, the workspace starts empty and holds only the files that
`inject` lists.

```toml
edition = 3

[workspace]
inject = ["count.sh", "stand-in.sh"]

[agent]
backend = "command"
agent_cmd = "./stand-in.sh"
goal = "Write a haiku about molten metal."

[workflow]
type = "playbook"
file = "workflow.star"
```

`backend = "command"` runs `agent_cmd` instead of a model. The rest of the pack sees no
difference, so you can test the pack in CI. Edition 3 uses namespaced constructors
and requires host variables read by command tasks to be declared in `[workflow].env`.

</li>
<li>

**The graph.** `workflow.star` declares the tasks and the edges between them.

```python
poem = task.Agent(
    name = "poem",
    prompt = "Write a haiku about molten metal to HAIKU.md. Report its line count as `lines`.",
    emits = ["lines"],
    emits_files = ["HAIKU.md"],
)

check = task.Command(
    name = "check",
    run = "./count.sh",
    depends_on = [poem],
    revise = task.SendBack(poem, rounds = 2),
)

workflow.Playbook(tasks = [poem, check])
```

`emits` declares the output fields. A passing `poem` must return a `lines` field. If the
field is missing, `poem` fails, so the error appears at its source and not in a later task.
`emits_files` names the file that the engine stages for `check`. `revise = task.SendBack(poem, rounds = 2)` makes
`check` a reviewer. If `check` fails, `poem` runs again with the verdict. There are at most
two rounds.

</li>
<li>

**The scripts.** A command task passes if it exits with status zero. Its last stdout line is
its JSON output. This is the reviewer:

```sh
#!/bin/sh
n=$(grep -c . HAIKU.md)
printf '{"lines": %s}\n' "$n"
[ "$n" -eq 3 ]
```

The stand-in writes four lines in the first round. When its prompt contains the reviewer's
verdict under `revision`, it writes three lines:

```sh
#!/bin/sh
case "$CRUCIBLE_PROMPT" in
*'"revision"'*) printf 'molten in the dark\nthe crucible holds its breath\npour, and it is steel\n' > HAIKU.md ;;
*) printf 'molten in the dark\nthe crucible holds its breath\nand then some more\npour, and it is steel\n' > HAIKU.md ;;
esac
echo "{\"lines\": $(grep -c . HAIKU.md)}" > PLAN_TASK_RESULT.json
```

An agent turn reports its result in `PLAN_TASK_RESULT.json` in the workspace root. The
engine adds this instruction to every agent prompt. Name the `emits` fields in the prompt, as
`poem` does with `lines`.

</li>
</ol>

## Run it

```sh
chmod +x count.sh stand-in.sh
crucible check --manifest crucible.toml
crucible plan run --manifest crucible.toml --max-cost 1 --max-time 5m
```

```text
  poem                 pass       attempts=1 cost=$0.0000 elapsed=0.1s  out={"lines":3}
  check                pass       attempts=1 cost=$0.0000 elapsed=0.1s  out={"lines":3}
plan v1: completed — spent $0.0000 of $1
verdict: valid
```

`--max-cost` and `--max-time` are required. A pack cannot set its own limits. The person or
system that launches the pack sets them. Once spend reaches `--max-cost`, no further agent task,
model-decided route, or fan-out lane starts. At most eight lanes of one fan-out run at once, so
the overrun is at most what the lanes already running go on to spend. Commands still run after
the cost ceiling, so the run reports the work it paid for. `--max-time` stops everything.

`crucible check` validates the manifest, resolves every file that it references, and lists the
egress and credentials that the pack would get. It does not run a task.

The verdict is `valid` because every required task passed. Use the verdict in scripts.
`plan run` exits with status 3 for any other verdict, and with status 1 if it cannot run the
plan.

## What the run left behind

The run writes two directories next to the manifest. `workspace/` is a Git repository, and
each passing task makes a commit:

```text
$ git -C workspace log --format=%s
task poem
task poem
autoresearch: baseline workspace
```

There are two `task poem` commits. The first draft passed as a task because it wrote its
result. The review failed it, and the second round replaced it. `plan run` prints the final
state of each task. `state/session.jsonl` records every round:

```text
$ jq -r 'select(.task != null and .status != null) | "\(.task) \(.status)"' state/session.jsonl
poem[round-1] pass
check[round-1] fail
poem[round-2] pass
check[round-2] pass
poem pass
check pass
```

## Report a pull request or a pushed branch

If a task makes something outside the run, declare the field that holds its URL as `link`.
Declare a list of URLs as `links`:

```python
deliver = task.Skill(
    name = "deliver",
    skill = "open-pr",
    depends_on = [check],
    emits = {"pushed": "links", "pr": "link"},
)
```

```json
{"pushed": ["https://github.com/neuralmagic/crucible/tree/haiku"], "pr": "https://github.com/neuralmagic/crucible/pull/123"}
```

Only http and https URLs are valid. Any other value fails the task. The engine reads the
host and path of each URL to name it (`github`, a pull request, `#123`). The run and task
views show a provider mark that links to the URL.

## If the run is interrupted

`plan run --resume` continues the run in `state/`:

```sh
crucible plan run --manifest crucible.toml --max-cost 1 --max-time 5m --resume
```

A task that the session log already settled does not run again. This includes single items
of a fan-out and single rounds of a revise loop. The workspace goes back to the commit where
the run started. A later task sees the files that earlier tasks declared in `emits_files`,
not other files they left in the tree. Spend and elapsed time from before the interruption
count against the limits. Elapsed time includes the time when the run was down. A resume
fails if the pack, a parameter, or `--max-cost` is different from the start of the run. If
the run already shut down, a resume only exits with its verdict again.

A pod that the control plane dispatches resumes automatically. If the engine stops, the
container restarts and resumes, up to three times. A pod that you render by hand does the
same if its profile sets `[cluster] state_pvc`.

## Clean up when the run fails

Put the graph in a block and the cleanup in its `ensure` list. An `ensure` task runs after the
body, whether the body passed or failed, and reads how it settled under `outcome`:

```python
up = task.Command(name = "up", run = "./up.sh")
work = task.Agent(name = "work", prompt = "Do the work.", depends_on = [up])
down = task.Command(name = "down", run = "./down.sh")

workflow.Playbook(tasks = [
    task.Block(name = "main", tasks = [up, work], ensure = [down]),
])
```

`down` cannot spend, so it still runs for a short grace after `--max-time` runs out.
`stage = "epilogue"` still works, but the compiler warns on it in a playbook and names
`ensure` as the replacement.

### Export fields from a block

A block can publish typed fields from several body tasks. Each field keeps its declared type;
consumers depend on the block and cannot reach its private tasks.

```python
measure = task.Command(name = "measure", run = "./measure.sh", emits = {"score": "number"})
check = task.Command(name = "check", run = "./check.sh", emits = {"ready": "boolean"})
bundle = task.Block(
    name = "bundle",
    tasks = [measure, check],
    exports = {"score": measure.score, "ready": check.ready},
)
ship = task.Command(name = "ship", run = "./ship.sh", when = bundle.ready)
workflow.Playbook(tasks = [bundle, ship])
```

Choose `exports` or `result`. Export sources must be unmapped tasks directly in the body and
must declare the referenced field's type. A missing field or a source that did not pass fails
the block. To forward files, use `result`.

`crucible plan explain --file PLAN.json` reads a saved execution plan and shows resolved
dependency paths, inherited inputs, capability requirements, and enclosing loop bounds.

Agents can also [author workflow JSON directly](workflow-json.md), validate it with
`crucible plan validate --file workflow.json --json`, inspect it with `show` or `explain`,
and import it into a manifest with `compile-workflow --file workflow.json --manifest crucible.toml`.

The task view preserves execution paths such as `trials[small]/search[round-2]/score`.
Select an execution to inspect its graph, task output, logs, and captured files together.
The execution comparison lists status, elapsed time, spend, and output fields. Loop stop
reasons distinguish the condition becoming false from round, duration, and run ceilings.
A nested task's rerun action previews a rerun of its enclosing root block and affected
downstream tasks.

## Rerun from a task

If a late task fails, fix it and rerun from that task. You do not have to run the whole
graph again. Move the state of the finished run to a different directory, and give that
directory to `--rerun-of`:

```sh
mv state parent
crucible plan run --manifest crucible.toml --max-cost 1 --max-time 5m \
  --rerun-of parent --from check
```

`check` and all tasks downstream of it run again. Each task that did not pass in the parent
run also runs again. The rerun reuses all other tasks. Their output and declared files go to
their dependents as before, and the rerun replays their commits onto the commit where the
parent started. The session log marks each reused row with `reused_from`, which names the run
that settled it. The spend of reused rows does not count against the new limits.

The same rule reaches inside a block. `--from search[b]/grade` resumes one instance of a
mapped block at `grade`, reusing what that instance settled passing before it and skipping an
instance that passed throughout; `--from search/grade` resumes every instance the parent
opened at that task; `--from search` reruns the block whole. A rerun that re-enters a
`worktree = True` block rebuilds the instance's clone from what its tasks committed, which
the parent keeps as part of its git memory, and refuses when the parent kept none.

You can edit the tasks that you rerun. If you edit a task that the rerun would reuse, the
rerun fails and names the task. This prevents a stale result from being reused. Add the task
to `--from` to run it again. A command or evaluate task that declares the parameters it reads
(`params = ["validation"]`) receives only those parameters at run time and its definition
covers only those, so a rerun launched with a different value of a parameter it does not read
still reuses it; `params = []` declares that it reads none, and a task that declares nothing
at all receives every parameter and covers every parameter. This check compares only what
the graph declares. It does not
compare the scripts in the pack. If you edit only `check.sh`, no task runs again because of
that edit.

In the control plane, the page of a finished launch has a **Rerun** button. It shows which
tasks the rerun reuses and the expected cost. From the CLI, launch the draft or playbook
again and name the run to rerun:

```sh
crux draft-launch haiku --max-cost 1 --max-time 5m --rerun-of <run id> --from check
```

A draft rerun runs the newest save. A pod rerun gets the parent's evidence from the
controller at `[cluster].ingest_url`. The profile of a pod executor must set this value.

## Put a real agent on it

Remove `agent_cmd` and select a backend:

```toml
[agent]
backend = "local"
harness = "claude"
goal = "Write a haiku about molten metal."
```

| Backend | Where the turn runs |
| --- | --- |
| `command` | `agent_cmd`, no model. For tests. |
| `local` | The harness CLI on this machine, under your login. |
| `openshell` | An OpenShell sandbox from `sandbox_image`, with deny-by-default egress. |

The harness is `claude`, `codex`, `opencode`, or `pi`. The `--harness` and
`--model` options of `plan run` override the manifest for one run. A task can set its own
values with `task.Agent(..., harness = "codex", model = "...")`. A real run costs money.
`--max-cost` limits that cost.

With `openshell`, a task can run in its own sandbox. Declare the sandbox in the manifest
and name it on the task:

```toml
[agent.sandbox.go]
image = "ghcr.io/acme/sandbox-go@sha256:..."
secrets = []                                  # [[secret]] names with an env projection
relays = []                                   # [[agent.relay]] destinations
broker = false                                # reach the [agent.broker]
mcp = []                                      # [mcp] servers this sandbox reaches
endpoints = ["proxy.golang.org:443:read-only"]
```

```python
analyze = task.Agent(name = "analyze", prompt = "...", sandbox = "go")
```

The turn starts from that image. It adds those endpoints to the endpoints of
`[agent.openshell]`. From the secrets, relay files, and `[mcp]` servers that the pack
declares, the turn gets only the ones that the sandbox lists. The turn can reach the broker
only if `broker = true`. Every turn still gets the model credentials of the deployment. A
task without `sandbox` runs in `sandbox_image` and gets every declared secret and relay.
Tasks that share a session must use the same sandbox.

A sandbox limits what the engine provisions for a task. It does not limit what a task reads
from upstream tasks. If a task had a secret, its output, files, and workspace changes still
go to the tasks after it. The capability disclosure lists each sandbox. At launch, the
controller checks each sandbox image against the catalog.

`command` and `evaluate` tasks run in the loop pod, not in a sandbox. `servers` in `[workflow]`
names the run's MCP servers they reach, for example `servers = ["kueue"]`. Each task then gets
`CRUCIBLE_TASK_SERVERS`, a JSON list of `name`, `url` and `token_file`. The token is the run's
own, minted by the controller for that task and server, and the engine rewrites the file before
it expires. The server checks each call as it checks an agent's. Only servers that run outside
the loop pod can be named. Agent turns never get this variable. The capability disclosure lists
the grant as `task-servers`.

A Python task calls crucible-kueue with the `crucible_kueue` package. `AsyncClient` is for
asyncio; `Client` has the same methods and blocks.

```python
import asyncio
from crucible_kueue import AsyncClient

async def main():
    kueue = AsyncClient()
    log = await kueue.run("gpu", job, grep="RESULT ", results="/results")
    files = await kueue.results("Job", job["metadata"]["name"], "out")
    async with kueue.serving("gpu", deployment, 8000) as url:
        ...  # reach the workload at url, from this task or from another Job

asyncio.run(main())
```

`run` submits a Job, waits for it to finish and answers its log; it raises when the Job fails.
With `results` naming a directory in the Job's containers, `results` then writes the files the
Job left there into a directory of the task's workspace and answers their paths, whether the Job
passed or failed. Declare them in the task's `emits_files` to make them its output; a run's
declared files total at most 256 MiB, and a capture past that fails, so declare only what later
tasks need and leave the rest on the server. The server
keeps them until the Job is deleted, so fetch them before `workload_delete` or the Job's
`finished_retention_seconds`. Every file comes back whole; a pod whose files total more than
the server takes (`whoami`'s `results_max_bytes`) is refused as a whole, and `results` raises.
`serving` submits a Job, Deployment, StatefulSet or LeaderWorkerSet with that port exposed, waits
until it is ready, and deletes it and its Service on the way out. `follow_logs` yields a
workload's log lines as they are written. Under them are the server's own tools as methods
(`submit`, `wait`, `workload_status`, `workload_logs`, `workload_results`, `workload_delete` and the rest), for
anything the two do not cover. Cancelling a wait leaves the workload running.

## MCP servers

With `openshell`, a pack can start MCP servers on the loop pod. Use them for tools that need
credentials that the sandbox must not have:

```toml
[mcp.buildit]
bin = "/usr/local/bin/buildit"
args = ["mcp"]
env = { BUILDIT_NAMESPACE = "builds" }        # set on the server
inherit = ["KUBERNETES_SERVICE_HOST", "KUBERNETES_SERVICE_PORT"]  # copied from the loop pod
tools = ["build", "run", "logs"]              # passed as MCP_TOOLS
log = "warn"                                  # its stderr lines crucible passes on (default)

[agent]
mcp = ["buildit"]                             # turns without a named sandbox
```

A turn can reach only the servers that its scope names. The scope is `[agent].mcp`, or the
`mcp` list of the named sandbox that the turn runs in. The default is no servers. The harness
configuration of the turn lists only those servers.

Each server runs as a separate process on a separate port. Ports start at 8850 and follow key
order. A server gets only these environment variables: `PATH`, `HOME`, `NO_COLOR=1`, its `env`
and `inherit` names, `MCP_NAME`, `MCP_BIND`, `MCP_TOKENS_FILE`, and `MCP_TOOLS`.

The engine copies a server's stderr into its own log at the `log` level: `tracing` lines at that
level or more severe, plus every line that is not a `tracing` line, such as a panic. The levels
are `off`, `error`, `warn` (the default), `info`, `debug`, and `trace`. A server that fails to
start reports its last 50 stderr lines whatever the level. Every turn gets a new token
for each server. The engine writes the token to `MCP_TOKENS_FILE` with the sandbox and workdir
of the turn ([format](crucible-contract.md#42-mcp-token-file-mcp_tokens_file)). The engine
revokes the token when it deletes the sandbox. The server identifies the caller from the token
alone.

## Parameters

A pack that takes input declares a `params` block as the first statement of `workflow.star`:

```python
params = {
    "topic": {"type": "string", "default": "molten metal", "doc": "what the haiku is about"},
}

poem = task.Agent(
    name = "poem",
    prompt = "Write a haiku about " + pack.param("topic") + " to HAIKU.md. Report its line count as `lines`.",
    emits = ["lines"],
    emits_files = ["HAIKU.md"],
)
```

```sh
crucible plan params --file workflow.star           # the JSON Schema, without running anything
crucible plan run --manifest crucible.toml --param topic=slag --max-cost 1 --max-time 5m
```

A string parameter that sets `"multiline": True` takes its value in a text area on the control
plane's launch, schedule and ask forms. The value is still one string.

A `list<string>` parameter with `choices` takes any subset of them, shown as one checkbox per
choice on those forms. An entry outside the choices, or one picked twice, is refused:

```python
params = {
    "workloads": {"type": "list<string>", "default": ["chat", "agentic"], "choices": ["chat", "agentic"]},
}
```

A string parameter can take its choices from a task's output instead of a written list:

```python
params = {
    "release": {"type": "string", "required": True,
                "choices_from": {"task": "release_options", "field": "releases"}},
}
```

The task must be in the same workflow, unmapped, and promise the field in `emits` as a list.
The control plane offers the list from the latest passing run of that task, and refuses a
launch value outside it. Add `"allow_other": True` to accept other values too. Before the task
has passed once, the field takes any value.

Add `"keyed_by": "release"` to make the field an object of lists, one per value of the
`release` parameter, so the form offers the list for the release entered. A parameter can also
show a value greyed out in its empty input, the one the pack would choose itself:

```python
"target_branch": {"type": "string", "default": "",
                  "placeholder_from": {"task": "release_options", "field": "branches",
                                       "keyed_by": "target_release"}},
```

The field is an object from each release to one string. It is only shown, never submitted.

A bool can ask the launcher to confirm a value the task has a warning for:

```python
"accept_tentative_release": {"type": "bool", "default": False,
                             "confirm_from": {"task": "release_options", "field": "tentative",
                                              "keyed_by": "target_release"}},
```

The field is an object from each release to a message, such as `The vLLM version for 3.7 Fast-2
is marked "0.33.0?" in the release component sheet, so it may still change. Launch anyway?`.
An empty or missing message means nothing to confirm. The form shows the checkbox, with the
message beside it, only for a release that has one, and the control plane refuses that launch
until it is checked. Before the task has passed once, the checkbox is shown with its `doc` and is
optional. The pack should still check at run time, since the sheet can change after the last
refresh.

The launch form offers the list as a select and says how old it is. With `allow_other`, the
select ends in "Other…", which opens a text input.

The task and everything it depends on must not depend on parameters, so they can run alone.
The compiler checks this when the pack is compiled for authoring, registered, or refreshed, not
at each launch, and names the task that does. It checks by compiling the source with
placeholder values that satisfy each declaration (a choice, a number in range, a default where
there is a pattern), so the source must also compile under those. Launch with `choices.refresh=true` and
nothing else to run just those tasks and refresh the list. The launch form's "Refresh options"
button does this; from the command line:

```sh
crucible plan run --manifest crucible.toml --param choices.refresh=true --max-cost 1 --max-time 10m
```

An optional parameter that sets `"enabled_by": "<bool param>"` is only taken while that boolean
is true. The forms grey it out until then, and a launch that supplies it with the boolean false is
refused before anything compiles:

```python
params = {
    "override_branch": {"type": "bool", "default": False, "doc": "replace the branch picked from the release"},
    "target_branch": {"type": "string", "default": "", "enabled_by": "override_branch"},
}
```

`"disabled_by": "<bool param>"` is the inverse: the parameter is only taken while that boolean is
false, so a default-on switch can hide a manual pick:

```python
params = {
    "auto_release": {"type": "bool", "default": True, "doc": "pick the release from the PR's milestone"},
    "target_release": {"type": "string", "default": "", "disabled_by": "auto_release"},
}
```

A gate may also be a string parameter and one of its `choices`, written as a one-entry table:
`"enabled_by": {"change_type": "bugfix"}` takes the parameter only while `change_type` is
`"bugfix"`, and `disabled_by` takes it only while it is anything else. The value must be one of
the string parameter's own `choices`; a `choices_from` parameter cannot gate, because its values
are not known when the pack compiles.

A gate may itself be gated. A parameter is in effect when it has no gate, or when its gate is in
effect and admits it. A gate that is not in effect counts as not holding: it excludes what it
enables and admits what it disables. Here a feature has no release fan-out, so
`auto_select_releases` greys out and `target_release` opens:

```python
params = {
    "change_type": {"type": "string", "default": "bugfix", "choices": ["bugfix", "feature"]},
    "auto_select_releases": {"type": "bool", "default": True, "enabled_by": {"change_type": "bugfix"}},
    "target_release": {"type": "string", "default": "", "disabled_by": "auto_select_releases"},
}
```

A parameter that is not in effect binds nothing, not even its default: `param()` refuses it, and
the `params` entry of the inputs JSON leaves it out, so read it only where its gate admits it.
Supplying it is refused before anything compiles, with the setting that would admit it:

```text
parameter "target_release" was supplied while "auto_select_releases" is true; set auto_select_releases to false to use it
```

Several parameters may name the same gate, a parameter sets at most one of `enabled_by` and
`disabled_by`, a required parameter cannot be gated, and gates that gate each other in a cycle
are refused.

Parameters go into prompts and skill arguments. They do not go into a command line. If you
put a parameter into `run`, the compiler rejects the pack:

```text
argument "run" carries a value supplied from outside the pack. A prompt marks such a span so
an agent can tell it from an instruction; nothing else can, so do not build it into "run". A
command or evaluate task reads it as data from the "params" entry of the inputs JSON in $CRUCIBLE_INPUTS_FILE.
```

A command or evaluate task reads each declared parameter from the `params` entry of the
inputs JSON. `CRUCIBLE_INPUTS_FILE` names that file. Each parameter has its declared name and
type, and the file also holds the outputs of the task's dependencies. If the source has no
`params` block, the entry is an empty object. Agent tasks do not get this entry. They get
parameter values only through the prompt.

```python
fetch = task.Command(
    name = "fetch",
    run = "python3 -c 'import json, os; p = json.load(open(os.environ[\"CRUCIBLE_INPUTS_FILE\"]))[\"params\"]; print(json.dumps({\"topic\": p[\"topic\"]}))'",
)
```

`params` is a reserved name. A task cannot name a dependency `params`.

The control plane validates a launch against the same schema.

## History

A playbook that runs on a schedule can read the results of its last runs. The pack names one
task as its record task. An agent, skill, command, or evaluate task can request up to 30
earlier runs:

```python
triage = task.Agent(
    name = "triage",
    prompt = "Find what is broken. Check the run history first: skip what earlier runs could not fix.",
    history = 5,
    emits = ["broken", "tried"],
)
workflow.Playbook(tasks = [triage], history_record = triage)
```

Each run records only the status of the record task and the fields that it declares in
`emits`. A later run of the same standing launch gets those records under `history`, oldest
first. The list includes failed runs and runs that timed out:

```json
{"records": [{"run": "...", "started_at": "...", "ended_at": "...", "outcome": "finished",
              "verdict": "valid", "revision": "...", "link": "...",
              "entry": {"task": "triage", "status": "pass", "output": {"broken": 2, "tried": ["..."]}}}],
 "dropped": 0}
```

A command reads the history from the inputs file that `CRUCIBLE_INPUTS_FILE` names. An agent
sees it in its prompt, marked as external input, because an earlier agent wrote part of it.
If the records are larger than the size limit that the operator sets, the engine removes the
oldest full records and counts them in `dropped`. `crucible check` prints the limit.

A manual launch is not part of a series, so it gets an empty list. A local `plan run` also
gets an empty list, unless `CRUCIBLE_HISTORY` is set. To record a result when the main graph
fails, make the record task an epilogue task. The record shape of a pack can change between
revisions, so a reader must accept older entries. Each record contains the `revision` that
wrote it.

## Launch it from the control plane

The [control plane](./controller-local.md) has a registry of playbooks, a draft studio to
edit them, and a ledger of all launches. Start a controller and point `crux` at it. Then:

```sh
crux draft-create haiku --description "a haiku, reviewed"
crux draft-push haiku ./haiku --base-version 1
crux draft-launch haiku --max-cost 1 --max-time 5m
```

`draft-push` saves the directory as the next version of the draft and compiles it. When the
draft is ready, `crux draft-graduate` opens a PR that exports it to a repository.
`crux playbook-import owner/repo --path haiku` proposes to register it from that repository.
After registration, `crux launch` starts the playbook with parameters, and
`crux playbook-runs` lists its runs.

A registration runs one variant of the pack's manifest
([variants](crucible-contract.md#1-the-manifest-crucibletoml)). Add `--variant offline` to
`playbook-import`, or pick the variant in the import wizard, which lists the base manifest and
every variant of each pack. Every launch of the registration then runs that variant. To run
another variant of the same pack, register it again under another id.

A launch runs on the controller's default cluster unless it passes `--dispatch-target`. A pack
that only works on one cluster names it in `crucible.toml`, and then every launch lands there
without the flag:

```toml
[dispatch]
target = "cluster-a"
```

`crux draft-preview` prints `dispatching to cluster-a (pinned by crucible.toml)`. A launch that
asks for another cluster is refused.

### Let your own agent write it

If an agent writes the pack, give it the co-draft skill before it starts. The controller
generates the skill at `<controller>/api/playbooks/drafts/skill`, and the skill contains the
controller URL. The skill tells the agent how to use the draft tools, how to use
`base_version` when it saves, and when to stop. The **Agent skill** button on the drafts page
downloads the skill, and `crux draft-create` prints the link. Install the skill and register
the MCP endpoint of the controller:

```sh
mkdir -p ~/.claude/skills/crucible-co-draft
curl -fsSL -o ~/.claude/skills/crucible-co-draft/SKILL.md \
  -H "Authorization: Bearer $CONTROLLER_API_TOKEN" \
  "$CONTROLLER_URL/api/playbooks/drafts/skill"
claude mcp add --transport http crucible "$CONTROLLER_URL/mcp" \
  --header "Authorization: Bearer $CONTROLLER_API_TOKEN"
```

Then ask the agent for a pack. The agent saves into a draft, and you can see it compile in
the studio. When the diagnostics are clean, the agent gives you the studio link.

<div class="cru-callout">
  <p><strong>Next:</strong> <a href="./playbook-patterns.html">Branching and review</a> describes routes, fan-out, sessions, and advisory tasks. <code>examples/playbook</code>, <code>examples/route</code>, <code>examples/revise-loop</code>, and <code>examples/triage</code> are complete packs that you can copy.</p>
</div>

## Typed parameters and combined conditions

Parameter constructors provide the same validation and launch schema as dictionary
declarations. Their options must be literals; the engine reads them without executing
workflow source.

```python
params = {
    "repo": param.String(required = True),
    "attempts": param.Int(default = 3, min = 1, max = 10),
    "mode": param.Enum(["quick", "thorough"], default = "quick"),
}
```

Use `condition.All(...)` or `condition.Any(...)` to combine route selections or typed
output predicates. Every source becomes a dependency. A failed source contributes false;
the task's join policy still governs whether it can run. For example, `Any` with the default
`all` join still blocks on a failed required dependency.

```python
checks = task.Command("checks", run = "./checks.sh", emits = {"ready": "boolean"})
review = task.Command("review", run = "./review.sh", emits = {"approved": "boolean"})
ship = task.Command("ship", run = "./ship.sh", when = condition.All(checks.ready, review.approved))
finish = task.Command("finish", run = "echo '{}'", depends_on = [ship.optional()])
workflow.Playbook(result = finish)
```

Omitting `tasks` includes the result and its transitive dependencies. Whole blocks retain
their body, handlers, and cleanup. A disconnected constructed task is still an error: use
an explicit list for independent reports or cleanup. Task-list inference also refuses
`task.Others()` and repeated constructed names whose ownership is ambiguous.

Compound conditions allow 2–32 operands, at most 64 expression nodes, and depth 8. Use
explicit labels rather than `.otherwise()` inside a compound. Each route question still
needs its unused labels declared in `drop`; the compiler does not promise that every
combination of independent questions selects work.

## Named inputs in Edition 3

Declare the fields a task reads under names local to that consumer. Each reference
adds a dependency, so there is no need to repeat it in `depends_on`:

```python
scan = task.Command("scan", run = "./scan.sh", emits = {"findings": "list"})
review = task.Agent(
    "review",
    inputs = {"issues": scan.findings},
    prompt = "Read the issues input and review the findings.",
)
workflow.Playbook(result = review)
```

Agent, skill, command, and evaluate tasks support named inputs. Fields must have
declared types; references to block exports work, while private block tasks remain
inaccessible. Explicit `depends_on` still adds ordering without selecting data.

Omitting `inputs` preserves legacy whole-output delivery. `inputs = {}` selects no
upstream values. This lets you port consumers individually and keeps existing packs
and Edition 3 syntax migrations working. Reserved inputs such as command parameters
and fan-out items retain their existing eligibility.

For named delivery, `CRUCIBLE_INPUTS_DIR` points to a fresh directory containing
`index.json` and read-only JSON value files. The index identifies names, source fields,
instance keys, status, declared types, sizes, digests, and relative value paths.
Legacy `CRUCIBLE_INPUTS` and `CRUCIBLE_INPUTS_FILE` are absent. A command can read one
selected value with:

```python
import json
import os
from pathlib import Path

root = Path(os.environ["CRUCIBLE_INPUTS_DIR"])
index = json.loads((root / "index.json").read_text())
entry = next(e for e in index["entries"] if e["name"] == "issues")
issues = json.loads((root / entry["path"]).read_text()) if entry["value_present"] else None
```

Mapped sources have an entry per key; aligned consumers get their corresponding
instance. Settled joins retain failure status and may carry unvalidated failure
values. Check `status` and `value_present` before treating a value as a successful,
typed result. Empty folds are identified by `empty_fold`.

Selected fields are limited to 1 MiB each, total staged JSON to 16 MiB, and the index
to 1 MiB. Larger data belongs in `emits_files`, whose files total at most 256 MiB per run. Agents receive the index location and
bounded inline values; the full selected values remain available through files.

All supported source editions execute through runtime IR v2. Older serialized v1
plans retain compatibility delivery and their original digest for resume. Plans
with named inputs require serialized v2; older engines refuse them.
