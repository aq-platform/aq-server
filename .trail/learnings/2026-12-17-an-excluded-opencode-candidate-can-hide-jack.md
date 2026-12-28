---
title: An excluded OpenCode candidate can hide a real capacity wait
author: Jack
date: 2026-12-17
branch: recovery/node-refusal
id: l-ec22689e
scope: repo
status: active
src: agent
touches:
  - crates/aq-routing/src/balancing.rs
  - crates/aq-selection/src/candidate_core/ranking.rs
  - crates/aq-server/src/agent_access/human/work.rs
  - crates/aq-server/src/profiled_execution/producer/workflow.rs
  - crates/aq-server/tests/it_native/native_offers/routed.rs
  - protocol/human-graph/v1/schema.json
---

## Decided
Use the scheduler's active capacity wait when it is blocking the selected route. Keep a worker's missing OpenCode model in poll diagnostics. Before assigning it to the task, check whether the route permits that candidate. A permitted OpenCode failure still needs its node, provider and model in Work.

## Tried and ruled out
Two tasks on Codex routes appeared to require a local model. The latest refusal alternated with a workspace observation hundreds of times while both provider slots were busy. The node had examined all candidates, including one the owner had excluded. Both jobs started on their existing routes. Removing the whole node skip would let some unrouted jobs fail the poll and charge successors for a selection failure. Only fixing the writer also missed older rows.

## Watch out
Unavailable candidates may have a placeholder harness in their trace. The inventory reason identifies OpenCode. Test both a full cell and a poll with no admission wait, then verify pickup when capacity returns. The original Work schema also rejected a legitimate typed OpenCode observation.

In the code: crates/aq-server/src/profiled_execution/producer/workflow.rs, crates/aq-server/src/agent_access/human/work.rs, crates/aq-server/tests/it_native/native_offers/routed.rs, protocol/human-graph/v1/schema.json. Run the native_offers::routed::provider_capacity tests with the production features.
