# dashboard-read-1

This is the implemented read-only subset: authenticated bootstrap, overview,
grouped search, provider-account quota, session list/detail and owner-only
configured projects. Capability versions are
`1`; the envelope and contract profile version are `dashboard-read-1`.

Generate `schema.json` with `cargo run -p aq-server --example dashboard_contract
--offline`; add `-- --check` for drift verification. Fixtures are sanitized,
synthetic owned SQL projection responses, never evidence of a native process.

Session identities are historical immutable bindings. Overview counts come from
bounded owner observations; missing owners produce unknown counts and explicit
partial coverage. `needs_you` counts the returned attention items (owner
decision 2026-12-09): pending review decisions, open owner questions (kind `question`, see "Needs you" below), and workers that
have deferred sandbox admission for longer than the Settings value `node-limits`
`admission_deferral_attention_ms` (kind `sandbox_admission_deferred`). Failed
results, failed internal work, blocked tasks, offline workers and uncertain
operations are not attention entries and do not count. They stay on their own
reads: results, internal work runs, Work, `/api/workers` and operations, and the
envelope's `pending_operations` still names uncertain operations. `needs_you` is
unknown while the decision owner is unavailable and estimated while a source
of the list (attempts and workers, reviews, questions) is partial or unavailable.
The envelope is partial while any source is. `recent_outcomes` holds the newest
25 results; older ones do not make its `results` source partial, only its total
estimated. The decision count alone is the `reviews` source total.
Session activity remains unknown until its owning projection
is connected. Authorization
revision is a decimal cache partition derived from current role and a bounded
visibility set, not a database revision. A changed partition refuses cursor
reuse. Snapshot membership expires after 30 seconds and never grants inspection:
each page reloads current rows and ACLs, then checks the current partition again.
The sessions `total` counts the snapshot's authorized members: `exact` when every
member projected, `estimated` when some were skipped as no longer visible, and
`unknown` when membership was truncated. Each summary carries optional
`last_output_at`, the last terminal output the relay recorded. Output is not
progress: repaints and heartbeats also advance it, and last-progress time is not
projected yet. Session detail `permissions` lists `session.inspect` and, for an
owner of a session with an unrevoked launch binding, `session.message.send` (see
`dashboard-actions-1`). At most 256 members, 100 items per
page, 64 cached snapshots, four per principal and four concurrent reads are
admitted. Each SQL statement and lock wait is bounded; common authority locks
are released per item. Responses are bounded to 1 MiB. The separate `dashboard-actions-1` contract
mounts admission and lookup, with no production kinds enabled. The disabled
`dashboard.actions` capability declares operation retention metadata.

All-authorized scope omits `scope`; project scope uses `scope=project:{uuid}`.
Opaque cursors are process-local authenticated ciphertext. A restart, expiry,
changed scope/limit or invalid token returns 410 `cursor_restart_required` and
requires a fresh list; authorization changes
return 403. No source paths, credentials, tokens or launch manifests are projected.

`python3 protocol/dashboard-read/v1/check.py` validates the five prior read
fixtures plus G4 aggregate/search/quota cases using the development `jsonschema`
package. The route integration test
can deliberately replace fixtures with `AQ_DASHBOARD_WRITE_FIXTURES=1`; normal
checks never rewrite them. Fixtures contain random synthetic UUIDs from their
retained test execution. They are shape examples, not stable resource handles.

Session rows optionally include `lifecycle: {started_at, stopped_at}` from the
immutable authenticated worker receipt pair. Both times are nullable. The lookup
is one indexed join inside the same exact-session inspection transaction; only
recorded timestamps leave the daemon, never proof bodies or machine credentials.
This historical evidence does not change `observation.state`, process freshness,
terminal capability or task completion. `execution_authority` is the separate
central state. Older responses may omit lifecycle; an object with both times null
means this implemented projection has received no worker reports. Native facts
queued only on worker disk appear only after their owning handlers admit them.

Session rows carry `observation`, decided from the attempt's observation ledger
with the stall ladder's own two windows (its grace and its evidence window), so a
read and the ladder agree. `state` is one of:

