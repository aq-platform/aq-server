#!/usr/bin/env python3
"""Exercise the aq-git/Git/Git LFS pins, their fetch and refresh, including refusals.

Fixture artifacts and hashes only: a local fixture Git repository stands in for
the protected remote and small files stand in for release archives. Network,
Docker and a sibling checkout are never used.
"""
import gzip
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import runtime_inputs  # noqa: E402


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CHECKER = load('git_candidate', 'scripts/check-git-candidate.py')
REFRESH = load('refresh_runtime_inputs', 'scripts/refresh-runtime-inputs.py')
GIT = shutil.which('git')


def sha(data):
    return hashlib.sha256(data).hexdigest()


def targz(members):
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode='w:gz') as tar:
        for name, data in members.items():
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), 0o755
            tar.addfile(info, io.BytesIO(data))
    return stream.getvalue()


def worker_pins(m, **changes):
    inputs = {
        'aq-git-source.tar.gz': {'version': m['version'], 'repository': m['repository'].removesuffix('.git'),
                                 'source_revision': m['source_revision'], 'sha256': m['archive_sha256']},
        f"git-{m['git']['version']}.tar.xz": {'version': m['git']['version'], 'sha256': m['git']['sha256']},
        m['git_lfs']['archive']: {'version': m['git_lfs']['version'], 'url': m['git_lfs']['url'],
                                  'archive_member': m['git_lfs']['archive_member'], 'sha256': m['git_lfs']['sha256']},
    }
    for key, value in changes.items():
        name, field = key.split('__')
        name = {'aq_git': 'aq-git-source.tar.gz', 'lfs': m['git_lfs']['archive']}[name]
        inputs[name][field] = value
    return {'schema_version': 1, 'builder': m['builder'], 'runtime': m['runtime'], 'inputs': inputs}


