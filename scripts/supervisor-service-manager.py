#!/usr/bin/env python3
"""Run the scoped central fleet. Private config, Docker access, no native agent.

Manages labelled, per-conversation containers and their harness logins.
Configured recovery replaces failed enabled controllers behind an approved
runtime and native canary gate. Explicit upgrades replace one disabled
controller while retaining its conversation, state and workspace.
"""
import argparse
from datetime import datetime
import fcntl
import io
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import tarfile
import time

import uuid
from supervisor_recovery import Recovery

SCOPE_LABEL = 'io.agent-q.supervisor.scope'
CLAUDE_NATIVE = '/opt/claude/claude'
CLAUDE_LOGIN = '/claude-login'

def run(args, data=None):
    return subprocess.run(args, input=data, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, check=True).stdout


def private(path):
    info = path.lstat()
    owned = info.st_uid == os.geteuid() and not info.st_mode & 0o077
    if not owned or not stat.S_ISREG(info.st_mode):
        raise ValueError('private manager file required')
    return path.read_bytes()


def archive(files):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode='w') as tar:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.mode, info.uid, info.gid, info.size = 0o600, 0, 0, len(data)
            tar.addfile(info, io.BytesIO(data))
    return out.getvalue()


def immutable_image(value):
    if not re.fullmatch(r'sha256:[0-9a-f]{64}', value):
        raise ValueError('immutable image required')
    return value


def scoped_prefix(value):
    if not value.startswith(('aq-supervisor-', 'aq-ms1-supervisor-')) or not value.replace('-', '').isalnum():
        raise ValueError('scoped namespace required')
    return value


