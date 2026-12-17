---
title: A retry can hit its attempt limit and delivery hold together
author: Jack
date: 2026-12-17
branch: recovery/held-input
cost: { minutes: 30, tokens: 68160 }
id: l-83cb6a88
scope: repo
status: active
src: agent
touches:
  - crates/aq-server/src/profiled_execution/replacement.rs
  - crates/aq-server/src/profiled_execution/settlement/automatic/blocked_unchanged.rs
  - crates/aq-server/src/profiled_execution/policy_retry.rs
  - crates/aq-delivery/src/git_grant.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/playbook/owner_retry/failed_checkpoint.rs
---

## Decided
When verifying a checkout for a retry, check delivery custody separately from the budget that the authorized retry must override. Keep the same operation, task and predecessor throughout.

## Tried and ruled out
Expecting the scheduler to return the delivery hold looked safe with a single attempt. Replaying a blocked checkout after two prior pushes produced a custody mismatch even though Git agreed. The scheduler evaluates attempt limits first. Changing the task's budget or ignoring the failed result would hide the cause.

## Watch out
Only retry authority can reset a budget. A matching branch on its own cannot do that. Recheck under the release lock so any change rolls back the override. Include prior release facts and offer order in test histories, or an unknown history will mask the budget assessment.

In the code: aq-server profiled_execution/replacement.rs and settlement/automatic/blocked_unchanged.rs, aq-delivery git_grant::held_gate. Run the inherited_checkout cases in it_profiled.
