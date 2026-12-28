# Awaiting checks list contract — version 1

Pinned consumer contract for aq-dashboard task 784d4cad-76d2-4e4b-8261-21bed6d78949.
Pin this file and `examples/awaiting-checks.json` at the delivered Git revision.

Both project task lists and all-project Work lists expose `state: "held"`
with `reason: {"code":"awaiting_checks","valid_until_ms":...}`. Render this
as awaiting checks. It is a server classification, not an inference from a
PR URL. Existing state filters, ordering and counts continue to count it as held.

The server requires a stopped, uncancelled attempt holding the task, its current
retained successful result, no landing/merge evidence, an open PR for the current
repository binding and head, and a fresh delivery observation that required checks
are pending (including queued and in-progress check runs). A missing required
check with no actual pending check is insufficient. Failed checks and closed or
merged PRs do not qualify. Workspace approval gates suppress the classification.

`merge_queued` takes precedence when the forge has confirmed queue membership,
even while checks run. No queue membership is inferred from pending checks;
`awaiting_checks` requires the latest observation to be a checks observation,
not a queue observation. These display facts never authorize enqueue or retry.

Observations normally expire within 60 seconds, capped by the delivery operation
deadline. `valid_until_ms` is an exclusive UTC epoch millisecond expiry. Clients
must stop displaying the reason at expiry and refresh. Stale, future, missing,
failed or unavailable evidence falls back to the ordinary readiness reason.
Omitted reason/code/expiry on older servers supplies no awaiting-checks evidence;
clients retain their existing held rendering. Unknown reason codes must retain
that fallback. No new readiness enum is introduced.
