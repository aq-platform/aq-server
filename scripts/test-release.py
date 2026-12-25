#!/usr/bin/env python3
"""Checks of the host's release and roll scripts against a fake Docker, fleet manager and aq CLI."""
import contextlib
import copy
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import uuid

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
sys.dont_write_bytecode = True
import release  # noqa: E402
import roll  # noqa: E402

OLD, NEW, OTHER = "1" * 40, "2" * 40, "3" * 40
FEATURES = "a_feature_no_script_has_heard_of"
SERVER, NEW_SERVER, OTHER_SERVER, FLEET, NEW_FLEET = ("sha256:" + digit * 64 for digit in "abcde")
GLOBAL, PROJECT, STOPPED = (str(uuid.UUID(int=n)) for n in (1, 2, 3))


def record(image_id, revision, features=FEATURES):
    return {"Id": image_id, "Image": image_id, "RepoDigests": ["ghcr.io/aq-platform/aq-server@sha256:" + "0" * 64],
            "Config": {"Image": "server:" + revision, "Labels": {
                release.REVISION: revision, release.FEATURES: features, release.STATE_FORMAT: "7"}}}


def manager(server=SERVER, revision=OLD, fleet=FLEET):
    return {"image": fleet, "prefix": "aq-supervisor-", "service": {"image_digest": fleet, "homes": "/homes"},
            "recovery": {"state_file": "/state", "runtime": {
                "revision": revision, "features": "old", "server_image": server, "supervisor_image": fleet}}}


