---
title: Keep independent review available when a failed attempt’s change ships elsewhere
author: Jack
date: 2026-12-17
branch: recovery/held-merge-review
id: l-45c54412
scope: repo
status: active
src: agent
touches:
  - crates/aq-server/src/profiled_execution/settlement/automatic/independent.rs
  - crates/aq-server/src/profiled_execution/receipt_inventory/comparison.rs
---

## Decided
Keep report identity, custody and proof of delivery separate. A failed process stays failed even when a later protected merge contains its commit. Reuse the existing supervised decision with current approvals and exact merge evidence. A read-only sibling still requires a matching grant.

## Tried and ruled out
Ordinary completion refuses failed reports. Previously, recording the merge also closed the independent review path. Releasing the claim manually would create a redispatch window. On a separate unchanged attempt all three envelope digests matched, yet comparison failed because the worker named its prepared Git lease and the server correctly omitted a push record.

## Watch out
Never credit an earlier commit as a new push. Recheck workspace approval on prepared sends. A playbook may refine a policy hold to a failed-process hold without changing the underlying report.

In the code: crates/aq-server/src/profiled_execution/settlement/automatic/independent.rs and receipt_inventory/comparison.rs. The PostgreSQL cases cover the protected merge and the unchanged checkout separately.
