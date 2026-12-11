# Branching and review

The task set is fixed at compile time. Three constructs make decisions at run time, and each
has a limit:

- `route()` selects branches.
- `revise` sends work back to an earlier task.
- `over` fans out one instance for each item of a list.

This page describes these three constructs and the related tools: sessions, gates, joins,
advisory tasks, and reports.

The [DSL reference](./dsl-reference.md) lists every argument. [Work graphs](./work-graphs.md)
describes what the executor does with each result.

## Branch on a decision

A `route()` asks typed questions about the output of its dependencies. It records one answer
for each question. A downstream task uses `when` to name the answer that it runs on.

```mermaid
flowchart LR
    read --> gate{gate.bucket}
    gate -- outage --> oncall
    gate -- billing --> finance
    gate -- otherwise --> backlog
    oncall --> filed
    finance --> filed
    backlog --> filed
```

```python
read = command(name = "read", run = "./read.sh", emits = ["bucket"])

gate = route(
    name = "gate",
    depends_on = [read],
    decider = output(read),
    questions = {
        "bucket": choice(
            ask = "Which queue owns this ticket?",
            options = ["outage", "billing", "feature"],
        ),
    },
)

oncall = command(name = "oncall", run = "./act.sh oncall", depends_on = [gate],
                 when = gate.bucket.any_of("outage"))
finance = command(name = "finance", run = "./act.sh finance", depends_on = [gate],
                  when = gate.bucket.any_of("billing"))
backlog = command(name = "backlog", run = "./act.sh backlog", depends_on = [gate],
                  when = gate.bucket.otherwise())

filed = command(name = "filed", run = "./act.sh filed",
                depends_on = [oncall, finance, backlog], join = "passed")
```

If the route does not select the answer of a branch, the branch settles `not_taken`. It does
not dispatch, does not spend, and does not change the verdict. A task that depends on it with
the default `join = "all"` is also not taken. For this reason, `filed` uses `join = "passed"`.

To run a task whether or not one branch was taken, keep `join = "all"` and mark that
dependency `optional(...)`:

```python
summary = command(name = "summary", run = "./summarize.sh",
                  depends_on = [read, optional(oncall)])
```

`summary` runs when `oncall` passed or was not taken, and its inputs have no `oncall` entry
in the second case. If `oncall` failed, `summary` is blocked as before. Every other dependency
keeps the `all` rule.

**Source of the answer.** `decider` takes one of these:

| | Answered by | Cost |
| --- | --- | --- |
| `output(read)` | A dependency's own output: `read` emits `{"bucket": "billing"}`. | Free and deterministic. |
| `model(min_confidence = 0.8)` | A decision model, through the broker's `decision` capability. An answer below the threshold is recorded as `"uncertain"`. | One model call per route, for all its questions. |

If a source emits a label that the question does not declare, the route fails and the run
stops at that route. If a model-backed route has no decision binding, the engine truncates
the plan before any task spends.

**Question types.**

- `choice(ask, options)` selects one of N labels. `options` can be a dict, and its values
  describe each label for the model.
- `noul(ask)` answers `"yes"` or `"no"`. `when = gate.urgent` without `answers` runs on
  `"yes"`.
- `score(ask, levels)` is an ordinal question. `levels` lists two or more labels, lowest
  first, optionally as a dict of descriptions. It branches as a choice on its most probable
  level (the lower level if two are equal). It also records a `score` in [0, 1], which is the
  expected level position. For `low`, `medium`, `high`, the positions are 0, 0.5, and 1:

```python
"risk": score(ask = "How risky is this change?",
              levels = {"low": "cosmetic", "medium": "one component", "high": "crosses services"}),
```

A `source` answers a score with one level label, not a boolean, and the route records the
position of that level. `"uncertain"` records no score. System One has no ordinal question
type, so the engine asks a model-backed score as a choice over the levels and records it with
`"asked_as": "choice"`.