class Host(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        keys = {key: str(self.root / key) for key in roll.PATHS} | {key: key for key in roll.NAMES}
        self.config = self.root / "release.toml"
        self.config.write_text("".join(f"{k} = {json.dumps(v)}\n" for k, v in keys.items()))
        self.cfg = roll.load_config(self.config)
        self.cfg.fleet_dir.mkdir()
        self.live = self.cfg.fleet_dir / "manager.json"
        self.live.write_text(json.dumps(manager()))
        self.operation = uuid.uuid4()
        # Nothing here may wait or start a real program.
        for target in (patch("time.sleep"), patch.object(subprocess, "run", self.run_command),
                       patch.object(roll, "out", self.out), patch.object(release, "out", self.out)):
            target.start()
            self.addCleanup(target.stop)
        self.commands = []

    def run_command(self, args, **_):
        self.commands.append(list(map(str, args)))
        if args[-2:-1] == ["upgrade"]:
            self.containers[args[-1]] = roll.doc(Path(args[-3]))["image"]

    def out(self, *args, data=None):
        self.commands.append(list(map(str, args)))
        return ""


class ConfigTests(unittest.TestCase):
    def test_the_example_names_exactly_the_keys_the_scripts_read(self):
        roll.load_config(SCRIPTS.parent / "deploy/release.example.toml")

    def test_a_missing_or_relative_value_is_refused(self):
        text = (SCRIPTS.parent / "deploy/release.example.toml").read_text()
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "release.toml"
            for wrong, reason in ((re.sub("(?m)^aq = .*$", "", text), "missing or unknown keys: aq"),
                                  (text.replace('"/usr/local/bin/aq"', '"bin/aq"'), "absolute")):
                path.write_text(wrong)
                with self.assertRaisesRegex(RuntimeError, reason):
                    roll.load_config(path)

    def test_the_copy_in_the_server_image_runs_by_itself(self):
        dockerfile = (SCRIPTS.parent / "Dockerfile").read_text().replace("\\\n", "")
        files = re.search(rf"(?m)^COPY (scripts/release\.py .*) {release.IMAGE_SCRIPTS}/$", dockerfile)[1].split()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ("copy", "bin", "fleet"):
                (root / name).mkdir()
            for file in files:
                shutil.copy(SCRIPTS.parent / file, root / "copy")
            for tool in ("docker", "gh", "git"):
                (root / "bin" / tool).symlink_to("/bin/true")
            (root / "fleet/manager.json").write_text("{}")
            text = (SCRIPTS.parent / "deploy/release.example.toml").read_text()
            (root / "release.toml").write_text(re.sub("(?m)^fleet_dir = .*$", f'fleet_dir = "{root}/fleet"', text))
            for missing in (None, "release-images.py", "worker-rollout.py", "watchdog.py"):
                if missing:
                    (root / "copy" / missing).rename(root / "aside")
                done = subprocess.run([sys.executable, "-I", root / "copy/release.py", "--config", root / "release.toml", "check"],
                                      env={"PATH": str(root / "bin")}, capture_output=True, text=True, cwd=root)
                self.assertEqual(done.returncode == 0, missing is None, done.stderr)
                if missing:
                    (root / "aside").rename(root / "copy" / missing)


class BuildTests(Host):
    def build(self, target, live=SERVER, revision=OLD, fleet_features=FEATURES):
        step = release.Release(self.cfg, self.config, self.operation)
        env = {"AQ_HOST_COMMIT": target, "AQ_HOST_PREVIOUS_COMMIT": revision}
        with patch.dict(os.environ, env), \
                patch.object(step, "request", return_value={"source_revision": revision}), \
                patch.object(step, "qualify"), \
                patch.object(step, "registry_login", contextlib.nullcontext), \
                patch.object(step, "server", return_value=record(live, revision)), \
                patch.object(step, "candidate", return_value=record(NEW_SERVER if target == NEW else live, target)), \
                patch.object(step, "prepare_fleet", return_value=record(NEW_FLEET, target, fleet_features)) as fleet, \
                patch.object(step.db, "database_format", return_value=7), \
                contextlib.redirect_stdout(io.StringIO()):
            step.build()
        return roll.doc(step.stage / "plan.json"), step.stage, fleet

    def test_the_images_label_is_the_expected_feature_set(self):
        plan, stage, _ = self.build(NEW)
        self.assertEqual((plan["previous"], plan["target"], plan["fleet_id"]), (OLD, NEW, NEW_FLEET))
        self.assertEqual(roll.doc(stage / "approved.json")["recovery"]["runtime"]["features"], FEATURES)
        with self.assertRaisesRegex(RuntimeError, "features 'another' differ"):
            self.build(NEW, fleet_features="another")

    def test_a_server_the_fleet_is_not_recorded_for_is_paired_again_not_refused(self):
        # A server swapped by hand: every later deploy used to be refused.
        plan, stage, fleet = self.build(NEW, live=OTHER_SERVER, revision=OTHER)
        self.assertEqual(plan["old_image"], OTHER_SERVER)
        self.assertEqual(fleet.call_args.args[1], FLEET, "native tools come from the installed fleet")
        self.assertEqual(roll.doc(stage / "approved.json")["recovery"]["runtime"], {
            "revision": NEW, "features": FEATURES, "server_image": NEW_SERVER, "supervisor_image": NEW_FLEET})
        self.assertEqual(roll.doc(stage / "before.json"), manager())
        # Deploying the commit that already runs repairs the pair too, and does no roll otherwise.
        plan, _, _ = self.build(OTHER, live=OTHER_SERVER, revision=OTHER)
        self.assertEqual(plan["fleet_id"], NEW_FLEET)
        plan, _, fleet = self.build(OLD)
        self.assertIsNone(plan["fleet_id"])
        fleet.assert_not_called()

    def test_only_the_servers_image_line_changes(self):
        text = ("services:\n  other:\n    image: keep:1\n  server:\n    environment:\n      image: no\n"
                "    image: server:old\n  last:\n    image: keep:2\n")
        self.cfg.compose_override.write_text(text)
        container = record(SERVER, OLD)
        container["Config"]["Labels"]["com.docker.compose.service"] = "server"
        step = release.Release(self.cfg, self.config, self.operation)
        with patch.object(step, "server", return_value=container):
            step.point_compose_at("server:new")
        self.assertEqual(self.cfg.compose_override.read_text(), text.replace("server:old", "server:new"))

    def test_aq_git_is_recreated_only_when_the_release_pins_another_build(self):
        text = "services:\n  server:\n    image: server:old\n  aq-git:\n    user: x\n    image: git:old\n"
        self.cfg.compose_override.write_text(text)
        self.cfg.compose_environment.write_text("{}")
        labels = {"com.docker.compose.service": "aq-git", "com.docker.compose.project": "p",
                  "com.docker.compose.project.working_dir": "/w", "com.docker.compose.project.config_files": "/w/c.yaml"}
        running = {"Id": "git-1", "Image": "sha256:old", "Config": {"Image": "git:old", "Labels": labels}}
        labels_now = iter([["app"], ["app"], ["app"], ["app"], []])  # before and after each refresh that gets that far
        mounted = []  # a host mount over the binary: the container runs another aq-git than its image carries

        def out(*args, data=None):
            if args[-1] == "capabilities":
                return json.dumps({"result": {"git": {"credential_profile_labels": next(labels_now)}}})
            return {"cat": '{"binary_sha256": "built", "source_revision": "b"}',
                    "sha256sum": ("other" if mounted else "built") + "  /usr/local/bin/aq-git"}[args[3]]
        pins = {"sha256:old": {"source_revision": "a"}, "server:same": {"source_revision": "a"},
                "server:new": {"source_revision": "b"}, "server:none": None}
        step = release.Release(self.cfg, self.config, self.operation)
        recreated = lambda: [c[-1] for c in self.commands if "--force-recreate" in c]  # noqa: E731
        with patch.object(step, "git", return_value=running), patch.object(step, "git_pin", pins.get), \
                patch.object(release, "out", out), contextlib.redirect_stdout(io.StringIO()):
            step.refresh_git("server:same")
            step.restore_git()
            self.assertEqual((self.cfg.compose_override.read_text(), recreated()), (text, []))
            with self.assertRaisesRegex(RuntimeError, "names no aq-git build"):
                step.refresh_git("server:none")
            step.refresh_git("server:new")
            self.assertEqual(self.cfg.compose_override.read_text(), text.replace("git:old", "server:new"))
            self.assertEqual(recreated(), ["aq-git"])
            # A rollback puts the image line back, and the container too once it was recreated.
            running["Config"]["Image"] = "server:new"
            step.restore_git()
            self.assertEqual((self.cfg.compose_override.read_text(), recreated()), (text, ["aq-git", "aq-git"]))
            mounted.append(True)
            with self.assertRaisesRegex(RuntimeError, "does not run the build its image carries"):
                step.refresh_git("server:new")
            mounted.clear()
            with self.assertRaisesRegex(RuntimeError, "lost its credential profiles app"):
                step.refresh_git("server:new")

    def test_an_aq_git_that_cannot_be_put_back_keeps_neither_server_nor_fleet_from_the_rollback(self):
        step, done = release.Release(self.cfg, self.config, self.operation), []
        write = lambda name, value: (step.stage / name).write_text(value)  # noqa: E731
        write("plan.json", json.dumps({"previous": OLD, "old_image": SERVER, "new_image": NEW_SERVER, "old_format": 7,
                                       "previous_ref": "server:old", "fleet_id": NEW_FLEET}))
        write("activation-started", "1")
        with patch.dict(os.environ, {"AQ_HOST_COMMIT": OLD}), patch.object(step, "server", return_value={"Image": NEW_SERVER}), \
                patch.object(release, "image", return_value={"Id": SERVER}), \
                patch.object(step.db, "database_format", return_value=7), \
                patch.object(step, "switch_server", lambda *a: done.append(a)), \
                patch.object(step, "restore_git", side_effect=RuntimeError("aq-git stays down")), \
                patch.object(step, "roll_fleet", done.append), self.assertRaisesRegex(RuntimeError, "stays down"):
            step.rollback()
        self.assertEqual(done, [("server:old", OLD), "restore"])

    def test_an_image_without_a_pinned_aq_git_build_names_none(self):
        step = release.Release(self.cfg, self.config, self.operation)
        with patch.object(release, "out", side_effect=subprocess.CalledProcessError(1, "docker")):
            self.assertIsNone(step.git_pin("an image from before the pin file"))
        with patch.object(release, "out", return_value='{"source_revision": "a"}'):
            self.assertEqual(step.git_pin("server:new"), {"source_revision": "a"})

    def test_a_failed_step_leaves_its_reason_in_the_activation_log(self):
        step = release.Release(self.cfg, self.config, self.operation)
        with self.assertRaises(RuntimeError), step.logged():
            os.write(1, b"from a child\n")
            raise RuntimeError("the reason")
        self.assertEqual(step.log.read_text(), "from a child\nerror: the reason\n")


class ReplaceTests(Host):
    """Upgrade, promotion and restore of a fleet with one stopped supervisor."""

    def setUp(self):
        super().setUp()
        self.stage = self.root / str(self.operation)
        self.stage.mkdir()
        self.approved = release.approved_manager(manager(), record(NEW_SERVER, NEW), record(NEW_FLEET, NEW), NEW)
        (self.stage / "before.json").write_text(json.dumps(manager()))
        (self.stage / "approved.json").write_text(json.dumps(self.approved))
        self.containers = dict.fromkeys((GLOBAL, PROJECT, STOPPED), FLEET)
        self.rows = {scope: {"id": scope, "enabled": scope != STOPPED, "revision": 5, "profile": {"harness": "x"},
                             "project_id": None if scope == GLOBAL else "project", "label": label, "phase": "running",
                             "last_command": {"recorded_at_ms": 1}}
                     for scope, label in ((GLOBAL, "Global"), (PROJECT, "Project"), (STOPPED, "Stopped"))}
        self.stuck = False
        for target in (patch.object(roll, "aq", self.aq), patch.object(roll, "inspect", self.inspect)):
            target.start()
            self.addCleanup(target.stop)
        self.fleet = roll.Roll(self.cfg, self.stage)

    def inspect(self, name):
        return {"Image": self.containers[name.removeprefix("aq-supervisor-")], "State": {"Status": "exited", "ExitCode": 0}}

    def aq(self, _cfg, *command, params=None, operation=None):
        if command == ("supervisor", "list"):
            return {"supervisors": copy.deepcopy(list(self.rows.values()))}
        if command == ("supervisor", "inspect"):
            scope = params["conversation_id"]
            row, upgraded = self.rows[scope], self.containers[scope] == NEW_FLEET
            return {"session": {"phase": "running" if row["enabled"] else "stopped", "cli_session_id": "s", "last_error": None,
                                "instance_id": self.containers[scope], "started_at_ms": 10,
                                "inbox_cursor": 9 if upgraded and not self.stuck else 3}}
        if command == ("supervisor", "nudge"):
            self.rows[params["conversation_id"]]["last_command"] = {"recorded_at_ms": 11}
            return {}
        self.assertEqual(command, ("settings", "set"))
        row = self.rows[params["key"].split(".")[2]]
        self.assertEqual(params["expected_revision"], str(row["revision"]))
        row.update(enabled=params["value"], revision=row["revision"] + 1)
        return {"key": params["key"], "previous_revision": str(row["revision"] - 1), "revision": str(row["revision"])}

    def test_the_fleet_moves_and_the_manager_records_the_new_server(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.fleet.roll()
        self.assertEqual(self.containers, {GLOBAL: NEW_FLEET, PROJECT: NEW_FLEET, STOPPED: FLEET})
        self.assertEqual(roll.doc(self.live)["recovery"]["runtime"]["server_image"], NEW_SERVER)
        self.assertEqual([row["enabled"] for row in self.rows.values()], [True, True, False])
        with contextlib.redirect_stdout(io.StringIO()):
            self.fleet.restore()
        self.assertEqual(roll.doc(self.live), manager())
        self.assertEqual(set(self.containers.values()), {FLEET})
        self.assertEqual([row["enabled"] for row in self.rows.values()], [True, True, False])

    def test_a_canary_that_reads_nothing_names_its_failing_probe(self):
        self.stuck = True
        output = io.StringIO()
        with contextlib.redirect_stdout(output), self.assertRaises(SystemExit):
            self.fleet.roll()
        marker, line = output.getvalue().splitlines()[-1].split(" ", 1)
        self.assertEqual(marker, "aq-rollout-failure:")
        self.assertEqual(json.loads(line), {"probe": "cursor_advanced", "scope": PROJECT, "canary": "aq-supervisor-" + PROJECT})
        self.assertEqual(roll.doc(self.live), manager(), "the fleet configuration changes only after the canary")
        self.assertEqual(self.containers[GLOBAL], FLEET)

    def test_a_fleet_already_on_the_new_image_is_proven_and_recorded(self):
        # A rollout cut short after the containers moved: the repair deploy finds them on the image.
        self.containers.update({GLOBAL: NEW_FLEET, PROJECT: NEW_FLEET})
        cursors = iter(range(9, 99))
        read = self.aq

        def aq(cfg, *command, **kwargs):
            answer = read(cfg, *command, **kwargs)
            if command == ("supervisor", "inspect"):
                answer["session"]["inbox_cursor"] = next(cursors)
            return answer
        with patch.object(roll, "aq", aq), contextlib.redirect_stdout(io.StringIO()):
            self.fleet.roll()
        self.assertEqual(roll.doc(self.live), self.approved)

    def test_a_supervisor_stopped_before_its_upgrade_is_started_again(self):
        exited = {"Image": FLEET, "State": {"Status": "exited", "ExitCode": 1}}
        with patch.object(roll, "inspect", return_value=exited), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, "exit code 1"):
                self.fleet.roll()
            self.fleet.restore()
        self.assertIn(["docker", "start", "aq-supervisor-" + PROJECT], self.commands)
        self.assertTrue(self.rows[PROJECT]["enabled"])

    def test_a_broken_supervisor_that_is_not_the_canary_is_upgraded_and_reported(self):
        self.rows[GLOBAL]["phase"] = "crashlooping"
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.fleet.roll()
        self.assertEqual(self.containers, {GLOBAL: NEW_FLEET, PROJECT: NEW_FLEET, STOPPED: FLEET})
        self.assertTrue(self.rows[GLOBAL]["enabled"])
        self.assertEqual(roll.doc(self.live), self.approved)
        self.assertIn("aq-rollout-note: Global was crashlooping, not running, before its upgrade", output.getvalue())
        self.assertNotIn("Inbox processing verified " + GLOBAL, output.getvalue())

    def test_a_broken_canary_fails_the_rollout(self):
        self.rows[PROJECT]["phase"] = "crashlooping"
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaisesRegex(RuntimeError, "Project: not running"):
            self.fleet.roll()
        self.assertEqual(self.containers[PROJECT], FLEET)

    def test_a_controller_that_has_not_reported_yet_is_waited_for(self):
        phases = iter(["starting", "starting"])
        read = self.aq

        def aq(cfg, *command, **kwargs):
            answer = read(cfg, *command, **kwargs)
            if command == ("supervisor", "list"):
                for row in answer["supervisors"]:
                    row["phase"] = next(phases, "running")
            return answer
        with patch.object(roll, "aq", aq), contextlib.redirect_stdout(io.StringIO()):
            self.fleet.roll()
        self.assertEqual(self.containers[PROJECT], NEW_FLEET)


if __name__ == "__main__":
    unittest.main()
