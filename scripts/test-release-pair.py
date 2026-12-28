#!/usr/bin/env python3
"""Exercise the AQ release gate and fleet checks without GitHub or Docker."""

from contextlib import redirect_stderr, redirect_stdout
import copy
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import re
import unittest
from unittest.mock import patch
import zipfile


spec = importlib.util.spec_from_file_location("release", Path(__file__).with_name("release-pair.py"))
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)

COMMIT = "1" * 40
PRE_CUTOVER_FEATURES = "project_environments,scoped_playbooks"
FEATURES = PRE_CUTOVER_FEATURES + ",provider_records"
# The label the installed host release adapter requires of both production
# images, and the one main produced after supervisor_full_access was retired.
HOST_ADAPTER_FEATURES = "project_environments,supervisor_full_access,provider_records,scoped_playbooks"
RETIRED_FLAG_FEATURES = "project_environments,provider_records,scoped_playbooks"
SERVER = "sha256:" + "2" * 64
BASE = "sha256:" + "3" * 64
SERVER_ID = "sha256:" + "4" * 64
BASE_ID = "sha256:" + "5" * 64
FLEET_ID = "sha256:" + "6" * 64
NATIVES = {f"/opt/codex/{path}": "a" * 64 for path in (
    "codex", "codex-code-mode-host", "codex-path/rg", "codex-resources/bwrap",
)} | {"/opt/claude/claude": "b" * 64}
ENV = {
    "GITHUB_REPOSITORY": release.REPOSITORY, "GITHUB_EVENT_NAME": "push", "GITHUB_REF": release.REF,
    "GITHUB_REF_PROTECTED": "true", "GITHUB_SHA": COMMIT, "CARGO_FEATURES": FEATURES,
    "GITHUB_RUN_ID": "15", "GITHUB_RUN_ATTEMPT": "2",
}


class World:
    def __init__(self, receipt_prefix="release", receipt_file="release.json"):
        self.receipt_file = receipt_file
        repo = {"full_name": release.REPOSITORY, "id": 1}
        self.run = {"id": 15, "run_attempt": 2, "head_sha": COMMIT, "head_branch": "main", "event": "push",
                    "path": release.WORKFLOW, "repository": repo, "head_repository": repo,
                    "status": "completed", "conclusion": "success"}
        self.receipt = release.record(SERVER, BASE, ENV)
        self.artifact = {"id": 22, "name": f"{receipt_prefix}-{COMMIT}-2", "expired": False,
                         "workflow_run": {"id": 15, "head_sha": COMMIT, "head_branch": "main",
                                          "repository_id": 1, "head_repository_id": 1}}
        self.refs = {"server": release.image_ref("server", SERVER), "supervisor": release.image_ref("supervisor", BASE)}
        config = {"Labels": {release.REVISION_LABEL: COMMIT, release.FEATURES_LABEL: FEATURES},
                  "Entrypoint": [release.SUPERVISOR], "Cmd": ["serve", "/config/service.json"], "User": "0:0"}
        self.images = {
            SERVER_ID: {"Id": SERVER_ID, "RepoDigests": [self.refs["server"]], "Config": copy.deepcopy(config)},
            BASE_ID: {"Id": BASE_ID, "RepoDigests": [self.refs["supervisor"]], "Config": copy.deepcopy(config),
                      "RootFS": {"Layers": ["base layer"]}},
            FLEET_ID: {"Id": FLEET_ID, "Config": copy.deepcopy(config),
                       "RootFS": {"Layers": ["base layer", "fleet layer"]}},
        }
        self.images[self.refs["server"]] = self.images[SERVER_ID]
        self.images[self.refs["supervisor"]] = self.images[BASE_ID]
        self.gh_calls = []
        self.docker_calls = []
        self.have_artifact = True
        self.corrupt_archive = False
        self.executables = dict.fromkeys((release.SUPERVISOR, release.PLAYBOOKS), "c" * 64)
        self.fleet_files = self.executables | NATIVES
        self.fleet_help = b"Usage: aq-playbooks <COMMAND>"
        self.import_help = b"Usage: aq-server import-provider-config --vault <VAULT>"

    def command(self, *args, data=b""):
        if args[:4] == ("gh", "api", "--hostname", "github.com"):
            endpoint = args[4].removeprefix(f"repos/{release.REPOSITORY}/actions/")
            self.gh_calls.append(endpoint)
            return self.github(endpoint)
        self.docker_calls.append(args)
        if args[:3] == ("docker", "pull", "--quiet") and args[3] in self.refs.values():
            return b""
        if args[:3] == ("docker", "image", "inspect"):
            return json.dumps([self.images[args[3]]]).encode()
        if args[:7] == ("docker", "run", "--rm", "--pull=never", "--network=none", "--read-only", "-i"):
            return self.run_image(*args[10:], user=args[8], data=data)
        raise AssertionError(f"unexpected command: {args}")

    def github(self, endpoint):
        if endpoint == f"workflows/server-image.yml/runs?branch=main&event=push&head_sha={COMMIT}&per_page=100":
            return json.dumps({"total_count": 1, "workflow_runs": [self.run]}).encode()
        if endpoint == f"runs/15/artifacts?name={self.artifact['name']}":
            bundle = io.BytesIO()
            with zipfile.ZipFile(bundle, "w") as archive:
                archive.writestr(self.receipt_file, json.dumps(self.receipt))
            self.bundle = bundle.getvalue()
            self.artifact.update(digest=f"sha256:{hashlib.sha256(self.bundle).hexdigest()}", size_in_bytes=len(self.bundle))
            artifacts = [self.artifact] if self.have_artifact else []
            return json.dumps({"total_count": len(artifacts), "artifacts": artifacts}).encode()
        if endpoint == "artifacts/22/zip":
            return self.bundle + (b"corrupt" if self.corrupt_archive else b"")
        raise AssertionError(f"unexpected GitHub endpoint: {endpoint}")

    def run_image(self, entrypoint, image, *args, user, data):
        if entrypoint == release.SERVER and args == ("import-provider-config", "--help"):
            assert image == SERVER_ID
            return self.import_help
        if entrypoint == release.SUPERVISOR and args == ("mcp",) and data == release.MCP_INPUT:
            tools = ["aq_discover", "aq_describe", "aq_command", "aq_attachment", "repo_sync", "repo_read"]
            return b"\n".join(json.dumps(row).encode() for row in (
                {"id": 1, "result": {"serverInfo": {"name": "aq"}}},
                {"id": 2, "result": {"tools": [{"name": tool} for tool in tools]}},
            ))
        if entrypoint == release.PLAYBOOKS and args == ("--help",):
            return self.fleet_help if image == FLEET_ID else b"Usage: aq-playbooks <COMMAND>"
        if entrypoint == "/bin/sh" and args[0] == "-ec":
            files = self.fleet_files if image == FLEET_ID else self.executables
            paths = args[3:]
            if any(path in NATIVES for path in paths):
                assert user == "10001:10001"
            return "".join(f"{files[path]}  {path}\0" for path in paths).encode()
        raise AssertionError(f"unexpected container command: {entrypoint} {args}")


