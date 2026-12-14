import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path


class ReleaseError(Exception):
    pass


KINDS = (
    "binaries-linux",
    "binaries-macos",
    "desktop-linux-x86_64",
    "desktop-linux-aarch64",
    "desktop-macos",
)
MANIFEST = "release-manifest.json"


def version(tag):
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        raise ReleaseError(f"invalid release tag {tag!r}; expected vMAJOR.MINOR.PATCH")
    return tag[1:]


def names(kind, tag):
    v = version(tag)
    packages = {
        "binaries-linux": [f"crucible-{tag}-x86_64-unknown-linux-gnu.tar.gz", f"crucible-starlark-{tag}.vsix"],
        "binaries-macos": [f"crucible-{tag}-aarch64-apple-darwin.tar.gz"],
        "desktop-linux-x86_64": [f"crucible-playbooks-{v}-1.fc45.x86_64.rpm"],
        "desktop-linux-aarch64": [f"crucible-playbooks-{v}-1.fc45.aarch64.rpm"],
        "desktop-macos": [f"Crucible-Playbooks-{tag}-aarch64-apple-darwin.zip"],
    }
    if kind not in packages:
        raise ReleaseError(f"unknown release artifact kind {kind!r}")
    return set(packages[kind] + [name + ".sha256" for name in packages[kind]])


def digest(path):
    if path.is_symlink() or not path.is_file():
        raise ReleaseError(f"release asset {path} must be a regular file")
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def command(args, data=None):
    result = subprocess.run(args, input=data, text=True, capture_output=True)
    if result.returncode:
        raise ReleaseError(f"{args[0]} {args[1]} failed: {result.stderr.strip()}")
    return result.stdout


def api(repo, path, data=None):
    args = ["gh", "api", f"repos/{repo}/{path}"]
    if data is not None:
        args += ["--method", "POST", "--input", "-"]
    return json.loads(command(args, json.dumps(data) if data is not None else None))


def check_files(directory, kind, tag):
    expected = names(kind, tag)
    actual = {path.name for path in directory.iterdir()} - {MANIFEST}
    if actual != expected:
        raise ReleaseError(f"{kind} assets differ: missing {sorted(expected - actual)}, unexpected {sorted(actual - expected)}")
    hashes = {name: digest(directory / name) for name in sorted(expected)}
    for name in expected:
        if not name.endswith(".sha256"):
            checksum = (directory / (name + ".sha256")).read_text().strip().split()
            if checksum != [hashes[name], name]:
                raise ReleaseError(f"checksum for {name} does not match its package")
    return hashes


def seal(directory, kind, tag):
    expected = version(tag)
    metadata = json.loads(command(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]))
    versions = [p["version"] for p in metadata["packages"] if p["name"] == "crucible"]
    if versions != [expected]:
        raise ReleaseError(f"release {tag} requires crucible version {expected}, found {versions}")
    commit = command(["git", "rev-parse", "HEAD"]).strip()
    payload = {"schema": 1, "kind": kind, "tag": tag, "commit": commit, "files": check_files(directory, kind, tag)}
    (directory / MANIFEST).write_text(json.dumps(payload, indent=2) + "\n")


def validate_run(run, repo):
    owner = run.get("repository")
    head = run.get("head_repository")
    if (not isinstance(owner, dict) or not isinstance(head, dict)
            or owner.get("full_name") != repo or head.get("full_name") != repo
            or run.get("path") != ".github/workflows/release.yml"
            or run.get("event") != "workflow_dispatch"
            or run.get("status") != "completed"
            or run.get("conclusion") != "success"):
        raise ReleaseError(f"run {run.get('id')} must be a successful manual Release build in {repo}")
    commit = run.get("head_sha", "")
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ReleaseError(f"run {run.get('id')} has invalid source commit {commit!r}")
    return commit


def verify(directory, tag, commit):
    expected = {"release-" + kind for kind in KINDS}
    actual = {path.name for path in directory.iterdir()}
    if actual != expected:
        raise ReleaseError(f"release matrix differs: missing {sorted(expected - actual)}, unexpected {sorted(actual - expected)}")
    assets = {}
    for kind in KINDS:
        root = directory / ("release-" + kind)
        manifest = root / MANIFEST
        if root.is_symlink() or manifest.is_symlink():
            raise ReleaseError(f"release artifact {root} must not contain linked provenance")
        payload = json.loads(manifest.read_text())
        if (not isinstance(payload, dict) or type(payload.get("schema")) is not int
                or payload.get("schema") != 1 or payload.get("kind") != kind
                or payload.get("tag") != tag or payload.get("commit") != commit):
            raise ReleaseError(f"{kind} provenance must identify {tag} at {commit}")
        hashes = check_files(root, kind, tag)
        if payload.get("files") != hashes:
            raise ReleaseError(f"{kind} files differ from their retained build manifest")
        assets.update({name: (root / name, value) for name, value in hashes.items()})
    return assets


