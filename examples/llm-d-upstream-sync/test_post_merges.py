import importlib.util
import re
import subprocess
import tempfile
import unittest
from pathlib import Path


module_spec = importlib.util.spec_from_file_location(
    "post_merges", Path(__file__).with_name("post-merges.py")
)
post_merges = importlib.util.module_from_spec(module_spec)
module_spec.loader.exec_module(post_merges)


class ValidateMergeTests(unittest.TestCase):
    def test_a_repository_the_merge_task_omits_is_reported(self):
        prepared = {
            "repositories": [{"name": "router"}, {"name": "gateway"}],
            "pending": ["router"],
            "up_to_date": ["gateway"],
        }
        merged = {"pending": [], "up_to_date": ["gateway"], "failures": []}

        failures = post_merges.validate_merge(prepared, merged)

        self.assertEqual(
            failures,
            [{"repository": "router", "reason": "the merge task reported no result"}],
        )

    def test_an_unprepared_repository_is_rejected(self):
        prepared = {
            "repositories": [{"name": "router"}],
            "pending": [],
            "up_to_date": ["router"],
        }
        merged = {"pending": ["outside"], "up_to_date": ["router"], "failures": []}

        failures = post_merges.validate_merge(prepared, merged)

        self.assertIn(
            {
                "repository": "outside",
                "reason": "the merge task reported an unprepared repository",
            },
            failures,
        )

    def test_a_reported_merge_failure_is_preserved(self):
        prepared = {
            "repositories": [{"name": "router"}, {"name": "gateway"}],
            "pending": ["router"],
            "up_to_date": ["gateway"],
        }
        merged = {
            "pending": [],
            "up_to_date": ["gateway"],
            "failures": [{"repository": "router", "reason": "conflict in go.mod"}],
        }

        failures = post_merges.validate_merge(prepared, merged)

        self.assertEqual(
            failures,
            [{"repository": "router", "reason": "conflict in go.mod"}],
        )

    def test_changed_up_to_date_repositories_are_rejected(self):
        prepared = {
            "repositories": [{"name": "router"}, {"name": "gateway"}],
            "pending": ["router"],
            "up_to_date": ["gateway"],
        }
        merged = {"pending": ["router"], "up_to_date": [], "failures": []}

        failures = post_merges.validate_merge(prepared, merged)

        self.assertIn(
            {
                "repository": "merge",
                "reason": "the up-to-date repositories changed during the merge",
            },
            failures,
        )

    def test_a_repository_cannot_be_pending_and_failed(self):
        prepared = {
            "repositories": [{"name": "router"}],
            "pending": ["router"],
            "up_to_date": [],
        }
        merged = {
            "pending": ["router"],
            "up_to_date": [],
            "failures": [{"repository": "router", "reason": "unresolved policy"}],
        }

        failures = post_merges.validate_merge(prepared, merged)

        self.assertIn(
            {
                "repository": "router",
                "reason": "the merge task reported the repository as both pending and failed",
            },
            failures,
        )

    def test_a_reported_failure_is_not_publishable(self):
        state = {"router": "cGF0Y2g="}
        merged = {
            "pending": ["router"],
            "failed": ["router"],
            "failures": [{"repository": "router", "reason": "unresolved policy"}],
        }

        self.assertEqual(post_merges.publishable_names(state, merged), set())


class ValidateStateTests(unittest.TestCase):
    def test_captured_repositories_must_match_successful_merges(self):
        prepared = {
            "repositories": [
                {"name": "router", "directory": "router", "target_repo": "odh/router"}
            ]
        }
        state = {"router": "cGF0Y2g="}
        merged = {"pending": ["router"], "up_to_date": [], "failures": []}

        self.assertEqual(post_merges.validate_state(state, merged, prepared), [])

    def test_a_missing_captured_repository_is_rejected(self):
        prepared = {"repositories": [{"name": "router"}]}
        state = {}
        merged = {"pending": ["router"], "up_to_date": [], "failures": []}

        self.assertEqual(
            post_merges.validate_state(state, merged, prepared),
            [
                {
                    "repository": "capture",
                    "reason": "captured repositories do not match successful merges",
                }
            ],
        )

    def test_captured_repository_must_exist_in_prepare_output(self):
        prepared = {
            "repositories": [
                {"name": "router", "directory": "router", "target_repo": "odh/router"}
            ]
        }
        state = {"other": "cGF0Y2g="}
        merged = {"pending": ["other"], "up_to_date": [], "failures": []}

        failures = post_merges.validate_state(state, merged, prepared)

        self.assertEqual(
            failures,
            [
                {
                    "repository": "capture",
                    "reason": "captured repository is absent from prepare output",
                }
            ],
        )


