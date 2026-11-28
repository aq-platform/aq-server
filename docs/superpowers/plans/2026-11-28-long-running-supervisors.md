# Long-running supervisors: implementation spec

Date: 2026-11-28. Status: draft for owner approval. Do not start until the
owner answers the open questions in the design (§12), Q1 and Q6 at least.

Design: `docs/superpowers/specs/2026-11-28-long-running-supervisors-design.md`.

## Goal

Each supervisor becomes one interactive Claude or Codex CLI. It runs in tmux
in its supervisor container, is started with a standing goal, and runs until
it is stopped. AQ types mail and a periodic digest into the live session.
There is one global supervisor. Its owner chat is kept separate from its
internal inbox. It supervises the project supervisors. The per-turn path is
deleted at cutover.

## Global constraints

- **Compile-time flag `long_running_supervisors`.**
  - It goes in the `[features]` of `aq-server`, `aq-supervisor-host`,
    `aq-supervisor-control`, `aq-command-registry`, `aq-role-settings`,
    `aq-playbook-domain` and `aq-delivery`, and the `aq-server` feature
    forwards it.
  - Added code sits behind `#[cfg(feature = "long_running_supervisors")]`.
  - Where existing behaviour changes, the old path stays under
    `#[cfg(not(...))]` until P12 deletes it.
  - The flag is never a Setting.
  - Builds without the flag behave as main does today, and every existing
    test passes unchanged.
  - If the owner chooses a single-branch replacement (design Q6), drop the
    flag and the `not` branches. The phases stay the same.
- **Migrations.**
  - Main's latest migration is `0192_route_error_retries_and_held_attempts_index.sql`,
    so new ones start at `0193`.
  - Each phase below names its numbers, in dependency order. If main moves,
    run `python3 scripts/renumber-migrations.py` after merging `origin/main`.
    Never renumber by hand.
  - Each migration ends with `UPDATE meta SET value='N' WHERE key='state_format_version';`.
  - Migrations are additive until P12.
- **Limits.** Every limit is a Setting in the new `supervisor` group (P1).
  Each has a default and turns off at 0, where that makes sense. None goes in
  a constant, a CHECK or a trigger. No Setting stops a running command.
- **Tests.**
  - No new test binaries (`build-budget.toml`).
  - Server integration tests go in `crates/aq-server/tests/it_dashboard/`,
    in the `supervisor_*` modules, and `crates/aq-server/tests/it_playbook/`
    for digest and delivery sources.
  - Host tests go in `crates/aq-supervisor-host/tests/`, in existing targets.
  - No timing-sensitive tests: no sleeps, no single poll after an async event,
    no elapsed-time assertions.
  - The controller exposes `step(now)`, and tests call it with an explicit
    clock.
  - Tmux tests wait on a condition with no deadline, such as a marker file or
    the pane process exiting, inside nextest's own hang guard.
  - Do not wrap `cargo` in `timeout`.
- **Fixture CLI.** `crates/aq-supervisor-host/tests/fixtures/fake-cli.sh`
  stands in for Claude and Codex. It is a shell loop that reads one line from
  the terminal, appends it to `inputs.log`, runs any `aq ...` command the line
  names through the broker, and writes the Stop marker. It exits on `/exit` or
  EOF, and exits with an error on the line `CRASH`. The real CLIs are checked
  only in P11's live qualification.
- **Secrets.** Auth files and tokens are never logged, printed, typed into a
  pane or put in a Setting. Existing redaction stays (`subscription.rs`
  `redact_login`).

## Dependency order

```
P1 Settings ─┬─> P2 inbox channel ──┬─> P4 delivery ──┬─> P6 digest ──> P7 default-branch checks
             │                      │                  │
             └─> P3 session ────────┘                  ├─> P8 project pause/resume
                 controller ──> P5 Codex lease         ├─> P9 global tools + diagnostics
                                                       └─> P10 context + notes
P11 observability (after P3, P4, P9) ──> P12 cutover and deletion
```

P7, P8, P9 and P10 can run in parallel once P4 and P6 have merged. P5 can run
in parallel with P4.

---

## P1. Supervisor Settings group

**Scope.** Add a `supervisor` Settings group with every limit from the design,
following `crates/aq-role-settings/src/delivery.rs`: a struct with serde
defaults, the names kept when absent, and the same read and save path. Add a
second Settings document, `global_supervisor_markdown`, for the global role
text.

