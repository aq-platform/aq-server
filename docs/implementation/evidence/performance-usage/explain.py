#!/usr/bin/env python3
"""Measure the actual usage SQL against a disposable, seeded PostgreSQL database."""

import argparse
import os
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--query-dir", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--plan-mode", choices=["force_generic_plan", "force_custom_plan"], required=True)
    parser.add_argument("--statement-timeout-ms", type=int, default=3000)
    args = parser.parse_args()
    if args.statement_timeout_ms < 0:
        parser.error("statement timeout must be nonnegative (0 disables it)")
    args.output_dir.mkdir(parents=True, exist_ok=True)
    failed = False
    for name, limit in [("attempts", 2049), ("calls", 8193)]:
        query = (args.query_dir / f"usage_{name}.sql").read_text()
        # Match load(): one repeatable-read snapshot and the default seven-day
        # window, with no project or task filter. Timeout 0 is only for capturing
        # a full before plan that exceeds the production statement budget.
        sql = (
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;\n"
            f"SET LOCAL plan_cache_mode={args.plan_mode};\n"
            f"SET LOCAL statement_timeout={args.statement_timeout_ms};\n"
            "PREPARE report(uuid,uuid,bigint,bigint,bigint) AS " + query + "\n"
            "EXPLAIN (ANALYZE, BUFFERS, SETTINGS) EXECUTE "
            f"report(NULL,NULL,1395200000,2000000000,{limit});\nCOMMIT;\n"
        )
        result = subprocess.run(
            ["psql", "-X", "--dbname", os.environ["DATABASE_URL"], "-v", "ON_ERROR_STOP=1"],
            input=sql, text=True, capture_output=True,
        )
        path = args.output_dir / f"{name}.txt"
        output = result.stdout + result.stderr
        path.write_text("\n".join(line.rstrip() for line in output.splitlines()).rstrip() + "\n")
        print(f"{name}: psql exit {result.returncode}; {path}")
        failed |= result.returncode != 0
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
