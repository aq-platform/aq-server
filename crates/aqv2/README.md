# AQ v2 CLI

The v2 command line: the owner's terminal and, inside a sandbox, the agent's
channel to AQ (spec [0006](../../docs/specs/0006-agent-channel.md) §4). Build
with `cargo build --locked -p aqv2 --release`.

## Names

Hosts use `aq`. Sandboxes use `/opt/aq/bin/aq`. If both versions are installed
on a host, give the legacy Python CLI the name `aq1` before installing v2.

The static Linux release asset is `aqv2-x86_64-linux`, with its checksum in
`SHA256SUMS`. Install it as `aq` on the host. For a local release build,
install `target/release/aqv2` as `aq`. Help and recovery hints use the
name `aq` when the binary is invoked under that name.

## Modes

The mode is chosen at startup:

- **Owner mode:** connect to the admin listener over HTTPS with an Access token file,
  or use `--local` with a loopback HTTP development origin.
- **Channel mode:** `AQ_CHANNEL=unix:/aq/channel/aq.sock`, inside a sandbox.
  The CLI speaks HTTP/1.1 over that Unix socket and sends no credential: the
  channel proxy behind the socket injects the attempt's credential. With
  `AQ_CHANNEL` set, `--cf-access-token-file` and `--origin` are refused. A
  missing socket is `channel_closed` (exit 13) before anything is sent.

Both modes share the `aq-human-http` rules: bounded bodies, no redirects, no
environment proxies, no automatic resend of a mutation, and never echoing raw
error bodies or credential material. A channel request also sends no `Origin`.

## Commands

Every registered command (`protocol/commands/v1/commands.json`) runs through
the generic command surface, `POST /api/v1/commands/{name}`:

```text
aq commands [--all]                  # what you may run (with each grant's scope); --all adds the rest and why
aq whoami                            # attempt, task, project, session (and generation), supervisor conversation, grants, credential expiry
aq run NAME [--param KEY=VALUE | --param KEY:=JSON]... [--params-file FILE|-]
       [--subject TYPE:ID[:REVISION]] [--expect TYPE=REVISION]... [--reason TEXT]
       [--operation-id UUID] [--describe]
aq <cli tokens> [flags] [run flags]  # e.g. aq task list --project-id ID --limit 5
aq <cli tokens> --help               # the command's summary, grant and flags (no connection)
aq <group>                           # the commands under those tokens, e.g. aq project
```

- `run` sends `params`; a mutation gets a fresh `operation_id`, which is also
  put into `params` when the command's params carry one. `--json` is the
  output switch everywhere, so a params file is `--params-file` (spec §4.4
  wrote `--json FILE`).
- A command's CLI tokens (its `cli` field) also reach it. Tokens this binary
  does not know are resolved through `GET /api/v1/commands?all=true`, and
  `run` sends any name, so a command added to the server later needs no CLI
  change.
- After a command's CLI tokens, each param of its published schema is a flag:
  `--project-id ID` is `--param project_id=ID`. The value is typed by the
  schema: an integer or boolean param is sent as a number or boolean, an enum
  is checked against its values, a list of strings is a repeatable flag, and
  anything else is JSON when it parses as JSON and text otherwise. A boolean
  flag alone is `true`. `--param` still works and may be mixed with flags; a
  param given both ways is refused. A param named like one of `run`'s own
  flags (`reason`, `subject`, `expect`, `param`) is given with `--param`.
- A mutation that goes through the action union names what it changes by a
  param: `aq task cancel --task-id ID --project-id P --expected-version 7`.
  The server builds the action's subject and expected versions from those
  params, so `--subject` and `--expect` are needed only to override them.
- Flags and help come from the catalog built into the binary, for the mode's
  principal (owner, or the agent in a sandbox). They are a convenience: a
  required param that is missing is refused by the server, not the CLI, and a
  command the binary does not know takes `--param` only. The three wait
  requests (`wait register|ack|inspect`) are described by a schema outside
  the catalog and have no generated flags.
- `--describe` prints the built-in description (grant, target rule, params
  schema per principal) without a connection.

Typed subcommands are thin wrappers that build the same request. Params follow
the route that serves the caller: the agent's route in channel mode, the
owner's REST read or action-union payload in owner mode.

