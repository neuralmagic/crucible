# Autoresearch with playbooks

An autoresearch loop proposes a change, measures it, keeps it or throws it away, and goes again
until a stopping rule fires. In Crucible that loop is an ordinary playbook: the proposer is a
task, the judge is an `evaluate` task, the keep-or-discard rule is a task, and the iteration is a
block with a `loop`.

## The smallest loop

[examples/counter](../examples/counter) raises an integer until its measure says stop:

```python
propose = task.Command(name = "propose", run = "./bump.sh")
measure = task.Evaluate(
    name = "measure",
    run = "./measure.sh",
    depends_on = [propose],
    emits = {"score": "integer", "more": "boolean"},
)
climb = task.Block(
    name = "climb",
    tasks = [propose, measure],
    result = measure,
    loop = task.Loop(again = measure.more, rounds = 8),
)
workflow.Playbook([climb], result = climb)
```

Each round runs `propose`, then `measure`. The block runs again while `measure.more` is true,
up to `rounds`. Every task's changes are committed in the workspace, so the run's Git history
is the record of what each round did.

Replace `bump.sh` with `task.Agent(...)` and the same graph puts a model on the proposer.

## The judge

The judge is an `evaluate` task. It prints one JSON object on its last stdout line. `pass = false`
fails it; with a `threshold` and a `direction`, the engine compares its numeric `score`. Its
other fields are outputs that later tasks and the loop condition read.

Ship the judge as a frozen inject in `crucible.toml`:

```toml
[workspace]
inject = ["measure.sh"]
```

A frozen inject is copied back before every task, so a proposer that edits the judge to pass it
measures with the original anyway. [examples/adversarial-review](../examples/adversarial-review)
shows a proposer that tries exactly that, and reviewers in front of the judge that catch it.

## Keep or discard

The rule that decides whether a candidate survives is a task too, so a pack can keep the best
tree, the latest passing tree, or anything else. This one keeps a candidate only if it beats the
best score so far, and otherwise puts the best tree back:

```python
keep = task.Command(
    name = "keep",
    run = "./keep.sh",
    depends_on = [measure],
    emits = {"best": "number", "more": "boolean"},
)
climb = task.Block(
    name = "climb",
    tasks = [propose, measure, keep],
    result = keep,
    loop = task.Loop(again = keep.more, rounds = 10),
)
```

```sh
#!/bin/sh
set -eu
best="$(git rev-parse --git-dir)/crucible-best"
score=$(python3 -c 'import json, os; print(json.load(open(os.environ["CRUCIBLE_INPUTS_FILE"]))["measure"]["score"])')
if [ ! -f "$best" ] || python3 -c "import sys; sys.exit(not $score > float('$(cut -d' ' -f1 "$best" 2>/dev/null)'))"; then
    echo "$score $(git rev-parse HEAD)" > "$best"
else
    git checkout "$(cut -d' ' -f2 "$best")" -- .
fi
kept=$(cut -d' ' -f1 "$best")
python3 -c "import json; print(json.dumps({'best': $kept, 'more': $kept < 9}))"
```

A discarded round still leaves its commits in the history, followed by the `keep` commit that
restores the best tree, so the next proposer starts from the best candidate and a reader can see
every attempt.

An agent can also own the rule. In [examples/vllm-hill-climb](../examples/vllm-hill-climb) one
agent turn runs the whole climb with a helper (`hc.py keep`) that records the kept candidate, and
a command task after it reports the speedup.

## Stopping

- `task.Loop(rounds = N)` caps the rounds.
- `task.Loop(again = ...)` stops when the condition is false: the judge reports the goal met, the
  keep rule sees no progress, or anything else a task emits.
- `--max-cost` and `--max-time` on `crucible plan run`, or the launcher's ceilings, stop the run
  when its budget is spent.

## Examples

- [examples/counter](../examples/counter): the loop above, no model.
- [examples/adversarial-review](../examples/adversarial-review): reviewers and a policy gate in
  front of a frozen judge.
- [examples/optimize-loop](../examples/optimize-loop): an agent optimizes a program on a cluster,
  and a verifier recomputes its speedup from evidence.
- [examples/vllm-hill-climb](../examples/vllm-hill-climb): a GPU hill climb on vLLM's fused MoE
  path.
