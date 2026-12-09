# Server worker-thread stack overflow (2026-12-07)

Task `53ef2c08`. Production server 6e05f56a aborted repeatedly on Tokio
runtime worker threads around 16:15–16:16 UTC; recreating it with
`RUST_MIN_STACK=8388608` restored service.

## Evidence available

No production core dump, stack trace or server log was available to the task
sandbox: `aq commands` exposes no diagnostics read, and the task has no
comments or attachments. The path below was found by reproducing the incident
workload in the test suite and measuring it.

## The production build is unoptimized

`.github/workflows/server-image.yml` builds the aq-ms1 server image with
`CARGO_PROFILE: ci-image`: workspace crates at opt-level 0. At opt-level 0 every
async function's `poll` frame reserves stack for each future it creates before
awaiting it, so frames are as large as in a debug build. The same scenario in a
`release` build (opt-level 3, ThinLTO) peaks at 304 KiB, which is why a release
measurement alone does not show the overflow.

## Reproduction

`it_profiled` test
`profiled_results::auto_settlement56::delivered_ancestry::followthrough::supervisor_relief_rechecks_last_pins_before_a_new_start`
runs the incident workload on both listeners at once: an installer
`receiver_update_v1` diagnostic job and its receipt, worker offer polls,
source reads, `project.admission.capacity` commands, supervisor follow-through
(recovery) sweeps, and concurrent `/api/worker-diagnostics` and `/api/v1/swarm`
reads. Every server task runs on a runtime whose workers have exactly 2 MiB
of stack (`tests/common/stack.rs`; set explicitly, so `RUST_MIN_STACK` cannot
hide an overflow). The test prints the peak resident worker stack.

Peak worker stack in that scenario, 2 MiB available:

| Build | Before | After |
| --- | --- | --- |
| `ci-image` profile (production image) | 1,500 KiB | 884 KiB |
| `test` profile (debug, as CI runs it) | 1,536 KiB | 920 KiB |
| `release` profile | 304 KiB | not rebuilt |

With the worker stack lowered below the peak, the test aborts exactly like
production: `thread 'tokio-rt-worker' has overflowed its stack`.

## Failing path

gdb on the `ci-image` build, worker stack 1.4 MB, at the overflow (frame
sizes in bytes; the deepest frame first):

| Frame | Poll frame | Code |
| --- | ---: | --- |
| `results::origin::load_locked` | 102,408 | `results/origin.rs:119` |
| `results::load_locked` | 92,848 | `results.rs:419` |
| `settlement::automatic::playbook_locked` | 87,312 | `settlement/automatic.rs:856` |
| `settlement::automatic::complete_at` (inner call) | 132,832 | `settlement/automatic.rs:958` |
| `settlement::automatic::complete_at` (outer call) | 132,832 | `settlement/automatic.rs:1027` |
| `ancestry::granted::settle` | 120,800 | `automatic_publish/ancestry/granted.rs:518` |
| `ancestry::granted::observe` | 165,168 | `automatic_publish/ancestry/granted.rs:66` |
| `publication::ancestry::observe` | 120,624 | `automatic_publish/ancestry.rs:91` |
| `human_results::ancestry::record` (owner route) | 63,264 | `human_results/ancestry.rs:27` |
| axum handler, middleware and router layers | ~170,000 | |
| `stall::followthrough::commands::run` | 77,632 | `stall/followthrough/commands.rs:348` |
| `stall::followthrough::reconcile` | 90,352 | `stall/followthrough.rs:173` |
| `stall::followthrough::sweep` | ~37,000 | `stall/followthrough.rs:115` |

The supervisor follow-through sweep (recovery) calls the
`result.delivery.ancestry` owner route in process (`router.oneshot`), so the
whole admin HTTP stack and the settlement chain run on top of the sweep's own
frames. The frames are large because the futures are: every settlement future
that loads a result embedded `results::origin::load_locked`, whose
`frozen::load`/`refresh::load` futures held the whole phase-execution history
by value (about 17 KiB), so each level of the chain carried another copy.
The worker polls of an admission-capped fleet wake the sweep
(`wake_for_admission`), so the deep path runs whenever admission relief is
pending; it also runs at server start, which fits the repeated restarts.

## Fix

- `stall::followthrough::commands::run` serves the owner command on a task of
  its own (`on_own_task`): the route starts at the bottom of a worker stack.
  Task-local scopes are set inside the task, dropping the sweep aborts it, and
  a panic resumes in the sweep as before.
- `results::origin::load_locked` boxes the per-profile history loads and
  passes the history boxed. Futures above 16 KiB in the aq-server lib went
  from 326 await sites to 56 (`clippy::large_futures`, default threshold).

Keep `RUST_MIN_STACK=8388608` (set in `compose.yaml`) until a qualified
production revision has run stable at the default 2 MiB.