| `state` | Rule, first match wins | `reason` |
| --- | --- | --- |
| `ended` | the attempt's status is finished, declined or never granted | absent |
| `unknown` | no observation source was enrolled and no event recorded | `no_observation_source` |
| `awaiting` | a source is enrolled and no event has been recorded yet | absent |
| `stale` | the last event is older than the ladder's grace | `no_observation_within_grace` |
| `working` | an event counted as progress within the ladder's evidence window | absent |
| `quiet` | events arrive, none counted as progress within that window | `no_progress_within_evidence_window` |

`last_observation_at` and `last_progress_at` are the times the server recorded
the attempt's last event and its last progress event; each is absent when there
is none. `observed_at` and `fresh_until` are when the server decided the state
and until when to trust it. `reason`, `last_observation_at` and
`last_progress_at` are additive optional fields. The session list reads these
facts for its whole page in one query.

The lifecycle columns reuse the existing authorized offer lookup; they add no
query roundtrip. The existing bounded list still performs per-session authority
and ACL reads. A warmed one-session fixture sampled five full human detail reads
at 11.50–13.17 ms (median 12.50 ms). Its receipt/offer join used the three primary-key
indexes, one row, and 0.167 ms SQL execution. These local shared-host samples are
not a fleet-scale benchmark or a 500-agent operating envelope.

Session detail optionally includes `observation_binding`, the exact lifecycle
binding from the already verified and authorized retained profiled offer. Its
project, task, lineage, attempt, attempt generation, and full session identity
pin the independently fetched observation usage view. Protocol binding generation
fields remain JSON integers; the existing summary session identity retains its
decimal strings. Legacy/missing/null binding means usage cannot be pinned. No
extra query, usage-derived identity, active-process fact or execution permission
is introduced. Session list rows do not gain this field.

`session.usage.read@1` advertises the actual mounted human observation usage API
when current session visibility can be represented within the dashboard bound.
Each GET `/api/observations/sessions/{attempt_id}/usage` still enforces current
Owner or exact, unexpired Viewer inspection ACL. The unchanged version 1 body
and strict schema live in `crates/aq-observation-api/artifacts/usage.schema.json`.
Revision 0 and null last-recorded time mean no projection; counter unknown values
must not become zero. Known category subtotals may overlap and remain partial
when counters are unknown. Costs are unknown/not_reported; session usage does
not establish provider account quota, invoice cost, or fleet-wide totals.

G4 examples include `provider-usage-{empty,nonempty,partial,stale,unknown}.json`,
`overview-{empty,nonempty,partial,unknown}.json` and
`search-{empty,nonempty,partial,unknown}.json`. The latter synthetic variants
illustrate source coverage and null/zero distinctions, not separately captured
responses. Expired overview observations and search cursors are refused, so no
stale aggregate/search success fixture is asserted. The retained search cursor is
an opaque shape example, not reusable across processes; replay and restart are
verified by the owning integration test. Prior five read fixtures remain checked.

`capacity.read@1` advertises owner-only GET `/api/v1/capacity` (`capacity.json`).
`slots` totals and idle count online workers only and are `unknown`, with partial
coverage, when an online worker advertises no slot total (host-native) or the
inventory exceeds 256 workers; `occupied` is the exact count of task-holding
attempts. Each node's `eligibility.reasons` are the worker state, capability
report freshness and the placement owner's own ceiling refusal
(`node_concurrency_ceiling_reached`, `node_spend_ceiling_reached`,
`node_spend_unaccounted`, `node_disk_pressure`), plus `sandbox_admission_deferred`
while a fresh worker-machine/v1 report of the node's machine carries
`sandbox_admission`: the node then has no idle slots and `sandbox_admission` names
the worker's code, since when, and the bytes available and required for a disk
shortfall (the swarm read shows the same as hold code `sandbox_admission_deferred`).
Provider availability comes from
unexpired node credential bindings for the account's profiles: `unknown` with
`no_fresh_node_report` when no live node reports one. Nothing here grants placement.
`/api/workers` rows carry the latest storage report flattened (`disk_*_bytes`,
`preserved_*`, `storage_used_bps`, `storage_observed_at`), absent when unreported.
Rows of nodes with an observation ledger carry `observation_quota`: `events` and
`retained_bytes` (`used`: what admission counts, ended attempts excluded;
`retained`; `limit` from Settings `observation-limits`), `sources` (`used`, `limit`)
and `next_release` (`attempt_id`, `events`, `bytes`, `when: "attempt_end"`: the live
attempt whose end releases the most), `null` when no live attempt holds any.

