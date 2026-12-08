# Pickup finding waiter reconciliation

A finding now retains waiter identities separately from its current waiter list.
Every check refreshes that list from current task facts, removing completed,
canceled, running and granted tasks. Once the cause is settled, only ready and
unplaced tasks remain. An empty list resolves the finding immediately, including
before its next alert deadline. Remembered identities are still observed after
resolution; renewed readiness starts a new pickup window. Existing per-waiter
notice deduplication remains in force.

Stored ledgers without the identity map are migrated from their existing waiter
list during reconciliation. No database migration is required. Resolved findings
are watched while retained by the existing bounded ledger retention policy.

## Earlier fix and deployment evidence for PR review

Task `b4c5d6e7-0001-4f8a-9b0c-d1e2f3a4b5c6` is completed and its readiness,
source-settlement and deduplication changes are present in this checkout.
Deployment of that fix is **unverified**: the scoped task record and completion
comment do not identify the deployed server revision, and this sandbox has no
runtime deployment inspection command. Completion and source presence do not
establish deployment.

That task's completion comment explicitly records the remaining behavior:
"a finding whose dependents never become ready (for example a draft) stays in
\"verifying\" with no mail and is not resolved." Its tests covered held sources,
drafts, gates, other blockers and notice deduplication, rather than stale-list
removal, closure and renewed readiness after closure. It also classified a held
waiter without a start receipt as Waiting, rather than as placed.

The earlier source already refreshed known waiter states and resolved when all
were observed completed or picked up. Consequently, the reported Some(Waiting)
values for completed tasks cannot be attributed conclusively to this checkout
without the deployed revision and runtime observations. This follow-up removes
stale entries and resolves when no waiter is currently ready and unplaced,
including cancellation and granted attempts without start receipts.

Regression coverage is in `followthrough::tests::pickup` in `aq-stall-ladder`:
completed and running/granted waiters, a mixed list with only one ready waiter,
cancellation, restart, older stored ledgers, and refresh before alert deadlines.
PR-head CI and deployed behavior must be checked by the delivery pipeline; no
PR or deployment was created or changed in this sandbox.
