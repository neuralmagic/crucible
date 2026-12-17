# counter

The smallest autoresearch loop, written as a playbook. The "repo under test" is an integer in
`value.txt`; the score is that integer.

```text
climb (block, loop until measure.more is false, at most 8 rounds)
  propose ──> measure
```

- `propose` (`bump.sh`) stands in for an agent turn and adds one to `value.txt`.
- `measure` (`measure.sh`) is an `evaluate` task: it emits `score` and `more`, and `more` turns
  false once the score reaches 5.
- The block's `loop` reruns the body while `measure.more` is true.

Both tasks run on the `command` backend, so a run costs nothing and needs no model.

```sh
crucible plan run --manifest examples/counter/crucible.toml --max-cost 1 --max-time 5m
```

Swap `propose` for a `task.Agent(...)` to put a model in the loop. See
[`docs/autoresearch.md`](../../docs/autoresearch.md) for the full pattern: proposals, judges,
keep or discard, and stopping rules.
