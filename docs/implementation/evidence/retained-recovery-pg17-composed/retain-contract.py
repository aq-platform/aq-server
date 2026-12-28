"""Disposable direct retain contract; requires the same explicit pins as Rust tests."""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import uuid

for name in ('AQ_TEST_GIT_CANDIDATE', 'AQ_TEST_GIT_EXECUTABLE'):
    assert hashlib.sha256(Path(os.environ[name]).read_bytes()).hexdigest() == os.environ[name + '_SHA256']
git = os.environ['AQ_TEST_GIT_EXECUTABLE']
env = os.environ | dict(GIT_AUTHOR_NAME='Fixture', GIT_COMMITTER_NAME='Fixture',
                        GIT_AUTHOR_EMAIL='fixture@example.test', GIT_COMMITTER_EMAIL='fixture@example.test')
with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    def run(*args):
        return subprocess.run([git, *args], cwd=root, env=env, check=True, capture_output=True).stdout.decode().strip()
    run('init', '--bare', '--initial-branch=main', 'remote.git')
    run('clone', 'remote.git', 'seed')
    (root / 'seed/source').write_text('initial\n')
    run('-C', 'seed', 'add', '.')
    run('-C', 'seed', 'commit', '-m', 'initial')
    run('-C', 'seed', 'push', 'origin', 'HEAD:main')
    child = subprocess.Popen([os.environ['AQ_TEST_GIT_CANDIDATE'], '--state-dir', str(root / 'state'),
                              '--git-executable', git, '--listen', str(root / 'git.sock'), 'serve'])
    try:
        for _ in range(500):
            try:
                with socket.socket(socket.AF_UNIX) as check:
                    check.connect(str(root / 'git.sock'))
                break
            except (FileNotFoundError, ConnectionRefusedError):
                assert child.poll() is None
                time.sleep(.01)
        repo = str(uuid.uuid4())
        def rpc(operation, params, operation_id=None):
            ident = operation_id or str(uuid.uuid4())
            request = dict(protocol_version=1, request_id=ident, operation_id=ident,
                           operation=operation, repository_id=repo,
                           expected_binding_generation=0 if operation == 'repo.register' else 1, params=params)
            with socket.socket(socket.AF_UNIX) as stream:
                stream.connect(str(root / 'git.sock'))
                stream.sendall(json.dumps(request).encode() + b'\n')
                reply = json.loads(stream.makefile('rb').readline())
            print(json.dumps(dict(request=request, response=reply)), flush=True)
            assert reply['ok'], reply
            return reply
        caps = rpc('capabilities', {})
        assert 'repo.retain_ref' in caps['result']['operations']
        rpc('repo.register', dict(identity='qualification', mode='central', remote_url=str(root / 'remote.git'),
                                 allow_file_transport=True, allowed_refs=['refs/heads/main'], allowed_targets=['refs/heads/main']))
        original_id = str(uuid.uuid4())
        original = rpc('repo.retain_ref', {'ref': 'refs/heads/main'}, original_id)
        frozen = json.dumps(original['result'], sort_keys=True)
        time.sleep(1.1)
        fresh = rpc('repo.retain_ref', {'ref': 'refs/heads/main'})
        assert fresh['result']['head'] == original['result']['head']
        assert fresh['result']['retention_handle'] == original['result']['retention_handle']
        assert fresh['result']['synced_at_ms'] > original['result']['synced_at_ms']
        replay = rpc('repo.retain_ref', {'ref': 'refs/heads/main'}, original_id)
        assert json.dumps(replay['result'], sort_keys=True) == frozen
        status = replay['resource_status']['retained_ref']
        assert status['replayed'] and status['current']
        assert status['synced_at_ms'] == fresh['result']['synced_at_ms']
        print('distinct-ID fresh observation and immutable original replay: 2 passed, 0 failed')
    finally:
        child.terminate()
        assert child.wait() == 0
