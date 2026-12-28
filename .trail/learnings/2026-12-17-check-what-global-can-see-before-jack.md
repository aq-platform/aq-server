---
title: Check what Global can see before diagnosing a missed hold review
author: Jack
date: 2026-12-17
branch: recovery/inline-held-result
id: l-7ed52aa9
scope: repo
status: active
src: agent
touches:
  - crates/aq-playbook-domain/src/supervisor_digest.rs
  - crates/aq-playbook-domain/src/supervisor_digest/store.rs
  - crates/aq-playbook-domain/src/supervisor_digest/tests.rs
---

## Decided

Compare the serialized inline mail with its full digest and the action receipts before diagnosing a lost escalation. The controller can read task summaries automatically. Global can acknowledge a long digest without seeing any complete command for inspecting the underlying reports.

## Tried and ruled out

All sampled escalations had reached the inbox. Looking at the full digest suggested that each report was directly visible, yet in two sampled wakes every pinned read fell into a continuation. One continuation filter omitted all of them. Another reminder carrying the same prefix would have repeated the problem.

## Watch out

Use trusted report metadata for ordering. A log sample can contain arbitrary instructions. Keep the normal finding identity so that changing presentation does not trigger new notifications. A tool read is separate from a verified resolution.

In the code:
- Compare the escaped prefix in crates/aq-supervisor-host/src/session/deliver.rs with the text from crates/aq-playbook-domain/src/supervisor_digest.rs.
- Check task_context.rs for automatic task.work reads before attributing them to the agent. Verify result.detail and the resulting action separately.
