#!/usr/bin/env python3
"""Record and prepare an immutable AQ server/supervisor release pair."""

import argparse
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import time
import zipfile


REPOSITORY = "aq-platform/aq-server"
WORKFLOW = ".github/workflows/server-image.yml"
REF = "refs/heads/main"
RECEIPT_FILE = os.environ.get("AQ_RELEASE_RECEIPT_FILE", "release.json")
ARTIFACT_PREFIX = os.environ.get("AQ_RELEASE_ARTIFACT_PREFIX", "release")
IMAGES = {"server": "ghcr.io/aq-platform/aq-server", "supervisor": "ghcr.io/aq-platform/aq-supervisor-host"}
# The production feature string: CARGO_FEATURES in server-image.yml. The
# host release adapter (deploy/host-control/release.py, outside this
# repository) pins the same string, so a change here must be paired with the
# owner's adapter update (docs/operations/host-control.md, "Production feature
# string"). `check-workflow` fails CI when the workflow and this constant differ.
# supervisor_full_access gates no code; it stays only because the installed
# adapter expects it (docs/operations/automated-deploy.md#compatibility-feature-label).
PRODUCTION_FEATURES = "project_environments,supervisor_full_access,provider_records,scoped_playbooks"
WORKFLOW_FEATURES = re.compile(r"^\s*CARGO_FEATURES:\s*(?P<value>\S+)\s*(?:#.*)?$")
REVISION_LABEL = "org.opencontainers.image.revision"
FEATURES_LABEL = "io.agent-q.supervisor-features"
SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
SHA256 = re.compile(r"[0-9a-f]{64}")
SUPERVISOR = "/usr/local/bin/aq-supervisor-host"
SERVER = "/usr/local/bin/aq-server"
PLAYBOOKS = "/usr/local/libexec/aq-playbooks"
MCP_INPUT = (b'{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}\n'
             b'{"jsonrpc":"2.0","id":2,"method":"tools/list"}\n')


def require(condition, message):
    if not condition:
        raise ValueError(message)


