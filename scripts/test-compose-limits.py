#!/usr/bin/env python3
"""Static Compose resource-limit regressions that need no Docker.

scripts/test-compose-prod.py checks the same budget through `docker compose
config`, which CI's unit job does not have. This reads compose.yaml and
compose.workers.yaml directly (the service-level keys it needs are plain
`key: value` lines) and applies compose-workers-smoke's own host budget.
"""
import importlib.util
from pathlib import Path
import re
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
_spec = importlib.util.spec_from_file_location("workers_smoke", ROOT / "scripts/compose-workers-smoke.py")
workers = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(workers)

MIB = 2**20
# Task 6a1f0d3e (2026-12-19): a first `repo.retain_ref` of aq-server into an
# empty pool, through aq-git 71a9f7bd and Git 2.56.0, peaked at 260 MiB RSS for
# the aq-git process tree (git index-pack 246 MiB). It was OOM-bound under the
# former 256m ceiling (docs/operations/2026-12-19-aq-git-transport-label.md).
AQ_GIT_FIRST_SYNC_PEAK = 260 * MIB
# Room for a concurrent clone, the service itself and page cache.
AQ_GIT_HEADROOM = 1.5


def services(*files):
    """Service-level scalar keys of each service, later files overriding."""
    merged = {}
    for name in files:
        in_services, current = False, None
        for line in (ROOT / name).read_text().splitlines():
            if re.match(r"^\S", line):
                in_services, current = line.startswith("services:"), None
                continue
            if not in_services:
                continue
            if match := re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line):
                current = merged.setdefault(match[1], {})
            elif current is not None and (match := re.match(r"^    ([a-z_]+):\s*(\S.*?)\s*$", line)):
                current[match[1]] = match[2].strip("'\"")
    return merged


def memory(value):
    units = {"k": 2**10, "m": MIB, "g": 2**30}
    return int(value[:-1]) * units[value[-1].lower()] if value[-1].lower() in units else int(value)


def production_long_running(document):
    """The services compose-workers-smoke counts in the steady-state budget."""
    total = {"cpus": 0.0, "memory": 0}
    for name, service in document.items():
        if "profiles" in service:  # opt-in profiles are not in the default stack
            continue
        if service.get("restart") != "no" and name not in ("graph-db-init", "server-db-init"):
            total["cpus"] += float(service["cpus"])
            total["memory"] += memory(service["mem_limit"])
    return total


class ComposeLimits(unittest.TestCase):
    def setUp(self):
        self.document = services("compose.yaml", "compose.workers.yaml")

    def test_parser_reads_every_production_service_limit(self):
        for name in (*workers.STACK, "cloudflared", "aq-supervisor-host", "aq-worker-cloud"):
            service = self.document[name]
            for key in ("cpus", "mem_limit", "memswap_limit", "pids_limit", "restart"):
                self.assertIn(key, service, f"{name} {key}")

    def test_aq_git_ceiling_holds_a_first_aq_server_sync_with_headroom(self):
        service = self.document["aq-git"]
        limit = memory(service["mem_limit"])
        self.assertEqual(memory(service["memswap_limit"]), limit, "aq-git may swap beyond its limit")
        self.assertGreaterEqual(
            limit, AQ_GIT_HEADROOM * AQ_GIT_FIRST_SYNC_PEAK,
            f"aq-git mem_limit {limit // MIB} MiB is under the measured "
            f"{AQ_GIT_FIRST_SYNC_PEAK // MIB} MiB first-sync peak plus headroom")

    def test_production_budget_still_fits_the_host(self):
        total_cpus, total_memory = workers.validate_host_budget(
            production_long_running(self.document), workers.slice_properties(), workers.VPS)
        self.assertLessEqual(total_cpus, workers.VPS["cpus"])
        self.assertLessEqual(total_memory, workers.VPS["memory"] - workers.HOST_MEMORY_MIN)


if __name__ == "__main__":
    unittest.main()
