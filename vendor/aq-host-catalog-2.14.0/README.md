# AQ host catalog 2.14.0

Catalog 2.13.0 with what a playbook needs to handle failed checks itself: read
why they failed, rerun the failed jobs once, and stop before spending another CI
run.

## Added

- `pull_request.rerun_checks` 1.0.0, synchronous (no `accepted`, no
  completion): asks GitHub to rerun the failed workflow runs of the head the
  task's pull request has now, once per call, and answers at once:
  `requested`, `nothing_to_rerun` (nothing failed, the failed checks are not
  GitHub Actions runs, or they ran for a merge group) or `refused`
  (`no_pull_request`, `unknown_task`, `unreachable`). A later
  `pull_request.await_checks` waits for the new run. A merge group's checks
  cannot be rerun: merge again instead.

## Changed

- `work.read` 2.14.0: `facts` adds, always present:
  - `check_runs`: integer 0..1000000, how many check waits runs started by the
    task's agent made for the task. Compare it with the project's
    `max_check_runs` (0 means no limit);
  - `checks_log`: a string of at most 32768 bytes, the excerpt of the failed
    jobs' logs for the head `failed_checks_head` names (each failed check's
    name and page, then the failing tests, panics, compiler errors or error
    lines, else the failed step's last lines), or `""` when that head's checks
    did not fail or the forge gave no log.

Notes only, contracts unchanged: in a run started by a task agent
(`playbook.run.start` from a task), `branch.publish` and `pull_request.open`
may name only that task; `branch.publish` publishes the task branch's current
head and `pull_request.open` opens a draft pull request, which delivery marks
ready when it publishes a result. `pull_request.await_checks` then reads the
checks of that draft.

A 2.14.0 answer does not fit 2.13.0, so an artifact sealed earlier keeps its
own contracts; capabilities are unchanged. Every other contract of 2.13.0, and
every event, is byte-identical.

## Files

`registry.json`, `manifest.json`, `fixtures.json` and `notes.json` follow the
shape of catalog 2.13.0's. `crates/aq-playbooks-cli/tests/catalog_v2_14_contract.rs`
generates and pins them (`cargo test -p aq-playbooks-cli --test
catalog_v2_14_contract -- --ignored write_catalog_v2_14` rewrites them).
