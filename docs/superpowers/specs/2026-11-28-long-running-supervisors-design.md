# Long-running supervisors

Date: 2026-11-28. Status: draft for owner approval. Nothing here is built yet.

Implementation spec: `docs/superpowers/plans/2026-11-28-long-running-supervisors.md`.

## 1. Problem

A supervisor today is one bounded CLI turn per mailbox batch. Nothing runs
between turns.

- `aq-supervisor-host serve` polls its control row every 750 ms
  (`crates/aq-supervisor-host/src/service.rs:386`). When mail is waiting it
  reserves a batch, assembles a CentralPlan and a HostPlan
  (`service/plan.rs::assemble`), and launches one turn through the
  aq-session-host guardian (`service/reservation.rs::start_turn`).
- The turn inside the tmux pane is headless, not interactive. Claude runs as
  `claude -p --output-format json --no-session-persistence --tools ""` with
  only the four `mcp__aq__*` tools
  (`src/subscription/claude.rs:111-139`). Codex runs as
  `codex exec --ephemeral --json` (`src/subscription.rs:367-390`). The final
  answer is published as the reply and the process exits
  (`subscription.rs::native`).
- Every turn has a one-hour wall time (`service/plan/descriptors.rs:43`,
  `"wall_time_ms":3600000`). The vendored session host requires a finite
  deadline (`vendor/aq-session-host-0.1.7/src/host_plan.rs:122`). The reply
  credential lives at most 24 h (`src/conversation.rs:54`).
- The role text tells the agent so: "You run only when mail arrives, so act
  in the turn you have" (`service/plan/project_role.txt:23`).

Only three things wake a supervisor:

1. owner messages;
2. a playbook's `supervisor.notify` (host adapter
   `crates/aq-server/src/playbooks/host_adapters/delivery_decisions.rs:155`);
3. hold notices and the grouped "AQ project review" from the hold sweep
   (`crates/aq-playbook-domain/src/scheduling_notices.rs`, table
   `supervisor_hold_followups`, migration 0173).

Failures that never raise a hold never reach a supervisor. On 2026-11-28
these failures kept a live pilot stalled for hours:

- a CPU-bound playbook owner thread;
- a delivery duplicate-publication loop, with one task refused 52 times in 6 h;
- operations stuck `running` because their answer failed the catalog contract;
- lock contention from slot polls;
- the museum project's main branch red for about 9 h, because AQ merged work
  with only the required check green and the app crashed on load.

An interactive Claude Code session found and fixed every one of them by
hand. All 8 supervisors were `idle` with `session_id null`. The museum
supervisor took one turn all day.

A supervisor whose turn errors stays in `failed` until the owner stops and
starts it. When `step` fails, it records `failed_revision`
(`service.rs:408`) and reports "Inspect the prior turn, then stop and start
to continue" (`service.rs:466`). The aq-graph supervisor sat there all day,
and nothing noticed.

## 2. Intent

The owner, 2026-11-28:

> The whole point of the supervisor agents, is to behave like you are here.
> Each supervisor agent is supposed to be a full CLI agent, long running, set
> with a goal of keeping tickets moving and solving problems that come up
> just like you are here.

> They should be long running CLI instances of either claude or codex.

> the global supervisor is meant to be like the main chat interface with the
> human driving the work. There should be one for the whole system. Its chat
> shouldn't be flooded with sweep checks etc. But internally it should still
> be receiving mail and sending mail to the project supervisors, and it
> should be able to read and check on them.

So the design must provide these properties:

- **A persistent session.** Each supervisor is one interactive Claude or
  Codex CLI in tmux. It is started once with a standing goal and runs until
  stopped.
- **Input without new turns.** Mail and a periodic digest are typed into the
  live session.
- **Agency.** The supervisor investigates and acts through the AQ CLI, the
  same way the interactive session did. Code changes go through AQ tickets.
- **One global supervisor.** It is the owner's main chat. It supervises the
  project supervisors and owns platform problems. It keeps its internal
  traffic out of the owner's chat.
- **Standing rules still hold.**
  - Policy lives in playbooks.
  - Every limit is a Setting.
  - Nothing waits on a supervisor or a timer.
  - All agents run in tmux.
  - Agents use the owner's personal logins.
  - A replacement is a clean cut.

## 3. What v1 did, and what to carry over

AQ v1 (`/home/jkern/dev/agent-queue2`) has run supervisors as ordinary tmux
CLI sessions since 2026-08-30. The live design is in
`docs/specs/systems/supervisors-and-policy.md`. The live instructions are in
`src/profiles/defaults/supervisor/profile.md`. The older
`src/prompts/supervisor_system.md` is used only by tests.

