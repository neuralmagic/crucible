#!/usr/bin/env python3
"""Clone and fetch the repositories selected for one sync run."""

import json
import os
import re
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parent


def params() -> dict:
    path = os.environ.get("CRUCIBLE_INPUTS_FILE")
    if path:
        return json.loads(Path(path).read_text())["params"]
    return {"repository": "all"}


def run(*args: str, cwd: Path | None = None, check: bool = True) -> subprocess.CompletedProcess:
    env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
    proc = subprocess.run(args, cwd=cwd, env=env, text=True, capture_output=True)
    if check and proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip()
        raise RuntimeError(f"git {' '.join(args[:3])} failed ({proc.returncode}): {detail[-800:]}")
    return proc


def remote_url(repo: str) -> str:
    return f"https://github.com/{repo}.git"


def prepare_repo(repo: dict) -> dict:
    path = ROOT / "repos" / repo["directory"]
    if not path.joinpath(".git").exists():
        run("git", "clone", remote_url(repo["target_repo"]), str(path))

    if run("git", "remote", "get-url", "upstream", cwd=path, check=False).returncode == 0:
        run("git", "remote", "set-url", "upstream", remote_url(repo["upstream_repo"]), cwd=path)
    else:
        run("git", "remote", "add", "upstream", remote_url(repo["upstream_repo"]), cwd=path)
    run("git", "remote", "set-url", "origin", remote_url(repo["target_repo"]), cwd=path)
    run("git", "fetch", "--no-tags", "origin", "main", cwd=path)
    run("git", "fetch", "--no-tags", "upstream", "main", cwd=path)
    run("git", "checkout", "-f", "main", cwd=path)
    run("git", "reset", "--hard", "origin/main", cwd=path)
    run("git", "clean", "-fdx", cwd=path)

    target_sha = run("git", "rev-parse", "origin/main", cwd=path).stdout.strip()
    upstream_sha = run("git", "rev-parse", "upstream/main", cwd=path).stdout.strip()
    short_sha = run("git", "rev-parse", "--short", upstream_sha, cwd=path).stdout.strip()
    count = int(run("git", "rev-list", "--count", "origin/main..upstream/main", cwd=path).stdout)
    run_name = os.environ.get("CRUCIBLE_RUN_NAME", "run")
    suffix = re.sub(r"[^A-Za-z0-9._-]+", "-", run_name).strip(".-")[:40] or "run"

    return {
        **repo,
        "target_sha": target_sha,
        "upstream_sha": upstream_sha,
        "short_sha": short_sha,
        "branch": f"sync/upstream-{short_sha}-{suffix}",
        "commit_count": count,
    }


def main() -> int:
    selected = params()["repository"]
    repos = json.loads((ROOT / "repos.json").read_text())
    if selected == "all":
        chosen = [repo for repo in repos if repo["nightly"]]
    else:
        chosen = [repo for repo in repos if repo["name"] == selected]
        if not chosen:
            names = ", ".join(repo["name"] for repo in repos)
            raise RuntimeError(f"unknown repository {selected!r}; choose one of: {names}")

    prepared = [prepare_repo(repo) for repo in chosen]
    pending = [repo["name"] for repo in prepared if repo["commit_count"] > 0]
    up_to_date = [repo["name"] for repo in prepared if repo["commit_count"] == 0]
    result = {"repositories": prepared, "pending": pending, "up_to_date": up_to_date}
    (ROOT / "PREPARED.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"prepare failed: {error}", file=sys.stderr)
        raise SystemExit(1)
