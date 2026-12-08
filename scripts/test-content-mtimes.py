#!/usr/bin/env python3
"""content-mtimes.py against real cargo: a shared target, branch switches with misleading mtimes."""
import hashlib
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest

SCRIPT = Path(__file__).resolve().parent / "content-mtimes.py"
# The fixture lives outside the repository: use its pinned toolchain explicitly.
TOOLCHAIN = re.search(r'^channel = "(.*)"$', (SCRIPT.parents[1] / "rust-toolchain.toml").read_text(), re.M)[1]
OLD = 946684800  # 2000-01-01: older than every build in the test.
# Runs content-mtimes with its wall clock pinned: python3 -I -c FIXED_CLOCK NOW SCRIPT ARGS...
FIXED_CLOCK = ("import runpy, sys, time; now = int(sys.argv.pop(1)); time.time_ns = lambda: now; "
               "sys.argv.pop(0); runpy.run_path(sys.argv[0], run_name='__main__')")

WORKSPACE = {
    "Cargo.toml": '[workspace]\nmembers = ["crates/app", "crates/lib", "crates/other", "crates/scan"]\nresolver = "2"\n',
    "crates/app/Cargo.toml": (
        '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n'
        '[dependencies]\nlib = { path = "../lib" }\nother = { path = "../other" }\nscan = { path = "../scan" }\n\n'
        '[features]\nloud = []\n'
    ),
    "crates/app/build.rs": (
        "fn main() {\n"
        '    println!("cargo:rerun-if-changed=migrations");\n'
        '    let n = std::fs::read_dir("migrations").unwrap().count();\n'
        '    let out = std::env::var("OUT_DIR").unwrap();\n'
        '    std::fs::write(format!("{out}/count"), n.to_string()).unwrap();\n'
        "}\n"
    ),
    "crates/app/migrations/0001.sql": "one\n",
    "crates/app/migrations/0002.sql": "two\n",
    "crates/app/src/main.rs": (
        'const COUNT: &str = include_str!(concat!(env!("OUT_DIR"), "/count"));\n'
        "fn main() {\n"
        '    let loud = if cfg!(feature = "loud") { "!" } else { "" };\n'
        '    println!("{} {} {}{loud} {}", lib::NAME, other::NAME, COUNT, scan::COUNT);\n'
        "}\n"
    ),
    "crates/lib/Cargo.toml": '[package]\nname = "lib"\nversion = "0.1.0"\nedition = "2021"\n',
    "crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-a";\n',
    "crates/other/Cargo.toml": '[package]\nname = "other"\nversion = "0.1.0"\nedition = "2021"\n',
    "crates/other/src/lib.rs": 'pub const NAME: &str = "other";\n',
    # No rerun-if-changed: cargo reruns the build script when the package's
    # newest file changes.
    "crates/scan/Cargo.toml": '[package]\nname = "scan"\nversion = "0.1.0"\nedition = "2021"\n',
    "crates/scan/build.rs": (
        "fn main() {\n"
        '    let n = std::fs::read_dir("data").unwrap().count();\n'
        '    let out = std::env::var("OUT_DIR").unwrap();\n'
        '    std::fs::write(format!("{out}/count"), n.to_string()).unwrap();\n'
        "}\n"
    ),
    "crates/scan/data/a": "a\n",
    "crates/scan/data/b": "b\n",
    "crates/scan/src/lib.rs": 'pub const COUNT: &str = include_str!(concat!(env!("OUT_DIR"), "/count"));\n',
    "vendor/tool/Cargo.toml": '[workspace]\n\n[package]\nname = "tool"\nversion = "0.1.0"\nedition = "2021"\n',
    "vendor/tool/src/main.rs": 'fn main() { println!("tool-a"); }\n',
}


