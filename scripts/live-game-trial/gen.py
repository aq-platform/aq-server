import os
import sys
import json
import subprocess
import time
import shutil
from pathlib import Path

s = Path(__file__).resolve().parents[2]
w = Path(os.environ["W"])
q = w / "target/qual"
sys.path.insert(0, str(s / "scripts"))
root = Path(sys.argv[1])
os.environ.update(
    AQ_STACK_HOME=str(root),
    AQ_STACK_WORKER_SRC=str(w),
    AQ_STACK_ENVIRONMENT="aq-workstation-godot-live-v1",
    AQ_STACK_ENROLLED_NODES="0",
    AQ_STACK_REVISION="8",
)
import profiled as p  # noqa: E402

os.umask(0o077)
p.PROJECT, p.WORKSPACE, p.REPOSITORY, node, base, handle = sys.argv[2:8]
p.MODEL = "claude-opus-5-6"
p.DEFAULT_INTELLIGENCE = "standard-medium"
p.EXECUTION_MS = 360000
p.PHASE_LEASE_MS = p.EXECUTION_MS
p.POLICY_BODY["delivery"] = "required"
r = p.RUNTIME
c = p.NODE / "config"
t = p.NODE / "state"
for directory in [
    r,
    c,
    t,
    t / "host",
    t / "git",
    t / "harnesses",
    root / "channel",
    root / "media",
]:
    directory.mkdir(parents=True, exist_ok=True)
for x, y in [
    ("aq-session-host", q / "host"),
    ("aq-agent", q / "agent"),
    ("aq-worker", w / "target/debug/aq-worker"),
]:
    (r / x).symlink_to(y)
shutil.copytree(q / "bundles" / "claude-2.1.357", t / "harnesses" / "claude-2.1.357")
template = dict(
    image="docker.io/library/rust@sha256:3e0d823e8d835926850d060b26c2d4941293663c71f4266ebeafa89bea81fafd",
    digest="sha256:3e0d823e8d835926850d060b26c2d4941293663c71f4266ebeafa89bea81fafd",
)
docker = dict(
    socket=str(
        Path((q / "podroot").read_text().strip()) / "run/aq-sandbox/podman.sock"
    ),
    templates=[template],
    shared_root_fs=True,
    channel_root=str(root / "channel"),
)
defs = json.loads(subprocess.check_output([r / "aq-worker", "ms1-definitions"]))
source = dict(base=dict(algorithm="sha1", hex=base), retention_handle=handle)
n = p.NodeProfileInputs(
    dict(workspace_id=p.WORKSPACE),
    source,
    dict(docker_local=docker),
    node,
    [node],
    defs,
    template,
    "Disposable AQ Windows game trial, trusted host",
    p.pin("aq-session-host", "aq.host/aq-session-host"),
    p.pin("aq-agent", "aq.host/aq-agent"),
    p.tmux_pin(),
)
p.read_node_profile_inputs = lambda: n
b = p.build()
for k, v in b["files"].items():
    (c / k).write_text(v)
b["binding"] = p.binding_rev(b, {})
b["binding"]["publication"] = dict(mode="pull_request", target="refs/heads/main")
envref = p.ENVIRONMENT + "@8"
b["binding"]["allowed_environments"] = [envref]
i = b["intelligence"]
i["material_store"] = str(root / "logins")
i["credentials"][0]["secret_file"] = str(root / "material")
b["profiled"]["qualified_runtimes"][0]["backend_kind"] = "docker-local"
native = json.loads(b["files"]["native.json"])
policy = json.loads((q / "config.json").read_text())
policy.update(
    protocol=1,
    node=node,
    project=p.PROJECT,
    environment=native["executor"]["settings"]["environment"],
    profiles=[
        dict(
            harness="claude",
            cli=p.CLI_VERSION,
            model=p.MODEL,
            adapter=native["adapter"],
        )
    ],
    template=template["digest"],
    vision=True,
    desktop_safe=True,
    job_cleanup=True,
    qualified_until_ms=int(time.time() * 1000) + 700000,
    image_requirement="fixture-png",
    steps=[
        dict(op="input", action="ui_accept"),
        dict(op="input", action="ui_right"),
        dict(op="assert", key="crossed", equals=True),
        dict(op="events"),
        dict(op="shot"),
    ],
)
b["workstation"] = policy
(root / "bundle").write_text(json.dumps(b))
