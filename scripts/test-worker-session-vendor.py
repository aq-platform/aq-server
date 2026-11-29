#!/usr/bin/env python3
"""The embedded session runtime must remain derived from the pinned archive."""
from pathlib import Path
import tarfile
import tempfile
import unittest
from worker_session_vendor import expected, verify


class WorkerSessionVendor(unittest.TestCase):
    def setUp(self):
        self.directory = self.enterContext(tempfile.TemporaryDirectory(prefix='aq-p3-vendor-'))
        self.root = Path(self.directory)
        archive = Path(__file__).resolve().parents[1] / 'vendor/aq-worker-source.tar.gz'
        self.archive = self.enterContext(tarfile.open(archive))
        for name, data in expected(self.archive).items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def test_derived_sources_verify(self):
        verify(self.archive, self.root)

    def test_changed_runtime_is_refused(self):
        path = self.root / 'aq-manual-session-0.1.0/src/lib.rs'
        path.write_bytes(path.read_bytes() + b'// changed\n')
        with self.assertRaisesRegex(ValueError, 'source differs'):
            verify(self.archive, self.root)

    def test_extra_source_is_refused(self):
        (self.root / 'aq-manual-session-0.1.0/src/extra.rs').write_text('')
        with self.assertRaisesRegex(ValueError, 'inventory disagrees'):
            verify(self.archive, self.root)


if __name__ == '__main__':
    unittest.main()
