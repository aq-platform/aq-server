import contextlib
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import shutil
import tarfile
import tempfile
import unittest
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1]
FIXTURES = Path(__file__).resolve().parent / "fixtures"
SPEC = importlib.util.spec_from_file_location("monitor", SCRIPTS / "schedule-harness-releases.py")
monitor = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(monitor)
REVISION = "3f06b424743bb89838a676092e48511c69634862"


class FakeTickets:
    def __init__(self):
        self.issues = []

    def markers(self):
        return "\n".join(body for title, body in self.issues)

    def create(self, title, body):
        self.issues.append((title, body))
        return {"html_url": f"https://github.com/aq-platform/aq-worker/issues/{len(self.issues)}"}


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.worker = Path(self.scratch.name)
        (self.worker / "scripts").mkdir()
        shutil.copyfile(FIXTURES / "harness-release-check.py",
                        self.worker / "scripts/harness-release-check.py")
        self.catalog_path = self.worker / "crates/aq-harness-catalog/harness-catalog.json"
        self.catalog_path.parent.mkdir(parents=True)
        self.report = self.worker / "report.json"
        listings = json.loads((FIXTURES / "harness-releases.json").read_text())
        self.harnesses = []
        self.expected = {}
        for name in ("codex", "claude", "opencode"):
            member = f"package/bin/{name}"
            archive = self.worker / f"{name}.tgz"
            binary = f"recorded test executable: {name}\n".encode()
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo(member)
                info.size = len(binary)
                tar.addfile(info, io.BytesIO(binary))
            self.expected[name] = dict(
                url=archive.as_uri(), member=member,
                archive_sha256=hashlib.sha256(archive.read_bytes()).hexdigest(),
                binary_sha256=hashlib.sha256(binary).hexdigest(),
                installed_size_bytes=len(binary),
            )
            listing = listings[name]
            feed = {"kind": "npm"}
            if name == "codex":
                feed = dict(kind="github", tag_prefix="rust-v", asset="codex-x86_64-unknown-linux-musl.tar.gz")
                # The snapshot includes a newer alpha; also reject numeric drafts
                # and releases without the platform asset, and sort numerically.
                listing += [dict(tag_name="rust-v0.99.9", assets=listing[0]["assets"]),
                            dict(tag_name="rust-v99.0.0", draft=True, assets=listing[0]["assets"]),
                            dict(tag_name="rust-v98.0.0", assets=[])]
                for release in listing:
                    for asset in release.get("assets", []):
                        asset["browser_download_url"] = archive.as_uri()
            else:
                version = listing["dist-tags"]["latest"]
                listing["versions"][version]["dist"]["tarball"] = archive.as_uri()
                listing["dist-tags"]["next"] = "99.0.0-beta.1"
                listing["versions"]["99.0.0-beta.1"] = {"dist": {"tarball": "file:///must-not-download"}}
            source = self.worker / f"{name}-listing.json"
            source.write_text(json.dumps(listing))
            feed["url"] = source.as_uri()
            self.harnesses.append(dict(name=name, cli_version="0.0.1", bundle={"member": member}, release_feed=feed))
        self.harnesses.append(dict(name="antigravity", cli_version="1.5.25", bundle={"member": "antigravity"}))
        self.save_catalog()
        self.tickets = FakeTickets()

    def save_catalog(self):
        self.catalog_path.write_text(json.dumps({"harnesses": self.harnesses}))

    def run_check(self):
        with contextlib.redirect_stdout(io.StringIO()):
            result = monitor.check(self.worker, REVISION, self.tickets, self.report)
        return result, json.loads(self.report.read_text())["feeds"]

    def test_recorded_stable_selection_complete_pins_and_repeat_deduplication(self):
        before = self.catalog_path.read_bytes()
        actual_run = monitor.subprocess.run
        with patch.object(monitor.subprocess, "run", wraps=actual_run) as invoked:
            result, feeds = self.run_check()
        self.assertEqual(result, 0)
        self.assertEqual(len(invoked.call_args_list), 4)
        for call in invoked.call_args_list:
            self.assertNotIn("--write", call.args[0])
            self.assertIn("--catalog", call.args[0])
        self.assertEqual([feed.get("latest") for feed in feeds], ["0.177.3", "2.1.346", "1.19.6", None])
        self.assertEqual(feeds[-1]["status"], "unavailable")
        self.assertEqual(len(self.tickets.issues), 3)
        for (title, body), harness in zip(self.tickets.issues, self.harnesses):
            pins = json.loads(body.split("```json\n")[1].split("\n```")[0])
            self.assertEqual(pins["bundle"], self.expected[harness["name"]])
            self.assertIn("0.0.1", title)
            for required in (harness["release_feed"]["url"], REVISION,
                             "docs/operations/harness-cli-update.md", "runtime_bundle", "native_cli",
                             "provider_records", "harness_bundles", "test_harness_tools.py",
                             "test_package_sandbox.py", "companion helper", "aq-server", "operator rollout"):
                self.assertIn(required, body)
        result, feeds = self.run_check()
        self.assertEqual(result, 0)
        self.assertEqual([feed["status"] for feed in feeds[:3]], ["ticket_exists"] * 3)
        self.assertEqual(len(self.tickets.issues), 3)
        self.assertEqual(self.catalog_path.read_bytes(), before)

    def test_feed_failure_does_not_hide_other_feeds(self):
        self.harnesses[0]["release_feed"]["url"] = "file:///missing-recorded-feed"
        self.save_catalog()
        result, feeds = self.run_check()
        self.assertEqual(result, 1)
        self.assertEqual([feed["status"] for feed in feeds], ["failed", "ticket_created", "ticket_created", "unavailable"])
        self.assertIn("checker_stderr", feeds[0])

    def test_current_version_does_not_create_ticket(self):
        self.harnesses[0]["cli_version"] = "0.177.3"
        self.save_catalog()
        result, feeds = self.run_check()
        self.assertEqual(result, 0)
        self.assertEqual(feeds[0]["status"], "current")
        self.assertEqual(len(self.tickets.issues), 2)

    def test_npm_prerelease_latest_is_failed_not_current(self):
        source = self.worker / "claude-listing.json"
        listing = json.loads(source.read_text())
        listing["dist-tags"]["latest"] = "99.0.0-beta.1"
        source.write_text(json.dumps(listing))
        result, feeds = self.run_check()
        self.assertEqual(result, 1)
        self.assertEqual(feeds[1]["status"], "failed")
        self.assertEqual(len(self.tickets.issues), 2)

    def test_archive_failure_does_not_file_incomplete_pins(self):
        (self.worker / "codex.tgz").write_bytes(b"invalid archive")
        result, feeds = self.run_check()
        self.assertEqual(result, 1)
        self.assertEqual(feeds[0]["status"], "failed")
        self.assertEqual(len(self.tickets.issues), 2)

    def test_issue_failure_is_failed_not_current(self):
        with patch.object(self.tickets, "create", side_effect=OSError("issues unavailable")):
            result, feeds = self.run_check()
        self.assertEqual(result, 1)
        self.assertEqual([feed["status"] for feed in feeds[:3]], ["failed"] * 3)

    def test_closed_tickets_and_pagination_are_included(self):
        tickets = monitor.Tickets("".join(["test", "-value"]))
        first = [{"body": f"issue {number}", "state": "closed"} for number in range(100)]
        second = [{"body": "<!-- harness-cli-bump:codex:0.177.3 -->", "state": "closed"}]
        with patch.object(tickets, "request", side_effect=[first, second]) as request:
            self.assertIn("harness-cli-bump:codex:0.177.3", tickets.markers())
        self.assertEqual([call.args[0] for call in request.call_args_list],
                         ["issues?state=all&per_page=100&page=1", "issues?state=all&per_page=100&page=2"])

    def test_schedule_pins_worker_and_publishes_status(self):
        workflow = (SCRIPTS.parent / ".github/workflows/harness-releases.yml").read_text()
        self.assertIn("cron: '17 8 * * *'", workflow)
        self.assertIn(f"ref: {REVISION}", workflow)
        self.assertIn("schedule-harness-releases.py --worker worker", workflow)
        self.assertIn("if: always()", workflow)
        self.assertIn("cancel-in-progress: false", workflow)


if __name__ == "__main__":
    unittest.main()