class PrCandidateTests(unittest.TestCase):
    def test_a_matching_pr_candidate_is_accepted(self):
        entry = {
            "target_repo": "opendatahub-io/router",
            "short_sha": "abc1234",
            "upstream_sha": "a" * 40,
        }
        item = {
            "head": {
                "repo": {"full_name": "opendatahub-io/router"},
                "ref": "sync/upstream-abc1234-run",
                "sha": "b" * 40,
            },
            "body": f"Upstream commit: https://github.com/x/y/commit/{entry['upstream_sha']}",
        }

        self.assertTrue(post_merges.pr_candidate(entry, item))

    def test_a_pr_from_another_repository_is_rejected(self):
        entry = {
            "target_repo": "opendatahub-io/router",
            "short_sha": "abc1234",
            "upstream_sha": "a" * 40,
        }
        item = {
            "head": {
                "repo": {"full_name": "opendatahub-io/other"},
                "ref": "sync/upstream-abc1234-run",
            },
            "body": f"commit/{entry['upstream_sha']}",
        }

        self.assertFalse(post_merges.pr_candidate(entry, item))

    def test_a_pr_with_the_wrong_head_branch_is_rejected(self):
        entry = {
            "target_repo": "opendatahub-io/router",
            "short_sha": "abc1234",
            "upstream_sha": "a" * 40,
        }
        item = {
            "head": {
                "repo": {"full_name": "opendatahub-io/router"},
                "ref": "feature/unrelated",
            },
            "body": f"commit/{entry['upstream_sha']}",
        }

        self.assertFalse(post_merges.pr_candidate(entry, item))

    def test_an_existing_pr_with_extra_changes_has_a_different_tree(self):
        with tempfile.TemporaryDirectory() as raw:
            repo = Path(raw)
            subprocess.run(["git", "init", "-q", str(repo)], check=True)
            (repo / "file").write_text("base\n")
            subprocess.run(["git", "-C", str(repo), "add", "file"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(repo),
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "base",
                ],
                check=True,
            )
            expected = subprocess.run(
                ["git", "-C", str(repo), "rev-parse", "HEAD"],
                check=True,
                text=True,
                capture_output=True,
            ).stdout.strip()
            self.assertTrue(post_merges.same_tree(repo, expected, "HEAD"))
            (repo / "file").write_text("extra\n")
            subprocess.run(["git", "-C", str(repo), "add", "file"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(repo),
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "extra",
                ],
                check=True,
            )

            self.assertFalse(post_merges.same_tree(repo, expected, "HEAD"))


class ProtectedFileTests(unittest.TestCase):
    def test_only_tekton_konflux_and_ownership_files_are_protected(self):
        protected = [
            ".tekton/pipeline.yaml",
            "Dockerfile.konflux",
            "OWNERS",
            "docs/OWNERS",
            ".github/CODEOWNERS",
            "docs/CODEOWNERS-team",
        ]
        unprotected = [
            "Dockerfile",
            "tekton/pipeline.yaml",
            "README.md",
        ]

        for path in protected:
            self.assertTrue(post_merges.protected_file(path), path)
        for path in unprotected:
            self.assertFalse(post_merges.protected_file(path), path)

    def test_an_upstream_only_protected_file_is_removed(self):
        with tempfile.TemporaryDirectory() as raw:
            repo = Path(raw)
            subprocess.run(["git", "init", "-q", str(repo)], check=True)
            (repo / "README.md").write_text("base\n")
            subprocess.run(["git", "-C", str(repo), "add", "README.md"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(repo),
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "base",
                ],
                check=True,
            )
            target = subprocess.run(
                ["git", "-C", str(repo), "rev-parse", "HEAD"],
                check=True,
                text=True,
                capture_output=True,
            ).stdout.strip()
            (repo / "Dockerfile.konflux").write_text("FROM upstream\n")
            subprocess.run(["git", "-C", str(repo), "add", "Dockerfile.konflux"], check=True)

            post_merges.restore_protected_files({"target_sha": target}, repo)

            self.assertFalse((repo / "Dockerfile.konflux").exists())
            staged = subprocess.run(
                ["git", "-C", str(repo), "diff", "--cached", "--name-only"],
                check=True,
                text=True,
                capture_output=True,
            ).stdout
            self.assertEqual(staged, "")


class ConflictMarkerTests(unittest.TestCase):
    def test_only_exact_git_conflict_markers_match(self):
        marker = re.compile(post_merges.CONFLICT_MARKER)

        self.assertIsNotNone(marker.search("<<<<<<< HEAD\n"))
        self.assertIsNotNone(marker.search(">>>>>>> branch\n"))
        self.assertIsNone(marker.search("=======\n"))
        self.assertIsNone(marker.search("====\n"))
        self.assertIsNone(marker.search("NOTICES separator =====\n"))

    def test_a_git_grep_error_is_rejected(self):
        result = subprocess.CompletedProcess(
            args=["git", "grep"], returncode=2, stdout="", stderr="fatal grep error"
        )

        with self.assertRaisesRegex(RuntimeError, "fatal grep error"):
            post_merges.grep_matches(result)


if __name__ == "__main__":
    unittest.main()
