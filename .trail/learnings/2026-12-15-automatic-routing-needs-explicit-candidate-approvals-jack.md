---
title: Automatic routing needs explicit candidate approvals and separate workspace evidence
author: Jack
date: 2026-12-15
branch: recovery/open-routing
cost: { minutes: 33, tokens: 224494 }
id: l-6e5c80ea
scope: repo
status: active
src: agent
touches:
  - crates/aq-profiles/README.md
  - crates/aq-profiles/src/roles/markdown.rs
  - crates/aq-profiles/src/roles/mod.rs
  - crates/aq-profiles/src/roles/tests/documents.rs
  - crates/aq-profiles/src/roles/tests/validation.rs
  - crates/aq-profiles/src/roles/validate/document_checks.rs
  - crates/aq-server/tests/common/profiled.rs
  - crates/aq-server/tests/it_access/role_settings/documents.rs
  - crates/aq-delivery/src/commands.rs
  - crates/aq-delivery/src/commands/checks.rs
---

## Decided
Attach risk and capabilities to each exact intelligence level candidate. Keep the automatic decision independent of harness brands. Recheck the task's grants and workspace when offering it. Roll out the compatible server first, then the approved profiles and matching routing family. Validate the previous family against the host for rollback.

## Tried and ruled out
A router could name a suitable harness in a saved example even when the level offered no matching candidate. The retained automatic list was only a hint. Making that list binding would also have stranded older decisions and treated old examples as authorization. Installing a new model cannot demonstrate its fitness for other efforts.

## Watch out
An edit to the offered harnesses changes the author's facts digest. Saving a level separately can trigger asynchronous authoring. When staging a reviewed family, validate it with the final offers and use the authored source restore path so restart reconciliation preserves it. A capability approval cannot add Git access or provision a service. A worker decision made for an older route must stay out of the current explanation.

In the code:
- crates/aq-server/src/role_settings.rs and routing.rs handle saved profile authoring.
- crates/aq-playbook-host/src/qualified_route.rs accepts the exact work.route 1.2.0 contract alongside legacy pins.
- crates/aq-server/src/profiled_execution/producer/compose.rs checks tool evidence before selection.
- crates/aq-server/src/routing/current_selection.sql ties a decision to the attempt and route sequence.
