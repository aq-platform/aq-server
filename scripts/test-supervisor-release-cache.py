#!/usr/bin/env python3
"""supervisor-release-cache.py: which release builds share a protected target cache."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest

SCRIPTS = Path(__file__).resolve().parent
ROOT = SCRIPTS.parent
POLICY_SCRIPT = SCRIPTS / "supervisor-release-cache.py"
FEATURES = "project_environments,supervisor_full_access"
TREE_A = "a" * 40
TREE_B = "b" * 40


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


policy = load("supervisor_release_cache", POLICY_SCRIPT)
DOCKERFILE = (ROOT / "Dockerfile.supervisor-host").read_text()
# The release step before content-mtimes (0618832b2): touch every input, then cargo.
LEGACY = DOCKERFILE.replace(
    "python3 -I /usr/local/libexec/aq-content-mtimes target/.aq-content-mtimes.json \\\n"
    "        Cargo.toml Cargo.lock rust-toolchain.toml crates vendor protocol \\\n",
    "find crates vendor protocol -type f -exec touch {} + \\\n",
).replace("COPY scripts/content-mtimes.py /usr/local/libexec/aq-content-mtimes\n", "")


class Tree:
    """A pristine archive: the files the policy reads, plus one source and one test file."""

    def __init__(self, base, dockerfile=DOCKERFILE):
        self.path = Path(tempfile.mkdtemp(dir=base))
        self.write("Dockerfile.supervisor-host", dockerfile)
        for name in ("rust-toolchain.toml", "scripts/content-mtimes.py"):
            self.write(name, (ROOT / name).read_text())
        self.write("crates/aq-server/src/lib.rs", "pub fn a() {}\n")
        self.write("crates/aq-server/tests/it_server/main.rs", "#[test]\nfn t() {}\n")

    def write(self, name, text):
        path = self.path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return self

    def plan(self, tree_id=TREE_A, features=FEATURES):
        return policy.plan(self.path, tree_id, features)


class PolicyTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)

    def tree(self, dockerfile=DOCKERFILE):
        return Tree(self.tmp, dockerfile)

    def content_id(self, tree, **kwargs):
        result, _ = tree.plan(**kwargs)
        self.assertEqual(result["mode"], "protected-content", result.get("reason"))
        return result["cache_id"]

    def test_repository_dockerfile_gets_a_content_cache_and_only_its_id_changes(self):
        result, rewritten = self.tree().plan()
        self.assertEqual(result["mode"], "protected-content", result.get("reason"))
        self.assertTrue(result["cache_id"].startswith("aq-supervisor-host-protected-content-"))
        self.assertEqual(rewritten.replace(result["cache_id"], "aq-supervisor-host-release-content-v2"), DOCKERFILE)
        self.assertIn(f"id={result['cache_id']},sharing=locked,target=/build/target", rewritten)

    def test_source_and_test_changes_share_the_cache_across_revisions(self):
        first = self.content_id(self.tree(), tree_id=TREE_A)
        tests_only = self.tree().write("crates/aq-server/tests/it_server/main.rs", "#[test]\nfn u() {}\n")
        source = self.tree().write("crates/aq-server/src/lib.rs", "pub fn b() {}\n")
        self.assertEqual(self.content_id(tests_only, tree_id=TREE_B), first)
        self.assertEqual(self.content_id(source, tree_id=TREE_B), first)

    def test_comment_edits_share_the_cache(self):
        commented = DOCKERFILE.replace("ENV CARGO_BUILD_JOBS=2\n", "# A new note.\nENV CARGO_BUILD_JOBS=2\n")
        self.assertEqual(self.content_id(self.tree(commented)), self.content_id(self.tree()))

    def test_feature_order_and_duplicates_share_the_cache(self):
        base = self.content_id(self.tree())
        same = self.content_id(self.tree(), features="supervisor_full_access, project_environments,supervisor_full_access")
        self.assertEqual(same, base)

    def test_toolchain_features_recipe_and_scheme_changes_get_a_new_cache(self):
        base = self.content_id(self.tree())
        image = DOCKERFILE.split("@sha256:")[1][:64]
        variants = {
            "features": self.content_id(self.tree(), features="project_environments"),
            "no features": self.content_id(self.tree(), features=""),
            "rust-toolchain.toml": self.content_id(self.tree().write("rust-toolchain.toml", '[toolchain]\nchannel = "1.97.0"\n')),
            "base image": self.content_id(self.tree(DOCKERFILE.replace(image, "0" * 64))),
            "cargo flags": self.content_id(self.tree(DOCKERFILE.replace("--release -p aq-supervisor-host", "--profile ci-image -p aq-supervisor-host"))),
            "build jobs": self.content_id(self.tree(DOCKERFILE.replace("CARGO_BUILD_JOBS=2", "CARGO_BUILD_JOBS=4"))),
            "dockerfile scheme": self.content_id(self.tree(DOCKERFILE.replace("release-content-v2", "release-content-next"))),
            "content-mtimes": self.content_id(self.tree().write("scripts/content-mtimes.py", "FORMAT = 'x'\n")),
        }
        for name, cache_id in variants.items():
            self.assertNotEqual(cache_id, base, name)
        self.assertEqual(len(set(variants.values())), len(variants))

    def test_policy_version_is_part_of_the_key(self):
        base = self.content_id(self.tree())
        original = policy.POLICY
        self.addCleanup(setattr, policy, "POLICY", original)
        policy.POLICY = original + "-next"
        self.assertNotEqual(self.content_id(self.tree()), base)

    def assert_legacy(self, dockerfile, tree=None, reason=""):
        tree = tree or self.tree(dockerfile)
        result, rewritten = tree.plan(tree_id=TREE_A)
        self.assertEqual(result["mode"], "protected-tree")
        self.assertIn(reason, result["reason"])
        self.assertEqual(result["cache_id"], "aq-supervisor-host-protected-tree-" + TREE_A)
        # Byte for byte the adapter's original rewrite.
        original = policy.re.sub(r"id=([^,\s]+)(,sharing=locked,target=/build/target)",
                                 "id=aq-supervisor-host-protected-tree-" + TREE_A + r"\2", dockerfile)
        self.assertEqual(rewritten, original)
        return result

    def test_legacy_touch_dockerfile_keeps_one_cache_per_tree(self):
        self.assertIn("-exec touch {} +", LEGACY)
        self.assert_legacy(LEGACY, reason="python3 -I")

    def test_unsupported_layouts_keep_one_cache_per_tree(self):
        cases = {
            "unpinned base": (DOCKERFILE.replace("@sha256:" + DOCKERFILE.split("@sha256:")[1][:64], ""), "digest-pinned"),
            "input outside the roots": (DOCKERFILE.replace("COPY protocol ./protocol\n", "COPY protocol ./protocol\nCOPY skills ./skills\n"), "skills"),
            "root dropped": (DOCKERFILE.replace("crates vendor protocol \\", "crates vendor \\"), "protocol"),
            "cargo first": (DOCKERFILE.replace("python3 -I /usr/local/libexec/aq-content-mtimes", "cargo fetch && python3 -I /usr/local/libexec/aq-content-mtimes"), "python3 -I"),
            "not joined by &&": (DOCKERFILE.replace("protocol \\\n    && cargo build", "protocol ; cargo build"), "&&"),
            "state outside the cache": (DOCKERFILE.replace("target/.aq-content-mtimes.json", "/tmp/state.json"), "state"),
            "second cache mount": (DOCKERFILE.replace("RUN --mount=type=cache,target=/usr/local/cargo/registry", "RUN --mount=type=cache,id=x,sharing=locked,target=/build/target true\nRUN --mount=type=cache,target=/usr/local/cargo/registry"), "exactly one"),
            "no cache mount": (DOCKERFILE.replace(",sharing=locked,target=/build/target", ",target=/build/target"), "exactly one"),
            "release prefix in the dockerfile": (DOCKERFILE.replace("aq-supervisor-host-release-content-v2", "aq-supervisor-host-protected-content-0"), "release prefix"),
            "ADD": (DOCKERFILE.replace("COPY protocol ./protocol", "ADD protocol ./protocol"), "ADD"),
        }
        for name, (dockerfile, reason) in cases.items():
            with self.subTest(name):
                self.assertNotEqual(dockerfile, DOCKERFILE)
                self.assert_legacy(dockerfile, reason=reason)

    def test_missing_tree_files_keep_one_cache_per_tree(self):
        for name in ("scripts/content-mtimes.py", "rust-toolchain.toml"):
            with self.subTest(name):
                tree = self.tree()
                (tree.path / name).unlink()
                self.assert_legacy(DOCKERFILE, tree, reason=name)

    def test_development_builds_never_use_a_release_cache_id(self):
        # The development interface builds the Dockerfile as is.
        literal = policy.MOUNT.search(" ".join(policy.instructions(DOCKERFILE))).group(1)
        self.assertFalse(literal.startswith(policy.PROTECTED_PREFIX))
        offenders = []
        for path in ROOT.rglob("*"):
            if not path.is_file() or ".git" in path.parts or "target" in path.parts:
                continue
            if path in (POLICY_SCRIPT, Path(__file__).resolve()) or path.suffix in (".md", ".gz", ".bundle"):
                continue
            try:
                if policy.PROTECTED_PREFIX in path.read_text(errors="strict"):
                    offenders.append(path)
            except (UnicodeDecodeError, OSError):
                continue
        self.assertEqual(offenders, [])

    def test_cli_writes_outside_the_archive_and_leaves_it_pristine(self):
        tree = self.tree()
        before = {p: p.read_bytes() for p in tree.path.rglob("*") if p.is_file()}
        out = self.tmp / "stage" / "Dockerfile.supervisor-host"
        result = subprocess.run(["python3", "-I", str(POLICY_SCRIPT), "--tree", str(tree.path), "--tree-id", TREE_A,
                                 "--features", FEATURES, "--out", str(out)], check=True, capture_output=True, text=True)
        printed = json.loads(result.stdout)
        self.assertEqual(printed["mode"], "protected-content")
        self.assertIn(printed["cache_id"], out.read_text())
        self.assertEqual({p: p.read_bytes() for p in tree.path.rglob("*") if p.is_file()}, before)
        inside = subprocess.run(["python3", "-I", str(POLICY_SCRIPT), "--tree", str(tree.path), "--tree-id", TREE_A,
                                 "--out", str(tree.path / "Dockerfile.supervisor-host")], capture_output=True, text=True)
        self.assertNotEqual(inside.returncode, 0)
        self.assertIn("outside --tree", inside.stderr)
        bad = subprocess.run(["python3", "-I", str(POLICY_SCRIPT), "--tree", str(tree.path), "--tree-id", "main",
                              "--out", str(out)], capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)


class SharedReleaseCacheTests(unittest.TestCase):
    """Protected revisions that share a cache id against real cargo, each checked against a clean build."""

    def setUp(self):
        if shutil.which("cargo") is None:
            self.skipTest("cargo is not installed")
        self.fixture = load("test_content_mtimes", SCRIPTS / "test-content-mtimes.py")
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("CARGO_")}
        self.env.update(CARGO_HOME=str(self.tmp / "cargo-home"), CARGO_INCREMENTAL="0",
                        RUSTUP_TOOLCHAIN=self.fixture.TOOLCHAIN)

    def archive(self, changes=None, mtime=None):
        files = {**self.fixture.WORKSPACE, "protocol/README": "p\n", **(changes or {})}
        tree = Tree(self.tmp)
        for name, text in files.items():
            tree.write(name, text)
        if mtime is not None:
            for path in [*tree.path.rglob("*"), tree.path]:
                os.utime(path, (mtime, mtime))
        return tree

    def prepare(self, tree, cache_root):
        """The rewritten Dockerfile step: copy into /build, content-mtimes, cargo, in the chosen cache."""
        result, _ = tree.plan()
        self.assertEqual(result["mode"], "protected-content", result.get("reason"))
        cache = cache_root / result["cache_id"]
        build = self.tmp / "build"  # One build path, as /build in the image.
        if build.exists():
            shutil.rmtree(build)
        shutil.copytree(tree.path, build, symlinks=True)  # Keeps the archive's mtimes, as COPY does.
        env = {**self.env, "CARGO_TARGET_DIR": str(cache)}
        subprocess.run(["python3", "-I", str(SCRIPTS / "content-mtimes.py"), str(cache / ".aq-content-mtimes.json"),
                        "Cargo.toml", "crates", "vendor", "protocol"], cwd=build, env=env, check=True, capture_output=True)
        rebuilt = set()
        for args in (["-p", "app", "--features", "loud"],
                     ["--manifest-path", "vendor/tool/Cargo.toml", "--target-dir", str(cache / "tool")]):
            out = subprocess.run(["cargo", "build", "--offline", "--message-format=json", *args],
                                 cwd=build, env=env, check=True, capture_output=True, text=True)
            for line in out.stdout.splitlines():
                message = json.loads(line)
                if message.get("reason") == "compiler-artifact" and not message["fresh"]:
                    rebuilt.add(message["target"]["name"])
        outputs = tuple(subprocess.run([str(b)], check=True, capture_output=True, text=True).stdout.strip()
                        for b in (cache / "debug/app", cache / "tool/debug/tool"))
        return result["cache_id"], rebuilt, outputs

    def clean(self, tree):
        return self.prepare(tree, Path(tempfile.mkdtemp(dir=self.tmp)))[2]

    def test_revisions_share_the_cache_and_match_clean_builds(self):
        old = self.fixture.OLD
        shared = self.tmp / "release-caches"
        a = self.archive()
        first_id, rebuilt, outputs = self.prepare(a, shared)
        self.assertTrue({"app", "lib", "tool"} <= rebuilt)
        self.assertEqual(outputs, self.clean(a))
        time.sleep(0.01)
        tests_only = self.archive({"crates/aq-server/tests/it_server/main.rs": "#[test]\nfn u() {}\n"})
        self.assertEqual(self.prepare(tests_only, shared), (first_id, set(), outputs))
        lib_b = self.archive({"crates/lib/src/lib.rs": 'pub const NAME: &str = "lib-b";\n'}, mtime=old)
        cache_id, rebuilt, outputs_b = self.prepare(lib_b, shared)
        self.assertEqual((cache_id, rebuilt), (first_id, {"lib", "app"}))
        self.assertEqual(outputs_b, self.clean(lib_b))
        self.assertEqual(outputs_b[0], "lib-b other 2! 2")
        tool_b = self.archive({"vendor/tool/src/main.rs": 'fn main() { println!("tool-b"); }\n'}, mtime=old)
        cache_id, rebuilt, outputs_t = self.prepare(tool_b, shared)  # Revert lib-b, change the vendored tool.
        self.assertEqual((cache_id, rebuilt), (first_id, {"lib", "app", "tool"}))
        self.assertEqual(outputs_t, self.clean(tool_b))
        self.assertEqual(outputs_t, ("lib-a other 2! 2", "tool-b"))
        self.assertEqual(sorted(p.name for p in shared.iterdir()), [first_id])


if __name__ == "__main__":
    unittest.main()
