# Publishing a release

Bump package versions and lockfiles, then build the release packages once:

```sh
gh workflow run release.yml --ref main -f version=v0.10.0
```

The five build jobs retain their packages and checksums for 30 days. Each artifact records
its source commit, release tag, platform, and file hashes. The version must match the
workspace package version. A build from a branch can be promoted after that source commit
has merged into `main`.

After the whole build run succeeds, publish its retained artifacts:

```sh
python3 scripts/release_artifacts.py promote \
  --run RUN_ID --tag v0.10.0 --notes /path/to/release-notes.md
```

Promotion checks the run's repository, workflow, event, result, and source ancestry before
creating a tag. It requires all five platform artifacts, matching provenance, and valid
package checksums. It uploads the original files to a draft, verifies the uploaded hashes,
then publishes the release. Existing tags must identify the same commit; existing assets
must match the selected build. Repeating a completed promotion verifies it without
replacing published files.

Tag pushes do not run the release package build again. They still trigger the separate
container image workflow. The controller's `latest` image continues to track `main`;
GitHub release publication does not gate deployments following that image.

Nightly builds keep their rolling prerelease behavior. An explicit `tag` input to the
Release workflow rebuilds and uploads assets for an existing tag when a backfill is needed.
