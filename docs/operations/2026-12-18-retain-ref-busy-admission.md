# December 18 hosted admission churn on `repo.retain_ref`

Task `b47d6b62` repeatedly cycled through never-granted offers on
`desktop-pg` and `laptop-pg`. Global server-log diagnostics showed each initial
source read waiting for `repo.retain_ref` under a **new** `git_operation`,
refused after roughly 75–115 ms with `source_git_read_busy`. Sampled full
operation IDs returned `not_found` from `operation.show`. No holder or
underlying error code was identified.

## Cause (reproduced locally)

Two defects compounded, one in AQ and one in how its diagnostics could be read.

1. **AQ gave up almost at once and minted a new operation per offer.**
   `MainFollower::refresh` (`crates/aq-delivery/src/main_sync/follower.rs`)
   made two attempts 50 ms apart on a busy refusal and returned
   `GitReadBusy`. The next poll of any node started over with a fresh
   operation UUID. Two exchanges plus the 50 ms sleep match the observed
   75–115 ms. Nothing parked the task, so each node's poll repeated it.
2. **The refusal happened before aq-git journaled the operation.** In the
   vendored aq-git 0.2.0 source (`vendor/aq-git-source.tar.gz`, revision
   `9c013565`), the socket server takes an admission permit before it runs
   `mutate`. `repo.retain_ref` uses the 32-permit `syncs` pool, and every
   request also needs one of 64 `admitted` permits
   (`crates/aq-git-cli/src/socket.rs`, `Admission::permits`). When none is
   free, it answers `overloaded` with `retry: safe_same_operation` and **no
   `operation_state`**, before `begin_operation`. aq-git's journal therefore
   never holds the operation, and aq-git's `operation.show` answers
   `operation_not_found`. AQ classifies such a response as busy, because the
   state is omitted, and its own `operation.show` only read AQ's action
   journal. So both lookups came back empty, as observed.

A request that aq-git does journal and then refuses (for example `heavy
operation execution budget exhausted` inside the sync) stays `pending` in its
journal. That is the other busy shape, and the fix treats it the same way.

## What could not be checked here

This sandbox has no production access, aq CLI or aq-git runtime. Neither the
source ref nor the retained ref of `b47d6b62`'s project could be checked, nor
the aq-git admission counters at the time. The cause above is established
from the aq-git source and reproduced by the fixtures listed below, not from
production receipts. To confirm it on the next occurrence:

1. On a boot that contains this change, read the task's admission or work
   view. The `source_observation` reason now carries `git_operation_id` and
   `git_refusal` (`code`, `operation_state` when aq-git sent one, and
   `retry_after_ms` while the followed branch is parked).
2. Use `operation.show` with that ID, as the global supervisor or the
   project's supervisor. The answer comes from the follower's per-boot
   retain journal, scoped to the reader's project. It gives the disposition
   (`pending` while busy or parked), `reason` (the aq-git code), the
   repository and binding generation, the followed ref, `retain_state` with
   its attempt count, and, once complete, the retained commit.
3. `overloaded` with no operation state means aq-git socket admission was
   full: compare its `service.metrics` admission counts at that time. Any
   other code names the aq-git path to inspect. Check that the followed ref
   exists on the remote and in the binding's `allowed_refs`; a missing ref
   answers `object_unavailable`, not busy.

## Fix

* `refresh` now replays **one** operation with a doubling delay (50 ms up
  to 1 s) for at most 5 s, or the transfer budget if that is smaller.
* When that budget is spent, the followed branch (per aq-git socket and
  scope) is **parked**, starting at 2 s and doubling up to 60 s. While
  parked, offers refuse at once with the same bounded refusal and send Git
  nothing. When the park ends, the parked operation is replayed. Any recorded
  retain of the scope ends the park, including the periodic main sync, which
  replays the parked operation. That retain is the readiness change.
* A terminal refusal clears the park: that operation cannot be replayed.
* Never-granted offers stay never-granted (no attempt is created while the
  source read fails), and isolation is unchanged. A park belongs to one
  project, repository, binding generation and ref at one aq-git service. No
  new concurrency is added, and the existing assembler and task-claim bounds
  still hold during the bounded wait.

Checks: `cargo test -p aq-delivery --lib main_sync::` (including
`persistent_busy_retain_replays_one_operation_then_parks_without_new_operations`)
and `cargo test -p aq-server --test it_native --
native_offers::ancestry::busy_initial_retain_parks_without_new_operations_then_starts_when_git_is_ready`.
