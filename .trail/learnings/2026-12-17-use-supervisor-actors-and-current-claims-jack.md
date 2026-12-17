---
title: Use supervisor actors and current claims when deciding what needs attention
author: Jack
date: 2026-12-17
branch: recovery/live-digest
cost: { minutes: 35, tokens: 202058 }
id: l-2d0c68d5
scope: repo
status: active
src: agent
touches:
  - crates/aq-playbook-domain/src/supervisor_digest/store.rs
  - crates/aq-playbook-domain/src/supervisor_digest.rs
---

## Decided
Read command activity by supervisor actor. Keep a step failure visible unless its request names the exact task and attempt whose claim has ended. Put live holds first in the message, keeping finding identity stable.

## Tried and ruled out
Pinned result links alone did not help. Global read the holds but investigated four apparently silent supervisors, then dismissed the report as historical. A same-snapshot comparison matched commands for zero of eight supervisors by session and all eight by actor. Of 39 repeated failure groups, 38 belonged to released attempts. A task-level check alone would bring old failures back when the task gets a new claim.

## Watch out
The receipt that a digest was read proves delivery only. Check subsequent action. Preserve unscoped failures, including non-delivery judgments. Do not remove audit rows or infer that a released attempt completed its task.

In the code: crates/aq-playbook-domain/src/supervisor_digest/store.rs uses the identity in the supervisor_actions view. The PostgreSQL regression gives the same task a replacement claim.
