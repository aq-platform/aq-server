#!/usr/bin/env python3
"""Mocked driver tests for the product image Git runtime checks.

These feed fixture probe output (as `docker run` would return it) to the real
host-side judgement and to product-smoke's verify_git_images. They are not
image results: the actual images are exercised by scripts/smoke and
scripts/execution-smoke in protected CI (docs/operations/git-runtime-pins.md).
"""
import base64
import copy
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import git_image_checks as checks  # noqa: E402


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CHECKER = load('git_candidate', 'scripts/check-git-candidate.py')
CANDIDATE = json.loads((ROOT / 'vendor/git-candidate.json').read_text())
WORKER = json.loads((ROOT / 'vendor/worker-candidate.json').read_text())
NATIVE = (ROOT / 'vendor/worker-native-sources.sha256').read_bytes()
FIXTURE_BINARY = 'a1' * 32


def b64(value):
    return base64.b64encode(json.dumps(value).encode()).decode()


def capabilities(contract):
    git = {key: contract['git'][key] for key in checks.CONTRACT_GIT_KEYS}
    git.update(feature_profiles=list(contract['git']['feature_profiles']), lfs=dict(contract['git']['lfs']),
               credential_profiles=True, unsupported_features=['shallow'])
    return {'protocol_version': 1, 'ok': True, 'result': {
        'version': contract['version'], 'protocol_version': contract['protocol_version'],
        'artifact_format_version': contract['artifact_format_version'],
        'state_format_version': contract['state_format_version'],
        'operations': list(reversed(contract['operations'])), 'git': git, 'limits': {'blob_bytes': 1}}}


def worker_pins(m):
    return {'builder': m['builder'], 'inputs': {
        'aq-git-source.tar.gz': {'version': m['version'], 'source_revision': m['source_revision'], 'sha256': m['archive_sha256']},
        'git-2.56.0.tar.xz': {'version': m['git']['version'], 'sha256': m['git']['sha256']},
        m['git_lfs']['archive']: {'version': m['git_lfs']['version'], 'sha256': m['git_lfs']['sha256'],
                                  'archive_member': m['git_lfs']['archive_member']}}}


def observation(candidate=CANDIDATE):
    """What the probe prints for a correct image, with fixture executable hashes."""
    data = checks.payload()
    attestation = {'schema_version': 1, 'component': 'aq-git', 'version': candidate['version'],
                   'source_revision': candidate['source_revision'], 'archive_sha256': candidate['archive_sha256'],
                   'builder': candidate['builder'], 'build_command': candidate['build_command'],
                   'rustc': 'rustc 1.96.1', 'target_triple': candidate['target_triple'],
                   'binary_sha256': FIXTURE_BINARY, 'binary_bytes': 4956760, 'glibc_max_required': '2.34'}
    lfs = f"git-lfs/{candidate['git_lfs']['version']} (GitHub; linux amd64; go 1.25)"
    return {
        'image_path': '/opt/aq-git-runtime/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
        'path_git': checks.GIT, 'path_git_lfs': checks.GIT_LFS, 'path_aq_git': checks.AQ_GIT,
        'usr_bin_git': checks.GIT, 'usr_bin_git_lfs': checks.GIT_LFS,
        'candidate': b64(candidate), 'attestation': b64(attestation), 'worker_pins': b64(worker_pins(candidate)),
        'worker_candidate': b64(WORKER), 'worker_version': f"aq-worker {WORKER['version']}+{WORKER['source_revision']}",
        'worker_native_sources': base64.b64encode(NATIVE).decode(),
        'sha_aq_git': FIXTURE_BINARY, 'sha_git': 'b2' * 32, 'sha_git_lfs': 'c3' * 32,
        'git_version': 'git version ' + candidate['git']['version'],
        'capabilities': b64(capabilities(candidate['contract'])),
        'lfs_client': 'present', 'lfs_version': lfs, 'lfs_via_git': lfs,
        'filter_clean': checks.LFS_FILTER,
        'pointer': base64.b64encode(checks.lfs_pointer(data)).decode(),
        'plain_blob': checks.sha256(checks.PLAIN), 'plain_checkout': checks.sha256(checks.PLAIN),
        'asset_checkout': f'{checks.sha256(data)}:{len(data)}',
        'hooks_installed': '', 'hook_ran': 'no', 'round_trip': 'complete'}


def render(observed):
    return ''.join(f'{key}={value}\n' for key, value in observed.items())


def worker_pin_check(pins):
    CHECKER.verify_worker_pin(CANDIDATE, pins, 'packaged worker')


