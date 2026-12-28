# December 18 readiness FAILING under slow playbook cleanup

On boot 7a32af9f (16955e0f), Global's host readiness nudge 620f0f24 reported the combined database and playbook driver check FAILING. At the same time:

- `server.status` reported health `ok`, with no open operation;
- `playbook.status` reported `automatic_driver_state` `active` at 22:30;
- PostgreSQL showed `WALSync`/`WALWrite` waits on `supervisor_sessions` writes;
- several sessions were `idle in transaction`, among them one whose last statement called `profiled_source_export_protected` (about 8.3 s), one whose last statement was `pg_try_advisory_xact_lock`, and a `delivery_merge_evidence` select;
- slow-statement warnings named `DELETE FROM playbook_host_operations`, the orphan reaper's advisory-lock `live` CTE and the project operations status query;
- no lock waits were observed.

No readiness-detail endpoint exists, so these findings come from the source and a disposable PostgreSQL 17.12 fixture (task 90800000).

## What the readiness checks read

- `server.status` reads no dependency: its `health` is the constant `"ok"`.
- `/readyz` and `/dependency-readyz` ping on their own `aq-readiness` pool (2 connections, 1 s acquire, 1 s statement; task d71e4a92). `/dependency-readyz` also asks Graph and aq-git.
- `playbook.status` reports `automatic_driver_state` and `automatic_driver_reason`, the reasons of the last quantum (`crates/aq-server/src/playbooks/driver/quantum.rs`).
- The combined check that sent the nudge is not in this repository. The deploy helper's equivalent (`scripts/deploy.py`, `ready` and `installation_driver_ready`) needs `database: ok`, `dependency-readiness` `ready` and the installation driver `active`.

`active` does not show progress. A statement timeout (57014) or lock timeout (55P03) in a quantum stage is read as `Overloaded` (`aq_playbook_domain::Error::from`). An overloaded quantum is treated as quiet (`crates/aq-server/src/playbooks/runtime/drive.rs`): the state stays `active`, no reason is recorded and the tick's `more` is dropped, so the next quantum waits a full drive interval.

## Measured cause: the host operation cleanup did not finish

Each drive quantum deletes finished rows from one bridge table in turn (`aq_playbook_host::retention::TABLES`, `Service::prune`). Each pass runs in a bridge transaction (2 s statement timeout, 500 ms lock timeout) that holds the namespace row `FOR UPDATE`, and every other bridge write needs that lock.

The `playbook_host_operations` statement sorted by `completed_at_ms DESC NULLS LAST, operation_id DESC`. The only supporting index was `playbook_host_operations_completed` (`completed_at_ms` ascending, no `operation_id`), so it could not serve that order. The statement also applied every filter before `OFFSET keep_finished`. PostgreSQL therefore:

1. scanned every finished operation of the generation;
2. scanned every effect of the generation, calling `playbook_run_finished` (plpgsql with an `EXCEPTION` block, so one subtransaction per call) for each;
3. sorted all the results, and only then skipped the newest 10,000.

