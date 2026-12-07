"""Manager-owned recovery. No supervisor RPCs, owner writes, or forced stops.

The private, fsynced journal is the retry budget and rollout gate. Keep it on
persistent manager storage alongside the private configuration and lock.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import time
import uuid


class Blocked(ValueError):
    """Only constant, public operational reasons may leave this module."""


class Recovery:
    def __init__(self, fleet, command, private):
        self.fleet, self.command = fleet, command
        self.cfg = fleet.cfg['recovery']
        self.path = Path(self.cfg['state_file'])
        if not self.path.is_absolute():
            raise ValueError('absolute persistent recovery state_file required')
        info = self.path.parent.stat()
        if info.st_uid != os.geteuid() or not stat.S_ISDIR(info.st_mode) or info.st_mode & 0o077:
            raise ValueError('private persistent manager directory required')
        self.verified_runtime = None
        self.state = json.loads(private(self.path)) if self.path.exists() else {
            'observations': {}, 'operations': {}, 'promotion': None, 'canary': None}

    def save(self):
        temporary = self.path.with_suffix('.tmp')
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, 'w') as out:
            json.dump(self.state, out, sort_keys=True)
            out.flush()
            os.fsync(out.fileno())
        os.replace(temporary, self.path)
        fd = os.open(self.path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def event(self, op, action, now, reason=None):
        # The operation/action pair remains the same across uncertain effects.
        event = {'operation_id': str(uuid.uuid5(uuid.UUID(op['id']), action)),
                 'action': action, 'at_ms': now, 'reason': reason}
        if not any(e['operation_id'] == event['operation_id'] for e in op['events']):
            op['events'].append(event)
        op['reason'] = reason
        self.save()

    def preflight(self):
        runtime = self.cfg.get('runtime')
        if not runtime:
            raise Blocked('No verified runtime: install an approved immutable server/supervisor pair')
        image = self.fleet.image
        server = runtime.get('server_image', '')
        revision = runtime.get('revision', '')
        features = runtime.get('features')
        if (runtime.get('supervisor_image') != image
                or not re.fullmatch(r'sha256:[0-9a-f]{64}', server)
                or not re.fullmatch(r'[0-9a-f]{40}', revision)
                or not isinstance(features, str)):
            raise Blocked('No verified runtime: approved image pair/revision/features do not match')
        deployed = json.loads(self.command(['docker', 'inspect', self.cfg['server_container']]))[0]
        if deployed['Image'] != server or not deployed['State']['Running']:
            raise Blocked('Release preflight: deployed server differs from approved pair')
        identity = hashlib.sha256(json.dumps(runtime, sort_keys=True).encode()).hexdigest()
        if self.verified_runtime == identity:
            return identity
        for candidate in (server, image):
            record = json.loads(self.command(['docker', 'image', 'inspect', candidate]))[0]
            labels = record['Config'].get('Labels') or {}
            if (record['Id'] != candidate
                    or labels.get('org.opencontainers.image.revision') != revision
                    or labels.get('io.agent-q.supervisor-features') != features):
                raise Blocked('Release preflight: server/supervisor version or feature skew')
        service = self.fleet.cfg['service']
        natives = {}
        if self.fleet.codex:
            natives['codex'] = (service['native'], service['native_digest'])
        if self.fleet.claude_dir:
            natives['claude'] = (service['claude']['native'], service['claude']['native_digest'])
        if runtime.get('harnesses') != {k: v[1] for k, v in natives.items()}:
            raise Blocked('Release preflight: configured native harnesses differ from approved runtime')
        for native, digest in natives.values():
            actual = self.command(['docker', 'run', '--rm', '--network', 'none', '--read-only',
                                   '--entrypoint', 'sha256sum', image, native]).decode().split()
            if not actual or actual[0] != digest:
                raise Blocked('Release preflight: native executable digest mismatch')
        self.verified_runtime = identity
        return identity

    def snapshot(self, scope):
        self.fleet.scope_name(scope)
        # to_jsonb tolerates the old controller's NULL health columns; errors
        # are independently timed below. Mail reads use exactly the inbox's
        # owner/internal recipient filters. Never write queues or attempts.
        rows = self.fleet.query(f"""
