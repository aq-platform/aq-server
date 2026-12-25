# Supervisor response latency investigation

Started: 2026-12-05; consolidated: 2026-12-20.
Assignment: `3a0f6c29-c4d1-4e58-b7a4-6f9e1d8c2b31`.
Scope: global and project supervisors; investigation and draft proposals only.
No production code, settings, deployments, or supervisor sessions were changed.

## Current findings and recommendations (2026-12-20)

**The retained samples locate most observed post-wake latency inside the
supervisor turn; they do not isolate model thinking or explain the earlier
owner-to-post tail.** The two scripts beside this report reproduce 81 owner
messages / 72 anchored posts and a separate 982-turn telemetry sample.
Their windows do not overlap, so they cannot form one end-to-end partition.
Nine messages lack an exact anchor match; project coverage is small. A post's
anchor is the newest owner mailbox cursor, not a causal reply ID.

For the week ending December 8, global accepted-to-post p50/p95 is
**22.462 / 1542.098 s** (69 pairs); project is **46.492 / 393.257 s**
(3 pairs). In the December 12–13 window, 29 global owner-mail wakes have
ready-to-finish p50/p95 **19.726 / 54.893 s**. Component medians are 0.088 s
for delivery, 0.159 s for pickup and 19.556 s for the turn. These are separate
percentiles, not additive components of the median. Per-row intervals do
partition ready-to-finish. Summed tool spans are only an upper bound on tool
wall time (p50 1.253 s); the residual includes model, provider and harness
time. Pre-wake delivery/notifier wait, busy wait/throttle, startup/resume
duration and first-post position within the turn remain unmeasured.

The retained telemetry reports cache-read shares above 97%, context p95 near
147k–155k tokens, 22 crash-to-renewal restarts, and 14 project digest wakes
flagged as having unchanged findings. It does not record notes bytes, a
matched lower-reasoning comparison, or reply quality. The separate
[profile review](supervisor-profile-benchmark.md) has **zero matched requests
per candidate** and supports no profile change. Restart cost and its causal
effect on cache reuse are unknown; a live CLI and a provider cache are distinct.

### Owner-supplied baseline ending December 6

The owner's comment `830a47ee-a325-58f3-a7ac-8e430e0ae200` (December 6,
15:11 UTC), reread through `comment.list`, supplies an earlier seven-day
sample ending 15:10 UTC. Preserve it separately: its window overlaps the
December 8 export, and no raw rows were supplied with the comment.

| Scope | Owner messages / acknowledged | Ack median | Exact-anchor pairs | Accepted-to-post median / p90 | Ack-before-post subset / ack-to-post median |
| --- | --- | --- | --- | --- | --- |
| Global | 37 / 37 | 4.5 s | 30 | 32.4 / 246.8 s | 22 / 28.6 s |
| Project, two conversations | 11 / 11 | 4.4 s | 8 | 88.8 s / unavailable | 6 / 30.2 s |

These are attributed owner measurements, not independently recomputed results.
Source tables are `mailbox_messages`, `supervisor_conversation_ids`,
`supervisor_inbox_receipts` and `supervisor_posts`; the join uses the same
conversation and cursor and the first post at/after acceptance. Unmatched
messages are not proven unanswered. Neither acknowledgment interval measures
notifier delivery or model think time. Do not combine this sample with the
later export or infer improvement from their different medians.

### Ranked next decisions

Effort below is an engineering estimate, not an implementation commitment.
The original five follow-ups are retained below; no duplicates were created.

| Rank | Recommendation and present status | Expected gain / evidence boundary | Effort |
| --- | --- | --- | --- |
| 1 | Correlate owner acceptance, wake identity, native consumption, first durable post and lifecycle; investigate crashes before tuning warmth | Makes the 1542 s historical global tail attributable. No measured latency reduction yet; startup/resume and pre-wake waits are missing. | 2 engineer-days for collection/analysis; fixes need diagnosis |
| 2 | Trace project digest re-delivery and verify cursor recovery across restart/adoption; preserve owner-first order and throttle bypass | Up to 14 redundant turns avoided in the observed ~27 h window, if confirmed redundant; their median duration is 8.321 s. Repeated findings do not establish which sender or suppression path failed. Replay remains unverified without message/wake IDs. | 2 engineer-days for investigation and focused checks; overlaps rank 1 |
| 3 | Connect both owner chats to the existing activity read; use truthful working/reading and stale/disconnected states | Immediate feedback can reduce uncertainty and repeat messages; no direct response-time saving measured. Server projection exists; dashboard rendering is unverified here. | Original estimate: server 1 + dashboard 2 engineer-days; remaining dashboard work needs review |
| 4 | Verify the existing bounded inline delivery and retained-identity send reconciliation in the fleet | Short mail avoids a body-read call by source design. Reconciliation avoids duplicate sends after uncertain transport. No before/after live saving or duplicate rate is measured. | Original estimates: delivery 2, reconciliation 1 engineer-day; implementation now exists |
| 5 | Keep persistent sessions without synthetic keep-alive prompts; consider bounded notes and owner-aware idle renewal; withhold a profile change | High cache-read shares already exist. Smaller context/lower reasoning could reduce turn cost, but gain and quality are unmeasured. Notes bytes and matched warm/resumed/fresh costs are missing. | Original review estimate: 2 engineer-days; any experiment needs separate authorization |

### Existing delivery and thinking-indicator support

Current source includes bounded inline JSON mail, owner-priority delivery,
cursor journaling and retained-operation reconciliation. It also exposes
`supervisor.activity` at `GET /api/supervisors/{conversation_id}/activity`.
The [dashboard-read contract](../../protocol/dashboard-read/v1/README.md)
defines `scope`, `session_instance_id`, `phase`, `activity`, `tool_name`,
`observed_at_ms`, `freshness`, `fresh_until_ms`, `source` and bounded
`recent_actions` (at most 10). Both global and project conversations use the
same read, with scope authorization. These are implemented follow-ups, not
new server work proposed by this investigation.

The current contract explicitly says no native event feed populates
`thinking` today. Successful nonempty input reads or explicit read receipts
can show `reading`; a fresh busy heartbeat supports `working`; only the `gh`
proxy tracks completion sufficiently to show `running_tool`. AQ admission
records alone cannot show that a tool is still running. The minimal remaining
dashboard proposal is to display that projection for each conversation, reset
on instance changes, honor freshness/disconnection, and announce state accessibly.
Show tool names only, never arguments, terminal text or reasoning content.
Do not label a paste or heartbeat as native thinking. Dashboard source and
rendering were not inspected in this repository.

Live `server.deployment` read on December 20 reports server revision
`8fdd024233acf1ebe2227b46b4bbff065ec081ef`, last deploy succeeded and no
open deployment. Ancestry checks against the supplied history are recorded in
the handoff below. A server deployment read does not establish supervisor
fleet binary revisions or runtime effectiveness. No live session/events,
usage or diagnostics were collected in this consolidation. The local
PostgreSQL 17 database is empty and cannot supply production session samples.

The following dated sections retain the investigation's provenance. Statements
of zero samples, missing Git/deployment access, body-less pointers and proposed
server APIs describe their historical attempts and are superseded by the
current findings above and the later measurement sections.

## Historical evidence overview

