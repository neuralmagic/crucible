import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import release_artifacts as release


TAG = "v0.10.0"
COMMIT = "a" * 40
REPO = "neuralmagic/crucible"


def fixture(root):
    root.mkdir()
    for kind in release.KINDS:
        directory = root / ("release-" + kind)
        directory.mkdir()
        for name in release.names(kind, TAG):
            if not name.endswith(".sha256"):
                path = directory / name
                path.write_bytes((kind + name).encode())
                (directory / (name + ".sha256")).write_text(f"{release.digest(path)}  {name}\n")
        payload = {"schema": 1, "kind": kind, "tag": TAG, "commit": COMMIT,
                   "files": release.check_files(directory, kind, TAG)}
        (directory / release.MANIFEST).write_text(json.dumps(payload))


def run_metadata():
    return {"id": 123, "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO},
            "path": ".github/workflows/release.yml", "event": "workflow_dispatch",
            "status": "completed", "conclusion": "success", "head_sha": COMMIT}


GH = r'''
import hashlib, json, os, shutil, sys
from pathlib import Path
path = Path(os.environ["GH_FIXTURE"])
state = json.loads(path.read_text())
a = sys.argv[1:]
state.setdefault("calls", []).append(a)
def finish(value="", failure=False):
    path.write_text(json.dumps(state))
    print(json.dumps(value) if not isinstance(value, str) else value, file=sys.stderr if failure else sys.stdout)
    sys.exit(1 if failure else 0)
if a[0] == "api":
    endpoint = a[1].split("/", 3)[3]
    body = json.load(sys.stdin) if "--input" in a else None
    if endpoint == "actions/runs/123": finish(state["run"])
    if endpoint.startswith("compare/"): finish({"status": "ahead", "merge_base_commit": {"sha": state["run"]["head_sha"]}})
    if endpoint.startswith("releases?"): finish(state.get("releases", []))
    if endpoint.startswith("git/matching-refs/"): finish(state.get("refs", []))
    if endpoint == "git/tags" and body:
        state["tag"] = body
        finish({"sha": "b" * 40})
    if endpoint == "git/tags/" + "b" * 40: finish({"object": {"type": "commit", "sha": state["tag"]["object"]}})
    if endpoint == "git/refs" and body:
        state["refs"] = [{"ref": body["ref"], "object": {"type": "tag", "sha": body["sha"]}}]
        finish({})
if a[:2] == ["run", "download"]:
    shutil.copytree(state["artifacts"], a[a.index("--dir") + 1], dirs_exist_ok=True)
    finish()
if a[:2] == ["release", "create"]:
    state["releases"] = [{"tag_name": a[2], "draft": True, "assets": [], "html_url": "https://example.invalid/release"}]
    finish()
if a[:2] == ["release", "upload"]:
    for filename in a[5:]:
        asset = Path(filename)
        state["releases"][0]["assets"].append({"name": asset.name, "digest": "sha256:" + hashlib.sha256(asset.read_bytes()).hexdigest()})
        if state.pop("interrupt_upload", False): finish("simulated upload interruption", True)
    finish()
if a[:2] == ["release", "edit"]:
    state["releases"][0]["draft"] = False
    finish()
finish("unsupported gh invocation: " + repr(a), True)
'''


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.artifacts = self.root / "artifacts"
        fixture(self.artifacts)

    def test_complete_matrix_verifies_all_twelve_files(self):
        self.assertEqual(len(release.verify(self.artifacts, TAG, COMMIT)), 12)

    def test_missing_platform_refuses_the_release(self):
        shutil.rmtree(self.artifacts / "release-desktop-macos")
        with self.assertRaisesRegex(release.ReleaseError, "matrix differs"):
            release.verify(self.artifacts, TAG, COMMIT)

    def test_mixed_commit_or_version_refuses_the_release(self):
        for field, value in [("commit", "c" * 40), ("tag", "v0.9.8")]:
            with self.subTest(field=field):
                path = self.artifacts / "release-desktop-macos" / release.MANIFEST
                original = path.read_text()
                payload = json.loads(original)
                payload[field] = value
                path.write_text(json.dumps(payload))
                with self.assertRaisesRegex(release.ReleaseError, "provenance"):
                    release.verify(self.artifacts, TAG, COMMIT)
                path.write_text(original)

    def test_modified_package_is_rejected(self):
        path = next(self.artifacts.rglob("*.rpm"))
        path.write_bytes(b"changed")
        with self.assertRaisesRegex(release.ReleaseError, "checksum"):
            release.verify(self.artifacts, TAG, COMMIT)

    def test_modified_manifest_hash_is_rejected(self):
        path = self.artifacts / "release-desktop-macos" / release.MANIFEST
        payload = json.loads(path.read_text())
        payload["files"][next(iter(payload["files"]))] = "0" * 64
        path.write_text(json.dumps(payload))
        with self.assertRaisesRegex(release.ReleaseError, "retained build manifest"):
            release.verify(self.artifacts, TAG, COMMIT)

    def test_linked_package_is_rejected(self):
        path = next(self.artifacts.rglob("*.rpm"))
        outside = self.root / "outside"
        path.rename(outside)
        path.symlink_to(outside)
        with self.assertRaisesRegex(release.ReleaseError, "regular file"):
            release.verify(self.artifacts, TAG, COMMIT)

    def test_foreign_failed_or_untrusted_runs_are_rejected(self):
        for field, value in [("conclusion", "failure"), ("status", "in_progress"),
                             ("event", "pull_request"), ("path", ".github/workflows/other.yml"),
                             ("head_repository", {"full_name": "someone/fork"})]:
            with self.subTest(field=field):
                run = run_metadata()
                run[field] = value
                with self.assertRaisesRegex(release.ReleaseError, "successful manual Release"):
                    release.validate_run(run, REPO)

    def test_invalid_tags_are_rejected(self):
        for tag in ("nightly", "0.10.0", "v0.10.0/path", "v0.10.0\n"):
            with self.subTest(tag=tag), self.assertRaises(release.ReleaseError):
                release.version(tag)

    def gh_fixture(self, **extra):
        binary = self.root / "gh"
        binary.write_text("#!" + sys.executable + "\n" + GH)
        binary.chmod(0o755)
        state = self.root / "state.json"
        state.write_text(json.dumps({"run": run_metadata(), "artifacts": str(self.artifacts), **extra}))
        notes = self.root / "notes.md"
        notes.write_text("Release notes")
        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ["PATH"], GH_FIXTURE=str(state))
        args = [sys.executable, str(Path(release.__file__)), "promote", "--run", "123", "--tag", TAG, "--notes", str(notes)]
        return state, args, env

    def test_promotion_publishes_original_files_and_repeats_without_mutation(self):
        state, args, env = self.gh_fixture()
        first = subprocess.run(args, env=env, capture_output=True, text=True)
        self.assertEqual(first.returncode, 0, first.stderr)
        result = json.loads(state.read_text())
        self.assertFalse(result["releases"][0]["draft"])
        self.assertEqual(result["tag"]["object"], COMMIT)
        self.assertEqual(len(result["releases"][0]["assets"]), 12)
        count = len(result["calls"])
        second = subprocess.run(args, env=env, capture_output=True, text=True)
        self.assertEqual(second.returncode, 0, second.stderr)
        calls = json.loads(state.read_text())["calls"][count:]
        self.assertFalse(any("--method" in call or call[:2] in (["release", "upload"], ["release", "edit"]) for call in calls))

    def test_interrupted_upload_resumes_the_same_draft(self):
        state, args, env = self.gh_fixture(interrupt_upload=True)
        first = subprocess.run(args, env=env, capture_output=True, text=True)
        self.assertNotEqual(first.returncode, 0)
        self.assertTrue(json.loads(state.read_text())["releases"][0]["draft"])
        second = subprocess.run(args, env=env, capture_output=True, text=True)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertFalse(json.loads(state.read_text())["releases"][0]["draft"])

    def test_corrupt_build_cannot_create_a_tag_or_release(self):
        state, args, env = self.gh_fixture()
        next(self.artifacts.rglob("*.rpm")).write_bytes(b"changed")
        result = subprocess.run(args, env=env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        saved = json.loads(state.read_text())
        self.assertNotIn("tag", saved)
        self.assertNotIn("releases", saved)

    def test_existing_tag_cannot_be_moved_to_the_selected_build(self):
        state, args, env = self.gh_fixture(refs=[{"ref": "refs/tags/" + TAG, "object": {"type": "commit", "sha": "c" * 40}}])
        result = subprocess.run(args, env=env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not build commit", result.stderr)
        self.assertNotIn("releases", json.loads(state.read_text()))


if __name__ == "__main__":
    unittest.main()
