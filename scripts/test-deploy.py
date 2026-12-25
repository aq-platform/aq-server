"""Deployment decisions against a fake host, plus a disposable local HTTP probe fixture."""
import dataclasses
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import json
from pathlib import Path
import socket
import threading
from dataclasses import replace

import pytest

spec = importlib.util.spec_from_file_location("deploy", Path(__file__).with_name("deploy.py"))
deploy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(deploy)

REPO = "ghcr.io/aq-platform/aq-server"
OLD, NEW = "a" * 40, "b" * 40
NAMESPACE = "6f1f7c2e-0b5a-4c1d-9a7e-3d2b1c0a9f8e"
ACTIVE = {"namespace": {"namespace_id": NAMESPACE}, "automatic_driver_state": "active"}
OLD_REF, NEW_REF = f"{REPO}@sha256:{'1' * 64}", f"{REPO}@sha256:{'2' * 64}"


def info(ident, revision, state_format, digest=None):
    return {"Id": ident, "RepoDigests": [digest] if digest else [],
            "Config": {"Labels": {deploy.REVISION: revision, deploy.STATE_FORMAT: str(state_format)}}}


def stamp(seconds):
    return (datetime(2026, 11, 26, 10, tzinfo=timezone.utc) + timedelta(seconds=seconds)).isoformat()


