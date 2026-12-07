#!/usr/bin/env python3
"""Manager fault injection; Docker/SQL boundaries are simulated, not live mail."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from supervisor_recovery import Blocked, Recovery

spec = importlib.util.spec_from_file_location('manager', Path(__file__).with_name('supervisor-service-manager.py'))
manager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manager)
SCOPE = '836bd70d-f570-4876-b3ca-5e94c16fc929'
OTHER = '490449dd-3475-4f3c-8a55-2f266ad09e98'
DISABLED = '7e0f6b36-6dd4-49ef-92e8-b062a5c088dd'
IMAGE = 'sha256:' + 'a' * 64
OLD = 'sha256:' + 'b' * 64
SERVER = 'sha256:' + 'c' * 64
NATIVE = 'd' * 64
REVISION = 'e' * 40
MESSAGE = 'cbe00383-f43e-4475-a3b6-a9189e4e96c7'


class RecoveryTest(unittest.TestCase):
    def setUp(self):
        self.directory = self.enterContext(tempfile.TemporaryDirectory())
        self.now = 1000
        self.enterContext(patch('supervisor_recovery.time.time', side_effect=lambda: self.now / 1000))
        self.commands = []
        self.fleet = manager.Fleet({
            'image': IMAGE, 'prefix': 'aq-ms1-supervisor-test-', 'network': 'test',
            'service': {'native': '/opt/codex/codex', 'native_digest': NATIVE}})
        self.config = {'state_file': self.directory + '/recovery.json', 'server_container': 'server',
                       'failure_ms': 100, 'stop_ms': 100, 'verify_ms': 100,
                       'runtime': {'server_image': SERVER, 'supervisor_image': IMAGE,
                                   'revision': REVISION, 'features': '', 'harnesses': {'codex': NATIVE}}}
        self.fleet.cfg['recovery'] = self.config
        self.containers = {}
        for scope in (SCOPE, OTHER, DISABLED):
            name = self.fleet.scope_name(scope)
            self.containers[name] = self.record(name, scope, OLD)
        self.views = {s: self.view() for s in (SCOPE, OTHER)}
        self.preserved = {'notes': 'Retain these notes', 'queues': [MESSAGE],
                          'worker_attempts': ['running-attempt'], 'settings': {'enabled': False}}
        self.before = copy.deepcopy(self.preserved)
        self.fleet.container = lambda name: copy.deepcopy(self.containers.get(name))
        self.fleet.create = self.create
        self.fleet.initialize = lambda target, scope, record: self.containers[target]['State'].update(Running=True, Status='running')
        self.reload()

    def reload(self):
        self.recovery = Recovery(self.fleet, self.command, manager.private)
        self.recovery.snapshot = lambda scope: copy.deepcopy(self.views.get(scope))
        self.fleet.recovery = self.recovery

    @staticmethod
    def view():
        return {'profile': {'harness': 'codex', 'model': 'selected-model'}, 'revision': 7,
                'session': {'phase': 'running', 'last_error': 'Controller step failed; retrying',
                            'heartbeat_at_ms': 1000, 'delivered_cursor': 0, 'inbox_cursor': 0,
                            'last_controller_step_at_ms': None, 'controller_errors': 0},
                'pending': [MESSAGE], 'read': {}, 'action_at': 0}

    @staticmethod
    def record(name, scope, image):
        return {'Id': name, 'Name': '/' + name, 'Image': image,
                'Config': {'Labels': {manager.SCOPE_LABEL: scope}},
                'HostConfig': {'RestartPolicy': {'Name': 'unless-stopped'}},
                'State': {'Running': True, 'Status': 'running', 'ExitCode': 0},
                'Mounts': [{'Destination': dest, 'Type': 'volume', 'Name': name + suffix, 'RW': True}
                           for dest, suffix in [('/state', '-state'), ('/workspace', '-workspace')]]}

    def command(self, args, data=None):
        self.commands.append(args)
        if args[:3] == ['docker', 'image', 'inspect']:
            return json.dumps([{'Id': args[3], 'Config': {'Labels': {
                'org.opencontainers.image.revision': REVISION,
                'io.agent-q.supervisor-features': ''}}}]).encode()
        if args[:2] == ['docker', 'inspect']:
            return json.dumps([{'Image': SERVER, 'State': {'Running': True}}]).encode()
        if args[:2] == ['docker', 'run']:
            return (NATIVE + '  /opt/codex/codex\n').encode()
        if args[:2] == ['docker', 'rename']:
            self.containers[args[3]] = self.containers.pop(args[2])
            self.containers[args[3]]['Name'] = '/' + args[3]
        return b''

    def create(self, name, scope, restart_policy='unless-stopped'):
        self.commands.append(['create', scope])
        self.containers[name] = self.record(name, scope, IMAGE)
        self.containers[name]['HostConfig']['RestartPolicy']['Name'] = restart_policy

    def tick(self, advance=101):
        self.now += advance
        for view in self.views.values():
            view['session']['heartbeat_at_ms'] = self.now
        return self.recovery.reconcile(list(self.views))

    def start(self):
        self.tick()
        self.tick()
        self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'stop')
        self.assertEqual(self.recovery.state['operations'][SCOPE]['deployment'], self.config['runtime'])

    def clean_stop(self):
        name = self.fleet.scope_name(SCOPE)
        self.containers[name]['State'].update(Running=False, Status='exited')
        self.views[SCOPE]['session'].update(phase='stopped', heartbeat_at_ms=self.now + 1)

    def verified(self, scope=SCOPE):
        self.views[scope]['session'].update(phase='running', last_error=None, controller_errors=0,
                                          last_controller_step_at_ms=self.now + 1, delivered_cursor=1)
        self.views[scope].update(pending=[], read={MESSAGE: self.now + 1}, action_at=self.now + 1)

    def test_fresh_heartbeat_failure_recovers_canary_then_fleet_without_owner_writes(self):
        disabled = self.fleet.scope_name(DISABLED)
        disabled_before = copy.deepcopy(self.containers[disabled])
        self.start()
        signals = [c for c in self.commands if c[:2] == ['docker', 'kill']]
        self.assertEqual(len(signals), 1)
        self.assertEqual(signals[0][2:4], ['--signal', 'SIGTERM'])
        self.assertNotIn(OTHER, self.recovery.state['operations'])
        self.clean_stop()
        self.tick()
        self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'verify')
        self.verified()
        self.tick()
        self.assertIsNotNone(self.recovery.state['promotion'])
        self.assertIn('verified-mail-and-tool', [e['action'] for e in self.recovery.state['operations'][SCOPE]['events']])
        self.tick()
        self.assertIn(OTHER, self.recovery.state['operations'])
        self.assertNotIn(DISABLED, self.recovery.state['operations'])
        self.assertNotIn(DISABLED, self.recovery.state['observations'])
        # The manually disabled scope's controller is never signalled,
        # renamed, recreated or re-enabled by recovery or fleet rollout.
        self.assertEqual(self.containers[disabled], disabled_before)
        self.assertFalse(any(disabled in arg or DISABLED in arg
                             for command in self.commands for arg in command))
        self.assertEqual(self.preserved, self.before)
        backup = self.containers[self.fleet.scope_name(SCOPE) + '-recovery-backup']
        self.assertEqual(backup['Image'], OLD)
        for command in self.commands:
            self.assertNotIn('stop', command)
            self.assertNotIn('rm', command)
            self.assertNotIn('SIGKILL', command)

    def test_mail_cursor_or_heartbeat_alone_cannot_promote(self):
        self.start()
        self.clean_stop()
        self.tick()
        self.views[SCOPE]['session'].update(phase='running', last_error=None, controller_errors=0,
                                          last_controller_step_at_ms=self.now + 1, delivered_cursor=1)
        self.tick(1)
        self.assertIsNone(self.recovery.state['promotion'])
        self.views[SCOPE].update(read={MESSAGE: self.now + 1}, pending=[])
        self.tick(1)
        self.assertIsNone(self.recovery.state['promotion'])
        self.views[SCOPE]['action_at'] = self.now + 1
        self.tick(1)
        self.assertIsNotNone(self.recovery.state['promotion'])

    def test_mail_read_during_old_controller_shutdown_cannot_qualify_replacement(self):
        self.start()
        self.views[SCOPE]['session']['delivered_cursor'] = 1
        self.views[SCOPE].update(pending=[], read={MESSAGE: self.now})
        self.clean_stop()
        self.tick()
        self.verified()
        self.tick(1)
        self.assertIsNone(self.recovery.state['promotion'])
        self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'verify')

    def test_uncertain_delivery_cursor_allows_actual_pending_message_read(self):
        self.start()
        # The old delivery journal advanced the cursor before an uncertain
        # paste. Mail is still queued, so a replacement's real read qualifies.
        self.views[SCOPE]['session']['delivered_cursor'] = 1
        self.clean_stop()
        self.tick()
        self.verified()
        self.tick(1)
        self.assertIsNotNone(self.recovery.state['promotion'])

    def test_old_error_and_last_success_are_independent_of_fresh_heartbeat(self):
        self.tick()
        self.views[SCOPE]['session']['last_controller_step_at_ms'] = self.now + 1
        self.tick(1)
        self.assertFalse(self.recovery.state['operations'])
        self.tick(101)
        self.assertTrue(self.recovery.state['operations'])

    def test_backlog_progress_does_not_mask_sustained_controller_failure(self):
        self.tick()
        self.views[SCOPE]['session']['delivered_cursor'] = 1
        self.views[OTHER]['session']['last_error'] = None
        self.tick()
        self.assertEqual(self.recovery.state['observations'][SCOPE]['progress_at'], self.now)
        self.assertEqual(self.recovery.state['observations'][SCOPE]['progress'], [1, 0])
        self.assertIn(SCOPE, self.recovery.state['operations'])
        self.assertNotIn(OTHER, self.recovery.state['operations'])

    def test_stop_timeout_never_escalates(self):
        self.start()
        self.tick()
        op = self.recovery.state['operations'][SCOPE]
        self.assertEqual(op['stage'], 'incident')
        self.assertIn('no forced termination', op['reason'])
        before = len(self.commands)
        self.reload()
        self.tick()
        self.assertFalse(any(c[:2] == ['docker', 'kill'] for c in self.commands[before:]))

    def test_bad_replacement_incident_holds_fleet_and_backup(self):
        self.start()
        self.clean_stop()
        self.tick()
        self.tick()
        op = self.recovery.state['operations'][SCOPE]
        self.assertEqual(op['stage'], 'incident')
        self.assertIn('pending mail read', op['reason'])
        self.assertIsNone(self.recovery.state['promotion'])
        self.assertNotIn(OTHER, self.recovery.state['operations'])
        self.assertIn(self.fleet.scope_name(SCOPE) + '-recovery-backup', self.containers)
        self.assertEqual(self.containers[self.fleet.scope_name(SCOPE)]['HostConfig']['RestartPolicy']['Name'], 'no')
        self.assertFalse(any('--restart=unless-stopped' in c for c in self.commands))
        self.assertIn('failed-replacement-clean-stop-requested', [e['action'] for e in op['events']])
        self.assertIn(['docker', 'kill', '--signal', 'SIGTERM', self.fleet.scope_name(SCOPE)], self.commands)

    def test_transient_failures_have_durable_bounded_retries(self):
        self.start()
        self.clean_stop()
        self.fleet.create = lambda *args, **kwargs: (_ for _ in ()).throw(OSError())
        for _ in range(3):
            self.tick(10000)
            self.reload()
        op = self.recovery.state['operations'][SCOPE]
        self.assertEqual(op['attempts'], 3)
        self.assertEqual(op['stage'], 'incident')
        self.assertIn('three times', op['reason'])
        events = copy.deepcopy(op['events'])
        self.tick(10000)
        self.assertEqual(events, op['events'])

    def test_interruption_after_rename_or_create_keeps_operation_and_mounts(self):
        for after_create in (False, True):
            with self.subTest(after_create=after_create):
                # Fresh setup inside each independent scenario.
                self.setUp()
                self.start()
                self.clean_stop()
                original_command = self.recovery.command
                original_create = self.fleet.create

                class Interrupted(BaseException):
                    pass

                def interrupt(args, data=None):
                    result = original_command(args, data)
                    if not after_create and args[:2] == ['docker', 'rename']:
                        raise Interrupted()
                    return result

                def create(name, scope, restart_policy='unless-stopped'):
                    original_create(name, scope, restart_policy)
                    raise Interrupted()

                self.recovery.command = interrupt
                if after_create:
                    self.fleet.create = create
                op_id = self.recovery.state['operations'][SCOPE]['id']
                with self.assertRaises(Interrupted):
                    self.tick()
                replacement_at = self.recovery.state['operations'][SCOPE].get('replacement_at')
                if after_create:
                    self.verified()
                self.reload()
                self.fleet.create = original_create
                self.tick(1)
                op = self.recovery.state['operations'][SCOPE]
                self.assertEqual(op['id'], op_id)
                self.assertEqual(op['stage'], 'verify')
                if after_create:
                    self.assertEqual(op['replacement_at'], replacement_at)
                    self.tick(1)
                    self.assertEqual(op['stage'], 'verified')
                self.assertEqual(sum(c == ['create', SCOPE] for c in self.commands), 1)
                ids = [e['operation_id'] for e in op['events']]
                self.assertEqual(len(ids), len(set(ids)))
                self.assertEqual(self.containers[self.fleet.scope_name(SCOPE)]['Mounts'], op['original']['mounts'])
                self.assertEqual(os.stat(self.recovery.path).st_mode & 0o777, 0o600)

    def test_manual_disable_pauses_inflight_recovery_without_enabling(self):
        self.start()
        del self.views[SCOPE]
        self.reload()
        count = len(self.commands)
        self.tick()
        self.assertFalse(any(c[:2] in (['docker', 'kill'], ['docker', 'rename']) for c in self.commands[count:]))
        self.assertEqual(self.preserved, self.before)

    def test_interruption_after_canary_verification_finishes_same_promotion(self):
        self.start()
        self.clean_stop()
        self.tick()
        self.verified()
        event = self.recovery.event
        operation_id = self.recovery.state['operations'][SCOPE]['id']

        class Interrupted(BaseException):
            pass

        def interrupt(op, action, now, reason=None):
            event(op, action, now, reason)
            if action == 'verified-mail-and-tool':
                raise Interrupted()

        self.recovery.event = interrupt
        with self.assertRaises(Interrupted):
            self.tick(1)
        self.reload()
        self.tick(1)
        self.assertIsNotNone(self.recovery.state['promotion'])
        self.assertIsNone(self.recovery.state['canary'])
        self.assertEqual(self.recovery.state['operations'][SCOPE]['id'], operation_id)
        self.assertEqual(sum(c == ['create', SCOPE] for c in self.commands), 1)

    def test_owner_profile_change_blocks_actuation(self):
        self.start()
        self.views[SCOPE]['profile']['model'] = 'owner-selected-new-model'
        self.tick(1)
        self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'incident')
        self.assertIn('Owner control changed', self.recovery.state['operations'][SCOPE]['reason'])

    def test_unrelated_clean_backup_is_not_adopted_as_interrupted_recovery(self):
        self.start()
        name = self.fleet.scope_name(SCOPE)
        backup = copy.deepcopy(self.containers[name])
        backup['Id'] = 'another-operation'
        backup['State'].update(Status='exited', Running=False)
        self.containers[name + '-recovery-backup'] = backup
        self.tick(1)
        op = self.recovery.state['operations'][SCOPE]
        self.assertEqual(op['stage'], 'incident')
        self.assertIn('another operation', op['reason'])
        self.assertNotIn(['create', SCOPE], self.commands)

    def test_verification_rejects_changed_durable_scope_mounts(self):
        self.start()
        self.clean_stop()
        self.tick()
        self.verified()
        self.containers[self.fleet.scope_name(SCOPE)]['Mounts'][0]['Name'] = 'foreign-state'
        self.tick(1)
        self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'verify')
        # Ownership errors use the same durable, bounded transient failure path.
        self.tick(10000)
        self.tick(10000)
        self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'incident')
        self.assertIsNone(self.recovery.state['promotion'])

    def test_unclean_or_unproven_stop_never_replaces_controller(self):
        for unclean in (False, True):
            with self.subTest(unclean=unclean):
                self.setUp()
                self.start()
                self.clean_stop()
                if unclean:
                    self.containers[self.fleet.scope_name(SCOPE)]['State']['ExitCode'] = 137
                else:
                    self.views[SCOPE]['session']['heartbeat_at_ms'] = 0
                    # tick() refreshes heartbeats, so fault the stopped phase too.
                    self.views[SCOPE]['session']['phase'] = 'running'
                self.tick(1)
                self.assertEqual(self.recovery.state['operations'][SCOPE]['stage'], 'incident')
                self.assertFalse(any(c[:2] == ['docker', 'rename'] for c in self.commands))

    def test_preflight_rechecks_deployed_server_after_cached_native_verification(self):
        self.recovery.preflight()
        original = self.command

        def changed(args, data=None):
            if args[:2] == ['docker', 'inspect']:
                return json.dumps([{'Image': OLD, 'State': {'Running': True}}]).encode()
            return original(args, data)

        self.recovery.command = changed
        with self.assertRaisesRegex(Blocked, 'deployed server differs'):
            self.recovery.preflight()

    def test_preflight_verifies_both_configured_native_harnesses(self):
        claude_digest = 'f' * 64
        self.fleet.claude_dir = Path(self.directory)
        self.fleet.cfg['service']['claude'] = {
            'native': '/opt/claude/claude', 'native_digest': claude_digest}
        self.config['runtime']['harnesses']['claude'] = claude_digest
        original = self.command

        def both(args, data=None):
            result = original(args, data)
            if args[:2] == ['docker', 'run'] and args[-1] == '/opt/claude/claude':
                return (claude_digest + '  /opt/claude/claude\n').encode()
            return result

        self.recovery.command = both
        self.assertTrue(self.recovery.preflight())
        executables = [c[-1] for c in self.commands if c[:2] == ['docker', 'run']]
        self.assertEqual(executables, ['/opt/codex/codex', '/opt/claude/claude'])

    def test_new_scope_creation_waits_for_native_canary_gate(self):
        # Exercise Fleet.ensure itself, not the fake create boundary.
        scope = '7d9df611-87f6-470f-af3f-fca78eb80f7f'
        with self.assertRaisesRegex(ValueError, 'awaits native canary'):
            self.fleet.ensure(scope)
        self.assertNotIn(['create', scope], self.commands)
        self.recovery.state['promotion'] = self.recovery.preflight()
        self.fleet.ensure(scope)
        self.assertIn(['create', scope], self.commands)

    def test_missing_runtime_and_version_skew_are_caught_before_any_stop(self):
        for fault in ('missing', 'server', 'revision', 'features', 'native', 'harnesses'):
            with self.subTest(fault=fault):
                self.setUp()
                original = self.command
                if fault == 'missing':
                    self.config.pop('runtime')
                elif fault == 'harnesses':
                    self.config['runtime']['harnesses'] = {}
                else:
                    def skew(args, data=None):
                        raw = original(args, data)
                        if fault == 'native' and args[:2] == ['docker', 'run']:
                            return b'mismatch'
                        if fault == 'server' and args[:2] == ['docker', 'inspect']:
                            return json.dumps([{'Image': OLD, 'State': {'Running': True}}]).encode()
                        if fault in ('revision', 'features') and args[:3] == ['docker', 'image', 'inspect']:
                            record = json.loads(raw)
                            key = 'org.opencontainers.image.revision' if fault == 'revision' else 'io.agent-q.supervisor-features'
                            record[0]['Config']['Labels'][key] = 'skew'
                            return json.dumps(record).encode()
                        return raw
                    self.recovery.command = skew
                self.tick()
                self.tick()
                self.assertTrue(self.recovery.state['blocked'])
                self.assertFalse(self.recovery.state['operations'])
                self.assertFalse(any(c[:2] == ['docker', 'kill'] for c in self.commands))

    def test_snapshot_reads_real_inbox_and_audit_without_mutating_database(self):
        recovery = Recovery(self.fleet, self.command, manager.private)
        queries = []
        self.fleet.query = lambda query: queries.append(query) or [json.dumps(self.view())]
        self.assertEqual(recovery.snapshot(SCOPE), self.view())
        self.assertIn('supervisor_inbox_receipts', queries[0])
        self.assertIn("a.decision='allow'", queries[0])
        self.assertIn("m.sender->>'kind'='owner'", queries[0])
        self.assertNotIn('UPDATE', queries[0])
        self.assertNotIn('DELETE', queries[0])
        with self.assertRaises(ValueError):
            recovery.snapshot('not-a-scope')


if __name__ == '__main__':
    unittest.main()
