# Self-healing playbooks: host catalog commands and events

Host catalog 2.15.0 (task 3924b7cf) lets a sealed playbook do what the
self-healing runbooks did by hand: deploy the server, roll a worker revision,
free or recover a held slot, and ask the owner for a decision. It also sends
the two recovery signals those runbooks react to. The supervisor commands,
the host rollout and the recovery evidence come from the self-healing
operations (task add07564, [host control](host-control.md#published-image-deployment-and-worker-rollouts)).
The catalog itself is `vendor/aq-host-catalog-2.15.0` (its `README.md` and
`notes.json` describe every field).

Every host catalog namespace takes these contracts: catalog 2.2.0 and later,
including the delivery namespace (2.3.0). Authoring picks catalog 2.15.0 for a
source whose record names any of them, the same way it picks 2.11.0 for the
research commands.

## Commands

All five answer at once (no `accepted`, no completion event) with
`requested {operation_id}` (`escalated {decision_id, revision}` for
`owner.escalate`) or `refused {reason, detail}`. Branch on `reason`; `detail`
is the server's own message.

| Command | Input | Runs as | Refusal reasons |
| --- | --- | --- | --- |
| `server.deploy` | `commit` (40 hex), `reason` | `server.deploy` | `disabled`, `not_configured`, `in_progress`, `cooling_down`, `invalid_commit`, `not_on_main`, `fetch_failed`, `host_unavailable`, `invalid_request`, `conflict` |
| `worker.rollout.start` | `canary_node`, `revision` (40 hex), `reason` | `worker.rollout.start` | `disabled`, `not_configured`, `invalid_request`, `conflict` |
| `worker.slot.release` | `node`, `slot` | `worker.slot.release` (`slot_release_v1`) | `disabled`, `invalid_request`, `unknown_node`, `conflict` |
| `worker.slot.recover` | `node`, `slot`, `archive_id` | `worker.slot.recover` (`slot_recover_archive_v1`) | `disabled`, `invalid_request`, `unknown_node`, `conflict` |
| `owner.escalate` | `project`, `task` or null, `decision_id`, `revision`, `decision`, `choices`, `recommended_choice`, `rationale` or null | `supervisor.owner_escalate` | `disabled`, `invalid_request`, `conflict`, `unavailable` |

`worker.slot.release` is the archive command: the worker archives the held
slot's state instead of holding or retrying it, and the slot takes work again.
`worker.slot.recover` recovers retained work from a reconciliation archive,
named by the `archive_id` the recovery events carry.

### Authority

A command runs only when all of these hold, checked in this order:

1. The playbook's grant names the command's capability (its own name). Grants
   of any catalog 2.x namespace may name the five capabilities.
2. The owner turned on the command's Setting. Each is off by default and only
   the owner can write it (`OWNER_WRITE_KEYS`), so neither a supervisor nor a
   playbook can turn its own automation on:

   | Command | Setting |
   | --- | --- |
   | `server.deploy` | `global.supervisor_limits.playbook_server_deploy_enabled` |
   | `worker.rollout.start` | `global.supervisor_limits.playbook_worker_rollout_enabled` |
   | `worker.slot.release` | `global.supervisor_limits.playbook_slot_release_enabled` |
   | `worker.slot.recover` | `global.supervisor_limits.playbook_slot_recover_enabled` |
   | `owner.escalate` | `global.supervisor_limits.playbook_owner_escalate_enabled` |

   Off, the command is refused `disabled` and its `detail` names the Setting.
3. The namespace's owner is still an owner.
4. The supervisor command's own admission, unchanged: `server.deploy` and
   `worker.rollout.start` also need `server_deploy_enabled`, host control and
   (for the rollout) the host's `worker_rollout_enabled`; one operation is open
   at a time and the cool-down applies; a slot release needs a slot the worker
   reports held; a recovery needs an enrolled worker.

### Audit receipts

The playbook effect row (`playbook_effects`, status `requested`, `escalated`
or `refused`, with the answer as its receipt) is the playbook's receipt. It
commits under the intent's stable operation id, which is also the id of the
server operation (`server_operations`), the rollout (`worker_rollouts`) or the
worker job (`worker_diagnostic_jobs`). Server operations and rollouts record
`requested_by` (the namespace owner) and `requested_via` `playbook`; a refused
deploy is a `server_operations` row like the owner's. A dispatch that lost its
answer runs the effect again under the same id and gets the same answer.

## Events

Both are sent by the playbook driver from `recovery_failure_evidence`, the
recovery observations `recovery_repairs` keeps, to every host catalog
namespace. `playbook_recovery_signals` records what each namespace sent.

### `aq.recovery.failure_signature` 1.0.0

A signature reached the repair threshold: at least `repair_failure_count`
episodes first seen within `repair_failure_window_ms`. Sent once per
signature per window.

| Field | Meaning |
| --- | --- |
| `signature` | `<code>: <cause>`, the cause normalized with attempt and node ids removed |
| `code` | The worker's hold code, or `task_hold` for a stalled task hold |
| `cause` | The normalized cause |
| `episodes` | Distinct episodes in the window |
| `first_seen_ms`, `last_seen_ms` | The oldest first sighting and the newest last sighting |
| `repair_task` | The repair task AQ filed for the signature, or null |
| `evidence` | Up to 12 rows, newest first: `episode`, `node`, `slot`, `attempt`, `task`, `archive_id`, `first_seen_ms`, `last_seen_ms` (null where not known) |

### `aq.recovery.no_progress` 1.0.0

One episode (a held slot on one boot, an archive, an attempt or a task hold)
was first seen at least `repair_no_progress_ms` ago and was seen again within
the slot report freshness window (60 s). Sent once per episode.

Fields: `episode`, `signature`, `code`, `cause`, `since_ms`, `last_seen_ms`,
`node`, `slot`, `attempt`, `task`, `archive_id` and `repair_task`, each as in
the table above (null where not known).

## Runbook assumptions (task 539fa4f2), confirmed or corrected

The self-healing runbooks of task 539fa4f2 were written before these
contracts existed. Checked against the code of this change:

- **Setting names.** Confirmed: `global.supervisor_limits.server_deploy_enabled`
  and `global.supervisor_limits.server_restart_enabled` are owner-write
  switches, off by default (`0`/`1`, not booleans). The dashboard and the
  command descriptions call the same fields `supervisor.<field>`. Corrected:
  a playbook needs its own `playbook_*_enabled` Setting as well (table above);
  `server_deploy_enabled` alone lets only the owner and the global supervisor
  deploy. There is no playbook restart command.
- **`result_review_window_ms`.** Confirmed under `global.swarm.limits`
  (`global.swarm.limits.result_review_window_ms`): the routing score lookback
  for result reviews. Null (absent) means 30 days, `0` disables it. It is not
  a supervisor or repair Setting.
- **`repair_*`.** All are fields of `global.supervisor_limits`:
  `repair_project` (the AQ project repair tasks are filed in; none files no
  task, though the evidence and these events still flow) and
  `repair_workspace_projects` (up to 16 sibling projects the repair agent
  writes, each with a preauthorized write policy) are owner-write;
  `repair_failure_count` (default 2), `repair_failure_window_ms` (default
  30 min), `repair_no_progress_ms` (default 30 min), `repair_tasks_per_tick`
  (default 8) and `repair_evidence_rows` (default 12, at most 12) are not
  owner-write, so the global supervisor may tune them. The count is of
  distinct episodes, not of retries of one episode.
- **`archive_id`.** The id of the reconciliation archive a worker made when a
  slot's recovery was exhausted. The worker reports it in `slot_availability.recovery_incidents`; AQ keeps it
  in `recovery_failure_evidence.archive_id` and sends it in both events. Pass
  it, with the archive's original `node` and `slot`, to `worker.slot.recover`
  after the fix is rolled. It is not a task, attempt or result id.