class FakeHost:
    def __init__(self, cfg, new_format=185):
        self.cfg = cfg
        self.images = {OLD_REF: info("sha256:old", OLD, 184, OLD_REF),
                       f"{REPO}:main": info("sha256:new", NEW, new_format, NEW_REF),
                       NEW_REF: info("sha256:new", NEW, new_format, NEW_REF)}
        self.running = "sha256:old"
        self.db_format = 184
        self.broken = set()           # image ids whose server never gets ready
        self.migrates = True          # a started image migrates the database to its format
        self.availability = ["on", 7]
        self.busy_polls = 0           # supervisor polls that report a working supervisor
        self.reconnecting = {"n1", "n2"}
        self.seen = {"n1": stamp(0), "n2": stamp(0)}
        self.backup_heartbeat = False
        self.boots = 0
        self.started = stamp(0)
        self.listener_states = [True]
        self.ports = [{"target": 8081, "published": "28081", "host_ip": "127.0.0.1", "protocol": "tcp"}]
        self.reconnecting_by_boot = None
        self.now = 0.0
        self.calls = []
        self.fail_start_of = set()
        # What `aq playbook status` answers on each read (the last repeats); a string is a 503 refusal.
        self.playbook_answers = [ACTIVE]
        self.playbook_reads = 0
        self.allocation_fault = None

    def pull(self, ref):
        self.calls.append(("pull", ref))

    def image(self, ref):
        return self.images[ref]

    def running_image(self):
        return self.running

    def rendered(self, image):
        return {"name": self.cfg.project_name, "services": {"server": {"image": image, "user": "10001", "ports": self.ports},
                                                "dev-state-init": {"image": image}, "postgres": {"image": "pg"}}}

    def start(self, image):
        self.calls.append(("start", image))
        ident = self.images[image]["Id"]
        if ident in self.fail_start_of:
            raise deploy.Failure("compose up failed")
        self.boots += 1
        self.started = stamp(60 * self.boots)
        self.running = ident
        if self.migrates:
            self.db_format = int(self.images[image]["Config"]["Labels"][deploy.STATE_FORMAT])
        reconnecting = self.reconnecting
        if self.reconnecting_by_boot is not None:
            reconnecting = self.reconnecting_by_boot[min(self.boots - 1, len(self.reconnecting_by_boot) - 1)]
        for node in reconnecting:
            self.seen[node] = stamp(60 * self.boots + 1)

    def started_at(self):
        return self.started

    def worker_listener_ready(self, rendered):
        if not rendered["services"]["server"]["ports"]:
            return True
        if not self.listener_states[min(self.boots - 1, len(self.listener_states) - 1)]:
            raise deploy.Failure("worker port not published")
        return True

    def write_release(self, image):
        self.calls.append(("release", image))

    def stop(self):
        self.calls.append(("stop",))
        self.running = None

    def readiness(self):
        if self.running in self.broken:
            raise deploy.Failure("not ready")
        labels = next(i for i in self.images.values() if i["Id"] == self.running)["Config"]["Labels"]
        return {"source_revision": labels[deploy.REVISION], "state_format": int(labels[deploy.STATE_FORMAT]),
                "database": "ok", "dependencies": "ready"}

    def playbook_status(self):
        status = self.playbook_answers[min(self.playbook_reads, len(self.playbook_answers) - 1)]
        self.playbook_reads += 1
        if isinstance(status, str):
            raise deploy.Failure(f"aq --local --origin exited 1: {status}")
        return status

    def database_format(self):
        return self.db_format

    def backup(self, dest):
        self.calls.append(("backup",))
        Path(dest).write_bytes(b"dump")
        if self.backup_heartbeat:
            self.seen = {n: stamp(30) for n in self.seen}

    def restore(self, src):
        self.calls.append(("restore", src))
        self.db_format = 184

    def local_images(self, repo):
        return [OLD_REF, NEW_REF, f"{REPO}@sha256:{'0' * 64}"]

    def remove_image(self, ref):
        self.calls.append(("rm", ref))

    def swarm(self):
        nodes = [{"node": {"id": n}, "health": "online", "last_seen_at": t} for n, t in self.seen.items()]
        return {"server": {"owner_availability": {"state": self.availability[0], "generation": str(self.availability[1])}},
                "machines": [{"nodes": nodes}]}

    def allocations(self):
        if self.allocation_fault == "unavailable":
            raise deploy.Failure("/api/v1/swarm/allocations: HTTP 503")
        if self.allocation_fault == "missing":
            return None
        nodes = [{"node_id": n, "boot_id": f"boot-{n}", "health": "online", "last_seen_at": t,
                  "allocation": {"schema_version": 1, "compute_claims": 4, "manual_sessions": 1,
                                 "observed_at": stamp(0)},
                  "slot_availability": {"state": "fresh", "report": {"node_id": n, "boot_id": f"boot-{n}"}},
                  "fresh_until": stamp(5)} for n, t in self.seen.items()]
        if self.allocation_fault == "stale":
            nodes[0]["slot_availability"]["state"] = "stale"
            nodes[0]["allocation"] = None
        if self.allocation_fault == "boot":
            nodes[0]["slot_availability"]["report"]["boot_id"] = "old-boot"
        return {"server_time": stamp(0), "coverage": {"state": "complete"},
                "observation": {"observed_at": stamp(0),
                                "fresh_until": stamp(-1 if self.allocation_fault == "expired" else 5)},
                "data": {"owner_availability": {"state": self.availability[0], "generation": str(self.availability[1])},
                         "machines": [{"nodes": nodes}]}}

    def supervisors(self):
        if self.busy_polls:
            self.busy_polls -= 1
            return [{"enabled": True, "phase": "working"}]
        return [{"enabled": True, "phase": "idle"}, {"enabled": False, "phase": "working"}]

    def set_availability(self, available, generation):
        assert generation == self.availability[1]
        self.availability = ["on" if available else "off", generation + 1]
        self.calls.append(("availability", available))

    def sleep(self, seconds):
        self.now += seconds

    def clock(self):
        return self.now

    def utc_now(self):
        return deploy.timestamp(stamp(0))


@pytest.fixture
def cfg(tmp_path):
    path = tmp_path / "deploy.toml"
    path.write_text(f"""
[deploy]
state_dir = "{tmp_path / 'state'}"
image = "{REPO}:main"
origin = "http://127.0.0.1:28080"
quiet_timeout_secs = 60
ready_timeout_secs = 30
reconnect_timeout_secs = 30
backups_keep = 2
[compose]
project_name = "aq"
project_dir = "/srv/aq"
files = ["/srv/aq/compose.yaml"]
""")
    config = deploy.Config.load(path)
    config.state_dir.mkdir()
    config.release_env.write_text(f"AQ_SERVER_IMAGE={OLD_REF}\n")
    return config


