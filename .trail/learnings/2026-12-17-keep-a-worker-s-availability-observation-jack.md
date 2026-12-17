---
title: "Keep a worker's availability observation from restarting fleet review"
author: Jack
date: 2026-12-17
branch: recovery/placement-observation
cost: { minutes: 41, tokens: 234890 }
id: l-d91ea18f
scope: repo
status: active
src: agent
touches:
  - crates/aq-server/src/profiled_execution/producer/compose.rs
  - crates/aq-server/src/profiled_execution/producer/workflow.rs
  - crates/aq-server/tests/it_native/native_offers/environments/hosted_workspace.rs
  - crates/aq-playbook-domain/src/placement_preflight.rs
---

## Decided
Use the existing fleet preflight as the authority on first placement. One worker may be unable to host a workspace even when the fleet would still reject the task for a more specific, persistent reason. A verifier needed a capability no image provided. Ineligible worker polls and the fleet scan kept rewriting one refusal in turn. The thirty-minute review window started over every time.

## Tried and ruled out
Freezing the timestamp through changing refusal payloads would also change freshness, retention and compare-and-swap behavior. A new timer is unnecessary for this case. Keep the local rejection in poll diagnostics instead.

## Watch out
The preflight excludes a task after any attempt, even an offer that was never granted. A fresh assessment by itself cannot identify first placement. Preserve existing observations for those successors and for server-wide missing prerequisites.

In the code: crates/aq-server/src/profiled_execution/producer/compose.rs and workflow.rs, crates/aq-playbook-domain/src/placement_preflight.rs and ineligible_hosted_polls_preserve_missing_capability_until_review.