| v1 mechanism | Where | Carry over? |
|---|---|---|
| Full interactive TUI, "never `claude -p`", with `--session-id` and `--resume` | `src/sessions/default_harnesses/claude.md:9-32` | Yes. This is the core change. |
| Started on first message delivery; adopted after a daemon restart by instance token | `src/messages/session_lens.py:294-660`, `src/sessions/reconciler.py:419-440` | Yes, but start the session when the supervisor is enabled, not on first mail. |
| Mail typed in as one short pointer line: "Handle `aq message status <id> --json` (running it marks the message read)" | `src/messages/delivery.py:551-581` | Yes. Long pastes collapsed into `[Pasted text #N]` and sat unsubmitted (comment at `delivery.py:556-566`). A pointer that acknowledges when read stops redelivery loops. |
| Mail typed in only when the session is not busy | `delivery.py:208-210` | Yes, with a Stop hook marking idle (v2 already has one, §5.3). |
| Turn health: a pending request unanswered for 900 s counts as failed; two nudges with backoff, then a fresh restart | `src/sessions/supervisor_health.py:92-171` | Carry the idea. Detect and nudge, but count delivered-and-unread mail instead of wall time since the last turn. |
| Rotation when idle at 86 400 s age or 160 000 input tokens; a handoff message names pending requests | `supervisor_health.py:102-105`, `src/database/queries/message_queries.py:281-312` | Carry the idle-only rotation by context size. Drop age rotation. Add a notes file, because v1's handoff was not a summary. |
| A 15-minute patrol the agent registers itself with `aq cron register` | `profile.md:441-456` | No. AQ owns the digest schedule. v1's patrol died with session replacement (`profile.md:452-454`), and the daemon never checked that it existed. |
| "Fix it yourself; never hand the human a command to run"; "Gates are the human's, not yours" | `profile.md:465` | Yes, in the standing goal. |
| "Do not run background inbox polls or shell sleep loops" | `src/sessions/spec.py:221-222` | Yes. Idle means waiting for typed input. |
| Capability list in audit-only mode by default | `src/config.py:2121`, `src/commands/handler.py:1111-1126` | No. v2 enforces scope on the server (`aq-supervisor-control/src/owner.rs::names_only`). |
| No per-action audit table, no token budget | (absent) | v2 does better: `command_audit` (migration 0097) records every authorization decision. |

v2 already does better than v1 in these ways:

- **Server-enforced scope.** A project supervisor's request must name only its
  own project, or it is refused (`owner.rs:100`).
- **One command registry for owner, supervisor and agent.**
  (`crates/aq-command-registry`.)
- **An audit row per authorization decision.** (`command_audit`.)
- **Read-only code access.** (`aq-supervisor-host repo sync`,
  `src/repo.rs`.)
- **A versioned login store with compare-and-swap write-back.**
  (`crates/aq-server/src/manual_agents/session_login.rs`.)
- **Persistent interactive sessions on worker nodes, with typed input and a
  dashboard terminal.**
  (`aq-worker/crates/aq-worker/src/bin/aq-worker/manual.rs:440-500`,
  `crates/aq-manual-sessions`.)

The new supervisor reuses these instead of building them again.

## 4. Architecture

```
                 owner (dashboard chat, Discord)
                          |  owner chat (conversation)
                          v
   +---------------- global supervisor -----------------+
   | one container, one tmux session, Claude or Codex   |
   | inbox: global digest, escalations, supervisor mail |
   +----------------------------------------------------+
        | mail, inspect, nudge, restart        ^ escalate, mail
        v                                      |
   +-------- project supervisor (one per project) ------+
   | one container, one tmux session, Claude or Codex   |
   | inbox: project digest, notices, worker mail        |
   +----------------------------------------------------+
        | aq CLI (owner bridge, narrowed to its project)
        v
   aq-server: commands, playbooks, digest composer, inbox, audit
```

### 4.1 Where a session runs

The container layout stays the same. There is still one supervisor container
per supervisor, managed by `scripts/supervisor-service-manager.py` and built
from `Dockerfile.supervisor-host` and `Dockerfile.supervisor-fleet`. These
properties stay:

- the read-only root;
- the root controller and the UID 10001 native identity;
- the `tool` and `mcp` brokers (`src/tool.rs`, `src/mcp.rs`);
- `repo sync` (`src/repo.rs`).

What changes is what `serve` does. `serve` becomes a **session controller**.
It starts one tmux session in the container and runs the interactive CLI in
it as UID 10001, the way worker manual sessions start bare interactive CLIs
(`aq-worker/.../manual/provider.rs`, the `CLAUDE` and `CODEX` scripts). The
CLI stays up until the supervisor is stopped.

The session does not go through the aq-session-host guardian capsule. The
capsule needs a finite deadline (`host_plan.rs:122`). Its CentralPlan,
HostPlan, permits, dispatch and mail fences exist to make a single bounded
turn provable. A session that runs for days needs four simpler things:

- a start record;
- adoption by tmux session name and recorded instance ID;
- crash detection;
- stop proof.

Stop proof is that the tmux session is gone and no UID 10001 process remains
in the container's PID namespace. The controller already relies on that
namespace (README "Run the container with its own PID namespace").

Rejected alternative: run supervisors as manual sessions on worker slots.
That reuses the most code, but there are three problems:

- worker sandboxes carry the agent channel with task grants, not the
  supervisor bearer and owner bridge;
- supervisors would hold worker slots all the time;
- a worker drain would stop a supervisor.

This is open question Q1.

### 4.2 Two channels per supervisor

Each supervisor has two channels.

- **Conversation.** This is what the owner reads and writes. The existing
  conversation tables hold it (`supervisor_conversation_ids`,
  `project_supervisor_conversations`, mailbox thread = conversation ID). It
  contains owner messages, and posts the supervisor makes on purpose with a
  new `supervisor.post` command. Nothing else goes there.
- **Inbox.** This is internal mail: digests, playbook notices, hold notices,
  escalations, mail from workers, and mail between the global and project
  supervisors. It is a separate mailbox thread per supervisor, read with the
  existing `message.inbox`, `message.body` and `message.ack` commands.