def deployer(cfg, **kw):
    host = FakeHost(cfg, **kw)
    return deploy.Deployer(cfg, host), host


def state(cfg):
    return json.loads((cfg.state_dir / "state.json").read_text())


def test_deploys_the_main_digest_and_restores_availability(cfg):
    d, host = deployer(cfg)
    d.apply()
    s = state(cfg)
    assert s["current"]["image"] == NEW_REF and s["current"]["revision"] == NEW
    assert s["previous"]["image"] == OLD_REF and s["in_flight"] is None
    assert ("start", NEW_REF) in host.calls and ("backup",) in host.calls
    assert host.availability[0] == "on"
    assert [c for c in host.calls if c[0] == "availability"] == [("availability", False), ("availability", True)]
    assert host.calls[-1] == ("rm", f"{REPO}@sha256:{'0' * 64}")  # only images no release uses


def test_host_request_refuses_a_tag_pointing_to_another_revision(cfg):
    d, host = deployer(cfg)
    tag = f"{REPO}:sha-{NEW}"
    host.images[tag] = info("sha256:old", OLD, 184, OLD_REF)
    with pytest.raises(deploy.Failure, match="expected"):
        d.apply(tag, expected_revision=NEW)
    assert not any(call[0] in {"availability", "backup", "start"} for call in host.calls)


def test_host_request_rolls_back_after_failed_exact_image_verification(cfg):
    d, host = deployer(cfg)
    tag = f"{REPO}:sha-{NEW}"
    host.images[tag] = host.images[NEW_REF]
    host.broken.add("sha256:new")
    with pytest.raises(deploy.Failure, match="rolled back"):
        d.apply(tag, expected_revision=NEW)
    assert host.running == "sha256:old"
    assert host.db_format == 184
    assert state(cfg)["in_flight"] is None


def test_restart_checks_the_deploy_journal_after_an_interruption(cfg, monkeypatch):
    d, host = deployer(cfg)
    calls = []
    monkeypatch.setattr(host, "compose", lambda *argv: calls.append(argv), raising=False)
    previous = d.load()
    d.save({**previous, "in_flight": {"target": NEW_REF}})
    with pytest.raises(deploy.Deferred, match="still needs to settle"):
        d.restart()
    assert calls == []
    d.save(previous)
    d.restart()
    assert calls == [("restart", "server")]


@pytest.mark.parametrize("fault", ["unavailable", "missing", "stale", "boot", "expired"])
def test_invalid_allocation_defers_before_touching_admission_or_server(cfg, fault):
    d, host = deployer(cfg)
    host.allocation_fault = fault
    with pytest.raises(deploy.Deferred):
        d.apply()
    assert host.calls == [("pull", f"{REPO}:main")]


def test_evidence_that_expires_during_backup_defers_and_restores_admission(cfg, monkeypatch):
    d, host = deployer(cfg)
    backup = host.backup

    def stale_backup(path):
        backup(path)
        host.allocation_fault = "stale"

    monkeypatch.setattr(host, "backup", stale_backup)
    with pytest.raises(deploy.Deferred):
        d.apply()
    assert not any(call[0] == "start" for call in host.calls)
    assert host.availability[0] == "on"
    assert list(cfg.backups.glob("*.dump")) == []


def test_second_run_is_a_no_op(cfg):
    d, host = deployer(cfg)
    d.apply()
    host.calls.clear()
    d.apply()
    assert [c[0] for c in host.calls] == ["pull"]


def test_leaves_availability_off_when_the_owner_turned_it_off(cfg):
    d, host = deployer(cfg)
    host.availability = ["off", 3]
    d.apply()
    assert host.availability == ["off", 3]


def test_never_ready_without_migration_swaps_back_without_restore(cfg):
    d, host = deployer(cfg)
    host.broken.add("sha256:new")
    host.migrates = False
    with pytest.raises(deploy.Failure, match="rolled back"):
        d.apply()
    assert not any(c[0] == "restore" for c in host.calls)
    assert [c for c in host.calls if c == ("start", NEW_REF)] == [("start", NEW_REF)]
    assert host.running == "sha256:old" and host.calls[-2:][0] == ("start", OLD_REF)
    s = state(cfg)
    assert s["current"]["image"] == OLD_REF and NEW_REF in s["failed"] and s["in_flight"] is None
    assert host.availability[0] == "on"
    host.calls.clear()
    d.apply()  # the failed digest is not retried by the timer
    assert [c[0] for c in host.calls] == ["pull"]