def releases(repo):
    page = 1
    while True:
        batch = api(repo, f"releases?per_page=100&page={page}")
        yield from batch
        if len(batch) < 100:
            break
        page += 1


def ensure_tag(repo, tag, commit):
    refs = api(repo, f"git/matching-refs/tags/{tag}")
    exact = [ref for ref in refs if ref["ref"] == "refs/tags/" + tag]
    if exact:
        obj = exact[0]["object"]
        for _ in range(8):
            if obj["type"] == "commit":
                break
            if obj["type"] != "tag":
                raise ReleaseError(f"tag {tag} must resolve to a commit")
            obj = api(repo, "git/tags/" + obj["sha"])["object"]
        else:
            raise ReleaseError(f"tag {tag} exceeds eight levels of tag indirection")
        target = obj["sha"]
        if target != commit:
            raise ReleaseError(f"tag {tag} points to {target}, not build commit {commit}")
        return
    annotated = api(repo, "git/tags", {"tag": tag, "message": f"Release {tag}", "object": commit, "type": "commit"})
    api(repo, "git/refs", {"ref": "refs/tags/" + tag, "sha": annotated["sha"]})


def verify_published(assets, release, complete):
    remote = {asset["name"]: asset for asset in release["assets"]}
    if set(remote) - set(assets) or (complete and set(remote) != set(assets)):
        raise ReleaseError(f"release {release['tag_name']} has an unexpected asset set")
    for name, asset in remote.items():
        if asset.get("digest") != "sha256:" + assets[name][1]:
            raise ReleaseError(f"published asset {name} differs from the selected build")
    return set(assets) - set(remote)


def promote(repo, run_id, tag, notes):
    version(tag)
    notes.read_text()
    run = api(repo, f"actions/runs/{run_id}")
    commit = validate_run(run, repo)
    comparison = api(repo, f"compare/{commit}...main")
    if comparison.get("status") not in ("ahead", "identical") or comparison.get("merge_base_commit", {}).get("sha") != commit:
        raise ReleaseError(f"build commit {commit} must be merged into main before promotion")
    with tempfile.TemporaryDirectory(prefix="crucible-release-") as temporary:
        directory = Path(temporary)
        command(["gh", "run", "download", str(run_id), "--repo", repo, "--dir", str(directory), "--pattern", "release-*"])
        assets = verify(directory, tag, commit)
        release = next((item for item in releases(repo) if item["tag_name"] == tag), None)
        missing = set(assets)
        if release:
            missing = verify_published(assets, release, complete=not release["draft"])
        ensure_tag(repo, tag, commit)
        if release and not release["draft"]:
            print(release["html_url"])
            return
        if release is None:
            command(["gh", "release", "create", tag, "--repo", repo, "--verify-tag", "--draft", "--title", tag, "--notes-file", str(notes)])
        if missing:
            command(["gh", "release", "upload", tag, "--repo", repo, *[str(assets[name][0]) for name in sorted(missing)]])
        release = next(item for item in releases(repo) if item["tag_name"] == tag)
        verify_published(assets, release, complete=True)
        command(["gh", "release", "edit", tag, "--repo", repo, "--draft=false", "--latest", "--title", tag, "--notes-file", str(notes)])
        print(f"https://github.com/{repo}/releases/tag/{tag}")


def main():
    parser = argparse.ArgumentParser(description="Retain and promote verified release packages without rebuilding")
    commands = parser.add_subparsers(dest="command", required=True)
    sealing = commands.add_parser("seal")
    sealing.add_argument("--directory", type=Path, required=True)
    sealing.add_argument("--kind", choices=KINDS, required=True)
    sealing.add_argument("--tag", required=True)
    promotion = commands.add_parser("promote")
    promotion.add_argument("--repo", default="neuralmagic/crucible")
    promotion.add_argument("--run", type=int, required=True)
    promotion.add_argument("--tag", required=True)
    promotion.add_argument("--notes", type=Path, required=True)
    args = parser.parse_args()
    try:
        if args.command == "seal":
            seal(args.directory, args.kind, args.tag)
        else:
            promote(args.repo, args.run, args.tag, args.notes)
    except (ReleaseError, OSError, ValueError, KeyError, StopIteration) as error:
        parser.exit(1, f"release refused: {error}\n")


if __name__ == "__main__":
    main()
