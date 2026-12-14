# Authoring playbooks in JSON

Agents can author the workflow IR directly. A workflow JSON document has the same shape
as the output of `crucible plan compile-workflow`: a `type` of `playbook` and a `task`
array. It goes through the playbook's graph, type, scope, and capability validation.

```json
{
  "type": "playbook",
  "task": [
    {
      "name": "measure",
      "kind": "command",
      "command": "echo '{\"score\":7}'",
      "emits": {"score": "number"}
    }
  ]
}
```

## Author, validate, inspect, run

```sh
crucible plan validate --file workflow.json --json
crucible plan show --file workflow.json --mermaid
crucible plan explain --file workflow.json
crucible plan run --file workflow.json --max-cost 1 --max-time 5m
```

Validation executes no tasks. Success exits zero and returns `valid`, a total task count
including nested tasks, and an empty `diagnostics` array. Failure exits nonzero and returns
`valid: false` with a diagnostic containing `file`, `line`, `column`, `pointer`, `message`,
and, when available, `suggestion`. Lines and columns are one-based; `pointer` is a JSON
Pointer into the document. Fix the reported error and validate again.

For example, a task field `requried` is refused with a pointer such as
`/task/0/requried` and a suggestion of `required`. Duplicate JSON keys are refused, including
inside nested values. Unknown workflow and task fields, and misspelled loop bounds and
references, are refused. Graph errors include the affected task's location.

Without a manifest, execution uses the shell runner in the current working directory;
`--agent-cmd` supplies a stand-in for agent tasks. Use a manifest for real harnesses,
captured files, sandbox declarations, session evidence, resume, and rerun.

The [nested-loop example](../examples/playbook/workflow.json) runs three rounds, exports
the final counter, and performs cleanup once after the search. It needs Python 3 and no
model credentials.

## Import into a pack

```sh
crucible plan compile-workflow --file workflow.json --manifest crucible.toml
crucible check --manifest crucible.toml
crucible plan run --manifest crucible.toml --max-cost 1 --max-time 5m
```

Import replaces the manifest's workflow graph while preserving its declared workflow
environment and MCP servers. The generated TOML is the runtime authority. Reimport after
editing the JSON. A pack that still carries `workflow.star` can have its graph regenerated
from that source during scope; use one authoring source for the pack.

Alternatively, pass `--file workflow.json --manifest crucible.toml` to run that graph
against an existing playbook manifest. The supplied graph must satisfy the manifest's
declarations, including its named sandboxes. A manifest in another lane cannot host it.

The JSON cannot declare workflow-wide cost or time ceilings, environment access, MCP
servers, or another source file. These belong to the launcher or manifest. Its `params`
object contains already-bound values; it does not declare launch parameters or accept
`--param` substitutions. Use Starlark for parameterized graph construction.

## Graph vocabulary

Command and evaluate tasks accept a shell string or an executable with literal arguments:

```json
{
  "name": "test",
  "kind": "command",
  "command": {"executable": "python3", "args": ["-m", "unittest"]},
  "execution": {"kind": "process", "working_dir": "packages/app"}
}
```

The object form does not invoke a shell: spaces, empty arguments, `$HOME`, and `$(...)`
remain literal argument contents. A bare executable is looked up on the permitted `PATH`;
a relative executable path such as `./test` resolves from the selected working directory.
String commands keep their existing `sh -c` behavior.

`working_dir` is relative to the task workspace, including its disposable worktree when
isolated. It must resolve to an existing directory inside that workspace. Absolute paths,
parent traversal, and symlink escapes are refused. Declared file outputs remain relative
to the workspace root.

Container execution can carry the same working directory and resource requirements:

```json
{
  "name": "test",
  "kind": "command",
  "command": {"executable": "python3", "args": ["-m", "unittest"]},
  "execution": {
    "kind": "container",
    "image": "docker.io/library/python:3.13-slim",
    "working_dir": "packages/app",
    "resources": {
      "limits": {"cpu_millis": 1000, "memory_mib": 4096}
    }
  },
  "isolation": "worktree"
}
```

Resource values are positive 32-bit integers. CPU uses millicores (1000 = one CPU), and
memory uses MiB (one MiB = 1048576 bytes). Requests describe scheduling capacity; limits
constrain consumption. Either group and either resource can be omitted. A request cannot
exceed its corresponding limit, and an empty `resources` object is invalid.

Omitting `execution` uses the runner's existing environment. `kind: "process"` also retains
that environment while allowing a working directory or resource requirements. Neither form
widens the manifest's environment allowlist. Container images are OCI references, optionally
with a tag or digest. Execution and workspace isolation remain independent.

The local runner executes container tasks through Podman. Install the Podman CLI and start
its service or Linux VM before running the playbook. It uses the configured Podman connection;
`OPENSHELL_PODMAN_SOCKET` selects the same Unix socket used by the OpenShell gateway when set.
Unqualified image names resolve on Docker Hub (`library/` for a single-component name);
use a fully qualified reference for another registry. Images are always treated as registry references, never local archive or directory
transports. The workspace must be accessible at the same host path on the Podman server, as it is under
`/Users` with the standard macOS Podman machine.

