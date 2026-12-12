# Paired playbook authoring evaluation

This evaluation asks whether agents produce more correct playbooks through workflow JSON
than through the Starlark DSL. It measures behavior with the real engine; an LLM does not
judge its own output.

The [initial Neon pilot](results/neon-pilot-2026-12-12.md) found no quality advantage:
both formats passed all eight samples on the first attempt.

```sh
python3 evals/playbook_authoring/run.py \
  --crucible target/debug/crucible \
  --self-test --output /tmp/playbook-oracles

python3 evals/playbook_authoring/run.py \
  --crucible target/debug/crucible \
  --model gemini-4-neon-high --trials 2 --repairs 1 \
  --output /tmp/playbook-quality
```

The reference self-test must pass before a model comparison. It compiles and executes
reference solutions in both formats for every case and runtime scenario, and rejects a
deliberately incorrect graph for each case. Use a fresh output directory for every run;
the runner snapshots the executable so a concurrent rebuild cannot change the experiment.

Each case/format/trial starts a fresh `agy` conversation. Formats alternate order across
cases and trials. Both receive the same requirements, common semantics, a format-specific
reference, and the same repair allowance. Repair receives compiler/runtime diagnostic
feedback and unmet requirement names. Agents may not inspect files or use tools; both
return their source through the same structured response envelope.

The cases cover mapped blocks with typed exports and inherited inputs, a nested loop with
cleanup, failure propagation through nested handlers, and conditional branches rejoining.
Each generated graph runs against two runtime scenarios. Commands are frozen fixtures;
only explicitly permitted commands and deterministic output routes may execute. This
measures graph authoring and control-flow correctness, not an agent's ability to implement
commands, write prompts, discover requirements, or produce novel workflow designs.

`report.json` records first-pass validity, first-pass executable correctness, final
correctness after repair, repair count, authoring time, and source size. A correct sample
must pass every requirement in both scenarios. Prompt, source, compiled graph, and runtime
evidence remain under the output directory. Model reasoning is not saved in the report.
Token usage is retained when `agy` supplies it; unavailable usage is null, not zero.

Final correctness includes a paired exact test over discordant DSL/JSON results. A small
pilot is descriptive: repeated trials of four task families are not broad evidence of
superiority. A tie means the pilot has not established a quality benefit. Authoring time
and source size are secondary measures and do not substitute for correctness. Increase
task diversity and the preregistered sample count before making a general quality claim.

Only capability-matched cases belong in the comparison. For example, the current DSL
exposes `top_k` only in scored lanes while playbook IR accepts it; that mismatch is excluded
by using the same frozen selection command in both representations.
