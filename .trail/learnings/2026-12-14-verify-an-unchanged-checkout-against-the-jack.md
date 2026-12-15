---
title: Verify an unchanged checkout against the original launch before retrying delivery
author: Jack
date: 2026-12-14
branch: fix/verified-unchanged-head
id: l-31d19630
scope: repo
status: active
src: agent
touches:
  - crates/aq-delivery/src/git_grant/unchanged.rs
  - crates/aq-playbook-domain/src/delivery_store.rs
---

## Decided

A successful read-only result can prove its original base when the task had no earlier attempt, no inherited branch and no preparation merge. Verify the frozen grant and current central ref before supplying that identity to delivery.

## Tried and ruled out

The worker had successfully retained a report, pushed its task branch and released compute. The delivery policy saw an empty head because the result receiver discarded every no-change push. Retrying publication without restoring the identity could never change that outcome.

## Watch out

An agent can report no edits after preparation moved HEAD. Accepting that commit unconditionally could attribute unrelated work to the agent. A prior policy hold also needs evidence of a missing head before an owner requests reassessment.

In the code: crates/aq-delivery/src/git_grant/unchanged.rs, crates/aq-playbook-domain/src/delivery_store.rs and the pushed_ref PostgreSQL tests.