Today these are mixed. `system_message_in`
(`crates/aq-server/src/agent_access/messaging/global/writes.rs:377`) writes
every playbook and sweep notice into the conversation thread itself. The
owner sees them, and they count against the conversation's retention cap.
After the change, `supervisor.notify`, the digest and escalations go to the
inbox. The playbook contract `supervisor.notify` (`aq-host-2.3.0`) is
unchanged. Only its destination changes.

Owner messages reach the session through the same typed-pointer path as
inbox mail. They are marked as owner messages, so the agent answers them
with `supervisor.post`. A supervisor has no automatic final reply any more:
it posts when it has something the owner should read.

### 4.3 The global supervisor

There is exactly one global supervisor. The index `supervisor_one_global`
(migration 0109) already enforces that. It is the owner's main chat: the
owner drives the work through it, as they drove the interactive session on
2026-11-28.

- **Owner chat.** It contains only what the owner should see: answers to the
  owner's requests, results, decisions needed, and escalations the global
  supervisor judged human-worthy. Digests, sweep findings and mail with
  project supervisors stay in its inbox.
- **Owner requests.** When the owner asks for something, the global
  supervisor decides which projects it touches. It mails each project
  supervisor with `message.send` to that supervisor's inbox. Project
  supervisors reply by mail. The global supervisor collects the replies and
  reports back in the owner chat. For platform work it acts directly.
- **Reading project supervisors.** A new `supervisor.inspect` command returns
  one supervisor's state:
  - session phase, harness and model, start time, and last restart reason;
  - unread inbox count and the age of its oldest unread message;
  - the time of its last command;
  - its last N commands from `command_audit`;
  - its notes file;
  - the tail of its terminal.

  `conversation.messages` already reads a conversation. The global
  supervisor can also attach to a project supervisor's terminal read-only
  (§9).
- **Acting on project supervisors.** It uses `supervisor.nudge`, which types
  a short line into the session the same way mail is typed, and
  `supervisor.restart`, which stops the session with proof and starts a fresh
  one. See §7.

### 4.4 Commands

The supervisor uses the AQ CLI through the existing broker. Claude gets
`mcp__aq__aq_command` and Codex gets `aq-supervisor-host tool NAME`. The
broker runs every command through the owner bridge (`owner.rs`), narrowed to
the supervisor's project.

The interactive session keeps the same tool surface the headless turn had:
the AQ broker tools plus read-only repository access. It also gets a shell
in its private workspace (§6.3).

## 5. Lifecycle

The controller keeps one row per supervisor in a new `supervisor_sessions`
table, which replaces `supervisor_service_reports`. The row holds:

- phase: `starting`, `running`, `restarting`, `stopping`, `stopped` or
  `crashlooping`;
- harness, model and effort;
- the tmux session name and instance ID;
- the CLI's own session ID, used for resume;
- start and last-activity times;
- the restart count and last restart reason;
- the delivery cursor.

### 5.1 Start

The owner enables a supervisor with the existing `supervisor.set` and
`supervisor.control` commands, choosing a profile. The controller then:

1. resolves the profile against the active role snapshot
   (`aq_supervisor_control::resolve_stored`, as `start_turn` does now);
2. checks swarm admission for the profile's cell (§8.1);
3. issues a session credential (§5.6);
4. writes the startup files into the private home:
   - the standing goal (§6.1);
   - the broker config;
   - the Stop hook (§5.3);
   - for Claude, a fresh `--session-id`;
5. starts `tmux new-session -d -s aq-supervisor` running the CLI as UID 10001;
6. types the first input: "Start: read your notes file, then run
   `aq message inbox`."

### 5.2 Adopt after a controller or host restart

If the container keeps running and only the controller restarts, the
controller looks up the tmux session by name and checks the instance ID it
recorded in `/host`. If both match, it adopts the session and keeps the same
credential. If the container restarted, tmux is gone. The controller records
`restarted: container` and starts the CLI again with `--resume <session-id>`
for Claude or `codex resume <id>` for Codex, so the conversation context
returns. If resume fails, it starts fresh (§6.2).

### 5.3 Idle and busy

The controller has to know when the CLI is waiting for input. v2 already has
this for interactive task agents:

- for Claude, a `Stop`/`StopFailure` hook writes a marker
  (`aq-worker/crates/aq-handoff-note/src/harness.rs`, `STOP_HOOK`,
  `claude_interactive`);
- for Codex, a `notify` program does the same.

The supervisor uses the same hooks. The difference is that a Stop marker
means "idle" here, not "the task is over". Typed input clears the marker.

### 5.4 Crash and restart

The controller checks on each poll that the pane's process is alive. When it
has exited, the controller records the exit code and restarts the CLI with
resume at once. Nothing waits on a timer.

The setting `supervisor_crashloop_restarts` (default 3) is the number of
restarts allowed in a row without the CLI reaching idle at least once. When
that number is exceeded, the phase becomes `crashlooping`. The controller
stops restarting, and the global digest reports it (§7). An owner or global
`supervisor.restart` clears the count. Setting it to 0 turns the guard off.

A controller error never parks the supervisor in `failed`, as `step` does
today. The controller reports the error, keeps the session running, and
retries the failed step on the next poll.

### 5.5 Stop

`supervisor.control` with `enabled: false`, or SIGTERM to the controller,
types `/exit` (Claude) or sends Ctrl-D (Codex). Then the controller kills
the tmux session and checks the stop proof (§4.1). It then revokes the
session credential and removes login copies from the private home, as
`clean_homes` does today (`service.rs`). Stopping keeps the workspace and
the notes file.

### 5.6 Credentials

