# Release a dead node's work

The owner decision for Git workspaces gap B permits the global supervisor to
explicitly revoke a dead node through `worker.revoke`. Project supervisors,
workers and viewers cannot do this. There is no automatic timeout release.
The owner's existing revoke authority remains available.

From the global supervisor's command session, use:

```sh
aq worker revoke --machine desktop
```

Use `--machine node:<uuid>` for a legacy node without a service machine key.
Service machines must be revoked as a whole. The supervisor needs a current,
owner-approved supervisor lease (the `supervisor_full_access` build).

Every node in the target must have a recorded heartbeat strictly older than
five minutes. Recovery refuses `heartbeat_missing` or `node_still_live` when
that evidence is absent or too recent. Every held attempt needs its verified,
retained launch source export. Missing source returns `source_not_retained`.
Recorded graph or mailbox effects, or an unsettled result reconciliation,
return `unreconciled_effects`. Other attempts that cannot use the existing
revocation release path return `attempt_not_releasable`. Refusal rolls back
the entire recovery; claims and node credentials stay unchanged. Contention
returns `busy`; retry with a new operation ID after the competing work ends.

Recovery waits for already authorized worker transactions under the node
lock, fences further worker authorization by revoking the node, and uses the
existing lost-attempt and replacement release receipts. Ordinary selection
can then assign one successor; the original cannot reacquire its claim.

`dead_node_release_receipts` durably records the operation ID, authenticated
supervisor actor, target, heartbeat and revocation timestamps, policy, and
released attempt IDs. The confirmed action names this `dead_node_release`
receipt. Per-attempt `lost_attempt_releases` and
`profiled_replacement_releases` retain the stop, source and effect proof.
Replaying an operation returns its recorded result. A subsequent revoke with
a new operation ID records an empty release if no work remains.

The legacy `/api/workers/{id}/revoke` endpoint is reserved for the owner;
supervisors must use the supported command so its evidence gates and receipt
apply.