`swarm.read@1` advertises owner-only GET `/api/v1/swarm` (`swarm.json`); `limit`
and `cursor` are refused. The read groups worker nodes into machines. Nodes that
report the same `machine.key` (worker-machine/v1) form one machine; a node with
no report or no key is its own machine with id `node:<node uuid>`. A machine is
`cloud` when its report says so, or when it has no report and its backend is
`boat`; otherwise `local`. Revoked nodes are left out. A machine is `offline`
when none of its nodes is online, `stopped` when every online node reports
`stopped`, `holding` when any online node holds, and `online` otherwise. A
machine's `load` and `hardware` come from the newest report of its online nodes
and are absent when it is offline or has no report; `load.fresh` means the
report was received within 60 s, and the 15-minute figures are means of the
samples received in the last 15 minutes, and are `null` when no sample
fell in that window (`samples_15m` is 0). Samples are stored at most once per
5 s per node. `agent_max` is the sum of the node slot
totals, and absent when any total is unknown.

Owner deployment automation reads `GET /api/v1/swarm/allocations`. Its
all-authorized envelope contains `data.owner_availability` and
`data.machines[]`, with each machine's `id`, `control`, and `nodes[]`.
Each node has `node_id`, `boot_id`, `health`, `last_seen_at`,
`worker_version`, `capability_observed_at`, `slot_availability`,
`allocation`, and `fresh_until`. Allocation schema version 1 counts
unreleased compute claims and every non-stopped manual session, including
pending sessions. The journal can also contain worker-local recovery holds.
Use evidence only while the envelope and target node are fresh and the
journal confirms the node's current boot. A null allocation means evidence
is unavailable for that node. HTTP 503 means the snapshot could not be read
in full. A worker replacement must defer for missing or expired evidence,
active claims, manual sessions, or local recovery holds.
The server tracing target `aq_server::swarm_read=debug` records the stages
of both reads, with elapsed milliseconds and the stage outcome.

Live allocations: each node's optional `allocation` reports `schema_version: 1`,
`compute_claims`, `manual_sessions` and `observed_at` (UTC). Missing allocation
means unknown; an observed zero is authoritative. Compute claims count every
attempt still holding compute, including legacy and unbound claims, and exclude
released compute even while result settlement continues. Manual sessions count
all sessions without a stop time, **including pending sessions**. Rollout callers
must treat either nonzero count as busy; pending sessions do not yet consume a
scheduler slot. The counts are node-wide even under a project scope.

`slots.occupied` and `slots.idle` retain scheduling semantics: occupied slots
are the union of server claims and fresh worker unavailable-slot reports.
A compute claim may overlap a recovery hold on the same slot. Thus ten local
holds can have zero allocations (recovery only), or one compute claim (busy),
with the same occupied count. Unbound or legacy claims block the whole node.

Slot-holding attempts (additive, 2026-11-17): a node's `agents` lists every
attempt that holds a slot on it, not only the running ones. Agent rows and
`slots.occupied` can differ due to local holds, manual sessions, released compute,
and unbound claims.
They also differ when more than 128 attempts hold a slot (the 128 most recent
are listed and `coverage.reason` says so) or under a project scope, which lists
that project's attempts while `slots` stay node-wide. Each row carries `phase`:
`starting` (offered, preparing or granted; the agent has not started), `running`
(started, with a live grant; exactly what `server.running_agents` and the
overview count) or `finishing` (stopped, cancelled or expired; the slot is not
released yet). `started_at` is the worker's started receipt once the agent
started, and otherwise `held_since`, the time the attempt was offered and took
the slot; `held_since` is absent for an attempt with no launch record.
`task.title` is the task's graph title, read once per task and cached for five
minutes; while it has not been read it is the task id. `ran_with` is the
attempt's summary (spec 0014 §7.1) or `null`; `last_output_at` is the last
terminal output the relay recorded or `null`, and output is not progress. The
attempts and their summaries are read in two statements for the whole page.