**The AQ session credential.** It replaces the per-generation reply
credential (`conversation.rs::enable_replies`) with a per-session bearer
that has the `owner` scope. The controller renews it before expiry and
replaces the file atomically, so the CLI never holds an expired token. It is
revoked at stop. Its lifetime is the Setting `supervisor_credential_ttl_ms`.
It is a lease that the controller renews, not a limit on how long the
session runs.

**Claude.**
- The login works as it does today: `CLAUDE_CODE_OAUTH_TOKEN` comes from the
  protected `/claude-login/token` file (`subscription/claude.rs:40`,
  `scripts/supervisor-service-manager.py`).
- The token is fixed in the process environment, so when the file changes the
  controller restarts the CLI with resume at its next idle point.

**Codex.**
- The supervisor leases the login from the server's versioned login store and
  writes refreshes back with `base_version`. This is the path manual sessions
  use (`crates/aq-server/src/manual_agents/session_login.rs`).
- That replaces the fleet-wide login volume with its flock and per-turn copy
  back (`supervisor-service-manager.py:68-72`, `subscription.rs::codex_turn`).
  Its own comment admits that two refreshes in the same seconds can collide.
- A long-running Codex holds `auth.json` for days, so the controller watches
  the file. When Codex refreshes it, the controller writes the new version
  back at once. When the store has a newer version than the session's (a 409
  on write-back), the controller restarts the CLI with resume at its next idle
  point, on the newest login.
- The supervisor never strands the host copy or a sandbox, because the store
  is the only source of truth.
- A new route, `/v1/supervisor/login`, is authenticated by the session
  credential and serves this lease.

Auth files are never logged or printed. Credential bytes never go in the
standing goal or in typed input.

## 6. Context, goal and notes

### 6.1 Standing goal

The startup prompt has three parts:

1. **The role.** It comes from the Settings supervisor document
   (`role_settings.supervisor_markdown`, migration 0174), with the compiled
   `project_role.txt` as the default. The global supervisor gets its own
   document. Today its role is a string compiled into `service/plan.rs`.
2. **The tool manual from this build.** Today this is `plan.rs::instructions`.
3. **Session rules.**
   - You run continuously.
   - Mail and digests arrive as one-line pointers.
   - Read each one with the command it names; reading it acknowledges it.
   - Keep `notes.md` current.
   - Never poll or sleep-loop.
   - When you have nothing to do, stop and wait for input.

The new role text drops "You run only when mail arrives, so act in the turn
you have" (`project_role.txt:23`). It also drops the per-turn decision list
(`scheduling_notices.rs::DECISION`).

### 6.2 What survives a renewal

A renewal is a fresh CLI process with an empty model context. These survive:

- **The standing goal**, rebuilt from Settings at each start.
- **The notes file**, `/workspace/notes.md`. The supervisor maintains it:
  open issues, what it is watching, actions in flight with their operation
  IDs, and decisions waiting on others. The controller copies it to the
  `supervisor_sessions` row at each idle point, so the dashboard and the
  global supervisor can read it. A copy that changes size is bounded by a
  Setting (`supervisor_notes_max_bytes`). Over the bound, the controller types
  a request to shorten it. It never truncates the file.
- **Open issues in AQ itself:**
  - unacknowledged inbox mail;
  - open escalations the supervisor sent;
  - tickets it filed, which carry its actor in `command_audit`;
  - the latest digest.
- **The renewal input:** "Renewed (reason). Read notes.md and the latest
  digest; list your inbox. Run: `echo '{"params":{…}}' |
  /usr/local/bin/aq-supervisor-host tool message.inbox`". The container has
  no `aq` binary; every typed line names that entry point (`session/goal.rs`).

A crash restart uses `--resume`, so the model context also survives.

### 6.3 When a session is renewed

Renewal happens only at an idle point. It is triggered by:

- the supervisor itself asking for it with `supervisor.renew`, after updating
  its notes;
- the owner or the global supervisor running `supervisor.restart`
  (`fresh: true`);
- a resume that fails after a crash;
- context use above `supervisor_context_renew_tokens`, read from the CLI's
  transcript usage. 0 turns this off and leaves it to the harness's own
  compaction.

There is no age-based rotation. The crate `aq-context-renewal` named in the
brief no longer exists: it was removed on 2026-11-16 (commit 0c23d2da8), and
it measured context-window qualification, not conversation context. Nothing
in v2 manages a long conversation today, so this section is new.

The session's workspace is `/workspace` (UID 10001, `prepare_runtime` in
`service.rs`). It holds the notes file and the repository checkouts from
`repo sync`. The shell can read and write only there. It is still not a
project checkout to commit from: code changes go through tickets.

## 7. Inputs

### 7.1 Delivery into the live session

The controller sees new inbox or conversation mail by polling the
supervisor's delivery cursor. When the CLI is idle (§5.3), it types one
line and presses Enter as a key event. It uses the `load-buffer` and
`paste-buffer` pattern of `manual.rs:472-487`. The line has one of two forms:

- one message: "Mail 7f3e… from project supervisor museum (escalation).
  Read it: `aq message body 7f3e…`";
- several messages: "4 new messages (1 owner). Run `aq message inbox`."

Owner messages are always named first.

Before typing, the controller records that the pointer was sent, so a
controller restart never retypes the same bytes (the same rule as
`manual.rs:452-456`). Reading the message with `message.body` acknowledges
it. Mail that was typed but never read is redelivered only after the session
has been idle again and the Setting `supervisor_redeliver_after_idle_count`
(default 2) is reached. That rule counts idle points, not seconds.

