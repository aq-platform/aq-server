#!/usr/bin/env python3
"""Exercise publishing and host preparation using the registry and Docker command boundary."""
from contextlib import redirect_stderr, redirect_stdout
import importlib.util
from io import StringIO
import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("release_images", Path(__file__).with_name("release-images.py"))
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)

COMMIT = "a" * 40
PRE_CUTOVER_FEATURES = "project_environments,supervisor_full_access"
FEATURES = PRE_CUTOVER_FEATURES + ",provider_records"
STATE_FORMAT = "235"
SERVER_MANIFEST = b'{"schemaVersion":2}'
SERVER_DIGEST = release.sha256(SERVER_MANIFEST)
SUPERVISOR_DIGEST = "sha256:" + "b" * 64
SERVER = f"{release.SERVER_REPO}@{SERVER_DIGEST}"
SUPERVISOR = f"{release.SUPERVISOR_REPO}@{SUPERVISOR_DIGEST}"
SERVER_TAG = f"{release.SERVER_REPO}:sha-{COMMIT}"
RECEIPT_TAG = f"{release.SUPERVISOR_REPO}:sha-{COMMIT}"


class ImagePairTests(unittest.TestCase):
    def setUp(self):
        self.images = {
            image: {
                "RepoDigests": [image],
                "Config": {"Labels": {release.REVISION: COMMIT, release.FEATURES: FEATURES}},
            }
            for image in (SERVER, SUPERVISOR)
        }
        self.images[SERVER]["Config"]["Labels"][release.STATE_FORMAT] = STATE_FORMAT
        self.receipt = {
            "schemaVersion": 2,
            "mediaType": release.OCI_INDEX,
            "annotations": {release.SERVER_IMAGE: SERVER},
            "manifests": [{
                "mediaType": release.OCI_MANIFEST,
                "digest": SUPERVISOR_DIGEST,
                "platform": {"os": "linux", "architecture": "amd64"},
            }],
        }
        self.server_manifest = SERVER_MANIFEST
        self.receipt_available = True
        self.not_found = {}
        self.sleeps = []
        self.signature_valid = True
        self.import_help = b"Usage: aq-server import-provider-config --vault <VAULT>"
        self.ping_response = b'{"jsonrpc":"2.0","id":1,"result":{}}\n'
        self.pulled = []
        self.commands = []
        self.stdout, self.stderr = StringIO(), StringIO()
        self.enterContext(redirect_stdout(self.stdout))
        self.enterContext(redirect_stderr(self.stderr))
        self.enterContext(patch.object(release, "run", self.run_command))
        self.enterContext(patch.object(release.time, "sleep", self.sleeps.append))

    @property
    def receipt_ref(self):
        return f"{release.SUPERVISOR_REPO}@{release.sha256(json.dumps(self.receipt).encode())}"

    def run_command(self, *command, input=None):
        tool, *args = command
        args = tuple(args)
        if tool == "cosign":
            self.commands.append(command)
            if args[0] == "sign":
                self.assertEqual(args, ("sign", "--yes", self.receipt_ref))
            else:
                self.assertEqual(args, (
                    "verify", "--certificate-identity",
                    "https://github.com/aq-platform/aq-server/.github/workflows/server-image.yml@refs/heads/main",
                    "--certificate-oidc-issuer", "https://token.actions.githubusercontent.com",
                    "--certificate-github-workflow-trigger", "push", "--certificate-github-workflow-ref",
                    "refs/heads/main", "--certificate-github-workflow-sha", COMMIT, self.receipt_ref,
                ))
                if not self.signature_valid:
                    raise subprocess.CalledProcessError(1, command)
            return
        self.assertEqual(tool, "docker")
        return self.docker(*args, input=input)

    def docker(self, *args, input=None):
        self.commands.append(args)
        match args:
            case ("buildx", "imagetools", "inspect", "--raw", tag) if self.not_found.get(tag, 0):
                failure = self.not_found[tag]
                if failure is not True:
                    self.not_found[tag] -= 1
                raise subprocess.CalledProcessError(1, args, b"", f"ERROR: {tag}: not found\n".encode())
            case ("buildx", "imagetools", "inspect", "--raw", tag) if tag == RECEIPT_TAG:
                if not self.receipt_available:
                    raise subprocess.CalledProcessError(1, args)
                return json.dumps(self.receipt).encode()
            case ("buildx", "imagetools", "inspect", "--raw", tag) if tag == SERVER_TAG:
                return self.server_manifest
            case ("pull", "--quiet", image):
                self.assertIn(image, self.images)
                self.pulled.append(image)
            case ("image", "inspect", image):
                self.assertIn(image, self.pulled)
                return json.dumps([self.images[image]]).encode()
            case ("run", "--rm", "--network", "none", "--entrypoint", "/usr/local/bin/aq-server",
                  image, "import-provider-config", "--help"):
                self.assertEqual(image, SERVER)
                return self.import_help
            case ("run", "--rm", "-i", "--network", "none", image, "mcp"):
                self.assertEqual(image, SUPERVISOR)
                self.assertEqual(json.loads(input)["method"], "ping")
                return self.ping_response
            case ("run", "--rm", "--network", "none", "--entrypoint", "/usr/local/libexec/aq-playbooks", image, "--help"):
                self.assertEqual(image, SUPERVISOR)
            case ("buildx", "imagetools", "create", *_):
                pass
            case _:
                self.fail(f"unexpected Docker command {args}")

    def resolve(self, server=SERVER):
        release.resolve(COMMIT, FEATURES, server)

    def publish(self, supervisor_digest=SUPERVISOR_DIGEST):
        release.publish(COMMIT, FEATURES, SERVER_DIGEST, supervisor_digest, STATE_FORMAT)

    def published(self):
        return [command for command in self.commands if command[:3] == ("buildx", "imagetools", "create")]

    def test_publish_both_verified_digests_and_record_pair(self):
        self.publish()
        self.assertEqual(self.pulled, [SERVER, SUPERVISOR])
        self.assertEqual(self.published(), [
            ("buildx", "imagetools", "create", "--prefer-index=false", "-t", SERVER_TAG, SERVER),
            ("buildx", "imagetools", "create", "--annotation", f"index:{release.SERVER_IMAGE}={SERVER}",
             "-t", RECEIPT_TAG, SUPERVISOR),
        ])
        checks = [command for command in self.commands if command[0] == "run"]
        self.assertEqual(len(checks), 3)
        self.assertLess(self.commands.index(checks[-1]), self.commands.index(self.published()[0]))
        self.assertEqual([command[:2] for command in self.commands[-2:]], [
            ("cosign", "sign"), ("cosign", "verify"),
        ])
        for value in (COMMIT, FEATURES, SERVER, SUPERVISOR, self.receipt_ref):
            self.assertIn(value, self.stdout.getvalue())

    def test_resolve_only_returns_the_verified_base_by_digest(self):
        self.resolve()
        self.assertEqual(self.stdout.getvalue(), SUPERVISOR + "\n")
        self.assertEqual(self.pulled, [SERVER, SUPERVISOR])
        self.assertFalse(any(command[0] == "run" for command in self.commands))
        self.assertEqual(self.published(), [])

    def test_scoped_playbooks_requires_both_image_labels_and_the_host_to_agree(self):
        scoped = FEATURES + ",scoped_playbooks"
        for image in (SERVER, SUPERVISOR):
            self.images[image]["Config"]["Labels"][release.FEATURES] = scoped
        release.resolve(COMMIT, scoped, SERVER)
        self.assertEqual(self.stdout.getvalue(), SUPERVISOR + "\n")
        with self.assertRaises(ValueError):
            self.resolve()
        for image in (SERVER, SUPERVISOR):
            with self.subTest(image=image):
                labels = self.images[image]["Config"]["Labels"]
                labels[release.FEATURES] = FEATURES
                with self.assertRaises(ValueError):
                    release.resolve(COMMIT, scoped, SERVER)
                labels[release.FEATURES] = scoped

    def test_unverified_signature_stops_preparation_before_any_pull(self):
        self.signature_valid = False
        with self.assertRaises(subprocess.CalledProcessError):
            self.resolve()
        self.assertEqual(self.pulled, [])
        self.assertEqual(self.stdout.getvalue(), "")

    def test_missing_receipt_stops_preparation(self):
        self.receipt_available = False
        with self.assertRaises(subprocess.CalledProcessError):
            self.resolve()
        self.assertEqual(self.pulled, [])
        self.assertEqual(self.stdout.getvalue(), "")

    def test_rejects_unpinned_or_other_repository_server(self):
        for server in (SERVER_TAG, f"example/server@{SERVER_DIGEST}"):
            with self.subTest(server=server), self.assertRaisesRegex(ValueError, "digest-pinned server"):
                self.resolve(server)
        self.assertEqual(self.commands, [])

    def test_receipt_must_name_the_server_digest(self):
        other_server = f"{release.SERVER_REPO}@sha256:" + "c" * 64
        with self.assertRaisesRegex(ValueError, "receipt names server"):
            self.resolve(other_server)
        self.assertEqual(self.pulled, [])

    def test_receipt_rejects_malformed_supervisor_digest(self):
        self.receipt["manifests"][0]["digest"] = "sha256:invalid"
        with self.assertRaisesRegex(ValueError, "invalid image digest"):
            self.resolve()
        self.assertEqual(self.pulled, [])

    def test_receipt_rejects_wrong_platform_or_multiple_children(self):
        child = self.receipt["manifests"][0]
        child["platform"]["architecture"] = "arm64"
        with self.assertRaisesRegex(ValueError, "expected one linux/amd64 OCI image"):
            self.resolve()
        self.receipt["manifests"].append(child)
        with self.assertRaisesRegex(ValueError, "invalid supervisor image receipt"):
            self.resolve()
        self.assertEqual(self.pulled, [])

    def test_wrong_revision_or_feature_set_blocks_publish_and_prepare(self):
        for image in (SERVER, SUPERVISOR):
            labels = self.images[image]["Config"]["Labels"]
            for label, value in [(release.REVISION, "2" * 40), (release.FEATURES, PRE_CUTOVER_FEATURES)]:
                original = labels[label]
                labels[label] = value
                with self.subTest(image=image, label=label):
                    for entry_point in (self.publish, self.resolve):
                        with self.assertRaisesRegex(ValueError, f"expected {label}"):
                            entry_point()
                labels[label] = original
        self.assertEqual(self.published(), [])
        self.assertEqual(self.stdout.getvalue(), "")

    def test_pulled_image_must_have_the_expected_digest(self):
        self.images[SUPERVISOR]["RepoDigests"] = [f"{release.SUPERVISOR_REPO}@{SERVER_DIGEST}"]
        for entry_point in (self.publish, self.resolve):
            with self.assertRaisesRegex(ValueError, "requested registry digest"):
                entry_point()
        self.assertEqual(self.published(), [])
        self.assertEqual(self.stdout.getvalue(), "")

    def test_publish_refuses_invalid_build_digest_or_failed_binary_check(self):
        with self.assertRaisesRegex(ValueError, "invalid image digest"):
            self.publish("latest")
        self.assertEqual(self.commands, [])
        self.ping_response = b'{"jsonrpc":"2.0","id":1,"error":{}}'
        with self.assertRaisesRegex(ValueError, "MCP ping failed"):
            self.publish()
        self.assertEqual(self.published(), [])

    def test_publish_refuses_a_feature_on_label_without_the_importer(self):
        self.import_help = b"Usage: aq-server <COMMAND>"
        with self.assertRaisesRegex(ValueError, "provider config importer help failed"):
            self.publish()
        self.assertEqual(self.published(), [])

    def test_publish_rejects_server_tag_pointing_to_the_wrong_digest(self):
        self.server_manifest = b"{}"
        with self.assertRaisesRegex(ValueError, "tag does not resolve to the verified server digest"):
            self.publish()
        self.assertEqual(len(self.published()), 1)

    def test_publish_rejects_receipt_pointing_to_the_wrong_supervisor_digest(self):
        self.receipt["manifests"][0]["digest"] = "sha256:" + "d" * 64
        with self.assertRaisesRegex(ValueError, "receipt does not name the verified supervisor digest"):
            self.publish()
        self.assertEqual(self.stdout.getvalue(), "")

    def inspects(self, tag):
        return [c for c in self.commands if c[:4] == ("buildx", "imagetools", "inspect", "--raw") and c[4] == tag]

    def test_publish_retries_not_found_reads_until_the_tags_appear(self):
        self.not_found = {SERVER_TAG: 2, RECEIPT_TAG: 3}
        self.publish()
        self.assertEqual(len(self.inspects(SERVER_TAG)), 3)
        self.assertEqual(len(self.inspects(RECEIPT_TAG)), 4)
        self.assertEqual(len(self.sleeps), 5)
        self.assertIn(self.receipt_ref, self.stdout.getvalue())

    def test_publish_gives_up_naming_the_tag_when_not_found_persists(self):
        for tag in (SERVER_TAG, RECEIPT_TAG):
            with self.subTest(tag=tag):
                self.commands.clear()
                self.sleeps.clear()
                self.not_found = {tag: True}
                with self.assertRaisesRegex(ValueError, f"{tag}: still not found"):
                    self.publish()
                self.assertEqual(len(self.inspects(tag)), release.PROPAGATION_TRIES)
                self.assertEqual(len(self.sleeps), release.PROPAGATION_TRIES - 1)

    def test_publish_does_not_retry_other_read_errors(self):
        self.receipt_available = False
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish()
        self.assertEqual(len(self.inspects(RECEIPT_TAG)), 1)
        self.assertEqual(self.sleeps, [])

    def test_publish_does_not_retry_a_wrong_digest(self):
        self.server_manifest = b"{}"
        with self.assertRaisesRegex(ValueError, "tag does not resolve"):
            self.publish()
        self.assertEqual(len(self.inspects(SERVER_TAG)), 1)
        self.assertEqual(self.sleeps, [])

    def test_resolve_does_not_retry_not_found(self):
        self.not_found = {RECEIPT_TAG: True}
        with self.assertRaises(subprocess.CalledProcessError):
            self.resolve()
        self.assertEqual(len(self.inspects(RECEIPT_TAG)), 1)


if __name__ == "__main__":
    unittest.main()
