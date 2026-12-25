---
title: Check receiver changes through the server and replay the old receipt
author: Jack
date: 2026-12-17
branch: recovery/retained-handoff
cost: { minutes: 30, tokens: 68160 }
id: l-c18c25fd
scope: repo
status: active
src: agent
touches:
  - crates/aq-manual-sessions/src/diagnostics/held_slot.rs
  - crates/aq-manual-sessions/src/diagnostics/held_slot/report.rs
  - crates/aq-server/tests/it_server/manual_agents/held_slot.rs
---

## Decided

Qualify a worker diagnostic change through the authenticated server receiver and the supervisor read. Preserve the original receipt when a newer receiver labels a cached unavailable result after losing its acknowledgment. Compare all evidence including recovery counters.

## Tried and ruled out

The worker installer suite was green while the production server decoder still rejected the worker's allowlisted reason. The mocked receiver accepted any shape. Adding the exact reason alone still lost reports containing new failure counters or the outer unavailable reason. Accepting the new shape still produced a 409 when an old receiver's reply was stored but the response was lost.

## Watch out

A legacy annotation can only decorate an originally absent reason. It gives no authority to change the evidence or release a slot. Keep the physical stop proof separate.

In the code: crates/aq-manual-sessions/src/diagnostics/held_slot/report.rs and crates/aq-manual-sessions/src/diagnostics/held_slot.rs. The paired regression is supervisor_held_slot_diagnosis_uses_the_enrolled_receiver_wire in crates/aq-server/tests/it_server/manual_agents/held_slot.rs. The worker side is the held_slot_diagnosis_v1 projection in packaging/service/worker-install-config.py.