class FixtureRoot(unittest.TestCase):
    """A product root holding fixture inputs; Dockerfiles regenerated from its manifest."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / 'vendor').mkdir()
        (self.root / 'scripts').mkdir()
        for name in ('Dockerfile', 'Dockerfile.worker', 'scripts/Dockerfile.aq-git',
                     'vendor/worker-native-sources.sha256'):
            shutil.copyfile(ROOT / name, self.root / name)
        self.manifest = json.loads((ROOT / 'vendor/git-candidate.json').read_text())
        git_release = self.root / 'vendor' / self.manifest['git']['archive']
        git_release.parent.mkdir(parents=True)
        git_release.write_bytes(b'fixture Git release')
        self.manifest['git']['sha256'] = sha(b'fixture Git release')
        self.save_manifest()
        self.write_worker(worker_pins(self.manifest))
        REFRESH.write_stages(self.root, self.manifest)
        self.env = patch.dict(os.environ, {'AQ_GIT_BIN': '', 'AQ_GIT_SOURCE_DIR': ''})
        self.env.start()
        self.addCleanup(self.env.stop)

    def save_manifest(self):
        (self.root / 'vendor/git-candidate.json').write_text(json.dumps(self.manifest, indent=2))

    def write_worker(self, pins, member='packaging/native-runtime/pins.json'):
        archive = targz({member: json.dumps(pins).encode(), 'Cargo.toml': b'[workspace]\n'})
        (self.root / 'vendor/aq-worker-source.tar.gz').write_bytes(archive)
        (self.root / 'vendor/worker-candidate.json').write_text(json.dumps(
            {'source_revision': 'f' * 40, 'archive': 'aq-worker-source.tar.gz', 'archive_sha256': sha(archive)}))

    def candidate(self):
        return CHECKER.candidate(official=True, root=self.root)


class CandidateTests(FixtureRoot):
    def test_committed_candidate_is_accepted(self):
        with patch.dict(os.environ, {'AQ_GIT_BIN': '', 'AQ_GIT_SOURCE_DIR': ''}):
            manifest = CHECKER.candidate(official=True)
        self.assertEqual(manifest['source_revision'], '71a9f7bd3edf807403d548492361b75c4c70a89e')
        self.assertEqual(manifest['archive_sha256'], '711d850f9fd1b60f2f65351f369ca15dfeac2b8a27af5e245e28813bfc979225')
        self.assertIn('lfs_v1', manifest['contract']['git']['feature_profiles'])

    def test_fixture_candidate_is_accepted(self):
        self.assertEqual(self.candidate()['git_lfs']['version'], self.manifest['git_lfs']['version'])

    def test_altered_git_release_refused(self):
        (self.root / 'vendor' / self.manifest['git']['archive']).write_bytes(b'altered')
        with self.assertRaisesRegex(ValueError, 'Git runtime source digest mismatch'):
            self.candidate()

    def test_stale_worker_source_pin_refused_with_current_central_pin(self):
        self.write_worker(worker_pins(self.manifest, aq_git__source_revision='f3660a89cbeac0e068105af2926dfdcb06a1daad',
                                      aq_git__sha256='8' * 64, aq_git__version='0.1.0'))
        with self.assertRaisesRegex(ValueError, 'stale worker source pin.*aq-git source_revision'):
            self.candidate()

    def test_worker_without_runtime_pin_refused(self):
        self.write_worker(worker_pins(self.manifest), member='README.md')
        with self.assertRaisesRegex(ValueError, 'stale worker source pin.*has no packaging'):
            self.candidate()

    def test_worker_with_other_git_lfs_refused(self):
        self.write_worker(worker_pins(self.manifest, lfs__sha256='0' * 64))
        with self.assertRaisesRegex(ValueError, 'stale worker source pin.*Git LFS sha256'):
            self.candidate()

    def test_altered_worker_archive_refused(self):
        with (self.root / 'vendor/aq-worker-source.tar.gz').open('ab') as stream:
            stream.write(b'x')
        with self.assertRaisesRegex(ValueError, 'worker source archive digest mismatch'):
            self.candidate()

    def test_embedded_stage_drift_refused(self):
        dockerfile = self.root / 'Dockerfile.worker'
        dockerfile.write_text(dockerfile.read_text().replace('WORKDIR /src', 'WORKDIR /drift', 1))
        with self.assertRaisesRegex(ValueError, 'Dockerfile.worker: pinned aq-git builders drifted'):
            self.candidate()

    def test_canonical_drift_refused(self):
        canonical = self.root / 'scripts/Dockerfile.aq-git'
        canonical.write_text(canonical.read_text().replace('sha256sum -c -', 'true', 1))
        with self.assertRaisesRegex(ValueError, 'drifted from vendor/git-candidate.json'):
            self.candidate()

    def test_consumer_without_git_lfs_refused(self):
        dockerfile = self.root / 'Dockerfile'
        dockerfile.write_text(dockerfile.read_text().replace(' && ln -s /opt/aq-git-runtime/bin/git-lfs /usr/bin/git-lfs', ''))
        with self.assertRaisesRegex(ValueError, 'Dockerfile: runtime must install'):
            self.candidate()

    def test_manifest_identity_refusals(self):
        cases = {'source_revision': ('71a9f7bd', 'full revision'),
                 'builder': ('rust:1.96.1-bookworm', 'digest-pinned'),
                 'repository': ('http://github.com/aq-platform/aq-git.git', 'HTTPS'),
                 'archive_sha256': ('711d', 'archive SHA-256')}
        for key, (value, message) in cases.items():
            with self.subTest(key=key):
                manifest = dict(self.manifest, **{key: value})
                with self.assertRaisesRegex(ValueError, message):
                    CHECKER.validate_manifest(manifest)
        unsafe = json.loads(json.dumps(self.manifest))
        unsafe['git']['archive'] = '../outside.tar.xz'
        with self.assertRaisesRegex(ValueError, 'unsafe retained input path'):
            CHECKER.validate_manifest(unsafe)

    def test_official_overrides_refused(self):
        for name in ('AQ_GIT_BIN', 'AQ_GIT_SOURCE_DIR'):
            with self.subTest(name=name), patch.dict(os.environ, {name: '/local/override'}):
                with self.assertRaisesRegex(ValueError, 'reject local'):
                    self.candidate()

    def test_stages_check_and_regeneration(self):
        self.manifest['git_lfs']['sha256'] = '1' * 64
        self.write_worker(worker_pins(self.manifest))
        self.save_manifest()
        with self.assertRaisesRegex(ValueError, 'generated aq-git stages are stale'):
            REFRESH.write_stages(self.root, self.manifest, check=True)
        self.assertEqual(sorted(REFRESH.write_stages(self.root, self.manifest)),
                         ['Dockerfile', 'Dockerfile.worker', 'scripts/Dockerfile.aq-git'])
        self.assertEqual(self.candidate()['git_lfs']['sha256'], '1' * 64)

    def test_stages_check_covers_the_embedded_worker_native_sources(self):
        inventory = self.root / 'vendor/worker-native-sources.sha256'
        inventory.write_text('2' * 64 + '  crates/aq-worker/Cargo.toml\n')
        with self.assertRaisesRegex(ValueError, 'stale: Dockerfile.worker'):
            REFRESH.write_stages(self.root, self.manifest, check=True)
        self.assertEqual(REFRESH.write_stages(self.root, self.manifest), ['Dockerfile.worker'])
        self.assertIn("    '" + '2' * 64 + "  crates/aq-worker/Cargo.toml' \\\n",
                      (self.root / 'Dockerfile.worker').read_text())


@unittest.skipUnless(GIT, 'git is required for fetch fixtures')
class FetchTests(unittest.TestCase):
    """Fetch by exact identity from a local fixture repository standing in for the protected remote."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.remote = Path(self.temp.name) / 'aq-git'
        self.git('init', '--quiet', '--initial-branch=main', str(self.remote))
        for key in ('uploadpack.allowFilter', 'uploadpack.allowAnySHA1InWant'):
            self.git('-C', str(self.remote), 'config', key, 'true')
        self.first = self.commit('0.2.0', b'lock v1\n')
        self.second = self.commit('0.2.0', b'lock v2\n')
        self.git('-C', str(self.remote), 'checkout', '--quiet', '-b', 'unprotected')
        self.side = self.commit('0.2.0', b'lock side\n')
        self.git('-C', str(self.remote), 'checkout', '--quiet', 'main')

    def git(self, *args):
        env = {'PATH': os.environ['PATH'], 'HOME': self.temp.name, 'GIT_CONFIG_NOSYSTEM': '1',
               'GIT_AUTHOR_NAME': 'Fixture', 'GIT_AUTHOR_EMAIL': 'fixture@invalid',
               'GIT_COMMITTER_NAME': 'Fixture', 'GIT_COMMITTER_EMAIL': 'fixture@invalid',
               'GIT_AUTHOR_DATE': '2026-12-18T00:00:00Z', 'GIT_COMMITTER_DATE': '2026-12-18T00:00:00Z'}
        return subprocess.run([GIT, *args], env=env, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, version, lock):
        (self.remote / 'Cargo.toml').write_text(f'[workspace]\n[workspace.package]\nversion = "{version}"\n')
        (self.remote / 'Cargo.lock').write_bytes(lock)
        self.git('-C', str(self.remote), 'add', '--all')
        self.git('-C', str(self.remote), 'commit', '--quiet', '-m', lock.decode())
        return self.git('-C', str(self.remote), 'rev-parse', 'HEAD')

    def manifest(self, revision, archive, lock):
        return {'source_revision': revision, 'archive_sha256': sha(archive), 'version': '0.2.0',
                'cargo_lock_sha256': sha(lock)}

    def fetch(self, revision, protected_ref='main'):
        return runtime_inputs.fetch_git_archive(str(self.remote), revision, git=GIT, protected_ref=protected_ref)

    def test_exact_protected_revision_is_reproduced(self):
        archive = self.fetch(self.first)
        self.assertEqual(runtime_inputs.tar_commit_id(archive), self.first)
        CHECKER.verify_source_archive(self.manifest(self.first, archive, b'lock v1\n'), archive)

    def test_repeat_refresh_and_rollback_reproduce_identical_bytes(self):
        first = self.fetch(self.first)
        refreshed = self.fetch(self.second)
        rolled_back = self.fetch(self.first)
        self.assertNotEqual(sha(first), sha(refreshed))
        self.assertEqual(first, rolled_back)

    def test_altered_archive_refused(self):
        archive = self.fetch(self.first)
        manifest = self.manifest(self.first, archive, b'lock v1\n')
        altered = gzip.compress(gzip.decompress(archive) + b'\0' * 512, mtime=0)
        with self.assertRaisesRegex(ValueError, 'aq-git source digest mismatch'):
            CHECKER.verify_source_archive(manifest, altered)

    def test_archive_of_another_commit_refused(self):
        other = self.fetch(self.second)
        manifest = self.manifest(self.first, other, b'lock v2\n')
        with self.assertRaisesRegex(ValueError, 'commit identity mismatch'):
            CHECKER.verify_source_archive(manifest, other)

    def test_lockfile_and_version_disagreement_refused(self):
        archive = self.fetch(self.first)
        with self.assertRaisesRegex(ValueError, 'lockfile mismatch'):
            CHECKER.verify_source_archive(self.manifest(self.first, archive, b'other\n'), archive)
        with self.assertRaisesRegex(ValueError, 'source version mismatch'):
            CHECKER.verify_source_archive(dict(self.manifest(self.first, archive, b'lock v1\n'), version='0.3.0'), archive)

    def test_unprotected_revision_refused(self):
        with self.assertRaisesRegex(ValueError, 'not on the protected branch main'):
            self.fetch(self.side)

    def test_archiver_must_match(self):
        with self.assertRaisesRegex(ValueError, 'cannot reproduce archives'):
            runtime_inputs.require_archiver('git version 0.0.0', GIT)


class GitLfsReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.manifest = json.loads((ROOT / 'vendor/git-candidate.json').read_text())
        self.release = targz({self.manifest['git_lfs']['archive_member']: b'#!/bin/sh\necho git-lfs/3.8.1\n'})
        self.manifest['git_lfs']['sha256'] = sha(self.release)
        self.path = Path(self.temp.name) / self.manifest['git_lfs']['archive']
        self.path.write_bytes(self.release)

    def test_pinned_release_downloaded_and_accepted(self):
        CHECKER.verify_git_lfs_archive(self.manifest, runtime_inputs.download(self.path.as_uri()))

    def test_altered_release_refused(self):
        with self.assertRaisesRegex(ValueError, 'Git LFS release digest mismatch'):
            CHECKER.verify_git_lfs_archive(self.manifest, self.release + b'x')

    def test_release_without_client_refused(self):
        release = targz({'git-lfs-3.8.1/README.md': b'no client'})
        self.manifest['git_lfs']['sha256'] = sha(release)
        with self.assertRaisesRegex(ValueError, 'lacks the pinned client'):
            CHECKER.verify_git_lfs_archive(self.manifest, release)

    def test_plain_http_download_refused(self):
        with self.assertRaisesRegex(ValueError, 'HTTPS only'):
            runtime_inputs.download('http://127.0.0.1:1/git-lfs.tar.gz')


if __name__ == '__main__':
    unittest.main()