def test_failure_after_migration_restores_the_backup(cfg):
    d, host = deployer(cfg)
    host.broken.add("sha256:new")
    with pytest.raises(deploy.Failure):
        d.apply()
    restore = [c for c in host.calls if c[0] == "restore"]
    assert len(restore) == 1 and restore[0][1].endswith(f"-{OLD[:12]}.dump")
    assert host.calls.index(("stop",)) < host.calls.index(restore[0]) < host.calls.index(("start", OLD_REF))
    assert host.db_format == 184 and host.running == "sha256:old"


def test_failed_rollback_needs_an_operator(cfg):
    d, host = deployer(cfg)
    host.broken.update({"sha256:new", "sha256:old"})
    with pytest.raises(deploy.Failure, match="rollback"):
        d.apply()
    assert state(cfg)["needs_operator"]
    assert host.availability[0] == "off"
    with pytest.raises(deploy.Failure, match="needs operator"):
        d.apply()
    d.ack()
    assert state(cfg)["needs_operator"] is None


def test_busy_supervisors_defer_without_touching_the_server(cfg):
    d, host = deployer(cfg)
    host.busy_polls = 10 ** 6
    with pytest.raises(deploy.Deferred):
        d.apply()
    assert not any(c[0] in ("start", "backup", "stop") for c in host.calls)
    assert host.availability[0] == "on"


def test_waits_for_supervisors_to_finish(cfg):
    d, host = deployer(cfg)
    host.busy_polls = 3
    d.apply()
    assert state(cfg)["current"]["image"] == NEW_REF


def test_a_sleeping_worker_does_not_undo_a_deploy(cfg):
    d, host = deployer(cfg)
    host.reconnecting = {"n1"}
    d.apply()
    assert state(cfg)["current"]["image"] == NEW_REF


def test_no_worker_reconnecting_rolls_back(cfg):
    d, host = deployer(cfg)
    host.reconnecting = set()
    with pytest.raises(deploy.Failure, match="none of the 2 online workers reconnected"):
        d.apply()
    assert host.running == "sha256:old" and state(cfg)["current"]["image"] == OLD_REF


def test_heartbeat_during_backup_does_not_count_as_reconnection(cfg):
    d, host = deployer(cfg)
    host.backup_heartbeat = True
    host.reconnecting = set()
    with pytest.raises(deploy.Failure, match="none of the 2 online workers reconnected"):
        d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF), ("start", OLD_REF)]


def test_stale_online_observations_after_restart_do_not_count(cfg, monkeypatch):
    d, host = deployer(cfg)
    start = host.start

    def stale_start(image):
        start(image)
        host.seen = {n: stamp(59) for n in host.seen}

    monkeypatch.setattr(host, "start", stale_start)
    with pytest.raises(deploy.Failure, match="none of the 2 online workers reconnected"):
        d.apply()
    assert state(cfg)["current"]["image"] == OLD_REF


def test_missing_publication_recreates_same_image_once_and_accepts_final_boot_heartbeats(cfg, capsys):
    d, host = deployer(cfg)
    host.listener_states = [False, True]
    d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF), ("start", NEW_REF)]
    assert not any(c[0] in ("stop", "restore") for c in host.calls)
    assert all(deploy.timestamp(t) > deploy.timestamp(host.started) for t in host.seen.values())
    assert state(cfg)["current"]["image"] == NEW_REF and host.availability[0] == "on"
    assert capsys.readouterr().out.count("retry 1/1") == 1


def test_heartbeats_from_first_boot_do_not_satisfy_recreation(cfg):
    d, host = deployer(cfg)
    host.listener_states = [False, True]
    host.reconnecting_by_boot = [{"n1", "n2"}, set()]
    with pytest.raises(deploy.Failure, match="none of the 2 online workers reconnected"):
        d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF), ("start", NEW_REF), ("start", OLD_REF)]
    assert state(cfg)["current"]["image"] == OLD_REF