Phase 1 service machines: a node enrolled with `aq-worker service` holds a server-side machine key (claimed by its slot 1). That key groups the machine's nodes ahead of any reported key, and a reported key that a service machine holds no longer groups other nodes. A service machine carries `control` (desired state, compare-and-swap generation, its time, pending handoffs). `control` is `null` for legacy and `node:` machines, which the worker actions refuse. Each service node's `service.state` is its machine's desired state.

Owner availability (spec 0007 Q2): `server.owner_availability` is the owner's sticky availability switch: `state` (`unset`, `on` or `off`), its decimal compare-and-swap `generation` for `swarm.availability.set`, and `since` (when it last changed; `null` while unset, at generation `"1"`). `on` makes selection treat the owner as available (no observation row is needed) until the owner switches it off; `off` stops new offers. `unset` leaves manual observations as they were. A switch set by a user who is no longer an owner reads `unset`, with `note` saying so, at its real `generation`, so an owner can switch it again in one step; `note` is absent otherwise.

A node's `holding` lists why placement would refuse it now: capability
unreported or expired, node spend ceiling, unaccounted spend, disk pressure, a
missing or expired context measurement for a natively registered node, and
`worker_stopped` or `worker_draining` from the worker service state. Offline and
revoked workers show as state, and a full concurrency ceiling shows as no free
slots, so neither appears as a hold.
`history_cap_reached` (spec 0008) says that a live sealed-history cap holds new offers.
On a node it applies to that node; in `waiting.reasons`, a message starting
`Project <id>:` applies to one project and one starting `Server:` to all.
For admission artifact holds, `waiting.admission_capacity` gives the project and
server usage and how many artifacts or bytes must leave before another offer fits.
The global view includes each project's candidate count. A project-scoped read
also lists up to 64 live attempts by potential release. A candidate's releasable
usage is the charge that would leave if its attempt became inactive in that
snapshot. An artifact still pinned by
another live attempt or an active offer stage stays charged. The response includes
stop and claim state, recorded protected delivery evidence, and current hold
references. The supervisor can advance a stopped Git-granted result through
ancestry settlement when the existing protected delivery checks pass. Worker
polls still decide when a new offer fits.
`project.admission.capacity` always returns this numeric view for one project.
When neither admission artifact cap holds it, both budgets have zero
`artifacts_needed` and `bytes_needed`, and the candidate list is empty. A poll's
previous `project_history_capacity_hold` decision can outlive that pressure;
the next poll evaluates the current usage. That reason also covers other history
caps; this view reports admission artifacts only.

