# Remaining Code Health checkpoint recheck

Assigned head: `f5c15704702e44499334468f44f17827dca5c46d`.

The supplied checkpoint handoff is consistent with the checkout. Both
`d09d3d546` and `44c867548`, the Nov 23 scan `53bfa024`, and the later handoff
head `067852b01` are ancestors of the assigned head. Each was checked with
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor REV head`
(exit 0 for all four). The offline `base..head` diff is empty. Before editing,
all 75 listed paths matched the assigned head, with no additional local edits.
The original checkpoint's compilation, Clippy, formatting, budget and migration
results are supplied handoff evidence, not checks rerun in this attempt.

All 75 paths were compared byte for byte with `53bfa024` using `git show` from
the offline source. Exactly 22 were unchanged and 53 had later changes, matching
the handoff. Later work is preserved. No verification branch was created.

## Analyzer and dispositions

`command -v cs` and `command -v codescene` each returned exit 1. No CodeScene
configuration or local score report was found in the checkout. **Current scores
are unavailable for every path below.** Historical scores do not establish
current scores for changed files. Even unchanged bytes are not a new analyzer run.

The manually confirmed refactoring opportunity was the nested response-validation
branch in `aq-playbook-domain/src/plugin_effects.rs`. Invocation handling now
calls a separate response-validation function; refusal construction is shared.
No current score improvement is claimed. The other paths are retained pending
an applicable analyzer finding; this attempt does not claim all files reached 10
or that all historical findings are resolved. `playbooks/runtime.rs` is unchanged
from the scan that reported 10 and was skipped as requested.

`agent_access/human.rs` and `results_feedback/api.rs` were left untouched, so
this attempt introduces no edits requiring coordination with their concurrent work.

Paths below are relative to `crates/`. "Same" and "changed" describe the
assigned head against the Nov 23 scan, before this attempt's edit. Scores are
from the supplied original list, except runtime's newer recorded score of 10.

| Path | Historical score | Bytes vs scan | Disposition (current analyzer unavailable) |
| --- | ---: | --- | --- |
| `aq-playbook-domain/src/delivery_runs.rs` | 7.79 | Changed | Preserved later changes; historical score is stale |
| `aq-playbook-domain/src/plugin_effects.rs` | 9.53 | Same | Refactored nested response validation; score unverified |
| `aq-playbook-host/tests/common/observed.rs` | 9.38 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/agent_access/draft_tasks.rs` | 8.12 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/agent_access/grant_check.rs` | 9.38 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/agent_access/human.rs` | 7.41 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/agent_access/human/commands/action.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/agent_access/human/comments.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/agent_access/human/enqueue/supervisor.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/agent_access/human/task_execution.rs` | 9.07 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/agent_access/messaging/global/writes/action.rs` | 8.95 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/agent_access/messaging/session_action.rs` | 7.21 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/agent_access/questions/action.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/agent_access/scheduling.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/commands.rs` | 8.05 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/dashboard_api/actions/tests/fixture.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/intelligence/availability_action.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/machine_actions.rs` | 9.09 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/observations/api.rs` | 9.38 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/playbooks/actions.rs` | 8.81 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/playbooks/driver/bindings.rs` | 9.38 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/playbooks/runtime.rs` | 10 | Same | Skipped; unchanged at recorded 10 |
| `aq-server/src/playbooks/service/construction.rs` | 9.09 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/playbooks/service/grants.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/playbooks/service/messages.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/profiled_execution/human_results.rs` | 9.26 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/initial_grant.rs` | 8.8 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/initial_grant/graph.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/lost.rs` | 9.05 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/material.rs` | 8.81 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/phase_execution/current.rs` | 4.15 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/phase_execution/observations.rs` | 5.77 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/placement.rs` | 7.02 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/presence/private_inventory.rs` | 9.09 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/profiled_execution/producer/build.rs` | 6.77 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/producer/compose.rs` | 8.64 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/producer/publication.rs` | 7.56 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/producer/startup.rs` | 8.32 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/producer/workflow.rs` | 4.53 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/profiled_execution/replacement.rs` | 9.38 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/project_bindings.rs` | 7.21 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/result_media/admission.rs` | 9.38 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/result_media/reads.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/results_feedback/actions.rs` | 8.54 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/src/results_feedback/api.rs` | 7.09 | Changed | Preserved later changes; historical score is stale |
| `aq-server/src/terminal/persistence/journal.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/tests/common/mod.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/common/native_offer.rs` | 6.29 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/common/native_preparation.rs` | 8.24 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/common/roles.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_access/machine_store.rs` | 9.27 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_access/observations.rs` | 4.72 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_access/worker_api.rs` | 9.3 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_dashboard/supervisor_turns.rs` | 5.6 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_dashboard/supervisor_turns/owner.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_native/delegated_permit_runtime.rs` | 4.76 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/tests/it_native/native_initial_grant/published.rs` | 9.1 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_native/native_offers.rs` | 7.9 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_native/native_offers/ancestry.rs` | 8.41 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_native/native_offers/holds.rs` | 7.41 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_phase/phase_refresh_execution.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_playbook/playbook_routing.rs` | 8.9 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_playbook/project_bindings.rs` | 5.14 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_profiled/profiled_results.rs` | 4.85 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_profiled/profiled_results/media_owner/concurrency.rs` | 9.52 | Changed | Preserved later changes; historical score is stale |
| `aq-server/tests/it_profiled/profiled_results/media_owner/retention.rs` | 9.55 | Same | Retained; historical low score, no new analyzer finding |
| `aq-server/tests/it_schema/sealed_history_live.rs` | 7.76 | Changed | Preserved later changes; historical score is stale |
| `aq-supervisor-control/src/authority.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-supervisor-control/src/lib.rs` | 9.68 | Changed | Preserved later changes; historical score is stale |
| `aq-task-comments/src/lib.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-terminal-relay/src/epoch_ledger.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-terminal-relay/src/lib.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-terminal-relay/src/output.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-terminal-relay/tests/fake_peers.rs` | 9.68 | Same | Retained; historical low score, no new analyzer finding |
| `aq-wait-engine/src/tests.rs` | 9.38 | Same | Retained; historical low score, no new analyzer finding |

## Compatibility and focused verification

The public invocation API, invocation deadline and clock-call order, namespace
idempotency key, and plugin invocation inputs are unchanged. Response validation
still validates produced events first and discards every event when any event,
outcome schema, or payload limit fails. The protected event envelope limit remains
65,536 bytes; the output limit still uses the command's maximum payload size.
Unknown transport outcomes remain `Error::Unknown`. Unavailable plugins remain
non-invalid refusals; invalid responses remain invalid refusals. Refusal reason
strings, event enumeration and identities, storage queries, notice identities,
permissions, and wire contracts are unchanged.

The existing `playbook_plugins` integration module exercises crash replay,
idempotency, invalid outcomes, invalid output, invalid/host events, retained
notices, event identities, plugin availability and timeout replay. It was selected
for focused verification, without adding an integration-test binary.

Commands run from `/aq/work` with `CARGO_TARGET_DIR=/tmp/aq-target` and
`PYTHONPYCACHEPREFIX=/tmp/aq-pycache`:

- `cargo test -p aq-server --locked --test it_playbook -- playbook_plugins::`:
  exit 127, `cargo: command not found`; no Rust tests executed.
- `cargo test -p aq-server --locked --features project_environments,supervisor_full_access,provider_records,scoped_playbooks --test it_playbook -- playbook_plugins::`:
  exit 127, Cargo absent; published-feature behavior unverified.
- `cargo fmt --all --check`: exit 127, Cargo absent.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`:
  exit 127, Cargo absent.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`:
  exit 127, Cargo absent.
- `python3 scripts/migration_catalog.py`: exit 0, state format `296`.
- `python3 scripts/renumber-migrations.py --check`: exit 1, the delivered
  work directory has no Git metadata or `origin/main`. No migrations were changed.
- `python3 scripts/build-budget.py`: exit 1, Cargo metadata cannot execute
  because Cargo is absent. `build-budget.toml` was not edited.
- `psql "$DATABASE_URL" -Atc 'SHOW server_version'`: exit 0, PostgreSQL 17.12.
  PostgreSQL is available; the missing Rust toolchain prevents integration tests.
- `git diff --no-index /aq/main/crates/aq-playbook-domain/src/plugin_effects.rs crates/aq-playbook-domain/src/plugin_effects.rs`:
  exit 1 as expected for a diff; reviewed the entire source change.

Rust compilation, formatting, Clippy, focused behavior, feature variants and
current CodeScene scores remain unverified here. Required CI must run those
checks. No build outputs, caches, downloads or credentials were added to the
work directory. The AQ runner submits the final answer as the result handoff;
no result client or request file was used.

## Integration verification on 16 December 2026

The path dispositions above describe the original assignment. I merged the
retained change at `8e9282639` into `dc6a831fc`, keeping the current
`validate_output` check. The CodeScene client could reach its installation
check, but authentication failed. No new per-path scores were available.

I ran `cargo nextest run --locked -p aq-server --test it_playbook -E 'test(/playbook_bridge::plugins::/)'`.
All three tests passed. This filter selects the actual plugin module.
With `project_environments,supervisor_full_access,provider_records,scoped_playbooks`
enabled, two passed. The replay test expected one delivery and observed zero.
The same assertion failed independently on main at `a14801d02`.
With the identical extracted source file applied to the proposed replay
repair at `d4a205387` in a separate checkout, all three scoped tests passed.
Repeat the scoped checks on the combined protected revision before merging.
This branch contains no replay repair.

Formatting, the server build budget and
`cargo clippy --locked -p aq-playbook-domain --all-targets -- -D warnings`
passed. Full workspace checks remain with CI.