def test_unrecovered_publication_rolls_back_after_one_retry(cfg, capsys):
    d, host = deployer(cfg)
    host.listener_states = [False]
    with pytest.raises(deploy.Failure, match="host-published worker listener"):
        d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF), ("start", NEW_REF), ("start", OLD_REF)]
    assert len([c for c in host.calls if c[0] == "restore"]) == 1
    assert NEW_REF in state(cfg)["failed"] and host.availability[0] == "on"
    assert capsys.readouterr().out.count("retry 1/1") == 1


def test_no_published_worker_port_still_deploys_without_a_retry(cfg):
    d, host = deployer(cfg)
    host.ports = []
    host.listener_states = [False]
    d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF)]
    assert state(cfg)["current"]["image"] == NEW_REF


def test_recovery_keeps_the_retry_count_and_workers(cfg, monkeypatch):
    d, host = deployer(cfg)
    host.listener_states = [False]
    start = host.start

    def interrupted_start(image):
        if host.boots == 1:
            raise KeyboardInterrupt
        start(image)

    monkeypatch.setattr(host, "start", interrupted_start)
    with pytest.raises(KeyboardInterrupt):
        d.apply()
    flight = state(cfg)["in_flight"]
    assert flight["listener_retries"] == 1 and set(flight["workers"]) == {"n1", "n2"}
    monkeypatch.setattr(host, "start", start)
    d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF), ("start", OLD_REF)]
    assert state(cfg)["current"]["image"] == OLD_REF


def test_interrupted_deploy_still_requires_post_restart_heartbeats(cfg, monkeypatch):
    d, host = deployer(cfg)
    host.backup_heartbeat = True
    host.reconnecting = set()
    verify = d.verify

    def interrupted_verify(*args):
        raise KeyboardInterrupt

    monkeypatch.setattr(d, "verify", interrupted_verify)
    with pytest.raises(KeyboardInterrupt):
        d.apply()
    monkeypatch.setattr(d, "verify", verify)
    d.apply()
    assert state(cfg)["current"]["image"] == OLD_REF
    assert "none of the 2 online workers reconnected" in state(cfg)["failed"][NEW_REF]


def test_refuses_a_state_format_downgrade(cfg):
    d, host = deployer(cfg, new_format=183)
    with pytest.raises(deploy.Failure, match="downgrade"):
        d.apply()
    assert not any(c[0] in ("start", "backup") for c in host.calls)
    assert NEW_REF in state(cfg)["failed"]


def test_refuses_a_server_changed_by_hand(cfg):
    d, host = deployer(cfg)
    d.apply()
    host.running = "sha256:other"
    host.images[f"{REPO}:main"] = info("sha256:newer", "c" * 40, 186, f"{REPO}@sha256:{'3' * 64}")
    with pytest.raises(deploy.Failure, match="by hand"):
        d.apply()


def test_an_interrupted_deploy_is_committed_when_ready_or_rolled_back(cfg):
    d, host = deployer(cfg)
    s = d.load()
    target = deploy.release(NEW_REF, host.images[NEW_REF])
    s["in_flight"], s["paused"] = {"target": target, "previous": s["current"], "backup": None}, 7
    d.save(s)
    host.running, host.availability, host.db_format = "sha256:new", ["off", 7], 185
    d.apply()
    s = state(cfg)
    assert s["current"]["image"] == NEW_REF and s["in_flight"] is None and host.availability[0] == "on"

    s["in_flight"] = {"target": deploy.release(OLD_REF, host.images[OLD_REF]) | {"image": "x", "id": "sha256:gone"},
                      "previous": s["current"], "backup": None}
    d.save(s)
    d.apply()  # the target is not running: roll back to the recorded previous release
    s = state(cfg)
    assert s["in_flight"] is None and "x" in s["failed"] and host.running == "sha256:new"