class Fleet:
    def __init__(self, cfg):
        self.cfg = cfg
        self.image = immutable_image(cfg['image'])
        self.prefix = scoped_prefix(cfg['prefix'])
        codex = ('native', 'native_digest', 'secret_file')
        configured = [key for key in codex if cfg['service'].get(key) is not None]
        if configured and (configured != ['native', 'native_digest'] or 'subscription_file' in cfg):
            raise ValueError('a leased Codex login takes native and native_digest only')
        self.codex = bool(configured)

        self.github_dir = None
        profiles = cfg['service'].get('github_profiles', {})
        if profiles:
            directory = Path(cfg['github_profiles_dir'])
            if (not directory.is_absolute() or directory != directory.resolve(strict=True)
                    or any(c in str(directory) for c in ',"\n\r')):
                raise ValueError('canonical GitHub profile directory required')
            info = directory.stat()
            if info.st_uid != 0 or not stat.S_ISDIR(info.st_mode) or info.st_mode & 0o077:
                raise ValueError('root-owned private GitHub profile directory required')
            for name, path in profiles.items():
                if not re.fullmatch(r'[A-Za-z0-9_-]{1,64}', name) or path != '/github-profiles/' + name:
                    raise ValueError('GitHub profiles must name protected mounted files')
                info = (directory / name).lstat()
                if (info.st_uid != 0 or not stat.S_ISREG(info.st_mode)
                        or stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1
                        or not 1 <= info.st_size <= 4096):
                    raise ValueError('root-owned mode-0600 GitHub profile file required')
            self.github_dir = directory
        elif 'github_profiles_dir' in cfg:
            raise ValueError('GitHub profile directory requires service.github_profiles')

        self.claude_dir = None
        claude = cfg['service'].get('claude')
        if claude is not None:
            if (set(claude) != {'native', 'native_digest', 'secret_file'}
                    or claude['native'] != CLAUDE_NATIVE
                    or claude['secret_file'] != CLAUDE_LOGIN + '/token'
                    or not re.fullmatch(r'[0-9a-f]{64}', claude['native_digest'])):
                raise ValueError('pinned Claude supervisor configuration required')
            directory = Path(cfg['claude_subscription_dir'])
            if not directory.is_absolute() or any(c in str(directory) for c in ',\"\n\r'):
                raise ValueError('absolute Claude subscription directory required')
            if directory != directory.resolve(strict=True):
                raise ValueError('use the canonical Claude subscription directory path')
            self.claude_dir = directory
            self.validate_claude_login()
        elif 'claude_subscription_dir' in cfg:
            raise ValueError('Claude subscription directory requires service.claude')
        if not self.codex and self.claude_dir is None:
            raise ValueError('at least one supervisor harness is required')
        self.recovery = Recovery(self, run, private) if 'recovery' in cfg else None
        self.recovery_notice = False

    def validate_claude_login(self):
        info = self.claude_dir.stat()
        if info.st_uid != 0 or not stat.S_ISDIR(info.st_mode) or info.st_mode & 0o077:
            raise ValueError('root-owned private Claude subscription directory required')
        token = self.claude_dir / 'token'
        info = token.lstat()
        if info.st_uid != 0 or not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_size > 65536:
            raise ValueError('root-owned private Claude setup token required')
        value = token.read_bytes().rstrip(b'\r\n')
        if not value or not all(33 <= byte <= 126 for byte in value):
            raise ValueError('one-line Claude setup token required')

    def query(self, query):
        output = run(['docker', 'exec', '-i', self.cfg['postgres_container'], 'sh', '-c',
                      'export PGPASSWORD="$(cat /run/secrets/postgres_password)"; '
                      'exec psql -h 127.0.0.1 -U agent_q -d agent_q -At -v ON_ERROR_STOP=1'], query.encode())
        return output.decode().splitlines()

    def enabled_scopes(self):
        return self.query('SELECT conversation_id FROM supervisor_controls WHERE enabled ORDER BY conversation_id')

    def stopped_at(self, scope):
        rows = self.query(
            "SELECT r.heartbeat_at_ms FROM supervisor_controls c JOIN supervisor_sessions r USING(conversation_id) "
            f"WHERE NOT c.enabled AND c.conversation_id = '{scope}' "
            "AND r.phase = 'stopped' AND r.heartbeat_at_ms >= c.updated_at_ms"
        )
        return int(rows[0]) if len(rows) == 1 else None

    def require_disabled(self, scope):
        if self.query(f"SELECT enabled FROM supervisor_controls WHERE conversation_id = '{scope}'") != ['f']:
            raise ValueError('disable the supervisor before upgrading')

    def require_stopped(self, scope):
        if self.stopped_at(scope) is None:
            raise ValueError('disable the supervisor and wait for its stopped report before upgrading')

    def reconcile(self):
        if self.recovery is None and not self.recovery_notice:
            print('No verified runtime: configure private manager recovery; automatic supervisor recovery blocked', flush=True)
            self.recovery_notice = True
        try:
            scopes = self.enabled_scopes()
        except Exception:
            print('Supervisor fleet could not read enabled conversations', flush=True)
            return
        try:
            handled = self.recovery.reconcile(scopes) if self.recovery else set()
        except Exception:
            print('Supervisor recovery unavailable; inspect database, private journal and retained containers', flush=True)
            return
        for scope in scopes:
            if scope in handled:
                continue
            try:
                self.ensure(scope)
            except Exception:
                # Subprocess/config exceptions can contain private connection data.
                print('Supervisor fleet reconciliation needs inspection; retained containers unchanged', flush=True)

    def scope_name(self, scope):
        if str(uuid.UUID(scope)) != scope or uuid.UUID(scope).int == 0:
            raise ValueError('scope identity')
        return self.prefix + scope

    def container(self, name):
        found = run(['docker', 'container', 'ls', '-aq', '--filter', 'name=^/' + name + '$']).splitlines()
        if not found:
            return None
        if len(found) != 1:
            raise ValueError('ambiguous retained container')
        record = json.loads(run(['docker', 'inspect', found[0].decode()]))[0]
        if record['Name'] != '/' + name:
            raise ValueError('retained container name changed')
        return record

    def require_owned(self, record, name, scope):
        mounts = {m['Destination']: m for m in record['Mounts']}
        if (record['Config']['Labels'] or {}).get(SCOPE_LABEL) != scope:
            raise ValueError('retained supervisor has a different scope')
        for target, suffix in [('/state', '-state'), ('/workspace', '-workspace')]:
            mount = mounts.get(target, {})
            if mount.get('Type') != 'volume' or mount.get('Name') != name + suffix or not mount.get('RW'):
                raise ValueError('retained supervisor has unexpected durable mounts')
        return mounts

    def matches_deployment(self, record, mounts):
        if record['Image'] != self.image:
            return False
        if '/login' in mounts:
            return False
        github = mounts.get('/github-profiles')
        if self.github_dir is None:
            if github is not None:
                return False
        elif (github is None or github['Type'] != 'bind' or github['RW']
              or github['Source'] != str(self.github_dir)):
            return False
        claude = mounts.get(CLAUDE_LOGIN)
        if self.claude_dir is None:
            return claude is None
        return (claude is not None and claude['Type'] == 'bind' and not claude['RW']
                and claude['Source'] == str(self.claude_dir))

    def ensure(self, scope):
        name = self.scope_name(scope)
        record = self.container(name)
        if self.container(name + '-upgrade-backup'):
            raise ValueError('finish interrupted supervisor upgrade first')
        if record:
            mounts = self.require_owned(record, name, scope)
            if not self.matches_deployment(record, mounts):
                raise ValueError('retained supervisor needs explicit upgrade')
            if not record['State']['Running']:
                # A dead PID namespace may retain an uncertain generation.
                print('Retained supervisor is stopped: ' + scope, flush=True)
            return
        if self.recovery is None:
            raise ValueError('No verified runtime: configure manager recovery before fleet rollout')
        runtime = self.recovery.preflight()
        if self.recovery.state['promotion'] != runtime:
            raise ValueError('fleet rollout awaits native canary delivery and tool evidence')
        self.create(name, scope)

    def upgrade(self, scope):
        name = self.scope_name(scope)
        backup_name = name + '-upgrade-backup'
        self.require_disabled(scope)
        if self.claude_dir:
            self.validate_claude_login()
        run(['docker', 'image', 'inspect', self.image])

        record = self.container(name)
        backup = self.container(backup_name)
        if backup:
            self.require_owned(backup, name, scope)
            if backup['State']['Status'] != 'exited' or backup['State']['ExitCode'] != 0:
                raise ValueError('upgrade backup lacks a clean exit')
            if record:
                mounts = self.require_owned(record, name, scope)
                if not self.matches_deployment(record, mounts):
                    raise ValueError('retry with the same supervisor deployment')
                if not record['State']['Running']:
                    if record['State']['Status'] != 'created':
                        raise ValueError('replacement exited; inspect it before retrying')
                    self.initialize(record['Id'], scope, record)
            else:
                self.create(name, scope)
        else:
            if not record:
                raise ValueError('retained supervisor is required for upgrade')
            self.require_owned(record, name, scope)
            self.require_stopped(scope)
            if record['State']['Running']:
                run(['docker', 'update', '--restart=no', record['Id']])
                run(['docker', 'kill', '--signal', 'SIGTERM', record['Id']])
                record = self.container(name)
                if record['State']['Running']:
                    raise ValueError('clean controller shutdown pending; retry upgrade without forced termination')
            if record['State']['Status'] != 'exited' or record['State']['ExitCode'] != 0:
                raise ValueError('retained controller needs a clean exit before upgrade')
            self.require_stopped(scope)
            run(['docker', 'rename', record['Id'], backup_name])
            backup = record
            self.create(name, scope)

        # Keep the backup until the new controller has acquired the scope and
        # reported a stopped phase of its own.
        self.wait_for_replacement(name, scope)
        run(['docker', 'rm', backup['Id']])
        print('Upgraded supervisor: ' + scope, flush=True)

    def wait_for_replacement(self, name, scope):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            record = self.container(name)
            if not record or not record['State']['Running']:
                raise ValueError('replacement is not running; inspect retained containers')
            started = datetime.fromisoformat(record['State']['StartedAt'])
            reported = self.stopped_at(scope)
            if reported is not None and reported >= int(started.timestamp() * 1000):
                return
            time.sleep(0.5)
        raise ValueError('replacement did not report stopped; leave the scope disabled and retry')

    def create(self, name, scope, restart_policy='unless-stopped'):
        volume = name + '-state'
        run(['docker', 'volume', 'create', '--label', SCOPE_LABEL + '=' + scope, volume])
        cmd = ['docker', 'create', '--name', name, '--label', SCOPE_LABEL + '=' + scope,
               '--network', self.cfg['network'], '--read-only', '--tmpfs', '/tmp:rw,mode=1777',
               '--mount', 'type=volume,src=' + name + '-homes,dst=/native-homes', '--cpus', '0.5', '--memory', '2g', '--memory-swap', '2g',
               '--pids-limit', '512', '--stop-timeout', '60', '--restart', restart_policy, '--ulimit', 'core=0', '--security-opt', 'no-new-privileges',
               '--mount', 'type=volume,src=' + volume + ',dst=/state',
               '--mount', 'type=volume,src=' + name + '-workspace,dst=/workspace',
               '--log-opt', 'max-size=2m', '--log-opt', 'max-file=2']
        if self.github_dir:
            cmd.extend(['--mount', f'type=bind,src={self.github_dir},dst=/github-profiles,readonly'])
        if self.claude_dir:
            self.validate_claude_login()
            cmd.extend(['--mount', f'type=bind,src={self.claude_dir},dst={CLAUDE_LOGIN},readonly'])
        run(cmd + [self.image, 'serve', '/state/service.json'])
        self.initialize(name, scope, self.container(name))
        print('Created supervisor: ' + scope, flush=True)

    def initialize(self, target, scope, record):
        service = dict(self.cfg['service'], conversation_id=scope, image_digest=self.image)
        run(['docker', 'cp', '-', target + ':/state'], archive({'service.json': json.dumps(service).encode()}))
        egress = self.cfg.get('egress_network')
        if egress and egress not in (record['NetworkSettings']['Networks'] or {}):
            run(['docker', 'network', 'connect', egress, target])
        run(['docker', 'start', target])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('config', type=Path)
    parser.add_argument('command', nargs='?', choices=['upgrade', 'preflight'])
    parser.add_argument('scope', nargs='?')
    args = parser.parse_args()
    if (args.command == 'upgrade') != (args.scope is not None):
        parser.error('only upgrade requires exactly one conversation UUID')
    config = args.config.absolute()
    lock_path = config.with_name(config.name + '.lock')
    lock_fd = os.open(lock_path, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock_fd) as lock:
        if args.command == 'preflight':
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                fleet = Fleet(json.loads(private(config)))
                if fleet.recovery is None:
                    raise ValueError('No verified runtime: configure manager recovery')
                fleet.recovery.preflight()
                print('Supervisor release preflight passed; fleet promotion still requires native canary evidence', flush=True)
            except ValueError as error:
                from supervisor_recovery import Blocked
                print(str(error) if isinstance(error, Blocked) else 'No verified runtime: inspect private recovery configuration', flush=True)
                raise SystemExit(1) from None
            except (OSError, KeyError, subprocess.CalledProcessError):
                print('Release preflight unavailable: inspect deployed pair and harnesses', flush=True)
                raise SystemExit(1) from None
        elif args.command == 'upgrade':
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                Fleet(json.loads(private(config))).upgrade(args.scope)
            except ValueError:
                # Only report explicitly safe operational status.
                print('Supervisor upgrade needs inspection; check scope, stopped report, deployment and mounts', flush=True)
                raise SystemExit(1) from None
            except (OSError, KeyError, subprocess.CalledProcessError):
                print('Supervisor upgrade interrupted; inspect retained containers before retrying', flush=True)
                raise SystemExit(1) from None
        else:
            manage(Fleet(json.loads(private(config))), lock)


def manage(fleet, lock):
    stopping = False

    def stop(_signum, _frame):
        nonlocal stopping
        stopping = True

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    while not stopping:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            fleet.reconcile()
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)
        for _ in range(20):
            if stopping:
                break
            time.sleep(0.1)
    # Controller services remain alive and retain their independent lifecycle;
    # use the dashboard Stop command for a confirmed native stop.


if __name__ == '__main__':
    main()
