import importlib.util
import json
import tempfile
import unittest
from pathlib import Path


module_spec = importlib.util.spec_from_file_location(
    "capture_merges", Path(__file__).with_name("capture-merges.py")
)
capture_merges = importlib.util.module_from_spec(module_spec)
module_spec.loader.exec_module(capture_merges)


class PreparedStateTests(unittest.TestCase):
    def test_staged_prepare_output_is_used_after_a_restart(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            staged = root / "inputs" / "prepare"
            staged.mkdir(parents=True)
            (root / "PREPARED.json").write_text(json.dumps({"pending": ["mutable"]}))
            (staged / "PREPARED.json").write_text(json.dumps({"pending": ["trusted"]}))
            original_root = capture_merges.ROOT
            capture_merges.ROOT = root
            try:
                prepared = capture_merges.load_prepared()
            finally:
                capture_merges.ROOT = original_root

        self.assertEqual(prepared["pending"], ["trusted"])


if __name__ == "__main__":
    unittest.main()