```text
aq task show [self|TASK_ID] [--project P]
aq task children [--param task_id=ID] | aq task history [--param task_id=ID]
aq task create --title T [--body B|-] [--acceptance-criteria A] [--label L]... [--parent self|TASK_ID]
               [--draft] [--priority N] [--task-type K] [--role R] [--project P --expected-project-revision R]
aq knowledge search TEXT [--kind task|knowledge] [--limit N] [--cursor C]
aq knowledge show ID [--project P]
aq knowledge author --title T [--body B|-] [--label L]... [--content-type note|fact|…] [--reason R]
aq comment add BODY|- [--task T --project P] [--input true|false]
aq comment list [--task T --project P] [--limit N] [--cursor C]
aq comment edit COMMENT --body B --revision R [--project P]
aq comment delete COMMENT --revision R [--project P]
aq question ask TEXT|-
aq question show ID
aq question wait ID [--timeout 300] [--interval 5]
aq wait register|inspect|ack --request FILE|-
aq wait list | aq wait show ID
aq message send BODY|- [--to task|task:ID|session|supervisor|supervisor:CONVERSATION | --to-json JSON] [--thread ID]
aq message inbox [--to …] [--after 0] [--limit 32] [--thread ID]
aq message body MESSAGE [--to …] [--offset 0] [--max-bytes 16384]
aq message ack MESSAGE [--to …] [--read]
aq operation show ID
```

- In a sandbox `self` is the attempt's task, `--parent self` makes a subtask,
  a comment goes on the attempt's own task, `comment list` lists the
  attempt's own task unless `--task` names another, `comment edit` and
  `comment delete` change only the agent's own comments, and `wait list` /
  `wait show` show the attempt's own waits. `task children` and
  `task history` (generic tokens) read the attempt's task unless
  `--param task_id=ID` names another. Owner mode needs the IDs the owner
  routes take (`--project`, `--task`, `--expected-project-revision`).
- `knowledge author` is a `create_finding` graph command for an agent and a
  `knowledge.author` action for the owner.
- `question wait` re-reads `question.show` until the state is `answered`,
  within `--timeout` seconds (at most 3600). Each read is its own bounded
  request. If the question is still open it exits 16 and the question stays
  open.
- Mailboxes in a sandbox, all from `whoami`: `--to task` is the attempt's own
  task mailbox, `--to session` its own session mailbox (`session_generation`)
  and `--to supervisor` the current supervisor conversation
  (`supervisor_conversation_id`). `supervisor:CONVERSATION_ID` names a
  conversation explicitly. A server whose `whoami` lacks those fields, or has
  no open supervisor conversation, is refused before sending (exit 2); any
  other mailbox takes `--to-json`.

### Result claim (worker-local)

```text
aq result submit --request-file "$AQ_AGENT_RESULT_DIR/submissions/request.json"
aq result status
```

`result` is not a server command and opens no connection (spec 0006 §9
step 4). It replaces `aq-agent result` with the same contract,
`aq-agent-result-local-1` (vendored from aq-worker as
`vendor/aq-agent-result-local-0.1.0`), and the same files and output:

- The outbox is the attempt's private directory named by
  `AQ_AGENT_RESULT_DIR`, installed by the worker (0700, owned by the agent's
  uid, `binding.json`, `presence.json` and `owner.lock` from the worker, only
  `submissions/` writable). An absent variable or an unsafe directory is
  refused; nothing falls back to another path.
- The request is `{"schema_version":1,"conclusion":"…"}` (one nonblank line,
  at most 512 bytes) in a regular, unlinked file of at most 4 KiB. The CLI adds
  the worker's binding; the request cannot name operations, stops or receipts.
- `submit` publishes one original claim (`submissions/submission.json`, create
  only, never replaced) and waits at most two seconds, capped by the original
  execution deadline, for the worker's acknowledgment. The same claim again is
  a replay; a different one is a conflict and the original is kept.
- Output is the local result document on stdout (`--json` wraps it as
  `{"schema_version":1,"data":…}`), with `aq-agent result`'s exit statuses:
  0 ready or recorded, 10 pending (inspect `phase`), 11 conflict, 13 needs
  reconciliation or outcome unknown, 15 unusable channel or request (a fixed
  `invalid_contract_or_private_state` document on stderr, never a path or a
  raw error).
- `tests/golden/result.json` pins every step. aq-worker checks `aq-agent
  result` against the same file, so the bundle's `aq-agent` wrapper
  (`exec aq "$@"`) keeps `aq-agent result submit|status` working unchanged.

The owner subcommands below (`tasks`, `decisions`, `messages`, `chat`,
`workers`, `projects`) call owner routes on the admin listener and are refused
in channel mode; `operations show` there is `operation show`.

## Output and exit status

`--json` prints one document: `{"schema_version":1,"data":…}` or
`{"schema_version":1,"error":{…}}`, on stdout. Human output prints reads as
formatted JSON, `commands` and `whoami` as text, and errors on stderr; server
text is escaped so it cannot drive the terminal.

A refusal (§6.8) keeps its published fields (`code`, `command`, `grant`,
`held`, `message`, `effect`, `request_id`). Human output prints the message,
the grant the command needs and what is held. A refusal is `not_applied`,
so it has no recovery command.

