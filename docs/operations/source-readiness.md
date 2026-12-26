# Source observation readiness recovery

A task can fail source admission before its first attempt. In particular,
`source_exports::reserve_with_observation` refuses when every Git bulk-export
slot is busy, **before** retaining the proposal or reserving quota. Previously
this returned `UpdatesUnavailable`, which `producer::workflow::export_error`
flattened to `source_observation/export_unavailable`. An empty
`source.exports.show` inventory is consistent with this path: no export exists.
Other transient export errors shared that generic classification, so the old
persisted row alone cannot prove which underlying error occurred.

The diagnostic was sticky because `offer_waits` only revisited
`delivery_ancestry_wait`; composition deliberately keeps source refusals until
publication. No worker, Graph revision change or retry could clear that source
hold through the recurring sweep, and ordinary `task.retry` refused a first
attempt with `task_has_no_attempt`. This explains both the older a206 hold
(22:09:23Z) and the same hold immediately on creation of 6bb00370 (22:21:51Z).

Bulk-slot refusals now record `export_capacity_busy`, explicitly stating that
no reservation was made. Both legacy and new source failures enter the existing
one-second housekeeping sweep, which scans eight persisted waits per page.
Automatic re-observation is due after 30 seconds. Configured-source checks have a
15-second I/O ceiling; export-retention probes use the configured Git deadline,
capped at 20 seconds. A complete cursor pass is finite because refusal
retention bounds the row count. For N source waits, a pass has at most
`ceil(N / 8) + 1` ticks, with at most 160 seconds of source I/O per full page.
The revisit delay includes the 30-second minimum age, that cursor pass, and
other housekeeping work. Database or dependency outages can defer progress.

The recheck reads the configured commit and its retention handle through the
existing source reader. Named refs use the normal main follower. Success removes
only the matching diagnostic; a failed recheck replaces it with a typed current
reason and timestamp, even when the reason is unchanged. A concurrent different
refusal is preserved. This grants no launch authority: offer publication still
checks the exact task, binding, retained base, ancestry and export.

A `retention_inspection_unavailable` hold instead names the exact exported
transfer in `git_operation_id` (also its retention handle). Reading the configured
ref cannot clear it. The sweep probes that handle without reserving or exporting
bytes and keeps assembly parked until the probe succeeds. The orphan reaper can
release its unused quota once, but failed probes cannot re-reserve it every hour.
An explicit owner `task.retry` requests one full assembly recheck even if a reaped
transfer handle can no longer recover; ordinary source and retention verification
still apply before publication. See the [incident evidence](../implementation/retained-source-inspection-timeout.md).

An authorized supervisor can request an immediate re-observation with the
supported `task.retry` command, using `project_id`, `task_id`,
`expected_version`, and a fresh `operation_id`. It works before any attempt
exists. A confirmed receipt means the recheck ran; inspect task readiness for a
remaining reason. Reusing the operation ID replays the journaled receipt and
does not clear a subsequent failure. Existing owner approval rules still apply.

Neither re-observation nor retry allocates, releases or reconciles an export.
Export quota, reservation ownership, staging limits and orphan age are unchanged.
Deploying this change enables automatic recovery of the incident tasks; this
source change does not itself mutate those live tasks.
