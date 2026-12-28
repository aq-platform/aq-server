"""Regression checks for merge queue selection and protected-main coverage."""
import json
import os
import re
import runpy
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("ci-scope.py").resolve()
classify = runpy.run_path(SCRIPT)["classify"]


class Selection(unittest.TestCase):
    def test_feature_commands_keep_only_targeted_binaries_for_test_edits(self):
        select = runpy.run_path(SCRIPT.with_name("ci-feature-run.py"))["selected"]
        command = ["cargo", "nextest", "run", "--features", "project_environments",
                   "--test", "it_playbook", "--test", "it_profiled", "-E", "test(/example/)"]
        for scope in ("full", "rust"):
            self.assertEqual(select(command, scope, []), command)
        self.assertEqual(select(command, "domains", ["it_profiled"]), command[:5] + command[7:])
        self.assertEqual(select(command, "domains", ["it_playbook", "it_profiled"]), command)
        self.assertEqual(select(command, "domains", ["it_schema"]), [])
        self.assertEqual(select(["cargo", "nextest", "run", "--lib"], "domains", ["it_schema"]), [])
        with self.assertRaises(ValueError):
            select(command, "domains", [])

    def test_supervisor_inbox_keeps_rust_coverage_and_defers_image_exercises(self):
        changes = [
            "crates/aq-supervisor-control/src/read/inbox.rs",
            "crates/aq-supervisor-host/src/session/deliver.rs",
            "crates/aq-supervisor-host/src/session/goal.rs",
            "crates/aq-supervisor-host/src/session/global_role.txt",
            "crates/aq-supervisor-host/src/session/project_role.txt",
            "crates/aq-supervisor-host/tests/fixtures/fake-cli.sh",
            "crates/aq-supervisor-host/tests/supervisor_session/deliver.rs",
            "docs/implementation/supervisor-inline-inbox.md",
        ]
        self.assertEqual(classify(changes), ("rust", []))
        for path in changes:
            with self.subTest(path=path):
                self.assertEqual(classify([path]), ("rust", []))
        for path in ["crates/aq-supervisor-host/src/session.rs",
                     "crates/aq-supervisor-host/tests/fixtures/install.sh",
                     "docs/implementation/supervisor-data.json", "Dockerfile"]:
            self.assertEqual(classify([*changes, path]), ("full", []))

    def test_mixed_changes_take_broader_scope(self):
        docs = "docs/operations/install.md"
        schema = "crates/aq-server/tests/it_schema/example.rs"
        playbook = "crates/aq-server/tests/it_playbook/main.rs"
        delivery = "crates/aq-delivery/src/commands.rs"
        for paths, expected in [
            (["crates/aq-stall-ladder/src/followthrough.rs"], ("rust", [])),
            (["crates/aq-stall-ladder/src/followthrough/tests/pickup.rs", schema], ("rust", [])),
            (["crates/aq-supervisor-host/tests/supervisor_session/deliver.rs"], ("rust", [])),
            (["crates/aq-stall-ladder/src/followthrough.rs", "Dockerfile"], ("full", [])),
            (["crates/aq-supervisor-host/src/session.rs"], ("full", [])),
            ([docs], ("docs", [])),
            ([schema, playbook, docs], ("domains", ["it_playbook", "it_schema"])),
            ([delivery, schema], ("rust", [])),
            ([delivery, "Cargo.lock"], ("full", [])),
            ([schema, "crates/aq-server/tests/common/native_offer.rs"], ("full", [])),
            (["crates/aq-server/migrations/1234.sql"], ("full", [])),
            ([".github/workflows/ci.yml"], ("full", [])),
            ([], ("full", [])),
        ]:
            with self.subTest(paths=paths):
                self.assertEqual(classify(paths), expected)

    def test_main_runs_only_what_the_queue_run_on_the_same_commit_left(self):
        module = runpy.run_path(SCRIPT)
        left, full_only = module["queue_left"], module["FULL_ONLY"]
        sha = "a" * 40
        run = {"head_sha": sha, "event": "merge_group", "conclusion": "success",
               "path": ".github/workflows/ci.yml"}
        def jobs(images, rust="success"):
            return [*({"name": name, "conclusion": images} for name in sorted(full_only)),
                    {"name": "tests (shard 3/6)", "conclusion": rust}]
        self.assertEqual(left(sha, run, jobs("success")), set())
        # The queue skipped only the image and lifecycle exercises: main runs those.
        self.assertEqual(left(sha, run, jobs("skipped")), full_only)
        # GitHub lists a skipped matrix once, under its unexpanded name.
        unexpanded = [job for job in jobs("skipped") if not job["name"].startswith(("LFS checkpoint", "LFS custody"))] + [
            {"name": f"{title} (${{{{ matrix.{key} }}}})", "conclusion": "skipped"}
            for title, key in (("LFS checkpoint custody", "boundary"), ("LFS custody images", "group"))]
        self.assertEqual(left(sha, run, unexpanded), full_only)
        self.assertIsNone(left(sha, run, unexpanded[:-1]))
        for change in [{"head_sha": "b" * 40}, {"event": "pull_request"}, {"conclusion": "failure"},
                       {"path": ".github/workflows/other.yml"}]:
            self.assertIsNone(left(sha, {**run, **change}, jobs("success")))
        # Anything else skipped, failed or absent proves nothing: main runs everything.
        self.assertIsNone(left(sha, run, jobs("skipped", rust="skipped")))
        self.assertIsNone(left(sha, run, jobs("success", rust="skipped")))
        self.assertIsNone(left(sha, run, jobs("failure")))
        self.assertIsNone(left(sha, run, jobs("success")[1:]))
        self.assertIsNone(left(sha, run, [{**jobs("skipped")[0], "conclusion": "success"}, *jobs("skipped")[1:]]))
        # Without a token nothing is asked and nothing is skipped.
        os.environ.pop("GH_TOKEN", None)
        self.assertIsNone(module["queue_run_left"](sha))

    def test_image_jobs_are_full_only_and_in_the_aggregate(self):
        module = runpy.run_path(SCRIPT)
        workflow = (Path(SCRIPT).resolve().parents[1] / ".github/workflows/ci.yml").read_text()
        jobs = {"smoke": "smoke (built images)", "execution-smoke": "real daemon and standalone synthetic worker",
                "recovery-smoke": "distributed recovery failure matrix", "update-lifecycle": "update lifecycle suite",
                "checkpoint-runtime": "native checkpoint test runtime", "checkpoint-handoff": "two-worker recovery"}
        lfs = {f"LFS checkpoint custody ({point})" for point in
               ("none", "pre-acceptance", "git-accepted", "receipt-recorded")}
        lfs |= {f"LFS custody images ({group})" for group in ("worker", "server", "graph")} | {
            "LFS protected publication"}
        self.assertEqual(module["FULL_ONLY"], set(jobs.values()) | lfs | {"child pin two-worker custody"})
        needs = re.search(r"\n  tests:\n.*?\n    needs: \[([^\]]*)\]", workflow, re.S)[1].split(", ")
        for job, name in jobs.items():
            with self.subTest(job=job):
                self.assertIn(f"\n  {job}:\n", workflow)
                self.assertIn(f"\n    name: {name}\n", workflow)
                self.assertIn(job, needs)
                self.assertIn(f'"{job}"', re.search(r'expected\.update\((\["smoke".*?\])\)', workflow, re.S)[1])
        self.assertIn("lfs-custody", needs)
        section = workflow.split("\n  lfs-custody:\n", 1)[1].split("\n  lfs-publication:\n", 1)[0]
        self.assertIn("boundary: [none, pre-acceptance, git-accepted, receipt-recorded]", section)
        self.assertNotIn("continue-on-error", section)
        self.assertIn("--require-all", section)
        self.assertIn("if-no-files-found: error", section)
        # A failed image build skips the matrix, which the aggregate refuses.
        self.assertIn("needs: [postgres-only, lfs-custody-images]", section)
        images = workflow.split("\n  lfs-custody-images:\n", 1)[1].split("\n  lfs-custody:\n", 1)[0]
        self.assertIn("group: [worker, server, graph]", images)
        self.assertNotIn("continue-on-error", images)
        publication = workflow.split("\n  lfs-publication:\n", 1)[1].split("\n  child-pin-custody:\n", 1)[0]
        self.assertIn("lfs-publication", needs)
        for part in ("needs: [postgres-only, lfs-custody-images]", "--require-all", "if-no-files-found: error"):
            self.assertIn(part, publication)
        self.assertNotIn("continue-on-error", publication)
        # The LFS scenarios run the deployed features, but take provider config from their TOML.
        deployed = (SCRIPT.parents[1] / ".github/workflows/server-image.yml").read_text()
        self.assertEqual(re.search(r"AQ_IMAGE_CARGO_FEATURES: (.+)", images)[1],
                         re.search(r"^  CARGO_FEATURES: (.+)$", deployed, re.M)[1].replace("provider_records,", ""))
        for job in (section, publication):
            self.assertIn("    env: *lfs-server-features\n", job)
        condition = re.search(r"^    if: .+$", section, re.M)[0]
        self.assertEqual({re.search(r"^    if: .+$", job, re.M)[0] for job in (images, publication)}, {condition})
        # M10b's packaged child case shares the LFS images and their selection.
        self.assertIn("child-pin-custody", needs)
        child = workflow.split("\n  child-pin-custody:\n", 1)[1].split("\n  recovery-smoke:", 1)[0]
        self.assertIn("\n    name: child pin two-worker custody\n", child)
        self.assertIn("needs: [postgres-only, lfs-custody-images]", child)
        self.assertIn("python3 scripts/child-pin-smoke.py --require-all", child)
        self.assertIn("if-no-files-found: error", child)
        self.assertNotIn("continue-on-error", child)
        self.assertIn("    env: *lfs-server-features\n", child)
        self.assertEqual(re.search(r"^    if: .+$", child, re.M)[0], condition)

    def test_lfs_matrix_is_selected_for_full_pull_requests(self):
        workflow = (SCRIPT.parents[1] / ".github/workflows/ci.yml").read_text()
        section = workflow.split("\n  lfs-custody:\n", 1)[1].split("\n  lfs-publication:\n", 1)[0]
        condition = re.search(r"^    if: (.+)$", section, re.M)[1]
        for event in ("pull_request", "merge_group", "push", "workflow_dispatch"):
            for scope in ("full", "rust", "domains", "docs"):
                for images in ("true", "false"):
                    with self.subTest(event=event, scope=scope, images=images):
                        expression = condition.replace("github.event_name", repr(event))
                        expression = expression.replace("needs.postgres-only.outputs.scope", repr(scope))
                        expression = expression.replace("needs.postgres-only.outputs.images", repr(images))
                        expression = expression.replace("&&", " and ").replace("||", " or ")
                        self.assertEqual(eval(expression, {"__builtins__": {}}),
                                         scope == "full" or images == "true")

    def test_aggregate_requires_lfs_matrix_and_main_qualification_results(self):
        import json
        workflow = (SCRIPT.parents[1] / ".github/workflows/ci.yml").read_text()
        aggregate = workflow.split("\n  tests:\n", 1)[1].split("\n  git-qualification:", 1)[0]
        needs = re.search(r"needs: \[([^\]]*)\]", aggregate)[1].split(", ")
        code = textwrap.dedent(aggregate.split("<<'PYTHON'\n", 1)[1].split("          PYTHON", 1)[0])
        jobs = {name: {"result": "success", "outputs": {}} for name in needs}
        jobs["postgres-only"]["outputs"] = {"scope": "full", "images": "true"}
        jobs["tests-build"]["outputs"] = {"partitions": "6"}

        def check(states, event="merge_group"):
            return subprocess.run([sys.executable, "-c", code], capture_output=True, text=True,
                                  env={**os.environ, "EVENT": event, "JOBS": json.dumps(states)})

        self.assertEqual(check(jobs).returncode, 0)
        for job in ("lfs-custody", "lfs-publication", "child-pin-custody", "lint-features", "checkpoint-handoff",
                    "git-qualification", "git-rollout", "git-rollout-live"):
            for state in ("failure", "skipped", "cancelled", None):
                with self.subTest(job=job, state=state):
                    changed = {name: dict(value) for name, value in jobs.items()}
                    if state is None:
                        changed.pop(job)
                    else:
                        changed[job]["result"] = state
                    result = check(changed)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(job, result.stderr)

        # PRs keep the fast Rust gate, but must run every LFS boundary when
        # the diff selects full coverage. A green aggregate cannot hide a skip.
        for scope in ("full", "rust", "domains", "docs"):
            for images in ("true", "false"):
                selected = {"postgres-only", "tests-release-features"}
                if scope in {"full", "rust"}:
                    selected.add("musl")
                if scope != "docs":
                    selected.update({"lint-features", "git-qualification", "git-rollout", "worker-image"})
                if scope == "full" or images == "true":
                    selected.update({"lfs-custody", "lfs-publication", "child-pin-custody", "git-rollout-live"})
                states = {name: {"result": "success" if name in selected else "skipped", "outputs": {}}
                          for name in needs}
                states["postgres-only"]["outputs"] = {"scope": scope, "images": images}
                with self.subTest(scope=scope, images=images):
                    self.assertEqual(check(states, "pull_request").returncode, 0)
                    for state in ("failure", "cancelled", "skipped", None):
                        changed = {name: dict(value) for name, value in states.items()}
                        if state is None:
                            changed.pop("lfs-custody")
                        else:
                            changed["lfs-custody"]["result"] = state
                        if "lfs-custody" in selected:
                            result = check(changed, "pull_request")
                            self.assertNotEqual(result.returncode, 0)
                            self.assertIn("lfs-custody", result.stderr)

    def test_worker_build_blocks_the_required_aggregate_on_pr_and_queue(self):
        workflow = (SCRIPT.parents[1] / ".github/workflows/ci.yml").read_text()
        aggregate = workflow.split("\n  tests:\n", 1)[1].split("\n  git-qualification:", 1)[0]
        needs = re.search(r"needs: \[([^\]]*)\]", aggregate)[1].split(", ")
        self.assertIn("worker-image", needs)
        code = textwrap.dedent(re.search(r"python3 - <<'PYTHON'\n(.*?)^          PYTHON$",
                                        aggregate, re.M | re.S)[1])
        for event in ("pull_request", "merge_group"):
            expected = {"postgres-only", "lint-features", "tests-release-features", "git-qualification", "git-rollout", "worker-image"}
            if event == "merge_group":
                expected.update({"tests-build", "tests-extra", "tests-scoped-playbooks"})
                expected.update(f"tests-shard-{i}" for i in range(1, 7))
            jobs = {job: {"result": "success" if job in expected else "skipped", "outputs": {}}
                    for job in needs}
            jobs["postgres-only"]["outputs"] = {"scope": "domains"}
            jobs["tests-build"]["outputs"] = {"partitions": "6"}
            def check():
                return subprocess.run([sys.executable, "-c", code], capture_output=True, text=True,
                                      env=os.environ | {"JOBS": json.dumps(jobs), "EVENT": event})
            self.assertEqual(check().returncode, 0)
            for state in ("failure", "skipped", "cancelled"):
                with self.subTest(event=event, worker=state):
                    jobs["worker-image"]["result"] = state
                    result = check()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("worker-image: expected success", result.stderr)

    def test_queue_predecessor_and_deleted_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()
            def selection(event, base):
                output = root / ".git/ci-output"
                output.write_text("")
                env = dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_OUTPUT=str(output),
                           BASE_SHA=base, BASE_BRANCH="main", GH_TOKEN="")
                subprocess.run([sys.executable, SCRIPT], cwd=root, env=env, check=True, stdout=subprocess.PIPE)
                return output.read_text().splitlines()[0]
            git("init", "-q")
            git("config", "user.name", "CI")
            git("config", "user.email", "ci@example.invalid")
            doc = root / "docs/operations/run.md"
            doc.parent.mkdir(parents=True)
            doc.write_text("original")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            git("update-ref", "refs/remotes/origin/main", base)
            doc.write_text("changed")
            git("commit", "-qam", "docs")
            self.assertEqual(selection("merge_group", base), "scope=docs")
            self.assertEqual(selection("push", base), "scope=full")
            self.assertEqual(selection("workflow_dispatch", base), "scope=full")
            doc.unlink()
            git("commit", "-qam", "remove")
            self.assertEqual(selection("merge_group", base), "scope=full")
            (root / "Dockerfile").write_text("FROM scratch")
            git("add", ".")
            git("commit", "-qm", "queue predecessor")
            predecessor = git("rev-parse", "HEAD")
            doc.parent.mkdir(parents=True, exist_ok=True)
            doc.write_text("updated")
            git("add", ".")
            git("commit", "-qm", "later docs entry")
            self.assertEqual(selection("merge_group", predecessor), "scope=full")


if __name__ == "__main__":
    unittest.main()
