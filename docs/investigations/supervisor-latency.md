# Supervisor response latency investigation

Date: 2026-12-05. Assignment: `3a0f6c29-c4d1-4e58-b7a4-6f9e1d8c2b31`.
Scope: global and project supervisors; investigation and draft proposals only.
No production code, settings, deployments, or supervisor sessions were changed.

Current evidence status (2026-12-09, task revision 14): 81 retained messages,
72 anchored replies; global accepted-to-post p50/p95 **22.462 / 1542.098 s**,
project **46.492 / 393.257 s**. Component attribution, cache/context metrics
and production wake-suppression verification remain unavailable. Server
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
