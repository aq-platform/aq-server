# AQ host catalog 2.10.0

The delivery lineage of catalog 2.9.0, so that a delivery playbook can have the
host renumber a result's migrations instead of returning the task when another
pull request took the same migration number on the default branch first (task
e8fd200b).

## Added

- `branch.renumber_migrations` 1.0.0, asynchronous like `branch.publish`, input
  `{task}`, capability `branch.renumber_migrations`. The host merges the
  default branch into the task's forge branch `aq/<task-id>`, runs the default
  branch's `scripts/renumber-migrations.py` (after `--check`) and
  `scripts/migration_catalog.py`, commits and pushes under the branch's lease.
  It completes on `aq.delivery.completed` with an outcome that event already
  carries: `published {head}` (renumbered and pushed), `passed {}` (nothing to
  renumber, nothing pushed), `conflict {}` (a content conflict with the default
  branch), `not_mergeable {}` (no tool on the default branch, or it failed) or
  `refused {reason}` (`head_changed`, `no_branch`, `not_published`,
  `unknown_task`, `unreachable`). The host records a renumbering as the
  result's branch refresh, so `pull_request.await_checks` and
  `pull_request.merge` with the result's head accept the renumbered head.

Every contract of 2.9.0, and every event, is byte-identical.

## Files

`registry.json`, `manifest.json`, `fixtures.json` and `notes.json` follow the
shape of catalog 2.9.0's (the compatibility section lists the added command
instead of a changed one). The pin beside this directory records their
digests.