A supervisor that keeps leaving delivered mail unread is reported as
`silent` (§7.3).

### 7.2 The digest

AQ composes a digest for each supervisor and puts it in the inbox as kind
`digest`. It is composed in aq-server, which has the database, on the
existing row-retention tick that runs the hold sweep today
(`crates/aq-server/src/row_retention.rs:17`).

- **Interval.** The Setting `supervisor_digest_interval_ms` sets it.
  Default: 10 minutes. 0 means off.
- **Skipping.** A digest is not delivered when its finding set matches the
  last one delivered (a wake that only changes ages is not news), or when it
  has no findings and the last one delivered had none. A quiet project costs
  nothing.
- **Grouping.** A finding that persists is shown with its age whenever the
  digest is delivered. Findings are grouped by cause, as the project review groups holds
  today (`scheduling_notices.rs::review_body`).
- **What replaces the hold sweep.** The digest takes over from the hold
  first notice, the reminders and the project review. The view
  `supervisor_hold_waits` remains as one of its sources.

A finding is a fact that AQ detects mechanically. The thresholds are
Settings. The supervisor decides what each finding means and what to do.

| Signal | AQ detects mechanically (source) | The supervisor judges |
|---|---|---|
| Task without progress | An active attempt with no session event, commit or command for `digest_no_progress_ms`. Stall ladder evidence (`crates/aq-stall-ladder`, `aq-server/src/stall`). | Is it working (a long build) or stuck? Nudge, cancel or retry. |
| Step or operation failing repeatedly | The same delivery step or playbook operation failing for the same subject at least `digest_repeat_failures` times since the finding last cleared. Delivery step failure logs (commit 639af526) and playbook admissions. | Is the cause in AQ, the task or the repository? Reconcile, file a fix, or escalate. |
| Operation stuck `running` | An operation or playbook admission still `running` past `digest_operation_running_ms`. Operation and admission tables. | Recover it (`operation.recover`, `playbook.admission.recover`), or file a contract fix. |
| Holds | Every current hold, grouped by cause, with its age (`supervisor_hold_waits`). | Retry, fix the cause and convert the holds into a dependency, or escalate. |
| Red default branch or CI | The default-branch head's check runs: all of them, not only the required ones. New forge read (§11 P4). Includes how long it has been red and the merge that turned it red. | Find the breaking change, file a top-priority fix or revert ticket, and pause delivery if needed. |
| Merge queue or CI capacity | Results waiting to merge, the oldest wait compared with `longest_merge_queue_wait_ms`, and pending check runs. | Is CI saturated or broken? Reprioritize, or escalate to global. |
| Idle slots while work is ready | Free slots of an admissible class while ready tasks wait, with their `swarm_waiting` reasons (`dashboard.capacity`, `dashboard.swarm`). A project digest counts only its own project's ready tasks and says the slots are the fleet's; the waiting reasons, not attributed to a project, are in the global digest only. | A routing mismatch, a missing environment, or a scheduler bug. |
| Attempts that never started | Launch closures pending, offers not accepted, and `stopped_without_result` (`supervisor_hold_waits` arms in migration 0173). | A worker or sandbox problem: retry or escalate. |
| Throughput dropping | Completions per hour against the trailing `digest_throughput_window_ms`, below `digest_throughput_drop_pct` (performance outcomes, `dashboard_api/performance`). | Is a cause above already explaining it? If not, investigate. |
| Supervisors failed or silent | Global digest only. Phase `crashlooping` or `stopped` while enabled. Delivered mail unread across `supervisor_redeliver_after_idle_count` idle points. A digest finding unchanged for `digest_stale_finding_ms` with no command from that supervisor. | Nudge, restart, or tell the owner. |
| Platform health | Global digest only: owner-loop lag (oldest unprocessed playbook event), the event rate, server error count, and Postgres lock waits (§7.4). | Platform bug or load? File an aq-server ticket and tell the owner. |

The global digest also lists each project's finding counts, so the global
supervisor sees patterns across projects without reading every project
digest.

### 7.3 Liveness of supervisors

The controller reports a heartbeat on `supervisor_sessions` at each poll.
The global digest derives three states:

- `crashlooping` (§5.4);
- `dead`: enabled, but the controller heartbeat is older than
  `supervisor_heartbeat_stale_ms`;
- `silent`: unread delivered mail (§7.1), or a stale finding with no
  supervisor command.

The global supervisor handles a project supervisor in any of these states.
If the global supervisor itself is in one of them, AQ posts one system line
to the owner chat and notifies Discord through `aq-notifications`. The owner
is the only one left above the global supervisor.

### 7.4 Platform diagnostics

The 2026-11-28 root causes came from server logs, Postgres logs and
`pg_stat_activity`, not from AQ tables. A new read-only, global-only command,
`platform.diagnostics`, returns these bounded excerpts:

- recent server error and warning lines;
- Postgres lock waits and long-running statements (`pg_stat_activity`,
  `pg_locks`, with query text cut short);
- owner-loop lag;
- the event rate.

It changes nothing. Its size bounds are Settings.

## 8. Authority, safety and cost

### 8.1 Swarm cells and budgets

Supervisors have their own capacity (owner decision Q2, 2026-11-28). A
running session holds a supervisor cell, never a worker cell: swarm settings
get a separate supervisor row with its own provider limits, and worker
admission (`crates/aq-swarm-settings/src/admission.rs`) no longer counts
supervisor sessions. Eight running supervisors leave every worker slot and
worker provider cell for tickets.

