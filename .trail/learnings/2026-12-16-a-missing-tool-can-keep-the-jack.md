---
title: A missing tool can keep the router waiting for an attempt that never starts
author: Jack
date: 2026-12-16
branch: recovery/refresh-routing-inputs
cost: { minutes: 30, tokens: 68160 }
id: l-02297d96
scope: repo
status: active
src: agent
touches:
  - crates/aq-human-work/src/task_edit.rs
  - crates/aq-playbook-domain/src/host9.rs
  - crates/aq-routing/src/lib.rs
  - crates/aq-selection/tests/selection/routing.rs
  - crates/aq-server/tests/it_native/native_offers/routed.rs
---

## Decided
Reconsider a replaceable router judgment on an actual change to the title or description the routing playbook sees. Keep the previous route until normal placement can clear it and record the reason for a new judgment.

## Tried and ruled out
A worker ticket asked about an earlier change. The router inferred a need for Git history and neither eligible node advertised it. Editing the task to request only the current checkout still left the original decision. The attempt count stayed zero. A retry counter cannot detect this case, and a permanent owner route prevents future automatic choices.

## Watch out
Priority, labels, story points and text beyond the playbook input have no bearing on this judgment. Preserve owner choices, required harnesses, locality and the routing switch. Check actual pickup and history on a second poll.

In the code: aq-playbook-domain host9 WorkFacts, aq-routing Placement::of, and the native_offers::routed tests.
