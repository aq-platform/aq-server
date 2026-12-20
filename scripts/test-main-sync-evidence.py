"""Synthetic checks only: these records are not production evidence."""
import copy
import json
from pathlib import Path
import runpy
import subprocess
import sys
import unittest
from uuid import uuid4

SCRIPT = Path(__file__).with_name("main-sync-evidence.py")
validate = runpy.run_path(str(SCRIPT))["validate"]


def fixture():
    operation, repository = str(uuid4()), str(uuid4())
    return {
        "warning": {
            "at_ms": 1_797_422_400_000, "boot": "12345678",
            "revision": "a" * 40, "project": str(uuid4()),
            "operation": operation, "reason": "source_git_operation_failed",
            "git_error_code": "binding_changed", "git_operation_state": "failed",
        },
        "binding": {"repository_id": repository, "generation": 2},
        "lookup": {
            "at_ms": 1_797_422_401_000, "request_id": str(uuid4()),
            "operation": "operation.show", "target_operation_id": operation,
            "revision": "b" * 40, "outcome": "found",
            "journal": {
                "version": 1, "id": operation, "status": "failed",
                "payload": {"operation": "repo.retain_ref", "repository_id": repository,
                            "expected_binding_generation": 2},
                "error": {"code": "binding_changed", "message": "private adapter text",
                          "details": {"private": "private detail"}},
            },
        },
    }


class Evidence(unittest.TestCase):
    def test_pair_is_bounded_and_remains_historically_open(self):
        source = fixture()
        result = validate(source)
        self.assertEqual(result["warning"]["operation"], result["lookup"]["journal"]["id"])
        self.assertEqual(result["attribution"], "historical_open")
        self.assertEqual(result["lookup"]["journal"]["error_code"], "binding_changed")
        self.assertNotIn("private", json.dumps(result))
        self.assertNotIn("payload", json.dumps(result))

    def test_wrong_operation_repository_binding_or_target_is_rejected(self):
        source = fixture()
        for section, key, bad in [
            ("lookup", "target_operation_id", str(uuid4())),
            ("lookup", "request_id", source["warning"]["operation"]),
            ("lookup", "operation", "operation.reconcile"),
            ("lookup", "at_ms", source["warning"]["at_ms"] - 1),
            ("journal", "id", str(uuid4())),
            ("journal", "status", "unknown"),
            ("payload", "operation", "publish"),
            ("payload", "repository_id", str(uuid4())),
            ("payload", "expected_binding_generation", 3),
        ]:
            with self.subTest(section=section, key=key):
                data = copy.deepcopy(source)
                target = data["lookup"]
                if section in ("journal", "payload"):
                    target = target["journal"]
                if section == "payload":
                    target = target["payload"]
                target[key] = bad
                with self.assertRaises(ValueError):
                    validate(data)

    def test_absent_response_state_and_later_journal_state_are_distinct(self):
        source = fixture()
        del source["warning"]["git_operation_state"]
        source["lookup"]["journal"]["status"] = "complete"
        result = validate(source)
        self.assertIsNone(result["warning"]["git_operation_state"])
        self.assertEqual(result["lookup"]["journal"]["status"], "complete")

    def test_codes_are_filtered_and_missing_receipts_are_explicit(self):
        for unsafe in (None, "", "private adapter text", "UPPER", "x" * 65):
            source = fixture()
            source["warning"]["git_error_code"] = unsafe
            source["lookup"]["journal"]["error"]["code"] = unsafe
            result = validate(source)
            self.assertIsNone(result["warning"]["git_error_code"])
            self.assertIsNone(result["lookup"]["journal"]["error_code"])
        for outcome in ("not_found", "unavailable"):
            source["lookup"]["outcome"] = outcome
            del source["lookup"]["journal"]
            result = validate(source)
            self.assertNotIn("journal", result["lookup"])
            source = fixture()

    def test_cli_never_echoes_bad_input(self):
        for raw in (json.dumps(fixture()), '{"private adapter text":', "x" * 16_385):
            run = subprocess.run([sys.executable, str(SCRIPT)], input=raw,
                                 capture_output=True, text=True, check=False)
            self.assertEqual(run.returncode, 0 if raw.startswith('{"warning"') else 1)
            self.assertNotIn("private", run.stdout + run.stderr)


if __name__ == "__main__":
    unittest.main()