**Files.**
- `crates/aq-role-settings/src/supervisor.rs` (new);
- `crates/aq-role-settings/src/lib.rs`;
- `crates/aq-role-settings/src/store.rs` and `store/mutation.rs`;
- `crates/aq-role-settings/src/http.rs`.

**Migration `0193_supervisor_settings.sql`.**
- `ALTER TABLE role_settings ADD COLUMN supervisor JSONB`. NULL means the
  defaults.
- Add `global_supervisor_markdown TEXT` and
  `global_supervisor_revision BIGINT NOT NULL DEFAULT 0`.

**Settings and defaults.** "off" means the value 0. The design writes
these names with a `supervisor_` prefix, for example
`supervisor_inputs_per_hour`; in the group they are unprefixed.

| Name | Default | Notes |
|---|---|---|
| `digest_interval_ms` | 600000 | off |
| `digest_no_progress_ms` | 1800000 | |
| `digest_repeat_failures` | 5 | |
| `digest_operation_running_ms` | 900000 | |
| `digest_throughput_window_ms` | 21600000 | |
| `digest_throughput_drop_pct` | 50 | |
| `digest_stale_finding_ms` | 3600000 | |
| `digest_repeat_overrides` | 3 | |
| `inputs_per_hour` | 30 | off |
| `redeliver_after_idle_count` | 2 | |
| `crashloop_restarts` | 3 | off |
| `context_renew_tokens` | 150000 | off |
| `credential_ttl_ms` | 3600000 | |
| `heartbeat_stale_ms` | 120000 | |
| `notes_max_bytes` | 65536 | |
| `inspect_actions` | 50 | |
| `diagnostics_log_lines` | 200 | |
| `diagnostics_query_chars` | 200 | |
| `mail_retained_messages` | 5000 | |

**Tests.**
- Unit tests in `supervisor.rs`: defaults, absent fields, and rejecting
  unknown fields.
- `it_access::role_settings::settings_routes`: save, replay and revision
  fence for the group and for the global document, modelled on
  `the_supervisor_document_is_saved_replayed_and_fenced_over_http`.

**Acceptance.**
- `GET` and `POST` Settings round-trip the group.
- An owner edit changes the values that P3 and P6 read, without a deploy.
- Without the flag, nothing reads the group.

---

## P2. Inbox channel, owner posts, rolling retention

**Scope.**
1. Give each supervisor an inbox thread separate from its conversation.
2. Send to the inbox, not the conversation:
   - `system_message_in` (`crates/aq-server/src/agent_access/messaging/global/writes.rs:377`);
   - the playbook host adapter `supervisor.notify`
     (`playbooks/host_adapters/delivery_decisions.rs:155`);
   - `supervisor.escalate`, to the global supervisor's inbox;
   - worker mail addressed to a supervisor.
3. Let a supervisor read and acknowledge its inbox with the existing
   `message.inbox`, `message.body` and `message.ack`.
4. Add `supervisor.post`, which appends a supervisor message to its own
   conversation. It replaces the automatic final-answer reply.
5. Replace the conversation retention CHECKs and the
   `aq_supervisor_control::charge` refusal with rolling retention, keeping
   the last `mail_retained_messages` per thread.

**Files.**
- `crates/aq-server/src/agent_access/messaging/global/{writes.rs,reads.rs,reply.rs}`;
- `crates/aq-server/src/playbooks/host_adapters/delivery_decisions.rs`;
- `crates/aq-supervisor-control/src/{lib.rs,api.rs}`;
- `crates/aq-command-registry/src/catalog/collaboration.rs` (`supervisor.post`,
  and the inbox recipient for `message.send`);
- `crates/aq-server/src/row_retention.rs` (the rolling delete).

**Migration `0194_supervisor_inbox.sql`.**
- `ALTER TABLE supervisor_conversation_ids ADD COLUMN inbox_id UUID UNIQUE`,
  backfilled with `gen_random_uuid()` and then made `NOT NULL`.
- Drop the CHECKs on `retained_operations` and `retained_bytes` in
  `global_supervisor_conversation` and `project_supervisor_conversations`.
- Replace the retention-decrease guard in
  `guard_global_supervisor_conversation` so that rolling deletes are allowed.

