---
title: Check the merge-group base before attributing a retry failure to migration numbering
author: Jack
date: 2026-12-06
branch: ops/431-retry-compat
id: l-646a0344
scope: repo
status: active
src: agent
touches:
  - crates/aq-server/src/profiled_execution/local_integration.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/local_integration.rs
  - crates/aq-server/tests/it_native/native_offers/ancestry.rs
---

## Decided
Compare an AQ Server pull request's last run on published main with the run that included earlier queue entries. If the two failures differ, reproduce each on its own base. Record the named test and group commit before asking delivery to retry.

## Tried and ruled out
The focused retained-publication SQL checks passed, and one group failed immediately because two queued branches added the same migration number. Renumbering on a speculative merge fixed the catalog but would not have fixed the earlier main-only group: it independently failed a native sibling fresh retry with HTTP 202. That fixture deliberately models a stopped predecessor with no report head. A retained result whose head index is inconsistent needs different treatment during release.

## Watch out
In the code: crates/aq-server/tests/it_native/native_offers/ancestry.rs exercises this path through the owner operation and its replay. The narrower it_profiled/local_integration cases cover a different path. A following clean PR can retain the discarded queue base and have no group head after the failing entry leaves. Confirm the new group actually exists when re-enqueueing it.
