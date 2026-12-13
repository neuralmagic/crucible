# Git-Backed Drafts (Agent & API Guide)

Every Crucible playbook draft is backed by a git object and ref store in Postgres and exposed over Git Smart HTTP. Agents and operators can author drafts either with standard `git` commands or with the existing Studio / MCP APIs — both read and write the same commit history.

## Clone URL & Authentication

Each draft `<draft_id>` is served at:

```text
<controller-url>/git/drafts/<draft_id>.git
```

The `.git` suffix is optional. Authentication uses the same `crk_...` API key as `/mcp` and `/api`, enforcing the draft's `Read` (clone/fetch) and `Write` (push) authorization rules:

- **Bearer header** (recommended in scripts and agent sandboxes):
  ```sh
  GIT_CONFIG_COUNT=1 \
  GIT_CONFIG_KEY_0=http.https://crucible.example.com/.extraHeader \
  GIT_CONFIG_VALUE_0="Authorization: Bearer $CONTROLLER_API_TOKEN" \
    git clone https://crucible.example.com/git/drafts/my-pack.git
  ```
- **HTTP Basic Auth**: configure a Git credential helper with any username and the API key as its password. Keep the clone URL free of credentials; never put the key in command arguments.
- **Local dev mode**: when the controller runs with no OIDC issuer and no `CONTROLLER_API_TOKEN`, loopback requests authenticate as the local dev identity with no extra header required.

## Smart HTTP Endpoints

| Method | Path | Required permission |
| --- | --- | --- |
| `GET` | `/git/drafts/{id}.git/info/refs?service=git-upload-pack` | Draft `Read` |
| `POST` | `/git/drafts/{id}.git/git-upload-pack` | Draft `Read` |
| `GET` | `/git/drafts/{id}.git/info/refs?service=git-receive-pack` | Draft `Write` |
| `POST` | `/git/drafts/{id}.git/git-receive-pack` | Draft `Write` |

Dumb HTTP (`info/refs` without `?service=...`) is rejected with `400`.

## Push Semantics & Diagnostics

When you `git push` to a draft:

1. **Force-push policy**:
   - `refs/heads/main` is protected: non-fast-forward updates and branch deletion are rejected. Rebase with `git pull --rebase` and push again.
   - Any other branch (`refs/heads/<feature>`) allows force-push and deletion.
   - Only `refs/heads/*` and `refs/tags/*` may be pushed.
2. **Pack invariants (fail-closed)**:
   - At least 1 file, at most 128 files.
   - Each push may introduce at most 128 commits, 16,384 Git objects, and 64 MiB of expanded object content.
   - A draft may have at most 256 refs.
   - Tree extraction is bounded to 16,384 entries and 64 nested directories.
   - At most 512 KiB per file, at most 900 KiB gzipped delivery tarball.
   - No symlinks, no git submodules, no paths containing `state`, `.git`, or `workspace` segments.
   - A push violating any invariant is refused with `remote: crucible: refused <ref>: <reason>` and nothing is written.
3. **Compile & sideband diagnostics**:
   - Every newly introduced commit is validated and compiled by the controller's pinned engine and stored under its `tree1:` digest.
   - A commit that fails to compile is still saved (matching Studio save semantics) so you can iterate.
   - Compile diagnostics are printed directly in `git push` output:
     ```text
     remote: crucible: main saved with 1 diagnostic(s):
     remote:   workflow.star:4:1: ...
     ```
     When a push compiles cleanly:
     ```text
     remote: crucible: main compiled cleanly (tree1:...)
     ```

## Interop with Studio & MCP

- Every save in the Studio UI or via `crucible_draft_save` creates a git commit on `refs/heads/main` and advances the version counter.
- Every `git push` to `refs/heads/main` appends a `playbook_draft_versions` row so Studio history, diffs, previews, and `draft_head` schedules see it immediately.
- Existing drafts created before git support are lazily backfilled into a linear commit history on `main` on their first git access or save.

## Desktop working copies

Pull clones a new working copy or fast-forwards the checked-out branch. It refuses to overwrite local edits, untracked files, local commits that are absent from the controller, or an existing non-Git directory. Move a legacy working directory aside before cloning it, then copy any edits into the new clone.

Save commits the working tree and pushes the checked-out branch. Configure your Git author name and email first. A refused push preserves the local commit for reconciliation in your editor or terminal. Git operations are unavailable while acting as another identity. The desktop launch form currently targets `main`; use the branch-aware draft API to launch another branch.
