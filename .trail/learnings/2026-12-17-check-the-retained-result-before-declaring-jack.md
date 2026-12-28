---
title: Check the retained result before declaring a released task ready
author: Jack
date: 2026-12-17
branch: recovery/retry-consent
cost: { minutes: 30, tokens: 68160 }
id: l-ad3523e8
scope: repo
status: active
src: agent
touches:
  - crates/aq-human-work/src/recovery.rs
  - crates/aq-human-work/src/recovery/hold.sql
  - crates/aq-playbook-domain/src/supervisor_digest.rs
  - crates/aq-server/src/agent_access/human/work.rs
  - crates/aq-server/src/profiled_execution/replacement.rs
  - crates/aq-server/src/profiled_execution/replacement/admission.rs
  - crates/aq-server/src/stall/followthrough/holds.sql
  - crates/aq-server/src/stall/followthrough/observe.rs
  - crates/aq-server/tests/it_native/native_offers/holds.rs
  - crates/aq-stall-ladder/src/followthrough/holds.rs
---

## Decided
Show the scheduler's live retry decision and let the existing hold review follow the exact returned report. Keep Graph candidate counts separate from what can actually run. In the benchmark incident the scheduler found the task more than a thousand times after a settings hold cleared. The prior approval had already been used for the run that produced the current result.

## Tried and ruled out
Persisting a second task hold would make the warning outlive the refusal. The stopped claim was already released. Recording consent on that predecessor does not cause another claim release to clear a hold. Treating the refusal as a budget problem would reset limits unnecessarily.

## Watch out
Passing a missing predecessor for a replacement skips the one-start lineage check. Passing an old one can instead trigger the stale-offer fence. Use one database snapshot and match the exact current report. A historical candidate is only a hint until revalidated. Do not let an older stale candidate hide the real cause.

In the code: crates/aq-server/src/profiled_execution/replacement/admission.rs, crates/aq-server/src/stall/followthrough/observe.rs and owner_retry_delivery_return_requires_another_single_start_authorization in crates/aq-server/tests/it_native/native_offers/holds.rs.
