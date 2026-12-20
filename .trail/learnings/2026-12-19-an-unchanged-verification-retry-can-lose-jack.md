---
title: An unchanged verification retry can lose the commit already proven by its first run
author: Jack
date: 2026-12-19
branch: fix/retain-unchanged-return
cost: { minutes: 1, tokens: 0 }
id: l-ae464368
scope: repo
status: active
src: agent
touches:
  - crates/aq-delivery/src/git_grant/unchanged.rs
  - crates/aq-delivery/src/retained_publication.rs
  - crates/aq-server/src/playbooks/host_adapters/assess.rs
  - crates/aq-server/tests/it_profiled/profiled_results/pushed_ref.rs
---

## Decided
Check the worker’s full report, the exact text the reviewer received and the Git grant separately. When a read-only verification is returned, the next attempt may inherit its own previously verified base. A matching live task ref and a confirmed return of that same base can establish the unchanged source again. Preserve the previous report and all evidence of which attempt owned each change.

## Tried and ruled out
The first assessment missed the last finding because the conclusion was clipped. The next successful attempt stopped before assessment. It had no acknowledged source head, even though the previous result, the current launch base and the current lease named the same commit. Repeating the tests or adjusting the prompt again would leave the second problem intact. An arbitrary pre-existing branch at the base still needs evidence of how it got there.

## Watch out
The delivery UI can show the same hold for both cases. An unchanged push can complete without transmitting Git objects. Check for a positive source confirmation for that exact report. A read-only judgment from a prior attempt does not publish a branch.

In the code: compare delivery_git_grants, delivery_pushed_results, delivery_result_facts and the work.read receipt by attempt. The first symptom is a truncated facts.conclusion. The second is an empty facts.head with outcome success. Check aq-delivery git_grant/unchanged.rs and the pushed_ref integration tests.
