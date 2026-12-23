# Stopped attempts without a final message

Task b836a1ab-d6cd-4855-a3ff-c0a94df9c6fd.

## Cause

A native Stopped receipt proves physical stop, not a successful harness result.
`stopped::record` finishes execution authority before the worker copies, commits,
pushes and confirms stopped source. No result means the result-driven settlement
evaluations and auto-settlements do not run. Their empty lists do not show whether
the independent stopped-attempt sweep ran: inspect `stopped_settlement` instead.

In the pinned worker source (`vendor/worker-candidate.json`),
`native/runner/codex/running.rs::report_stopped` marks the slot finishing before
sending Stopped. The slot stays held until source retention and terminal
confirmation finish. Retention failure returns before `complete_report` posts
the best-effort final-message comment. A retained-identity terminal confirmation
requires the server's hot retention already to be retained. The server's stopped
settler previously waited for slot freedom, a 30-minute report grace period, or
execution deadline expiry before inspecting custody or reconciling effects.
Thus a failed retention/confirmation path could keep both sides waiting even on
a live worker with an unchanged boot. A worker restart is not required.

There was a second progress hazard: the settler rolled back its first transaction
before reading aq-git and only reconciled effects in the second transaction.
The sweep allows 8 seconds per attempt, while an aq-git read can take longer.
Cancellation during that read discarded all progress, leaving no settlement row.

PR1059 addresses channel credential re-adoption, not these settlement dependencies.
A lost channel command/final claim still leaves a valid stop that needs this owner.
The worker monitor can stop without a final claim on natural process exit,
execution expiry, cancellation, or a monitoring error. A live heartbeat proves
none of those absent. A terminal upload `503 database_busy` is telemetry refusal,
not execution-stop authority: it cannot by itself establish why a harness ended.
The task's observations establish lost commands for the first three attempts;
worker stop-cause/permit and retention logs are still needed to attribute the
last two exact process stops. No live-worker logs are available in this sandbox;
they have been requested from the supervisor. The archive is code-path evidence,
not verification of the binaries deployed as worker build 32d0684c.

## Change

A verified stop now triggers the independent sweep immediately. It commits ledger
reconciliation and a typed source-inspection explanation before remote Git I/O.
A remote timeout therefore cannot erase effects progress. Checkpoints, pushed
result heads and central task branches can establish custody while a slot remains
held. Missing source before the existing grace/deadline/freed-slot boundary does
not fall back to the input export or give up an owed push: it records
`stopped_source_recovery_required` and the supported worker recovery command.
Existing later fallback semantics are unchanged. Claims are not released, results
are not invented and no task is retried, abandoned or disposed by this change.

## Recovery after deployment

Affected attempt/task prefixes:

| Attempt | Task |
| --- | --- |
| 50d73a43 | 895362f1 |
| b3e884ce | dde1c08d |
| ec65e753 | 3924b7cf |
| f743d96e | 7fd372a2 |
| 10d8fee0 | 72b8d979 |

The sweep is automatic and restart-safe; no manual SQL or result submission is
required. After deployment, inspect each full attempt ID with `attempt.show`.
If central source is already pushed, the sweep records effects `quiescent` and
retention `retained`. If `stopped_source_recovery_required` remains, the operator
runs on that attempt's assigned worker, using its existing configuration files:

```sh
aq-worker --config /path/to/worker.toml reconcile-native \
  --native-config /path/to/native.json --attempt-id FULL_ATTEMPT_UUID
```

Resolve the command's specific retention quota or service refusal, then replay
that same command for the same attempt. This recovers its retained work and
replays pending acknowledgements; it does not start replacement work. Use full
UUIDs resolved from `attempt.show`, not the abbreviated IDs above. Preserve local
sandboxes and worktrees. Do not use retry, abandon, dispose or sandbox release
while recovery is pending (the owner's decision fdf09f76).

After recovery, the next sweep page reads custody again. Check
`stopped_settlement.evidence`, `effects`, `retention` and replacement blockers.
In-flight ledger operations still belong to their dispatch owners; an unknown
outcome is recorded as unrecoverable, never re-dispatched as a successor effect.
Actual settlement of these five production attempts remains a deployment check.

## Regression scope

The server integration tests reproduce the missing-result boundary after lost
worker commands, then a recovery push with no new worker submission; they do not
run a physical worker re-adoption. A separate test exhausts the terminal-upload
pool and observes a real `database_busy` HTTP refusal before sweeping the stop.
Both finish at quiescent effects and retained central source without advancing
the execution/report grace clock. Native slot tests also verify that local source
stays protected while held and settles when the slot is freed or deadline expires.