| Exit | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Any other error |
| 2 | Invalid arguments |
| 10 | Mutation pending or unknown: inspect the printed operation ID |
| 11 | Mutation conflict |
| 12 | Mutation rejected |
| 13 | Transport failure or closed channel (a mutation's outcome may be unknown) |
| 14 | Refused: `grant_missing`, `scope_denied`, `owner_only`, `quota_exceeded`, `session_revoked`, `session_expired`, `channel_refused`, `not_available`, `unauthorized` (kept from the aq-agent contract) |
| 15 | Invalid server response |
| 16 | A bounded wait ended before its condition |

## Sandbox template

What the sandbox runtime bundle ships (the aq-worker template owns the files):

- the release asset `aqv2-x86_64-linux`, pinned by its SHA-256 from the
  release's `SHA256SUMS`, installed as `/opt/aq/bin/aq` (mode 0755, owned by
  root). B7's "never ship `aq`" check is inverted: the bundle must contain
  `/opt/aq/bin/aq`.
- `manifest.json` lists it as an executable entry (`name: "aq"`, its
  version, `path: "/opt/aq/bin/aq"`, `sha256`, `bytes`).
- `aq-agent` stays for one template generation as a wrapper that execs `aq`
  (spec §9 step 3); `aq-agent result` is now `aq result submit|status`
  (above), which the wrapper reaches unchanged.
- No credential and no token file: the launch writes only
  `AQ_CHANNEL=unix:/aq/channel/aq.sock` into `/aq/in/env`, and
  `/opt/aq/bin` is on the agent's `PATH`. The runner note tells the agent
  that `aq` is available and that `aq commands` lists what it may run.
- The bundle checks: `aq --version` runs, and `aq --help` says `Usage: aq`.

## Owner mode

For an HTTPS deployment, supply `--origin https://aq.example` and
`--cf-access-token-file /absolute/private/access.jwt`. The token file must be a
regular owner-only file owned by the current user, with no links.

For a local development deployment, supply `--local` and its loopback HTTP
origin. The server supplies its configured development identity. For example:

```sh
aq --local --origin http://127.0.0.1:28080 projects list
```

Authentication, origin checks, CSRF headers, byte budgets, timeouts and
redirect/proxy/retry rules come from `aq-human-http`. The server decides
authorization.

The following examples omit the connection flags.

```text
aq tasks list
aq tasks list --project PROJECT_UUID --limit 25 --cursor CURSOR
aq tasks show TASK_UUID --project PROJECT_UUID
aq tasks create --project PROJECT_UUID --expected-project-revision 1 --title "Write launch notes" --body "Document accepted behavior" --acceptance-criteria "Notes reviewed" --label docs --task-state draft
aq tasks dependencies show TASK_UUID --project PROJECT_UUID
aq tasks dependencies list --project PROJECT_UUID --cursor EDGE_UUID
aq tasks dependencies add TASK_UUID --project PROJECT_UUID --blocker-project-id BLOCKER_PROJECT_UUID --blocker-id BLOCKER_UUID
aq tasks dependencies remove TASK_UUID --project PROJECT_UUID --edge-id EDGE_UUID --revision 5
aq decisions list --project PROJECT_UUID --state open
aq decisions show DECISION_UUID
aq decisions respond DECISION_UUID --request answer.json
aq messages inbox --after 0 --limit 16
aq messages send "Please inspect the pending decision."
aq chat
aq chat --once "Please summarize the queue" --timeout 120
aq workers list
aq projects list --limit 25
aq projects show PROJECT_UUID
aq operations show OPERATION_UUID
```

`tasks list` without a project reads the bounded task overview; `--limit` sets
its per-project task limit (1–32), and `--cursor` supplies its `next_after`
project UUID. Project task lists use the owner's ordinary `limit` and opaque
`cursor`. Pagination and coverage metadata are preserved in output; lists do
not automatically fetch more pages.

`answer.json` is the `decision.resolve` payload published in
`protocol/dashboard-actions/v1/fixtures/request-decision-resolve.json` (the
`payload` object). It includes `schema_version: 1`, `decision_id`, a numeric
`expected_decision_revision`, `choice` (`approve` or `reject`),
`comment`, and the immutable `expected_subject` artifact (`id`, `version`,
`digest`) from inspection. The CLI replaces any `operation_id` with a newly
minted UUID, binds it to both the envelope and payload, and preserves the
expected subject. Payload files must be regular, nonsymlink files of at most
64 KiB. The server validates domain fields and expected revisions.

Each mutation makes exactly one `POST /api/v1/actions`. A fresh client-minted
operation UUID appears both outside and inside the domain payload; messages
also get a distinct fresh message UUID. A confirmed supervisor send means
mailbox admission only. Pending, unknown, conflict, rejection, HTTP failure,
invalid response and transport loss return a nonzero status and the original
operation ID. Inspect that ID with `operations show`; this only calls
`GET /api/v1/operations/{id}`. An absent operation does not prove non-admission.
The CLI never resends a mutation or switches to a legacy write route.

