#!/usr/bin/python3
"""Run directly; all state is disposable and no AQ installation is touched."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
import uuid

PACKAGE = Path(__file__).resolve().parent


class ExampleFixture(unittest.TestCase):
    def test_real_executable_and_replay(self):
        manifest = __import__("tomllib").loads((PACKAGE / "plugin.toml").read_text())
        self.assertEqual(manifest["dashboard"]["commands"], ["ext.example.lookup"])
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            (state / "tmp").mkdir()
            call = {
                "protocol": "aq.plugin/1", "command": "ext.example.lookup",
                "input": {"reference": "AQ-23"}, "project_id": str(uuid.uuid4()),
                "idempotency_key": "disposable-example-call", "binding": {},
                "state_dir": directory, "secret_paths": {}, "deadline_ms": 1000,
            }
            environment = {
                "PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": directory,
                "TMPDIR": str(state / "tmp"), "AQ_PLUGIN_PROTOCOL": "aq.plugin/1",
            }
            def invoke():
                return subprocess.run(
                    [str(PACKAGE / "bin/example"), "invoke"], cwd=state,
                    input=json.dumps(call), text=True, capture_output=True,
                    env=environment, check=True,
                ).stdout
            first = invoke()
            self.assertEqual(json.loads(first), {
                "outcome": "ok", "output": {"title": "Fixture AQ-23"}, "events": [],
            })
            call["input"] = {"reference": "changed after first call"}
            self.assertEqual(invoke(), first)
            calls = [json.loads(line) for line in (state / "calls").read_text().splitlines()]
            self.assertEqual(len(calls), 2)
            self.assertEqual(calls[0]["deadline_ms"], 1000)
            self.assertTrue(os.access(PACKAGE / "bin/example", os.X_OK))


if __name__ == "__main__":
    unittest.main()