An idle interactive CLI makes no model calls, so a session costs model use
only while it works. Usage is recorded per session through the existing
usage path (`session.usage`).

These Settings guard against runaway use:

| Setting | Default | Effect when exceeded | Off |
|---|---|---|---|
| `supervisor_inputs_per_hour` | 30 | AQ coalesces deliveries into one pointer per `supervisor_digest_interval_ms`. Work never stops. | 0 |
| `supervisor_crashloop_restarts` | 3 | The phase becomes `crashlooping` and the global supervisor is told. | 0 |
| `supervisor_context_renew_tokens` | 150 000 | The session is renewed at an idle point. | 0 |
| `supervisor_credential_ttl_ms` | 3 600 000 | The lease the controller renews. Not a limit on the session. | n/a |
| `supervisor_digest_interval_ms` and the `digest_*` thresholds | §7.2 | The detection thresholds. | 0 |

None of these Settings stops a command the supervisor is running. Usage
reaches provider quota through `aq-provider-quota` in the same way as worker
use.

### 8.2 What a project supervisor can do

The authority model is unchanged (owner decision, 2026-11-20). A
project supervisor has owner authority inside its own project only. The
server enforces this in `names_only` (`owner.rs:100`), refusing binding
replacement and playbook actions.

| Need | Command | Exists? |
|---|---|---|
| Retry, override a budget hold, or start from fresh source | `task.retry` | yes |
| Reroute | `task.route.set`, `task.route.clear` | yes |
| Reconcile a publication | `result.publication.show`, `result.publication.reconcile` | yes |
| Release a hold, or convert it into a wait on a fix | `task.retry`; `task.dependency.add` with `resume_held` | yes |
| File and prioritize fix tickets | `task.create`, `task.reprioritize`, `task.edit` | yes |
| Edit dependencies | `task.dependency.add`, `task.dependency.remove` | yes |
| Cancel or complete | `task.cancel`, `task.complete` | yes |
| Recover a stuck operation | `operation.recover` | yes |
| Pause or resume project work | `project.pause`, `project.resume` | **new** (§11 P6) |
| Escalate | `supervisor.escalate`, which now goes to the global supervisor's inbox | yes, retargeted |
| Post to its own conversation | `supervisor.post` | **new** |
| Mail the global supervisor or a task | `message.send` | yes |
| Read code | `repo sync`, `repo read` (read-only) | yes |
| Ask for its own renewal | `supervisor.renew` | **new** |

Today `project.disable` (`crates/aq-server/src/project_bindings.rs:49`) has
no inverse except `project.set`, and `project.set` replaces the binding,
which project supervisors are refused. `project.pause` and `project.resume`
are a mechanism, not policy. A paused project admits no new attempts and
merges nothing. Playbooks keep their decisions. Running attempts continue.

### 8.3 What stays owner-only

The supervisor document (`role_settings.supervisor_markdown`) is owner-only
because it is the supervisor's own goal. A supervisor must not rewrite it.

The global supervisor is a super user (owner decision Q3, 2026-11-28): its
bridge is not narrowed, and it can run every AQ command. Project supervisors
stay scoped to their own project.

| Action | Owner | Global supervisor | Project supervisor |
|---|---|---|---|
| Any AQ command: projects, workers, swarm, routing, playbooks and policy activation, settings, credentials and login commands, review gates | yes | yes | only inside its own project |
| The supervisor document and supervisor Settings | yes | yes | no |
| Actions outside AQ's commands: deploying or restarting aq-server or Postgres, changing images, editing host files | yes | no (it files tickets and tells the owner) | no |
| Merging by hand; all merges go through delivery playbooks | yes | no | no |

Code changes go through AQ tickets for every supervisor. Repository access
stays read-only (`repo.rs`). The session shell can write only inside
`/workspace`, has no push credential, and the supervisor git route is
fetch-only.

### 8.4 Not fighting the playbooks

Playbooks own policy. A supervisor acts only through registry commands. Those
commands are the same operations the owner uses and run through the same
handlers and checks, so a supervisor cannot do what a playbook forbids
except through an explicit owner-style override such as `task.retry` on a
budget hold, which records its reason.

When a supervisor disagrees with a policy, it does not override the policy
over and over. It files a playbook change proposal (global) or escalates.
The digest makes repeated overrides visible: the same task retried by a
supervisor `digest_repeat_overrides` times without new evidence becomes a
finding in the global digest.

### 8.5 Duplicate actions and loops

- Every mutation carries an `operation_id`. A retried command with the same
  ID returns the first receipt (existing registry contract).
- Mutations take `expected_revision`, so two supervisors, or a supervisor and
  a playbook, cannot both apply a stale decision.
- The controller never retypes a pointer it may have delivered (§7.1).
- The standing goal forbids sleep loops and polling. An idle CLI waits for
  input.
- `supervisor_inputs_per_hour` caps how often AQ wakes a session. It
  coalesces input and never drops it.

### 8.6 Audit

Every command a supervisor runs already writes a `command_audit` row with
`caller_kind = 'supervisor'` and `caller_id` = its actor (migration 0097).
The new `supervisor_actions` view joins those rows to the session, giving:

- time;
- command;
- target;
- outcome;
- `operation_id`.

The dashboard actions log reads that view (§9). `supervisor.inspect` returns
the last N rows. The CLI transcript is archived when a session ends or is
renewed, as manual sessions archive theirs (`manual/conversation.rs`).