class ImageCheckTests(unittest.TestCase):
    def verify(self, observed, pin=worker_pin_check):
        return checks.verify_image_runtime(checks.parse(render(observed)), CANDIDATE, worker_pin_check=pin)

    def refused(self, message, change, pin=worker_pin_check):
        observed = observation()
        change(observed)
        with self.assertRaisesRegex(ValueError, message):
            self.verify(observed, pin)

    def test_correct_image_produces_evidence(self):
        evidence = self.verify(observation())
        self.assertEqual(evidence['attestation']['binary_sha256'], FIXTURE_BINARY)
        self.assertEqual(evidence['round_trip']['asset_sha256'], checks.sha256(checks.payload()))
        self.assertIn('worker_pin', evidence)
        self.assertEqual(evidence['contract'], checks.contract_from_capabilities(
            capabilities(CANDIDATE['contract'])['result']))

    def test_wrong_binary_refused(self):
        self.refused('wrong aq-git binary', lambda o: o.update(sha_aq_git='d4' * 32))

    def test_attestation_for_other_source_refused(self):
        def change(o):
            attestation = json.loads(base64.b64decode(o['attestation']))
            attestation['source_revision'] = '9c013565e331ad4e9c596b623afe2dfb8653c035'
            o['attestation'] = b64(attestation)
        self.refused('attestation source_revision differs', change)

    def test_executable_needing_newer_glibc_refused(self):
        def change(o):
            attestation = json.loads(base64.b64decode(o['attestation']))
            attestation['glibc_max_required'] = '2.39'
            o['attestation'] = b64(attestation)
        self.refused('newer glibc', change)

    def test_missing_attestation_refused(self):
        self.refused('build attestation absent', lambda o: o.update(attestation='absent'))

    def test_unexpected_capability_refused(self):
        def extra_operation(o):
            reply = capabilities(CANDIDATE['contract'])
            reply['result']['operations'].append('repo.unpinned')
            o['capabilities'] = b64(reply)
        self.refused('unexpected aq-git capability.*repo.unpinned', extra_operation)

        def smudging(o):
            reply = capabilities(CANDIDATE['contract'])
            reply['result']['git']['lfs']['smudge'] = True
            o['capabilities'] = b64(reply)
        self.refused('unexpected aq-git capability.*git.lfs', smudging)

    def test_stale_aq_git_without_source_contract_refused(self):
        def stale(o):
            reply = capabilities(CANDIDATE['contract'])
            reply['result']['operations'] = [op for op in reply['result']['operations']
                                             if op not in ('lfs.read', 'submodules', 'repo.retain_commit')]
            reply['result']['git'].pop('direct_submodules')
            o['capabilities'] = b64(reply)
        self.refused('unexpected aq-git capability.*missing', stale)

    def test_failed_capability_probe_refused(self):
        self.refused('aq-git capabilities absent', lambda o: o.update(capabilities=''))

    def test_missing_git_lfs_client_refused(self):
        def missing(o):
            for key in ('lfs_version', 'lfs_via_git', 'pointer', 'round_trip', 'sha_git_lfs'):
                o.pop(key)
            o['lfs_client'] = 'missing'
        self.refused('missing Git LFS client', missing)

    def test_wrong_git_lfs_version_refused(self):
        self.refused('Git LFS client lfs_version differs', lambda o: o.update(lfs_version='git-lfs/3.7.0 (GitHub)'))

    def test_wrong_git_refused(self):
        self.refused('default Git executable differs', lambda o: o.update(git_version='git version 2.39.5'))

    def test_uncontrolled_path_refused(self):
        self.refused('uncontrolled PATH: path_git', lambda o: o.update(path_git='/usr/local/bin/git'))
        self.refused('uncontrolled PATH: path_git_lfs', lambda o: o.update(path_git_lfs='/usr/local/bin/git-lfs'))
        self.refused('not selected first', lambda o: o.update(image_path='/usr/bin:/opt/aq-git-runtime/bin'))

    def test_enabled_hooks_refused(self):
        self.refused('hook executed', lambda o: o.update(hook_ran='yes'))
        self.refused('installed repository hooks', lambda o: o.update(hooks_installed='post-checkout pre-push '))

    def test_failed_lfs_round_trip_refused(self):
        self.refused('unexpected pointer', lambda o: o.update(pointer=base64.b64encode(b'not a pointer').decode()))
        self.refused('did not restore', lambda o: o.update(asset_checkout=checks.sha256(b'pointer') + ':130'))
        self.refused('did not complete', lambda o: o.pop('round_trip'))

    def test_failed_plain_git_round_trip_refused(self):
        self.refused('plain Git round trip failed', lambda o: o.update(plain_checkout='0' * 64))

    def test_embedded_candidate_mismatch_refused(self):
        other = copy.deepcopy(CANDIDATE)
        other['source_revision'] = '9c013565e331ad4e9c596b623afe2dfb8653c035'
        self.refused('provenance differs from immutable candidate', lambda o: o.update(candidate=b64(other)))

    def test_stale_packaged_worker_pin_refused(self):
        def stale(o):
            pins = worker_pins(CANDIDATE)
            pins['inputs']['aq-git-source.tar.gz'].update(source_revision='f3660a89cbeac0e068105af2926dfdcb06a1daad',
                                                          version='0.1.0')
            o['worker_pins'] = b64(pins)
        self.refused('stale worker source pin', stale)
        self.refused('stale worker source pin', lambda o: o.update(worker_pins=b64({})))
        self.refused('aq-git source pin absent', lambda o: o.update(worker_pins='absent'))

    def test_server_role_does_not_need_worker_pin(self):
        observed = observation()
        observed['worker_pins'] = 'absent'
        self.assertNotIn('worker_pin', self.verify(observed, pin=None))

    @unittest.skipUnless(shutil.which('sh'), 'sh is required')
    def test_probe_is_valid_shell(self):
        subprocess.run(['sh', '-n', '-c', checks.PROBE], check=True)
        command = checks.probe_command('image@sha256:' + '0' * 64)
        self.assertEqual(command[:4], ['docker', 'run', '--rm', '--network'])
        self.assertEqual(command[4], 'none')


