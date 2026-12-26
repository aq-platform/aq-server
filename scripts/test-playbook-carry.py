#!/usr/bin/env python3
"""Exercise the helper shipped in playbook authoring workspaces."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

HELPER = Path(__file__).resolve().parents[1] / "crates/aq-playbook-authoring/src/carry-cases.py"


class CarryCases(unittest.TestCase):
    def test_parent_and_child_preserve_cases_and_add_facts(self):
        for relative in ["cases/example.json", "children/land/cases/example.json"]:
            with self.subTest(relative=relative), tempfile.TemporaryDirectory(dir="/tmp") as temp:
                root = Path(temp)
                source = root / "previous" / relative
                source.parent.mkdir(parents=True)
                case = {
                    "name": "example",
                    "situation": "Wait before landing",
                    "start": {"kind": "entry", "entry": "main", "input": {}},
                    "returns": {"work.read": [{"outcome": "observed", "output": {
                        "project_facts": {"max_returns": 3}
                    }}]},
                    "expect": {"outcome": "merged", "calls": []},
                }
                source.write_text(json.dumps(case))
                command = ["python3", str(HELPER), f"previous/{relative}",
                           "--command", "work.read", "--outcome", "observed",
                           "--facts", '{"project_facts":{"longest_check_wait_ms":3600000}}']
                ran = subprocess.run(command, cwd=root, capture_output=True, text=True)
                self.assertEqual(ran.returncode, 0, ran.stderr)
                self.assertEqual(json.loads(source.read_text()), case)
                carried = json.loads((root / relative).read_text())
                expected = json.loads(json.dumps(case))
                expected["returns"]["work.read"][0]["output"]["project_facts"]["longest_check_wait_ms"] = 3600000
                self.assertEqual(carried, expected)
                again = subprocess.run(command, cwd=root, capture_output=True, text=True)
                self.assertNotEqual(again.returncode, 0)
                self.assertIn("already exists", again.stderr)
                (root / relative).unlink()
                command[-1] = '{"project_facts":{"max_returns":9}}'
                changed = subprocess.run(command, cwd=root, capture_output=True, text=True)
                self.assertNotEqual(changed.returncode, 0)
                self.assertIn("cannot replace an existing fact", changed.stderr)
                self.assertFalse((root / relative).exists())


if __name__ == "__main__":
    unittest.main()
