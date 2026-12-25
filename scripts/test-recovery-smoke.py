#!/usr/bin/env python3
"""Check the restart comparison without Docker; live recovery remains a CI gate."""
import copy
import importlib.util
from pathlib import Path
import unittest
from unittest.mock import Mock

spec = importlib.util.spec_from_file_location("recovery_smoke", Path(__file__).with_name("recovery-smoke.py"))
recovery = importlib.util.module_from_spec(spec)
spec.loader.exec_module(recovery)


class RestartCompared(Exception):
    pass


class DaemonRestartTest(unittest.TestCase):
    def fixture(self, changed=None):
        fixture = Mock(spec=recovery.RecoveryFixture)
        fixture.case_data = {}
        fixture.proxy_events.side_effect = [[], [{"event": "partition_refused_before_forward"}]]
        fixture.poll.side_effect = lambda label, read: read()
        fixture.test_control.return_value = {"offset_ms": 0, "grant_ttl_ms": 30000}
        # Mutation receipts lack the metadata added by the inspection surface.
        authority = {"cancellation_id": "cancel", "grant": {"expires_at_ms": 30000}}
        fixture.cancel.return_value = authority
        before = {**authority, "node_id": "node", "worker_build": {
            "worker_version": "0.5.1+abcdef012345", "worker_commit": "abcdef012345"}}
        after = copy.deepcopy(before)
        if changed:
            changed(after)
        fixture.inspect.side_effect = [before, after]
        fixture.stopped_result.side_effect = RestartCompared
        return fixture

    def test_restart_compares_inspection_including_build_evidence(self):
        fixture = self.fixture()
        with self.assertRaises(RestartCompared):
            recovery.RecoveryFixture.case_daemon_restart(fixture)
        self.assertEqual(fixture.inspect.call_count, 2)
        self.assertEqual(fixture.case_data["before_restart"], fixture.case_data["after_restart"])

    def test_restart_still_rejects_authority_grant_or_build_changes(self):
        for field, change in [
            ("cancellation", lambda view: view.update(cancellation_id="changed")),
            ("grant expiry", lambda view: view["grant"].update(expires_at_ms=60000)),
            ("version", lambda view: view["worker_build"].update(worker_version="changed")),
            ("commit", lambda view: view["worker_build"].update(worker_commit="012345abcdef")),
        ]:
            with self.subTest(field=field):
                fixture = self.fixture(change)
                with self.assertRaisesRegex(AssertionError, "restart changed persisted"):
                    recovery.RecoveryFixture.case_daemon_restart(fixture)
                fixture.stopped_result.assert_not_called()
                self.assertNotEqual(fixture.case_data["before_restart"], fixture.case_data["after_restart"])


if __name__ == "__main__":
    unittest.main()
