# ci-daily-sweep

A daily sweep of a public Buildkite pipeline. It lists failed builds that match a query, fans
out one isolated agent per build, and reports which failures are code defects with a patch and
which are infrastructure.

The defaults are the vLLM nightly CI:
<https://buildkite.com/vllm/ci/builds?created_from_days=7&query=nightly>.

```sh
crucible plan run --manifest examples/ci-daily-sweep/crucible.toml \
  --param org=vllm --param pipeline=ci --param query=nightly \
  --max-cost 20 --max-time 3h
```

## The shape

`sweep` reads the public builds page, confirms each candidate through its `.json`, drops
anything created before `since`, and emits the newest `max_runs` build numbers. `fix` maps one
isolated agent over that list: it pulls the build's failed jobs and their logs from the public
`/data/jobs` and `/log` feeds, separates infrastructure failures from code failures, checks out
the commit from `repo`, reproduces what a CPU sandbox can, and writes `REPORT.md` plus
`PATCH.diff`. `report` folds the instances into one `REPORT.md` and a combined `PATCHES.diff`.

`fix` is advisory and isolated: a build it cannot explain does not invalidate the sweep, and
its file changes are discarded. On a scheduled run the `since` cursor keeps each firing to
builds newer than the last one it handled.

## Public pages only

The pack needs no credential. The vLLM CI builds page, per-build `.json`, `/data/jobs`,
`/data/steps`, and `/data/.../jobs/<uuid>/log` are all public for a public pipeline. The
documented REST API at `api.buildkite.com` requires a token and is not used. A private pipeline
would need one.
