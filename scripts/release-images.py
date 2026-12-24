#!/usr/bin/env python3
"""Publish the protected AQ image pair or resolve its supervisor base for prepare_fleet."""
import argparse
import hashlib
import json
import re
import subprocess
import sys
import time

SERVER_REPO = "ghcr.io/aq-platform/aq-server"
SUPERVISOR_REPO = "ghcr.io/aq-platform/aq-supervisor-host"
WORKFLOW_IDENTITY = "https://github.com/aq-platform/aq-server/.github/workflows/server-image.yml@refs/heads/main"
OIDC_ISSUER = "https://token.actions.githubusercontent.com"
REVISION = "org.opencontainers.image.revision"
FEATURES = "io.agent-q.supervisor-features"
STATE_FORMAT = "io.agent-q.state-format"
SERVER_IMAGE = "io.agent-q.server-image"
OCI_INDEX = "application/vnd.oci.image.index.v1+json"
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
DIGEST = r"sha256:[0-9a-f]{64}"
# A registry can briefly answer "not found" for a tag it has just accepted.
PROPAGATION_TRIES = 6
PROPAGATION_DELAYS = (2, 4, 8, 15, 15)
NOT_FOUND = re.compile(r"not found|manifest unknown", re.IGNORECASE)


def run(*args, input=None):
    # stderr is captured so callers can classify failures, then passed through to ours.
    result = subprocess.run(args, input=input, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if result.stderr:
        sys.stderr.write(result.stderr.decode(errors="replace"))
        sys.stderr.flush()
    if result.returncode:
        raise subprocess.CalledProcessError(result.returncode, args, result.stdout, result.stderr)
    return result.stdout


def pinned(repo, digest):
    if not re.fullmatch(DIGEST, digest):
        raise ValueError(f"{repo}: invalid image digest {digest!r}")
    return f"{repo}@{digest}"


def verify_image(image, commit, features, state_format=None):
    run("docker", "pull", "--quiet", image)
    info, = json.loads(run("docker", "image", "inspect", image))
    if image not in (info.get("RepoDigests") or []):
        raise ValueError(f"{image}: pulled image does not have the requested registry digest")
    labels = info["Config"].get("Labels") or {}
    expected = {REVISION: commit, FEATURES: features}
    if state_format is not None:
        expected[STATE_FORMAT] = state_format
    for key, value in expected.items():
        if labels.get(key) != value:
            raise ValueError(f"{image}: expected {key}={value!r}, got {labels.get(key)!r}")


def manifest(ref, propagation=False):
    """Read a manifest; with propagation, retry only not-found failures of a just-pushed tag."""
    for attempt in range(PROPAGATION_TRIES if propagation else 1):
        try:
            return run("docker", "buildx", "imagetools", "inspect", "--raw", ref)
        except subprocess.CalledProcessError as error:
            stderr = error.stderr or b""
            if isinstance(stderr, bytes):
                stderr = stderr.decode(errors="replace")
            if not propagation or not NOT_FOUND.search(stderr):
                raise
            if attempt == PROPAGATION_TRIES - 1:
                raise ValueError(f"{ref}: still not found after {PROPAGATION_TRIES} tries ({stderr.strip()})") from error
            time.sleep(PROPAGATION_DELAYS[attempt])


def sha256(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def read_receipt(commit, server, propagation=False):
    tag = f"{SUPERVISOR_REPO}:sha-{commit}"
    raw = manifest(tag, propagation)
    try:
        receipt = json.loads(raw)
        child, = receipt["manifests"]
        platform = child["platform"]
        server_in_receipt = receipt["annotations"][SERVER_IMAGE]
        digest = child["digest"]
        if (receipt["schemaVersion"] != 2 or receipt["mediaType"] != OCI_INDEX
                or child["mediaType"] != OCI_MANIFEST
                or (platform["os"], platform["architecture"]) != ("linux", "amd64")):
            raise ValueError("expected one linux/amd64 OCI image")
        supervisor = pinned(SUPERVISOR_REPO, digest)
    except (KeyError, TypeError, ValueError) as error:
        raise ValueError(f"{tag}: invalid supervisor image receipt ({error})") from error
    if server_in_receipt != server:
        raise ValueError(f"{tag}: receipt names server {server_in_receipt!r}, expected {server}")
    return supervisor, pinned(SUPERVISOR_REPO, sha256(raw))


def verify_receipt(receipt, commit):
    run("cosign", "verify", "--certificate-identity", WORKFLOW_IDENTITY,
        "--certificate-oidc-issuer", OIDC_ISSUER, "--certificate-github-workflow-trigger", "push",
        "--certificate-github-workflow-ref", "refs/heads/main",
        "--certificate-github-workflow-sha", commit, receipt)


def resolve(commit, features, server):
    if not re.fullmatch(re.escape(SERVER_REPO) + "@" + DIGEST, server):
        raise ValueError(f"expected a digest-pinned server image from {SERVER_REPO}")
    start = time.monotonic()
    supervisor, receipt = read_receipt(commit, server)
    verify_receipt(receipt, commit)
    verify_image(server, commit, features)
    verify_image(supervisor, commit, features)
    print(f"Verified AQ image pair via {receipt} in {time.monotonic() - start:.1f}s",
          file=sys.stderr)
    print(supervisor)


def publish(commit, features, server_digest, supervisor_digest, state_format):
    server = pinned(SERVER_REPO, server_digest)
    supervisor = pinned(SUPERVISOR_REPO, supervisor_digest)
    if not re.fullmatch(r"[0-9]+", state_format):
        raise ValueError("expected the server's state format from the migration catalog")
    verify_image(server, commit, features, state_format)
    verify_image(supervisor, commit, features)

    # Exercise the exact published binaries with no host config or network.
    if "provider_records" in features.split(","):
        help_text = run("docker", "run", "--rm", "--network", "none", "--entrypoint",
                        "/usr/local/bin/aq-server", server, "import-provider-config", "--help")
        if b"Usage: aq-server import-provider-config" not in help_text:
            raise ValueError(f"{server}: provider config importer help failed")
    ping = b'{"jsonrpc":"2.0","id":1,"method":"ping"}\n'
    response = run("docker", "run", "--rm", "-i", "--network", "none", supervisor, "mcp", input=ping)
    if json.loads(response) != {"jsonrpc": "2.0", "id": 1, "result": {}}:
        raise ValueError(f"{supervisor}: supervisor MCP ping failed")
    run("docker", "run", "--rm", "--network", "none", "--entrypoint",
        "/usr/local/libexec/aq-playbooks", supervisor, "--help")

    server_tag = f"{SERVER_REPO}:sha-{commit}"
    run("docker", "buildx", "imagetools", "create", "--prefer-index=false", "-t", server_tag, server)
    if sha256(manifest(server_tag, propagation=True)) != server_digest:
        raise ValueError(f"{server_tag}: tag does not resolve to the verified server digest")
    # The index annotates the matching server digest and has the base as its only child.
    run("docker", "buildx", "imagetools", "create", "--annotation", f"index:{SERVER_IMAGE}={server}",
        "-t", f"{SUPERVISOR_REPO}:sha-{commit}", supervisor)
    published_supervisor, receipt = read_receipt(commit, server, propagation=True)
    if published_supervisor != supervisor:
        raise ValueError(f"{receipt}: receipt does not name the verified supervisor digest")
    run("cosign", "sign", "--yes", receipt)
    verify_receipt(receipt, commit)
    print(f"### AQ image pair for {commit}\n\n"
          f"- Server `{server}` (state format {state_format})\n"
          f"- Supervisor base `{supervisor}` (controller and playbooks CLI checked)\n"
          f"- Signed pairing receipt `{receipt}`\n"
          f"- Cargo features `{features}`")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    publisher = commands.add_parser("publish", help="used by the protected main workflow")
    resolver = commands.add_parser("supervisor-base", help="used by the AQ release adapter")
    for command in (publisher, resolver):
        command.add_argument("--commit", required=True)
        command.add_argument("--features", required=True)
    publisher.add_argument("--server-digest", required=True)
    publisher.add_argument("--supervisor-digest", required=True)
    publisher.add_argument("--state-format", required=True)
    resolver.add_argument("--server-image", required=True)
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.commit):
        parser.error("--commit must be a full lowercase Git SHA")
    try:
        if args.command == "publish":
            publish(args.commit, args.features, args.server_digest, args.supervisor_digest, args.state_format)
        else:
            resolve(args.commit, args.features, args.server_image)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"AQ image verification failed: {error}\n")


if __name__ == "__main__":
    main()