SELECT json_build_object(
 'profile',c.profile,'revision',c.revision,'session',to_jsonb(s),
 'pending',COALESCE((SELECT json_agg(m.message_id ORDER BY m.cursor) FROM mailbox_messages m
 LEFT JOIN supervisor_inbox_receipts r USING(message_id)
 WHERE ((m.thread_id=i.conversation_id AND m.recipient->>'kind'='global_supervisor'
 AND m.sender->>'kind'='owner') OR (m.thread_id=i.inbox_id
 AND m.recipient->>'kind'='supervisor_inbox')) AND r.message_id IS NULL),'[]'::json),
 'read',COALESCE((SELECT json_object_agg(r.message_id::text,r.acknowledged_at_ms) FROM mailbox_messages m
 JOIN supervisor_inbox_receipts r USING(message_id) WHERE r.disposition='read'
 AND m.thread_id IN (i.conversation_id,i.inbox_id)),'{{}}'::json),
 'action_at',COALESCE((SELECT max(recorded_at_ms) FROM supervisor_actions a
 WHERE a.conversation_id=c.conversation_id AND a.decision='allow'
 AND a.command IN ('message.body','message.inbox','message.ack')),0))
FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id)
LEFT JOIN supervisor_sessions s USING(conversation_id)
WHERE c.enabled AND c.conversation_id='{scope}'
""")
        return json.loads(rows[0]) if rows else None

    @staticmethod
    def progress(snapshot):
        session = snapshot['session'] or {}
        return [session.get('delivered_cursor', 0), session.get('inbox_cursor', 0)]

    def observe(self, scope, snapshot, now):
        session = snapshot['session'] or {}
        progress = self.progress(snapshot)
        previous = self.state['observations'].get(scope)
        error = bool(session.get('last_error') or session.get('controller_errors'))
        if previous is None:
            previous = {'since': now, 'progress': progress, 'progress_at': now}
        if previous['progress'] != progress:
            previous.update(progress=progress, progress_at=now)
        if not error or not previous.get('error'):
            previous['since'] = now
        previous['error'] = error
        self.state['observations'][scope] = previous
        stale = session.get('last_controller_step_at_ms')
        # Neither fresh heartbeats nor a still-working native CLI can conceal
        # sustained failure of the independent controller/settings pass.
        return (error and now - previous['since'] >= self.cfg.get('failure_ms', 120000)
                and (stale is None or now - stale >= self.cfg.get('failure_ms', 120000)))

    def incident(self, op, reason, now):
        op['stage'] = 'incident'
        self.event(op, 'incident', now, reason)
        print(f"Supervisor recovery incident {op['id']}: {reason}; inspect retained containers and journal", flush=True)

    def reconcile(self, scopes):
        now = int(time.time() * 1000)
        # Drop observation windows for manually disabled scopes; never enable
        # them and never count their disabled time toward a failure window.
        self.state['observations'] = {k: v for k, v in self.state['observations'].items() if k in scopes}
        snapshots = {scope: self.snapshot(scope) for scope in scopes}
        failed = [s for s, view in snapshots.items() if view and self.observe(s, view, now)]
        handled = {s for s, op in self.state['operations'].items() if op['stage'] != 'verified'}
        active = [s for s in handled if s in scopes]
        try:
            runtime = self.preflight()
        except Blocked as error:
            self.state['blocked'] = str(error)
            self.save()
            print(str(error), flush=True)
            return handled | set(failed)
        except Exception:
            self.state['blocked'] = 'Release preflight unavailable: inspect deployed pair and harnesses'
            self.save()
            print(self.state['blocked'], flush=True)
            return handled | set(failed)
        self.state['blocked'] = None
        if self.state['promotion'] != runtime:
            canary = self.state['canary']
            if canary is None:
                canary = next((s for s in failed if snapshots[s]['pending']), None)
                self.state['canary'] = canary
            active = [canary] if canary in scopes else []
            if canary is None:
                self.state['blocked'] = 'Canary blocked: need a failed previously enabled scope with pending mail'
        else:
            active = sorted(set(active) | set(failed))
        for scope in active:
            view = snapshots[scope]
            if view is None:
                continue
            op = self.state['operations'].get(scope)
            # Verification is durable before promotion. If the manager died
            # between those writes, recheck the same canary without stopping it
            # or launching another native session. A newly failed canary cannot
            # promote from its earlier evidence alone.
            if (op and op['stage'] == 'verified' and op['runtime'] == runtime
                    and self.state['canary'] == scope):
                op['stage'] = 'verify'
            if op is None or op['stage'] == 'verified':
                op = {'id': str(uuid.uuid4()), 'runtime': runtime, 'stage': 'stop',
                      'deployment': json.loads(json.dumps(self.cfg['runtime'])),
                      'attempts': 0, 'retry_at': 0, 'events': [], 'reason': None,
                      'baseline': view, 'started': now}
                self.state['operations'][scope] = op
                self.event(op, 'planned', now)
            handled.add(scope)
            if op['stage'] == 'incident' or now < op['retry_at']:
                continue
            try:
                if op['runtime'] != runtime:
                    raise Blocked('Recovery runtime changed: restore the journaled approved pair')
                self.advance(scope, op, view, now)
                if op['stage'] == 'verified' and self.state['canary'] == scope:
                    self.state['promotion'] = runtime
                    self.state['canary'] = None
                    self.event(op, 'fleet-promotion', now)
            except Blocked as error:
                self.incident(op, str(error), now)
            except Exception:
                op['attempts'] += 1
                if op['attempts'] >= 3:
                    self.incident(op, 'Recovery failed three times: inspect backup, replacement logs, database and mounts', now)
                else:
                    op['retry_at'] = now + 2000 * 2 ** op['attempts']
                    self.event(op, 'retry-' + str(op['attempts']), now, 'Recovery action unavailable; retry scheduled')
        self.save()
        return handled

    def advance(self, scope, op, view, now):
        fleet = self.fleet
        name = fleet.scope_name(scope)
        backup_name = name + '-recovery-backup'
        # Re-read control immediately before every side effect. The manager
        # owns container lifecycle, never the owner's enable/profile/settings.
        current = self.snapshot(scope)
        if current is None:
            return
        if (current['profile'], current['revision']) != (op['baseline']['profile'], op['baseline']['revision']):
            raise Blocked('Owner control changed during recovery: inspect before resuming')
        if fleet.container(name + '-upgrade-backup'):
            raise Blocked('Interrupted manual upgrade: finish it before manager recovery')
        record, backup = fleet.container(name), fleet.container(backup_name)
        if backup:
            fleet.require_owned(backup, name, scope)
            self.clean(backup)
            if op.get('original', {}).get('container_id') != backup['Id']:
                raise Blocked('Recovery backup belongs to another operation: preserve it and inspect the journal')
            if op['stage'] == 'stop':
                op['stage'] = 'replace'
                self.save()
        if op['stage'] == 'stop':
            if not record:
                raise Blocked('Original controller missing: inspect durable scope mounts')
            fleet.require_owned(record, name, scope)
            if 'original' not in op:
                op['original'] = {'image': record['Image'], 'container_id': record['Id'],
                                  'mounts': record['Mounts'],
                                  'restart_policy': record['HostConfig']['RestartPolicy']}
                self.event(op, 'original-retained', now)
            if record['State']['Running']:
                if 'stop_at' not in op:
                    op['stop_at'] = now
                    self.event(op, 'clean-stop-requested', now)
                # No Docker stop deadline (which escalates to SIGKILL).
                self.command(['docker', 'update', '--restart=no', record['Id']])
                self.command(['docker', 'kill', '--signal', 'SIGTERM', record['Id']])
                if now - op['stop_at'] > self.cfg.get('stop_ms', 120000):
                    raise Blocked('Clean stop pending: inspect controller stop proof; no forced termination permitted')
                return
            self.clean(record)
            stopped = current['session'] or {}
            if (stopped.get('phase') != 'stopped'
                    or stopped.get('heartbeat_at_ms', 0) < op.get('stop_at', op['started'])):
                raise Blocked('Original controller exited without a current stopped proof; retain it for inspection')
            self.event(op, 'backup-retained', now)
            self.command(['docker', 'rename', record['Id'], backup_name])
            op['stage'] = 'replace'
            self.save()
            record = None
        if op['stage'] == 'replace':
            if not backup:
                backup = fleet.container(backup_name)
                if not backup:
                    raise Blocked('Recovery backup missing: inspect durable scope mounts')
                fleet.require_owned(backup, name, scope)
                self.clean(backup)
            if 'replacement_at' not in op:
                op['replacement_at'] = now
                # The old native may read mail during graceful shutdown.
                # Only progress from the clean-stop boundary can qualify
                # the replacement, and this boundary survives interrupted create.
                op['delivery_baseline'] = current
            self.event(op, 'replacement-requested', now)
            if record:
                mounts = fleet.require_owned(record, name, scope)
                if not fleet.matches_deployment(record, mounts):
                    raise Blocked('Replacement deployment differs: restore the approved runtime')
                if record['State']['Status'] == 'created':
                    fleet.initialize(record['Id'], scope, record)
                elif not record['State']['Running']:
                    raise Blocked('Replacement exited: inspect logs; clean backup retained')
            else:
                # A bad candidate must not acquire Docker's unbounded restart
                # loop while the manager's own attempts are budgeted.
                fleet.create(name, scope, restart_policy='no')
            op['stage'] = 'verify'
            self.event(op, 'replacement-started', now)
            return
        if op['stage'] == 'verify':
            if not record or not record['State']['Running']:
                raise Blocked('Replacement stopped: inspect logs; clean backup retained')
            mounts = fleet.require_owned(record, name, scope)
            if not fleet.matches_deployment(record, mounts):
                raise Blocked('Replacement deployment changed during verification: restore approved runtime and mounts')
            session = view['session'] or {}
            healthy = (session.get('phase') == 'running'
                       and (session.get('last_controller_step_at_ms') or 0) > op['replacement_at']
                       and not session.get('controller_errors'))
            canary = self.state['canary'] == scope
            baseline = op['delivery_baseline']
            # A cursor can already be journaled before an uncertain paste.
            # The queued -> read transition is the actual backlog progress.
            delivered = (any(view['read'].get(m, 0) > op['replacement_at'] and m not in view['pending']
                             for m in baseline['pending'])
                         and view['action_at'] > op['replacement_at'])
            if healthy and (not canary or delivered):
                self.event(op, 'restart-policy-restore-requested', now)
                self.command(['docker', 'update', '--restart=unless-stopped', record['Id']])
                op['stage'] = 'verified'
                op['evidence'] = view
                self.event(op, 'verified-mail-and-tool' if canary else 'verified-controller', now)
            elif now - op['replacement_at'] > self.cfg.get('verify_ms', 180000):
                self.event(op, 'failed-replacement-clean-stop-requested', now)
                self.command(['docker', 'update', '--restart=no', record['Id']])
                self.command(['docker', 'kill', '--signal', 'SIGTERM', record['Id']])
                raise Blocked('Replacement verification failed: require a successful controller step, pending mail read and native inbox command; backup retained')

    @staticmethod
    def clean(record):
        if record['State']['Status'] != 'exited' or record['State']['ExitCode'] != 0:
            raise Blocked('Controller lacks clean exit: inspect retained container; no forced termination permitted')
