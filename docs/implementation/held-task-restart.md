# Held tasks after restart (0890c907)

The task thread identifies S8 (`a1c4e7f0-0430-4001-8000-000000000008`):
its policy hold expired at 15:04:31Z before attempt
`25746696-af68-54b7-87c1-ad3abd0667f4`. It also reports repeated
`returns_exhausted` holds on `fb0874d5-8b1a-51d8-bd8d-1af15c77a457`.
The earlier investigation in that thread found an explicit owner override
before fb0874d5's 15:04:44Z recovery; that recovery must remain allowed.

`Service::expire_hold` in `crates/aq-server/src/playbooks/triggers.rs` drives
two automatic release paths:

- `delivery_decisions::expire_hold` issues `work.return`, permitting another
  attempt. It now excludes policy, returns-exhausted and other owner-gated
  delivery decisions.
- `release_stopped` calls `profiled_execution::disposition::expire`, which
  abandons a stopped attempt and permits a new lineage with fresh budgets.
  It now excludes owner-gated task and result holds, including a recheck
  before abandonment. Explicit owner abandonment remains available.

The persisted restart watch delays expiry; it does not make a hold permanent.
Previously, expiry could return a result, create another attempt, and record a
new hold with a new start time. An unsuccessful expiry also updates
`delivery_decisions.decided_at_ms` to defer its next check. Excluding owner-gated
holds from both selection and that update prevents these automatic resets.
Repeated `work.hold` observations already preserve the first decision's timestamp
in `delivery_decisions::record`.

`an_owner_gated_hold_survives_restarts_and_never_returns_its_task` checks short
restarts, long outages, repeated observations and multiple expiry intervals. It
asserts the original `decided_at_ms` survives every observation and sweep, no
return occurs, and explicit `work.return` still works. This is a service fixture;
it does not start a real worker process.
`hold_expiry_never_releases_a_task_under_an_owner_gated_hold` also checks that
reobserving the task preserves its current hold, including `held_at`, through
successive stopped-attempt expiry passes.

## Merge-group failure evidence

[Run 48587578808](https://github.com/aq-platform/aq-server/actions/runs/48587578808/job/149298484061)
retained artifact `distributed-recovery` (16425363484). Its `evidence.json`
records 18 passed cases, then `old-binary-current-journal-refusal` fails waiting
for a durable result. The driver log reports exit code 2 and:

```text
error: guardian unavailable; stopped writers not proven: Resource temporarily unavailable (os error 11)
```

`failure.traceback.log` locates the failure at `case_old_binary`'s initial
`stopped_result`, before building or running the historical worker. The pinned
worker candidate matches this checkout. Its `fixture.rs` guardian status query
propagates this error when neither control nor a settled-state read provides
stop proof. This evidence does not identify a hold-guard refusal. The standalone
worker archive was not modified to address this worker-side failure. Local matrix
reproduction requires Docker, which is absent in this sandbox.
