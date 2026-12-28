---
title: Refresh the provider sample separately when testing a stale Git pin
author: Jack
date: 2026-12-17
branch: recovery/qualify-unchanged-main
cost: { minutes: 30, tokens: 68160 }
id: l-4d5d53ea
scope: repo
status: active
src: agent
touches:
  - crates/aq-server/tests/it_native/native_initial_grant/published/actual_git.rs
  - crates/aq-server/tests/it_native/native_initial_grant/published/actual_git/worker_assembly.rs
  - crates/aq-server/tests/it_native/native_initial_grant/published/actual_git/worker_assembly/phase_core.rs
---

## Decided

Renew the synthetic availability sample immediately before polling in the real Git offer test. The test deliberately waits until the Git pin is stale. Its initial provider sample was created before the switch to wall time and could expire first on a busy machine.

## Tried and ruled out

The same head and retention handle did not imply that Git replayed a stale receipt. In failed runs the persisted Git observation advanced, yet selection was unresolved and no grant was issued. Tracing the resolver showed a provider sample older than five seconds even though its outer thirty-second lease was valid. The unmodified test also passed on faster runs.

## Watch out

Keep the real source freshness, offer and persisted grant assertions. Retrying the poll on conflict or changing runtime limits could hide a separate admission failure. A fixture clock crossing does not diagnose an unrelated production refusal.

In the code:
- The ignored unchanged_main_refreshes_at_completion_and_publishes_an_offer test in actual_git.rs uses record_operator_availability from worker_assembly/phase_core.rs to publish a newer observation against the current registry.
- Under load, inspect the candidate reason and age at selection before attributing an HTTP 409 with no task refusal to main_sync.