Evidence through December 13: two separate windows. Week ending 2026-12-08: 81
retained messages, 72 anchored replies; global accepted-to-post p50/p95
**22.462 / 1542.098 s**, project **46.492 / 393.257 s**. 2026-12-12 03:15Z to
2026-12-13 06:01Z: 982 supervisor turns from telemetry, with global owner-mail
wake-ready-to-finish p50/p95 **19.726 / 54.893 s**, delivery + pickup about
0.25 s, cache read share above 97 %, and 14 unchanged-digest wakes on project
supervisors. Owner message/reply IDs and pre-wake wait are unavailable there.
See the [2026-12-13 measurement](#measurement-2026-12-13-982-turn-supervisor-telemetry-sample). Server
deployment of the wake fixes is attested (see the 2026-12-13 recheck). Read the dated
follow-ups below for current coverage: the original source observations are
historical. In particular, bounded inline mail is now present in source, and
`2d7f4b91` identifies a task rather than a commit.

## Findings and evidence coverage

The strongest immediate recommendation is to verify the deployed server **and
supervisor fleet** before adding another replay or digest fix. This source tree
already journals wake cursors, bypasses the input throttle for owner mail,
orders owner mail first, and suppresses unchanged digest finding sets. Source
presence does not establish deployment or effectiveness in real sessions.
The remaining clear source-level delivery cost is a body-less wake pointer.

**Initial coverage (2026-12-05): 0 real owner/reply samples.** The
[2026-12-09 follow-up](#measurement-follow-up-2026-12-09) below supersedes
this initial coverage with 81 owner messages and 72 anchored replies. There
are no authorized session telemetry exports in the supplied assignment. On
2026-12-05, `aq commands` and `aq whoami` exposed project knowledge/task reads
and task-subtree mail, but no `session.events`, `session.usage`,
`platform.diagnostics`, supervisor inspection, or deployment-status command.
`aq knowledge search 'supervisor latency' --limit 10 --json` returned only this
assignment. No alternate owner route, database credential, or broader principal
was used. Task receipts and this investigation's tool timings are not supervisor
owner/reply measurements. Repository fixture logs are not real-session samples.
Consequently no observed latency, percentile, cache-hit rate, or model-time
breakdown can be reported here. This is the stated reason for fewer samples;
the runtime conclusions remain unverified.

This directory has no `.git`; `git status --short` failed with “not a git
repository.” Commit `2d7f4b91` cannot be inspected or compared to a deployed
revision here. The supplied instruction also prohibits committing or pushing;
the runner retains this document as a workspace change. This report does not
claim that the document is committed.

## Latency breakdown and measurement protocol

Use server-accepted owner message time through the first durable owner-visible
`supervisor.post`, rather than the assistant's final text or an internal send.
Also retain browser-send and browser-render times separately when available.
The following is a measurement specification, not fabricated sample data.

| Component | Required observations and calculation | Evidence available here |
| --- | --- | --- |
| Delivery/notifier | Owner message accepted -> controller first observes it; correlate conversation, message ID, cursor and input journal ID | Not measured. Controller timer is 750 ms in `session/service.rs`; this is a configured cadence, not a measured bound or notifier latency. Slow steps can exceed it. |
| Busy wait and input throttle | First observed -> paste eligible, with distinct busy and rate-limit intervals | Not measured. `deliver.rs` waits for `session.is_idle()`. Owner/central-supervisor mail bypasses the rate limit; system mail can wait until the digest interval expires after the input budget is spent. |
| Harness startup/resume | Lifecycle launch/adopt/resume -> native input consumption; record warm/resume/fresh classification | Not measured. The persistent CLI is adopted while alive and resumed after eligible restarts; renewal starts fresh. |
| Model/provider | Consumed input -> first native output, then each model segment between tool results/calls | Not measured. First-output delay includes provider queue/network and prefill; do not call all of it reasoning time. Reasoning cannot be separated without reliable native/provider observations. |
| Tool round trips | Tool start -> result received, with name, request identity and outcome | Not measured. Pointer requires at least one read invocation for a single message; the inbox page already includes bodies, so a second body read is not always necessary. |
| Post and delivery | `supervisor.post` call -> durable receipt; separately receipt -> owner-chat render | Not measured. Include the post's tool interval only once in the end-to-end partition. |

For an authorized collection, obtain the applicable `session.events` and
`session.usage` pages and simultaneous `platform.diagnostics` snapshots. The
command registry maps events/usage to `/api/observations/sessions/{attempt}/...`;
these are attempt-scoped observations, so first establish whether each
persistent supervisor has such a mapping. Do not substitute an unrelated task
attempt for its supervisor. If missing, use authorized supervisor inspection and
native transcripts and explicitly report the observation gap.

Retain at least 10 consecutive eligible owner-message/reply pairs across both
global and project conversations, with sample counts per scope. For each retain
conversation ID, supervisor instance/CLI ID, owner message ID/cursor, first post
ID/receipt, UTC timestamps, resolved profile revision/model/reasoning, startup
class, context tokens, notes bytes, cached/input/output tokens, and tool spans.
Do not retain message bodies or credentials. A proposed CSV schema is:

```text
scope,conversation_id,instance_id,owner_message_id,post_id,accepted_ms,observed_ms,eligible_ms,pasted_ms,consumed_ms,first_output_ms,post_call_ms,post_committed_ms,startup_class,profile_revision,context_tokens,notes_bytes,input_tokens,cached_tokens,output_tokens,tool_count,coverage
```

For multiple owners answered by one post, mark a shared reply instead of
pretending they are independent model turns. Include unanswered messages as
censored observations; do not select only fast replies. Annotate restarts,
renewals, digest wakes, retries, stale observations and missing events. Use
monotonic spans within a process and report uncertainty when joining wall clocks.
Partition the critical path into nonoverlapping intervals: startup and idle
waiting may overlap and must not be added twice; parallel tool durations must
be unioned rather than summed. Report per-scope and warm/resume/fresh p50/p95
(nearest-rank, with n), plus raw sample rows and residual unclassified time.
Use diagnostics to explain contemporaneous lock waits, long statements,
owner-loop lag and warnings; diagnostics are not a model stopwatch.

## Source observations

All paths below are relative to the repository root. They describe this tree,
not the deployed product.

* `crates/aq-supervisor-host/src/session/deliver.rs`: `Delivery::read` recovers
  the newest immutable input journal, `delivery_cursors` merges independent
  owner/inbox positions monotonically, and `deliver` saves cursors/rate
  accounting before `type_line`. An uncertain paste is not replayed on adoption.
  This trades automatic resend for uncertainty; advancing delivery is not proof
  of model consumption or a read acknowledgement.
* `crates/aq-supervisor-control/src/read/inbox.rs`: reads and wakes share
  separate stream cursors, filter unread entries, return bodies and order by
  owner first. A wake fetches up to 32 messages. The observed packed `after`
  value `5552469966186575036430` decodes as owner cursor **301**, inbox cursor
  **14** (`after >> 64`, `after & ((1 << 64) - 1)`). Its size is expected for
  a packed cursor; repetition with the same message IDs, not its magnitude,
  would prove replay. The reported 47/48-message pointer exceeds this tree's
  32-entry wake limit: a useful deployment/version clue, not proof of a cause.
* `pointer` emits a single `message.body` command with `max_bytes=16384` for
  one message, or a packed-cursor `message.inbox` command for a batch. It
  deliberately omits bodies; the existing test
  `pointers_name_mail_without_pasting_its_body_or_sender_text` confirms that
  design intent. Inline delivery needs bounded text encoding and tests, not a
  blind string concatenation into terminal input.
* `crates/aq-playbook-domain/src/supervisor_digest.rs`: `finding_set` hashes
  signal/cause/project/subject, excluding changing ages/counts; `should_deliver`
  suppresses an unchanged set and initial empty digests, while delivering an
  all-clear once. `supervisor_digest/store.rs::compose_one` compares against
  the last **delivered** digest under a transaction/advisory lock. A ten-minute
  composition interval therefore does not imply ten-minute wakes in this tree.
  Changing finding identities, a different deployed version, or another sender
  still need to be ruled out from real evidence.
* `crates/aq-role-settings/src/supervisor.rs`: defaults are 600,000 ms digest
  interval, 30 inputs/hour, 150,000 context tokens for renewal, 65,536 notes
  bytes, and 120,000 ms heartbeat staleness. These are defaults, not measured
  production settings. Owner bypass and owner-first ordering already exist.
* `session/mod.rs`, `session/launch.rs`, `session/context.rs`, `session/notes.rs`:
  persistent sessions avoid per-message process starts; fresh renewal is
  requested at an idle point when reported context exceeds the threshold.
  Native transcript usage estimates latest prompt plus output; it is not a
  latency measurement. Notes survive renewal, are copied at idle and are never
  silently truncated; oversized notes trigger a shortening request.
* `crates/aq-supervisor-host/src/tool.rs` already advises exact request/UUID
  reuse plus `operation.show` after uncertain transport. Repeated project sends
  need receipt/identity tracing before blaming the server's deduplication.

## Ranked recommendations

Gains below are conditional expectations, not measured seconds. Effort is
engineering time including focused tests; all proposals need owner review.

| Rank | Recommendation | Expected gain | Effort / dependency |
| --- | --- | --- | --- |
| 1 | Verify server/fleet revisions and exercise cursor recovery, digest suppression and owner bypass using real sessions before adding new wake logic | If reported replay/unchanged wakes remain, remove all redundant wakes for those identities; avoid repeated prefill/tool work and owner queue contention. At a genuine unchanged 10-minute wake cadence the ceiling is 6 avoided wakes/hour/session, not a measured saving. | 2 days; authorized telemetry/deployment evidence needed |
| 2 | Include a bounded inline body beside stable pointer/IDs; preserve existing owner-first delivery and throttle bypass | Remove at least one tool invocation and its model/tool turnaround for a short owner message; batch inbox results already contain bodies. No justified seconds estimate yet. | 2 days; benchmark before/after |
| 3 | Show truthful supervisor activity in owner chat for both scopes | Reduce uncertainty and unnecessary repeat owner messages; no direct model-latency saving claimed | 3 days total, server 1 + dashboard 2 |
| 4 | Reconcile uncertain sends through retained operation identity | Avoid duplicate mail/posts and their subsequent wakes; saving proportional to actual duplicate rate, currently unknown | 1 day; lost-response fault injection |
| 5 | Benchmark profile/reasoning and context warmth; retain the persistent idle CLI and tune renewal only after measurement | Warmth avoids measured future restart/resume cost; smaller stable prompts may reduce prefill and improve cache reuse. Lower reasoning may reduce model time at a quality cost. Magnitude unknown. | 2 days; matched benchmark, no production default change yet |

For inline delivery propose **N = 4096 UTF-8 bytes total per wake**, owner
content first, with message/thread/cursor IDs, explicit truncation and a
continuation offset. Keep attachment metadata and on-demand attachment reads;
do not inline binary data. Preserve source attribution, treat body text as
untrusted data, encode newlines/control characters so they cannot become extra
terminal commands, and keep cursor journaling before paste. Metadata needs its
own bounded envelope. Test multi-byte boundaries, multiple owners, large mail,
unread acknowledgement, crashes and uncertain paste. Busy sessions still wait
for idle; bypassing the rate limiter does not preempt an active model turn.

For warmth, retain the existing idle persistent process rather than adding
synthetic keep-alive prompts that consume tokens and create wakes. Compare
warm/adopted, resumed and fresh sessions at matched context sizes. Record cache
tokens where supported, explicitly unknown otherwise: a live process does not
guarantee a provider prompt-cache hit. Keep stable instructions early and place
changing inbox data later; summarize notes around decisions, pending operations
and cursors rather than accumulating transcripts. The 64 KiB notes ceiling is
not a target or a token count. Benchmark a smaller notes target before adopting
one. Renew only at idle, preserving unresolved request identities and current
owner work; measure fresh-start overhead and cache loss before lowering the
150k threshold. No cache behavior or optimal threshold is established here.

The supplied `supervisor-medium` name does not establish its resolved model or
reasoning setting, and no matching literal was found in the source search.
Read the selected runtime profile/revision first. Compare its current reasoning
against one supported lower setting with at least 10 matched requests per
candidate. Use the same context and request mix (simple response, tool lookup,
coordination and complex decision); counterbalance order and report cache/warmth.
Score correctness, action/receipt discipline and escalation quality alongside
p50/p95 and tool counts. Keep the current profile unless the lower setting
passes the quality rubric; complex decisions may still warrant higher effort.

## Minimal thinking/working indicator proposal

Already available server-side: `supervisor_sessions` phase, instance, start,
heartbeat and idle timestamps; `aq-supervisor-control/src/api.rs` projects
phase/staleness and recent actions. The global role instructions describe
`supervisor.inspect` with heartbeat, inbox age, notes, actions and terminal tail.
`session/stream.rs` provides a read-only tmux terminal relay. None of these alone
proves that the model is thinking: heartbeat is controller liveness, `running`
includes idle, terminal text is presentation, and an action may have finished.
The relay is terminal bytes, not a structured model-event stream.

Minimal server addition: extend the existing supervisor read projection with
`instance_id`, activity (`idle`, `queued`, `reading`, `thinking`, `tool`,
`working`, `unknown`), optional allowlisted `tool_name`, `observed_at_ms` and
freshness. Reuse lifecycle/idle observations and durable input/action boundaries;
project `queued` for accepted but unconsumed input. Emit `reading` only on a
reliable consumption observation, and `thinking` only when a native event
supports it. If the harness lacks those signals, show generic `working` for
observed busy state. A paste or fresh heartbeat alone cannot justify those
labels. Use structured native tool events when available; audit intent alone
must not leave “running tool X” permanently set after an uncertain outcome.
Do not add raw terminal parsing or expose reasoning text as a prerequisite.

Minimal dashboard addition (proposal only; dashboard source is outside this
workspace): consume the same bounded projection/feed for global and project
conversation IDs, render one accessible status below the chat, and clear it on
idle/completion or replace it with “status unavailable” on stale heartbeat or
disconnect. Reset by instance ID on restart so old events cannot revive stale
activity. Use the server's freshness policy, not a second invented timer.
Never stream terminal content/tool arguments into owner chat; show tool names
only. Validate global/project scope authorization, no-telemetry fallback,
restart, disconnect, pending owner messages and screen-reader announcements.
This gives immediate truthful “working” feedback while richer native signals
can refine it without making up progress.

## Created draft follow-ups

All five were created with `aq task create --parent self --draft` in the
authorized aq-server project, then independently read with `aq task show ID
--json`; each returned `task_state: draft`. Estimates and acceptance criteria
are stored in the tasks. No active task or cross-project task was created.

This records their December 5 creation state. On December 20, direct
`task.show` reads confirmed all five IDs now have `task_state: completed`
and `verification: unverified`; some scopes/titles have since changed. The
owner explicitly directed reuse of these five children. The table preserves
their original estimates and proposals; no task was recreated or moved back
to draft. Completed task state alone is not evidence of deployment or passing
acceptance checks.

| Draft ID | Title | Project | Estimate |
| --- | --- | --- | --- |
| `87730f89-2a0b-4ef7-814b-909813d65b32` | Measure supervisor owner-message latency and verify deployed wake fixes | aq-server | 2 days |
| `9642349a-abb6-43ac-aa0a-f7bd8e71c939` | Deliver bounded inline supervisor inbox bodies with owner priority | aq-server | 2 days |
| `c4da946d-822e-4179-880d-133293c208c4` | Resolve uncertain supervisor sends using retained operation identities | aq-server | 1 day |
| `cf497dc3-9aa0-48e5-a769-22cd4ec78ab1` | Benchmark supervisor profile, context warmth and renewal policy | aq-server | 2 days |
| `54781b0c-daa6-4e1e-86dd-72882df8500a` | Expose supervisor activity for global and project owner chats | aq-server, with proposed aq-dashboard coordination | 3 days |

The measurement draft requires 10 real samples or explicit coverage gaps,
nonoverlapping breakdowns, cache/context statistics and deployed-fix checks.
The delivery draft requires no body-read call for short mail and boundary,
priority and crash tests. The uncertain-send draft requires exactly one durable
send after a lost response with unchanged identity. The profile draft requires
matched latency/quality evidence before a recommendation. The activity draft
requires truthful labels, freshness, scope isolation and accessible rendering
for both chats. Measurement results should precede new replay/digest fixes or
profile changes; proposals do not authorize deployment or implementation.

## Verification in this sandbox

The only retained file addition is this document; no baseline source file was
edited. A SHA-256 manifest of all 6,621 supplied files was captured under
`/tmp` before editing. The focused standard-library checker at
`/tmp/check-supervisor-latency.py` checks document coverage, five draft IDs,
source anchors, packed-cursor decoding, whitespace and that manifest. Its first
run found a Python bytecode cache produced by the migration check; that generated
cache was removed, and the audit passed on rerun.

| Exact command | Outcome |
| --- | --- |
| `python3 /tmp/check-supervisor-latency.py` | Passed after cache cleanup; only this document added and all 6,621 baseline files unchanged |
| `python3 scripts/migration_catalog.py` | Passed; printed 216 |
| `python3 scripts/renumber-migrations.py --check` | Unavailable, exit 2: `git merge-base HEAD origin/main` cannot run without Git metadata |
| `python3 scripts/build-budget.py` | Passed ceilings: 74 integration test binaries, 116,380 aq-server library lines; no `origin/main` comparison available |
| `export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo; cargo fmt --all --check` | Passed, exit 0 |
| `export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo; cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed, exit 0; 7m 15s |
| `diff -u /dev/null docs/investigations/supervisor-latency.md` | Reviewed the addition; exit 1 is the expected diff status for a new file |

Git fetch/merge/commit were not run: Git metadata is absent and committing is
prohibited by the assignment. No Rust test module or feature-specific path was
changed, so runtime test suites and feature-variant Clippy runs were not run.
Real-session measurement, deployment verification and dashboard rendering were
not exercised; their absence is documented above, not counted as a passing
runtime check. Build artifacts and dependency downloads are under `/tmp`.

## Measurement follow-up: 2026-12-08

Assigned task: `87730f89-2a0b-4ef7-814b-909813d65b32`, content revision 6.
This section records the follow-up attempt, not a repeat of the parent task.
The verification table above belongs to the earlier investigation; those
commands and passes are not claimed as checks run by this follow-up.

### Current evidence coverage

At 02:04 UTC, `/opt/aq/bin/aq commands` returned the agent-scoped catalog;
`/opt/aq/bin/aq whoami` confirmed task-subtree messaging and project knowledge,
task and result reads. The catalog exposes neither `session.events`,
`session.usage`, `platform.diagnostics`, supervisor inspection nor server/fleet
deployment reads. This attempt's session ID is a worker identity, not a mapping
to either persistent supervisor. No alternate principal or endpoint was used.

The following scoped reads all exited 0, with no further result pages:

| Exact command | Returned evidence |
| --- | --- |
| `/opt/aq/bin/aq task show 87730f89-2a0b-4ef7-814b-909813d65b32 --json` | Confirmed the assigned measurement task and criterion, revision 6 |
| `/opt/aq/bin/aq knowledge search 'supervisor latency' --limit 20 --json` | Three task records: parent, this follow-up and an admission investigation; no message/reply samples |
| `/opt/aq/bin/aq knowledge search '2d7f4b91' --limit 20 --json` | Parent and this follow-up only; no deployment attestation |
| `/opt/aq/bin/aq knowledge search 'session.events' --limit 20 --json` | Parent, this follow-up and a worker-observation authorization task; no supervisor telemetry export |
| `/opt/aq/bin/aq comment list --json` | Empty comment thread for this follow-up |

The reads were observed at 02:04:20–02:04:30 UTC on 2026-12-08. A complete
authorized search projection describes search coverage only; it does not mean
the telemetry or fleet is observable. The other tasks are context, not evidence
of supervisor latency and not additional work undertaken here.

| Scope / metric | Result | Coverage limit |
| --- | --- | --- |
| Global owner-message / first-post pairs | n = 0; IDs and timestamps unavailable | No authorized conversation/session export |
| Project owner-message / first-post pairs | n = 0; IDs and timestamps unavailable | Same gap; no project-supervisor session mapping |
| End-to-end and component p50 / p95 | Undefined for both scopes | Empty sample sets, not zero latency |
| Delivery, idle wait/throttle, startup/resume, model, tool and post intervals | Unmeasured for both scopes | No correlated event boundaries; no interval totals were added |
| Input / cached / output tokens, cache-hit ratio, context tokens and notes bytes | Unknown for both scopes | No usage snapshots; defaults in the earlier source observations are not measurements |
| Warm / adopted / resumed / fresh distribution | Unknown | No lifecycle observations |
| Deployed server revision / fleet revision vs `2d7f4b91` | Unverified independently for both components | No deployment read or revision ancestry evidence |

### Wake-fix verification boundary

Source inspection reconfirms the intended mechanisms, but cannot establish
absence of repeated wakes in a deployed session:

* `crates/aq-supervisor-host/src/session/deliver.rs::Delivery::read` selects
  the newest immutable journal by sequence. `Controller::deliver` merges SQL
  cursors before checking idle, then journals both advanced cursors before
  projecting them and pasting. These are the relevant crash/adoption boundaries.
  `tests/supervisor_session/delivery_journal.rs` contains
  `recovery_prefers_an_input_journal_over_a_stale_checkpoint`; it checks local
  recovery without a paste, not fleet adoption or SQL recovery end to end.
* `crates/aq-playbook-domain/src/supervisor_digest.rs::finding_set` excludes
  changing counts/ages; `should_deliver` rejects the last delivered identity.
  `supervisor_digest/store.rs::compose_one` loads that identity from rows with
  `message_id IS NOT NULL` under a per-conversation transaction lock.
  `supervisor_digest/tests.rs::an_unchanged_finding_set_gives_no_delivery`
  covers age-only changes, quiet startup and an all-clear. Its source was read;
  no Rust test pass or production suppression is claimed by this follow-up.

To finish runtime verification, authorized evidence must correlate the same
conversation, instance, owner/inbox cursor pair and message IDs before and after
controller restart/adoption, including a journal-before-paste interruption.
Retained unread mail at or below delivered cursors must generate no new pointer;
a later message must still wake the session. For digests, retain composition
times, finding identities and delivered message IDs over at least two due
intervals with unchanged findings, plus a changed set and one all-clear.
Check global and project scopes separately. A repeated pointer text alone,
or a quiet interval without a due composition, is insufficient verification.

No real samples or deployed attestations were obtained. The explicit sample
coverage limit is established, but the criterion's measured breakdown,
percentiles/usage and runtime wake verification remain unmet. Completing those
requires scoped supervisor telemetry and independent server/fleet revision
evidence. No production behavior, task state, follow-up drafts or deployment
was changed in this attempt.

## Measurement follow-up: 2026-12-09

Task `87730f89-2a0b-4ef7-814b-909813d65b32`, content revision 10.
This update supersedes the earlier zero-sample finding. It does not undertake
the parent task's implementation proposals or create more draft tasks.

### Retained real-session evidence

`aq knowledge show 5b640412-8191-451a-99ec-a3c7cddeb5cc --json` succeeded
at `2026-12-09T00:12:17.034342294Z`. The record is revision 1, verification
`unverified`, titled “Owner message to first anchored supervisor post, seven
days ending 2026-12-08 07:15 UTC.” Its supplied provenance is live AQ Server
`mailbox_messages`, `supervisor_conversation_ids`, `supervisor_inbox_receipts`
and `supervisor_posts`. This attempt read the authorized knowledge export;
it did not query production tables or independently audit the extraction.

[Retained observations](supervisor-latency-samples.csv) contain all **81 rows**
from the export, including nine unpaired messages, with full conversation,
message and first-post IDs, cursor and integer Unix-millisecond timestamps.
Blank cells preserve source nulls. No message bodies are retained. The exporter
describes a fixed seven-day window ending at the title's cutoff; exact query
text and lower-bound inclusivity were not supplied. All supplied rows are kept
rather than selecting fast responses. There are 78 global messages in one
conversation and three project messages across two conversations. The export
does not map those two conversations to project IDs, profiles or CLI instances.
Thus the project result is not specifically an aq-server supervisor estimate.

A pair is the first durable post with the **same conversation and anchor
cursor**. It is not necessarily the first shared or differently anchored reply.
Nine global messages have no matching post by the cutoff; they are censored
for this join, not proven unanswered. Percentiles below exclude them and
describe matched pairs only, not all owner-message response times. The supplied
record does not establish owner-chat rendering time or native event boundaries.

### Recomputed latency results

Run `python3 docs/investigations/supervisor-latency-summary.py` to validate
row counts, unique message IDs, UUIDs, timestamp ordering and per-row interval
partitioning, and reproduce the following nearest-rank percentiles. Seconds
retain the millisecond resolution of the export; they do not imply independent
clock precision beyond the supplied timestamps.

| Scope | Interval | n | p50 seconds | p95 seconds |
| --- | --- | --- | --- | --- |
| Global | Accepted -> anchored post | 69 | 22.462 | 1542.098 |
| Global | Accepted -> acknowledgment, ordered subset | 57 | 3.592 | 7.462 |
| Global | Acknowledgment -> post, same ordered subset | 57 | 19.151 | 1539.418 |
| Project | Accepted -> anchored post | 3 | 46.492 | 393.257 |
| Project | Accepted -> acknowledgment, ordered subset | 2 | 2.528 | 4.928 |
| Project | Acknowledgment -> post, same ordered subset | 2 | 41.564 | 390.729 |

The project p95 is the maximum of only three pairs; it is not a stable fleet
tail estimate. Eight global and one project paired messages were acknowledged
**after** posting; four more global pairs lack acknowledgment timestamps.
Exclude these from the acknowledgment partition, while retaining them in total
latency. Acknowledgment is a receipt action, not notifier delivery, paste or
model consumption. Do not rename accepted-to-ack as delivery delay or
ack-to-post as model think time. For each ordered row the two intervals sum
exactly to total latency. Their aggregate percentiles must not be added, and
the total table uses a larger sample set.

| Requested component / metric | Current measured coverage |
| --- | --- |
| Delivery/notifier; idle wait/throttle | Not separately observed. Accepted-to-ack spans multiple possible activities. |
| Startup/resume/adoption; warm/fresh classification | Unknown; no lifecycle or CLI-instance mapping. |
| Model/provider and tool intervals | Unknown; no native consumption/output events or tool boundaries. The entire accepted-to-post interval remains unattributed to these components. |
| Post commitment -> owner-chat render | Unknown; no browser observations. |
| Input/cached/output tokens, cache-hit ratio, context tokens, notes bytes | Unknown; no session usage or notes snapshot. No defaults substituted for measurements. |

The global tail is about 25.7 minutes despite a 22.5-second median. For the
ordered subset, the ack-to-post p95 is about 25.7 minutes, so a short typical
receipt interval alone cannot explain the tail. This warrants correlating the
slow messages with lifecycle, model and tool events before choosing a fix;
these joins cannot attribute the tail to any one cause or prove a deployment
improvement. The parent's ranked recommendations remain conditional.

### Deployed wake-fix verification and remaining limits

`aq task show d4f7a2c9-8e15-4b63-a0d1-6c9b3e5f8a72 --json` returned
`completed`, revision 5. That predecessor concerns project-supervisor reads;
it does not grant this worker supervisor telemetry access. `aq commands` and
`aq whoami` still expose no `session.events`, `session.usage`,
`platform.diagnostics` or deployment read. `aq message inbox --json` returned
no messages and `has_more: false`; no additional export arrived there.
Scoped searches for `supervisor latency` and `2d7f4b91` located the evidence
record above; searches for `digest suppression` and `supervisor session usage`
returned no additional runtime wake or usage evidence.

The exporter reports that `2d7f4b91` could not be resolved in aq-platform/
aq-server using its local object database or GitHub commit API. This attempt
did not repeat those external checks. Neither deployed server nor fleet revision
is attested by this record, so neither ancestry nor effectiveness is verified.
The current source mechanisms and necessary restart/adoption and due-digest
observations are described in the preceding follow-up. The new rows contain no
delivered cursor, restart, adoption, digest finding identity or composition
events. Receipt cursors cannot substitute for those observations. Consequently
**Restart/adoption replay suppression and unchanged digest suppression remain
unverified in production**, for both scopes.

This update completes retention and arithmetic for the supplied real samples.
The full criterion remains unmet for component attribution, cache/context
metrics and deployed wake verification. Required additional evidence is an
authorized correlated supervisor event/usage export and server/fleet revision
attestation, including restart/adoption and unchanged due-digest observations.
No production behavior, settings, deployment or task state was changed.

### Checks for this update

`python3 docs/investigations/supervisor-latency-summary.py` passed with
81 rows, 72 pairs and 59 ordered receipt partitions, reproducing the table.
`python3 /tmp/check-latency-export.py` passed: every CSV row exactly matches
the authorized export; the original document is preserved apart from the
historical coverage correction and this appended update; no trailing whitespace.
`diff -u /tmp/supervisor-latency-before.md docs/investigations/supervisor-latency.md`
was reviewed (exit 1, expected differences), along with the full new CSV and
summary script. Prior attempts' Rust checks above were not rerun or counted as
passes here. Runtime telemetry checks were unavailable; Rust builds, database
tests, Clippy, formatting and migration checks were not run for these evidence
and documentation changes. Git inspection remains unavailable without `.git`;
no commit or push was attempted.

## Measurement follow-up: 2026-12-09, post-merge recheck

Task `87730f89-2a0b-4ef7-814b-909813d65b32`, content revision 12, attempt
`df0806a1-a854-57ab-9bdd-76dbe15c4e83`. Delivery merged current main into this
branch after the previous result's hold expired. This section rechecks the
retained evidence and the wake-fix source on the merged tree. It adds no
samples and does not repeat the parent task's proposals.

### Evidence availability, unchanged

At 19:48–19:50 UTC, `aq whoami` and `aq commands` still listed no
`session.events`, `session.usage`, `platform.diagnostics` or deployment read
for this worker. `aq message inbox --json` returned no messages
(`has_more: false`). Scoped searches found no new evidence for `supervisor
latency`, `2d7f4b91`, `session.usage`, `digest suppression` or `owner message
first supervisor post`. The only export is still knowledge record
`5b640412-8191-451a-99ec-a3c7cddeb5cc`.
`python3 docs/investigations/supervisor-latency-summary.py` reproduces the
2026-12-09 table unchanged: 81 rows, 72 pairs; global p50/p95 22.462 s /
1542.098 s; project 46.492 s / 393.257 s.

### Correction: `2d7f4b91` is a task, not a commit

`aq knowledge search 'supervisor wake'` returned task
`2d7f4b91-8a3e-4c56-b0e1-9f8a7c6d5e42`, “Supervisor mail notifier replays
stale inbox cursors as new messages”. Its state is `completed`, revision 7,
verification `unverified`. Its criteria end with “Verified against a running
supervisor in which a re-read inbox produces no further notice.” So the
earlier sections' “commit `2d7f4b91`” and the exporter's failed commit lookup
used the wrong kind of identifier. Task `ca5f8831-8694-45ca-84ad-a78b3b26f509`
(owner mail waiting behind the input throttle; unchanged digests counting as
wakes) is also `completed` and `unverified`. Neither task's retained result
appears in `aq result review list` (10 items, `complete: true`), so this
worker cannot read their merged revision. Neither the deployed server nor the
fleet is shown to contain either fix. The open question is now “is the
revision that completed tasks 2d7f4b91 and ca5f8831 deployed on the server
and fleet?”, which still needs a deployment read.

### Source on the merged tree

The merged tree changes one source observation above. `pointer` and its test
`pointers_name_mail_without_pasting_its_body_or_sender_text` are gone.
`crates/aq-supervisor-host/src/session/deliver.rs` now pastes mail **inline**
as bounded JSON (`INLINE_PREFIX`, 4096-byte terminal line). It reads owner
mail first, and gives byte continuations (`body_read`) and page continuations
(`inbox_read`) only when the bound requires them. The “body-less wake pointer”
recommendation is therefore implemented in source, not yet shown deployed.
Owner and central-supervisor mail bypass the throttle (`unthrottled`, lines
70–75); system mail and digests still wait. The packed-cursor journal and
digest finding-set suppression are unchanged from the earlier description.

Focused tests on the merged tree (Rust unit tests; no database needed):

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-supervisor-host --lib --locked -- session::deliver` | 9 passed, 0 failed. Includes `recovery_prefers_an_input_journal_over_a_stale_checkpoint`, `owner_and_central_mail_skip_the_throttle_but_system_mail_waits`, `short_owner_mail_eliminates_body_read_round_trips`, `terminal_bound_keeps_unrepresented_mail_queued_and_cursors_independent`, `mixed_batches_spend_the_shared_budget_on_owner_mail_first` |
| `cargo test -p aq-playbook-domain --lib --locked -- supervisor_digest` | 28 passed, 0 failed. Includes `an_unchanged_finding_set_gives_no_delivery` |

Both ran with `CARGO_TARGET_DIR=/tmp/aq-target`. These tests verify source
behaviour only. They are not production observations of restart/adoption
replay suppression or unchanged-digest suppression. Those two items remain
**unverified in production** for both scopes. Component attribution, p50/p95
for each component, and cache/context metrics also remain unmeasured, for the
reasons given in the previous follow-up.

### Remaining evidence needed

1. A deployment read showing that the server and supervisor-fleet revisions
   contain the results of tasks 2d7f4b91 and ca5f8831.
2. An authorized, correlated `session.events`/`session.usage` export for the
   global supervisor `ea5785f9-3da2-4bf4-8f64-e9558147b2f3` and at least one
   project supervisor. It must cover a restart/adoption and two due digest
   intervals with unchanged findings.

This worker's grants cannot produce either. No production behaviour, setting,
deployment or task state was changed.

## Revision 14 recheck after the second main merge

Attempt `26737015-5eba-5363-89b6-310bafadfa47`, 2026-12-09. The runner
reports a clean merge of main `33ad8de5047a1d7801781451dc74be99b1a629b4`.
At 20:56 UTC, `aq commands` and `aq whoami` again exposed no session telemetry
or deployment reads. `aq message inbox --json` returned zero messages and
`has_more: false`. No broader interface or principal was used.

The authorized knowledge record `5b640412-8191-451a-99ec-a3c7cddeb5cc` was
read again with `aq knowledge show ... --json`. All 81 retained CSV rows,
including null cells, exactly match that export. The summary script again
reproduces 72 anchored pairs and the percentiles above. No new component,
usage, lifecycle, digest or deployment evidence was supplied. Search results
are not proof of exhaustive absence: the `supervisor wake` search reported
partial coverage (`scan_budget`).

The acceptance criterion remains unmet for the measured component breakdown,
cache/context metrics and production wake verification. The needed evidence
is still the correlated telemetry export and server/fleet revision attestation
listed above. No production code or task state was changed; this recheck does
not undertake any parent or sibling implementation task.

Recheck commands and outcomes (Rust output under `/tmp/aq-target`):

| Command | Outcome |
| --- | --- |
| `python3 docs/investigations/supervisor-latency-summary.py` | Exit 0; 81 messages, 72 pairs, unchanged p50/p95 |
| `python3 /tmp/check-latency-export.py` | Exit 0; every CSV row matches the newly read export |
| `cargo test -p aq-supervisor-host --lib --locked -- session::deliver` | Exit 0; 9 passed, 0 failed, 0 ignored |
| `cargo test -p aq-playbook-domain --lib --locked -- supervisor_digest` | Exit 0; 28 passed, 0 failed, 0 ignored |
| `cargo fmt --all --check` | Exit 0 |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 0 |
| `python3 scripts/migration_catalog.py` | Exit 0; 250 migrations |
| `python3 scripts/renumber-migrations.py --check` | Exit 2; Git history and `origin/main` unavailable |
| `python3 scripts/build-budget.py` | Exit 0; ceilings only, without the main-branch ratchet |

The two Rust suites test source behavior; they are not deployed-session
observations. Database-backed and production telemetry checks were unavailable.
Git fetch/merge could not be repeated without `.git`; the runner supplied the
merged tree. No commit or push was attempted.
Feature-variant Clippy and database integration suites were not run: this
attempt changed only the investigation document and touched no feature path.

## Recheck 2026-12-11 after the owner's retry override

Attempt of 2026-12-11, started after the owner overrode the hold
`lineage_retry_budget_exhausted`. The checkout is retained task commit
`4bf2f57f`. Main was not merged this time, and `/aq/main` was not supplied.

- `aq commands` still lists no `session.events`, `session.usage`,
  `platform.diagnostics`, supervisor-inspection or deployment-status read.
- `aq message inbox` returned zero messages (`has_more: false`). The only new
  task comment is the owner's retry override.
- Prerequisite `d4f7a2c9` (project-supervisor session reads) is now
  `completed`. A supervisor should therefore be able to produce the
  correlated export that this worker cannot. One request was sent to the
  global supervisor: message `74edd389-adc6-40c4-9075-3919848a425c`,
  operation `858a2bc8-63ad-455f-a60a-a32512f71baf`, disposition `queued`. It
  asks for the per-sample session.events/usage rows, the deployed
  server/fleet revisions and restart/digest wake evidence. There was no reply
  before this attempt ended.
- `python3 docs/investigations/supervisor-latency-summary.py` gave exit 0
  with the same 81 messages, 72 pairs and p50/p95 as above.

The criterion is unchanged and remains not met for component attribution,
cache/context metrics and production wake verification. No production code
changed.

## Recheck 2026-12-13: telemetry command exists, worker cannot read it

Attempt `4351955f-cf56-51de-8224-e640b5be278c`, 2026-12-13 ~06:00 UTC. The
runner merged main `8998bb3f` cleanly into retained task commit `0dda9c1b`.
Prerequisite `923feb59` (supervisor-session telemetry read, PR #693) is
completed. The owner's 2026-12-13 comment names the deployed command
`session.supervisor.telemetry`, keyed by `conversation_id`.

**Telemetry access from this worker.**
`aq run session.supervisor.telemetry --param conversation_id=ea5785f9-3da2-4bf4-8f64-e9558147b2f3 --json`
answered `owner_only` ("This command has no route for this principal",
operation `fe855b17-92e0-4d35-8681-e63799c2d67c`). A second call with
`conversation_id=fa8ec013` got the same answer. `aq commands` for this attempt
lists no session, telemetry, diagnostics or deployment read. The command is
supervisor/owner-scoped, so this worker profile cannot export supervisor
telemetry.

**Deployment evidence now recorded (knowledge
`6b1f0c2e-4a7d-4e59-9c3a-2f8e1d7b5a90`, project supervisor, 2026-12-11
~16:40Z).**
- Deployed aq-server was `6c648d12813601a7c39d090c1b52eb84ada10d21`
  (boot `35a69f94`, 16:07Z).
- Task `2d7f4b91` (stale inbox cursor replay) became PR #389, merge
  `87bd0d93`.
- Task `ca5f8831` (owner mail behind the throttle; unchanged digests as wakes)
  became PR #402, merge `aa06139a`.
- A GitHub compare reports both merges as ancestors of `6c648d12`
  (`behind_by=0`).
- The server-side fixes were therefore deployed as of 2026-12-11. Fleet worker
  install revisions are **not** verified.
- The same record notes, qualitatively, that unchanged-findings digests still
  reach the project supervisor as inline mail and wake it (16:06Z digest, 9
  findings all unchanged). Deployment-verification nudges also wake it. This
  is not quantified. Without per-turn wake-cause telemetry it can be neither
  confirmed nor refuted as a suppression failure.

**Still unavailable to this profile.**

| Interval or metric | Status |
| --- | --- |
| Accepted to first post, accepted to ack, ack to post (p50/p95) | Measured: 81 messages, 72 pairs; values unchanged (top of this doc) |
| Delivery/notifier delay | Unavailable: needs per-turn delivery timestamps |
| Idle wait / input throttle | Unavailable |
| Harness startup/resume | Unavailable |
| Model think time; tool round trips | Unavailable |
| Token usage, cache read/write, context size | Unavailable |
| Restart/adoption repeat-cursor wakes | Unverified in production; source tests only |
| Unchanged-digest wake suppression | Unverified; qualitative counter-indication above |
| Server revision contains wake fixes | Attested by knowledge `6b1f0c2e` |
| Fleet worker revisions | Unverified |

**Handoff.** One request went to the global supervisor: message
`18147b45-327a-474d-b75e-1f89557568f9`, operation
`dc8fe8a3-07c8-4fc5-b2d0-73bf1180ddc1`, disposition `queued`. It asks the
supervisor to run `session.supervisor.telemetry` for conversations
`ea5785f9`, `fa8ec013` and `0890c907` over the sample window, including one
restart/adoption and two unchanged-digest intervals, and to save the rows and
the fleet revisions as project knowledge. A later attempt, or a profile with
that read, can then compute the component split from those rows without double
counting. `aq message inbox` returned zero messages at the start of this
attempt. No production code, setting or task state was changed.

Checks: `python3 docs/investigations/supervisor-latency-summary.py` exit 0,
same 81 messages, 72 pairs and p50/p95. No Rust code changed, so no cargo
check was rerun.

## Measurement 2026-12-13: 982-turn supervisor telemetry sample

Attempt `3588031f-96b1-5354-9adf-9e82412da98f`, 2026-12-13, under owner
decision `06c09051` (comment `7c25fdcc`). Before editing, the checkout was
checked against retained commit `adf65e49`: the retained patch (sha256
`b134a9ec…f1e6`, verified) reverse-applies cleanly to `/aq/work`, so its
changes were already present. This worker still cannot run
`session.supervisor.telemetry`. The global supervisor ran it and saved the
rows as project knowledge: summary `2d6c08ce-4f7b-4a02-b92e-4d3ed5471304`,
time-range correction in comment `6a1f3c8e`, and raw CSV parts `57d6f552`,
`ebcb45fe`, `2f5c5399`, `f1f0a9ef` and `2fd9010c`.

**Separate windows.** This sample covers 2026-12-12 03:15:16Z to 2026-12-13
06:01:11Z (Unix ms `1797045316010` to `1797141670863`). The 81-message sample
at the top of this document (knowledge `5b640412`) covers the seven days
ending 2026-12-08 07:15Z. The windows do not overlap, and no row can be
joined across them. Their numbers are reported separately and must not be
combined.

**Retained data and reproduction.** The 982 rows (one per `turn_started`)
are in `supervisor-telemetry-turns-2026-12-12.csv`.
`python3 docs/investigations/supervisor-telemetry-summary.py` checks the row
invariants and prints every figure below. Percentiles are nearest-rank.

| Conversation | Scope | Turns |
| --- | --- | --- |
| `ea5785f9-3da2-4bf4-8f64-e9558147b2f3` | global | 484 |
| `0890c907-cb15-4970-91bc-f10b28e35dac` | project aq-server | 370 |
| `fa8ec013-f4e3-401c-a615-90d7ac9001ff` | project aq-worker | 128 |

### Coverage limits of this sample

- **No owner message or reply IDs.** The rows carry the wake cause
  (`owner_mail`, `inbox_mail`, `digest`, `nudge` or `none`) but no owner
  message ID, wake ID, cursor or `supervisor.post` ID. The export also drops
  `cause_at_ms` (mail creation time), although `wake_ready` records it
  (`session/deliver.rs`). So this sample measures **wake ready -> turn
  finished**, not owner message -> first reply. Time from mail creation to
  `wake_ready` (idle wait, busy wait, throttle) is unmeasured. So is the
  position of the first post inside a turn.
- **114 unpaired finishes.** The telemetry has 1096 `turn_finished` against
  982 `turn_started`. The 114 extra finishes have no retained start and are not
  rows. Their cause is unknown. One candidate: the Claude branch of
  `session/telemetry/native.rs` emits `turn_finished` on every `end_turn`,
  so one turn can finish more than once. Two rows (the last open turns) have
  no finish.
- **Unattributed tail, 51 turns.** At 2026-12-13 04:11:38Z both project
  supervisors relaunched fresh in the same second. From then on their turns
  have UUIDv7 turn IDs, `input_tokens` that include cache reads, and no cache
  writes. This matches the Codex branch of `native.rs`. None of these 51
  turns (38 aq-server, 13 aq-worker; 46 non-launch) is matched to a wake.
  The script reports them as `unattributed_tail`, not as wakes. The global
  conversation is unaffected. The first 8 characters of a UUIDv7 are a
  timestamp, so 7 tail rows share a `turn8` prefix with another row.
- **Model and tool time not separable inside a turn.** The rows give the
  model-span count and token sums, not span durations. `tool_ms` sums
  per-call spans. No turn's `tool_ms` exceeds its duration, but parallel
  calls could still overlap, so `tool_ms` is an upper bound on tool wall time.
  `turn - tool_ms` is a lower bound on model + harness time.
- **Startup duration not in rows.** The rows mark launches (17 fresh,
  22 crash -> renewal, 1 fresh -> renewal, 1 resume -> resume) but carry no
  `launch_started` time. The cost of a launch is visible only as cache writes
  and context size on the first turn.
- **Project owner mail.** Only the global conversation has `owner_mail`
  wakes (29, counting combined causes). Owner messages to project
  supervisors appear to arrive as `inbox_mail`. They cannot be told apart in
  these rows.

### Interval breakdown (wake ready -> turn finished)

Each wake turn is split into three non-overlapping intervals:

- **delivery** = `wake_delivered - wake_ready`. Cursors are saved, then the
  text is pasted into the CLI.
- **pickup** = `turn_started - wake_delivered`. The CLI records the input.
- **turn** = `turn_finished - turn_started`. Model, tools and harness.

They sum to `ready_to_finish`. All values are p50 / p95 in seconds.

| Scope, wake cause | n | delivery | pickup | turn | tool sum (upper bound) | turn - tool sum |
| --- | --- | --- | --- | --- | --- | --- |
| global, owner_mail | 29 | 0.088 / 0.169 | 0.159 / 0.424 | 19.556 / 54.752 | 1.253 / 3.535 | 18.415 / 49.230 |
| global, inbox_mail | 293 | 0.096 / 0.170 | 0.131 / 0.493 | 9.740 / 35.070 | 0.420 / 4.349 | 9.266 / 30.656 |
| global, digest | 118 | 0.085 / 0.128 | 0.147 / 0.472 | 7.062 / 23.344 | 0.482 / 3.299 | 6.155 / 20.302 |
| global, nudge | 20 | 0.082 / 0.119 | 0.103 / 0.263 | 6.224 / 39.989 | 0.368 / 3.590 | 6.014 / 24.709 |
| aq-server, inbox_mail | 245 | 0.096 / 0.149 | 0.133 / 0.432 | 13.668 / 45.518 | 0.920 / 6.273 | 12.592 / 40.432 |
| aq-server, digest | 60 | 0.089 / 0.142 | 0.167 / 0.407 | 8.505 / 33.825 | 0.672 / 3.313 | 8.222 / 30.512 |
| aq-worker, inbox_mail | 57 | 0.082 / 0.283 | 0.205 / 0.638 | 30.423 / 106.174 | 2.630 / 23.039 | 28.666 / 78.779 |
| aq-worker, digest | 34 | 0.079 / 0.167 | 0.186 / 0.451 | 8.700 / 30.162 | 0.678 / 2.122 | 8.017 / 28.475 |

Global owner-mail wakes take 19.726 s at p50 and 54.893 s at p95 from wake
ready to turn finished, with a maximum of 57.039 s. No reply-post ID is present;
these intervals do not establish whether or when a durable reply was posted.

A combined cause (for example `inbox_mail+owner_mail`) is counted once, under
the first of owner_mail, inbox_mail or digest that it contains. One
global inbox_mail turn has no finish yet.

**What this shows for this window:**

1. Delivery and pickup are small. Together they are about 0.25 s at p50 and
   under 1 s at p95 in every group. No single interval exceeds 1.63 s. The pointer paste and
   the CLI consuming it are not where the time goes.
2. Turn time dominates. For global owner mail, summed tool spans have a
   1.253 s median against a 19.556 s turn median. Their ratio is not a
   per-turn time share. The residual includes model, provider and harness
   time; the export cannot isolate thinking. Model-span count is 6 at p50
   and 15 at p95; per-turn maximum context is 84k at p50 and 145k at p95.
   Context size for each individual model span is not exported.
3. Busy wait is visible but unmeasured. In 4 of 29 global owner wakes, the
   wake was ready less than 1 s after the previous turn finished. The same
   holds for 56/293 global inbox, 63/245 aq-server inbox and 16/57 aq-worker
   inbox wakes. Those wakes were probably queued behind a running turn, but
   the wait itself needs `cause_at_ms`.
4. The historical global p95 of 1542 s (week ending 2026-12-08) exceeds
   every owner-wake interval in this later sample (maximum 57 s). Different
   windows and absent causal joins prevent locating that tail. Pre-wake
   outage, restart, busy wait or throttle are hypotheses to investigate,
   not measured explanations.

### Session warmth, cache and context

| Conversation | Cache read share | Context p50 / p95 / max (tokens) | Output tokens |
| --- | --- | --- | --- |
| global | 0.9870 (all 484 turns) | 89,450 / 146,595 / 156,791 | 884,043 |
| aq-server | 0.9878 (332 Anthropic-shape turns); 0.9820 (38 tail turns) | 95,995 / 153,585 / 164,571 | 895,077 + tail |
| aq-worker | 0.9722 (115 Anthropic-shape turns); 0.9753 (13 tail turns) | 88,123 / 154,964 / 171,696 | 661,126 + tail |

For Anthropic-shape turns, read share is cache read / (cache read + cache
write + uncached input). For tail turns, where input already includes cache
reads, it is cache read / input. Context is the per-turn maximum
`context_tokens`.

- **Prompt caching works on warm turns.** More than 97 % of input tokens are
  cache reads. Warm wake turns write a median of 2.4k to 12.6k cache tokens.
- **Launch turns are cold.** First turns after a launch write a median of
  22.5k (global), 30.4k (aq-server) and 32.8k (aq-worker) cache tokens.
  They start at a 32k to 40k context, against 84k to 99k on warm turns. The
  launch turn itself (median 17 s to 36 s) is not much longer than a warm
  turn, but the launch-to-first-turn time is unrecorded.
- **Crash restarts are frequent.** There were 22 crash restarts in
  about 27 hours (global 8, aq-server 10, aq-worker 4), each followed by a
  fresh renewal launch, and 1 resume restart (global `2db7fb64`). The crash
  cause is not in the rows. A fresh conversation resets carried context;
  provider-cache invalidation and the relative latency cost of crashes
  versus threshold renewals are not established by these observations.
- **Context runs near the renewal threshold.** Context p95 is 147k to 155k,
  with a maximum of 172k, against the 150k default. Turns with wake `none`
  outside the tail (renewal follow-ons and post-launch turns) have a median
  context of 154k for global (n=10) and aq-server (n=14). They look like
  renewal handoff turns: about 17 s each, before the fresh launch.

### Wake fixes: restart/adoption and unchanged digests

**Repeated delivered-cursor wakes across restart/adoption: not verified.**
None of the 24 restarts was followed by an immediate wake. The first
attributed wake came 24.2 s to 1057.8 s after the restart turn started
(mostly `inbox_mail`). For 5 restarts the first later wake falls in the
unattributed tail. Without wake or message IDs, re-delivery of a
pre-restart cursor cannot be ruled out. This is the evidence available, not
proof.

**Repeated unchanged-findings digest wakes observed on project supervisors.**
The export compares each digest wake's `findings_digest` with the
conversation's previous one.

| Conversation | Digest wakes | Unchanged-findings wakes |
| --- | --- | --- |
| global | 118 | 0 |
| aq-server | 63 | 3 |
| aq-worker | 34 | 11 |

The 14 unchanged wakes each cost a full turn: 8.321 s at p50 and 28.957 s at
p95, 67 model spans and 20,452 output tokens in total. For aq-worker, 6 of
the 10 gaps between unchanged wakes are 61.0 to 62.6 minutes, and the others
are 96.9 to 312.0 minutes. Something re-delivers an unchanged digest
about hourly. In this tree, `should_deliver` compares only with the last
*delivered* digest, so that path should not re-send. The hourly sender has
not been identified.

**Revisions.** The deployed aq-server contained PR #389 (`2d7f4b91`) and
PR #402 (`ca5f8831`) as of 2026-12-11 (knowledge `6b1f0c2e`). Summary
`2d6c08ce` records both fleet workers at `0.5.1+9b5472a2467cf757babd69274b69b16313171603`.
This workspace has no git history, so ancestry was not checked.

### Updated recommendations (this sample)

These refine the ranked table above. Gains are bounded by what the sample
measured.

1. **Fix unchanged-digest re-delivery to project supervisors.** Find the
   roughly hourly sender and gate it on the last delivered findings digest.
   Saves the 14 measured turns per 27 h (11 of them on aq-worker), about
   8 s each.
2. **Find and fix supervisor crashes.** 22 crash -> renewal restarts in
   27 h lead to fresh context. Measure startup time and provider-cache reuse
   before attributing a larger warmth cost to crashes than to renewal.
3. **Restore wake attribution and add the missing fields to the export.**
   Fix wake attribution for the post-04:11Z transcript shape, so that
   `turn_started` carries a `wake_id`. Export `wake_id`, message IDs and
   `cause_at_ms`, so owner message -> wake ready (busy wait and throttle)
   and replay across restarts can be measured.
4. **Look for the remaining latency in model turn time, not delivery.**
   Delivery and pickup are already under 1 s. Turn time comes from the
   number of model spans over a 90k to 150k context. Inline bodies
   (recommendation 2 above) and lower reasoning settings act on that number.
   Benchmark them before changing defaults.
5. **Thinking indicator.** The 0.25 s from wake ready to turn start means
   a reliable consumption event can drive a "reading/working" state almost
   immediately. Paste delivery alone cannot establish reading. Model and
   tool span events can refine it when a native feed is available.

### Criterion status after this sample

| Item | Status |
| --- | --- |
| ≥10 real samples with IDs and timestamps, or explicit coverage limits | 982 turns with turn IDs and ms timestamps (29 global owner-mail wakes); owner message/reply IDs unavailable, limits stated above |
| Delivery, idle wait/throttle, startup/resume, model, tool intervals without double counting | Delivery, pickup and turn split measured without overlap. Idle wait/throttle unmeasured (no `cause_at_ms`). Startup duration unmeasured, warmth cost measured. Model and tool split only as bounds. |
| p50/p95 and cache/context metrics | Reported above |
| No repeated delivered-cursor wakes across restart/adoption | Not verified (no wake IDs); no immediate post-restart wake observed |
| Unchanged-digest suppression | No unchanged wake observed for global (0/118); 14/97 project digest wakes repeat findings; sender and suppression path remain unidentified |

No production code, setting or task state was changed by this attempt.

## Consolidation and handoff: 2026-12-20

The supplied task `head` and `base` both pointed to `7d87d2126`; there was
no `prepared` ref or listed conflict path. Supplied main is
`14dc99eedce608195345ae54f83c5f44abfcc7e5`. A disposable clone of the
read-only history fast-forwarded to that main without conflicts. After the
complete merged tree was copied to the workspace, AQ's authorized commit
endpoint recorded the merge as
`ef3a1e2746e11001e0e6494c8f6976bf3da5f2c3` (`effect: applied`). This is an
AQ-recorded integration, not just a merge in a discarded clone. All later
task edits affect this report only. No unresolved paths remain. The mounted
history is frozen; a newer live main and publication remain AQ's responsibility.
No version or migration number was allocated.

The `aq` executable is absent, so authorized reads used its existing command
surface over `/aq/channel/aq.sock`: `GET /api/v1/commands`, and `POST
/api/v1/commands/{name}` with a `params` object. Reads included `whoami`,
`comment.list` (limit 100, no next page), `task.show` for each of the five
existing IDs, `knowledge.show` for `5b640412-8191-451a-99ec-a3c7cddeb5cc`,
and `server.deployment`. No alternate principal was used. Discovery exposes
no `session.*` or `platform.*` read to this worker. The knowledge record
remains revision 1, `verification: unverified`; all 81 CSV rows exactly
match its authorized export, including nulls. This verifies retention and
arithmetic, not the original production query or causal reply matching.

The December 20 deployment read (17:26 UTC) reports server revision
`8fdd024233acf1ebe2227b46b4bbff065ec081ef`. Each following ancestor check
against that revision passed in `/aq/git-source`:

| Follow-up | Merge present in deployed server history |
| --- | --- |
| Stale-cursor replay task `2d7f4b91` / PR #389 | `87bd0d93b` |
| Owner throttle and digest task `ca5f8831` / PR #402 | `aa06139af` |
| Bounded inline delivery / PR #553 | `9184af401` |
| Activity read / PR #542 | `5db160e7e` |
| Retained send identities / PR #641 | `1b9b5cecd` |

These establish server source ancestry only. Fleet installation, effective
replay suppression, the sender of repeated project digests, native thinking
signals and dashboard rendering still require runtime evidence. No new
supervisor messages, benchmark requests or task mutations were made.

Current checks (earlier dated check results above were not reused as passes):

| Exact command | Outcome |
| --- | --- |
| `python3 docs/investigations/supervisor-latency-summary.py` | Passed: 81 messages, 72 anchored pairs, 59 ordered receipt partitions; reproduces reported percentiles |
| `python3 docs/investigations/supervisor-telemetry-summary.py` | Passed: 982 turns, 29 global owner-mail wakes, 14 unchanged-findings project digest wakes; reproduces reported intervals/cache/context figures |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo cargo fmt --all --check` | Passed, exit 0 |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/migration_catalog.py` | Passed: 334 migrations |
| `GIT_DIR=/tmp/aq-latency-merge/.git GIT_WORK_TREE=/aq/work PYTHONDONTWRITEBYTECODE=1 python3 scripts/renumber-migrations.py --base origin/main --check` | Passed: zero new migrations, no renumbering needed; frozen supplied-main comparison |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo python3 scripts/check-test-targets.py` | Passed: all integration entry points have Cargo targets. Initial invocation without `CARGO_HOME` failed because the environment has no `HOME`; rerun uses the task-specific Cargo directory. |
| `python3 /tmp/check-supervisor-latency-handoff.py` | Passed: 8,592 baseline paths audited; only this report differs from supplied main; 81 rows exactly match the knowledge export; five task IDs/statuses, deployment ancestry, links, whitespace and conflict-marker checks pass |

The full report diff against supplied main was reviewed. Clippy, Rust runtime
tests and feature variants were not run for this documentation-only change.
Production component timings and a matched profile/quality comparison remain
unverified. No generated build output is retained in the workspace. AQ handles
final commit recording and publication; hosted delivery checks remain pending.