**Each answer must have a task.** The compiler rejects a route if an answer that a `when` can
see does not reach a task. This includes `"uncertain"`. Use `.otherwise()` to cover the
remaining answers, or use `drop` to declare that an answer goes to no task:

```python
"urgent": noul(ask = "Does the customer need a reply within the hour?", drop = ["no", "uncertain"]),
```

If you add an option to a question, `otherwise` takes the new answer, or the pack does not
compile until a task takes the new label. `examples/route` is the full pack. It has a
model-backed gate and instructions to serve the decision model.

**A field can be the question.** When a task already emits the answer, `when` reads the field
and no `route()` is written. The field is typed `"boolean"` or as a list of labels:

```python
check = command(name = "check", run = "./check.sh",
                emits = {"ok": "boolean", "verdict": ["ship", "hold"]})

build = command(name = "build", run = "./build.sh", when = check.ok)
ship = command(name = "ship", run = "./ship.sh", when = check.verdict.any_of("ship"))
```

The compiled graph holds a route named `check-ok` that `check` answers. An answer no `when`
reads leads to no task.

**Named tasks are dependencies.** A task that `when`, `over`, or `keyed` names is a dependency
of the task that names it. List it in `depends_on` only to say so again.

## Let a decision model answer

A decision model reads the inputs of the route and returns a probability for each label of
each question. It does not return free text that an agent must format correctly. Crucible
supports two decision APIs:

- the OpenAI Decisions API (`POST /v1/decisions`, protocol `decisions`);
- any server that implements the System One decision API (`POST /v1/systemone`, protocol
  `system_one`), for example the hosted Jev API or the vLLM DiffusionGemma structured-reads
  server.

The route declares the questions and the confidence that it needs. The route is the same for
both APIs:

```python
read = command(name = "read", run = "./read.sh", emits = ["ticket"])

gate = route(
    name = "gate",
    depends_on = [read],
    decider = model(min_confidence = 0.8),
    questions = {
        "bucket": choice(
            ask = "Which queue owns this ticket?",
            options = {
                "outage": "the product is down or unusable",
                "billing": "charges, invoices, refunds",
                "feature": "a request for something new",
            },
        ),
        "urgent": noul(
            ask = "Does the customer need a reply within the hour?",
            drop = ["no", "uncertain"],
        ),
    },
)
```

The workflow does not name the endpoint. The person or system that launches the run binds
an endpoint in `CRUCIBLE_INFERENCE`:

```sh
export CRUCIBLE_INFERENCE='{"version":1,"bindings":[{"role":"decision","protocol":"decisions",
  "model":"gpt-6-luna","key_env":"OPENAI_API_KEY"}]}'
crucible plan run --manifest crucible.toml --max-cost 1 --max-time 5m
```

A `decisions` binding without a `url` uses `https://api.openai.com/v1/decisions`. To use a
gateway, set `url`. A `system_one` binding must always name its server:

```sh
export CRUCIBLE_INFERENCE='{"version":1,"bindings":[{"role":"decision","protocol":"system_one",
  "url":"https://api.example.com/v1/systemone","model":"jev-1","key_env":"JEV_API_KEY"}]}'
```

`key_env` names the variable that holds the bearer key. The document does not contain the
key. Without a `decision` binding, the route cannot run, so the engine truncates the plan
before any task spends.

**Model input.** The engine sends one request for each route. The request holds the outputs
of the route's dependencies and each question with its instructions and label descriptions.
System One takes the outputs as a `state` object:

```json
{
  "model": "jev-1",
  "state": {"read": {"ticket": "I was charged twice for the March invoice. No rush, but please refund the duplicate."}},
  "questions": {
    "bucket": {"type": "choice", "instructions": "Which queue owns this ticket?",
               "criteria": {"outage": "the product is down or unusable",
                            "billing": "charges, invoices, refunds",
                            "feature": "a request for something new"}},
    "urgent": {"type": "noul", "instructions": "Does the customer need a reply within the hour?"}
  }
}
```

