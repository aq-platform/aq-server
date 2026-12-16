---
title: Keep playbook compilation separate from the rights of a running project
author: Jack
date: 2026-12-15
branch: recovery/scoped-playbooks
cost: { minutes: 30, tokens: 68160 }
id: l-31c59fdf
scope: repo
status: active
src: agent
touches:
  - crates/aq-playbook-authoring/src/scoped_activations.rs
  - crates/aq-server/src/playbooks/driver/scoped.rs
  - crates/aq-server/src/playbooks/service/grants.rs
---

## Decided
The scoped compiler must see every command the host offers. Derive execution rights from the sealed parent, children and their selected dependencies for the actual project. Leave grants pinned to runs that already started when a later compile or assignment takes effect. An explicit revocation must still block use.

## Tried and ruled out
Reusing the legacy grant on a source looks convenient, but its capability list is now the whole compiler catalog. Issuing it during compile could both expand access and revoke the live grant before a human answered a regression question. Issuing one grant per publication also breaks idempotent replays after a restart.

## Watch out
A correct project activation can pass a pure engine test and fail the first host call if the grant actor parser accepts only the old scope. Verify the caller project and workspace against the retained grant after parsing. An unassigned book can have a manual entry without receiving any event.

In the code: Follow library::engine_record through scoped_activations::required and Driver::project_authority. Run the scoped it_access messaging::playbook_runs tests against PostgreSQL.
