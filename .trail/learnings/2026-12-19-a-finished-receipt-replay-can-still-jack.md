---
title: A finished receipt replay can still leave source custody unresolved
author: Jack
date: 2026-12-19
branch: fix/guide-source-recovery
id: l-93e7ce61
scope: repo
status: active
src: agent
touches:
  - crates/aq-human-work/src/recovery.rs
  - crates/aq-human-work/src/recovery/notice.rs
  - crates/aq-manual-sessions/src/diagnostics/recovery.rs
  - crates/aq-manual-sessions/src/diagnostics/recovery/source_handoff.sql
  - crates/aq-server/src/agent_access/human/task_execution/recovery_notice.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/blocked_unchanged.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/playbook/result_facts.rs
  - docs/operations/worker-login-delivery.md
---

## Decided

Track which receipt recovery returned a result that needs source inspection. A supervisor should compare the exact current report and retained Git heads when a worker has finished replay and the source receipt is still missing. This is a read before any disposition. Recording a disposition can release the claim.

## Tried and ruled out

In two incidents the worker said it had already finished. The supervisor continued to see a missing receipt and waited for a worker update, even though the server could verify that the task branch still matched the prepared head. A replay could also give the same status under a new operation. Deduplicating by that status alone lost the distinction. Querying Git from every recurring check would repeat a remote operation that the on-demand inspection already performs.

## Watch out

A missing receipt does not prove the checkout is unchanged. A restarted attempt can have inherited edits. Keep the prior branch, compare against the prepared head and respect any outstanding owner decision. An unchanged poll should neither notify again nor move the time of last progress.

In the code:
- crates/aq-manual-sessions/src/diagnostics/recovery/source_handoff.sql matches the assignment and boot.
- crates/aq-server/src/agent_access/human/task_execution/recovery_notice.rs compares the evidence.
- task.work points to attempt.source_handoff.show. That live read determines eligibility.