The OpenAI API takes the same outputs as JSON text in `input`. A noul becomes a `predicate`
question, and a choice becomes a `choice` question with the question id as its name:

```json
{
  "model": "gpt-6-luna",
  "input": "{\"read\":{\"ticket\":\"I was charged twice for the March invoice. No rush, but please refund the duplicate.\"}}",
  "questions": [
    {"type": "choice", "name": "bucket", "instructions": "Which queue owns this ticket?",
     "choices": [{"value": "outage", "description": "the product is down or unusable"},
                 {"value": "billing", "description": "charges, invoices, refunds"},
                 {"value": "feature", "description": "a request for something new"}]},
    {"type": "predicate", "name": "urgent", "instructions": "Does the customer need a reply within the hour?"}
  ]
}
```

The label descriptions are the only definition of each queue that the model gets. Write
them as you would write instructions for a person.

**Run record.** The output of the route is the decision. For each question, it holds the
label, its confidence, and the full distribution that the model returned. The label is the
most probable declared label. The engine ignores any separate choice or confidence value that
the API returns.

```json
{"bucket": {"label": "billing", "confidence": 0.9,
            "probabilities": {"billing": 0.9, "feature": 0.05, "outage": 0.05}},
 "urgent": {"label": "no", "confidence": 0.9, "probabilities": {"no": 0.9, "yes": 0.1}}}
```

If the probability of a label is less than `min_confidence`, the engine records
`"uncertain"`, and `otherwise` or `drop` must cover it. The engine also records `"uncertain"`,
with confidence 0 and an empty distribution, if OpenAI does not answer a question.

**Control plane.** A deployed controller binds the decision model from its provider registry.
On the Providers page, add a default with role `decision` for the playbook class, for the
platform or for one domain. The default names an OpenAI provider (which uses `gpt-6-luna` if
the default names no model) or a custom provider with protocol `decisions` or `system_one`.
Every playbook launch then gets this binding and the provider key, together with the binding
of its agent
([ADR-0065](./adr/ADR-0065.md)).
A controller that you start with `just controller-local` does not read secret values. It
passes its own `CRUCIBLE_*` variables to the runs that it launches. Export
`CRUCIBLE_INFERENCE` before you start it, and give the key variable the same prefix
(`"key_env":"CRUCIBLE_DECISION_KEY"`).

`examples/route` is the runnable pack. It has five sample tickets and instructions to serve
DiffusionGemma yourself.

## Send work back

A task with `revise = <task>` or `revise = [<task>, ...]` is a reviewer. If it fails and
rounds remain, the tasks that it names run again with the verdict. Then the reviewer runs
again.

```python
author = agent(
    name = "author",
    prompt = "Write PROBE.md, a probe that demonstrates the reported bug.",
    session = "author",
    emits_files = ["PROBE.md"],
)

review = command(
    name = "review",
    run = "./check.sh",
    depends_on = [author],
    emits_files = ["evidence/review.json"],
    revise = send_back(author, rounds = 3),
)
```

From the second round, the inputs of the author contain the last verdict of the reviewer
under `revision`. The engine stages the declared files of the reviewer under
`inputs/review/`:

```json
{"round": 2, "max_rounds": 3, "reviewer": "review",
 "review": {"status": "fail", "note": "exit 1: ", "files": true,
            "output": {"accepted": false, "why": "the probe hit an unrelated 400"}}}
```

- **Rounds have a limit.** `rounds` is 2 to 5. It has no default.
- **Each round settles.** A passing round makes a commit. The engine discards a failing
  round. The session log records `author[round-1]`, `review[round-1]`, and so on. The verdict
  uses the rows of the last round.
- **Sessions continue.** An author with a `session` continues the same conversation in each
  round, so it knows what it already tried.