def test_operator_rollback_needs_restore_across_state_formats(cfg):
    d, host = deployer(cfg)
    d.apply()
    with pytest.raises(deploy.Failure, match="--restore-backup"):
        d.rollback(False)
    d.rollback(True)
    s = state(cfg)
    assert s["current"]["image"] == OLD_REF and s["previous"] is None
    assert host.running == "sha256:old" and any(c[0] == "restore" for c in host.calls)


def test_compose_change_check():
    before = {"name": "p", "services": {"server": {"image": "a", "x": 1}, "init": {"image": "a"}, "pg": {"image": "pg"}}}
    after = json.loads(json.dumps(before))
    after["services"]["server"]["image"] = after["services"]["init"]["image"] = "b"
    assert deploy.changed_only_images(before, after, "b")
    after["services"]["pg"]["image"] = "b2"
    assert not deploy.changed_only_images(before, after, "b")
    after["services"]["pg"]["image"] = "pg"
    after["services"]["server"]["x"] = 2
    assert not deploy.changed_only_images(before, after, "b")


def test_backup_pruning_keeps_newest_and_protected():
    paths = [Path(f"/b/2026112{i}T000000Z-x.dump") for i in range(5)]
    pruned = deploy.backups_to_prune(paths, 2, {str(paths[0])})
    assert pruned == [paths[2], paths[1]]


def test_repository_and_pinning():
    assert deploy.repository("ghcr.io/o/aq-server:main") == "ghcr.io/o/aq-server"
    assert deploy.repository("localhost:5000/aq@sha256:" + "1" * 64) == "localhost:5000/aq"
    assert deploy.pinned(f"{REPO}:main", info("i", NEW, 1, NEW_REF)) == NEW_REF
    with pytest.raises(deploy.Failure):
        deploy.pinned(f"{REPO}:main", info("i", NEW, 1, "other/repo@sha256:" + "1" * 64))
    with pytest.raises(deploy.Failure):
        deploy.release("x", {"Id": "i", "Config": {"Labels": {}}})


def test_a_run_that_died_with_availability_off_is_followed_by_one_that_restores_it(cfg):
    d, host = deployer(cfg)
    s = d.load()
    s["paused"] = 8
    d.save(s)
    host.availability = ["off", 8]
    host.running = "sha256:new"  # nothing to deploy: the restore still happens first
    s["current"] = deploy.release(NEW_REF, host.images[NEW_REF])
    d.save(s)
    d.apply()
    assert host.availability[0] == "on" and state(cfg)["paused"] is None


@pytest.fixture
def health_service():
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.server.paths.append(self.path)
            self.send_response(self.server.status)
            self.end_headers()
            self.wfile.write(json.dumps(self.server.health).encode())

        def log_message(self, *args):
            pass

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        server.status, server.health, server.paths = 200, {"status": "ok"}, []
        thread = threading.Thread(target=lambda: server.serve_forever(poll_interval=0.01))
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


@pytest.mark.parametrize("status", [200, 503])
def test_preflight_uses_exact_allocation_http_read(cfg, health_service, status, monkeypatch):
    fake = FakeHost(cfg)
    health_service.status = status
    health_service.health = fake.allocations()
    host = deploy.Host(replace(cfg, origin=f"http://127.0.0.1:{health_service.server_port}"))
    monkeypatch.setattr(host, "utc_now", fake.utc_now)
    d = deploy.Deployer(host.cfg, host)
    if status == 200:
        assert d.rollout_workers() == fake.seen
    else:
        with pytest.raises(deploy.Deferred, match="HTTP 503"):
            d.rollout_workers()
    assert health_service.paths == ["/api/v1/swarm/allocations"]


def published_config(port, host_ip="127.0.0.1"):
    return {"services": {"server": {"ports": [
        {"target": 8080, "published": "28080", "protocol": "tcp", "host_ip": host_ip},
        {"target": 8081, "published": str(port), "protocol": "tcp", "host_ip": host_ip},
    ]}}}


