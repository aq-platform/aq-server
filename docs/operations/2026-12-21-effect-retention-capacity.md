# December 21: delivery decisions stall with `playbook_capacity_exhausted` during slow effect retention

Task 38ec75aa. Global's `platform.diagnostics` at 2026-12-21 11:33Z (message f326b203) showed:

- delivery dispatch kept claiming `aq.work.result_ready` for results such as d26259f7 and 241f9319, and no delivery decision followed (`result.publication.show`: `delivery_decision` null, `operations` []);
- `playbook.inspection.runs` was refused with `playbook_capacity_exhausted`, and `playbook.driver.recover` answered `engine=not_run`;
- the only non-handoff WARN was a slow `DELETE FROM playbook_effects WHERE (namespace_id,generation,intent_id) IN (SELECT ... status<>'pending' ...)`;
- `playbook.status` reported the driver and the delivery, routing and checks bindings `active` with no errors.

These findings come from the source at 5eaa8cf6 and a disposable PostgreSQL 17.12 fixture (24 cores, warm cache, the engine's `run_history_by_run` index). No production data was available.

## Confirmed cause: the effect retention pass (hypothesis a)

After each tick the drive deletes finished rows from one bridge table in turn (`aq_playbook_host::retention::TABLES`, `Service::prune`). Before this change, that pass:

1. ran inside the quantum, holding the driver gate (`Driver::gate`). A quantum asked for meanwhile (`POST /api/playbooks/drive`), a schedule write or a manual admission was refused with `playbook_capacity_exhausted` or had to wait;
2. held the namespace row `FOR UPDATE` until it ended. Every other bridge write takes that lock, with a 500 ms lock timeout;
3. held one of the bridge pool's two connections;
4. on the 2 s statement timeout (57014), was read as `Overloaded`. The quantum then failed as `playbook_capacity_exhausted` with no reason, so `playbook.status` stayed `active` without an error, as reported.

The `playbook_effects` statement applied every filter before `OFFSET keep_finished`. Those filters are `playbook_run_finished` (plpgsql with an `EXCEPTION` block, one subtransaction per call), the running host operation check, and the review decision checks. Its cost therefore grew with every finished or held effect of the generation, not with `delete_batch`. The table had no index in the pass's order: only `playbook_effects_age (namespace_id, generation, created_at_ms)` and the decision handle index (0026).

The steady state is the expensive one. `playbook_run_finished` reads the engine's run history, which keeps the newest `history_keep` (10,000) runs. An effect whose run has been trimmed from that history reads as unfinished, so it is never deleted ("stranded"). Once fewer than `keep_finished + delete_batch` effects can be deleted, every pass checks every stranded effect to find that out. A pass that times out deletes nothing, so more effects outlive their run's history and the next pass is slower.

### Measurements (`EXPLAIN (ANALYZE, BUFFERS)`, defaults keep_finished 10,000, delete_batch 500)

Backlog: 50,000 stranded effects (runs not in history) and 10,200 finished effects of runs in history, each effect with its completed host operation.

| Pass | Time | Rows read | Notes |
| --- | --- | --- | --- |
| old, main's schema | 1,415–1,640 ms (4 runs) | every effect (50,000 removed by filter), 60,200 host operations | JIT 517–660 ms of it (plan cost 529,613 passes `jit_above_cost`) |
| new (migration 0341) | 14–16 ms | 10,001 index entries, 500 effects, 200 host operation lookups | no JIT (plan cost 12,965) |

Backlog: 60,000 finished effects, all deletable.

| Pass | Time | Notes |
| --- | --- | --- |
| old, main's schema | 800–1,172 ms | stops after 10,500 qualifying rows; 516–782 ms JIT |
| new | 24–41 ms | 10,001 index entries + 500 |

Old plan (stranded backlog, abridged):

```
Delete on playbook_effects (actual time=1595.940..1595.947 rows=0)
  Buffers: shared hit=234441 read=3177 dirtied=10 written=1588
  ->  Limit (actual time=858.083..1594.218 rows=200)
        ->  Incremental Sort  Sort Key: e.created_at_ms DESC, e.intent_id DESC (rows=10200)
              ->  Nested Loop Anti Join
                    ->  Index Scan Backward using playbook_effects_age on playbook_effects e (actual time=1.290..981.374 rows=10200)
                          Filter: ((status <> 'pending') AND playbook_run_finished(...) AND (...))
                          Rows Removed by Filter: 50000
                    ->  Seq Scan on playbook_host_operations o  Rows Removed by Filter: 60200
JIT: Functions: 49  Timing: ... Total 594.678 ms
Execution Time: 1639.598 ms
```

New plan (same backlog, abridged):

```
Delete on playbook_effects (actual time=14.263..14.268 rows=0)
  Buffers: shared hit=5093 read=168
  ->  Subquery Scan on e (rows=200)  Filter: playbook_run_finished(...) AND (...)  Rows Removed by Filter: 300
        ->  Limit (rows=500)
              InitPlan 5 -> Index Only Scan using playbook_effects_retention on playbook_effects c (rows=10001)
              ->  Index Scan using playbook_effects_retention on playbook_effects f (rows=500)
                    Index Cond: (... AND (ROW(created_at_ms, intent_id) <= ROW((InitPlan 5).col1, (InitPlan 5).col2)))
  ->  Index Scan using playbook_host_operations_namespace_id_generation_intent_id_key (loops=200)
Execution Time: 16.478 ms
```

Production's PostgreSQL is limited to `cpus: 0.5` (`compose.yaml`). At that limit the old pass's 1.4–1.6 s of CPU on this fixture takes about 3 s of wall time, past the bridge's 2 s statement timeout.

### How a capacity refusal becomes "claimed, no decision, no operations"

A delivery host command that the bridge refuses for capacity is a rejected effect (`MailHost`, `Error::Overloaded` becomes `DispatchResult::Rejected { reason: "playbook_capacity_exhausted" }`). A refused `work.read` is retained as a `refused` receipt. Either way the delivery run takes its failure edge and finishes with no decision and no host operation, and the next dispatch pass claims the result again. While the old pass held the namespace row lock, a decision command that came to the lock waited its 500 ms lock timeout and was refused this way. The reproduction test below shows it on main's statement and lock (`Err(Overloaded)` after 502 ms).

## Ruled out or not the holder

- **(b) Runs never finish or are never counted as finished.** The engine has no live-run admission cap that answers `playbook_capacity_exhausted`. `aq_playbooks_runner::Error::Exhausted` covers per-run limits only: duration, retained history, step visits, child depth, child admissions, iterations. `playbook_run_finished` counts a run as finished while it and its root are in the run history. It does read trimmed runs as unfinished, which is what keeps stranded effects and made the old pass grow (above), but that holds no capacity. Stranded effects are still never deleted. Changing that would change the idempotent-replay retention semantics, so it is left as it is.
- **(c) Dispatch claims leak capacity without starting a run.** `announce_results` claims a result and queues its event in one bridge transaction (`lock_announcement`, `queue_occurrence`, `store::sent`) and commits it. Nothing stays held after the claim. A claim that starts no run is announced again after the run bound.
- **`playbook.driver.recover` `engine=not_run`.** This is the project-scoped answer by design (`Driver::recover_report`): the engine's recovery is global and stays with the owner.
- **`playbook.inspection.runs` refusals.** An inspection read is refused when the owner thread does not answer within 2 s (`owner_read_error`), or when the read gate (2 running, 8 waiting, 3 s) is full. This change does not reproduce or alter that path. With the slow pass gone, the bridge and the database are no longer taken by it.

## Fix

- Migration 0341 adds `playbook_effects_retention` on `(namespace_id, generation, created_at_ms DESC, intent_id DESC) WHERE status<>'pending'`. It is built in place, as 0314 was: migrations run in one transaction, which rules out `CREATE INDEX CONCURRENTLY`, and the table holds tens of thousands of rows per namespace.
- The effect statement finds the `keep_finished`-th newest finished effect through that index, then takes the next `delete_batch`, newest first. It deletes those that no running host operation, unfinished run or unanswered review decision keeps. A pass reads about `keep_finished` index entries and checks at most `delete_batch` effects. The exclusions are unchanged. A kept effect among the newest `keep_finished` now counts towards them, as for host operations (0314).
- The drive runs a deletion pass after each quantum, once the driver gate is released, one pass at a time on its own gate (`Driver::retain`). A pass's failure is reported and never makes the quantum `playbook_capacity_exhausted`.
- `Service::prune` checks the runtime fence with a plain read of the namespace row, not `FOR UPDATE`. A pass deletes only rows nothing can make live again (finished runs, settled events, expired grants, final decisions), so it needs no order with other bridge writes. A pass that waits can no longer hold a host command past its lock timeout.

## Observability

`playbook.status` (`GET /api/playbooks/status`) now includes:

- `retention`: `keep_finished`, `delete_batch`, `running`, `last_table`, and per table `last_at_ms`, `last_duration_ms`, `last_deleted`, `last_error`, `passes`, `failures`, `deleted`, `max_duration_ms`;
- `capacity`: `last_quantum_exhausted`, `exhausted_quanta`, `last_exhausted_at_ms`, `last_exhausted_reason`. The reason names the driver gate and who held it (`a quantum`, `a schedule write`, `a manual admission`), or the quantum stages refused for capacity (`delivering events`, `reconciling delivery decisions`, …).

A failed pass is also logged at WARN with its duration (`deleting finished playbook rows failed`).

## Regression coverage (`it_playbook`)

- `playbook_host9::delivery::retention_stall::a_queued_result_is_decided_while_retention_passes_over_an_effect_backlog` seeds 50,000 stranded and 10,200 finished effects. It starts the effect pass, then dispatches the queued result's `work.hold` as the engine does. On main's statement and lock the command was refused (`Err(Overloaded)` after 502 ms) and no decision was recorded. Now the decision is recorded within 500 ms, and the pass deletes 200 effects within the 2 s timeout.
- `playbook_bridge::effect_retention::a_playbook_effects_backlog_is_deleted_in_bounded_passes` checks the plan: at most `keep_finished + 3 × delete_batch` effect rows, at most `2 × delete_batch` host operation rows, and no JIT. Main's statement read 60,397 effect rows and 60,200 host operations. The test also checks the kept rows (a live run's effect, an effect whose operation runs, an unanswered review decision, every stranded effect) and a second pass that deletes nothing.
- `playbook_bridge::effect_retention::retention_runs_outside_the_driver_gate_and_playbook_status_reports_it`: while an effect pass waits on a row lock, another quantum is admitted and both succeed. The status shows the pass's failure, the rows each table's pass deleted, its duration, and, for two quanta at once, `the driver gate, held by a quantum`.
- The existing retention tests still pass: `finished_playbook_rows_are_deleted_down_to_keep_finished`, `rows_in_progress_or_held_survive_deletion`, `effects_and_host_operations_of_a_live_run_survive_deletion`, `retention_never_deletes_a_referenced_row`, `a_host_operation_backlog_is_deleted_in_bounded_passes`.

## Not changed, follow-up candidates

- `delivery_decisions::recovery_batch`, which runs every delivery quantum, also calls `playbook_run_finished` per effect in `intent_id` order until it finds four unfinished effects. With 60,000 finished delivery effects and none unfinished it took 1.1 s per call on the fixture (490k buffer hits). It is bounded by what retention keeps, so it shrinks once retention deletes again, but it does not bound itself.
- Stranded effects (runs trimmed from the engine's history) are never deleted. That is the existing semantics.