class ReleaseTests(unittest.TestCase):
    def test_record_is_restricted_to_protected_main_pushes(self):
        for key, value in (("GITHUB_EVENT_NAME", "pull_request"), ("GITHUB_EVENT_NAME", "workflow_dispatch"),
                           ("GITHUB_REF_PROTECTED", "false"), ("GITHUB_REF", "refs/heads/development"),
                           ("GITHUB_REPOSITORY", "fork/aq-server")):
            with self.subTest(key=key, value=value), self.assertRaisesRegex(ValueError, "protected main"):
                release.record(SERVER, BASE, ENV | {key: value})

    def test_fetch_and_pull_use_only_the_receipt_digests(self):
        world = World()
        with patch.object(release, "command", world.command):
            prepared = release.pull_release(COMMIT, FEATURES)
        self.assertEqual(prepared["server_id"], SERVER_ID)
        self.assertEqual(prepared["supervisor_base_id"], BASE_ID)
        self.assertGreaterEqual(prepared["pull_seconds"], 0)
        self.assertEqual(world.docker_calls, [
            ("docker", "pull", "--quiet", world.refs["server"]),
            ("docker", "image", "inspect", world.refs["server"]),
            ("docker", "pull", "--quiet", world.refs["supervisor"]),
            ("docker", "image", "inspect", world.refs["supervisor"]),
        ])

    def test_unqualified_run_never_downloads_a_receipt_or_pulls(self):
        for key, value in (("head_sha", "7" * 40), ("event", "pull_request"), ("head_branch", "preview"),
                           ("path", ".github/workflows/ci.yml"), ("status", "in_progress"), ("conclusion", "failure"),
                           ("head_repository", {"full_name": "fork/aq-server", "id": 2})):
            world = World()
            world.run[key] = value
            with self.subTest(field=key), patch.object(release, "command", world.command):
                with self.assertRaises(ValueError):
                    release.pull_release(COMMIT, FEATURES)
            self.assertEqual(len(world.gh_calls), 1)
            self.assertEqual(world.docker_calls, [])

    def test_missing_or_mismatched_receipt_never_pulls(self):
        for field, value in (("have_artifact", False), ("corrupt_archive", True), ("commit", "7" * 40),
                             ("features", PRE_CUTOVER_FEATURES), ("run_attempt", 1), ("protected", False),
                             ("server_digest", "main"), ("supervisor_digest", "sha256:bad")):
            world = World()
            if field in world.receipt:
                world.receipt[field] = value
            else:
                setattr(world, field, value)
            with self.subTest(field=field), patch.object(release, "command", world.command):
                with self.assertRaises(ValueError):
                    release.pull_release(COMMIT, FEATURES)
            self.assertEqual(world.docker_calls, [])

    def test_artifact_from_another_workflow_run_is_rejected(self):
        world = World()
        world.artifact["workflow_run"]["id"] = 14
        with patch.object(release, "command", world.command), self.assertRaisesRegex(ValueError, "another run"):
            release.pull_release(COMMIT, FEATURES)
        self.assertEqual(len(world.gh_calls), 2)
        self.assertEqual(world.docker_calls, [])

    def test_pull_cli_refuses_missing_wrong_sha_and_wrong_feature_receipts(self):
        for case, have_artifact, receipt_fields, error in (
            ("missing", False, {}, "missing or ambiguous release receipt"),
            ("wrong SHA", True, {"commit": "7" * 40}, "receipt identity or feature set"),
            ("wrong features", True, {"features": "scoped_playbooks"}, "receipt feature set mismatch"),
        ):
            with self.subTest(case=case):
                world = World()
                world.have_artifact = have_artifact
                world.receipt.update(receipt_fields)
                stdout, stderr = io.StringIO(), io.StringIO()
                with patch.object(release, "command", world.command), redirect_stdout(stdout), redirect_stderr(stderr):
                    status = release.main(["pull", COMMIT, FEATURES])
                self.assertEqual(status, 1)
                self.assertEqual(stdout.getvalue(), "")
                self.assertIn(error, stderr.getvalue())
                self.assertEqual(world.docker_calls, [])

    def test_pre_cutover_host_refuses_feature_on_release_with_actionable_stderr(self):
        for command in ("pull", "check-image"):
            with self.subTest(command=command):
                world = World()
                args = (["pull", COMMIT, PRE_CUTOVER_FEATURES] if command == "pull" else
                        ["check-image", "server", SERVER, COMMIT, PRE_CUTOVER_FEATURES])
                stdout, stderr = io.StringIO(), io.StringIO()
                with patch.object(release, "command", world.command), redirect_stdout(stdout), redirect_stderr(stderr):
                    self.assertEqual(release.main(args), 1)
                self.assertEqual(stdout.getvalue(), "")
                self.assertIn("feature set mismatch", stderr.getvalue())
                self.assertIn(f"expected {PRE_CUTOVER_FEATURES!r}, got {FEATURES!r}", stderr.getvalue())
                if command == "pull":
                    self.assertEqual(world.docker_calls, [])
                else:
                    self.assertEqual([call[:3] for call in world.docker_calls],
                                     [("docker", "pull", "--quiet"), ("docker", "image", "inspect")])

    def test_production_label_matches_the_installed_host_adapter(self):
        workflow = (Path(__file__).resolve().parents[1] / release.WORKFLOW).read_text()
        self.assertEqual(re.findall(r"^  CARGO_FEATURES: (.*)$", workflow, re.MULTILINE), [HOST_ADAPTER_FEATURES])
        self.assertEqual(release.PRODUCTION_FEATURES, HOST_ADAPTER_FEATURES)
        for label, accepted in ((HOST_ADAPTER_FEATURES, True), (RETIRED_FLAG_FEATURES, False)):
            world = World()
            for image in (SERVER_ID, BASE_ID):
                world.images[image]["Config"]["Labels"][release.FEATURES_LABEL] = label
            for kind, digest, image in (("server", SERVER, SERVER_ID), ("supervisor", BASE, BASE_ID)):
                with self.subTest(label=label, kind=kind), patch.object(release, "command", world.command):
                    if accepted:
                        self.assertEqual(release.pull_image(kind, digest, COMMIT, HOST_ADAPTER_FEATURES), image)
                    else:
                        with self.assertRaisesRegex(ValueError, f"{kind} image feature set mismatch"):
                            release.pull_image(kind, digest, COMMIT, HOST_ADAPTER_FEATURES)

    def test_both_images_must_match_the_receipt_and_expected_labels(self):
        for image in (SERVER_ID, BASE_ID):
            for field in ("RepoDigests", release.REVISION_LABEL, release.FEATURES_LABEL):
                world = World()
                if field == "RepoDigests":
                    world.images[image][field] = []
                else:
                    world.images[image]["Config"]["Labels"][field] = {
                        release.REVISION_LABEL: "7" * 40,
                        release.FEATURES_LABEL: PRE_CUTOVER_FEATURES,
                    }[field]
                with self.subTest(image=image, field=field), patch.object(release, "command", world.command):
                    with self.assertRaisesRegex(ValueError, "mismatch"):
                        release.pull_release(COMMIT, FEATURES)

    def test_server_check_runs_the_provider_config_importer_help(self):
        world = World()
        args = ["check-image", "server", SERVER, COMMIT, FEATURES]
        with patch.object(release, "command", world.command), redirect_stdout(io.StringIO()):
            self.assertEqual(release.main(args), 0)
            self.assertEqual(world.docker_calls[-1][10:],
                             (release.SERVER, SERVER_ID, "import-provider-config", "--help"))
            world.import_help = b"Usage: aq-server <COMMAND>"
            with redirect_stderr(io.StringIO()) as stderr:
                self.assertEqual(release.main(args), 1)
            self.assertIn("server provider config importer help failed", stderr.getvalue())

    def test_composed_fleet_keeps_both_executables_and_native_closure(self):
        world = World()
        with patch.object(release, "command", world.command):
            release.verify_fleet(BASE_ID, FLEET_ID, NATIVES)
        self.assertEqual([cmd[10] for cmd in world.docker_calls if cmd[:2] == ("docker", "run")],
                         ["/bin/sh", "/bin/sh", release.SUPERVISOR, release.PLAYBOOKS,
                          release.SUPERVISOR, release.PLAYBOOKS, "/bin/sh"])

    def test_fleet_refuses_a_different_base(self):
        world = World()
        world.images[FLEET_ID]["RootFS"]["Layers"] = ["other base", "fleet layer"]
        with patch.object(release, "command", world.command), self.assertRaisesRegex(ValueError, "extend"):
            release.verify_fleet(BASE_ID, FLEET_ID, NATIVES)

    def test_fleet_refuses_changed_executables_or_behavior(self):
        for executable in (release.SUPERVISOR, release.PLAYBOOKS, *NATIVES):
            world = World()
            world.fleet_files[executable] = "d" * 64
            with self.subTest(executable=executable), patch.object(release, "command", world.command):
                with self.assertRaisesRegex(ValueError, "executable|closure"):
                    release.verify_fleet(BASE_ID, FLEET_ID, NATIVES)
        world = World()
        world.fleet_help += b" changed"
        with patch.object(release, "command", world.command), self.assertRaisesRegex(ValueError, "behavior"):
            release.verify_fleet(BASE_ID, FLEET_ID, NATIVES)