Each attempt gets its own container. The task workspace is mounted at `/workspace`, and the
container runs as the engine user's UID and GID with Linux capabilities dropped. The image's
entrypoint is replaced by the declared command. Inputs, output parsing, captured files,
evaluation thresholds, and worktree isolation retain their usual semantics. Containers are
removed after success, failure, or timeout; the server also receives the task's time bound.

CPU and memory limits require cgroup v2 and the corresponding controllers on the server.
Memory limits must be at least 6 MiB; additional swap is disabled. Scheduling requests are
refused because this backend does not reserve capacity. Native process tasks still refuse
resource requirements. Unsupported execution never falls back to a host command.

Use an edition-2 manifest to limit forwarded host variables. Edition-1 manifests and
manifest-free execution retain the existing inherited-environment contract. All forwarded
values are registered for redaction, which can also mask matching ordinary values in outputs.
Container
`PATH`, `HOME`, `LANG`, and `TMPDIR` come from the image unless explicitly declared by an
edition-2 manifest. Forwarded values use a private environment file and are registered with
the output redactor. Values containing line breaks, NUL bytes, or non-UTF-8 data are refused.
Container tasks currently refuse workflow MCP servers, Buildit sockets, GitHub bridges, and
Kueue tunnels; these host services need an explicit container transport before use.

In Starlark, the same structured objects can be supplied as `run` and `execution`:

```python
check = command(
    name = "test",
    run = {"executable": "python3", "args": ["-m", "unittest"]},
    execution = {"kind": "process", "working_dir": "packages/app"},
)
workflow(type = "playbook", tasks = [check])
```

The existing `image = "python:3.13-slim"` shorthand remains supported, but cannot be combined
with `execution`; put the image inside the execution dictionary instead. All execution fields
and structured arguments survive validation, manifest import, and admitted-plan serialization,
and appear in imported, recorded, and live graph details. Agent environments continue to use
named manifest sandbox profiles. Credentials and infrastructure access remain outside these
execution declarations.

| Concept | JSON representation |
| --- | --- |
| Command | `{"name":"read","kind":"command","command":"./read.sh"}` |
| Agent | `{"name":"draft","kind":"agent","prompt":"Write the draft"}` |
| Dependency | `"depends_on":["read"]` |
| Typed output | `"emits":{"score":"number","ready":"boolean"}` |
| Fan-out | `"over":{"task":"discover","field":"items"},"max_fanout":4` |
| Block body | `"kind":"block","task":[...]` |
| Handlers | `"catch":[...],"ensure":[...]` on a block |
| Whole result | `"result":"body_task"` on a block |
| Typed exports | `"exports":{"score":{"task":"measure","field":"score"}}` |
| Loop | `"loop":{"again":{"task":"step","field":"go"},"rounds":4}` |
| Field condition | `"when":{"task":"probe","field":"ready"}` |
| Value condition | `"when":{"task":"probe","field":"ready","is":[false]}` |
| All conditions | `"when":{"all":[{"task":"a","field":"ready"},{"task":"b","field":"approved"}]}` |
| Any condition | `"when":{"any":[{"task":"a","field":"ready"},{"task":"b","field":"approved"}]}` |
| Join passing branches | `"join":"passed"` |

Declare dependencies explicitly. References to fields do not add dependencies. Nested
task names are local to their block; a parent depends on a block and reads its declared
result or exports. A mapped block and a looping block can nest but cannot be the same
block. Handlers and all nested bodies count toward the 128-task authoring limit.

Workflow JSON is limited to 2 MiB and 64 levels of JSON nesting. Parsing and validation
refuse inputs beyond these bounds. Embedded JSON schemas remain subject to the engine's
existing schema restrictions.

Saved execution plans with `version` and `budget` are a separate, existing format.
`plan show` and `plan explain` still read them. Prefer workflow JSON for authoring a
playbook: it identifies the lane and leaves run ceilings to the launcher.

## Measuring agent quality

Direct JSON authoring is not itself evidence of better playbooks. The
[paired authoring evaluation](../evals/playbook_authoring/README.md) compares executable
correctness and repair burden against Starlark using the same model and requirements.
Its results apply to the tested model, cases, and references; they do not establish
general superiority of one representation.

Compound conditions may nest, with 2–32 operands per operation, at most 64 nodes, and
depth 8. Declare every source in `depends_on`. A non-passing source contributes false,
and normal join policy still applies: `any` does not bypass an `all` join's failed
dependency. A compound object contains exactly one of `all` or `any`; it cannot also
carry leaf fields. Unknown fields inside operands receive JSON-pointer diagnostics.

Named inputs use a map from consumer-local names to typed producer fields:

```json
{
  "type": "playbook",
  "result": "review",
  "task": [
    {"name": "scan", "kind": "command", "command": "./scan.sh", "emits": {"findings": "list"}},
    {"name": "review", "kind": "agent", "prompt": "Review the issues input.",
     "inputs": {"issues": {"task": "scan", "field": "findings"}}}
  ]
}
```

`inputs` implies dependencies. The compiler records the resolved edges in IR v2
and applies normal cycle, scope, and join checks. Omission retains legacy delivery;
an empty map selects no upstream values. Named consumers receive an index and
selected JSON files through `CRUCIBLE_INPUTS_DIR`, with the same limits and reserved
inputs as the Edition 3 DSL. Agent, command, and evaluate kinds support this mode.
