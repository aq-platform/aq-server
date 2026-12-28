---
title: A brief gap between holds can leave two supervisors checking one pickup
author: Jack
date: 2026-12-17
branch: recovery/hold-followup
id: l-0a0fd135
scope: repo
status: active
src: agent
touches:
  - crates/aq-stall-ladder/src/followthrough.rs
  - crates/aq-stall-ladder/src/followthrough/holds.rs
  - crates/aq-stall-ladder/src/followthrough/tests.rs
  - crates/aq-stall-ladder/src/followthrough/tests/model.rs
---

## Decided
When a protected hold replaces another on the same task, the current review group owns the pickup check. Carry the downstream identities even if the dependency edges have disappeared. An escalation transfers ownership through verification, including after loading a ledger that still names the project.

## Tried and ruled out
Direct replacement passed. A single observation without a hold moved the earlier cause into verification. Replacing it after that gap yielded two overdue alerts on the same ready task. Simply grouping the earlier review silenced one alert but also erased an independent downstream pickup watch. A separate regression found a first escalation addressed to Global whose message and stored owner still named Project. Looking only at the digest hid this because it already inferred Global from the status.

## Watch out
Check both the destination and the stored actor. Assert the surviving finding and the downstream supervisor's notification after a restart. An offer or a Ready state cannot prove pickup.

In the code: crates/aq-stall-ladder/src/followthrough.rs, crates/aq-stall-ladder/src/followthrough/holds.rs, crates/aq-stall-ladder/src/followthrough/tests/model.rs. Run cargo test --locked -p aq-stall-ladder --lib followthrough::tests::model.