## 9. Observability

- **Supervisors page.** One row per supervisor, read from `supervisor_sessions`:
  - phase, harness and model;
  - running since, last activity, and restarts;
  - unread inbox count;
  - open findings from the last digest;
  - last command.
- **Terminal.** A live terminal for each session, using the existing terminal
  stream that manual sessions use (`crates/aq-manual-sessions/src/terminal.rs`,
  `stream.rs`; the dashboard's `src/api/manualTerminalClient.ts`). The view
  is read-only by default. The owner can take control and type, as with a
  manual session.
- **Conversation.** The owner chat for the global supervisor, and each project
  supervisor's conversation. Both are unchanged in shape, but now free of
  sweep noise.
- **Inbox.** A separate tab that shows digests, notices and mail with other
  supervisors. The owner can read it without it flooding the chat.
- **Actions log.** The `supervisor_actions` view, filterable by supervisor and
  command.
- **Notes.** The latest copy of each supervisor's `notes.md`.
- **Discord.** The global supervisor's human-worthy escalations, and AQ's own
  line when the global supervisor is dead or crashlooping (§7.3), go through
  `aq-notifications` (`src/discord.rs`).

## 10. What is removed

This is a clean cut, with no compatibility layer. When the cutover phase
merges, the per-turn path is deleted and its tables are dropped.

The per-turn machinery appears to be self-contained. `aq-central-authority`
is used only by `aq-server`, `aq-supervisor-control` and
`aq-supervisor-host`, and the `central_*` tables are read only by
supervisor code and `aq-swarm-settings` (grep of `crates/`).

**Code.**
- **`crates/aq-central-authority`**: the whole crate (CentralPlan, Run,
  dispatch states, permits, owner).
- **`crates/aq-supervisor-host`:**
  - `src/service/reservation.rs`, `service/retry.rs`, `service/reconcile.rs`
    with `reconcile/qualification.rs`, `service/plan.rs` and
    `plan/descriptors.rs`. The instruction text moves to the new session
    module.
  - `src/conversation.rs`, `src/bridge.rs`, `src/journal.rs`,
    `src/verifier.rs`, `src/adapter.rs`, and the central-session `Supervisor`
    controller in `src/lib.rs` (start, reconcile, renew, stop, re-adopt).
  - In `src/main.rs`, the `run|stop|status CONFIG` and `native` commands.
  - In `src/subscription.rs` and `subscription/claude.rs`, the headless turns
    `claude::turn`, `codex_turn`, `publish` and `exec_arguments`.
  - The `automatic_turn_retries` config field.
  - The `internal` mode (`src/internal/*`) is separate work and stays.
- **`crates/aq-server`:**
  - `agent_access/messaging/global/dispatch.rs`;
  - the supervisor conversation reservations;
  - the per-generation reply credential issuance and the automatic reply
    publication;
  - in `writes.rs`, `system_message_in` writing into the conversation
    thread.
- **`crates/aq-playbook-domain/src/scheduling_notices.rs`:** the hold first
  notice, reminders, project review and `DECISION`. The hard-coded
  `FIRST_NOTICE_MS` and `RETRY_CHECK_MS` go with them.
- **`crates/aq-role-settings/src/delivery.rs`:** `hold_followup_interval_ms`.
  Its compiled default is still `DAY_MS` (line 59), although the owner set
  30 minutes live.

**Tables and views.** Drop:
- `central_supervisor_actors`, `central_supervisor_reservations`,
  `central_supervisor_mail_members`, `central_supervisor_operations`,
  `central_supervisor_dispatches`, `central_supervisor_replies` and
  `central_supervisor_credentials`;
- `central_host_launches`, `central_host_facts`, `central_session_generations`
  and the other migration 0046 central-session tables;
- `swarm_supervisor_admissions` with its guard trigger;
- `supervisor_hold_followups`;
- `supervisor_service_reports`.

The view `supervisor_hold_waits` stays as a digest source.

**Hard-coded limits removed on the way.** The conversation retention CHECKs
`retained_operations BETWEEN 0 AND 4096` and `retained_bytes ... 67108864`
(migrations 0035 and 0109) refuse new mail when they are full ("supervisor
mailbox retention capacity exhausted", `writes.rs`). A long-running
supervisor with digests would reach them. They become rolling retention
under a Setting, in line with the owner's "keep the last N" rule.

## 11. Incident walkthroughs (2026-11-28)

**1. CPU-bound playbook owner thread (fixed by PR #340).**
- *Before:* The owner loop fell behind and events per minute dropped. Tasks
  stopped advancing, but no hold was raised, so no supervisor was told.
- *Detection:* The global digest shows owner-loop lag rising and throughput
  dropping. Several project digests show "task without progress" at the same
  time.
- *Handling:*
  1. Project supervisors see that the cause is not in their tasks. They mail
     the global supervisor instead of retrying.
  2. The global supervisor runs `platform.diagnostics`, sees the lag and a
     busy owner thread, and files an aq-server ticket with the evidence.
  3. It posts one line to the owner chat, because a deploy is owner-only:
     "Playbook owner is CPU-bound; ticket T filed; needs your deploy when
     merged."

**2. Delivery duplicate-publication loop, one task refused 52 times in 6 h
(fixed by PR #342).**
- *Before:* The loop looked like retries, not a hold, so nothing reached a
  supervisor.
- *Detection:* The project digest shows "step failing repeatedly: publish,
  task X, 52 failures since 6 h ago, same refusal".
- *Handling:*
  1. The project supervisor reads `result.publication.show` and runs
     `result.publication.reconcile`.
  2. If that clears the loop, it notes the cause and stops.
  3. If it does not, it files a fix ticket with the refusal text and makes
     the task wait on that ticket with `task.dependency.add` and
     `resume_held`.
  4. If the loop is a platform bug that affects other projects, it escalates
     to the global supervisor, which can hold the playbook event with
     `playbook.event.hold`.

**3. Operations stuck `running` because their answer failed the catalog
contract.**
- *Detection:* The digest shows "operation running for 47 min, past
  `digest_operation_running_ms`", grouped by operation kind.
- *Handling:*
  1. The project supervisor inspects the operation with `operation.show` and
     tries `operation.recover`.
  2. Because the cause is a contract mismatch between the server and the
     catalog, it escalates to the global supervisor.
  3. The global supervisor confirms the mismatch from the admission record,
     files the contract fix in the owning repository, and uses
     `playbook.admission.recover` to release the stuck admissions.

**4. Lock contention from slot polls (fixed by PR #343).**
- *Detection:* Several project digests show "idle slots while work is
  ready" and "attempts that never started". The global digest shows lock
  waits on node rows from `platform.diagnostics` and throughput dropping.
- *Handling:*
  1. The global supervisor sees the same cause across projects and tells the
     project supervisors by mail: "platform lock contention, do not retry;
     ticket T".
  2. It files the aq-server ticket with the lock-wait excerpt.
  3. It reports the issue in the owner chat with the fix's expected effect.

**5. Museum main red for about 9 h after a merge with only the required check
green.**
- *Detection:* The museum digest shows "default branch red for 25 min, since
  merge M (task Y); failing check: smoke". It comes from the new
  default-branch check read, which looks at every check run, not only the
  required ones.
- *Handling:*
  1. The museum supervisor runs `repo sync`, reads the failing check log and
     the diff of M, and files a top-priority fix or revert ticket.
  2. It pauses delivery for the project with `project.pause`, so that further
     merges do not stack on a broken main. Attempts keep running.
  3. It escalates the policy gap to the global supervisor: merging needs all
     checks, or the smoke check must be required.
  4. The global supervisor drafts the delivery playbook change and asks the
     owner in the owner chat to approve the activation (Q3).
  5. When the fix merges and main is green, the museum supervisor resumes the
     project.
- *Result:* Time red is about one digest interval plus the fix, not 9 h.

**6. aq-graph supervisor `failed` all day.**
- *Before:* `step` parked the supervisor in `failed`, and only an owner
  stop and start could clear it.
- *Detection:* A controller error no longer parks the supervisor (§5.4). If
  the CLI keeps crashing, the global digest shows "aq-graph supervisor
  crashlooping (3 restarts), last exit: E".
- *Handling:*
  1. The global supervisor runs `supervisor.inspect`, reads the terminal
     tail, and restarts the supervisor with `fresh: true`.
  2. If the cause is a login or the harness, it files a ticket.
  3. If it cannot fix the cause, it tells the owner in the owner chat.

**7. The museum supervisor took one turn all day.**
- *Detection:* The museum supervisor now receives a digest whenever its
  findings change. It would have had the red-main finding within one
  interval. If it had left its digests unread, the global digest would have
  shown it as `silent`.
- *Handling:* The global supervisor would `supervisor.nudge` it, then
  restart it.

## 12. Open questions for the owner

Decided by the owner on 2026-11-28:

- **Q1. Where the session runs: hybrid.** "In general I'd expect supervisors
  to run on the server and not workers." Each supervisor runs in its own
  server-side container (§4.1), never on a worker slot. The session
  controller reuses the worker's manual-session code instead of a second
  copy: the tmux launch, login lease, idle detection and terminal relay move
  into a crate that both the worker and `aq-supervisor-host` use. P3 carries
  that extraction.
- **Q2. Capacity: their own.** "They don't impact worker capacity."
  Supervisors get their own budget in swarm settings, separate from the
  worker matrix (§8.1). A running supervisor never holds a worker cell.
- **Q3. Global authority: super user.** "Global supervisor is a super user,
  it should control everything and have access to all aq commands." The
  global supervisor's bridge is not narrowed: it can run every AQ command,
  activate playbooks and change policy without asking first (§8.3 lists
  what stays owner-only for project supervisors only). Project supervisors
  stay scoped to their own project.

Still open:

- **Q4. Default digest interval and thresholds.** This design proposes
  10 minutes and the defaults in §7.2. Are these right?
- **Q5. Context renewal.** The default is 150 000 tokens with harness
  compaction, and no age rotation. Keep that, or leave renewal to the harness
  only (0)?
- **Q6. Flag or single-branch replacement.** Your 2026-11-16 direction
  allows a wholesale replacement to be built on one branch and merged once,
  but asked to be consulted before treating another epic that way. The implementation spec uses the compile-time flag
  a temporary compile-time feature and a final cutover phase that deletes the old
  path. Is that what you want, or one branch?
- **Q7. Owner typing in a supervisor terminal.** Should taking control of a
  supervisor's terminal be allowed, as with manual sessions, or should it be
  read-only, with the owner using the chat?
- **Q8. Platform diagnostics scope.** Is a global-only, read-only
  `platform.diagnostics` command (server log excerpts and `pg_stat_activity`)
  acceptable? Or should the global supervisor see only AQ tables?