Measured on the fixture (60,000 finished operations and effects, the engine's `run_history_by_run` index, `EXPLAIN ANALYZE`, warm cache):

| Pass | Time | Rows read | WAL |
| --- | --- | --- | --- |
| old, 500 eligible | 3.6–3.8 s | 60,000 operations, 60,000 effects (480k buffer hits) | — |
| old, under the bridge's 2 s timeout | cancelled (57014) | — | 3 kB |
| old, 50,000 of the backlog held (runs no longer in history) | 1.5 s | all | — |
| new, 500 eligible | 63–80 ms (custom and generic plan) | 10,001 index entries + 500 | 28 kB |
| new, 50,000 held | 15–25 ms | 10,001 index entries + 500 | — |

The old cost grew with the whole generation, about 60 µs per effect, and passed 2 s at roughly 33,000 effects. From then on every host operation pass was cancelled. It held the namespace row lock and a bridge connection for the full 2 s, deleted nothing, and made the next pass slower. Because the timeout reads as `Overloaded`, the driver kept reporting `active` with no reason. In production PostgreSQL is limited to `cpus: 0.5` (`compose.yaml`), so a 2 s CPU-bound pass takes the database's whole CPU quota for about 4 s of wall time, every ninth quantum.

`playbook_run_finished` also reads only the engine's run history, which keeps the newest `history_keep` (10,000) finished runs. Effects and operations of a run trimmed from that history read as unfinished, so they are never deleted. If runs outnumber effects, retention past `keep_finished` deletes nothing at all, and every old pass read the whole stranded backlog. Whether production is in that state is unknown (see below).

### Fix

- Migration 0314 adds `playbook_host_operations_retention` on `(namespace_id, generation, COALESCE(completed_at_ms,-1) DESC, operation_id DESC) WHERE status<>'running'`.
- The statement finds the `keep_finished`-th newest finished operation through that index, then takes the next `delete_batch` operations, newest first. It deletes those that no unfinished run, retained publication fence or redispatch names. A pass reads about `keep_finished` index entries and checks at most `delete_batch` operations, however large or held the backlog is.
- Kept rows stay kept: running operations, operations of runs not in the engine history, and every operation a retained result's fences name. Held operations among the newest `keep_finished` now count towards them. The namespace lock, bridge timeouts and quantum order are unchanged.

## Observed, not the cause

- **WAL waits.** The cleanup writes almost no WAL (3 kB cancelled, 28 kB for a 500-row pass), so the `WALSync`/`WALWrite` waits on `supervisor_sessions` commits are not its writes. They mean commit flushes were slow: either fsync latency on the database volume or a CPU-starved WAL path under the 0.5 CPU limit. The repository cannot tell these apart; see the operator evidence below.
- **Idle-in-transaction holders.** The `profiled_source_export_protected` holder matches `source_retention::gc::exports::release`. It keeps its operation's advisory xact lock across the aq-git `retention.release` exchange (10 s deadline), on purpose, under `orphans::OWNER_IDLE`. The `pg_try_advisory_xact_lock` holder matches an export owner (`orphans::try_own_operation` / `own_offer`). These are pool-owned sqlx transactions: a dropped owner is rolled back when its connection returns to the pool, and the readiness probe has its own pool. They are bounded custody, not a leak. They belong to source retention investigation 50530000 and are unchanged here.
- **Reaper `live` CTE.** It reads `pg_locks` once per scan (task d5580838) every second. Its cost was not measured against production data.

## Operator evidence still needed (Global)

1. The nudge's per-component result at the failure time: `aq-server readiness` (`database`), `aq-server dependency-readiness` (`database`, `graph`, `aq_git`) and `aq playbook status` (`automatic_driver_state` and `automatic_driver_reason`).
2. Backlog size: `SELECT namespace_id, generation, count(*) FILTER (WHERE status<>'running') AS finished, count(*) FILTER (WHERE status='running') AS running FROM playbook_host_operations GROUP BY 1,2;` and the same count for `playbook_effects`.
3. Stranded rows: the effects of the installation namespace whose run is not in `aq_playbooks.run_history`.
4. Server logs for `deleting finished playbook rows failed` and `slow statement` with `playbook_host_operations`, and `pg_stat_statements` mean and max time for that statement if the extension is loaded.
5. Disk: `pg_stat_wal` (`wal_sync`, `wal_sync_time`, `wal_write_time`, with `track_wal_io_timing` on) and host `iostat -x` for the database volume. Also the container's CPU throttling (`docker stats`, the cgroup's `cpu.stat` `nr_throttled`/`throttled_usec`). These tell disk latency from CPU throttling. Host access is required.
6. After the deploy: readiness green, new engine events, and a dispatched command completing (`playbook.inspection.runs`, a fresh `playbook_host_operations` row reaching a final status).

## Regression coverage

- `it_playbook` `playbook_bridge::a_host_operation_backlog_is_deleted_in_bounded_passes` seeds 60,000 finished operations and effects with the engine's run index. Using the plan, it checks that one pass reads at most `keep_finished + 3 × delete_batch` operation rows and `2 × delete_batch` effect rows (EXPLAIN rounds per-loop averages). The old statement read 60,000 of each. It checks that a pass at the defaults completes inside the bridge's own timeouts and deletes the batch except a live run's operations. A pass blocked past the lock timeout fails, rolls back, and leaves no bridge session in a transaction and no namespace row lock. The newest `keep_finished` and the running operation stay.
- The existing retention tests keep checking live runs, fences, running operations and batch sizes (`playbook_bridge::*retention*`, `*survive_deletion`, `finished_playbook_rows_are_deleted_down_to_keep_finished`).
