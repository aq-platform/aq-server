#!/usr/bin/env python3
"""Run the pinned worker checker, then ensure one GitHub bump ticket per release."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import urllib.request

WORKER_REPOSITORY = "aq-platform/aq-worker"


class Tickets:
    def __init__(self, token):
        self.token = token

    def request(self, path, body=None):
        request = urllib.request.Request(
            f"https://api.github.com/repos/{WORKER_REPOSITORY}/{path}",
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Authorization": f"Bearer {self.token}",
                     "Accept": "application/vnd.github+json",
                     "Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request) as response:
            return json.load(response)

    def markers(self):
        # Include closed issues and every page: completing a bump does not permit
        # a second task while the scheduled checkout still has the old pin.
        bodies = []
        page = 1
        while True:
            issues = self.request(f"issues?state=all&per_page=100&page={page}")
            bodies.extend(issue.get("body") or "" for issue in issues
                          if "pull_request" not in issue)
            if len(issues) < 100:
                return "\n".join(bodies)
            page += 1

    def create(self, title, body):
        return self.request("issues", {"title": title, "body": body})


def ticket(harness, update, revision):
    name = harness["name"]
    version = update["cli_version"]
    root = f"https://github.com/{WORKER_REPOSITORY}"
    runbook = f"{root}/blob/{revision}/docs/operations/harness-cli-update.md"
    marker = f"<!-- harness-cli-bump:{name}:{version} -->"
    pins = dict(update, bundle=dict(update["bundle"], member=harness["bundle"]["member"]))
    body = f"""{marker}
Harness: `{name}`; pinned `{harness['cli_version']}` → stable `{version}`.
Release source: {harness['release_feed']['url']}
Release archive: {pins['bundle']['url']}
Worker revision: {root}/commit/{revision}
Runbook: {runbook}

Paste these checker-computed fields into the existing harness catalog entry,
preserving platform, version-free IDs and other catalog metadata:

```json
{json.dumps(pins, indent=2)}
```

Required acceptance checks (retain evidence in the bump task):
- Follow the linked `docs/operations/harness-cli-update.md` in full.
- Run `cargo test -p aq-harness-catalog --locked --lib`.
- Run `cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli`
  and repeat with `--features provider_records`.
- Run `cargo test -p aq-node-service --locked --features provider_records --lib harness_bundles`
  and `cargo test -p aq-protocol --locked --lib`.
- Run `python3 -B -m unittest discover -s scripts/tests -p test_harness_tools.py -v`
  and `python3 -B -m unittest discover -s scripts/tests -p test_package_sandbox.py -v`.
- Verify CLI `--version`/`--help`, mapper flags, sandbox packaging and matching
  companion helper hashes/sizes; regenerate recipe digests/publications as required.
- Vendor the matching harness catalog and sandbox admission into aq-server;
  refresh Definitions and run server catalog/routing checks.
- Require operator rollout of matching server/worker and immutable sandbox/helper
  bundles, fresh worker-launched session verification and retained rollback assets.

This ticket authorizes review of a proposed bump. Monitoring does not edit pins
or deploy. Keep build output under `/tmp`.
"""
    return marker, f"Bump {name} CLI {harness['cli_version']} to {version}", body


def check(worker, revision, tickets, report):
    catalog_path = worker / "crates/aq-harness-catalog/harness-catalog.json"
    catalog = json.loads(catalog_path.read_text())
    known = tickets.markers()
    failed = False
    records = []
    for harness in catalog["harnesses"]:
        name = harness["name"]
        record = {"harness": name, "pinned": harness["cli_version"]}
        try:
            # Separate invocations keep a broken feed from hiding other results.
            # Only this temporary projection is passed to the upstream CLI.
            with tempfile.TemporaryDirectory(prefix="harness-release-") as scratch:
                projection = Path(scratch) / "catalog.json"
                projection.write_text(json.dumps(dict(catalog, harnesses=[harness])))
                result = subprocess.run(
                    [sys.executable, "-B", str(worker / "scripts/harness-release-check.py"),
                     "--catalog", str(projection)],
                    capture_output=True, text=True, check=True,
                )
            print(result.stdout, end="", flush=True)
            if not harness.get("release_feed"):
                record.update(status="unavailable", reason="No qualified public stable feed")
            else:
                prefix, _, payload = result.stdout.partition("\n")
                latest = prefix.split(" latest=", 1)[1]
                record["latest"] = latest
                if latest == harness["cli_version"]:
                    record["status"] = "current"
                else:
                    update = json.loads(payload)
                    if update["cli_version"] != latest:
                        raise ValueError("checker version disagrees with pins")
                    for field in ("url", "archive_sha256", "binary_sha256", "installed_size_bytes"):
                        if field not in update["bundle"]:
                            raise ValueError(f"checker omitted {field}")
                    marker, title, body = ticket(harness, update, revision)
                    if marker in known:
                        record["status"] = "ticket_exists"
                    else:
                        created = tickets.create(title, body)
                        record.update(status="ticket_created", ticket=created["html_url"])
                        known += "\n" + marker
        except (ValueError, KeyError, IndexError, OSError, subprocess.CalledProcessError) as error:
            failed = True
            record.update(status="failed", reason=str(error))
            if isinstance(error, subprocess.CalledProcessError):
                record["checker_stderr"] = error.stderr
        records.append(record)
        print(json.dumps(record), flush=True)
    report.write_text(json.dumps({"worker_revision": revision, "feeds": records}, indent=2) + "\n")
    return 1 if failed else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", required=True, type=Path)
    parser.add_argument("--report", required=True, type=Path)
    args = parser.parse_args()
    revision = subprocess.check_output(
        ["git", "-C", str(args.worker), "rev-parse", "HEAD"], text=True).strip()
    return check(args.worker.resolve(), revision, Tickets(os.environ["GH_TOKEN"]), args.report)


if __name__ == "__main__":
    sys.exit(main())
