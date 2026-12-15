---
title: Check the project’s result listener before paging pending delivery work
author: Jack
date: 2026-12-15
branch: recovery/scoped-playbooks
id: l-bf7bd1eb
scope: repo
status: active
src: agent
touches:
  - crates/aq-human-work/src/delivery.rs
  - crates/aq-playbook-domain/src/delivery_store.rs
  - crates/aq-playbook-domain/src/delivery_store/external_replays.rs
  - crates/aq-server/tests/it_playbook/playbook_delivery_document.rs
  - crates/aq-server/tests/it_playbook/playbook_environments.rs
  - crates/aq-server/tests/it_playbook/playbook_host9.rs
  - crates/aq-server/tests/it_playbook/playbook_host9/delivery/commands/read_recovery.rs
  - crates/aq-server/tests/it_playbook/playbook_host9/delivery/commands/read_recovery/calls.rs
  - crates/aq-server/tests/it_playbook/playbook_scoped_settings.rs
  - crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/playbook/external_merge/receipt_replay.rs
---

## Decided
Select pending results by project before paging because an unrelated project's backlog can fill the page while a project with an active delivery playbook never gets a turn. Use the same decision in the waiting indicator.
## Tried and ruled out
Checking the installation binding fails because reconciliation retires it even when healthy project activations exist. A successful library read or manual run can hide this failure. Checking whether any project has a binding would include projects where no delivery playbook listens.
## Watch out
Exercise automatic delivery and exact merge receipt replay with a second project assigned only routing. Keep installation fallback for a genuinely legacy namespace and retain superseded-attempt and owner-hold guards.

In the code:
- crates/aq-playbook-domain/src/delivery_store.rs
- crates/aq-human-work/src/delivery.rs
- crates/aq-server/tests/it_profiled/profiled_results/auto_settlement56/playbook/external_merge/receipt_replay.rs