The owner groups send task creation, task cancel and retry, decision response,
worker revocation and supervisor message enqueue through the action union.

- `tasks cancel ID --project P [--revision R]` and `tasks retry ID --project P
  [--revision R]` send `task.cancel` and `task.retry`. `R` is the task version
  the change expects. Without it the CLI first reads the task
  (`GET /api/human/projects/{P}/tasks/{ID}`) and sends the version it saw; the
  server compares it again, so a task that changed in between is a conflict.
  `--reason TEXT` goes with the action. A retry of a task a budget holds
  overrides the budget, and the task's history shows this reason.
- `workers revoke MACHINE` sends `worker.revoke`. `MACHINE` is a machine key
  (the `id` of a machine in `run dashboard.swarm`; `workers list` shows node
  IDs, not keys), or the node ID of a legacy node that belongs to no service
  machine (sent as `node:<uuid>`). The server refuses a node of a service
  machine and asks for the machine.

### Cross-project dependencies

`tasks dependencies` calls the owner's cross-project dependency routes,
`/api/human/projects/{P}/tasks/{ID}/cross-project-dependencies` (GET, POST) and
`/api/human/projects/{P}/cross-project-dependencies` (GET). It does not use the
action union. They are documented in
[`docs/operations/agent-access.md`](../../docs/operations/agent-access.md#cross-project-dependencies).
The server checks direct owner access, both projects' bindings, the task
version and any live attempt. Graph refuses cycles, duplicate links and
closed blockers. The CLI decides none of these.

- `show ID --project P` prints the task's `version`, `can_add` and its links
  in both directions. `incoming` links block the task, and `outgoing` links
  point to tasks it blocks. Each link has `edge_id`, `satisfied` and `other`, the
  linked task with `project_id`, `project_name` and `enabled`. `other` is null when
  the linked project is not visible. `list --project P` gives every link of the
  project, with the local `task_id` on each. Pages hold up to 64 links. Pass
  `next_cursor` back as `--cursor`.
- `add ID --project P --blocker-project-id BP --blocker-id B` makes `B` in
  project `BP` block `ID`. `BP` must differ from `P`. A blocker in the same
  project is refused before sending, with a pointer to
  `task dependency add`, which is unchanged.
- `remove ID --project P --edge-id E` removes a link from its dependent, the
  task whose `show` lists it as `incoming`. For an outgoing link, run it with
  the other task and project. A link stays removable while `other` is null.
- `add` and `remove` send `--revision R` (alias `--expected-version`) or the
  `version` that `show` reads first. Each sends exactly one POST with a fresh
  operation ID, or with `--operation-id`. On success they print `operation_id`,
  `edge_id`, `expected_version` and the task's new `version`.
- Errors carry `operation_id` and `expected_version`. The server's message is
  never printed:
  - Exit 11, `dependency_conflict` (409): a cycle, a duplicate link, a closed
    blocker, a stale version, a disabled project or a live attempt. Read
    `show` again before retrying.
  - Exit 12, `dependency_rejected` (400).
  - Exit 1, `not_found` (404): the project, task, blocker or edge is unavailable.
  - Exit 14, `owner_only` (403): not a direct owner request. Supervisor
    delegation is refused.
  - Exit 10 (5xx), 13 (transport) or 15 (invalid receipt): the outcome is
    unknown. These print a `recovery` command that repeats the same operation
    ID and version, which the server replays. These operations are not in
    `operations show`.
- Through the channel, `tasks dependencies` is refused like the other owner
  groups, so agents gain no access.

`workers enroll` and `projects onboard` return `unsupported` without making
HTTP requests: no action kind serves them, and this CLI does not route around
their absence.

The published `human-supervisor-conversation-1` foundation has human-only
history and explicitly unavailable runtime. Consequently `chat --once` currently
returns `unsupported` after discovery, before sending, even with `--timeout`.
Live send/wait/reply and timeout behavior require F1b's published reply and
correlation contract. `chat`, `messages inbox`, and `messages send` work with the
published foundation. No live reply or timeout qualification is claimed.

`--json` is accepted before or after command groups. Success is
`{"schema_version":1,"data":<server response>}`; failure is
`{"schema_version":1,"error":{"code":"...","message":"...",...}}`.
Mutation failures also carry `operation_id` and a read-only recovery command.
Unconfirmed operation errors include the returned operation under `operation`.
JSON errors go to stdout and exit nonzero; human errors go to stderr. Raw
HTTP error bodies and credential contents are never printed. Human read output
is formatted JSON, which escapes terminal control characters.