def valid(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def positive_id(value):
    return type(value) is int and value > 0


def command(*args, data=b""):
    return subprocess.check_output(args, input=data)


def github(path):
    # gh uses the host's Actions-read identity. No credential is passed in argv.
    return command("gh", "api", "--hostname", "github.com", f"repos/{REPOSITORY}/actions/{path}")


def image_ref(kind, digest):
    require(valid(DIGEST, digest), f"invalid {kind} OCI digest")
    return f"{IMAGES[kind]}@{digest}"


def receipt_body(commit, features, run_id, attempt, server, supervisor):
    require(valid(SHA, commit), "release requires a full lowercase commit SHA")
    require(positive_id(run_id) and positive_id(attempt), "invalid Actions run identity")
    for kind, digest in (("server", server), ("supervisor", supervisor)):
        image_ref(kind, digest)
    return {
        "schema_version": 1, "repository": REPOSITORY, "workflow": WORKFLOW,
        "event": "push", "ref": REF, "protected": True, "commit": commit,
        "features": features, "run_id": run_id, "run_attempt": attempt,
        "server_digest": server, "supervisor_digest": supervisor,
    }


def record(server, supervisor, env):
    require((env.get("GITHUB_REPOSITORY"), env.get("GITHUB_EVENT_NAME"), env.get("GITHUB_REF"),
             env.get("GITHUB_REF_PROTECTED")) == (REPOSITORY, "push", REF, "true"),
            "only a protected main push may record an AQ release")
    return receipt_body(env["GITHUB_SHA"], env["CARGO_FEATURES"], int(env["GITHUB_RUN_ID"]),
                        int(env["GITHUB_RUN_ATTEMPT"]), server, supervisor)


def release_run(commit):
    listing = json.loads(github(f"workflows/server-image.yml/runs?branch=main&event=push&head_sha={commit}&per_page=100"))
    runs = listing["workflow_runs"]
    require(listing["total_count"] == len(runs), "incomplete Actions run listing")
    matching = [run for run in runs if (
        run["head_sha"], run["head_branch"], run["event"], run["path"].split("@", 1)[0],
        run["repository"]["full_name"], (run.get("head_repository") or {}).get("full_name"),
    ) == (commit, "main", "push", WORKFLOW, REPOSITORY, REPOSITORY)]
    require(matching, "no server-image push run for the requested main commit")
    run = max(matching, key=lambda item: item["id"])
    require(run["status"] == "completed" and run["conclusion"] == "success",
            "server-image push run has not completed successfully")
    require(positive_id(run["id"]) and positive_id(run["run_attempt"]), "invalid Actions run identity")
    return run


def load_receipt(commit, features):
    require(valid(SHA, commit), "release requires a full lowercase commit SHA")
    run = release_run(commit)
    run_id, attempt = run["id"], run["run_attempt"]
    name = f"{ARTIFACT_PREFIX}-{commit}-{attempt}"
    listing = json.loads(github(f"runs/{run_id}/artifacts?name={name}"))
    artifacts = listing["artifacts"]
    require(listing["total_count"] == len(artifacts) == 1, "missing or ambiguous release receipt")
    artifact = artifacts[0]
    require(artifact["name"] == name and artifact["expired"] is False and positive_id(artifact["id"]),
            "release receipt artifact is invalid or expired")
    binding = artifact["workflow_run"]
    require((binding["id"], binding["head_branch"], binding["head_sha"],
             binding["repository_id"], binding["head_repository_id"]) ==
            (run_id, "main", commit, run["repository"]["id"], run["head_repository"]["id"]),
            "release receipt artifact belongs to another run")
    require(0 < artifact["size_in_bytes"] <= 16384, "release receipt archive size limit")
    bundle = github(f"artifacts/{artifact['id']}/zip")
    require(len(bundle) <= 16384 and artifact["digest"] == f"sha256:{hashlib.sha256(bundle).hexdigest()}",
            "release receipt archive digest mismatch")
    with zipfile.ZipFile(io.BytesIO(bundle)) as archive:
        require(archive.namelist() == [RECEIPT_FILE] and archive.getinfo(RECEIPT_FILE).file_size <= 4096,
                "invalid release receipt archive contents")
        receipt = json.loads(archive.read(RECEIPT_FILE))
    expected = receipt_body(commit, features, run_id, attempt, receipt["server_digest"], receipt["supervisor_digest"])
    require(receipt.get("features") == features,
            f"release receipt feature set mismatch: expected {features!r}, got {receipt.get('features')!r}")
    require(receipt == expected, "release receipt identity or feature set does not match the requested release")
    return receipt


def workflow_features(text):
    """The CARGO_FEATURES value server-image.yml builds with (its env entry)."""
    values = [m.group("value").strip("'\"") for m in map(WORKFLOW_FEATURES.match, text.splitlines()) if m]
    require(len(values) == 1, f"expected one CARGO_FEATURES entry in {WORKFLOW}, found {len(values)}")
    return values[0]


def check_workflow(text):
    features = workflow_features(text)
    require(features == PRODUCTION_FEATURES,
            f"{WORKFLOW} CARGO_FEATURES is {features!r} but scripts/release-pair.py PRODUCTION_FEATURES is "
            f"{PRODUCTION_FEATURES!r}. Update PRODUCTION_FEATURES in the same change and follow "
            "docs/operations/host-control.md (Production feature string): the host release adapter "
            "pins this string and refuses a release built with another one.")
    return features


def inspect_image(image):
    records = json.loads(command("docker", "image", "inspect", image))
    require(len(records) == 1 and valid(DIGEST, records[0]["Id"]), "invalid Docker image identity")
    return records[0]


def pull_image(kind, digest, commit, features):
    require(valid(SHA, commit), "release requires a full lowercase commit SHA")
    ref = image_ref(kind, digest)
    command("docker", "pull", "--quiet", ref)
    image = inspect_image(ref)
    require(ref in image["RepoDigests"], f"{kind} image OCI digest mismatch")
    labels = image["Config"]["Labels"] or {}
    require(labels.get(REVISION_LABEL) == commit, f"{kind} image revision mismatch")
    require(labels.get(FEATURES_LABEL) == features,
            f"{kind} image feature set mismatch: expected {features!r}, got {labels.get(FEATURES_LABEL)!r}")
    return image["Id"]


def pull_release(commit, features):
    receipt = load_receipt(commit, features)
    started = time.monotonic()
    server = pull_image("server", receipt["server_digest"], commit, features)
    base = pull_image("supervisor", receipt["supervisor_digest"], commit, features)
    return {
        **receipt, "server_ref": image_ref("server", receipt["server_digest"]),
        "supervisor_base_ref": image_ref("supervisor", receipt["supervisor_digest"]),
        "server_id": server, "supervisor_base_id": base,
        "pull_seconds": round(time.monotonic() - started, 3),
    }


def run_image(image, entrypoint, *args, data=b"", user="0:0"):
    return command("docker", "run", "--rm", "--pull=never", "--network=none", "--read-only", "-i",
                   "--user", user, "--entrypoint", entrypoint, image, *args, data=data)


def server_behavior(image, features):
    if "provider_records" in features.split(","):
        help_text = run_image(image, SERVER, "import-provider-config", "--help")
        require(b"Usage: aq-server import-provider-config" in help_text,
                "server provider config importer help failed")


def supervisor_behavior(image, features):
    mcp = [json.loads(line) for line in run_image(image, SUPERVISOR, "mcp", data=MCP_INPUT).splitlines()]
    require([reply.get("id") for reply in mcp] == [1, 2] and
            mcp[0]["result"]["serverInfo"]["name"] == "aq", "supervisor MCP initialize failed")
    tools = {tool["name"] for tool in mcp[1]["result"]["tools"]}
    require({"aq_discover", "aq_describe", "aq_command", "aq_attachment", "repo_sync", "repo_read"} <= tools,
            "supervisor MCP tools are missing")
    help_text = run_image(image, PLAYBOOKS, "--help")
    require(b"Usage: aq-playbooks" in help_text, "playbooks CLI help failed")
    return mcp, help_text


def image_files(image, paths, user="0:0"):
    checksums = run_image(image, "/bin/sh", "-ec",
                          'for path do test -x "$path"; done; exec sha256sum --zero -- "$@"',
                          "check-executables", *paths, user=user)
    return checksums.decode().removesuffix("\0").split("\0")


def verify_fleet(base_id, fleet_id, natives):
    require(valid(DIGEST, base_id) and valid(DIGEST, fleet_id) and base_id != fleet_id,
            "base and composed fleet must be distinct immutable Docker image IDs")
    require(isinstance(natives, dict) and natives and
            all(path.startswith("/") and "\0" not in path and valid(SHA256, digest)
                for path, digest in natives.items()),
            "expected native closure must contain absolute paths and SHA-256 checksums")
    base, fleet = inspect_image(base_id), inspect_image(fleet_id)
    layers = base["RootFS"]["Layers"]
    require(base["Id"] == base_id and fleet["Id"] == fleet_id and layers and
            fleet["RootFS"]["Layers"][:len(layers)] == layers, "fleet does not extend the pulled base")
    config = base["Config"]
    require(all(fleet["Config"].get(key) == config.get(key) for key in ("Entrypoint", "Cmd", "User")) and
            all(fleet["Config"]["Labels"].get(key) == config["Labels"].get(key)
                for key in (REVISION_LABEL, FEATURES_LABEL)),
            "fleet changed the base runtime identity or launch configuration")
    executables = (SUPERVISOR, PLAYBOOKS)
    require(image_files(base_id, executables) == image_files(fleet_id, executables),
            "fleet changed the supervisor or playbooks executable")
    features = config["Labels"][FEATURES_LABEL]
    require(supervisor_behavior(base_id, features) == supervisor_behavior(fleet_id, features),
            "fleet changed supervisor or playbooks behavior")
    require(image_files(fleet_id, natives, user="10001:10001") ==
            [f"{digest}  {path}" for path, digest in natives.items()], "fleet native closure digest mismatch")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    writer = sub.add_parser("record")
    writer.add_argument("server_digest")
    writer.add_argument("supervisor_digest")
    check = sub.add_parser("check-image")
    check.add_argument("kind", choices=IMAGES)
    check.add_argument("digest")
    pull = sub.add_parser("pull")
    for action in (check, pull):
        action.add_argument("commit")
        action.add_argument("features")
    fleet = sub.add_parser("verify-fleet")
    fleet.add_argument("base_id")
    fleet.add_argument("fleet_id")
    fleet.add_argument("native_manifest", type=argparse.FileType("r"), help="JSON object mapping paths to SHA-256 checksums")
    workflow = sub.add_parser("check-workflow", help="fail unless server-image.yml builds PRODUCTION_FEATURES")
    workflow.add_argument("path", nargs="?", type=argparse.FileType("r"), help=f"default: {WORKFLOW}")
    sub.add_parser("features", help="print PRODUCTION_FEATURES")
    args = parser.parse_args(argv)
    try:
        if args.command == "record":
            print(json.dumps(record(args.server_digest, args.supervisor_digest, os.environ)))
        elif args.command == "check-image":
            image = pull_image(args.kind, args.digest, args.commit, args.features)
            if args.kind == "supervisor":
                supervisor_behavior(image, args.features)
            else:
                server_behavior(image, args.features)
            print(image)
        elif args.command == "check-workflow":
            if args.path is None:
                root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
                with open(os.path.join(root, WORKFLOW), encoding="utf-8") as file:
                    text = file.read()
            else:
                text = args.path.read()
            print(check_workflow(text))
        elif args.command == "features":
            print(PRODUCTION_FEATURES)
        elif args.command == "pull":
            print(json.dumps(pull_release(args.commit, args.features)))
        else:
            verify_fleet(args.base_id, args.fleet_id, json.load(args.native_manifest))
    except (ValueError, OSError, KeyError, TypeError, zipfile.BadZipFile, subprocess.CalledProcessError) as error:
        print(f"release: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
