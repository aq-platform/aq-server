---
title: Scoped routing and delivery share a producer but only delivery carries a result
author: Jack
date: 2026-12-19
branch: fix/judge-complete-result
cost: { minutes: 26, tokens: 148715 }
id: l-444fd4b2
scope: repo
status: active
src: agent
touches:
  - crates/aq-playbook-domain/src/delivery_runs.rs
  - crates/aq-server/src/playbooks/host_adapters/assess.rs
  - crates/aq-server/tests/it_playbook/playbook_host9.rs
  - crates/aq-server/tests/it_playbook/playbook_host9/delivery/judgment.rs
---

## Decided
When enriching a judgment with the original worker report, resolve only an event receipt that carries a delivery result. The existing refusal for an event without a trusted delivery origin preserves the sealed context for routing. Check routing across projects with the scoped release features enabled alongside any new delivery test.

## Tried and ruled out
The default playbook suite and the targeted scoped report test both passed. The scoped routing test failed during the ask step with operation_unknown. The same failure reproduced in isolation. More polling would not help. Scoped routing records the run in the same outbox and under the same producer as delivery. Selecting a missing JSON key there returned SQL NULL, which failed to decode before the host could make a judgment.

## Watch out
Manual tests and unscoped fixtures can miss this because their receipts do not have the same runs field. Keep the full report bound to its exact attempt, subject and revision.

In the code: crates/aq-playbook-domain/src/delivery_runs.rs origin, crates/aq-server/src/playbooks/host_adapters/assess.rs expand_conclusion and the it_playbook tests scoped_authority_follows_the_event_outside_the_namespace_project and only_the_result_events_exact_conclusion_expands_for_judgment. Run with project_environments,supervisor_full_access,provider_records,scoped_playbooks.
