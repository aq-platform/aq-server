#!/usr/bin/env python3
"""Tests for check-compat-features.py (run: python3 scripts/test-compat-features.py)."""
import importlib.util
from pathlib import Path
import shutil
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_compat_features", SCRIPTS / "check-compat-features.py")
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


class CompatFeatureTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root)
        for name in (check.WORKFLOW, check.RELEASE_PAIR, *check.DOCKERFILES, *(c + "/Cargo.toml" for c in check.BUILT_CRATES)):
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(check.ROOT / name, self.root / name)
        (self.root / "crates/aq-server/src").mkdir()
        (self.root / "crates/aq-server/src/lib.rs").write_text("pub fn f() {}\n")

    def edit(self, name, old, new):
        path = self.root / name
        text = path.read_text()
        self.assertIn(old, text)
        path.write_text(text.replace(old, new))

    def test_repository_passes(self):
        self.assertEqual(check.problems(), [])
        self.assertEqual(check.problems(self.root), [])

    def test_gated_source_is_refused(self):
        for gate in ('#[cfg(feature = "supervisor_full_access")]', 'if cfg!(feature = "supervisor_full_access") {}',
                     '#[cfg_attr(not(feature = "supervisor_full_access"), allow(dead_code))]'):
            with self.subTest(gate=gate):
                (self.root / "crates/aq-server/src/lib.rs").write_text(gate + "\npub fn f() {}\n")
                [problem] = check.problems(self.root)
                self.assertIn("crates/aq-server/src/lib.rs:1", problem)

    def test_feature_that_enables_code_is_refused(self):
        self.edit("crates/aq-server/Cargo.toml", "supervisor_full_access = []",
                  'supervisor_full_access = ["dep:tower"]')
        [problem] = check.problems(self.root)
        self.assertIn("must only forward", problem)

    def test_workflow_label_must_stay_exact(self):
        self.edit(check.WORKFLOW, "project_environments,supervisor_full_access,provider_records",
                  "project_environments,provider_records")
        [problem] = check.problems(self.root)
        self.assertIn("CARGO_FEATURES must be exactly", problem)

    def test_release_pair_pin_must_stay_exact(self):
        self.edit(check.RELEASE_PAIR, 'PRODUCTION_FEATURES = "project_environments,supervisor_full_access,',
                  'PRODUCTION_FEATURES = "project_environments,')
        [problem] = check.problems(self.root)
        self.assertIn("PRODUCTION_FEATURES must be exactly", problem)

    def test_dockerfile_label_and_feature_definitions_are_required(self):
        self.edit("Dockerfile.supervisor-host", check.LABEL_LINE, 'io.agent-q.supervisor-features=""')
        self.edit("crates/aq-supervisor-host/Cargo.toml", 'supervisor_full_access = ["aq-server/supervisor_full_access"]', "")
        problems = check.problems(self.root)
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("Dockerfile.supervisor-host", problems[0])
        self.assertIn("['supervisor_full_access'] are not defined", problems[1])


if __name__ == "__main__":
    unittest.main()
