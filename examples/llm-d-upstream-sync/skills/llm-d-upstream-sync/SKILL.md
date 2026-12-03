---
name: llm-d-upstream-sync
description: Merge pending upstream llm-d commits into opendatahub-io target repositories without publishing.
---

# Merge upstream llm-d repositories

ODH means the `opendatahub-io` GitHub organization. RHDS means the
`red-hat-data-services` GitHub organization.

You are running unattended. Do not ask questions. You are given `repository` and `dry_run`.
Read `inputs/prepare/PREPARED.json`, falling back to `PREPARED.json` in an uninterrupted run,
and process every repository in its `pending` list sequentially. A repository in `up_to_date`
needs no work.

You must not push, open a pull request, edit GitHub, commit, or sign anything. The later `post-merges` command owns those operations
and the credentials they need. `dry_run` does not change your merge work; `post-merges` decides whether GitHub is written.

## Merge one repository

For each pending repository:

1. Create `repos/`, then recreate `repos/<directory>` from the target repository if its `.git`
   directory is absent.
2. Set `origin` and `upstream` to the recorded target and upstream repositories, then fetch both
   `main` branches without tags.
3. Reset the checkout and index to `target_sha`, remove untracked files, and verify
   `upstream_sha` is present.
4. Create the repository's recorded `branch` value with `git checkout -B`.
5. Run `git merge --no-ff --no-commit -m "Sync upstream <upstream_repo> <short_sha>" <upstream_sha>`.
6. Resolve conflicts using the rules below.
7. Run `git add -A`.
8. Verify both checks pass:
   - `git diff --name-only --diff-filter=U` prints nothing.
   - `git grep -nE '^(<{7}|>{7})( |$)'` prints nothing.
9. Leave the merge staged and in progress. Do not run `git commit`.

If a conflict cannot be resolved by these rules, run `git merge --abort`, return to `main`,
and record that repository as failed with the conflicting paths and a short reason.

## Conflict rules

Protected files always keep the target `main` version:

- `.tekton/*.yaml`
- `Dockerfile*konflux*`
- `OWNERS*`
- `CODEOWNERS*`

### Downstream security requirements

The ODH target is a product branch. Treat target-only security, compliance, and platform changes as requirements even when upstream has no equivalent. Check every upstream change to security-sensitive build, dependency, image, deployment, and runtime files; do not limit this review to files with Git conflicts.

Preserve downstream requirements such as FIPS-compatible cryptography and dependencies, UBI or PQC-enabled base and builder images, approved image digests, security hardening, and OpenShift namespace or permission boundaries. Integrate upstream changes around those requirements; do not
replace them with upstream defaults merely because upstream does not need them. If the downstream intent cannot be preserved confidently, abort that repository and report the affected paths and requirement.

### Dependency metadata

When a merge changes a dependency manifest, regenerate its tracked derived files with the repository's existing toolchain before staging the merge:

- A `Cargo.toml` change requires the tracked `Cargo.lock` to be regenerated.
- A `go.mod` change requires `GOTOOLCHAIN=auto go mod tidy` so Go can download the declared
  toolchain and keep `go.sum` and `go.mod` consistent.
- For another ecosystem, use the repository's existing generator for its tracked lock, checksum, or derived dependency files.

Stage the manifest and every regenerated file. Do not hand-edit generated dependency files or run a broad dependency upgrade. Preserve downstream version and security pins unless the merged manifest requires a change. If the required tool is unavailable, generation fails, or the result
drops a downstream pin, abort that repository and report the affected files and reason.

### Toolchain compatibility

When a dependency manifest or build image changes, verify that every build path still supplies a compatible toolchain. Check Dockerfile builder stages, Konflux Dockerfiles, CI workflows, and build scripts, including files that merged without conflicts.

- For each `go.mod`, compare its `go` directive and any `toolchain` directive with every Go builder version. A builder must not be older than the required version. Do not rely on automatic toolchain download unless that build path explicitly enables and can reach it.
- For Rust, compare `rust-version` in Cargo manifests and `rust-toolchain.toml` with every Rust builder.
- For another ecosystem, compare its declared minimum toolchain with every builder that compiles it.

If a protected downstream builder is too old, do not lower the manifest requirement or modify the protected file. Abort that repository and report the required version, available version, and affected paths.

Repository-specific rules:

- `llm-d-router`: every conflicted `Dockerfile*` whose basename does not contain `konflux` takes the upstream version. Correct nearby image-tag comments so they match the actual tag.
- `llm-d-batch-gateway`: in `charts/batch-gateway/tests/deployment_test.yaml`, keep the target `quay.io/opendatahub` processor image and use upstream's
  `templates/processor-statefulset.yaml` path. In every `go.mod` conflict, preserve target version and security pins that upstream source does not require changing, include dependency changes required by upstream source, then apply the dependency metadata rules above.
- `llm-d-kv-cache`: take the exact upstream version of
  `.github/workflows/ci-examples.yaml` when it conflicts.
- `modelexpress`: apply the downstream security rule to its OpenSSL, FIPS, digest, and namespace isolation choices.

Do not run tests. Do not delete or weaken a guard, gate, bound, or policy check to make a merge succeed.

## Output

Write `MERGE_REPORT.md` in the workspace root. Give one section per repository with the upstream SHA, target SHA, pending commit count, resolved conflict paths, and the final status.

Write `PLAN_TASK_RESULT.json` in the workspace root, exactly this shape:

```json
{
  "pending": ["repository names left staged for finishing"],
  "up_to_date": ["repository names already up to date"],
  "failed": ["repository names that failed"],
  "failures": [
    {"repository": "repository name", "reason": "short reason with conflicting paths"}
  ]
}
```

Use empty arrays when a field has no entries. A repository is either in `pending`, `up_to_date`, or `failed`; it must not appear in two lists.

After writing both output files, run `python3 capture-merges.py`. The command must succeed and
write `MERGE_STATE.json`; otherwise the task is incomplete.