class ProductionFeatureTests(unittest.TestCase):
    WORKFLOW_TEXT = (
        "env:\n  SERVER_REPO: ghcr.io/aq-platform/aq-server\n"
        "  CARGO_FEATURES: {features}\n  CARGO_PROFILE: ci-image\n"
        "jobs:\n  image:\n    steps:\n      - with:\n          build-args: |\n"
        "            CARGO_FEATURES=${{{{ env.CARGO_FEATURES }}}}\n"
    )

    def text(self, features):
        return self.WORKFLOW_TEXT.format(features=features)

    def test_the_checked_in_workflow_builds_the_production_features(self):
        workflow = Path(__file__).resolve().parent.parent / release.WORKFLOW
        self.assertEqual(release.check_workflow(workflow.read_text()), release.PRODUCTION_FEATURES)
        stdout = io.StringIO()
        with redirect_stdout(stdout):
            self.assertEqual(release.main(["check-workflow"]), 0)
        self.assertEqual(stdout.getvalue(), release.PRODUCTION_FEATURES + "\n")

    def test_a_changed_workflow_feature_string_fails_until_the_constant_follows(self):
        for features in ("project_environments,scoped_playbooks",
                         release.PRODUCTION_FEATURES + ",supervisor_full_access"):
            with self.subTest(features=features), self.assertRaisesRegex(ValueError, "Update PRODUCTION_FEATURES"):
                release.check_workflow(self.text(features))
        self.assertEqual(release.check_workflow(self.text(f'"{release.PRODUCTION_FEATURES}"')),
                         release.PRODUCTION_FEATURES)

    def test_missing_or_duplicate_entries_are_refused(self):
        for text in ("env:\n  CARGO_PROFILE: ci-image\n", self.text("a") + "  CARGO_FEATURES: b\n"):
            with self.subTest(text=text), self.assertRaisesRegex(ValueError, "one CARGO_FEATURES entry"):
                release.workflow_features(text)

    def test_features_prints_the_constant(self):
        stdout = io.StringIO()
        with redirect_stdout(stdout):
            self.assertEqual(release.main(["features"]), 0)
        self.assertEqual(stdout.getvalue(), release.PRODUCTION_FEATURES + "\n")


if __name__ == "__main__":
    unittest.main()
