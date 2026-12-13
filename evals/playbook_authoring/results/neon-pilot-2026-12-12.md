# Neon authoring pilot: December 12, 2026

Direct workflow JSON did not improve measured playbook quality in this pilot. Both
formats passed every case on the first attempt. This small experiment reached a ceiling;
it establishes neither superiority nor equivalence on harder tasks.

| Measure | Starlark DSL | Workflow JSON |
| --- | ---: | ---: |
| First-pass valid | 8/8 | 8/8 |
| First-pass correct | 8/8 | 8/8 |
| Repairs used | 0 | 0 |
| Total authoring time | 362.97 seconds | 291.94 seconds |
| Total source size | 5,138 bytes | 8,935 bytes |

The model was `gemini-4-neon-high` with high effort. Four task families each had two
independent authoring trials per format and two runtime scenarios: mapped blocks with
typed exports, nested loops with cleanup, nested failure handlers, and conditional joins.
All 16 generated sources passed 32 engine runs and 208 requirement checks. There were no
discordant correctness pairs; the paired exact test returned p = 1.

Authoring time was lower for JSON in this run, but caching and runtime variance prevent
a speed claim. JSON source was larger. Neither observation establishes better quality.
The frozen commands isolate graph construction and control flow; the evaluation does
not measure command implementation, prompt quality, or open-ended workflow design.

The [machine-readable evidence](neon-pilot-2026-12-12.json) includes every generated
source, per-requirement results, prompt hashes, provider-reported usage, oracle hashes,
and the evaluated executable hash. Saved graphs and runtime logs were audited against
the written requirements, including an explicit required-failure-chain check added
during the audit; no sample outcome changed. Reference solutions pass, and deliberately
incorrect reference graphs fail. The [harness instructions](../README.md) describe how
to repeat the comparison.

Keep JSON as an optional authoring interface. Before claiming better agent playbooks,
preregister a larger, more diverse comparison with harder graph compositions, repair
tasks, and open-ended authoring evaluated against independent acceptance criteria.
