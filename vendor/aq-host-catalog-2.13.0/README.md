# AQ host catalog 2.13.0

The delivery lineage of catalog 2.9.0, so that a delivery playbook can treat an
agent's "blocked" as an answer: hold the result once with its reason, look at
it again when its facts change, and send it back only when the task has input
its agent did not have.

It supersedes the AQ server's delivery catalog 2.10.0 (`branch.renumber_migrations`,
vendored in aq-server only: this repository's 2.10.0 is the scope catalog, a
different lineage) and its `work.read` 2.12.0 (the milestone fact). Catalogs
2.11.0 (research loops) and 2.12.0 are taken in aq-server, so this one is
2.13.0.

## Added

- `branch.renumber_migrations` 1.0.0, byte-identical to the server's 2.10.0
  (fingerprint pinned by `catalog_v2_13_contract`).

## Changed

- `work.read` 2.13.0: `facts` adds, always present:
  - `milestone_handin_complete` (boolean), the server's 2.12.0 fact;
  - `stated_outcome`: `blocked`, `done` or `none`, the agent's last
    `Outcome:` line in its conclusion (`none` without one);
  - `agent_turns`: integer -1..1000000, the turns the agent took, -1 when the
    worker did not count them;
  - `input_revision` and `attempt_input_revision`: strings of at most 128
    bytes, a digest of the task's input (title, description, acceptance
    criteria, dependencies and their states, workspace grants, owner and
    supervisor comments, answered owner questions) now and when the result's
    attempt was offered (`""` when not recorded);
  - `pending_question` (boolean): an owner question of the task waits for its
    answer.
- `work.return` 2.13.0: reason `new_input` added.
- `work.hold` 2.13.0: `reason` is any code of at most 64 bytes.

A 2.13.0 answer or input does not fit 2.9.0, so an artifact sealed earlier keeps
its own contracts; capabilities are unchanged. Every other contract of 2.9.0,
and every event, is byte-identical.

## Files

`registry.json`, `manifest.json`, `fixtures.json` and `notes.json` follow the
shape of catalog 2.9.0's. `crates/aq-playbooks-cli/tests/catalog_v2_13_contract.rs`
generates and pins them (`cargo test -p aq-playbooks-cli --test
catalog_v2_13_contract -- --ignored write_catalog_v2_13` rewrites them).
