# Watchdog local demo

Run the development watchdog against a real controller on this machine. No cluster, no model
credential, and no cluster identity: the controller uses its embedded Postgres and the local
playbook executor, and a scripted OpenAI-compatible provider stands in for the repair model.

```sh
just watchdog-local
```

The recipe builds the UI, engine, controller, and `crux`, starts the controller on
<http://127.0.0.1:18870>, registers the scripted provider, seeds the draft `watchdog-demo`
with a pack whose only task sleeps, then exits `1`, and launches it with a watchdog. The first run fails;
the watchdog's repair turn replaces `workflow.star`, saves version 3, and relaunches it; the
second run passes. The studio stays up at
<http://127.0.0.1:18870/playbooks/drafts/watchdog-demo> with the panel showing each step,
the failed node, the repair diagnosis, and the stop button.

`just watchdog-local --once` runs the same loop headlessly, prints the activity, and exits `0`
only when the playbook passed. `--attach` launches the draft **without** a watchdog, then
attaches one to the running launch through `POST /api/playbook-runs/{key}/watchdog`; the demo
task sleeps for ten seconds so the launch is still running when the attach lands. The launch
page itself has the same control: open the launch, press "Attach watchdog", watch the panel,
and stop it there. `WATCHDOG_PROMPT` sets the repair guidance shown in the panel and given to every repair turn; the demo defaults to keeping the command task and fixing its output. `--no-build` reuses the binaries and UI bundle built by an earlier run;
`--port` and `--mock-port` move the listeners; `--state` moves the state directory (it is
reset on every start).

The first start downloads the embedded Postgres binaries once into `~/.theseus/postgresql`.
The demo state, including the controller log and the mock provider's log, lives under
`examples/watchdog-local/.state/` and is git-ignored.

## A real model instead of the script

Set both variables and the controller registers that endpoint instead of starting the mock;
the model then proposes the repair from the failing run's evidence:

```sh
WATCHDOG_PROVIDER_URL=http://127.0.0.1:8000/v1 WATCHDOG_MODEL=Qwen/Qwen3-30B-A3B \
    just watchdog-local
```

The endpoint must speak OpenAI Chat Completions and accept an unauthenticated request (the
local provider is registered without a secret). The pack is command-only, so no agent CLI is
involved; only the repair turn calls the model.

## The local workspace agent

`WATCHDOG_LOCAL_CLAUDE` makes the repair a real workspace agent turn through the `claude` CLI
already installed and authenticated on this machine:

```sh
WATCHDOG_LOCAL_CLAUDE=rits/deepseek-ai/DeepSeek-V4.1-Flash-1017 just watchdog-local
```

The controller copies the draft's pack and the failed run's evidence into a scratch
workspace and runs `claude` there with editing and command tools. The agent can edit `pack/`
and run the exact `crucible plan run` command in `RUN.md` to test the redraft; the controller
then saves the changed pack, compiles it, and relaunches it. No provider registration or
credential is needed, and the panel streams the agent's tool calls as it works. This is a
trusted-laptop path: the agent runs on the host with tools, so it is opt-in and local only. A
cluster deployment uses the provider chain.

## What the loop is doing

The controller runs with the `autoresearch` build feature so the watchdog's model-call path is
compiled in, but the autoresearch lane itself is off (`CONTROLLER_AUTORESEARCH` is not set).
The launch pins `watchdog-mock/mock-repair`, so the repair turn resolves the same provider
chain a playbook launch would. The watchdog inherits the launch's single-task params, one
dollar per-run ceiling, and the demo's two-attempt, one-dollar, ten-minute caps. The first
attempt's spend is $0; the repair turn reports $0.01, which is ledgered under `watchdog`.

The studio's Test fire form also has the watchdog toggle, after a save, so a manual launch
can arm one against either provider; the panel is under the form. The launch page has the
attach control for a running (or failed) launch, with the same panel and stop button. A
registry-pinned launch attaches by copying the pack that launch froze into a new draft, so the
repair edits the copy and the production pack is untouched.