**Tests (`it_dashboard::supervisor_turns`, new module `inbox`).**
- A playbook `supervisor.notify` lands in the inbox and not in the
  conversation.
- `supervisor.escalate` from project P lands in the global inbox, and P
  cannot read the global inbox.
- `supervisor.post` appears in the conversation with sender kind
  `supervisor`.
- Retention deletes the oldest messages past the Setting and never refuses
  new mail.

**Acceptance.**
- The owner chat shows owner messages and `supervisor.post` messages only.
- No path refuses mail because of retention.

---

## P3. Session controller

**Scope.** Under the flag, replace `aq-supervisor-host serve`'s turn loop
(`src/service.rs::poll`, `step`, `service/reservation.rs::scan`) with a
session controller in a new `src/session/` module:

- `session/mod.rs`: `Controller::step(now)`, one pass of the loop:
  1. read the control row and the Settings;
  2. reconcile the tmux session;
  3. renew the credential;
  4. write the heartbeat.

  `run` calls it on a 750 ms poll, as now.
- `session/launch.rs` builds the interactive command lines.
  - **Claude:** the arguments of `subscription/claude.rs::arguments` without
    `-p`, `--output-format`, `--input-format`, `--no-session-persistence` and
    `--tools ""`, plus `--session-id <uuid>`, or `--resume <uuid>` on
    restart. The settings enable the Stop and StopFailure hook, as
    `aq_handoff_note::harness::claude_interactive` does. The home seeds
    onboarding, trust and bypass acceptance, as `CLAUDE_RUNNER` does.
  - **Codex:** the interactive `codex` with the supervisor overrides of
    `subscription.rs::supervisor_overrides`, a `notify` program that writes
    the Stop marker, and `codex resume <id>` on restart.
  - The standing goal is passed as `--append-system-prompt-file`
    (Claude) or `developer_instructions` (Codex). It is built from
    `plan.rs::instructions`, moved to `session/goal.rs`, plus the session
    rules of design §6.1.
- `session/tmux.rs` handles the tmux session:
  - `new-session -d -s aq-supervisor`;
  - `has-session`;
  - pane PID and exit status (`remain-on-exit on`, `#{pane_dead}`,
    `#{pane_dead_status}`);
  - `kill-session`;
  - the input helpers: `load-buffer`, `paste-buffer -r -d`, and `send-keys`
    for Enter, as in `aq-worker/.../manual.rs:472-487`.
  - The native child runs as UID 10001 through the existing
    `subscription.rs::native_command` and `Identity::NATIVE`.
- `session/proof.rs` checks the stop proof: the tmux session is absent and
  `/proc` holds no process with UID 10001.
- The lifecycle in design §5:
  - start;
  - adopt by session name and recorded instance ID in `/host/session.json`;
  - crash restart with resume;
  - fresh start when resume fails;
  - `crashlooping` after `crashloop_restarts` restarts that never reached
    idle;
  - stop with proof and `clean_homes`.
  - A controller error is reported and retried on the next `step`. It never
    sets a sticky `failed` (delete `failed_revision` under the flag).
- The session credential. `reply::issue_credential` gets a session form with
  the `owner` scope and a TTL of `credential_ttl_ms`. The controller renews
  it at half its life and replaces `/host/session/supervisor.credential`
  atomically, then the staged copy in the native home. It is revoked at
  stop.
- Claude login. `CLAUDE_CODE_OAUTH_TOKEN` is read from the configured
  `secret_file`, as now. When the file's digest changes, the controller
  restarts the CLI with resume at the next idle point.
- Swarm admission. Keep `crate::config::swarm_wait` as the start condition.
  P12 replaces `swarm_supervisor_admissions` with a count of
  `supervisor_sessions` rows in a running phase. Under the flag,
  `aq-swarm-settings/src/admission.rs:87-90` reads both.

**Migration `0195_supervisor_sessions.sql`.** Create `supervisor_sessions`
with these columns:

- `conversation_id` PK, referencing `supervisor_controls`;
- `instance_id`;
- `phase`, in `starting`, `running`, `restarting`, `stopping`, `stopped` or
  `crashlooping`;
- `harness`, `provider`, `model` and `reasoning`;
- `cli_session_id`;
- `started_at_ms`, `heartbeat_at_ms` and `idle_since_ms`;
- `restarts` and `last_restart_reason`;
- `last_error`;
- `delivered_cursor`, `inbox_cursor`;
- `notes` (TEXT) and `notes_at_ms`.

