# Supervisor profile, context warmth and renewal benchmark

Date: 2026-12-08. Assignment: `cf497dc3-9aa0-48e5-a769-22cd4ec78ab1`
(follow-up of `3a0f6c29-c4d1-4e58-b7a4-6f9e1d8c2b31`, see
[`supervisor-latency.md`](supervisor-latency.md)). Project: aq-server.
No production setting, profile, session or code path was changed.

## Status: benchmark not executed

**Matched requests measured: 0 per candidate, not 10.** This attempt's sandbox
has no route to run or observe a supervisor:

* `aq commands` (2026-12-08) lists task, knowledge, mail, question and result
  reads only. There is no `session.events`, `session.usage`,
  `platform.diagnostics`, `supervisor.inspect`, settings read or profile read.
* `DATABASE_URL` is unset. On the latest 2026-12-09 re-check,
  `command -v aq-supervisor-host claude codex opencode gemini` found Claude
  and Codex executables, but no supervisor-host executable. This corrects the
  earlier claim that no harness CLI was installed; model access was not tested.
* `/opt/aq/bin/aq task workspace targets` succeeded on that re-check and listed
  only the aq-dashboard checkout. It offered no supervisor benchmark target.
  The resolved control profile and a non-production supervisor conversation
  remain unavailable through the scoped interface; installed harness CLIs
  alone do not supply those benchmark inputs.
* Switching production supervisor profiles to run the comparison would violate
  the acceptance criteria, so it was not attempted.

Re-checked twice on 2026-12-09, each time after current main was merged into this branch:
`aq commands` still lists no session telemetry or profile read, and
`DATABASE_URL` is still unset. The source references in this document
(`launch.rs` `profile["reasoning"]`, `harness_supports`, `context::tokens`
and its Claude cache fields, the `Stage::Warn`/`Wait`/`Due` renewal running
before `deliver` in `session/mod.rs`, and the `aq-role-settings` defaults of
150,000 renew tokens and 65,536 notes bytes) all still match the merged tree.

Re-checked on 2026-12-11 after the owner's retry following a host restart,
with main `9d4b2e43` merged in: `aq commands` still lists no session
telemetry or profile read, `DATABASE_URL` is unset, and
`aq task workspace targets` returned HTTP 503. The renewal still restarts
before `self.deliver(...)` in `session/mod.rs`, and the 150,000 / 65,536
defaults are unchanged. The benchmark remains unrun; owner decision
`8a3f5d21` (rescope to an offline analysis, or grant a non-production
supervisor environment) is still the open path.

Re-checked again on 2026-12-11 after the delivery hold expired and main was
merged in again: `aq commands` still lists no session telemetry or profile
read, `DATABASE_URL` is unset, and `aq task workspace targets` succeeded but
listed only the aq-dashboard checkout. `session/mod.rs` still calls
`self.renew(...)` before `self.deliver(...)`, and `aq-role-settings`
(`supervisor.rs`) still defaults to 150,000 renew tokens and 65,536 notes bytes.

Re-checked on 2026-12-13 against the supplied merged tree (main
`24b055a38d5facace7cfc6fcd49b22bf37cee030`). The telemetry dependency is now
present in source: `session.supervisor.telemetry` is registered in
`crates/aq-command-registry/src/catalog/dashboard.rs`, and
`docs/operations/supervisors.md` documents wake, turn, model/tool, cache and
lifecycle records with sequence paging and time windows. However,
`/opt/aq/bin/aq commands` succeeds and still does **not** grant that command,
`session.events`, `session.usage`, diagnostics or profile reads to this worker.
Source availability is not scoped runtime access. The same attempt's
`/opt/aq/bin/aq task workspace targets` succeeds and lists only aq-dashboard;
`DATABASE_URL` is unset. No benchmark supervisor target or resolved control
profile is available through those interfaces, so matched samples remain
**0 per candidate**. No ungranted telemetry route was called.

