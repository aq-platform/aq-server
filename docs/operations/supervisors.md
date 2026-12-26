# Supervisors

Each enabled supervisor runs one persistent interactive CLI in its own
server-side container, with separate supervisor capacity. Owner chat contains
owner messages and explicit `supervisor.post` messages. Internal inbox mail and
periodic digests stay separate. The terminal is read-only.

The controller adopts a live tmux instance after restart, resumes a crashed CLI,
and renews context at idle points. Settings control digest and delivery limits,
crash-loop handling, context renewal, credential leases, and rolling retention.

The supervisor limit `event_wake_interval_ms` sets the minimum interval between
ordinary event inputs (default 600000 ms, maximum one week; 0 disables batching).
The first event can wake immediately. Later pending events share the next bounded
inline input, with continuation reads when the terminal or page limit is reached.
Owner messages, central-supervisor replies and owner answers to supervisor
questions bypass both this interval and the hourly input throttle at the next idle
point. They can release pending events along with their input. Owner-only inputs
do not move the event deadline. Escalation replies bypass even a full event
page; a separate delivery cursor preserves the queued events. The deadline
survives controller adoption.
AQ-managed publication conflicts, launch closure and replacement evidence waits
do not trigger inputs or hold findings in digests; their notices remain readable
in the inbox. Holds needing a retry or publication decision still wake normally.

Stop revokes credentials after proving tmux and the native UID's processes gone.

Wake mail includes a bounded `task_context` snapshot for named tasks: current
state and version, readiness holds and wake conditions, and the latest attempt,
result and delivery states. The controller reads these through the session's
`task.work` authority; unavailable or oversized snapshots are omitted. Task IDs
are deduplicated across the page, with up to 32 UUIDs considered per message.
`global.supervisor_limits.wake_task_context_max_bytes` bounds the serialized task facts
across one wake (default 1,536 bytes, range 256–2,048); the terminal's input bound
still applies. Tasks without an attempt can be resolved in project supervisor
mail; global mail resolves the project from a recorded attempt.

`global.supervisor_limits.document_max_bytes` bounds the supervisor document (default
16,384 bytes; 0 is no limit). The general document size limit also applies.

The global supervisor can also restart the AQ server itself (`server.restart`,
to reload credentials read at startup) and deploy a merged commit
(`server.deploy`). Both are off until the owner enables them in Settings and
need the host program described in [host-control.md](host-control.md).
Once deploys are enabled, a commit that `server.release_checks` reports
`ready_to_deploy` is deployed without asking the owner, who gets a notice
afterwards.

## Session telemetry

Use `aq run session.supervisor.telemetry --param 'conversation_id=<uuid>' --param 'limit:=50'`
or invoke the same command through MCP. Owners and global supervisors may read
any supervisor conversation. Project supervisors may read conversations in
their own project. Supply the optional `session_id` to check the conversation's
stable session identity.

Events page forward by sequence. Reuse `next_after_sequence` as
`after_sequence` while `has_more` is true, keeping the same filters. The optional
`through_sequence` is inclusive. The time window uses Unix milliseconds
`from_ms` (inclusive) and `until_ms` (exclusive). Transcript events can arrive
after their timestamps, so poll by sequence for new observations. AQ retains
the latest 10,000 events per conversation.

- `wake_ready` includes each message's cause and enqueue time, plus the
  controller's idle observation. Join `wake_delivered` and native turn/input
  records by `wake_id`. A throttled message may later share a batch, so match its
  ID against the messages in `wake_ready`. Delivery records a successful
  terminal paste. Each exported event also has nullable `cause_at_ms` (Unix epoch
  milliseconds): for `wake_ready`, the recorded enqueue time of the message
  matching `wake_id`; for `wake_throttled`, its recorded cause time. Other events
  and older wakes without that timestamp return null; AQ does not infer it.
  Subtract it from the matching `wake_delivered.at_ms` to measure cause-to-dispatch
  separately from delivery-to-turn and later intervals. No message bodies are
  included.
- Join turn, model and tool events by `cli_session_id` and `turn_id`, and match
  tool boundaries by `tool_call_id`. A model span ends at the transcript's usage
  timestamp. Its optional start is the prior observed turn, model or tool
  boundary, so this window can include CLI overhead. For Claude, use the
  latest usage snapshot per `request_id` when totaling tokens. Claude reports
  cache tokens separately from its input count. Codex includes cache reads in
  its input count. Unavailable counters and boundaries are absent or null.
- `launch_started` and `launch_completed` bound the controller's pane startup.
  Use `instance_id` to align these with native turn start, adoption, restart and
  renewal. `digest_composed` with `wake_suppressed: true` identifies a composition
  that produced no inbox message. A delivered digest carries its message ID.

AQ captures runtime metadata and numeric usage from the supervisor controller and
native transcripts. Coverage starts with the retained observations available to
the updated controller and can vary by harness.

## Comments and task input

A comment says whether it is input: something the task's next attempt can act
on, such as an answer, a decision or a corrected fact. `task.comment.add` takes
`input` (`aq comment add --input true`). Omitted, a person's comment is input
and a supervisor's is a status note, because most supervisor comments record a
sweep or a decision to leave a hold. Pass `"input": true` when a comment gives
the agent something new. Only input ends a stall quarantine, a never-granted
hold or a retry-budget hold, starts its budget again, or lets delivery return a
held result; a status note changes nothing. An edited comment keeps its flag.

## Investigating a delivery hold

Read `task.work` and `task.history` and match the held result. Resolve the
cause directly when possible. A delivery hold has no timer. Delivery announces
the result again, and its document decides again, when the pull request or its
checks change, when the task's text, dependencies, workspace grants, input comments
or answered questions change, or when an owner question is asked or answered.
A `returns_exhausted` hold is also announced once its count is under
`project.<id>.delivery.max_returns`. `task.retry` on a held result runs delivery again
without starting an agent.

