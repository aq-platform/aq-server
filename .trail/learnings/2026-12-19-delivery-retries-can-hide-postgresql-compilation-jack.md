---
title: Delivery retries can hide PostgreSQL compilation under a row lock
author: Jack
date: 2026-12-19
branch: fix/shortlist-running-publications
cost: { minutes: 26, tokens: 148715 }
id: l-e06159d8
scope: repo
status: active
src: agent
touches:
  - crates/aq-delivery/src/retained_publication.rs
  - crates/aq-delivery/src/retained_publication/stale.rs
  - crates/aq-playbook-domain/src/delivery_store.rs
  - crates/aq-playbook-domain/src/host_rejection.rs
---

## Decided
When a conflict keeps republishing an unchanged head, correlate the host rejection time with PostgreSQL and sample the blocking transaction. On a server with about 10,600 historical operations the active-publication checks each spent roughly half a second compiling a plan. Other commands lost the attempt row lock race and the next delivery pass started over. Filtering running operations before checking merge evidence brought both queries down to about 10 ms.

## Tried and ruled out
There was no duplicate worker assignment. Checking worker capacity or resetting the task would have left the contention in place. Disabling JIT session-wide also sped up these reads but affected unrelated queries. A targeted query change worked without a new index or migration.

## Watch out
A small fixture misses the planner cost threshold. Inspect both queries on a realistic history, including a result with zero running rows. Check the lock holder during the wait because a query observed on the same connection later may belong to a different transaction.

In the code: aq-playbook-domain maps SQL lock timeouts to capacity_exhausted. For work.return, check delivery_store::lock_current and pg_blocking_pids. Use read-only EXPLAIN (ANALYZE, BUFFERS, TIMING OFF) on the SELECTs in aq-delivery retained_publication::in_flight_operation and stale::resolve. Look for the JIT section as well as the rows actually returned.