def probe_host(cfg, monkeypatch, ports):
    """Only Docker inspection is faked; the production probe runs real host-side curl."""
    host = deploy.Host(cfg)
    run = host.run

    def inspected(argv, **kwargs):
        if argv[0] == "docker":
            assert argv == ["docker", "inspect", "--format", "{{json .NetworkSettings.Ports}}", cfg.container]
            return json.dumps(ports)
        return run(argv, **kwargs)

    monkeypatch.setattr(host, "run", inspected)
    return host


@pytest.mark.parametrize("host_ip", ["127.0.0.1", "0.0.0.0", ""])
def test_host_probe_checks_published_worker_health(cfg, monkeypatch, health_service, host_ip):
    port = health_service.server_port
    ports = {"8081/tcp": [{"HostIp": host_ip, "HostPort": str(port)}]}
    host = probe_host(cfg, monkeypatch, ports)
    assert host.worker_listener_ready(published_config(port, host_ip))
    assert health_service.paths == ["/healthz"]


@pytest.mark.parametrize("ports", [None, {}, {"8081/tcp": None}, {"8081/tcp": []},
                                   {"8081/tcp": [{"HostIp": "127.0.0.1", "HostPort": "28082"}]},
                                   {"8081/tcp": [{"HostIp": "127.0.0.2", "HostPort": "28081"}]}])
def test_host_probe_rejects_missing_or_wrong_actual_publication(cfg, monkeypatch, ports):
    host = probe_host(cfg, monkeypatch, ports)
    with pytest.raises(deploy.Failure, match="no published binding"):
        host.worker_listener_ready(published_config(28081))


def test_host_probe_rejects_inaccessible_published_listener(cfg, monkeypatch):
    with socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))  # Reserved but not listening: connections are refused.
        port = reserved.getsockname()[1]
        host = probe_host(cfg, monkeypatch, {"8081/tcp": [{"HostIp": "127.0.0.1", "HostPort": str(port)}]})
        with pytest.raises(deploy.Failure, match="curl"):
            host.worker_listener_ready(published_config(port))


@pytest.mark.parametrize("status,health", [(503, {"status": "ok"}), (200, {"status": "failed"})])
def test_host_probe_rejects_unhealthy_worker_endpoint(cfg, monkeypatch, health_service, status, health):
    health_service.status, health_service.health = status, health
    port = health_service.server_port
    host = probe_host(cfg, monkeypatch, {"8081/tcp": [{"HostIp": "127.0.0.1", "HostPort": str(port)}]})
    with pytest.raises(deploy.Failure):
        host.worker_listener_ready(published_config(port))


@pytest.mark.parametrize("fault", ["missing publication", "unhealthy endpoint"])
def test_rollout_recovers_the_real_host_probe_once(cfg, monkeypatch, health_service, fault, capsys):
    d, host = deployer(cfg)
    port = health_service.server_port
    host.ports = published_config(port)["services"]["server"]["ports"]
    ports = {}
    probe = probe_host(cfg, monkeypatch, ports)
    monkeypatch.setattr(host, "worker_listener_ready", probe.worker_listener_ready)
    start = host.start

    def start_with_publication(image):
        start(image)
        ports["8081/tcp"] = [{"HostIp": "127.0.0.1", "HostPort": str(port)}]
        health_service.status = 200
        if host.boots == 1:
            if fault == "missing publication":
                ports.clear()
            else:
                health_service.status = 503

    monkeypatch.setattr(host, "start", start_with_publication)
    d.apply()
    assert [c for c in host.calls if c[0] == "start"] == [("start", NEW_REF), ("start", NEW_REF)]
    assert state(cfg)["current"]["image"] == NEW_REF
    assert health_service.paths and set(health_service.paths) == {"/healthz"}
    assert capsys.readouterr().out.count("retry 1/1") == 1


@pytest.mark.parametrize("published", [None, "0", "1-65535"])
def test_host_probe_supports_dynamic_publication(cfg, monkeypatch, health_service, published):
    config = published_config(published)
    config["services"]["server"]["ports"][-1]["published"] = published
    port = health_service.server_port
    host = probe_host(cfg, monkeypatch, {"8081/tcp": [{"HostIp": "127.0.0.1", "HostPort": str(port)}]})
    assert host.worker_listener_ready(config)


