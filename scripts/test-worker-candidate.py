#!/usr/bin/env python3
"""Worker refresh and source checks in disposable product roots; no network or Docker."""
import argparse
import importlib.util
import json
from pathlib import Path
import shutil
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('refresh', ROOT / 'scripts/refresh-runtime-inputs.py')
REFRESH = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(REFRESH)
CHECK = REFRESH.WORKER


class WorkerCandidateTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix='aq-worker-refresh-')))
        vendor = self.root / 'vendor'
        vendor.mkdir()
        for name in ('worker-candidate.json', 'worker-candidate.sha256', 'worker-contracts.json',
                     'worker-native-sources.sha256', 'aq-worker-source.tar.gz'):
            shutil.copyfile(ROOT / 'vendor' / name, vendor / name)
        shutil.copyfile(ROOT / CHECK.NATIVE_DOCKERFILE, self.root / CHECK.NATIVE_DOCKERFILE)
        self.contracts = json.loads((vendor / 'worker-contracts.json').read_text())
        for package in self.contracts['packages']:
            name = f"{package['name']}-{package['version']}"
            shutil.copytree(ROOT / 'vendor' / name, vendor / name)
        self.archive = (vendor / 'aq-worker-source.tar.gz').read_bytes()
        with tarfile.open(vendor / 'aq-worker-source.tar.gz') as tar:
            REFRESH.write_session_sources(self.root, REFRESH.worker_session_vendor.expected(tar))
        self.enterContext(patch.object(CHECK, 'ROOT', self.root))
        self.enterContext(patch.object(REFRESH.GIT, 'ROOT', self.root))
        self.manifest = json.loads((vendor / 'worker-candidate.json').read_text())

    def test_refresh_derives_contracts_sessions_and_native_sources(self):
        # Stand in for a previous public contract without the new additive message.
        path = self.root / 'vendor/aq-protocol-0.1.7/src/lib.rs'
        path.write_bytes(b'// previous contract\n')
        self.contracts['packages'][1]['files'][-1]['sha256'] = REFRESH.runtime_inputs.digest(path.read_bytes())
        (self.root / 'vendor/worker-contracts.json').write_text(json.dumps(self.contracts))
        args = argparse.Namespace(repository=REFRESH.WORKER_REPOSITORY, protected_ref='main',
                                  revision=self.manifest['source_revision'], git='git',
                                  protected_check=self.manifest['protected_checks'])
        with patch.object(REFRESH.runtime_inputs, 'fetch_git_archive', return_value=self.archive) as fetch:
            actual = REFRESH.refresh_worker(args, self.root)
        fetch.assert_called_once_with(args.repository, args.revision, git='git', protected_ref='main')
        self.assertEqual(actual['archive_sha256'], self.manifest['archive_sha256'])
        self.assertIn(b'pub struct WorkerDecline', path.read_bytes())
        self.assertEqual(CHECK.candidate(official=True), actual)

    def test_refresh_rewrites_the_embedded_native_source_block(self):
        dockerfile = self.root / CHECK.NATIVE_DOCKERFILE
        current = dockerfile.read_text()
        dockerfile.write_text(CHECK.with_native_sources(current, '0' * 64 + '  crates/aq-worker/Cargo.toml\n'))
        with self.assertRaisesRegex(ValueError, 'native source block is stale'):
            CHECK.candidate(official=True)
        args = argparse.Namespace(repository=REFRESH.WORKER_REPOSITORY, protected_ref='main',
                                  revision=self.manifest['source_revision'], git='git',
                                  protected_check=self.manifest['protected_checks'])
        with patch.object(REFRESH.runtime_inputs, 'fetch_git_archive', return_value=self.archive):
            REFRESH.refresh_worker(args, self.root)
        self.assertEqual(dockerfile.read_text(), current)
        self.assertFalse([line for line in current.splitlines()
                          if line.startswith('COPY ') and 'vendor/worker-native-sources.sha256' in line])

    def test_native_source_block_rejects_an_unsafe_inventory(self):
        with self.assertRaisesRegex(ValueError, 'not a sha256sum inventory'):
            CHECK.render_native_sources("0" * 64 + "  x'; rm -rf / #\n")

    def test_changed_contract_manifest_requires_explicit_dependency_update(self):
        (self.root / 'vendor/aq-protocol-0.1.7/Cargo.toml.orig').write_text('changed')
        with self.assertRaisesRegex(ValueError, 'manifest changed'):
            REFRESH.refresh_contract_sources(self.root, self.archive, self.manifest['source_revision'])

    def test_changed_contract_version_requires_explicit_dependency_update(self):
        with patch.object(CHECK, 'package_version', return_value='99.0.0'):
            with self.assertRaisesRegex(ValueError, 'version changed'):
                REFRESH.refresh_contract_sources(self.root, self.archive, self.manifest['source_revision'])

    def test_local_contract_edit_is_not_blessed_by_refresh(self):
        (self.root / 'vendor/aq-protocol-0.1.7/Cargo.toml').write_text('changed')
        with self.assertRaisesRegex(ValueError, 'changed locally'):
            REFRESH.refresh_contract_sources(self.root, self.archive, self.manifest['source_revision'])

    def test_obsolete_contract_reference_is_refused(self):
        path = self.root / 'vendor/worker-contracts.json'
        self.contracts['source_revision'] = 'd' * 40
        path.write_text(json.dumps(self.contracts))
        with self.assertRaisesRegex(ValueError, 'contracts name another worker revision'):
            CHECK.candidate(official=True)

    def test_changed_native_source_identity_is_refused(self):
        (self.root / 'vendor/worker-native-sources.sha256').write_text('obsolete')
        with self.assertRaisesRegex(ValueError, 'native worker sources disagree'):
            CHECK.candidate(official=True)

    def test_edited_archive_is_refused(self):
        (self.root / 'vendor/aq-worker-source.tar.gz').write_bytes(self.archive + b'edited')
        with self.assertRaisesRegex(ValueError, 'archive digest mismatch'):
            CHECK.candidate(official=True)

    def test_official_override_is_refused(self):
        with patch.dict('os.environ', {'AQ_WORKER_BIN': '/local/override'}):
            with self.assertRaisesRegex(ValueError, 'reject local worker overrides'):
                CHECK.candidate(official=True)


if __name__ == '__main__':
    unittest.main()
