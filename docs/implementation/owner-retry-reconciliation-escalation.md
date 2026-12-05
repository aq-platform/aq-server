# Owner retry evidence escalation (attempt 378f4aa1)

The reported attempt stopped, but Graph refused completion with
`graph_version_conflict` after edges changed. The code preserves this as a
terminal `held` settlement: `settle_after_record` never redispatches that stale
completion. `replacement_facts` only writes retention and effects proofs for
rework, platform interruption, or eligible publication recovery. A held Graph
version conflict satisfies none of these conditions. Consequently the exact
owner retry recovery can find the report but return unchanged facts on every
check, leaving `effects_unknown` and `source_not_retained`. This is a policy
eligibility gap, not evidence that the source was actually lost or effects
actually remained in flight. The conflict regression now asserts this behavior.

The existing retry intent expires after ten minutes or seven scheduled checks.
Its operation records `owner_retry_evidence_wait_expired`, and the intent retains
`wait_reason`, but the task projection previously selected only pending/unknown
operations. As soon as the refusal was recorded, the retry disappeared from the
task's reasons. Repeated approvals could therefore repeat the same wait without
a visible escalation.

The bounded path now surfaces that durable refusal as an `aq_operator`
escalation with the operation ID, predecessor and original evidence blocker.
It has no automatic next-check promise. Only the latest retry intent is shown,
and the expired escalation disappears when its predecessor no longer holds the
task. Deadline processing precedes user lookup, so an absent approving user
cannot prevent local expiry. The deadline is evaluated on the next due scheduler
check; it does not depend on Graph availability. Release/override receipts still
win under the existing operation lock.

Resolving a Graph conflict still requires review of the stopped result and its
source/effects evidence. This change does not turn a completion refusal into
rework or authorize a replacement without that evidence. The incident's live
rows and source store were not available in this sandbox; the diagnosis follows
the supplied incident facts and these repository paths, not a production replay.