- **Chains.** `send_back(pick, rounds = 3)` sends back `pick` and every task between it and
  the reviewer, so that no task in a round reads a stale result. They run again in dependency
  order, and then the reviewer runs.
- **One revise loop per task.** A revise loop cannot contain a fan-out. A task cannot be in
  two revise loops, and a reviewer cannot revise another reviewer. The body of a revise loop
  lies in one list, which can be a block's list. To repeat or map more than one task, use a
  [block](#blocks).

`examples/revise-loop` runs a revise pair through a real OpenShell sandbox with a fake model.

## Fan out

`over = producer.field` maps a task over a list that its dependency emits. There is one instance for each item:

```python
scan = skill(
    name = "scan",
    skill = "skills/scan-issues",
    args = {"repo": param("repo")},
    emits = ["issues"],
)

triage = skill(
    name = "triage",
    skill = "skills/triage-issue",
    depends_on = [scan],
    over = each(scan.issues, max = 12),
    isolated = True,
    required = False,
    emits = ["classification", "severity"],
    emits_files = ["TRIAGE.md"],
)

roundup = command(
    name = "roundup",
    run = "python3 roundup.py",
    depends_on = [scan, triage],
    join = "passed",
    emits_files = ["REPORT.md"],
)
```

The item is the key of each instance. `triage[123]` is issue 123 in every retry and in every
report row. An instance reads its own key from the reserved `item` input. `max` sets
the maximum count, and the engine limit is 256. `isolated = True` runs the instances at the
same time in private worktrees, at most eight at a time, and each one starts only while the run
is under `--max-cost`. `required = False` lets the sweep finish when some instances fail.
`join = "passed"` gives `roundup` only the instances that passed. `examples/triage` is the full
pack.

If you know the list at compile time, write the fan-out in Starlark. It unrolls into normal
tasks:

```python
AUDITS = [("headings", True), ("bullets", True), ("freshness", False)]

def auditor(topic, blocking):
    return agent(
        name = "audit-" + topic,
        prompt = prompt_file("prompts/audit.md") + "\nAUDIT: " + topic.upper() + "\n",
        depends_on = [polish],
        isolated = True,
        required = blocking,
        emits = ["findings"],
    )

auditors = [auditor(topic, blocking) for topic, blocking in AUDITS]
```

## Decide per item

A route can also map over a list. It asks one time for each item. A task mapped over the
same list reads the answer for each item with `when`, so the turn for item k runs only if the
answer for item k selects it:

```python
prepare = command(name = "prepare", run = "./stage.sh",
                  emits = {"members": "list", "facts": "object"})

gate = route(
    name = "gate",
    depends_on = [prepare],
    over = each(prepare.members, max = 120),
    keyed = [prepare.facts],
    decider = model(min_confidence = 0.8),
    questions = {"depth": choice(
        ask = "How much work does this ticket need?",
        options = {"settled": "the staged facts already answer it",
                   "quick": "a short look", "deep": "a full investigation"},
        drop = ["settled"],
    )},
)

quick = agent(name = "quick", prompt = prompt_file("analyze.md"), effort = "low",
              depends_on = [prepare, gate], over = each(prepare.members, max = 120),
              keyed = [prepare.facts], when = gate.depth.any_of("quick"))
deep = agent(name = "deep", prompt = prompt_file("analyze.md"), effort = "high",
             depends_on = [prepare, gate], over = each(prepare.members, max = 120),
             keyed = [prepare.facts], when = gate.depth.otherwise())
```

- **Items pair by key.** Tasks mapped over the same `producer.field` are aligned.
  `quick[T-1]` reads `gate[T-1]`. An aligned dependency gives an instance only its instance
  for the same key, not the whole fan-out.
- **Items that are not taken stay visible.** `quick[T-2]` settles `not_taken`, with the
  answer in its note. It does not fail the fan-out. The fan-out output counts it under
  `not_taken`. An aligned task that joins `all` on it is also not taken.
- **One request for each item.** `max` limits the number of requests. A resumed run
  keeps the decisions that it has and asks only for the others.
- **`keyed` limits the input.** `prepare.facts` is an object keyed by item. Each instance,
  route or task, gets only its own entry under `facts`. A fan-out of one hundred items does not
  send the facts of every item to every turn.
- **Judge a result file.** `files = ["RESULT.json"]` puts the declared JSON file of a
  dependency in the model state under `files`. A route mapped after the analysis can ask if
  the evidence supports the verdict, and use `when` to send uncertain items to a review lane.
- **Deterministic route first.** A route mapped over the list can read each answer from an
  output object keyed by item (`{"reachable": {"T-1": "no"}}`). Put that route first, and give
  the model route a `when` on it. The model then gets questions only about the items that the
  facts do not decide.

### Choose among an item's own options

A choice may take its options from a dependency instead of the pack. `options = prepare.packages`
reads the field at each decision: the list itself on an unmapped route, or, on a route with
`over`, the item's entry in an object keyed by item.

```python
match = route(
    name = "match",
    depends_on = [prepare],
    over = each(prepare.members, max = 120),
    decider = model(min_confidence = 0.7),
    questions = {"package": choice(ask = "Which shipped package does the flaw affect?",
                                   options = prepare.packages)},
)
analyze = agent(name = "analyze", prompt = prompt_file("analyze.md"),
                depends_on = [prepare, match], over = each(prepare.members, max = 120),
                when = match.package.otherwise())
review = agent(name = "review", prompt = prompt_file("review.md"),
               depends_on = [prepare, match], over = each(prepare.members, max = 120),
               when = match.package.any_of("uncertain"))
```

`prepare` emits `{"packages": {"T-1": [{"value": "p3", "description": "golang.org/x/net 0.17.0"},
{"value": "none", "description": "No shipped package matches"}]}}`.

- **Labels are identifiers.** Put raw text such as a package name in `description` and a short
  key in `value`. An option every item should have, like `none`, is the producer's to emit.
- **Bounded.** At most 64 options; a repeated label keeps its first entry. An item whose list is
  malformed or holds fewer than two options fails without a request, and the rest decide.
- **Branch on uncertain, read the pick.** The labels are unknown when the pack compiles, so a
  `when` lists only `"uncertain"`, and `.otherwise()` covers every option. The task it gates
  reads which option was chosen, and the options it was chosen among, from the route's output.

## Keep a conversation

Agent tasks that share a `session` continue one conversation in dependency order:

```python
scribe = session(name = "scribe")

draft = agent(name = "draft", prompt = prompt_file("prompts/draft.md"), session = scribe, emits = ["entries"])
shape = command(name = "shape", run = "./shape.sh", depends_on = [draft])
polish = agent(name = "polish", prompt = prompt_file("prompts/polish.md"), session = scribe, depends_on = [shape])
```

`polish` continues from where `draft` stopped. Each pair of tasks in a session needs a
dependency path between them. A session task cannot be isolated. `session()` can also set the
default harness, model, and effort for its tasks.

`shape`, between the two turns, shows a second pattern: **a command as a gate**. It reads the
declared `entries` of `draft` from `CRUCIBLE_INPUTS`, counts the files on disk, and exits
nonzero if the numbers are different. A bad draft does not get a second, paid turn.

## Blocks

`block()` groups tasks into a scope of their own. A block runs its `tasks` once, once per item
with `over`, or round after round with `loop`. Its `catch` list runs after the body failed and
its `ensure` list runs after the body however it settled. Blocks nest. A block stands
wherever a task does: other tasks depend on it, and read the fields of its `result` task as
`block.field`. A task outside a block cannot depend on a task inside it.

Each execution has a path: `search[round-2]/screen[cfg-a]/trial` is `trial` in item `cfg-a`
of `screen`, in round 2 of `search`. The session log and the run's rows use these paths.
`examples/blocks` is a complete pack.

### Search in a loop

A loop runs its body again while `again` holds. From round 2, every task in the loop reads
the block's result from the round before under `prev`, and every round under `round`:

```python
step = command(name = "step", run = "./step.py",
               emits = {"best": "number", "improving": "boolean"})

search = block(
    name = "search",
    tasks = [step],
    result = step,
    loop = loop(again = step.improving, rounds = 20, duration = "8h"),
)
```

```json
{"round": 3, "prev": {"best": 0.91, "improving": true}}
```

`rounds` and `duration` are optional. `duration` bounds when the last round may begin, and
never cuts a round short. A loop that ends on a bound is not a failure. A loop with neither
bound stops at the run's cost, time, and dispatch ceilings. A failed round ends the loop and
fails the block.

### Fan out a body of several tasks

A mapped block runs its whole body once per item. Every task in the item's body reads the
item's key under `item`:

```python
build = command(name = "build", run = "./build.sh", retry = 2)
bench = command(name = "bench", run = "./bench.sh", depends_on = [build],
                emits = {"ms": "number"})

configs = block(
    name = "configs",
    over = each(scan.configs, max = 16),
    tasks = [build, bench],
    result = bench,
    required = False,
)
```

`over` also takes a list written in the source, `over = ["small", "large"]`, or a count,
`over = repeat(5)`. A failure in one item stops that item only. `retry = 2` reruns one
item's `build` up to twice after a transport failure, without touching the other items. The
block's output holds each passing item's `bench` output under the item's key.

### Clean up with ensure

```python
cluster = block(
    name = "cluster",
    tasks = [provision, seed, measure],
    ensure = [teardown],
)
```

`teardown` runs after the body, whether it passed or failed. It reads how the body settled
under `outcome`. An `ensure` task that cannot spend still runs for a short grace after the
wall-clock ceiling. Use `ensure` in place of `stage = "epilogue"`: the epilogue still runs,
but the compiler warns on it in a playbook.

### Diagnose with catch

```python
deploy = block(
    name = "deploy",
    tasks = [apply, verify],
    catch = [diagnose],
)
```

`diagnose` runs only when the body failed, and reads under `outcome` the body's status and
each body task's `{status, note, output, files}`. A catch that passes does not recover the
block: `deploy` still fails. To recover, write it in the body, with an advisory task, a
`finished` join, or a loop.

### Wait on queued remote work

A command or evaluate task whose final JSON object carries `"transient": true` reached no
verdict. The engine reruns it, under `retry`, after a wait that starts at 30 s and doubles up
to 10 min. A rerun runs the whole task again, so a task that submits and waits would submit
twice. Split it:

```python
submit = command(name = "submit", run = "./submit.sh", emits = {"job": "string"})
wait = command(name = "wait", run = "./wait.sh", depends_on = [submit], retry = 3,
               emits = {"state": ["done", "failed"]})
```

`submit` reports the remote handle. `wait` reads it and polls. If the queue requeues the job,
`wait` keeps waiting. It reports `{"transient": true, "reason": "..."}` only when the job is
gone. A resumed run then reruns only `wait`, which attaches to the job already queued.

## Joins

The `join` of a task sets what it needs from its dependencies before it runs:

| `join` | Runs when | Receives |
| --- | --- | --- |
| `all` (default) | Every dependency passed. | Every dependency's output. |
| `passed` | Every dependency is terminal and at least one passed. | Only the passing ones. |
| `finished` | Every dependency is terminal, whatever it settled as. | Each one as `{status, note, output, files}`. |

Use `passed` to join branches and to collect fan-outs. Use `finished` for a task that must
see failures, for example a summary that reports which tasks failed. `settled` is the older
spelling of `finished` and compiles to the same graph.

A task that judges the whole run lists `others()` in place of every task before it:

```python
verdict = evaluate(name = "verdict", run = "./adjudicate.py",
                   depends_on = [others()], join = "finished")
```

`others()` is every main-graph task that no `others()` task feeds, so a task that depends on
`verdict` is not one of them.

## Advisory tasks

`required = False` makes a task advisory. If it fails, its dependents are blocked, but the
run can still be valid. Use it for useful checks that must not fail the result: a freshness
audit, a slow benchmark, one instance of a sweep.

A pack whose tasks are mostly advisory says so once, and marks the exceptions:

```python
workflow(type = "playbook", tasks = [...], defaults = task_defaults(required = False))
```

A `required` task can be unable to run on the substrate, because the substrate does not
declare its `needs` capability. In that case, the engine truncates the whole plan before it
dispatches any task. Without a required task, the graph cannot produce a valid pass, so the
engine does not start it.

## Report the result

`report()` is a task that the engine owns. It publishes a rendered template to a destination
that the controller configures:

```python
publish = report(
    name = "publish-report",
    destination = {"kind": "slack"},
    template = "reports/slack.md.j2",
    result = roundup,
    required = True,
)
```

The workflow names a destination key. It does not name a URL, channel, or credential.
`result` puts only the declared fields of that task into the message. An agent cannot skip
the call or write the payload.

The template is a Jinja file in the pack. The engine renders it into the card body. The
template can read these values:

| Name | Value |
| --- | --- |
| `verdict` | the run's verdict: `"pass"` when every required main-graph task passed or was not taken, otherwise `"fail"`. Advisory tasks and branches not taken never change it |
| `spent_usd` | total task cost |
| `passed`, `failed` | counts of settled tasks that passed and that did not, advisory and not-taken tasks included |
| `tasks` | the first 20 settled tasks, each with `name`, `status`, `cost_usd` |
| `run`, `run_url` | the run name and its Crucible link |
| `result.name`, `result.status` | the selected task and its terminal status |
| `result.output` | the selected task's declared fields, with their JSON types; defined only when it passed |

A field that the selected task did not declare is not defined. Guard optional reads with
`is defined`. The engine escapes every inserted value for Slack, also with `|safe`. A result
that holds `<!channel>` shows as that literal text. If the body is larger than
`CRUCIBLE_REPORT_BODY_MAX_BYTES` (default and maximum 3000), the report task fails.

```jinja
{% if result.output is defined %}{{ result.output.summary }}{% else %}roundup {{ result.status }}{% endif %}
```

`severity_field` names one declared field of `result`. Its value sets the accent color of the card:

```python
publish = report(
    name = "publish-report",
    destination = {"kind": "slack"},
    template = "reports/slack.md.j2",
    result = roundup,
    severity_field = "severity",
)
```

`"good"`, `"warning"`, and `"danger"` set the accent for any verdict. The card shows the
verdict on a separate line. Any other value gives a neutral accent. A selected task that was
skipped or not taken also gives a neutral accent. A selected task that failed, had a
transport failure, or was blocked gives `"danger"`. The field sets only the accent, not part
of the payload. It is a compile error to set `severity_field` without `result`, or to name a
field that `result` does not declare in `emits`.

## Where to look next

<div class="cru-grid">
  <a class="cru-card" href="./dsl-reference.html">
    <p class="cru-card-title">DSL reference <span class="arrow">→</span></p>
    <p>Every constructor, its lane, and its arguments.</p>
  </a>
  <a class="cru-card" href="./work-graphs.html">
    <p class="cru-card-title">Work graphs <span class="arrow">→</span></p>
    <p>Readiness, retries, budget, isolation, and the plan file format.</p>
  </a>
  <a class="cru-card" href="./plan-states.html">
    <p class="cru-card-title">Plan states <span class="arrow">→</span></p>
    <p>The state machine of each task and plan.</p>
  </a>
</div>