class ProductSmokeDriverTests(unittest.TestCase):
    """product-smoke's verify_git_images with docker replaced by fixture probe output."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        with patch.dict(os.environ, {'AQ_SMOKE_EVIDENCE_DIR': self.temp.name}):
            self.smoke = load('product_smoke', 'scripts/product-smoke.py')
            self.fixture = self.smoke.Fixture(False)
        self.addCleanup(self.fixture.directory.cleanup)
        self.snapshot = Path(self.temp.name) / 'source'
        (self.snapshot / 'vendor').mkdir(parents=True)
        shutil.copyfile(ROOT / 'vendor/git-candidate.json', self.snapshot / 'vendor/git-candidate.json')
        (self.snapshot / 'vendor/worker-native-sources.sha256').write_bytes(NATIVE)
        self.fixture.record.update(git_candidate=CANDIDATE, worker_candidate=WORKER,
                                   source_revision='e' * 40, images=[
                                       {'Id': 'sha256:' + '1' * 64, 'RepoTags': ['server:candidate'], 'RepoDigests': []},
                                       {'Id': 'sha256:' + '2' * 64, 'RepoTags': ['worker:candidate'], 'RepoDigests': []}])
        self.outputs = {'server-git-runtime': observation(), 'worker-git-runtime': observation()}
        self.commands = []

        def run(command, *, name, **kwargs):
            self.commands.append((name, command))
            return render(self.outputs[name])
        self.fixture.run = run

    def images(self):
        return self.smoke.Images('server:candidate', 'worker:candidate', 'fixture:candidate')

    def test_both_runtimes_are_probed_offline_and_qualification_recorded(self):
        self.fixture.verify_git_images(self.snapshot, self.images())
        self.assertEqual([name for name, _ in self.commands], ['server-git-runtime', 'worker-git-runtime'])
        for _, command in self.commands:
            self.assertIn('--network', command)
            self.assertEqual(command[command.index('--network') + 1], 'none')
        record = json.loads((Path(self.temp.name) / 'git-runtime-qualification.json').read_text())
        self.assertEqual(record['images']['worker']['id'], 'sha256:' + '2' * 64)
        self.assertEqual(record['images']['server']['aq_git_attestation']['binary_sha256'], FIXTURE_BINARY)
        self.assertEqual(record['git_candidate']['source_revision'], CANDIDATE['source_revision'])
        self.assertIn('worker_pin', self.fixture.record['git_runtime']['worker'])

    def test_stale_worker_image_pin_fails_product_qualification(self):
        pins = worker_pins(CANDIDATE)
        pins['inputs']['aq-git-source.tar.gz']['source_revision'] = 'f3660a89cbeac0e068105af2926dfdcb06a1daad'
        self.outputs['worker-git-runtime']['worker_pins'] = b64(pins)
        with self.assertRaisesRegex(ValueError, 'stale worker source pin'):
            self.fixture.verify_git_images(self.snapshot, self.images())

    def test_old_worker_executable_with_current_clients_is_refused(self):
        self.outputs['worker-git-runtime']['worker_version'] = 'aq-worker 0.5.1+' + 'd' * 40
        with self.assertRaisesRegex(ValueError, 'worker executable version differs'):
            self.fixture.verify_git_images(self.snapshot, self.images())

    def test_edited_worker_manifest_is_refused(self):
        self.outputs['worker-git-runtime']['worker_candidate'] = b64(dict(WORKER, source_revision='d' * 40))
        with self.assertRaisesRegex(ValueError, 'packaged worker candidate differs'):
            self.fixture.verify_git_images(self.snapshot, self.images())

    def test_native_source_evidence_is_required(self):
        del self.outputs['worker-git-runtime']['worker_native_sources']
        with self.assertRaisesRegex(ValueError, 'native source evidence differs'):
            self.fixture.verify_git_images(self.snapshot, self.images())

    def test_wrong_server_binary_fails(self):
        self.outputs['server-git-runtime']['sha_aq_git'] = 'ff' * 32
        with self.assertRaisesRegex(ValueError, 'wrong aq-git binary'):
            self.fixture.verify_git_images(self.snapshot, self.images())

    def test_snapshot_with_other_candidate_fails(self):
        other = dict(CANDIDATE, archive_sha256='0' * 64)
        (self.snapshot / 'vendor/git-candidate.json').write_text(json.dumps(other))
        with self.assertRaisesRegex(ValueError, 'another aq-git candidate'):
            self.fixture.verify_git_images(self.snapshot, self.images())


if __name__ == '__main__':
    unittest.main()
