#!/usr/bin/env python3
"""Exercise fleet provisioning and interrupted upgrades without a Docker daemon."""
import io
import json
import os
import uuid
from pathlib import Path
from runpy import run_path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

manager = run_path(str(Path(__file__).with_name('supervisor-service-manager.py')))
Fleet = manager['Fleet']
SCOPE = '836bd70d-f570-4876-b3ca-5e94c16fc929'
IMAGE = 'sha256:' + 'a' * 64
PREFIX = 'aq-ms1-supervisor-fixture-'
CODEX = {'native': '/opt/codex/codex', 'native_digest': 'b' * 64}
CLAUDE = {'native': '/opt/claude/claude', 'native_digest': 'c' * 64, 'secret_file': '/claude-login/token'}


class FleetTest(unittest.TestCase):
    def setUp(self):
        self.directory = self.enterContext(tempfile.TemporaryDirectory())
        self.calls = []
        self.enterContext(patch.dict(Fleet.create.__globals__, run=self.run_command))

    def run_command(self, args, data=None):
        self.calls.append((args, data))
        return b''

    def fleet(self, codex=True, claude=True):
        cfg = {'image': IMAGE, 'prefix': PREFIX, 'network': 'supervisors', 'service': {}}
        if codex:
            cfg['service'].update(CODEX)
        if claude:
            cfg['claude_subscription_dir'] = self.directory
            cfg['service']['claude'] = CLAUDE
        with patch.object(Fleet, 'validate_claude_login'):
            fleet = Fleet(cfg)
        fleet.validate_claude_login = lambda: None
        return fleet

    @unittest.skipUnless(os.geteuid() == 0, 'root-owned profile fixture requires root')
    def test_github_profiles_mount_read_only_without_copying_secret(self):
        directory = Path(self.directory)
        directory.chmod(0o700)
        profile = directory / 'owner-github'
        profile.write_text(str(uuid.uuid4()))
        profile.chmod(0o600)
        cfg = {'image': IMAGE, 'prefix': PREFIX, 'network': 'supervisors',
               'github_profiles_dir': self.directory,
               'service': dict(CODEX, github_profiles={'owner-github': '/github-profiles/owner-github'})}
        fleet = Fleet(cfg)
        with patch.object(fleet, 'container', return_value={}):
            fleet.create(PREFIX + SCOPE, SCOPE)
        cmd = next(args for args, _ in self.calls if args[:2] == ['docker', 'create'])
        self.assertIn(f'type=bind,src={directory},dst=/github-profiles,readonly', cmd)
        payload = next(data for args, data in self.calls if args[:2] == ['docker', 'cp'])
        self.assertNotIn(profile.read_bytes(), payload)
        self.assertFalse(fleet.matches_deployment({'Image': IMAGE}, {}))
        self.assertTrue(fleet.matches_deployment({'Image': IMAGE}, {
            '/github-profiles': {'Type': 'bind', 'RW': False, 'Source': self.directory}}))
        profile.chmod(0o644)
        with self.assertRaisesRegex(ValueError, 'mode-0600'):
            Fleet(cfg)

    def test_provisions_each_harness_combination(self):
        for codex, claude in [(True, False), (False, True), (True, True)]:
            with self.subTest(codex=codex, claude=claude):
                self.calls.clear()
                fleet = self.fleet(codex, claude)
                with patch.object(fleet, 'container', return_value={}):
                    fleet.create(PREFIX + SCOPE, SCOPE)
                cmd = next(args for args, _ in self.calls if args[:2] == ['docker', 'create'])
                self.assertIn(['--restart', 'unless-stopped'], [cmd[i:i + 2] for i in range(len(cmd))])
                self.assertFalse(any('dst=/login' in arg for arg in cmd))
                self.assertEqual(any(arg.endswith('dst=/claude-login,readonly') for arg in cmd), claude)
                payload = next(data for args, data in self.calls if args[:2] == ['docker', 'cp'])
                with tarfile.open(fileobj=io.BytesIO(payload)) as tar:
                    self.assertEqual(tar.getnames(), ['service.json'])
                    self.assertEqual(tar.getmember('service.json').mode, 0o600)
                    service = json.load(tar.extractfile('service.json'))
                self.assertEqual(service.get('claude'), CLAUDE if claude else None)
                self.assertEqual(service.get('native'), CODEX['native'] if codex else None)
                self.assertEqual(service['conversation_id'], SCOPE)
                self.assertEqual(service['image_digest'], IMAGE)

    def test_leased_codex_login_has_no_shared_volume_or_login_file(self):
        cfg = {'image': IMAGE, 'prefix': PREFIX, 'network': 'supervisors',
               'service': {'native': CODEX['native'], 'native_digest': CODEX['native_digest']}}
        fleet = Fleet(cfg)
        with patch.object(fleet, 'container', return_value={}):
            fleet.create(PREFIX + SCOPE, SCOPE)
        cmd = next(args for args, _ in self.calls if args[:2] == ['docker', 'create'])
        self.assertFalse(any('dst=/login' in arg for arg in cmd))
        payload = next(data for args, data in self.calls if args[:2] == ['docker', 'cp'])
        with tarfile.open(fileobj=io.BytesIO(payload)) as tar:
            service = json.load(tar.extractfile('service.json'))
        self.assertEqual(service['native'], CODEX['native'])
        self.assertNotIn('secret_file', service)
        # A retained controller that still mounts the shared login needs an upgrade.
        shared = {'/login': {'Name': PREFIX + 'login', 'Type': 'volume', 'RW': True}}
        self.assertFalse(fleet.matches_deployment({'Image': IMAGE}, shared))
        self.assertTrue(fleet.matches_deployment({'Image': IMAGE}, {}))
        for extra in [{'service': dict(CODEX, secret_file='/login/auth.json')}, {'subscription_file': '/fixture/auth.json'}]:
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                Fleet(dict(cfg, **extra))

    def test_recovery_candidate_starts_without_docker_restart_loop(self):
        fleet = self.fleet(codex=True, claude=False)
        with patch.object(fleet, 'container', return_value={}):
            fleet.create(PREFIX + SCOPE, SCOPE, restart_policy='no')
        cmd = next(args for args, _ in self.calls if args[:2] == ['docker', 'create'])
        self.assertEqual(cmd[cmd.index('--restart') + 1], 'no')

    def test_new_scope_requires_verified_runtime_even_without_recovery_configuration(self):
        fleet = self.fleet(codex=True, claude=False)
        with patch.object(fleet, 'container', return_value=None):
            with self.assertRaisesRegex(ValueError, 'No verified runtime'):
                fleet.ensure(SCOPE)
        self.assertFalse(self.calls, 'unverified fleet provisioning must have no effects')

    def test_disabled_stale_stop_is_rejected_before_moving_controller(self):
        fleet = self.fleet()
        record = {'State': {'Running': True}}
        with (patch.object(fleet, 'require_disabled'),
              patch.object(fleet, 'container', side_effect=[record, None]),
              patch.object(fleet, 'require_owned'),
              patch.object(fleet, 'stopped_at', return_value=None)):
            with self.assertRaisesRegex(ValueError, 'stopped report'):
                fleet.upgrade(SCOPE)
        self.assertFalse(any(args[1] in ['stop', 'rename', 'rm'] for args, _ in self.calls))

    def test_retries_interrupted_create_without_removing_backup_until_ready(self):
        fleet = self.fleet(codex=False)
        backup = {'Id': 'original', 'State': {'Status': 'exited', 'ExitCode': 0}}
        with (patch.object(fleet, 'container', side_effect=[None, backup, None, backup]),
              patch.object(fleet, 'require_disabled'),
              patch.object(fleet, 'require_owned'),
              patch.object(fleet, 'wait_for_replacement') as ready,
              patch.object(fleet, 'create', side_effect=[subprocess.CalledProcessError(1, []), None])):
            with self.assertRaises(subprocess.CalledProcessError):
                fleet.upgrade(SCOPE)
            self.assertFalse(any(args[1] == 'rm' for args, _ in self.calls))
            ready.assert_not_called()
            fleet.upgrade(SCOPE)
            ready.assert_called_once_with(PREFIX + SCOPE, SCOPE)
        self.assertIn((['docker', 'rm', 'original'], None), self.calls)

    def test_manual_upgrade_never_escalates_a_slow_clean_shutdown(self):
        fleet = self.fleet()
        record = {'Id': 'original', 'State': {'Running': True}}
        with (patch.object(fleet, 'container', side_effect=[record, None, record]),
              patch.object(fleet, 'require_disabled'),
              patch.object(fleet, 'require_stopped'),
              patch.object(fleet, 'require_owned')):
            with self.assertRaisesRegex(ValueError, 'without forced termination'):
                fleet.upgrade(SCOPE)
        self.assertIn((['docker', 'kill', '--signal', 'SIGTERM', 'original'], None), self.calls)
        self.assertFalse(any(args[1] in ['stop', 'rename', 'rm'] for args, _ in self.calls))


if __name__ == '__main__':
    unittest.main()
