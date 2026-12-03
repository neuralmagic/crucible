#!/usr/bin/env python3
"""Rebuild, sign, and publish captured merge patches."""

import base64
import datetime
import fnmatch
import json
import os
import posixpath
import shutil
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parent
SIGNING_KEY = Path("/run/secrets/sync-commit-signing-key")
CONFLICT_MARKER = r"^(<{7}|>{7})( |$)"


def run(
    *args: str,
    cwd: Path | None = None,
    check: bool = True,
    input: str | None = None,
) -> subprocess.CompletedProcess:
    env = {
        **os.environ,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    proc = subprocess.run(
        args,
        cwd=cwd,
        env=env,
        text=True,
        capture_output=True,
        input=input,
    )
    if check and proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip()
        raise RuntimeError(f"{' '.join(args[:3])} failed ({proc.returncode}): {detail[-800:]}")
    return proc


def grep_matches(result: subprocess.CompletedProcess) -> str:
    if result.returncode == 0:
        return result.stdout.strip()
    if result.returncode == 1:
        return ""
    detail = result.stderr.strip() or result.stdout.strip()
    raise RuntimeError(f"git grep failed ({result.returncode}): {detail[-800:]}")


def inputs() -> dict:
    path = os.environ.get("CRUCIBLE_INPUTS_FILE")
    if not path:
        raise RuntimeError("CRUCIBLE_INPUTS_FILE is not set")
    return json.loads(Path(path).read_text())


def failure(repository: str, reason: str) -> dict:
    return {"repository": repository, "reason": reason}


def reported_failed_names(merged: dict) -> set[str]:
    names = set(merged.get("failed", []))
    names.update(item.get("repository") for item in merged.get("failures", []))
    return {name for name in names if isinstance(name, str)}


def validate_merge(prepared: dict, merged: dict) -> list[dict]:
    expected = set(prepared["pending"])
    pending = set(merged.get("pending", []))
    up_to_date = set(merged.get("up_to_date", []))
    failed = reported_failed_names(merged)

    result = []
    for item in merged.get("failures", []):
        result.append(failure(item.get("repository", "unknown"), item.get("reason", "no reason")))
    for name in sorted(pending - expected):
        result.append(failure(name, "the merge task reported an unprepared repository"))
    for name in sorted(pending & failed):
        result.append(
            failure(name, "the merge task reported the repository as both pending and failed")
        )
    for name in sorted(expected - pending - failed):
        result.append(failure(name, "the merge task reported no result"))
    if up_to_date != set(prepared["up_to_date"]):
        result.append(failure("merge", "the up-to-date repositories changed during the merge"))
    return result


def load_state() -> dict:
    path = ROOT / "inputs" / "resolve-merges" / "MERGE_STATE.json"
    if not path.is_file():
        path = ROOT / "MERGE_STATE.json"
    return json.loads(path.read_text())


def validate_state(state: dict, merged: dict, prepared: dict) -> list[dict]:
    if not isinstance(state, dict):
        return [failure("capture", "captured merge state is not an object")]
    names = set(state)
    pending = set(merged.get("pending", []))
    if names != pending:
        return [failure("capture", "captured repositories do not match successful merges")]
    prepared_names = {entry["name"] for entry in prepared["repositories"]}
    if not names <= prepared_names:
        return [failure("capture", "captured repository is absent from prepare output")]
    return [
        failure(name, "captured repository patch is not text")
        for name, patch in state.items()
        if not isinstance(patch, str)
    ]


def publishable_names(state: dict, merged: dict) -> set[str]:
    return set(state) - reported_failed_names(merged)


def protected_file(path: str) -> bool:
    basename = posixpath.basename(path)
    return (
        fnmatch.fnmatch(path, ".tekton/*.yaml")
        or fnmatch.fnmatch(basename, "Dockerfile*konflux*")
        or fnmatch.fnmatch(basename, "OWNERS*")
        or fnmatch.fnmatch(basename, "CODEOWNERS*")
    )


def restore_protected_files(entry: dict, path: Path) -> None:
    changed = run("git", "diff", "--name-only", entry["target_sha"], cwd=path).stdout.splitlines()
    for file in changed:
        if protected_file(file):
            exists = run(
                "git",
                "ls-tree",
                "-z",
                "--name-only",
                entry["target_sha"],
                "--",
                file,
                cwd=path,
            ).stdout
            if exists:
                run("git", "checkout", entry["target_sha"], "--", file, cwd=path)
                run("git", "add", "--", file, cwd=path)
            else:
                run("git", "rm", "-f", "--ignore-unmatch", "--", file, cwd=path)


def clone_repo(entry: dict) -> Path:
    path = ROOT / "post-merges-repos" / entry["directory"]
    if path.exists():
        shutil.rmtree(path)
    run("git", "clone", f"https://github.com/{entry['target_repo']}.git", str(path))
    run(
        "git",
        "remote",
        "add",
        "upstream",
        f"https://github.com/{entry['upstream_repo']}.git",
        cwd=path,
    )
    run("git", "fetch", "--no-tags", "upstream", "main", cwd=path)
    run("git", "checkout", entry["target_sha"], cwd=path)
    return path


def apply_patch(entry: dict, path: Path) -> None:
    patch = base64.b64decode(entry["patch"]).decode()
    if patch:
        run("git", "apply", "--binary", "--index", cwd=path, input=patch)
    else:
        run("git", "add", "-A", cwd=path)


def write_merge_state(entry: dict, path: Path) -> None:
    git_dir = path / ".git"
    if git_dir.is_symlink() or not git_dir.is_dir():
        raise RuntimeError(f"{git_dir} is not a repository directory")
    (git_dir / "MERGE_HEAD").write_text(entry["upstream_sha"] + "\n")
    (git_dir / "MERGE_MSG").write_text(
        f"Sync upstream {entry['upstream_repo']} {entry['short_sha']}\n\n"
        f"Merge {entry['upstream_sha']} into {entry['target_sha']}.\n"
    )


def sign_commit(entry: dict, path: Path, params: dict) -> None:
    run(
        "git",
        "-c",
        f"user.name={params['commit_name']}",
        "-c",
        f"user.email={params['commit_email']}",
        "-c",
        "gpg.format=ssh",
        "-c",
        f"user.signingkey={SIGNING_KEY}",
        "-c",
        "gpg.ssh.program=/usr/bin/ssh-keygen",
        "-c",
        "core.hooksPath=/nonexistent",
        "commit",
        "-S",
        "-s",
        "--no-edit",
        cwd=path,
    )
    parents = run("git", "rev-list", "--parents", "-n", "1", "HEAD", cwd=path).stdout.split()
    if len(parents) != 3 or parents[1] != entry["target_sha"] or parents[2] != entry["upstream_sha"]:
        raise RuntimeError(f"unexpected merge parents: {' '.join(parents)}")
    markers = grep_matches(
        run(
            "git",
            "grep",
            "-nE",
            CONFLICT_MARKER,
            "HEAD",
            "--",
            cwd=path,
            check=False,
        )
    )
    if markers:
        raise RuntimeError(f"conflict markers remain: {markers[:800]}")


def pr_candidate(entry: dict, item: dict) -> bool:
    head = item.get("head") or {}
    head_repo = (head.get("repo") or {}).get("full_name")
    head_ref = head.get("ref")
    if head_repo != entry["target_repo"]:
        return False
    if not isinstance(head_ref, str) or not head_ref.startswith(
        f"sync/upstream-{entry['short_sha']}-"
    ):
        return False
    return f"commit/{entry['upstream_sha']}" in (item.get("body") or "")


def same_tree(path: Path, left: str, right: str) -> bool:
    left_tree = run("git", "rev-parse", f"{left}^{{tree}}", cwd=path).stdout.strip()
    right_tree = run("git", "rev-parse", f"{right}^{{tree}}", cwd=path).stdout.strip()
    return left_tree == right_tree


def existing_pr(entry: dict, path: Path) -> str:
    output = run(
        "gh",
        "api",
        f"repos/{entry['target_repo']}/pulls?state=open&base=main&per_page=100",
    ).stdout
    for item in json.loads(output or "[]"):
        if not pr_candidate(entry, item):
            continue
        head_sha = item.get("head", {}).get("sha")
        if not head_sha:
            continue
        run("git", "fetch", "--no-tags", "origin", head_sha, cwd=path)
        if (
            run(
                "git",
                "merge-base",
                "--is-ancestor",
                entry["target_sha"],
                head_sha,
                cwd=path,
                check=False,
            ).returncode
            == 0
            and run(
                "git",
                "merge-base",
                "--is-ancestor",
                entry["upstream_sha"],
                head_sha,
                cwd=path,
                check=False,
            ).returncode
            == 0
            and same_tree(path, "HEAD", head_sha)
        ):
            return item["html_url"]
    return ""


def open_pr(entry: dict, branch: str, params: dict) -> str:
    date = datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%d")
    title = entry.get("pr_title") or (
        f"[sync] upstream {entry['upstream_repo']} {entry['short_sha']} [{date}]"
    )
    body = (
        f"Syncs {entry['upstream_repo']} main into {entry['target_repo']} main.\n\n"
        f"Upstream commit: https://github.com/{entry['upstream_repo']}/commit/{entry['upstream_sha']}"
    )
    created = json.loads(
        run(
            "gh",
            "api",
            f"repos/{entry['target_repo']}/pulls",
            "--method",
            "POST",
            "-f",
            f"title={title}",
            "-f",
            f"body={body}",
            "-f",
            f"head={branch}",
            "-f",
            "base=main",
        ).stdout
    )
    url = created["html_url"]
    if params["assignee"]:
        run("gh", "pr", "edit", url, "--add-assignee", params["assignee"])
    return url


def main() -> int:
    task_inputs = inputs()
    params = task_inputs["params"]
    prepared = task_inputs["prepare"]
    merged = task_inputs["resolve-merges"]
    state = load_state()
    state_failures = validate_state(state, merged, prepared)
    failures = validate_merge(prepared, merged) + state_failures
    entries = {entry["name"]: entry for entry in prepared["repositories"]}
    prs = []
    published = 0

    pending = [] if state_failures else sorted(publishable_names(state, merged))
    if pending and not SIGNING_KEY.is_file():
        failures.append(failure("signing", "the sync-commit-signing-key secret is not bound"))
        pending = []
    if pending and not params["commit_name"]:
        failures.append(failure("signing", "commit_name is empty"))
        pending = []
    if pending and not params["commit_email"]:
        failures.append(failure("signing", "commit_email is empty"))
        pending = []

    for name in pending:
        entry = {**entries[name], "patch": state[name]}
        try:
            path = clone_repo(entry)
            apply_patch(entry, path)
            restore_protected_files(entry, path)
            write_merge_state(entry, path)
            sign_commit(entry, path, params)
            if params["dry_run"]:
                continue

            url = existing_pr(entry, path)
            if not url:
                run("git", "push", "origin", f"HEAD:refs/heads/{entry['branch']}", cwd=path)
                url = open_pr(entry, entry["branch"], params)
                published += 1
            prs.append(url)
        except Exception as error:
            failures.append(failure(name, str(error)))

    result = {
        "prs": prs,
        "published": published,
        "dry_run": params["dry_run"],
        "failed": failures,
    }
    print(json.dumps(result))
    return 1 if failures else 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"post-merges failed: {error}", file=sys.stderr)
        raise SystemExit(1)
