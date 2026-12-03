#!/usr/bin/env python3
"""Capture resolved merge trees as patch data that survives a run restart."""

import base64
import json
import os
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parent


def load_prepared() -> dict:
    path = ROOT / "inputs" / "prepare" / "PREPARED.json"
    if not path.is_file():
        path = ROOT / "PREPARED.json"
    return json.loads(path.read_text())


def run(*args: str, cwd: Path) -> subprocess.CompletedProcess:
    env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
    proc = subprocess.run(args, cwd=cwd, env=env, text=True, capture_output=True)
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args[:3])} failed: {proc.stderr.strip()[-800:]}")
    return proc


def capture(entry: dict) -> tuple[str, str]:
    repo = ROOT / "repos" / entry["directory"]
    branch = entry["branch"]
    current = run("git", "rev-parse", "--abbrev-ref", "HEAD", cwd=repo).stdout.strip()
    head = run("git", "rev-parse", "HEAD", cwd=repo).stdout.strip()
    merge_head = run("git", "rev-parse", "MERGE_HEAD", cwd=repo).stdout.strip()
    unmerged = run("git", "diff", "--name-only", "--diff-filter=U", cwd=repo).stdout.strip()
    unstaged = run("git", "diff", "--name-only", cwd=repo).stdout.strip()

    if current != branch:
        raise RuntimeError(f"{entry['name']} is on {current}, not {branch}")
    if head != entry["target_sha"]:
        raise RuntimeError(f"{entry['name']} HEAD is {head}, not {entry['target_sha']}")
    if merge_head != entry["upstream_sha"]:
        raise RuntimeError(f"{entry['name']} MERGE_HEAD is {merge_head}")
    if unmerged:
        raise RuntimeError(f"{entry['name']} has unmerged files: {unmerged}")
    if unstaged:
        raise RuntimeError(f"{entry['name']} has unstaged files: {unstaged}")

    patch = run("git", "diff", "--binary", entry["target_sha"], cwd=repo).stdout
    return entry["name"], base64.b64encode(patch.encode()).decode()


def main() -> int:
    prepared = load_prepared()
    merged = json.loads((ROOT / "PLAN_TASK_RESULT.json").read_text())
    pending = set(merged["pending"])
    state = dict(
        capture(entry) for entry in prepared["repositories"] if entry["name"] in pending
    )
    (ROOT / "MERGE_STATE.json").write_text(json.dumps(state, indent=2) + "\n")
    print(json.dumps(sorted(state)))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"capture failed: {error}", file=sys.stderr)
        raise SystemExit(1)