`recent_unattached` counts uploads with no launch link, for ten minutes from
their creation (inclusive at the ten-minute boundary). When nonzero,
`recent_unattached_expires_at_ms` gives the first millisecond when all those
current uploads age out. Reads and task completion do not restart the window.
Artifacts linked only to settled attempts stop counting immediately; any live
attempt or unexpired open offer stage keeps its pins charged independently.
These are accounting rules: bytes and retention receipts are not deleted or
released, and preserved or owner-held artifacts retain their existing protection.
`history_rate_limited` is unused: no server sends it since the offer and worker report
rate limits were removed on 2026-11-13. It stays in the schema for compatibility.
`tasks_held` (R6, `waiting.reasons` only) says a project has tasks that a server-side hold
keeps from being offered: an exhausted retry, time or cost budget, a lost attempt whose
retry was not admitted, a quarantine, or a successor refused on every poll for 10 minutes.
Its message is `Project <id>: <n> task(s) held (<reason code> <count>, ...)`. It counts
exactly the tasks whose work view shows a `task_held` reason (human-graph-1): both read the
same current holds. A hold clears when the task gets a new attempt, its claim is released,
or AQ observes it closed or retired in Graph (its work view, or a sweep every 10 minutes).
`launch_overdue` (`waiting.reasons` only) names one granted attempt whose agent did not start
within the launch deadline (Settings › Selection defaults `launch_deadline_ms`, from the grant)
or before its grant expired: `Launch overdue on <node name>: task <title> has not started its
agent (attempt <id>)`. It shows until the server ends the attempt as not started (fenced, so it
can never start later) and releases its task for another node, within one settlement sweep.
Each hold is named in one system comment.
A node's `slots.total` is absent when the
worker has not reported one; the read never turns that into zero free slots.
`cpu_above_threshold`, `memory_above_threshold` and `agent_maximum_reached` are
reserved for placement and are not produced yet. Each `agents` entry is a running
session of the node; its optional `routing_profile` identifies the authoritative
pinned intelligence profile (`id` and `display_name`). Historical attempts without
that identity omit it. Its `intelligence_class` is a legacy palette hint derived from the model name
(`haiku`, `mini`, `spark` or `flash` fast, `sonnet` standard, `opus` deep) and is
absent otherwise. `waiting.reasons` says why new work cannot start now:
`no_machine_online` when no machine is online, holding or stopped,
`no_eligible_machine` (naming each machine's first reason) when no online node
is free of holds, and `no_free_slot` when every eligible node has no idle slot.
`waiting.agents` is empty until placement reports per-agent waits. Coverage is
partial when the capacity read is partial or more than 64 agents run. Nothing
here grants placement.

`questions.read@1` advertises the owner-only F5 question inbox (`question-inbox-1`,
also covered by this schema): GET `/api/questions/decisions?state=open|closed&limit=1..50[&project_id=uuid][&cursor=opaque]`
and GET `/api/questions/decisions/{decision_id}`. `state=open` lists pending
questions oldest asked first; `state=closed` lists answered ones most recently
answered first. The cursor is the shared opaque format, bound to the owner's
current identity, state, project and limit for five minutes; any change returns
410 `cursor_restart_required`. Items carry the decision ID and the decimal
`decision_revision` the answer must target, project/workspace/task IDs, the
graph `task_title` (null when the graph is unavailable to the read), the exact
question, `asked_at_ms` and `expires_at_ms`. `answer`, `answered_at_ms` and
`delivery` are null while pending and all set once answered; `delivery` is
`{kind: wait}` when the answer woke the waiting attempt,
`{kind: task_mail, message_id}` when it was queued for the continuation, or
`{kind: technical_handoff, project_id, task_id, comment_id, revision,
source_comment_id, source_revision, sha256}` when the supervisor reconciler
delivered a verified evidence comment. The project, task, comment and revision
identify the receiving thread and its receipt.
`questions.answer@1` is enabled with `dashboard.actions` and names the
dashboard-actions-1 kind `question.answer`. Fixtures:
`question-inbox-{open,closed}.json` and `question-detail.json`.

`questions.dismiss@1` allows an owner to dismiss a pending supervisor
question from their open list and Overview. The
[dismissal contract](../../../docs/api/attention-dismissal.md) defines
the `supervisor_question:<decision_id>:<project_id>` ID, eligibility and
revision checks. `GET /api/questions/decisions?state=open&dismissed_only=true`
returns only that owner's hidden pending questions in the same page format.
Cursors are bound to the selected list. Closed, result-linked and direct
reads are unchanged. Clearing a `question:` reminder alone leaves Decisions
and its count unchanged.

`questions.result_link@1` (enabled with `questions.read`) adds three item
fields, null for a free-text question without a link (older servers omit
them): `options`, the 2..10 creator-defined `{option_id, label}` in display
order; `selected_option_id`, the chosen option once a choice question is
answered (`answer` then holds its label); and `result`, the one exact result
revision the question is linked to, `{result_id, revision}`. The list takes
`result_id` with `result_revision` (both or neither; 422 otherwise) and then
returns only questions linked to exactly that revision; the cursor is bound to
the filter. A choice question is answered with `question.answer` payload
`{operation_id, expected_revision, option_id}`.

Supervisor questions (migration 254) add three item fields, null for an
agent's question (older servers omit them): `asked_by`
(`global_supervisor` or `project_supervisor`), `recommended_option_id`, one of
`options[].option_id`, and `recommendation_reason`. Their `task_id` is null
when the supervisor named no task. The owner may answer a supervisor question
with `answer` (free text) instead of `option_id`; `selected_option_id` then
stays null. Its `delivery` is `{kind: supervisor_inbox, message_id}`: the
answer went to the asking supervisor's inbox.

Provider usage may include `reset_credits` per account. Its state is `known`,
`unknown`, or `unavailable`; a known count of zero is distinct from a null
count. `grants: null` means details were not supplied and `[]` means an empty
detail list. Each grant carries display-only restrictions and nullable expiry,
remaining count and usability. Reset observation timestamps and freshness are
independent of the quota windows; old clients and snapshots may omit the field.
The snapshot collector bounds display text and counts and rejects malformed
metadata without discarding valid windows. Direct legacy HTTP sources omit
reset metadata.

Spec 0015 adds an optional one-based `slot` to each native Swarm agent row. Node
`slots.total` is the server's configured shared count; `occupied` counts queued
attempts whose compute is not proven stopped plus live claimed manual sessions;
`idle` saturates at zero when the count is lowered. A stopped attempt awaiting
settlement may remain visible as finishing history without occupying compute.
Machines retain independent child nodes, each with its own count. These are
capacity facts, not proof that an unknown attempt stopped or permission to launch.

## Needs you: View All and clearing

The overview counts the decisions the owner answers: pending review decisions
from the decision inbox and open owner questions from the question inbox
(`/api/questions/decisions?state=open`, including questions a supervisor
escalated). View All must use the attention read below, preserving each item's
subject link and supported action, rather than treating either inbox as the
complete attention list. The contract tests cover pagination beyond 25
entries, filtered totals and protection for unresolved review decisions.

A `question` entry has `subject` `{type: "question", id: <decision_id>,
revision: <decision_revision>}`, the question's `project`, the question text as
`reason`, `since` the time it was asked, and `action` `question.answer` (see
`questions.answer@1`). Its `question` object names `task_id`, `text`, `choices`
(a choice question's option labels in order, else the choices of a supervisor's
`supervisor.owner_escalate` of that revision, else empty) and
`recommended_choice` (the escalating supervisor's recommendation, else null).
`task_id` is omitted when the question is about no task (a supervisor may ask
without naming one, 2026-12-10); a client must not require it.
The `questions` source reports the coverage of this read: at most 100 open
questions of the listed projects, oldest asked first. A question row the server
cannot read is left out, and the source is then partial with reason
`unreadable_questions_skipped`. Answering the question
removes the entry and lowers `needs_you` by one.

`GET /api/v1/attention[?scope=…&kind=…&limit=1..100&cursor=…]` returns the
whole overview attention list, paged (`Envelope<AttentionPage>`, capability
`attention.read`). It is built by the same code as `GET /api/v1/overview`, from
the same owners and with the same cleared-entry filter, so the overview
`needs_you` count and this list agree. `total` counts the entries matching
`kind` (exact, estimated or unknown with the same rule as `needs_you`; unknown,
never zero, while the decision owner is unavailable), and `sources` carries the
overview's per-source coverage so a partial list is not read as complete. Order
is fixed (decisions, questions, then other kinds; then id). The `kind` filter
still accepts the kinds that no longer have entries (`blocked`, `failed`,
`uncertain_operation`, `worker_offline`, `internal_work`) and returns none. The cursor is the last returned entry's sort
key, so it stays valid when entries are resolved or cleared between requests;
a malformed cursor or unknown `kind` is a 422. A non-owner receives the same
hidden overview coverage (`owner_visibility_required`) with an unknown total.

Pending review decisions stay visible. Owners with `attention.dismiss`
can clear an Overview reminder with `dismissible: true` using
`POST /api/v1/attention/{attention_id}/dismiss` and `subject.revision` as
`expected_revision`. Clearing a question reminder leaves the question pending. The [published dismissal contract](../../../docs/api/attention-dismissal.md)
describes revision conflicts, stable replay responses, protected review gates,
and persistence. The former `/attention/dismissals` mutation is no longer exposed.

## Supervisor activity

`GET /api/supervisors/{conversation_id}/activity` (command `supervisor.activity`,
grant `dashboard.read`, served by aq-supervisor-control `activity.rs`) returns
`SupervisorActivity` (`api_version` `supervisor-activity-1`, fixture
`supervisor-activity.json`): what the global supervisor or one project
supervisor is doing now, for the owner chat. The owner reads every
conversation. Through the owner bridge (`/v1/supervisor/owner/…`) the global
supervisor reads every conversation, and a project supervisor reads only its
own project's conversation: the global conversation and another project's are
403, an unknown conversation 404. Conversation IDs come from `GET /api/supervisors`.

| Field | Meaning |
| --- | --- |
| `scope` | `{kind: global_supervisor \| project_supervisor, conversation_id, project_id}`; `project_id` is null for the global supervisor |
| `session_instance_id` | the current supervisor session instance; null with no session. A new instance is a restart: drop earlier activity |
| `phase` | the session phase the controller recorded (`starting`, `running`, `restarting`, `stopping`, `stopped`, `crashlooping`), or null |
| `activity` | `reading`, `thinking`, `running_tool`, `working`, `idle`, `disconnected` or `unknown` |
| `tool_name` | only with `running_tool`, and only a name on the server allowlist (registered command names and the `gh` proxy); otherwise null |
| `observed_at_ms` | the time of the observation backing `activity` |
| `freshness`, `fresh_until_ms` | `fresh` until the heartbeat plus `heartbeat_stale_ms` (Settings `supervisor`, default 120 s); then `stale`; `disconnected` past twice that |
| `source` | `native_event`, `heartbeat` (controller phase and idle observation) or `inferred` (a command the server recorded) |
| `recent_actions` | at most 10 commands the supervisor issued, newest first: `{command_name, at_ms, outcome: ok \| refused \| failed}` |

Rules, first match wins:

1. No session, a disabled supervisor, or phase `stopping`, `stopped` or
   `crashlooping`: `disconnected`. A heartbeat older than twice
   `heartbeat_stale_ms`: `disconnected`; older than `heartbeat_stale_ms`:
   `unknown` with `stale`.
2. Phase `starting` or `restarting`: `working` (heartbeat).
3. The newest observation after the last idle heartbeat and within
   `heartbeat_stale_ms`: a native event (`thinking`, `running_tool`, `idle`,
   else `working`), a committed input read/post, or a recorded command.
   A successful nonempty `message.inbox`, `message.body`, or explicit `read`
   acknowledgement within 15 s is `reading`; a committed supervisor post is
   `idle` until the next heartbeat. An unfinished `gh` call is `running_tool`;
   any other command is `working`. Input observations and posts must be from the
   current session. Admission audit records alone never imply consumption or
   a successful post. Empty/failed reads and delivery-only acknowledgements
   do not refresh the consumption observation. Migration 0238 adds one nullable
   timestamp on the session row, written in the same transaction as input reads.
4. Otherwise the heartbeat: `idle` when the controller observed the CLI idle
   (`observed_at_ms` is when it went idle), else `working`.

No feed records native session events for supervisors yet, so `thinking` and
`source: native_event` are not produced today; the projection never infers
them. AQ commands record no completion, so only the `gh` proxy (which records
its exit code) can show `running_tool`. `recent_actions` reuses the
`supervisor.inspect` action rows and keeps only the name (null when not on the
allowlist), the time and the outcome: `refused` for an authorization refusal,
`failed` for a recorded non-zero exit, otherwise `ok` (admitted, no failure
reported). The read never returns terminal content, notes, command arguments,
targets, request or operation IDs, or message text, and it is not progress.

## Supervisor inbox

`GET /api/supervisors/{conversation_id}/inbox?limit&cursor` (command
`supervisor.inbox`) and `GET /api/supervisors/{conversation_id}/inbox/{message_id}?offset&max_bytes`
(command `supervisor.inbox.body`), grant `supervisor.control`, served by
aq-supervisor-control `panes.rs` and typed by aq-dashboard-contract
`supervisor_inbox.rs`, return `SupervisorInboxPage` and `SupervisorInboxBody`
(`api_version` `supervisor-inbox-1`, fixtures `supervisor-inbox.json` and
`supervisor-inbox-body.json`). They back the dashboard supervisor Inbox tab.
The owner reads every conversation. Through the owner bridge
(`/v1/supervisor/owner/…`) the global supervisor reads every conversation and
a project supervisor is refused (403), because the paths name no project.
Conversation IDs come from `GET /api/supervisors`. Neither read marks mail
read, acknowledges it or moves the supervisor's delivery cursors, and neither
returns a URL: the dashboard builds both paths from the conversation ID and
the `message_id` of a list item.

The list is newest first (`created_at_ms`, then `message_id`). `limit` is 1
to 100 (default 25). `cursor` is the opaque `next_cursor` of the previous page,
which is null on the last page. Each item has these fields:

| Field | Meaning |
| --- | --- |
| `message_id`, `thread_id` | the message and its mailbox thread: the conversation for owner mail, the supervisor's inbox thread for internal mail |
| `stream` | `owner` (the owner's mail in the conversation) or `internal` (notices, digests, nudges, mail from other supervisors and task sessions) |
| `sender` | `{kind: owner}`, `{kind: global_supervisor, conversation_id}`, `{kind: project_supervisor, conversation_id, project_id, project_name}`, `{kind: task_session, project_id, task_id, project_name}`, `{kind: system, component}` or `{kind: unknown}`. `project_name` is the project binding's name, null when it has none. The server resolves the sender from the stored mail and never guesses: anything it cannot place is `unknown` |
| `created_at_ms` | when the server stored the message |
| `subject` | the first non-blank line, at most 120 bytes |
| `body`, `body_bytes`, `body_truncated`, `body_next_offset` | the whole body, or its first bytes (at most 2048, cut on a character boundary) with `body_truncated: true`. `body_bytes` is the UTF-8 length of the whole body. `body_next_offset` is the `offset` to read the rest from with `truncated`, otherwise null |
| `read` | `acknowledgment.state == read` |
| `delivery` | `{state: delivered \| pending \| unknown}`: `delivered` once the supervisor session's recorded delivery cursor for the stream reached the message (the controller handed it to the session, or the supervisor read it through `message.inbox`), `pending` before that, `unknown` when no session was ever recorded |
| `acknowledgment` | `{state: unacknowledged \| received \| read, at_ms}`: the supervisor's own `message.ack`. `at_ms` is null while `unacknowledged`. It is independent of `delivery`: delivered mail may be unacknowledged |
| `attachments` | at most 4, in upload order: `{attachment_id, name, media_type, size_bytes}` (names and metadata only, no content) |

The body read returns the UTF-8 body bytes `[offset, offset + len(body))` of
one message: `{conversation_id, message_id, body_bytes, offset, body, next_offset}`.
`next_offset` is null once the chunk reaches the end. `offset` defaults to 0
and `max_bytes` (1024 to 16384) to 16384. A mailbox body is at most 16384
bytes, so a read without parameters returns the whole body. Chunks are cut on
character boundaries, so continue from the returned `next_offset` (or
`body_next_offset`), never from a computed one.

| Status | When |
| --- | --- |
| 400 | an unknown query parameter, `max_bytes` outside 1024 to 16384, a negative `offset`, an `offset` past `body_bytes` or inside a UTF-8 character, or malformed paging (`limit` outside 1 to 100, a cursor the server did not write) |
| 401 | no current owner |
| 403 | a project supervisor through the owner bridge |
| 404 | an unknown conversation, or a message that is not this supervisor's mail (owner mail in its conversation or its inbox thread), including another supervisor's message |

Machine CLI fetch phases and the machine-scoped update route for dashboard task
964fcef5 are documented in [machine-cli/v1](../../machine-cli/v1/README.md).
`SwarmMachine.cli_fetch_progress` is additive and defaults to an empty array
when reading older fixtures. Its freshness flag and nullable start timestamp
must be respected; the worker does not report transfer byte counts.
