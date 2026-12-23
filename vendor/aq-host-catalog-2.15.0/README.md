# AQ host catalog 2.15.0

Catalog 2.14.0 with what a sealed self-healing playbook needs to ship and roll
AQ's own fixes, recover held work and ask the owner, and the two recovery
signals it reacts to (task 3924b7cf, follow-up of the self-healing operations
of task add07564).

## Added commands

All five are synchronous 1.0.0 mutations (no `accepted`, no completion):
they answer `requested {operation_id}` (`escalated {decision_id, revision}`
for `owner.escalate`) or `refused {reason, detail}`. Each needs its own
capability in the playbook's grant and an owner Setting under
`global.supervisor_limits` that is off by default and only the owner can
write:

| Command | Owner Setting (off by default) | Same as |
| --- | --- | --- |
| `server.deploy` | `playbook_server_deploy_enabled` and `server_deploy_enabled` | `server.deploy` |
| `worker.rollout.start` | `playbook_worker_rollout_enabled` and `server_deploy_enabled` | `worker.rollout.start` |
| `worker.slot.release` | `playbook_slot_release_enabled` | `worker.slot.release` (archives the slot's state) |
| `worker.slot.recover` | `playbook_slot_recover_enabled` | `worker.slot.recover` (from an `archive_id`) |
| `owner.escalate` | `playbook_owner_escalate_enabled` | `supervisor.owner_escalate` |

The host runs each as the namespace owner through the same server code as the
supervisor command, so every other check of that command still applies. The
playbook effect row is the receipt; server and worker operations record
`requested_via` `playbook`.

## Added events

- `aq.recovery.failure_signature` 1.0.0: one failure signature reached
  `repair_failure_count` episodes within `repair_failure_window_ms`; sent once
  per signature per window, with up to twelve evidence rows (node, slot,
  attempt, task, `archive_id`).
- `aq.recovery.no_progress` 1.0.0: one held slot or task hold made no progress
  for `repair_no_progress_ms` and is still current; sent once per episode.

A namespace of an older 2.x catalog that has `operation.get` takes exactly the
added contracts; every other contract of 2.14.0, and every 2.14.0 event, is
byte-identical. Fingerprint `sha256:699073c1bcf2ba3b7f5629cf8f963c6b34c748b8746608446474c37f12371d58`.

## Files

`registry.json`, `manifest.json`, `fixtures.json` and `notes.json` follow the
shape of catalog 2.14.0's. The aq-server tests
`aq_playbook_domain::host10::tests::catalog_2_15_0_fixtures_agree_with_its_registry`
and `aq_playbook_host` pin them byte for byte through
`vendor/aq-host-catalog-2.15.0-source.json`.