@pytest.mark.parametrize("ports", [[], [{"target": 8080, "published": "28080"}],
                                   [{"target": 8081, "published": "28081", "protocol": "udp"}]])
def test_host_probe_supports_no_published_worker_port(cfg, monkeypatch, ports):
    host = deploy.Host(cfg)

    def unexpected(*args, **kwargs):
        pytest.fail("no host worker port is configured; no probe should run")

    monkeypatch.setattr(host, "run", unexpected)
    assert host.worker_listener_ready({"services": {"server": {"ports": ports}}})


def test_heartbeat_timestamp_comparison_handles_docker_precision_and_offsets():
    started = deploy.timestamp("2026-11-26T10:01:00.123456789Z")
    assert deploy.timestamp("2026-11-26T11:01:00.12+01:00") < started
    assert deploy.timestamp("2026-11-26T10:01:00.124Z") > started


def with_namespace(cfg, value=NAMESPACE):
    return dataclasses.replace(cfg, playbook_namespace=value)


def test_without_an_installation_namespace_the_driver_is_not_read(cfg):
    d, host = deployer(cfg)
    d.apply()
    assert host.playbook_reads == 0 and state(cfg)["current"]["image"] == NEW_REF


def test_release_verification_requires_the_installation_driver_active(cfg):
    d, host = deployer(with_namespace(cfg))
    # Unavailable while the owner opens, then retrying, then active: waited for, not a failure.
    retrying = {**ACTIVE, "automatic_driver_state": "retrying", "automatic_driver_reason": "collecting events"}
    host.playbook_answers = ["playbooks unavailable: opening the engine", retrying, ACTIVE]
    d.apply()
    assert host.playbook_reads == 3
    assert state(cfg)["current"]["image"] == NEW_REF and host.availability[0] == "on"


@pytest.mark.parametrize("answer, reason", [
    ("playbooks unavailable: playbook owner startup refused: playbook namespace \"installation\" is refused: "
     "project execution binding revision 93 has enabled=false", "binding revision 93 has enabled=false"),
    ({"namespace": {"namespace_id": "00000000-0000-4000-8000-000000000000"}, "automatic_driver_state": "active"},
     "not the installation namespace"),
    ({**ACTIVE, "automatic_driver_state": "stopped"}, "driver is stopped"),
])
def test_an_unavailable_installation_driver_rolls_the_release_back(cfg, answer, reason):
    d, host = deployer(with_namespace(cfg))
    host.playbook_answers = [answer]
    with pytest.raises(deploy.Failure, match="rolled back") as failed:
        d.apply()
    assert reason in str(failed.value)
    s = state(cfg)
    assert s["current"]["image"] == OLD_REF and NEW_REF in s["failed"] and s["needs_operator"] is None
    assert reason in s["failed"][NEW_REF]
    assert host.running == "sha256:old" and host.availability[0] == "on"


def test_the_installation_namespace_must_be_a_uuid(cfg, tmp_path):
    path = tmp_path / "deploy.toml"
    text = path.read_text().replace("[compose]", 'playbook_namespace = "installation"\n[compose]')
    path.write_text(text)
    with pytest.raises(ValueError, match="playbook_namespace"):
        deploy.Config.load(path)
    path.write_text(text.replace('"installation"', f'"{NAMESPACE}"'))
    assert deploy.Config.load(path).playbook_namespace == NAMESPACE


def test_existing_host_names_are_kept_by_configuration(cfg):
    cfg = replace(cfg, project_name="aq-ms1")
    assert cfg.container == "aq-ms1-server-1"
    assert cfg.postgres == "aq-ms1-postgres-1"
    d, host = deployer(cfg)
    d.apply()
    assert state(cfg)["current"]["image"] == NEW_REF
    calls = []
    real_host = deploy.Host(cfg)
    real_host.run = lambda args, **kwargs: calls.append(args) or ""
    real_host.compose("config")
    assert calls[0][calls[0].index("--project-name") + 1] == "aq-ms1"
    d.rollback(restore_backup=True)
    assert state(cfg)["current"]["image"] == OLD_REF
