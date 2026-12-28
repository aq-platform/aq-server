---
title: Release of an earlier attempt changes the automatic routing inputs
author: Jack
date: 2026-12-19
branch: fix/recheck-replacement-route
cost: { minutes: 26, tokens: 148715 }
id: l-31e72c2b
scope: repo
status: active
src: agent
touches:
  - crates/aq-server/src/profiled_execution/producer/workflow.rs
  - crates/aq-server/tests/it_native/native_offers/routed.rs
  - crates/aq-server/tests/contracts/source-inventories.md
  - crates/aq-command-registry/src/catalog/operations.rs
  - crates/aq-human-work/src/recovery/notice.rs
  - crates/aq-server/src/profiled_execution/disposition/source_handoff.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/blocked_unchanged.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/blocked_unchanged/completed_recovery.rs
  - docs/operations/worker-login-delivery.md
  - protocol/commands/v1/commands.json
---

## Decided
Recheck the existing routing decision for a replacement after releasing its predecessor, before exporting source. A reroute can then happen in the ordinary polling flow without creating an offer on the stale task revision.

## Tried and ruled out
Two workers received a prepare conflict despite having over 110 seconds left on their accepted leases. The original offer clock was misleading. Another poll had cleared the task route after the first poll released the predecessor. That changed the pinned task revision while the worker was preparing it. Extending leases would leave the same race.

## Watch out
Keep the first selection before releasing the prior claim. Reuse the existing refresh rules so owner constraints, required harnesses and disabled routing keep their semantics.

In the code:
The two-slot regression in crates/aq-server/tests/it_native/native_offers/routed.rs reproduces the extra offer. The main call site is profiled_execution/producer/workflow.rs.