**Files.**
- `crates/aq-supervisor-host/src/{service.rs,main.rs,subscription.rs,subscription/claude.rs}`;
- the new `src/session/*`;
- `crates/aq-server/src/agent_access/supervisor_conversation/reply.rs`;
- `crates/aq-swarm-settings/src/admission.rs`;
- `scripts/supervisor-service-manager.py` (the stop grace period, and no
  per-turn files);
- `Dockerfile.supervisor-host` (tmux is already present; add the hook
  scripts).

**Tests (`crates/aq-supervisor-host/tests/supervisor_session/`).** Each uses
the fixture CLI, real tmux and PostgreSQL.

- Start writes `starting` and then `running`. The fixture's first input is
  the start line.
- A new controller over the same `/host` adopts the live session. The
  fixture's PID is unchanged, and no second start line is typed.
- `CRASH` causes a restart with the resume argument (asserted from the
  fixture's argv log), and the `restarts` count goes up.
- Three crashes in a row without a Stop marker give `crashlooping`, and no
  further start follows. `supervisor.control` restart clears it.
- When a `step` fails because the database refuses a connection, the
  supervisor keeps its phase and the next `step` succeeds. Nothing becomes
  `failed`.
- Stop types `/exit`, the proof holds, and the credential is revoked
  (authenticating with it then fails).
- Credential renewal: calling `step` with `now` past half the TTL replaces the
  file, and the old token is refused after its expiry. The test uses explicit
  clocks.

**Acceptance.** With the flag, an enabled supervisor runs one CLI process
that survives across any number of inputs, a controller restart and a CLI
crash. `session_id` on the supervisors list is never null while it is
enabled.

---

## P4. Delivery into the live session

**Scope.**
- The controller reads new conversation and inbox mail after
  `delivered_cursor` and `inbox_cursor`.
- When the Stop marker is present (idle), it types one pointer line and
  Enter, then clears the marker. Owner mail is named first. The format is in
  design §7.1.
- Before typing, it writes `/host/session/input-<message-id>` and the cursor
  in one step, so a restarted controller never retypes.
- Delivered mail with no `message.body` or `message.ack` is listed again after
  `redeliver_after_idle_count` idle points.
- The controller counts typed inputs per rolling hour. Past
  `inputs_per_hour`, it delivers one coalesced pointer per
  `digest_interval_ms`. Nothing is dropped.
- `message.body` called by a supervisor on its own inbox acknowledges the
  message.

**Files.**
- `crates/aq-supervisor-host/src/session/deliver.rs` (new);
- `crates/aq-server/src/agent_access/messaging/global/reads.rs`;
- `crates/aq-supervisor-control/src/read.rs`.

**Migration.** None. It uses the P3 columns.

**Tests (`supervisor_session/deliver.rs`).**
- One owner message produces one pointer line in `inputs.log`.
- Three messages that arrive while the session is busy, with no Stop marker,
  produce one line, "3 new messages (1 owner)", at the next Stop.
- A controller restart between the marker write and the paste never produces
  a second line for that message.
- Unread mail is listed again only after the configured number of idle
  points. The test drives Stop markers, not time.
- Past `inputs_per_hour`, deliveries coalesce. The test calls `step` with
  explicit `now` values.

**Acceptance.** An owner message sent from the dashboard appears in the live
pane as one pointer line. The agent reads it, answers with `supervisor.post`,
and the answer appears in the owner chat. No new process starts.

---

## P5. Codex login lease for supervisors

**Scope.**
- Add `POST /v1/supervisor/login` and `POST /v1/supervisor/login/refresh?base_version=N`,
  authenticated by the session credential and serving the supervisor's
  provider login from the versioned store. The handlers are the same as in
  `crates/aq-server/src/manual_agents/session_login.rs`.
- At Codex start, the controller leases the newest version into the private
  home's `auth.json`.
- It watches the file. A change is written back with `base_version`. A 409
  means the store has a newer version, and the controller restarts the CLI
  with resume at the next idle point, on the newest login.
- Remove the fleet login volume and flock from
  `scripts/supervisor-service-manager.py:60-100` under a manager flag that
  P12 deletes.

**Files.**
- `crates/aq-server/src/manual_agents/session_login.rs` (extract the shared
  lease into a function);
- the new `crates/aq-supervisor-control/src/login.rs`;
- `crates/aq-supervisor-host/src/session/login.rs`;
- `scripts/supervisor-service-manager.py` and its test.

**Migration.** None.

**Tests.**
- `it_dashboard::supervisor_turns::login`: lease, write-back, a 409 on a
  stale base, and refusal without a session credential.
- Host test: a changed `auth.json` is posted once, and a 409 schedules a
  restart at the next idle point.

**Acceptance.** A Codex supervisor and a Codex task attempt refreshing the
same login never strand each other. Both end on the store's newest version.

---

## P6. Digest composer

**Scope.**
- A pure composer in the new `crates/aq-playbook-domain/src/supervisor_digest.rs`.
  It takes `(project or global, now, Settings, source rows)` and returns
  `Vec<Finding>`, grouped by cause and rendered as text.
- A store function gathers the source rows for the design §7.2 signals except
  red default branch, which P7 adds:
  - **tasks without progress:** stall evidence (`crates/aq-server/src/stall`);
  - **repeated failures:** delivery step failure records and playbook
    admissions;
  - **operations stuck running;**
  - **holds:** the `supervisor_hold_waits` view;
  - **merge queue:** delivery pull requests and `longest_merge_queue_wait_ms`;
  - **idle slots against ready work:** the `dashboard.capacity` query;
  - **attempts never started;**
  - **throughput:** performance outcomes;
  - **supervisor liveness, global digest only:** `supervisor_sessions`;
  - **repeated supervisor overrides:** `command_audit`.
- The tick, on `row_retention.rs` next to the hold sweep, does this:
  1. compose each enabled supervisor's digest when `digest_interval_ms` has
     passed since the last one;
  2. skip it when there are no findings and the finding-set digest matches
     the last one delivered;
  3. otherwise append it to the inbox as kind `digest`.
- Under the flag, the hold sweep (`scheduling_notices.rs::notify_with_graph`)
  stops sending first notices, reminders and reviews. The digest covers holds.

**Files.**
- `crates/aq-playbook-domain/src/supervisor_digest.rs` (new);
- `crates/aq-playbook-domain/src/scheduling_notices.rs`;
- `crates/aq-server/src/row_retention.rs`;
- `crates/aq-server/src/dashboard_api/performance/*` (read helpers only).

**Migration `0196_supervisor_digests.sql`.** Create `supervisor_digests`
(`conversation_id`, `composed_at_ms`, `findings_digest`, `message_id`,
`findings` JSONB), keeping the last N per supervisor under
`mail_retained_messages`.

**Tests.**
- Composer unit tests: one fixture per signal, with explicit `now`.
  - Threshold edges: below, at and above each Setting.
  - Grouping by cause.
  - The global digest lists per-project counts and supervisor liveness.
  - An unchanged finding set gives no delivery.
- `it_playbook` module `supervisor_digest`: a hold, a repeated delivery
  failure and a stuck operation in the database produce one digest with three
  groups. A second tick with nothing changed delivers nothing.

**Acceptance.** Replaying the 2026-11-28 fixtures for incidents 2, 3, 4 and
6 (design §11) yields findings that name the task, operation, cause and
count.

---

## P7. Default-branch check read

**Scope.**
- Add a forge read in `aq-delivery` that returns all check runs and statuses
  on the default-branch head through the GitHub App, not only the required
  ones. It is a mechanism. Playbooks do not change.
- Record each read in `default_branch_checks`.
- The digest adds the finding "default branch red since T, since merge M"
  when any check on the head has failed, with the failing check names and
  the last green head.
- It runs after each merge AQ records, and on the main sync tick
  (`main_sync_interval_ms`).

**Files.** `crates/aq-delivery/src/*` (forge read),
`crates/aq-playbook-domain/src/supervisor_digest.rs`, and the call site of
the main sync tick in `crates/aq-server`.

**Migration `0197_default_branch_checks.sql`.** Create
`default_branch_checks`, with these columns:

- `project_id` and `head` (PK together);
- `observed_at_ms`;
- `state`, in `green`, `red` or `pending`;
- `failing` (JSONB);
- `merged_by_task`.

Keep the last N rows per project under `mail_retained_messages`.

**Tests.**
- `aq-delivery` unit tests with fixture check-run payloads: required green
  with optional red gives `red`; all green gives `green`; queued gives
  `pending`.
- Composer test: a red head that follows a green one names the merge between
  them.

**Acceptance.** The museum incident fixture (required check green, smoke
red) gives a `red` finding within one digest.

---

## P8. Project pause and resume

**Scope.**
- Add `project.pause` and `project.resume` (`project.admin`, route
  `/api/projects/{id}/pause|resume`). They are allowed to that project's
  supervisor by `names_only`.
- A paused project admits no new attempts and runs no delivery merge
  operation.
- The pause applies where the operations are refused, in the admission and
  merge mechanisms, not in playbook policy. Playbook runs see "project
  paused" as an operation refusal and wait. Running attempts continue.
- The digest shows "project paused by X since T, reason R".

**Files.**
- `crates/aq-server/src/project_bindings.rs`;
- `crates/aq-admission`;
- the `aq-delivery` merge operation;
- `crates/aq-command-registry/src/catalog/operations.rs`;
- `crates/aq-supervisor-control/src/owner.rs` tests.

**Migration `0198_project_pause.sql`.**
`ALTER TABLE project_execution_bindings ADD COLUMN paused JSONB`, holding
`{by, reason, at_ms}`, or NULL.

**Tests.**
- `it_playbook::project_bindings`: pause refuses a new admission and a merge,
  keeps a running attempt, and resume lifts both.
- A project supervisor may pause its own project and is refused for another
  project (`owner.rs` unit tests).

**Acceptance.** A project supervisor can stop merges onto a red main and
start them again without the binding-replacement command.

---

## P9. Global supervisor tools and platform diagnostics

**Scope.**

| Command | Who | Effect |
|---|---|---|
| `supervisor.inspect` | global and owner | Returns the `supervisor_sessions` row, unread inbox count and oldest age, notes, the last `inspect_actions` rows of `supervisor_actions`, and the terminal tail |
| `supervisor.nudge` | global and owner | Puts a `nudge` message in the target's inbox, delivered by P4 |
| `supervisor.restart` | global and owner, with `fresh: bool` | Sets a restart request on the control row; the target controller stops with proof and starts, using resume unless `fresh` |
| `supervisor.renew` | a supervisor, on itself | A fresh restart at the next idle point |
| `platform.diagnostics` | global and owner, read-only | The design §7.4 excerpts, bounded by the `diagnostics_*` Settings |

- The global role text moves from `plan.rs` to the Settings document
  `global_supervisor_markdown`, defaulting to a new compiled
  `global_role.txt`. It states the two-channel rule:
  - post to the owner chat only answers, results, decisions needed and
    human-worthy escalations;
  - delegate project work by mail to project supervisors, then report back.
- `project_role.txt` is rewritten for a long-running session. Drop line 23,
  and keep the decision guidance as reference rather than a per-turn ending.
- The view `supervisor_actions` is defined over `command_audit` joined to
  `supervisor_controls.actor_id`.

**Files.**
- `crates/aq-command-registry/src/catalog/{collaboration.rs,dashboard.rs}`;
- `crates/aq-supervisor-control/src/{api.rs,admin.rs}`;
- the new `crates/aq-server/src/platform_diagnostics.rs`;
- `crates/aq-supervisor-host/src/session/goal.rs`, `global_role.txt` and
  `project_role.txt`.

**Migration `0199_supervisor_actions_view.sql`.**
- The view `supervisor_actions`.
- `ALTER TABLE supervisor_controls ADD COLUMN restart_request JSONB`.

**Tests.**
- `it_dashboard::supervisor_turns`, new module `global_tools`:
  - inspect returns another supervisor's state to the global supervisor and is
    refused to a project supervisor;
  - nudge lands in the target inbox;
  - restart sets the request, and the host test sees the controller act on it
    at the next `step`.
- `platform.diagnostics` is refused to project supervisors. Its output stays
  within the Settings bounds, and it contains no connection strings or
  tokens (an assertion on fixture log lines that contain a fake token).

**Acceptance.**
- Asked "what is the museum supervisor doing?", the global supervisor answers
  from `supervisor.inspect` without the owner opening a terminal.
- Asked "check every project for stuck work", it mails each project
  supervisor and posts one combined report to the owner chat.

---

## P10. Context, notes and renewal

**Scope.**
- At each idle point, the controller copies `/workspace/notes.md` to
  `supervisor_sessions.notes`, bounded by `notes_max_bytes`. Over the bound,
  it types "notes.md is over N bytes; shorten it" and never truncates.
- It reads context use from the CLI transcript: Claude's project JSONL and
  Codex's `sessions` (paths in `aq_handoff_note::harness::DriverHarness::transcript_dir`).
  Above `context_renew_tokens`, it renews at the next idle point:
  1. it types "Update notes.md now; you will be renewed";
  2. at the following idle point, it starts fresh.
- Renewal also happens on `supervisor.renew`, on `supervisor.restart fresh`,
  and when resume fails after a crash.
- The renewal input is in design §6.2.
- The old transcript is archived under `/host/transcripts/` and its digest is
  recorded. The rolling count is kept under `mail_retained_messages`.

**Files.** `crates/aq-supervisor-host/src/session/{context.rs,notes.rs}`.

**Migration.** None. It uses the P3 columns.

**Tests (host).**
- A fixture transcript above the threshold leads to the warn line and then a
  fresh start, with no resume argument.
- Notes over the bound produce the shorten line, and the file is unchanged.
- A failed resume (the fixture exits at once on `--resume`) is followed by a
  fresh start.

**Acceptance.** A renewed supervisor's first commands read its notes and
inbox, and its open issues carry over. This is checked in P11 qualification.

---

## P11. Observability and live qualification

**Scope.**
- **Server.**
  - Stream each supervisor pane to the dashboard with the manual-session
    terminal stream: add a `Subject::Supervisor` to
    `crates/aq-manual-sessions/src/lib.rs` and the relay.
  - The supervisor controller pushes screen frames over the supervisor
    channel.
  - Input is accepted only from the owner, and only if design Q7 allows it.
- **Supervisors list (`/api/supervisors`, `aq-supervisor-control/src/api.rs`).**
  Add phase, running since, restarts, unread count, open findings and last
  command.
- **Dashboard (aq-dashboard repository).**
  - The supervisors page gets the new columns.
  - A per-supervisor view with tabs: Chat (conversation), Inbox, Terminal
    (`manualTerminalClient.ts`), Actions (`supervisor_actions`) and Notes.
  - The global supervisor's Chat tab is the main chat.
- **Discord.** A dead or crashlooping global supervisor raises an
  `aq-notifications` event.
- **Live qualification on a designated test deployment (ms1), with the flag
  on.**
  1. Run one project supervisor and the global supervisor on Claude.
  2. Then switch the project supervisor to Codex.
  3. Check these:
     - mail delivery;
     - a digest;
     - crash and resume, by killing the CLI;
     - a controller restart and adoption;
     - renewal;
     - Codex login refresh;
     - a global inspect, nudge and restart;
     - a project pause and resume.
  4. Record the outcomes in `docs/implementation/long-running-supervisors-qualification.md`.

**Files.**
- `crates/aq-manual-sessions/src/{lib.rs,stream.rs,terminal.rs}`;
- `crates/aq-supervisor-control/src/api.rs`;
- aq-dashboard `src/api/supervisors.ts`, `src/api/adapters/supervisor.ts` and
  the supervisor feature views.

**Tests.**
- `it_dashboard::supervisor_turns::stream`: a frame posted by a supervisor
  credential reaches an owner viewer and is refused to another supervisor.
- Dashboard contract fixtures for the extended list.

**Acceptance.** The owner can see what each supervisor is doing without a
shell: its phase, its live terminal, its actions log, its notes and its
chat. Every qualification step is recorded as passed.

---

## P12. Cutover and deletion

**Scope.**
1. Enable `long_running_supervisors` in the release images.
2. Roll the server and supervisor images together, because the supervisor
   binary embeds the registry.
3. Delete the per-turn path and the flag conditions, as listed in design §10:
   - **`crates/aq-central-authority`**, removed from the workspace.
   - **`crates/aq-supervisor-host`:**
     - `src/service/{reservation.rs,retry.rs,reconcile.rs,reconcile/,plan.rs,plan/descriptors.rs}`;
     - `src/{conversation.rs,bridge.rs,journal.rs,verifier.rs,adapter.rs}`;
     - the central-session `Supervisor` in `src/lib.rs`;
     - the `run|stop|status|native` commands in `main.rs`;
     - the headless turns in `subscription.rs` and `subscription/claude.rs`;
     - the `automatic_turn_retries` config field;
     - the turn-based tests under `tests/supervisor_session`. Keep the tests
       of the internal mode.
   - **`crates/aq-server`:**
     - `agent_access/messaging/global/dispatch.rs`;
     - the supervisor conversation reservations;
     - per-generation reply credentials;
     - automatic reply publication;
     - the conversation-thread arm of `system_message_in`.
   - **`crates/aq-playbook-domain/src/scheduling_notices.rs`:** first
     notices, reminders, the project review, `DECISION`, `FIRST_NOTICE_MS`
     and `RETRY_CHECK_MS`.
   - **`crates/aq-role-settings/src/delivery.rs`:** `hold_followup_interval_ms`
     and its `KEPT_WHEN_ABSENT` entry.
   - **`crates/aq-swarm-settings/src/admission.rs`:** the generation arm.
   - **`scripts/supervisor-service-manager.py`:** the login volume and the
     per-turn file handling.
   - **`crates/aq-supervisor-host/README.md`:** rewrite it for the session
     controller.
4. Remove the flag from every `Cargo.toml` and delete each `cfg` condition.

**Migration `0200_drop_turn_supervisors.sql`.**
- Drop `central_supervisor_actors`, `central_supervisor_reservations`,
  `central_supervisor_mail_members`, `central_supervisor_operations`,
  `central_supervisor_dispatches`, `central_supervisor_replies` and
  `central_supervisor_credentials`.
- Drop `central_host_launches`, `central_host_facts` and the migration 0046
  central-session tables, including `central_session_generations`.
- Drop `swarm_supervisor_admissions` and `guard_supervisor_swarm_admission`.
- Drop `supervisor_hold_followups` and `supervisor_service_reports`.
- Drop the SQL functions and triggers that only these tables use, such as
  `central_global_mail_source_valid` if nothing else calls it. Check with
  `grep` and the migration catalog.
- Keep `supervisor_hold_waits` and `supervisor_hold_waits_recorded`.

**Tests.**
- `it_schema::migration_catalog` and `store::migrations_are_idempotent` pass.
- `scripts/build-budget.py` shows aq-server lib lines and test binaries equal
  to or lower than main.
- `cargo tree -i aq-central-authority` finds nothing.
- The full workspace suite passes, and so does a build with
  `--features supervisor_full_access`.

**Acceptance.**
- `grep -rn 'central_supervisor_\|CentralPlan\|dispatch::prepare_turn\|hold_followup' crates`
  returns nothing outside dropped-migration history.
- `grep -rn 'long_running_supervisors' .` returns nothing.

## Rollout and cutover

1. **P1 to P11 merge to main behind the flag.** Each phase is one ticket and
   one pull request, merged when its checks pass. Release images stay
   flag-off, so the live per-turn supervisors are untouched.
2. **Qualification (P11) on ms1, using a flag-on image pair.** It covers one
   project supervisor and the global supervisor on a designated test scope.
   Live projects keep the flag-off images.
3. **Owner review.**
   - The qualification record.
   - One day of the test scope's actions log.
   - Owner-chat noise: the owner chat must hold no digest or sweep text.
4. **Cutover (P12).**
   1. Merge the deletion PR.
   2. Build release images.
   3. Stop every supervisor with `supervisor.control enabled=false`, and wait
      for `stopped` with proof.
   4. Deploy the server and supervisor images together.
   5. The migration drops the per-turn tables. Conversation history is
      untouched, because the conversation and mailbox tables are kept.
   6. Re-enable the supervisors.
   7. Each one starts a fresh session. Its first input points it at its
      inbox, which holds whatever arrived while it was stopped.
5. **Rollback.** There is no compatibility layer, so rollback means
   redeploying the previous image pair against a database restored from the
   pre-cutover backup. Take that backup in step 4, before the migration
   runs. Mail that arrived after the backup is lost on rollback. Record that
   in the cutover note.

## Review focus

- No path can type the same pointer twice after a controller restart (P4).
- A supervisor credential is never readable by another supervisor. A
  project supervisor's credential never passes `names_only` for another
  project (P3, P9).
- No limit is a constant, CHECK or trigger. Every one is in the P1 group.
- No test waits on elapsed time.
- The owner chat receives only owner messages and `supervisor.post`, plus the
  one AQ line when the global supervisor is dead or crashlooping (P2, P11).
