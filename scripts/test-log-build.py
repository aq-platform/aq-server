#!/usr/bin/env python3
"""Local subprocess checks of the host build diagnostic wrapper."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("log-build.py")
spec = importlib.util.spec_from_file_location("log_build", SCRIPT)
wrapper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(wrapper)


class BuildLogTests(unittest.TestCase):
    def run_build(self, code, **env):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        log = Path(directory.name) / "build.log"
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--log-file", str(log), "--", sys.executable, "-c", code],
            env=os.environ | env, capture_output=True, text=True,
        )
        return result, log

    def test_failure_has_last_40_lines_and_stage_after_long_output(self):
        result, log = self.run_build(
            "import sys\nprint('stage: native overlay')\nprint('command: docker build --network=none .')\n"
            "for i in range(5000): print(f'error {i}')\nsys.exit(7)"
        )
        self.assertEqual(result.returncode, 7)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("error 4959\n", result.stderr)
        for i in range(4960, 5000):
            self.assertIn(f"error {i}\n", result.stderr)
        self.assertTrue(result.stderr.endswith("stage: native overlay\ncommand: docker build --network=none .\nexit code: 7\n"))
        self.assertIn("error 0\n", log.read_text())
        self.assertEqual(log.stat().st_mode & 0o777, 0o600)

    def test_success_keeps_private_log_and_is_silent(self):
        result, log = self.run_build("import sys; print('out'); print('err', file=sys.stderr)")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stderr + result.stdout, "")
        self.assertEqual(set(log.read_text().splitlines()), {"out", "err"})

    def test_redaction_in_tail_stage_command_and_private_key(self):
        secret = "environment-" + "private-value"
        key = "sk" + "-" + "provider-example-value"
        jwt = ".".join(["ey" + "Jexample", "payload", "signature"])
        password = "with" + " spaces"
        bearer = "abcdef" + "ghijklmnop"
        url_password = "hid" + "den"
        diag = wrapper.Diagnostics({"BUILD_TOKEN": secret, "HOME": "/private/operator"}, "prepare", ["release.py", "build"])
        for line in [
            f"stage: pull {secret}", f"command: /private/operator/deploy/release.py {key}",
            f'password="{password}"', f"postgres://user:{url_password}@host/db", f"Bearer {bearer}",
            jwt, "-----BEGIN PRIVATE KEY-----", "private body", "-----END PRIVATE KEY-----",
        ]:
            diag.add(line)
        text = diag.failure(1)
        for value in [secret, key, jwt, password, url_password, bearer, "/private/operator", "private body"]:
            self.assertNotIn(value, text)
        self.assertIn("[home-path]", text)
        self.assertIn("[redacted private key]", text)

    def test_multibyte_bound_and_stage_survives_daemon_suffix(self):
        diag = wrapper.Diagnostics({}, "compose", ["docker", "build"])
        for _ in range(100):
            diag.add("error: " + "界" * 1000)
        text = diag.failure(1)
        self.assertLessEqual(len(text.encode()), wrapper.TAIL_BYTES)
        self.assertIn("stage: compose", text.encode()[-1500:].decode(errors="ignore"))

    def test_spawn_failure_and_silent_failure(self):
        result, _ = self.run_build("raise SystemExit(3)")
        self.assertEqual(result.returncode, 3)
        self.assertIn("child wrote no output", result.stderr)
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.run([sys.executable, str(SCRIPT), "--log-file", directory + "/log", "--", directory + "/missing"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("wrapper error:", result.stderr)
        self.assertIn("No such file", result.stderr)

    def test_oversized_line_cannot_leak_a_partial_secret(self):
        result, _ = self.run_build("import sys; print('password=' + 'x' * 70000); print('error: build failed'); sys.exit(1)")
        self.assertEqual(result.returncode, 1)
        self.assertIn("oversized output line omitted", result.stderr)
        self.assertNotIn("x" * 20, result.stderr)
        self.assertIn("error: build failed", result.stderr)

    def test_new_stage_does_not_name_previous_command(self):
        diag = wrapper.Diagnostics({}, "build", ["release.py", "build"])
        for line in ["stage: pull", "command: docker pull", "stage: verify", "error: feature mismatch"]:
            diag.add(line)
        self.assertTrue(diag.failure(1).endswith("stage: verify\ncommand: (not reported by adapter)\nexit code: 1\n"))

    def test_operation_log_directory_and_invalid_operation(self):
        with tempfile.TemporaryDirectory() as directory:
            args = [sys.executable, str(SCRIPT), "--log-dir", directory, "--", sys.executable, "-c", "print('ok')"]
            operation = "00000000-0000-0000-0000-000000000004"
            result = subprocess.run(args, env=os.environ | {"AQ_HOST_OPERATION_ID": operation}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((Path(directory) / operation / "release-build.log").read_text(), "ok\n")
            result = subprocess.run(args, env=os.environ | {"AQ_HOST_OPERATION_ID": "../outside"}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 2)
            self.assertIn("requires a UUID", result.stderr)


if __name__ == "__main__":
    unittest.main()