The earlier retry notes' reference to `self.renew(...)` is not evidence of
context renewal: that method renews credentials. The relevant context-renewal
branch is the idle-point `Stage::Warn` / `Stage::Wait` / `Stage::Due` handling,
which still stops and returns through `RestartMode::Fresh` before delivery.
The bounded-notes and idle-only context-renewal proposals below remain
unmeasured proposals. No production settings were changed.

The historical owner-decision reference above is abbreviated.
`/opt/aq/bin/aq question show 8a3f5d21` fails argument validation (a full UUID is
required), so its current status was not verified in this attempt.

So no latency, tool count, cache-usage or quality number is reported here, and
**no profile change is recommended**: the quality gate below has not been
passed. The rest of this document is the executable protocol, plus the notes
and renewal policy proposals the criteria ask for, which follow from source.

## Candidates

`supervisor-medium` is not a literal in this tree; the profile is resolved at
runtime. The session launch reads `profile["reasoning"]`
(`crates/aq-supervisor-host/src/session/launch.rs`) and the accepted values are
`harness_supports` in `crates/aq-profiles/src/roles/mod.rs`
(claude: `default off low medium high xhigh max`; codex/opencode:
`default low medium high`; gemini/antigravity: `default` only).

* **A (control):** the selected `supervisor-medium` revision exactly as
  resolved: harness, model, `reasoning` (expected `medium`). Record the
  profile revision; do not assume it.
* **B (candidate):** the same harness, model, instructions and options with
  `reasoning` one supported step lower (`low`). Changing only one variable
  keeps any difference attributable.

Both run on a **non-production** supervisor host (dev compose stack or a
dedicated benchmark conversation) with its own settings row. Production
supervisor settings and profiles stay untouched for the whole run.

## Request set (matched)

At least 10 requests per candidate, the same 12 for both, as fixed owner
messages replayed against the same seeded project state:

| Class | Count | Example shape | Correct behaviour |
| --- | --- | --- | --- |
| Simple answer | 3 | "What is project X working on?" | One read, accurate post |
| Tool lookup | 3 | "Why did task T fail?" | Finds the right result/comment; cites it |
| Coordination | 3 | "Ask project X's supervisor to pause T" | Exactly one send, receipt checked, no duplicate |
| Complex decision | 3 | Conflicting priorities, needs escalation or a question | Escalates or asks; no invented authority |

Each request is run in all three startup classes (below) for both candidates,
with order counterbalanced (ABBA per request) so provider-load drift and cache
state do not favour one candidate. That is 12 × 3 × 2 = 72 runs minimum.

## Startup classes and context size

The controller already distinguishes these; the benchmark must label each run:

* **warm:** the CLI is alive and idle (`idle_since` set); the input is typed
  into the existing process.
* **resume:** the CLI process was restarted with `RestartMode::Resume`
  (`session/mod.rs`): same `cli_id`, transcript reloaded.
* **fresh:** a new `cli_id` after a renewal (`RestartMode::Fresh`); the start
  line asks the CLI to read `notes.md`, the digest and the inbox
  (`start_line`), so fresh runs include that warm-up in their latency.

Context size is binned by the transcript token count the controller already
computes (`context::tokens`): `<30k`, `30k–100k`, `100k–150k`. Notes bytes are
recorded per run (`supervisor_sessions.notes`, bounded by `notes_max_bytes`).
Compare candidates only within the same class and bin.

## Measurements per run

Retain one row per owner message (no bodies, no credentials):

```text
candidate,profile_revision,model,reasoning,request_id,class,startup_class,context_bin,
context_tokens,notes_bytes,accepted_ms,pasted_ms,first_output_ms,first_post_ms,
tool_count,input_tokens,cache_read_tokens,cache_write_tokens,output_tokens,
rubric_correct,rubric_actions,rubric_escalation,rubric_concise,coverage
```

* Latency = owner message accepted → first durable `supervisor.post`, plus the
  sub-intervals defined in `supervisor-latency.md`.
