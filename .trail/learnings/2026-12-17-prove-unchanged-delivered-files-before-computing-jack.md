---
title: Prove unchanged delivered files before computing binary patches
author: Jack
date: 2026-12-17
branch: recovery/verify-unchanged-paths
id: l-11a17ec8
scope: repo
status: active
src: agent
touches:
  - crates/aq-delivery/src/diff_patch/path_proof.rs
  - crates/aq-server/src/profiled_execution/settlement/publication/automatic_publish/ancestry.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/delivered_ancestry.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/delivered_ancestry/independent_delivery.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/delivered_ancestry/path_proof.rs
---

## Decided
A reviewer can verify an independently delivered change by comparing every changed path on the delivered and published commits. Exact object identity, mode and deletions are enough when the complete inventory survives. Keep ancestry, acceptance criteria, authority and CI evidence separate. Use the existing patch review when paths changed or the inventory is incomplete.

## Tried and ruled out
A protected vendor change updated two large compressed archives. The full patch query hit the Git command deadline on one read and its byte bound on another. The original server reported a generic protocol error. Increasing one limit would still leave the other. The complete name-status diff returned twelve paths in less than a second, and direct tree reads verified all twelve.

## Watch out
In the code: crates/aq-delivery/src/diff_patch/path_proof.rs previously required an original binary patch, although the existing proof uses commit IDs. The independent acceptance regression in delivered_ancestry checks negative cases with the patch unavailable. Truncation, missing replies and changed modes cannot prove unchanged paths. A path proof has no binary patch digest. Preserve the former handling of ordinary automatic delivery and explicit overlap decisions.