class ContentMtimesTests(unittest.TestCase):
    def setUp(self):
        if shutil.which("cargo") is None:
            self.skipTest("cargo is not installed")
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.build = self.tmp / "build"  # One build path, as /build in the Dockerfile.
        self.cache = self.tmp / "cache"  # The shared target cache mount.
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("CARGO_")}
        self.env.update(CARGO_HOME=str(self.tmp / "cargo-home"), CARGO_TARGET_DIR=str(self.cache),
                        CARGO_INCREMENTAL="0", RUSTUP_TOOLCHAIN=TOOLCHAIN)

    def checkout(self, changes=None, mtime=None, remove=()):
        """Replace the build tree as COPY does: the context's files with its mtimes."""
        if self.build.exists():
            shutil.rmtree(self.build)
        files = {**WORKSPACE, **(changes or {})}
        for name in remove:
            del files[name]
        for name, text in files.items():
            path = self.build / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        if mtime is not None:
            for path in [*self.build.rglob("*"), self.build]:
                os.utime(path, (mtime, mtime))

    def run_build(self, features=(), clock=None):
        """The Dockerfile step: content-mtimes, then cargo. Returns (rebuilt packages, outputs).

        clock pins the wall clock content-mtimes reads (nanoseconds), as a host clock step would.
        """
        python = ["python3", "-I", *(["-c", FIXED_CLOCK, str(clock)] if clock is not None else [])]
        subprocess.run([*python, str(SCRIPT), str(self.cache / ".aq-content-mtimes.json"),
                        "Cargo.toml", "crates", "vendor"], cwd=self.build, env=self.env, check=True,
                       capture_output=True)
        rebuilt = set()
        for args in (["-p", "app", *(["--features", ",".join(features)] if features else [])],
                     ["--manifest-path", "vendor/tool/Cargo.toml", "--target-dir", str(self.cache / "tool")]):
            out = subprocess.run(["cargo", "build", "--offline", "--message-format=json", *args],
                                 cwd=self.build, env=self.env, check=True, capture_output=True, text=True)
            for line in out.stdout.splitlines():
                message = json.loads(line)
                if message.get("reason") == "compiler-artifact" and not message["fresh"]:
                    rebuilt.add(message["target"]["name"])
        outputs = tuple(subprocess.run([str(binary)], check=True, capture_output=True, text=True).stdout.strip()
                        for binary in (self.cache / "debug/app", self.cache / "tool/debug/tool"))
        return rebuilt, outputs

    def test_unchanged_content_is_reused_whatever_its_mtimes(self):
        self.checkout()
        rebuilt, outputs = self.run_build()
        self.assertEqual(outputs, ("lib-a other 2 2", "tool-a"))
        self.assertTrue({"app", "lib", "other", "scan", "tool"} <= rebuilt)
        time.sleep(0.01)
        self.checkout()  # Same content, newer mtimes (a fresh checkout).
        self.assertEqual(self.run_build(), (set(), outputs))
        self.checkout(mtime=OLD)
        self.assertEqual(self.run_build(), (set(), outputs))

    def test_branch_switch_with_old_mtimes_rebuilds_only_changed_crates(self):
        self.checkout()
        self.run_build()
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        self.checkout(lib_b, mtime=OLD)  # Changed content, but older than the cached build.
        rebuilt, outputs = self.run_build()
        self.assertEqual(outputs, ("lib-b other 2 2", "tool-a"))
        self.assertEqual(rebuilt, {"lib", "app"})
        self.checkout(mtime=OLD)  # Back to the first content (A -> B -> A).
        self.assertEqual(self.run_build(), ({"lib", "app"}, ("lib-a other 2 2", "tool-a")))

    def test_feature_build_never_reuses_units_from_older_content(self):
        self.checkout()
        self.run_build(features=["loud"])  # Feature units compiled from lib-a.
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        self.checkout(lib_b, mtime=OLD)
        self.run_build()  # Without the feature, from lib-b.
        self.checkout(lib_b, mtime=OLD)
        rebuilt, outputs = self.run_build(features=["loud"])
        self.assertEqual(outputs[0], "lib-b other 2! 2")
        self.assertIn("app", rebuilt)

    def test_removed_file_in_a_watched_directory_reruns_the_build_script(self):
        self.checkout()
        self.run_build()
        self.checkout(mtime=OLD, remove=["crates/app/migrations/0002.sql"])
        self.assertEqual(self.run_build()[1], ("lib-a other 1 2", "tool-a"))
        self.checkout(mtime=OLD)
        self.assertEqual(self.run_build()[1], ("lib-a other 2 2", "tool-a"))

    def test_removed_file_reruns_a_build_script_without_rerun_if_changed(self):
        self.checkout()
        self.run_build()
        newer_b = {"crates/scan/data/b": "b2\n"}
        self.checkout(newer_b, mtime=OLD)
        self.run_build()  # data/b is now the package's newest file.
        self.checkout(newer_b, mtime=OLD, remove=["crates/scan/data/a"])
        self.assertEqual(self.run_build()[1], ("lib-a other 2 1", "tool-a"))

    def test_vendored_workspace_change_rebuilds_only_it(self):
        self.checkout()
        self.run_build()
        self.checkout({"vendor/tool/src/main.rs": 'fn main() { println!("tool-b"); }\n'}, mtime=OLD)
        self.assertEqual(self.run_build(), ({"tool"}, ("lib-a other 2 2", "tool-b")))

    def test_lost_or_foreign_state_rebuilds_everything(self):
        self.checkout()
        self.run_build()
        state = self.cache / ".aq-content-mtimes.json"
        state.write_text("{not json")
        self.checkout(mtime=OLD)
        self.assertTrue({"app", "lib", "other", "scan", "tool"} <= self.run_build()[0])
        data = json.loads(state.read_text())
        data["entries"] = {p: [h, time.time_ns() + 10**12] for p, (h, _) in data["entries"].items()}
        self.write_coherent_state(data)
        self.checkout(mtime=OLD)
        self.assertTrue({"app", "lib", "other", "scan", "tool"} <= self.run_build()[0])


    def test_clock_stepped_back_never_reuses_units_from_older_content(self):
        # A host wall clock can step back by seconds (a WSL2 host was seen stepping back
        # 4.3 s every 30 s). Here the next run reads a time just after the previous run's:
        # later than every stored mtime, so no reset, but earlier than the units cargo compiled.
        self.checkout()
        self.run_build()
        state = json.loads((self.cache / ".aq-content-mtimes.json").read_text())
        previous = max(m for _, m in state["entries"].values())
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        self.checkout(lib_b, mtime=OLD)
        self.assertEqual(self.run_build(clock=previous + 1)[1], ("lib-b other 2 2", "tool-a"))
        # Back to lib-a with the clock still there: now behind the stamp lib-b got, so the
        # existing safeguard makes every path new.
        self.checkout(mtime=OLD)
        rebuilt, outputs = self.run_build(clock=previous + 2)
        self.assertEqual(outputs, ("lib-a other 2 2", "tool-a"))
        self.assertTrue({"app", "lib", "other", "scan", "tool"} <= rebuilt)


    def write_coherent_state(self, data):
        """Adjust saved timestamps while keeping the record bound to this cache."""
        payload = json.dumps(data).encode()
        (self.cache / ".aq-content-mtimes.json").write_bytes(payload)
        owner = self.cache / ".aq-build-cache-owner"
        identity = b"".join(owner.read_bytes().splitlines(keepends=True)[:2])
        owner.write_bytes(identity + hashlib.sha256(payload).hexdigest().encode() + b"\n")

    def advance_cache(self, ns, state=True):
        """Move the cache ahead of the clock: its files' and directories' mtimes, and (state) the stored ones."""
        path = self.cache / ".aq-content-mtimes.json"
        if state:
            data = json.loads(path.read_text())
            for entry in data["entries"].values():
                entry[1] += ns
            self.write_coherent_state(data)
        for path in sorted(self.cache.rglob("*"), key=lambda p: -len(p.parts)):  # Files before their directories.
            if state or path.name != ".aq-content-mtimes.json":
                st = os.lstat(path)
                os.utime(path, ns=(st.st_atime_ns + ns, st.st_mtime_ns + ns), follow_symlinks=False)

    def test_cache_ahead_of_the_clock_never_yields_old_source(self):
        self.checkout()
        self.assertEqual(self.run_build()[1], ("lib-a other 2 2", "tool-a"))
        outside = self.tmp / "outside"  # A symlink out of the cache must not lead the cleanup out of it.
        outside.mkdir()
        (outside / "keep").write_text("keep\n")
        (self.cache / "link").symlink_to(outside, target_is_directory=True)
        self.advance_cache(3600 * 10**9)  # Cargo's artifacts and the state from a clock an hour ahead.
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        self.checkout(lib_b, mtime=OLD)
        rebuilt, outputs = self.run_build()
        self.assertEqual(outputs, ("lib-b other 2 2", "tool-a"))
        self.assertTrue({"app", "lib", "other", "scan", "tool"} <= rebuilt)
        self.assertEqual((outside / "keep").read_text(), "keep\n")
        self.assertFalse(os.path.lexists(self.cache / "link"))
        self.checkout(lib_b, mtime=OLD)  # Recovered: hot reuse again.
        self.assertEqual(self.run_build(), (set(), outputs))

    def test_artifacts_ahead_of_the_clock_with_trusted_state_never_yield_old_source(self):
        self.checkout()
        self.run_build()
        self.advance_cache(3600 * 10**9, state=False)  # Only cargo's files are ahead.
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        self.checkout(lib_b, mtime=OLD)
        self.assertEqual(self.run_build()[1], ("lib-b other 2 2", "tool-a"))

    def test_missing_state_with_a_populated_cache_never_yields_old_source(self):
        self.checkout()
        self.run_build()
        (self.cache / ".aq-content-mtimes.json").unlink()
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        self.checkout(lib_b, mtime=OLD)
        rebuilt, outputs = self.run_build()
        self.assertEqual(outputs, ("lib-b other 2 2", "tool-a"))
        self.assertTrue({"app", "lib", "other", "scan", "tool"} <= rebuilt)
        self.checkout(mtime=OLD)  # Switching back after the recovery rebuilds only what changed.
        self.assertEqual(self.run_build(), ({"lib", "app"}, ("lib-a other 2 2", "tool-a")))

    def test_invalid_entry_with_a_populated_cache_never_yields_old_source(self):
        self.checkout()
        self.assertEqual(self.run_build()[1], ("lib-a other 2 2", "tool-a"))
        source = "crates/lib/src/lib.rs"
        lib_b = 'pub const NAME: &str = "lib-b";\n'
        self.checkout({source: lib_b}, mtime=OLD)
        state = self.cache / ".aq-content-mtimes.json"
        data = json.loads(state.read_text())
        data["entries"][source] = [hashlib.sha256(b"f\0" + lib_b.encode()).hexdigest(), False]
        state.write_text(json.dumps(data))

        self.assertEqual(self.run_build()[1], ("lib-b other 2 2", "tool-a"))
        self.assertEqual(self.run_build(), (set(), ("lib-b other 2 2", "tool-a")))

    def test_future_artifacts_with_missing_or_malformed_state_recover(self):
        lib_b = {"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}
        for index, bad_state in enumerate((None, "[]", '{"format":"aq-content-mtimes/1"}')):
            with self.subTest(bad_state=bad_state):
                self.cache = self.tmp / f"cache-{index}"
                self.env["CARGO_TARGET_DIR"] = str(self.cache)
                self.checkout(mtime=OLD)
                self.assertEqual(self.run_build()[1], ("lib-a other 2 2", "tool-a"))
                self.advance_cache(3600 * 10**9, state=False)
                state = self.cache / ".aq-content-mtimes.json"
                if bad_state is None:
                    state.unlink()
                else:
                    state.write_text(bad_state)
                self.checkout(lib_b, mtime=OLD)
                self.assertEqual(self.run_build()[1], ("lib-b other 2 2", "tool-a"))
                self.assertEqual(self.run_build(), (set(), ("lib-b other 2 2", "tool-a")))

    def test_refuses_a_cache_it_must_not_clear(self):
        self.checkout()
        for cache in ("crates", "crates/lib", ".", "..", str(self.build / "Cargo.toml")):
            result = subprocess.run(["python3", "-I", str(SCRIPT), str(Path(cache) / ".aq-content-mtimes.json"), "Cargo.toml", "crates"],
                                    cwd=self.build, env=self.env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0, cache)
            self.assertIn("CACHE must", result.stderr, cache)
        self.assertEqual((self.build / "crates/lib/src/lib.rs").read_text(), WORKSPACE["crates/lib/src/lib.rs"])


    def test_unowned_future_cache_keeps_its_contents(self):
        self.checkout()
        self.run_build()
        self.advance_cache(3600 * 10**9)
        (self.cache / ".aq-build-cache-owner").unlink()
        binary = self.cache / "debug/app"
        original = binary.read_bytes()
        with self.assertRaises(subprocess.CalledProcessError) as refused:
            self.run_build()
        self.assertIn(b"select a fresh build-owned target", refused.exception.stderr)
        self.assertEqual(binary.read_bytes(), original)

    def test_unowned_cache_without_state_keeps_its_contents(self):
        self.checkout()
        self.assertEqual(self.run_build()[1], ("lib-a other 2 2", "tool-a"))
        (self.cache / ".aq-build-cache-owner").unlink()
        state = self.cache / ".aq-content-mtimes.json"
        state.unlink()
        binary = self.cache / "debug/app"
        original = binary.stat()
        self.checkout({"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}, mtime=OLD)

        with self.assertRaises(subprocess.CalledProcessError) as refused:
            self.run_build()
        self.assertIn(b"select a fresh build-owned target", refused.exception.stderr)
        self.assertEqual(binary.stat().st_mtime_ns, original.st_mtime_ns)
        self.assertEqual(binary.stat().st_ino, original.st_ino)
        self.assertFalse(state.exists())


if __name__ == "__main__":
    unittest.main()