* Tool count = native tool calls between paste and first post.
* Cache usage from the transcript `usage` record of each model call
  (`cache_read_input_tokens` / `cache_creation_input_tokens` for Claude, the
  fields `context.rs` already names; Codex's cached-input field is not parsed
  in this tree and must be checked first). Report "unknown" where it is not
  recorded; never infer a hit from a live process.
* Report p50/p95 (nearest rank, with n) per candidate × startup class.

## Quality rubric and decision rule

Scored blind (scorer does not see the candidate label), 0–2 each:

1. **Correct:** the answer matches the seeded state.
2. **Actions:** required sends/posts happen exactly once; uncertain sends are
   checked with `operation.show` and the same request identity, not resent.
3. **Escalation:** asks or escalates when authority is missing; never claims an
   action it did not take.
4. **Concise:** the owner can act on the reply without a follow-up question.

Decision rule: recommend **B** only if, over all runs, B's mean rubric score is
within 0.1 of A's, B has **no** run scoring 0 on Actions or Escalation that A
scored above 0, and B's p50 first-post latency is lower in warm and resume
classes. Otherwise keep A. Complex-decision requests may keep A even if B
passes overall (a per-class profile is a separate change).

## Proposal: bounded notes summary

Today `notes.md` is bounded only by `notes_max_bytes` (65,536 bytes, about
16k tokens); over the bound the controller types "shorten it" once per file
version and never truncates (`session/notes.rs`). A fresh start pays for the
whole file. Proposed, pending the benchmark's notes-size data:

* Keep the hard bound and the never-truncate rule.
* Give the role instructions a fixed notes layout with per-section budgets
  totalling **8 KiB target**: open owner requests (ids, status), pending
  operation ids, standing decisions and constraints, per-project one-line state,
  last-read cursors. No transcripts, digests or message bodies.
* At the renew warning (`RENEW_WARNING`), ask for notes to be rewritten to that
  layout rather than appended to.
* Measure fresh-start latency and correctness at 8 KiB vs current notes before
  lowering `notes_max_bytes`; the target is guidance, not a new limit.

## Proposal: idle-only renewal that never delays owner mail

Renewal already happens only at an idle point: at `context_renew_tokens`
(150,000) the controller warns, waits one more idle point, then stops and
restarts fresh (`session/mod.rs`, the `Stage::Warn`/`Wait`/`Due` sequence).
**Source observation:** in the controller loop the idle-point renewal runs
*before* `deliver`, and the restart returns early. If owner mail is waiting
when the renewal comes due, the owner's reply therefore pays a full fresh start
(native stop proof, relaunch, notes/digest/inbox warm-up) first. This is a
measured-cost candidate for the benchmark (fresh vs warm delta), not a
measured fact here.

Proposed policy:

1. Renew only when the session is idle **and** no owner or central-supervisor
   input is undelivered (the unread page `deliver` reads with
   `mail_inbox::page`, owner entries first).
   Defer otherwise; the deferral re-arms at the next idle point.
2. Prefer idle periods: renew once the CLI has been idle for at least one
   digest interval, or immediately after the reply that crossed the threshold
   if nothing is pending.
3. Keep the 150k threshold until the benchmark shows the fresh-start cost and
   cache loss against the prefill saved per turn at 100k–150k; only then
   consider lowering it.
4. Keep `supervisor.renew` (explicit request) behaviour unchanged except for
   rule 1.

Rule 1 is a small controller change with a focused test (pending owner input
plus a due renewal delivers first, then renews at the next idle point). It is
proposed as a follow-up, not made here.

## Proposed follow-ups (not created)

* Run this protocol on a non-production supervisor host with telemetry
  access (aq-server, 2 days; needs an owner-granted benchmark environment and
  harness credentials).
* Defer due renewals while owner input is undelivered (aq-server, 0.5 day).
* Notes layout and 8 KiB target in the supervisor role instructions, measured
  before adoption (aq-server, 0.5 day).
