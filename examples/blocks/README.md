# blocks

A playbook built from blocks: a loop that carries its state from round to round, a two-task
body run once per config, and a submit/wait pair with a diagnosis and a cleanup. `task.sh`
stands in for every task, so the run needs no model and costs nothing.

```text
  setup ──> search ──────────> trials ──────────────> pick ──> ship
            loop: step          over setup.configs             submit ──> wait
            until go = false    build ──> score                catch:  diagnose
            at most 5 rounds    at most 4 items                ensure: cleanup
```

## Run

```sh
just example-blocks
```

or

```sh
crucible plan run --manifest examples/blocks/crucible.toml --max-cost 1 --max-time 5m
```

Expected:

```text
  ✓ setup     0.1s
    └─ configs: [3 items]
  ✓ search    0.3s  go=false  n=3
  ✓ trials    0.6s  failed=0  instances=3  not_taken=0  passed=3
    └─ outputs: {3 keys}
  ✓ pick      0.1s  best=medium
  ✓ ship

plan v1: completed — spent $0.0000 of $1
verdict: valid
```

Exit 0, after about 30 seconds: the first `submit` attempt reports the job dropped, and the
engine waits 30 s before it reruns it.

## What each block shows

- **`search`, a loop.** `step` reads its own last output under `prev` and counts up. The block
  runs again while `step.go` is true, for at most 5 rounds. Its rows are
  `search[round-1]/step` to `search[round-3]/step`, and the block's output is the last
  round's `step`.
- **`trials`, a mapped block.** `over = each(setup.configs, max = 4)` runs `build` then
  `score` once per config, each item in its own frame (`trials[small]/build`, ...).
  `build` has `retry = 1`, so a transient failure reruns that item's `build` only. `pick`
  reads every item's `score` under `trials.outputs`.
- **`ship`, submit and wait.** `submit` exits 75 with `{"transient": true, ...}` on its first
  attempt, so the engine reruns it (`retry = 2`) after 30 s. `wait` reads the job id. If the
  body fails, `diagnose` runs in `catch` and reads `outcome`; `cleanup` runs in `ensure`
  whether the body passed or failed.

## Files

| File | Purpose |
| --- | --- |
| `crucible.toml` | playbook manifest on the `command` backend |
| `workflow.star` | the graph |
| `task.sh` | one stand-in for every task, named by its first argument |
