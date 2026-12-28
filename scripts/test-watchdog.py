#!/usr/bin/env python3
"""scripts/watchdog.py with injected probes, commands, disk and clock."""
import contextlib
import fcntl
import importlib.util
import io
import json
import re
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("watchdog", SCRIPTS / "watchdog.py")
watchdog = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(watchdog)


class Stack(unittest.TestCase):
    """A stack that a restart command repairs, unless `broken`."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        for name in ("spool", "backups"):
            (self.root / name).mkdir()
        text = (SCRIPTS.parent / "deploy/watchdog.example.toml").read_text()
        for key, value in (("state_file", "state.json"), ("spool_dir", "spool"), ("server_lock", "lock"),
                           ("disk_path", ""), ("backups_dir", "backups")):
            text, n = re.subn(f'(?m)^{key} = .*$', f'{key} = "{self.root / value}"', text)
            self.assertEqual(n, 1, key)
        (self.root / "watchdog.toml").write_text(text)
        self.cfg = watchdog.load_config(self.root / "watchdog.toml")
        self.clock, self.free, self.lag = 1_000_000, 100, "0"
        self.up = {"database": True, "server": True}
        self.broken, self.delivers = False, True
        self.commands, self.sent = [], []

    def run_command(self, argv, _timeout):
        if argv == self.cfg.database_probe:
            return (0, "") if self.up["database"] else (2, "container is not running")
        if argv == self.cfg.event_lag:
            return 0, self.lag
        self.commands.append(argv)
        if not self.broken:
            for name in self.up:
                if argv == getattr(self.cfg, f"{name}_restart"):
                    self.up[name] = True
        return 0, ""

    def send(self, _file, text):
        if self.delivers:
            self.sent.append(text)
        return self.delivers

    def tick(self, times=1):
        # A new Watchdog each time, as the timer does: the state is on disk.
        for _ in range(times):
            self.clock += 60
            with contextlib.redirect_stdout(io.StringIO()) as out:
                watchdog.Watchdog(self.cfg, self.run_command, lambda _: None if all(self.up.values()) else "HTTP 503",
                                  self.send, lambda: self.clock, lambda _: self.free * watchdog.GIB).tick()
            self.log = out.getvalue()

    def test_a_stopped_database_is_brought_back_and_the_owner_is_told(self):
        self.up["database"] = False
        self.tick(2)
        self.assertEqual((self.commands, self.sent), ([], []), "a blip restarts nothing")
        self.tick()
        self.assertEqual(self.commands, [self.cfg.database_restart])
        self.assertIn("database: the probe ended with 2: container is not running. Restarted", self.sent[-1])
        self.assertIn("restarting", self.log)
        self.tick()
        self.assertIn("database: fine again", self.sent[-1])
        self.tick(5)
        self.assertEqual((len(self.commands), len(self.sent)), (1, 2), "a healthy stack is left alone")

    def test_restarts_are_bounded_in_the_window(self):
        self.up["server"], self.broken = False, True
        self.tick(30)
        self.assertEqual(self.commands, [self.cfg.server_restart] * 3)
        self.assertEqual(len(self.sent), 4)
        self.assertIn("needs you", self.sent[-1])
        self.clock += 3600
        self.tick()
        self.assertEqual(len(self.commands), 4)

    def test_zero_switches_restarts_or_their_bound_off(self):
        self.up["server"], self.broken = False, True
        self.cfg.failures_before_restart = 0
        self.tick(5)
        self.assertEqual((self.commands, len(self.sent)), ([], 1))
        self.cfg.failures_before_restart, self.cfg.max_restarts = 1, 0
        self.tick(5)
        self.assertEqual(len(self.commands), 5)
        self.cfg.interval_secs = 0
        self.tick(5)
        self.assertEqual(len(self.commands), 5)

    def test_a_recovering_database_is_not_interrupted(self):
        self.run_command = lambda argv, _: (75, "") if argv == self.cfg.database_probe else self.fail(argv)
        self.tick(10)
        self.assertEqual(len(self.sent), 1)
        self.assertIn("still starting", self.sent[0])

    def test_stalled_events_restart_the_server_once(self):
        self.lag = "9000"
        self.tick(20)
        self.assertEqual(self.commands, [self.cfg.server_restart])
        self.assertIn("did not help", self.sent[-1])

    def test_a_short_disk_is_cleaned_before_a_restart(self):
        self.up["database"], self.free = False, 10
        self.cfg.failures_before_restart, self.cfg.keep_dumps = 1, 2
        self.cfg.free_commands = [["prune-sandboxes"]]
        for stamp in (100, 200, 300, 400):
            (self.root / f"backups/agent_q-before-{stamp}.dump").touch()
        (self.root / "backups/by-hand.dump").touch()
        self.tick()
        self.assertEqual({p.name for p in (self.root / "backups").iterdir()},
                         {"agent_q-before-300.dump", "agent_q-before-400.dump", "by-hand.dump"})
        self.assertEqual(self.commands, [["prune-sandboxes"], self.cfg.database_restart])
        self.assertIn("disk: 10.0 GiB free, under 32", self.sent[0])
        self.free = 100
        self.tick()
        self.assertIn("disk: fine again", self.sent[-1])

    def test_nothing_is_restarted_while_an_operation_is_open(self):
        self.up["server"], self.free = False, 10
        self.cfg.failures_before_restart = 1
        self.cfg.free_commands = [["prune-sandboxes"]]
        for folder in ("claimed", "receipts"):
            (self.root / "spool" / folder).mkdir()
        claimed = self.root / "spool/claimed/op.json"
        claimed.write_text(json.dumps({"expires_at_ms": (self.clock + 120) * 1000}))
        self.tick(2)
        self.assertEqual((self.commands, self.sent), ([], []))
        self.tick(3)
        self.assertEqual((self.commands, len(self.sent)), ([], 1), "told once that it is overdue")
        (self.root / "spool/receipts/op.json").touch()
        with self.cfg.server_lock.open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            self.tick()
            self.assertEqual(self.commands, [])
        self.tick()
        self.assertEqual(self.commands, [["prune-sandboxes"], self.cfg.server_restart])

    def test_a_notice_that_could_not_be_sent_is_sent_later(self):
        self.up["database"], self.delivers = False, False
        self.tick(4)
        self.assertEqual(self.sent, [])
        self.delivers = True
        self.tick()
        self.assertEqual(len(self.sent), 1)
        self.assertRegex(self.sent[0], "(?s)Restarted.*fine again")

    def test_the_webhook_address_never_reaches_the_log(self):
        secret = self.root / "webhook"
        secret.write_text("not-a-url/private")
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertFalse(watchdog.send(secret, "text"))
        self.assertNotIn("private", out.getvalue())
        self.assertTrue(watchdog.send(None, "text"))

    def test_a_wrong_configuration_is_refused(self):
        path = self.root / "watchdog.toml"
        text = path.read_text()
        for wrong, reason in ((text + "\nextra = 1\n", "extra"), (text.replace("max_restarts = 3 ", "max_restarts = -1 "), "0 or more"),
                              (text.replace(f"{self.root}/spool", f"{self.root}/none"), "spool_dir")):
            path.write_text(wrong)
            with self.assertRaisesRegex(ValueError, reason):
                watchdog.load_config(path)


if __name__ == "__main__":
    unittest.main()