When the held result's required checks failed on a head that does not
contain the current head of the protected target (main moved after the
checks ran, for example to fix a flaky smoke test), the rerun does not read
those old results again. Its check wait merges current main into the task
branch as a new commit (GitHub's branch update; no force-push, and the
retained commit is not rewritten) and waits for the required checks on that
new head. Green checks go on to the merge queue and settlement like any green
result. Failed checks hold the result again, and the hold names the new head
and the failed checks. If main does not merge in, nothing is resolved: the
wait answers `conflict`, delivery returns the task to its agent with
`update_from_main`, and a task comment names main's head, the retained commit
and the conflicting paths. The retained result and its branch are unchanged.
Checks that ran on a head that already contains main's head are read as
before. Details: [stale checks after a retry](retained-publication-recovery.md#a-retry-whose-recorded-checks-predate-main).

For longer repairs, link a real prerequisite with `task.dependency.add` in the
same project or `task.dependency.cross_project.add` for another project. Both
accept a task held by a stopped or finished attempt, including `result_ready`
and `replacement_facts_ready`. Leave `resume_held` false: the edge preserves
the existing attempt claim and delivery state, and the next admission waits
until the blocker is satisfied. Use `resume_held` only for an eligible limit
override you can authorize; it can reject a finished-result hold as
`task_not_held`. Delivery decides again when a held result's dependency clears.
Verify pickup after the prerequisite clears.

This includes a paused task whose stopped attempt keeps a blocked or failed
result that has no delivery decision yet: the edge is added, and the retained
result, its branch, its delivery state and the pause are unchanged.

## Pauses and holds that end by themselves

`task.pause` and `task.delivery.hold` accept `until`, which names the one
thing the pause or hold waits for:

```json
{"on": "deploy", "pull_request": 1103}
```

`on` is `merge`, `deploy` or `task`. Name exactly one of `task_id`,
`pull_request` and `commit` (`task` needs `task_id`, `merge` does not take
`commit`), and `project_id` when it belongs to another project. Once a minute
AQ checks each waiting pause and hold:

- `merge`: delivery has recorded the merge of that pull request, or of that
  task's pull request. For a pause, when delivery has recorded none, AQ reads
  the forge: a named pull request merged into the protected base ends the
  pause. When the paused task's own pull request merged at exactly its
  retained head, AQ first records that merge for the result (as
  `result.delivery.merged` would), and the task completes from it once the
  pause has ended.
- `deploy`: that merge commit, or the named commit, is the deployed server
  commit or one of its ancestors. This covers the server's own repository
  (`[host_control].repository`); a worker or central Git rollout is not seen.
- `task`: the task is completed, canceled, retired or deleted in Graph.

When it has happened AQ ends the pause (with a comment on the task) or
withdraws the hold, and the task continues. `task.resume` and
`task.delivery.withdraw` still end one earlier. `task.resume` reads the same
merge first: a task whose retained result is already merged is completed from
the merge and offered to no new attempt. A recorded merge of a retained result
always keeps that result from a replacement attempt, unless delivery itself
returned it, so its stopped attempt is never released to a duplicate offer.
`result.delivery.merged` is then not needed; when it is still sent for that
result, it is answered from the merge AQ recorded (`verdict: recorded`)
rather than refused. `attempt.settle_external` is not needed either: the
merge has already completed the task and released the attempt's claim. A
pause or hold without
`until` ends only on those commands, so name the end whenever there is one.
A fix is usable once it is deployed: wait for it with `on: "deploy"`, not
with a dependency on the task that writes it.

A pending question of a task that is completed, canceled, retired or deleted
is closed by the same check (`question_decisions.state = 'closed'`). It leaves
the owner's list, and a later answer is refused with `stale_revision`.

Every non-confirmed disposition from these two commands includes `reason`.
When a subject blocks the edit, `blocking_refs` names it, and `settle_command`
names the command that settles it, when one exists:

- `version_mismatch`: refresh the task version and review before submitting again.
- `task_held_by_attempt`: a running attempt prevents a cross-project edit.
  `blocking_refs` names the `execution_attempt`. `settle_command` is
  `attempt.cancel`, or wait for the attempt to stop.
- `blocker_not_visible`: the blocker project binding is unavailable.
  `blocking_refs` names the blocker `project` and `task`. A local blocker
  outside the project is refused before admission as `blocker_not_in_project`.
- `project_disabled`: the subject or blocker project's execution binding is
  disabled. `blocking_refs` names that `project`.
- `busy`: another dependency edit or offer held the task at that moment.
  Nothing changed. Submit again under a new operation ID.
- `graph_rejected`: Graph refused the edge (for example, a cycle or inaccessible blocker).
- `dependency_conflict`: other local state prevents the edit.
- `invalid_dependency`: the dependency is invalid.
- `operation_pending` or `effect_unknown`: look up the original operation ID;
  do not submit a second operation to resolve an uncertain effect.

An ineligible `resume_held` request carries its specific limit or safety hold
code, such as `task_not_held` or `stall_quarantined`.

## Asking the owner

Every owner decision a supervisor needs is an AQ question with choices
(owner decision 2026-12-09), answered in one place: `question.answer` (the
Decisions page, `question.list` and `/api/questions/decisions`), a Discord
button or reply, or AQ chat.

- `question.ask` (owner route `POST /api/projects/{id}/owner-questions`,
  reached through the owner bridge) asks for one project: the global
  supervisor for any project, a project supervisor for its own only (the
  bridge refuses another project's path with 403, and the handler refuses it
  again). Name the `project_id`, an optional `task_id` (and `task_title`), the
  exact `question` (at most 600 characters), 2 to 10 `choices`, the
  `recommended_choice` (one of them), a short `rationale` and an
  `operation_id`. A retry with the same operation ID replays. Fewer than two
  choices is refused with `400 question_choices_required`.
- `supervisor.owner_escalate` (global supervisor) with a `decision_id` that
  names no existing AQ decision records the same question from its own choices
  and recommendation, at that decision ID and revision. It is no longer a
  notification-only escalation. Text-only escalations recorded before this
  change are not converted; they lapse at their TTL.
- AQ stores the question in `question_decisions` (migration 256) with
  `asked_by` (`global_supervisor` or `project_supervisor`), the choices as
  options `c1`..`c10`, `recommended_option_id` and `recommendation_reason`,
  and escalates it at once: one `supervisor.owner_escalation` notification and
  one Discord prompt with the choices as buttons (below and
  [discord-owner-decisions.md](discord-owner-decisions.md#escalated-decisions)).
- The owner answers with a choice or, instead, in free text
  (`question.answer` with `answer`). The answer goes to the asking
  supervisor's inbox exactly once (the project's supervisor for a project
  supervisor's question, else the global supervisor), in the answer's
  transaction; the question's `delivery` reads `supervisor_inbox` with the
  message ID. The answer also closes the escalation's notification episode.

## Owner escalations to Discord

When a decision is the owner's, the global supervisor calls
`supervisor.owner_escalate` (owner route `POST /api/owner-escalations`). The
path names no project, so the owner bridge refuses a project supervisor; a
project supervisor asks with `question.ask` (above) or escalates to the global
supervisor with `supervisor.escalate`. The request names the project, an
optional task (and its title), a `decision_id` with its `revision`, the exact
decision, two to ten choices of the supervisor's own, the `recommended_choice`
(one of them) and an optional rationale. AQ records one notification episode
(`supervisor.owner_escalation`, migration 0221) per decision revision and sends
it to the owner's notification routes of that project, so it reaches Discord
through the same durable queue, rate-limit handling, retry budget and restart
recovery as every other notification. The Discord text names the project, the
task, the decision and revision, the numbered choices, the recommendation and
the AQ link, and says that delivery is not an approval.

- A retry with the same `decision_id` and `revision` replays the first answer
  and sends nothing new. Different content under the same revision is refused
  (`409 notification_conflict`); raise the revision instead. Escalations are
  never collapsed into the one-minute flood summary.
- Free text is scrubbed of credentials (`platform.diagnostics` scrubbing) and
  of Discord webhook tokens before it is stored. Mentions never ping
  (`allowed_mentions` is empty).
- The answer, and `supervisor.owner_escalation.show`
  (`GET /api/owner-escalations/{decision_id}/revisions/{revision}`), report
  `route` (`configured`, `destination_unavailable` or `missing`), `delivery`
  (`accepted`, `failed`, `unknown`, `pending` or `not_routed`), each delivery
  with its status and, once Discord accepted it, its `transport_message_id`
  (the Discord message a reply refers to), and `attention` when the owner may
  not have been reached. `approval` is always `none`: only the owner's answer
  in AQ decides.
- `resolved: true` with the same decision and revision closes the episode
  after the owner answered.
- When `decision_id` is an open F5 owner question or startup exception, AQ
  checks the project, task and revision against that decision, links the
  escalation to it and has the Discord bot prompt the owner with buttons that
  answer it directly. Any other `decision_id` first becomes a supervisor
  question (see "Asking the owner"), so it gets the same prompt. See
  [discord-owner-decisions.md](discord-owner-decisions.md#escalated-decisions).

Deployment: the webhook URL is a protected secret, never configuration. Put
it in an owner-only regular file (mode 0600, owned by the server UID 10001,
one link) in the vault directory and name it in the vault's `[notifications]`
section (see `vault.production.example/config.toml`). A missing file leaves
the destination unavailable and escalations report it. Then add a route per
project with `POST /api/notifications/routes` (owner recipient,
`endpoint_key` of the vault entry). Confirm the route with a controlled
escalation and check its `transport_message_id` against the Discord channel.

## Local fleet manager

`scripts/supervisor-service-manager.py PRIVATE_CONFIG` is a trusted operator
service with Docker access. It creates only scope-labelled
`aq-supervisor-*` containers from a digest-pinned host image. Each has a
read-only root filesystem, private writable workspace/home/tmp, private PID namespace, 0.5 CPU, 2 GiB memory, 512 processes, a distinct durable
state volume, and no Docker socket. Routine reconciliation retains existing
containers. The explicit upgrade command replaces a controller after a confirmed
stop. An uncertain stop requires operator inspection. Stopping the manager leaves controllers alive; dashboard
Stop requests a confirmed native stop.

The mode-0600 manager JSON supplies `image` (Docker sha256 image ID), `prefix`,
`network`, `postgres_container`, and `service`. The latter is ServiceConfig
without `conversation_id`: private PostgreSQL URL, `authority_id`, `root`,
`workspace`, `homes`, `helper`, `tmux`, `tmux_version` and machine
`server_origin`. For Codex, add only `native` and `native_digest` inside
`service`. Each controller leases its login from the server's versioned login
store (`/v1/supervisor/login`) and writes refreshes back with compare-and-swap.
The fleet manager has no Codex login file or shared login volume. Existing
controllers that mount `/login` require an explicit upgrade. For Claude, use
`claude` and `claude_subscription_dir` as described below.
The manager supplies the scope and copies protected configuration through stdin
before startup.
Native processes use UID 10001. Lifecycle, admission and database material
remain root-only.

The controller checks the configured image and executable digests. Install the complete pinned Codex package: codex, adjacent codex-code-mode-host, codex-path/rg and codex-resources/bwrap. Verify all four against the matching aq-worker native-runtime pins. The CLI alone can answer text but cannot execute tools. This local
subscription adapter does not claim a new native mapper/resource qualification
or hostile-network containment. The development stack network is trusted.

### Install Claude in the fleet

Build the supervisor host with the same command registry features as the server.
For a mixed fleet, install the qualified Codex closure in the base image at
the paths already used by the fleet. Use the SHA-256 of the trusted Claude Code 2.1.318 Linux native
executable for the deployment architecture. Create a build context containing
only that executable, named `claude`. Supply the digest-pinned supervisor base
image and the Claude executable digest to the overlay.

```sh
docker build --file Dockerfile.supervisor-fleet \
  --build-arg SUPERVISOR_BASE_IMAGE="$SUPERVISOR_BASE_IMAGE" \
  --build-arg CLAUDE_NATIVE_SHA256="$CLAUDE_NATIVE_SHA256" \
  --tag "$FLEET_IMAGE_TAG" "$CLAUDE_BUILD_CONTEXT"
docker image inspect --format '{{.Id}}' "$FLEET_IMAGE_TAG"
```

Set the manager's `image` to that Docker image ID. The manager writes the image
ID into the controller config for new containers. Set `claude_subscription_dir`
in the manager JSON to the canonical absolute path of a root-owned mode-0700
directory on the Docker host, inaccessible to untrusted host users. Put the
owner's single-line `claude setup-token` value in a root-owned mode-0600 file
named `token` under that directory. Run the manager with access to this file.
Set these fields within the manager's `service` object.

```json
{
  "claude": {
    "native": "/opt/claude/claude",
    "native_digest": "<verified lowercase SHA-256 of claude>",
    "secret_file": "/claude-login/token"
  }
}
```

The fleet manager mounts the directory read-only. The controller reads the
token for Claude sessions and delivers it through the child environment. For
rotation, atomically replace `token` inside the same directory, retaining
ownership and mode. The controller resumes Claude with the new token at the
next idle point. Codex uses the versioned login lease described above.
A Codex-only installation can omit both Claude fields. A Claude-only installation
omits `native` and `native_digest` from `service`.

To verify the CLI and tool broker before rollout, run the pinned native binary
against the loopback qualification fixture. This uses synthetic credentials and
checks discovery, a task creation receipt and the final reply.

```sh
python3 scripts/claude-supervisor-cli-smoke.py "$CLAUDE_BINARY" --host-binary "$SUPERVISOR_BINARY"
```

### Upgrade an existing conversation

Keep the scope disabled during the upgrade. In the dashboard, stop the
supervisor and wait for its confirmed Stopped report. If the report says
Uncertain, resolve the retained session before upgrading. Update the mode-0600
manager config and restart its reconciliation service with the new config.
Run the upgrade for the conversation's UUID on the fleet host.

```sh
scripts/supervisor-service-manager.py "$PRIVATE_CONFIG" upgrade "$CONVERSATION_UUID"
```

The upgrade waits for a clean controller exit and parks the old container under
a name ending in `-upgrade-backup`. It reuses the named state and workspace
volumes. The replacement starts with the scope
disabled and must publish its own Stopped report before the manager removes the
parked container. Once the command succeeds, select the saved profile and
start the scope. Repeat for the other conversations individually.

If the upgrade is interrupted, leave the scope disabled and rerun the command
with the same config. A failed replacement that already exited requires operator
inspection. Check the scope label and the replacement's error in the retained
state directory, then remove only the exited replacement container with plain
`docker rm` and retry. Preserve the parked container and the named volumes
throughout recovery.

### Claude repository access

With `delivery_playbook` enabled, Claude can
use `repo_sync` to fetch the latest trees of `main` and AQ task branches for an
authorized project. Run it again to refresh the trees. In the same turn,
`repo_read` lists a directory or reads one tracked UTF-8 file. Use an empty path
to list the root, and choose `main` (the default) or `aq/<task-id>` as the ref.

Each `repo_sync` first syncs the project's `refs/heads/main` from its remote
into aq-git (`repo.retain_ref`, recorded like the main sync loop's), so a sync
after AQ publishes to `main` reads the published tree without an owner
`repo.sync`. Concurrent syncs of one repository share that refresh, and pack
requests and `repo_read` reach no remote. If the sync cannot complete (aq-git or
the remote is unavailable, or aq-git's operation socket is not configured),
`repo_sync` fails with a `remote:` message that says so, instead of serving a
`main` that may be stale.

A Git subprocess has up to 60 seconds. The broker limits file reads and raw
directory listings to 128 KiB, individual Git pack files to 128 MiB, and a
session's repository storage to 256 MiB. Each broker can sync up to 32 projects.
The host removes these shallow repositories from the session's private home once
the session is confirmed stopped.

Tools expose current scoped reads, task creation, task editing, priority and
dependencies. Project supervisors can only discover, read and mutate their own
project; the global supervisor has access to every AQ command. Tools check
the current owner identity, enabled control, session credential and scope.
The owner bridge admits a project supervisor's request only when it names that
project (a `/projects/{id}/` path segment, `payload.project_id` or a project
subject), or a resource the bridge maps to it. For example, a project
supervisor can use `attempt.cancel` or `attempt.abandon` on an attempt its
project launched.

For `task.route.history` (`GET /api/tasks/{id}/routes`), the bridge checks
the task's recorded launches. A project supervisor can read the history if
there is at least one launch and all recorded launches belong to its project.
Retained and stopped attempts count. With no recorded launch, the bridge
returns 403 and explains that route history requires a task the project
launched. A launch from another project also causes a 403. To inspect the
current route, including `prefer_harnesses` and `prefer_providers`, read the
`routing` object in `task.work`. The owner and global supervisor can read
route history across projects.

Discover schemas with
`aq-supervisor-host tool commands [NAME]`; invoke NAME with one CommandRequest
JSON on stdin. Files attached to an owner message are read with
`aq-supervisor-host tool attachment-text ID` (the attachment ID returned by
the mailbox read). It returns the extracted text, or `text: null` with an
explicit state and message. Only files of messages received by that
supervisor can be read (see `protocol/human-supervisor-conversation/v1`). Exact mutation
identities and receipts are retained across uncertain responses. A
`supervisor.post` or `message.send` without a definite answer reports
`outcome_unknown` with the exact request to resubmit; see
[Reconciling an uncertain supervisor send](supervisor-send-reconciliation.md).

### Checking a worker attempt before recovering a stall

A project supervisor cannot read `session.events`, `session.usage` or
`session.operations` (they name only an attempt or session, so the bridge
refuses them with `manual_session_refused`). It reads `attempt.activity`
(`GET /api/projects/{project}/attempt-activity`) instead. The read names the
project, and the server selects attempts by their launch's project (the same
ownership `attempt.cancel` uses). Another project's attempt, a manual session
or an unknown ID given as `attempt_id` answers 404. Another project's path is
refused with 403. Without a filter the read lists the attempts that hold a
task now. `task_id` lists that task's attempts, stopped ones included, and
`attempt_id` reads one. `limit` is 1 to 50 (default 20).

Each attempt carries:

- `assessment`: `working`, `declared_wait`, `telemetry_degraded`, `quiet`,
  `running_unobserved`, `telemetry_missing` or `ended`. It is computed from
  the observation ledger with the stall ladder's windows (`windows` in the
  reply), from declared waits and, for missing telemetry only, from the
  terminal peer's contact. `running_unobserved` means no provider telemetry
  (none yet, or none within the grace window) while the terminal peer made
  contact within the grace window: the worker still relays the attempt, so
  this is a monitoring gap, not a stall. Do not cancel on it; check the
  attempt's terminal or wait for its result. `telemetry_missing` means the
  peer has not made contact within the grace window either.
- `activity`: the ledger `state` and `reason`, `telemetry` (`fresh`,
  `expired` or `missing`), `observation_source` (a source is enrolled),
  `observation_refusal` (the `reason` and `refused_at_ms` of a durable ingest
  refusal of the newest source generation, such as `parser`, else null), last
  progress and observation times with their ages, the terminal's last output
  time (`output_recent` when inside the evidence window) and the terminal
  peer's last contact with `peer_live`. Peer contact shows a connected worker.
  It never counts as progress, and terminal output never changes the
  assessment.
- `declared_waits`: open agent waits and pending owner questions, with their
  due times. Neither the wait's predicate nor the question text is read.
- `recovery`: stall ladder rung, nudge count and last nudge, the stop request,
  the stopped receipt time and an abandonment.
- `replacement`: for an attempt that no longer holds its task, the attempt
  that holds it or started after it, with its `started_at_ms`.
- `session_id`, `assignment_generation` and `mailbox`, which `session.nudge`
  needs. For a worker diagnosis, use the attempt's
  `worker.node_id`, `worker.machine_key`, assigned `worker.slot` and
  original launch `worker.boot_id`. A missing slot assignment is null.
  The worker's last contact is reported separately.

No terminal bytes, message bodies or credentials are read. A supervisor reads
this before `session.nudge` or `attempt.cancel`. After a stop it checks the
stopped receipt, the retained source of the work (`task.work`, `result.show`)
and the replacement's actual start. The project supervisor's role text says
so. The PostgreSQL regression runs in the `it_access` test binary:

```sh
cargo nextest run -p aq-server --test it_access -E 'test(/^observation_activity::/)'
```

### Recovering a confirmed source import

Use `source.transfer.show` with `project_id` and `transfer_id` to inspect
one transfer's Server receipt, original import operation and current task hold.
When a transfer is `import_pending` with `dispatch_intent: true` and a null
receipt, invoke `source.transfer.reconcile` with the same parameters. The
Server checks the recorded operation and active retention on the bound
central AQ Git repository. A repeat after recovery returns the stored receipt.
If Git cannot confirm the operation or the binding or authority has changed,
record the refusal with the transfer and operation IDs for the owner.

For Marketplace task `fa7a457d-f877-4a96-85cb-acb6ac6cd03c`, use transfer
`0ee9ba42-d174-4fbb-831e-ca04254858ad`. Record the deployed supervisor's
before-and-after observations with original operation
`e83bc9c7-8e87-40fa-9d55-e1ee34df4de0`, artifact
`37f034b7-54f0-4754-8a8c-a32d9e7a13ca` and source
`b0e34647bf98f212372b14877e0346decc42256f`. Use `result.show` to record the
exact stopped result revision and its disposition separately. The owner or
global supervisor can look up an abandonment receipt using
`attempt.disposition.show` with the attempt ID from the transfer. Successful
execution requires its own evidence.

### Recovering a project held by pending source exports

When worker polls skip a project with `project_history_capacity_hold`, use
`source.exports.show` with `project_id`. It lists the project's holds (kind,
scope, used and limit; `project.admission.capacity` reports admission
artifacts only), its source-export usage and staging, the orphan age, and up
to 64 pending exports, oldest first. Each export shows its age, reserved and
metadata bytes, base commit, binding generation, whether a launch links it,
whether a live owner holds it, its central Git journal status
(`operation.show`) and an `action`.

When offer assembly ends without a launch link, AQ releases the export under
the assembly's owner lock and returns its staging reservation. Housekeeping
also releases pending and verified exports without a link or live owner once
the configured orphan age elapses. The `settled_operations` field lists up to
64 recent release receipts, including the release time, actor and zero charge.

For an export whose action is `reconcile`, invoke `source.export.reconcile`
with `project_id` and `operation_id`. The Server takes the operation's owner
lock without waiting and replays the original `artifact.export` under the same
operation ID. Git returns the journaled export, completes the recorded intent,
or performs the export once. The Server then records the export through
normal verified finalization. A verified export charges its small verified
record instead of a full pending reservation, so one recovery can clear the
hold. The command never releases a reservation, allocates another operation,
or changes a quota or the orphan age. These exports are left pending and are
reported:

- `preserved_live_owner`: a live owner holds it.
- `preserved_linked`: a launch links it.
- `preserved`: Git reports it indeterminate, failed, foreign or under a
  changed binding, or Git cannot be reached.
- `preserved_export_pending`: the replay did not finish.

A task can report `source_observation` with reason `export_unavailable`
before the project reaches a quota limit. Inspect the same project read in
that case. If reconciliation times out or returns 503, re-read the operation
before acting again. Central Git can finish the export after the HTTP request
ends. Reuse the existing operation ID if its action is still `reconcile`.
After verification, check the task's readiness and look for a worker start or
another admission constraint.

A Git journal that is missing is reported as `not_journaled`. That alone is
never a reason to release the export. While a live owner exports a source, the
Server does not reserve another export of the same project, repository,
binding generation and commit. It also makes no fresh reservation while every
bulk Git slot is busy.

## Cutover and rollback

Deploy the server and supervisor images from the same source and feature set:
the supervisor binary embeds the command registry. Persistent sessions are the
default in both release images.

1. Review the owner's completed qualification record and actions log.
2. Disable every supervisor with `supervisor.control enabled=false` and wait for
   `stopped` with proof.
3. Take and verify a database backup before migration 0208 runs.
4. Deploy the matching server and supervisor image pair together. Migration
   0208 preserves mailbox conversations and converts retained replies (including
   attachments and cursor order) to posts, then drops bounded-turn state.
5. Upgrade fleet containers and re-enable supervisors. Each starts a fresh
   session pointing at its inbox, including mail received while stopped.

Rollback requires the previous image pair and a database restored from the
pre-cutover backup. Mail received after the backup is lost on rollback; record
that loss window in the cutover record. There is no compatibility path.

Deployment, qualification, backups, and production cutover are operator actions;
this source change does not perform them.

## Enable GitHub CLI access

The supervisor image includes a `gh` proxy on PATH. Access defaults to off.
The owner installs a named credential profile, then selects that name in the
`supervisor-limits` Settings group. No credential is supplied by AQ itself.

On the fleet host, provision a canonical root-owned mode-0700 directory with
one root-owned mode-0600 file per profile (single-line token, at most 4096
bytes). Keep it outside workspaces and native homes. Add the directory to the
private manager configuration as `github_profiles_dir`, and the profile paths
to its `service` object, for example:

```json
{
  "github_profiles_dir": "/secure/supervisor-github",
  "service": {
    "github_profiles": {
      "owner-github": "/github-profiles/owner-github"
    }
  }
}
```

These fields supplement the existing manager/service configuration. The manager
mounts that directory read-only at `/github-profiles`; it copies only profile
names and paths, never token bytes. Upgrade existing containers using the
procedure above to install the new image and mount. For a directly managed
container, mount the protected files yourself and configure `github_profiles`
in ServiceConfig.

Read `GET /api/settings/supervisor-limits` as the owner. Save through the same
owner Settings endpoint with `PUT`, using the returned revision and a fresh
operation UUID:

```json
{
  "limits": {"github_profile": "owner-github", "github_projects_enabled": false},
  "expected_revision": "<revision returned by GET>",
  "operation_id": "<fresh UUID>"
}
```

Only the global supervisor receives access by default. The independent
`github_projects_enabled` switch opts project supervisors into the selected
profile too; leave it false unless intended. Set `github_profile` to null to
disable access. Settings and scope are checked on every invocation, so changing
them affects the next command; it does not interrupt a running command. Rotate
a token by atomically replacing its file with the same ownership and mode.

Ensure the fleet network (or its configured `egress_network`) can reach
GitHub over HTTPS. Ask the global supervisor to run `gh auth status` and
`gh repo view OWNER/REPOSITORY`. Always name the repository explicitly: the
proxy runs outside the workspace, under a separate UID. It supports `api`,
`repo`, `pr`, `issue`, `run`, `workflow`, `release`, `search`, `status`,
`ruleset`, and `auth status`. Credential management, aliases and extensions are
unavailable. The actual binary and credentials are inaccessible to the native
agent. Only the GitHub subprocess receives `GH_TOKEN`, in memory; output is
captured and redacted before it reaches the agent or terminal. A private
temporary configuration directory is removed after each invocation, and no
GitHub login is written into the workspace.

The supervisor action log records `command: gh`, redacted `target.argv` and
`target.exit_code`, including denied invocations. An interrupted invocation
retains its audit intent with a null exit code. Execution is refused if the
initial audit write fails. Output is limited to 4 MiB per stream. Use normal
GitHub token permissions appropriate to the operations the owner authorizes;
this mechanism neither grants permissions nor creates a credential.

### Why the proxy token can be read-only

On 2026-12-09 the `aq-github` profile (app `agent-queue-train[bot]`) could
not close pull request #615 on `aq-platform/aq-server`. `PATCH pulls/615` and
`POST issues/615/labels` answered 403 `Resource not accessible by integration`,
with `X-Accepted-Github-Permissions: pull_requests=write` and `issues=write`.
`GET /repos/aq-platform/aq-server` reported every `permissions` flag false.
GraphQL `dequeuePullRequest` returned `FORBIDDEN`. The owner confirmed that
the GitHub App installation has Pull requests read and write.

GitHub rejected the effective access of the credential selected by `aq-github`.
The proxy reads the file mapped by `github_profiles["aq-github"]` on the fleet
host and passes the credential to `gh` as `GH_TOKEN`. This path has no token
minting or permission filtering. The response header identifies the permissions
accepted by each endpoint. The installation ID, repository selection and
effective permissions from the profile's provisioning record would distinguish a
restricted token mint from a profile mapped to a different credential. That
metadata is unavailable in AQ, and the token stays private on the fleet host.

The AQ commands below use delivery's independently minted App installation
token. Delivery's mint request limits the token to the target repository and
inherits the installation's permissions.

### Close or dequeue a pull request

`pull_request.close` and `pull_request.dequeue` are AQ commands, not `gh`
operations. The owner and the global supervisor can run them. A project
supervisor is refused: the route names no project, so the owner bridge
refuses it, and the handler refuses it again. An agent is refused because the
grant `pull_request.admin` is owner-only. Both commands take `project_id`,
the pull request `number` in that project's onboarded repository, a
non-empty `reason` and an `operation_id`:

Send this body to `POST /api/v1/commands/pull_request.close`.

```json
{"operation_id": "<fresh UUID>",
 "reason": "duplicate PR of cancelled task 6bb00370 (owner decision 6bb00370-0e5c)",
 "params": {"project_id": "<project UUID>", "number": 615}}
```

AQ makes the forge call with its own GitHub App installation token, the one
delivery uses. The token stays in the server, so the supervisor never sees
it, and the `gh` proxy profile is not used. `pull_request.close` sends
`PATCH pulls/N` with `state=closed`. GitHub also takes a closed pull request
out of the merge queue. `pull_request.dequeue` sends `dequeuePullRequest`
when the pull request has a queue entry and answers `not_queued` when it has
none. The pull request stays open; use `pull_request.close` to keep it from
being queued again.

The answer's `settlement.tasks` lists the tasks whose delivery used the pull
request. A close updates the pull request state for those tasks to `closed`.
The running check and merge waits listed in `settlement.operations` become due
immediately. On its next pass the delivery driver uses the recorded
intervention to end those waits. The check wait completes as `closed`. The
merge wait completes as `no_pull_request` for a close or `not_mergeable` with
`merge_queue_manual_removal` for a dequeue. The playbook holds the result and
`publication_in_flight` clears. Check with `result.publication.show`.

Each call to GitHub writes a `command_audit` row (`command: pull_request.close` or
`pull_request.dequeue`, the supervisor action log for the global supervisor).
The row holds the reason, the repository and number, the forge's answer and
the settlement under `target`. The command layer also writes its own row for
the call, with the same command and an empty `target`. Select the
intervention's row with `target ? 'action'`. A forge refusal is recorded too, as `deny` with
`forge_refused`, `forge_unavailable` or `pull_request_not_found`. A
successful call also keeps a receipt in `pull_request_interventions`. The
backing tasks show it in `task.work` under `pull_request_interventions`, their
delivery history. The same `operation_id` replays the first answer, and
reusing it with a different request is refused. A refused call keeps no
receipt, so retry it with the same ID.

### Enqueue an existing pull request head

`pull_request.enqueue` uses the same owner/global supervisor scope and audited
intervention path as dequeue. Send `project_id`, `number`, and the full lowercase
`expected_head_sha` in `params`, plus `operation_id` and `reason`, to
`POST /api/v1/commands/pull_request.enqueue`. This explicitly requeues an existing
published head after a dequeue and a retry that produced no changes; it does
not push a commit or replace the original result's publication.

The GitHub App installation needs repository Contents write permission for
`enqueuePullRequest`, and Pull requests read access for the lookup. It must be
installed on the project's repository. Permission refusals from either the
lookup or mutation return `app_permission_missing` and are audited with that
reason. Drafts return `pull_request_draft` before mutation. Closed or merged
pull requests, changed heads, and branches without a merge queue are refused.
The mutation also pins `expectedHeadOid`, guarding a head change after lookup.
Automatic delivery continues using its own GraphQL enqueue path; it does not
invoke this operator command. Successful receipts are retained in the existing
command audit, and the same operation ID replays the answer.

### Tell an AQ merge-gate withdrawal from a dequeue

GitHub reports every removal from the merge queue that is not a merge, a
conflict or a failed check as `manual`, with the GitHub App as the actor.
AQ's own merge gate makes such removals too. A merge gate can hold a result
after AQ enqueued its pull request: a prerequisite task is not delivered
(`task_dependencies_unmet`), or Graph refused the task's completion
(`graph_version_conflict`, `graph_completion_receipt_conflict`). Delivery then
takes the entry back out, so the queue cannot land a held result. The GitHub
timeline looks the same for all of these removals. Use AQ's records to tell
them apart:

| Who removed it | Durable record | Where it shows |
| --- | --- | --- |
| AQ's merge gate | `delivery_queue_withdrawals` row and a task comment from `system` (`AQ delivery withdrew pull request #N ...`) | `task.work` readiness reason `aq_merge_gate_withdrawal`, and `result.publication.show` `delivery_holds` |
| Owner or global supervisor (`pull_request.dequeue`) | `command_audit` row for `pull_request.dequeue` and a `pull_request_interventions` receipt | `task.work` delivery history (`pull_request_interventions`); the merge ends `not_mergeable` with `merge_queue_manual_removal`, and a later merge of the same head holds as `supervisor_dequeued` |
| Anyone else, for example a click in GitHub's UI | none in AQ | the merge ends `not_mergeable` with `merge_queue_manual_removal` and `provenance unknown` in its detail |

A merge-gate withdrawal record names the task, the result (`result_id`,
`result_revision`), the task version, the attempt, the merge operation, the
pull request, the head, the hold (`hold_code`) and `withdrawn_at_ms`. The
readiness reason has `blocker_owner: aq_delivery` and a `required_action`:

- A transient hold (`transient: true`, `wake_condition:
  merge_gate_hold_clears`; today only `task_dependencies_unmet`) keeps the
  merge operation running. When the hold clears and the pull request head
  has not changed, the same operation puts the same head back in the merge
  queue once. The record is then resolved as `re_enqueued` and leaves
  readiness. Nothing needs to be done. If the head changed in the meantime,
  the merge ends as `head_changed`, as it does for any other moved head.
- Any other hold (`wake_condition: owner_action`) does not clear on its own.
  The merge ends `not_mergeable` and the result stays held. Resolve the
  named hold, then confirm a `task.retry` with enqueue, or use
  `pull_request.enqueue` on the recorded head. A transient hold whose merge
  operation ended before the hold cleared shows the same way.

A withdrawal leaves readiness when it is resolved, when its result merges,
when a later merge operation of the task starts, or when an owner or
supervisor closes, dequeues or enqueues the pull request after the
withdrawal. Supervisor dequeues (`supervisor_dequeued`) do not create a
withdrawal record. They keep their head fenced until a confirmed
`task.retry` requests enqueue.

### Reconcile obsolete merge queue runs

When a queue rebuild leaves old runs waiting for runners, run
`gh queue-cleanup OWNER/REPO` from the native supervisor. The selected GitHub
profile needs repository Contents read and Actions write access. AQ checks
GitHub's current advertised branches, including the default branch and queue
refs, and reads the active workflow runs. It cancels only a `merge_group` run
for the default branch's queue when the synthetic branch is absent and its SHA
is neither advertised nor an ancestor of the default branch, main, or a live
queue ref. AQ repeats the ref inventory and reads the exact run immediately
before sending each cancellation.

An HTTP 202 records GitHub's acceptance. The command reads the run attempt once
and returns, including its audit ID and any terminal conclusion. Continue
project work while a run is pending and run the same command at the next queue
check to record its terminal conclusion. If an accepted normal cancellation
still has work queued or running after five minutes, use
`gh queue-cleanup OWNER/REPO --force` to repeat the safety checks before one
force-cancellation request. Incomplete, stale, or unavailable inventories
stop the sweep.

The supervisor action log retains the pre-cancellation evidence, GitHub
receipt, errors, and terminal status under the run's audit ID. A missing
receipt after recorded intent means the request is uncertain. Later sweeps
read its status without replaying that request. Runs and their logs remain
available under the retained GitHub run URL.

## Manager recovery and release preflight

A fresh controller heartbeat is not proof that the controller can read settings
or process restart/inbox work. The host reports `last_controller_step_at_ms` only
after a whole successful pass, plus `controller_error_since_ms` and consecutive
`controller_errors`. The independent fleet manager also samples sustained
`last_error` and timestamps delivery cursor progress, so an older controller without
these reports can be rescued. It never asks the failing supervisor to recover
itself and never edits enable controls, selected profiles, owner settings,
mail, notes, or worker attempts.
Native inbox activity cannot hide a controller that persistently fails its
settings/control pass, just as a fresh heartbeat cannot hide that failure.

Install `supervisor_recovery.py` alongside `supervisor-service-manager.py`.
Enable recovery in the existing private manager configuration with a `recovery`
object containing:

- `state_file`: an absolute journal path in a private persistent manager directory
  owned by the manager user. Retain this file and the existing configuration lock
  across manager restarts. Run only one manager for that configuration.
- `server_container`: the deployed server container name.
- `runtime`: the previously approved immutable pair: `server_image` and
  `supervisor_image` (local `sha256:` image IDs), `revision` (the full source
  commit), `features` (the exact shared `CARGO_FEATURES` build argument, empty
  for defaults), and `harnesses` (a map of configured harness names `codex` and/or
  `claude` to their approved executable SHA-256 digests).
- Optional `failure_ms`, `stop_ms`, `verify_ms`: sustained failure, clean stop,
  and canary evidence windows; defaults are 120000, 120000 and 180000 ms.

Approval is an operator input in the private configuration. Recovery cannot
create an approval or approve a product gate. Build both image closures from
that commit and feature set. Pass `AQ_SOURCE_REVISION` and `CARGO_FEATURES` to
both Dockerfiles; the final fleet image inherits the supervisor labels. The
manager rejects an unlabelled legacy image, skewed server, different native
closure, missing image, or absent approved runtime before stopping any scope.
It hashes the native executables inside the immutable supervisor image with no
network. It checks the deployed server identity on every reconciliation and
revalidates image/native closures after manager restart or approval changes.

Run the release preflight before enabling rollout:

```sh
python3 scripts/supervisor-service-manager.py /secure/fleet.json preflight
```

This command exits nonzero with an explicit blocked reason when the pair is
unverified. Passing establishes runtime compatibility inputs; autonomous fleet
promotion additionally requires a canary's **observed native delivery**. The
manager chooses one previously enabled, failed scope with pending mail. A
successful full controller pass, a read receipt for mail still pending after
the old controller's clean stop, and an allowed native inbox/body/ack command
after replacement are all required. Both receipt and command must follow the
replacement request. Heartbeats, starts and cursor
projection alone cannot open the gate. If no suitable queued mail exists, the
journal reports why the canary is blocked. New scope provisioning also waits for
this evidence; without recovery configuration it reports `No verified runtime`
and creates no container. No owner message is fabricated to make it pass.
A delivery journal may have advanced a cursor before an uncertain paste; a
real queued-to-read transition qualifies that mail without replaying the paste.

The manager journals a stable recovery operation ID and stable action IDs
before effects. It removes automatic restart from the original container and
sends **SIGTERM only**, allowing the existing controller shutdown path to revoke
credentials and prove native termination even when its settings reader fails.
It requires both a fresh stopped report and container exit code zero, then
renames the original to `<scope-container>-recovery-backup`. The replacement
uses the same scope state, workspace and native-home volumes and the configured
read-only credential-profile mounts. An interrupted rename/create is resumed by
inspecting those retained containers. No scope is enabled by recovery; a manual
disable pauses an in-flight operation, and a profile/control revision change
raises an incident before further actuation.

A stop or verification deadline raises an actionable incident and holds fleet
promotion. Verification failure requests a clean SIGTERM stop of the candidate
and retains it for inspection, without forcing termination.
Candidates start with Docker restart disabled; the normal restart
policy is restored only after verification, so a bad replacement cannot escape
the manager's retry budget through Docker restarts.
Transient action errors have at most three durable attempts, with
backoff. An incident is latched across manager restarts. Inspect `reason`,
`events`, `deployment` (the exact approved pair and native digests),
`original` (image, container, mounts and original restart policy), and
retained Docker logs. Keep the journal and clean backup as rollback evidence;
recovery never deletes the backup or automatically restarts a known bad image.
Another recovery of the same scope pauses while a prior operation's backup
remains; an operator must review and retire that backup first.
Resolve the cause and review the retained scope before an operator retires or
archives an incident journal. Do not delete an in-flight journal to reset its
retry budget. No path uses Docker's timed stop, SIGKILL, owner settings changes,
or gate approval to make qualification pass.

Focused fault injection (simulated Docker/SQL, not a live native qualification):

```sh
python3 scripts/test-supervisor-service-manager.py
python3 scripts/test-supervisor-recovery.py
```

The existing real broker/tmux/PostgreSQL delivery regression is
`controller::deliver::dashboard_mail_is_read_and_answered_by_the_same_live_cli`
in `aq-supervisor-host`'s `supervisor_session` test binary. The new
`controller::deliver::settings_outage_blocks_restart_but_clean_stop_and_replacement_deliver_queued_mail`
regression faults the settings read without editing settings values, checks that
restart cannot run, then proves clean shutdown and a replacement's real broker
inbox read using the retained state/workspace and unchanged profile/notes. These
tests use the fixture CLI with real broker calls, not provider subscriptions.
A deployed recovery
qualification must retain the manager journal with the canary's actual receipt,
command audit and cursor evidence, followed by fleet promotion evidence. A unit
test's simulated snapshots do not substitute for that record.

## Stall follow-through across projects

`aq_stall_ladder::followthrough` is the deterministic engine that supervisors'
stall follow-through runs on (task 8d3cdc30). It was written after aq-worker
tasks waited on server fixes 75438711 and a55be1ae: both upstream attempts had
stopped with `result_ready` while their task rows still said active. The
digest did not show it, because a stopped attempt with a result and no
delivery decision is neither an active attempt nor a `supervisor_hold_waits`
row.

- **Detection.** Each attempt, publication, CI or deployment transition still
  in flight carries the deadline by which it should move on. `step` is
  level-triggered over one observation (transitions, Graph `blocks` edges,
  downstream task states, enabled supervisors, grants), so a missed event or a
  restart delays a finding by at most one reconciliation. `next_wake_ms`
  returns the earlier of the next check and the next deadline.
- **Grouping.** An overdue transition whose task waits on another overdue
  transition's task joins that finding as a symptom. Each waiting task belongs
  to one finding, the earliest-due cause upstream of it. A finding records its
  owner (the cause project's supervisor, else the global supervisor), its
  evidence, next action and next check. Supervisors of other projects whose
  tasks wait on it, and the global supervisor, are told once.
- **Recovery.** Paths per stage are in `followthrough::catalog`. A path whose
  mechanism is the stalled one, or already failed for the finding, is skipped:
  a stalled push can be reconciled by observing its recorded dispatch. A
  retained publication held after repeated observation failures can take one
  exact-lease redispatch under the global supervisor's approval. Indeterminate
  automatic delivery can use `result.delivery.ancestry` with existing passing
  CI evidence for the exact synced main commit. A definitively unpublished
  result can use `task.retry` with `fresh=true`. An exact terminal rejection
  of a Git-granted publication can use ordinary `task.retry`. AQ holds automatic
  replacement while an owner question on the task or on one of its pinned
  checkpoint results is unanswered. Both forms of `task.retry` refuse with
  `owner_question_pending` during that hold. The `task.work` reason names the
  decision to answer. When a Git-granted result was merged outside AQ,
  the supervisor can attest the exact synced main and its passing CI. AQ
  verifies the retained head and settles through the delivery playbook once.
  A running or queued publication returns `publication_in_flight`. Once the
  exact result head is published, a queued publication request no dispatch
  consumed and a duplicate publication of the same head no longer hold this
  fence: AQ resolves each once and records it in
  `retained_publication_stale_markers`. Nothing is pushed or launched again.
  `playbook.driver.recover` lists a published result that is still held as an
  `unresolved` entry of kind `delivery_publication_fence`, naming the task, the
  result and the blocking marker. A project supervisor can run
  `playbook.driver.recover`, `playbook.status` and `playbook.inspection.runs`
  for its own project. Recovery covers only that project's results. The engine's
  global recovery and held events stay with the owner and the global supervisor.
  See the [external delivery procedure](retained-local-integration.md#record-external-delivery-of-a-git-granted-result). A project
  supervisor acts only in its own project. The global supervisor can act when
  the project supervisor lacks the grant. Each path runs at
  most `attempts_per_path` times with backoff from `backoff_base_ms` doubling
  up to `backoff_max_ms`. Action IDs derive from the finding, command and
  ordinal and are the operation IDs, so a retry after a restart is
  deduplicated by the server.
- **Escalation.** The owner is asked only when no actor in scope holds a
  required grant (`Missing::Permission`) or every applicable path failed
  (`Missing::Decision`), once per missing item. A later grant resumes recovery
  by itself.
- **Durability.** The server saves the findings, next checks and effect outbox
  in PostgreSQL before dispatch. Command replays reuse the frozen request and
  operation ID. Inbox messages commit with their outbox receipt. PostgreSQL
  changes to results, delivery, and worker starts wake the supervisor sweep.
  The periodic sweep also reads Graph changes and covers missed wakeups.
- **Follow-through.** When the cause clears, the finding verifies that every
  waiting task is currently ready and unplaced. Completed, canceled, and
  running or granted tasks leave the waiter list on each sweep. Late tasks
  are reported to their own project's supervisor. Once the cause is settled
  and no ready, unplaced waiter remains, the finding resolves. Remembered
  waiter identities are still checked; only renewed readiness can reopen
  pickup verification.

The incident replay is
`followthrough::tests::incident_replay_detects_recovers_and_verifies_pickup_without_prompting`
(`cargo test -p aq-stall-ladder followthrough`). The server integration regression
runs with PostgreSQL in the existing `it_profiled` test binary. It uses the Graph
adapter over HTTP, the real redispatch and settlement entry points, and three
server-recorded worker starts.

```sh
cargo test -p aq-server --locked --test it_profiled stalled_repair_survives_restart_and_closes_after_three_worker_starts
```

To get a finding, a recovery receipt and a downstream Started receipt from a
deployed server without touching real work, run the
[stall-and-recovery drill](stall-recovery-drill.md) on a disposable project.

## Answer implementation questions

Answer routine implementation questions within the approved project scope using question.answer and the current decision revision. Check the acceptance criteria and runtime contract, then record the choice and rationale. If the asking worker stopped, verify custody of its partial work, supply the exact retained patch to the successor when its checkout starts from main, use task.retry when eligible, and verify a fresh Started receipt. Escalate changes to owner requirements, permissions or human signoffs.

## Relay technical evidence

Use a technical handoff when a task needs to send evidence to its Graph
parent or receive a versioned fixture from a partner task. The source
task publishes its evidence with the existing `task.comment.add` grant.
Start the comment body with `AQ technical evidence v1` on its own line,
followed by one JSON object with these fields.

| Field | Value |
| --- | --- |
| `recipient` | Object with the receiving `project_id` and `task_id` |
| `evidence` | The technical findings or versioned fixture as a UTF-8 string, up to 14,000 bytes |
| `sha256` | Lowercase hexadecimal SHA-256 of the decoded `evidence` string's UTF-8 bytes |

Use the comment's operation UUID as its comment ID. For a pending fixture,
the task briefs can pin the source comment UUID and initial revision
so the requester can ask before the partner publishes.

The asking task submits a free-text `question.ask` starting with
`AQ technical handoff v1` on its own line, followed by one JSON object.

| Field | Value |
| --- | --- |
| `transfer` | `{"kind":"to_parent","parent_task_id":"…"}` from a child or `{"kind":"from_partner","partner":{"project_id":"…","task_id":"…"}}` from the receiving task |
| `comment_id` | Source comment UUID |
| `revision` | Positive integer comment revision |
| `sha256` | Optional expected digest when the asking task already has it |

The supervisor reconciler checks the current project bindings and the
parent edge for parent delivery. Across projects it acts under the
approved receiving project supervisor or global supervisor. The source
publication must name the exact recipient. Publishing the pinned comment
wakes a pending transfer. An edited or deleted source comment, wrong
recipient, or digest mismatch prevents delivery of that revision.

After delivery, `question.show` includes a `technical_handoff` receipt
with the receiving project, task, comment ID and revision. The decision
inbox shows the same receipt, and AQ resumes eligible work through the
original wait. Repeated requests for the same publication revision share
one recipient comment. Approval questions, retry holds, and retained
source custody continue through their own flows.

### Approve existing Home branches

The owner and global supervisor may use `project.binding.refs.add` or
`project.binding.refs.remove` with `project.admin`, a `project_id`, the current
`expected_revision` from `project.show`, a short exact `branch`, and an
`operation_id`. Replay the same ID and arguments after an uncertain response.
Read the authoritative approvals with `project.binding.refs.show`. These
commands change only source `allowed_refs`; publication `allowed_targets` stay
unchanged. Project supervisors must request approval from the owner or global
supervisor rather than perform it themselves.

The remote must already have an added branch (`branch_not_found` otherwise).
Patterns, invalid names and try refs are refused (`invalid_branch`). Removal
protects `main` and the project's target (`protected_branch`); stale revisions
return `revision_conflict`. A binding change advances its generation and the
project revision, records an audit receipt, and lets held `git-branch` tasks
re-evaluate on their next scheduling pass without editing their labels.
Each generation such an approval commits is recorded as changing only
`allowed_refs`. A result admitted under an older generation therefore still
publishes, and `result.publication.reconcile` and `result.publication.redispatch`
still recover it. A branch change or any other binding change records no such
generation, and results pinned before it are still refused.
For owner-authored PRs held as `pull_request_not_recorded`, approve the Home
branch with `project.binding.refs.add`, then replace `git-pr:<number>` with
`git-branch:<branch>`. See [task workspaces](task-workspaces.md) for commands.
