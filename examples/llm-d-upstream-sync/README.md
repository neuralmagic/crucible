# llm-d upstream sync

This playbook moves the nightly `opendatahub-io` (ODH) upstream-sync job from one workstation to Crucible. It prepares fresh target checkouts, lets a GLM-backed Claude agent resolve the merges, then signs and publishes through Crucible-owned credentials.

In this playbook, ODH means the `opendatahub-io` GitHub organization, and RHDS means the
`red-hat-data-services` GitHub organization.

## Flow

| Step | Task type | Implementation | What it does |
| --- | --- | --- | --- |
| 1 | `prepare` command | `prepare.py` | Clones each ODH target repository, adds its upstream remote, fetches both `main` refs, and records the exact SHAs. |
| 2 | `resolve-merges` skill | `skills/llm-d-upstream-sync/SKILL.md` | The agent recreates missing checkouts, resolves each merge, and uses `capture-merges.py` inside OpenShell to write `MERGE_REPORT.md` and `MERGE_STATE.json`. |
| 3 | `post-merges` command | `post-merges.py` | Re-clones each target, applies the captured patch, restores protected files, signs the merge, pushes, and opens PRs through `crucible-git`. |
| 4 | `publish-report` report | `reports/slack.md.j2` | Sends the run verdict and task states to the controller-owned Slack destination and calls out `@llm-d-ic`. |

`dry_run` defaults to `true`. A dry run still resolves, signs, and verifies every merge inside
the disposable run workspace. It makes no GitHub write.

## Required setup

- Enable `[git]` on the dispatch cluster in the Crucible deployment profile.
- Register a minted `github-app/opendatahub-io` secret and bind it to this playbook at
  `/var/run/crucible-git/token`. The controller's GitHub App must be installed on the target
  ODH repositories with repository contents and pull-request write access.
- Create a bot signing key:
  `ssh-keygen -t ed25519 -C odh-upstream-sync -f ./odh-upstream-sync-signing-key -N ""`.
  Add `odh-upstream-sync-signing-key.pub` to the GitHub account matching `commit_name` and `commit_email` as a **signing key**, not an authentication key.
- Register the private key as a broker-only file secret named `sync-commit-signing-key`:
  `crux secret-create sync-commit-signing-key --kind file < ./odh-upstream-sync-signing-key`.
  Bind that secret to this playbook with file projection `/run/secrets/sync-commit-signing-key` and declared name `sync-commit-signing-key`.
- Register a Messages provider that serves `rits/zai-org/glm-5-3`.
- Make the pinned `quay.io/crucible-ai/sandbox-omnibus` digest pullable by the loop pod.
- Configure the deployment profile's `SLACK_WEBHOOK_URL` with an incoming webhook for channel
  `C09HYSPUTKR` (`https://redhat.enterprise.slack.com/archives/C09HYSPUTKR`). The channel page URL
  identifies the destination but is not the webhook credential. The report is required, so a
  missing or failed webhook makes the run fail.

The GitHub App token stays only in `crucible-git`. The signing key stays only in the loop container. The model sandbox receives neither credential;
it gets Git, Go, Rust, and Python. Read-only Go proxy and Cargo registry access lets the agent
regenerate dependency metadata. Go commands that need the version declared by `go.mod` use
`GOTOOLCHAIN=auto`.

The output bound is seven pull requests on `opendatahub-io/*`. `crucible-git` enforces that bound for branch pushes, PR creation, and PR edits.

## Run

```sh
crucible check --manifest examples/llm-d-upstream-sync/crucible.toml
crucible plan run --manifest examples/llm-d-upstream-sync/crucible.toml --max-cost 5 --max-time 2h
```

## Tests

Run the focused unit tests from the repository root:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover --start-directory examples/llm-d-upstream-sync --pattern 'test_*.py' --verbose
```

`test_post_merges.py` tests the deterministic guards in `post-merges.py`:

- the merge task cannot omit or invent repositories;
- repositories reported as failed cannot be published;
- captured patches must match successful prepared repositories;
- an existing PR is reused only when its tree matches the newly signed merge;
- protected files keep the target version, including target absence;
- normal separator lines are not treated as conflict markers, and Git errors fail closed.

`test_capture_merges.py` checks that a resumed run reads the staged prepare output. These tests are
local and do not call GitHub or run the model.

## Controller triggers

### Import and register

1. Open **Playbooks → Import**.
2. Enter Repo `neuralmagic/crucible` and Ref `main`.
3. Click **Fetch packs**.
4. Select `examples/llm-d-upstream-sync`.
5. Complete the import review and register the pack as an admin.

### Bind secrets

1. Generate the signing key outside the UI:

   ```sh
   ssh-keygen -t ed25519 -C odh-upstream-sync -f ./odh-upstream-sync-signing-key -N ""
   ```

2. Add `odh-upstream-sync-signing-key.pub` to the bot GitHub account as a **signing key**.
3. Open **Secrets → Register**.
4. Register `sync-commit-signing-key`:
   - Kind: `file`
   - Visibility: `broker-only`
   - Source: `value`
   - Value: contents of the private key file
5. Open the secret, add a binding:
   - Scope: `playbook`
   - Scope id: the registered playbook id
   - Declared name: `sync-commit-signing-key`
   - Projection: `file`
   - File path: `/run/secrets/sync-commit-signing-key`
6. Register the GitHub App secret as a minted `github-app` secret for account `opendatahub-io`,
   then bind it to the playbook with declared name `github-app`, file projection, and path `/var/run/crucible-git/token`.

### Daily 06:00 schedule

1. Open **Playbooks** and select the registered playbook.
2. Click **Launch**.
3. Choose **On a schedule**.
4. Set parameters:
   - `repository`: `all`
   - `dry_run`: `false`
   - `commit_name` and `commit_email`: the bot GitHub identity
   - `assignee`: the required GitHub login
5. Set Wall clock: `2h`.
6. Set Cron expression: `0 6 * * *`.
7. Set Time zone: `Europe/Stockholm`.
8. Click **Preview firings** and confirm the times are 06:00 local.
9. Click **Schedule**.
10. Open **Schedules** and confirm the row is live.

For a manual run, choose **Run now**. Keep `dry_run=true` for a safe verification run, or set it to `false` when the run should open PRs.

Set the schedule's cost ceiling to the value your team approves. The example command above uses `5` USD only as a starting point.

`repository=all` selects the seven nightly repositories used by this playbook.

## File map

- `repos.json` — repository names, upstream remotes, and ODH target remotes.
- `prepare.py` — clones and fetches repositories, then records the exact SHAs.
- `capture-merges.py` — serializes resolved patches inside the OpenShell sandbox.
- `skills/llm-d-upstream-sync/SKILL.md` — the merge commands and conflict-resolution rules. There is no `merge.py` because conflict resolution is the agent task.
- `post-merges.py` — validates captured patches, rebuilds and signs merges, and publishes PRs when
  enabled.
- `reports/slack.md.j2` — formats the daily Slack notification for `@llm-d-ic`.
- `test_capture_merges.py` — unit tests for restart-safe patch capture.
- `test_post_merges.py` — unit tests for the deterministic post-merge guards.
