"""Renamed entry points must address the configured, existing host names."""
import importlib.util
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

import pytest

SCRIPTS = Path(__file__).resolve().parent
LEGACY = "aq-ms1"


def load(name):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_repin_targets_configured_stack(monkeypatch):
    monkeypatch.setenv("COMPOSE_PROJECT_NAME", LEGACY)
    repin = load("repin-project")
    calls = []

    def run(args, **kwargs):
        calls.append(args)
        return subprocess.CompletedProcess(args, 0, "container started true")

    monkeypatch.setattr(repin.subprocess, "run", run)
    assert repin.server_identity() == ("container", "started")
    assert repin.server_healthy()
    repin.write_config("[profiled_execution]\n", "20261212")
    assert calls[0][2] == LEGACY + "-server-1"
    assert calls[1][2] == LEGACY + "-server-1"
    assert LEGACY + "_dev_vault:/vault" in calls[-1]


def test_repin_keeps_configured_material_ids(monkeypatch):
    monkeypatch.setenv("AQ_STACK_HELPER_ID", "aq.ms1-host/aq-session-host")
    monkeypatch.setenv("AQ_STACK_INVENTORY_ID", "aq.scoped-material-presence-qualification/ms1")
    repin = load("repin-template")
    assert repin.helper_reference({"artifact": {"id": "aq.ms1-host/aq-session-host"}})
    assert repin.INVENTORY.endswith("/ms1")


def test_supervisor_accepts_existing_scoped_prefix():
    sys.path.insert(0, str(SCRIPTS))
    manager = load("supervisor-service-manager")
    for prefix in ("aq-supervisor-test-", LEGACY + "-supervisor-test-"):
        assert manager.scoped_prefix(prefix) == prefix
    for prefix in ("other-supervisor-", "aq-supervisor-../", "aq-server-"):
        with pytest.raises(ValueError):
            manager.scoped_prefix(prefix)


def test_demo_server_up_keeps_configured_project_paths_and_image(tmp_path):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    # Only dev-stack preparation is stubbed; the JSON-to-shell reader is real Python.
    python = bin_dir / "python3"
    python.write_text(f'#!/bin/sh\nif [ "$1" = scripts/dev-stack.py ]; then echo "{{}}"; else exec {sys.executable} "$@"; fi\n')
    docker = bin_dir / "docker"
    docker.write_text(f"#!{sys.executable}\nimport json, os, sys\nfrom pathlib import Path\n"
                      "Path(os.environ['CALL_LOG']).write_text(json.dumps({'args': sys.argv[1:], "
                      "'project': os.environ['COMPOSE_PROJECT_NAME'], 'home': os.environ['AQ_STACK_HOME'], "
                      "'image': os.environ['AQ_SERVER_IMAGE']}))\n")
    python.chmod(0o755)
    docker.chmod(0o755)
    state = tmp_path / LEGACY
    image = "agent-q-server:ms1"
    log = tmp_path / "docker.json"
    env = {**os.environ, "PATH": str(bin_dir) + os.pathsep + os.environ["PATH"],
           "AQ_STACK_PROJECT": LEGACY, "AQ_STACK_HOME": str(state),
           "AQ_SERVER_IMAGE": image, "AQ_STACK_CLAUDE_TOKEN_FILE": str(tmp_path / "login"),
           "CALL_LOG": str(log)}
    subprocess.run(["bash", str(SCRIPTS / "demo.sh"), "server-up"], env=env, check=True)
    call = json.loads(log.read_text())
    assert call["project"] == LEGACY and call["home"] == str(state)
    assert call["image"] == image
    assert call["args"][-1] == "server"
    assert "--force-recreate" in call["args"]


def test_release_reader_keeps_configured_receipt_names(monkeypatch):
    monkeypatch.setenv("AQ_RELEASE_ARTIFACT_PREFIX", "ms1-release")
    monkeypatch.setenv("AQ_RELEASE_RECEIPT_FILE", "ms1-release.json")
    release = load("release-pair")
    fixture = load("test-release-pair")
    monkeypatch.setattr(fixture, "release", release)
    world = fixture.World(receipt_prefix="ms1-release", receipt_file="ms1-release.json")
    monkeypatch.setattr(release, "command", world.command)
    assert release.load_receipt(fixture.COMMIT, fixture.FEATURES) == world.receipt
    assert any("name=ms1-release-" in endpoint for endpoint in world.gh_calls)


def test_legacy_release_entry_point_pulls_with_legacy_names(monkeypatch, capsys):
    # Keep the environment changes made by the wrapper inside this test.
    monkeypatch.setattr(os, "environ", os.environ.copy())
    monkeypatch.delenv("AQ_RELEASE_ARTIFACT_PREFIX", raising=False)
    monkeypatch.delenv("AQ_RELEASE_RECEIPT_FILE", raising=False)
    fixture = load("test-release-pair")
    world = fixture.World(receipt_prefix="ms1-release", receipt_file="ms1-release.json")
    script = SCRIPTS / "ms1-release.py"

    def check_output(args, *, input):
        return world.command(*args, data=input)

    monkeypatch.setattr(sys, "argv", [str(script), "pull", fixture.COMMIT, fixture.FEATURES])
    monkeypatch.setattr(subprocess, "check_output", check_output)
    with pytest.raises(SystemExit) as result:
        runpy.run_path(str(script), run_name="__main__")

    assert result.value.code == 0
    output = capsys.readouterr()
    assert output.err == ""
    pair = json.loads(output.out)
    assert pair["server_ref"] == world.refs["server"]
    assert pair["supervisor_base_ref"] == world.refs["supervisor"]
    assert f"runs/15/artifacts?name={world.artifact['name']}" in world.gh_calls


def test_profile_binding_keeps_existing_environment(monkeypatch, tmp_path):
    monkeypatch.setenv("AQ_STACK_HOME", str(tmp_path))
    monkeypatch.setenv("AQ_STACK_ENVIRONMENT", "aq-ms1-docker-local-claude")
    profiled = load("profiled")
    binding = profiled.binding_rev({
        "seed": {"workspace_id": "workspace"}, "allowed": ["node"],
        "policy": {"id": "policy", "digest": "digest"}, "permissions": [],
    }, {})
    assert binding["allowed_environments"] == ["aq-ms1-docker-local-claude"]


def test_inventory_check_rejects_drift_in_checked_out_tree(tmp_path):
    scripts = tmp_path / "scripts"
    scripts.mkdir()
    checker = scripts / "check-deployment-names.py"
    checker.write_bytes((SCRIPTS / checker.name).read_bytes())
    inventory = tmp_path / "docs/operations/deployment-name-inventory.json"
    inventory.parent.mkdir(parents=True)
    inventory.write_text("[]")

    clean = subprocess.run([sys.executable, str(checker)], capture_output=True, text=True)
    assert clean.returncode == 0, clean.stderr

    (tmp_path / "combined-change.txt").write_text("ms" + "1\n")
    drift = subprocess.run([sys.executable, str(checker)], capture_output=True, text=True)
    assert drift.returncode != 0
    assert "Deployment-name inventory differs: combined-change.txt" in drift.stderr

