# Subscription logins on workers

## Codex: one stored login, leased to every agent

The owner has one Codex (ChatGPT) login, and AQ keeps one copy of it: the
versioned login store on the server (`[intelligence] material_store`, C5b).
Codex refreshes a login by itself and the provider then ends the old refresh
token, so a second independent copy would stop working. No Codex login is
therefore installed on a worker.

- **The owner's one step.** Put the current login into the store on the server
  host: `aq-server import-login --credential <id@version> --revision <n>
  --source ~/.codex/auth.json`. It becomes the newest version and always wins
  over node write-backs. The file must be the ChatGPT login `codex login` writes;
  an API-key login is refused. Repeat it only when Codex agents report that the
  stored login is too old or no longer works.
- **Queued agents** receive the newest version with their private material
  (`POST /v1/worker/profiled/material`, `aq-material-version`) and the worker
  writes a login refreshed in the sandbox back
  (`POST /v1/worker/profiled/material/refresh`).
- **Agents started by hand** lease it with
  `POST /v1/worker/manual-agents/{id}/login` (node credential; only the node
  that owns the session, while the owner wants it running) and write a refresh
  back with `POST /v1/worker/manual-agents/{id}/login/refresh?base_version=N`
  (session running or stopping). The worker compares the sandbox's login with
  the store at its configured interval and once when the session stops, and
  installs a newer stored version into the running sandbox.
- **Write-back rule, both routes.** Compare-and-swap: accepted only as version
  N+1 while N is current, otherwise `409` with the current version. The server
  itself checks that the bytes are a well-formed ChatGPT login of the same
  account as the stored one with a later `last_refresh`.
- **Age limit.** Settings → Providers has "Codex login age limit (days)". When
  set, the server refuses to lease a stored login last refreshed longer ago,
  on both paths, with `codex_login_stale: stored Codex login is N days old
  (limit M): import your current login`, which the agent shows. Before that
  point is reached for queued work, selection already treats the credential
  as missing: a task whose level lists another candidate (for example Claude)
  and permits the `missing_credentials` fallback is routed there, and nothing
  is placed only to be refused. The provider's row in Settings → Providers
  says "Not used for new agents: stored Codex login is N days old ...". It
  clears by itself when a current login is imported or a running agent writes
  a refreshed one back.

### Staying in step with the Codex CLI (`provider.credential.reload`)

Codex rotates its refresh token on every refresh and the provider then refuses
the old one (`refresh_token_reused`). The owner's own Codex CLI and AQ's stored
login are two copies of one login, so a refresh by either strands the other.
The credential's configured `secret_file` (normally `~/.codex/auth.json`) is
the shared source; AQ keeps the two together in three ways. Source and store
are compared as: a Codex login is the same account and a later `last_refresh`.

- **Adopt the CLI's refresh.** Every 60 seconds the server re-reads the
  `secret_file` of each configured Codex login and, when it holds a newer
  login of the stored account, stores it as the newest version (an `operator`
  entry, like `import-login`). Leases issued from older versions stop
  renewing; new leases serve the CLI's login. A stored version is served
  without requiring the file to match its startup fingerprint any more, so a
  CLI refresh no longer makes every lease fail until a restart.
- **Write AQ's refresh back.** When a node (attempt, hand-started session or
  supervisor) writes back a refreshed login and the server accepts it, the
  server also replaces the `secret_file` with it, atomically (owner-only
  temporary file renamed over it, under the directory lock the supervisor host
  uses). It is compare-and-swap: only while the file still holds the login the
  refresh was based on. A file the CLI rotated meanwhile is left alone and is
  adopted by the next pass. Best effort: an unwritable directory changes
  nothing.
- **Reload on request.** `provider.credential.reload` does the first step now,
  for one credential, probes the provider, and returns `status` (`reloaded` or
  `unchanged`) and the stored `version` only. It never returns, logs or journals
  a login or a path.

The command (owner and global supervisor; a project supervisor is refused; not
an agent command) is `POST /api/provider-credentials/reload` with
`{"operation_id": "<uuid>", "credential": "<id@version>", "revision": <n>}`,
and `POST /api/v1/commands/provider.credential.reload` takes the same
`params`. A retry with the same `operation_id` replays the first response;
the same ID with other content is `409`. Concurrent retries serialize, and the
credential swap and receipt commit together. Provider/source refusals replay
their original HTTP status too; after fixing a refusal, use a new operation ID.
Refusals are typed and carry no secret: `unknown_credential` (404; not an
enabled subscription login with a login file that existed at startup), `no_material_store`, `source_unavailable`
(missing, not an owner-only regular file), `source_invalid` (not a login of
the provider), `source_not_newer` (the file holds the stored login or an older
one; with `needs_reload`, any different login of the account is accepted).

Validation checks structure and recency, then sends a read-only authenticated
GET to the provider's usage endpoint (`https://chatgpt.com/backend-api/wham/usage`
for Codex, `https://api.anthropic.com/api/oauth/usage` for Claude). Redirects
are refused. Only a successful HTTP status permits adoption; failed transport
or other provider refusals return `probe_failed` and retain the stored version.
The probe does not rotate a refresh token. The source is checked again after
the probe, so a CLI file replaced during validation is not adopted from an
outdated read. The server does not refresh tokens itself: workers/CLI do so,
and AQ publishes accepted worker rotations back to the source as described
above. An expired access token must first be refreshed by its CLI.

**`needs_reload`.** When the probe answers `refresh_token_reused` or
`invalid_grant`, the credential is marked `needs_reload`. It is not
provisionable for selection (a task falls back as for a stale login), and existing login leases are refused. `provider.accounts`
(`GET /api/human/provider-accounts`) shows
`login_state: {"state": "needs_reload", "reason": ..., "since_ms": ...}` and
`provisionable: false` on the account, and on the refused entry of the
account's `profiles` `needs_reload: true`, `provisionable: false` and
`rejection: {"reason": ..., "since_ms": ...}`. Each `profiles` entry
(contract `human-provider-accounts-2`, `schema_version` 2) names one configured
credential profile: `credential` (`id@version`, the value
`provider.credential.reload` and `report_rejection` take), `id`, `version`,
`revision`, `enabled`, `provisionable` and `needs_reload`; never login bytes,
paths or endpoints. Contract `-2` only adds `profiles`; every `-1` field,
including the `credential_profiles` count, is unchanged. The global supervisor digest has a
"Provider logins needing a reload" finding. Any newer stored version (a reload,
`import-login`, or a refresh) clears it in the same transaction. The server
never calls the provider's token endpoint itself. A refusal observed by a
worker/CLI can also be reported by the owner or global supervisor:
`provider.credential.report_rejection`
(`POST /api/provider-credentials/rejected`, owner and global supervisor) takes
`credential`, `revision`, the provider's `provider_message` (only those two
answers are accepted; the text is classified and not stored) and optionally the
stored `version` it was seen on; a report about a superseded version changes
nothing. A source rejected by the probe is remembered by digest and is not probed
again until its contents change. Log in again with the CLI on the source host,
then reload with a new operation ID.

## Claude: token delivery to connected workers

A Claude `setup-token` does not rotate, so it stays a file on the worker. The
owner can select a worker in Agents → Swarm and push AQ's saved Claude token
(`providers` must be `["anthropic"]`; a Codex login is refused). New hosted installations include a small user timer
that receives these requests. Existing installations need the latest hosted
installer once; enrollment and configured capacity are retained.

Owner routes are `GET /api/worker-logins` (status only) and
`POST /api/worker-logins/{node}` with an operation identity and a bounded provider
list. The worker-only listener exposes `POST /v1/worker/logins`. Its authenticated
receiver polls and acknowledges one generation. A request remains pending while
the worker is disconnected or its machine has active agents. A live pending delivery
briefly reserves the machine against new admissions so a restart cannot race
with a new agent. That reservation expires if the receiver stops reporting. Failed installation
is visible and can be retried with another push. An uncertain browser request
reuses its original operation identity and cannot replace a later request.

Only an enabled, provisionable Claude subscription login permitted for this enrolled node
and the docker-local backend is delivered. Delegated agent credentials, revoked
nodes, retired nodes, API keys and credentials outside placement policy are
refused. The configured file fingerprint and newest subscription lineage are
checked again against the current registry and node before private delivery.
Private responses use `Cache-Control: no-store`; SQL stores provider names,
request identities, receiver times and receipts, never login material.

The worker receiver uses the enrollment's HTTPS origin, refuses redirects, writes
private files atomically, enables manual provider configuration, and restarts only
when new configuration or provider support requires it. Updating a login at an
existing path makes it available to subsequent agents. Personal login files are
kept. This is owner-requested delivery of a token that does not rotate.

Implementation decision (my call): ship the receiver as a Python user timer in
the hosted installation so existing pinned worker binaries can gain this feature
without replacing their runtime or consuming another enrollment code. The runtime
already reads the resulting private paths. A future native receiver can implement
the same delivery/receipt contract.

## Remote checks and worker control updates

Owners can queue a fixed sandbox startup check from the selected worker's pane.
`POST /api/worker-diagnostics/{node}` accepts an operation identity and one of
`sandbox_startup_v1` or `receiver_update_v1`. The latter requires the checksum of
a hosted installer. `GET /api/worker-diagnostics` returns the latest job and
all receiver observations for each worker. These routes require the owner role.

Migration 253 records each receiver separately. Its job polls and receipt submissions
carry the same enrollment and three headers. `X-AQ-Receiver-ID` identifies
`hosted` or `local_diagnosis`, `X-AQ-Receiver-Version` is `2`, and
`X-AQ-Receiver-Features` lists supported job kinds separated by commas. Each
entry in `receivers` includes its own `receiver_id`, `features` and `seen_at_ms`.
An installer job waits in the queue until a hosted receiver advertises
`receiver_update_v1`. A local receiver may claim held-slot diagnosis and, when explicitly advertised, receipt recovery.
A headerless legacy receiver can poll for a sandbox startup check and finish a
previously dispatched legacy job. A receipt for another receiver's job gets 404.

The enrolled receiver polls `/v1/worker/diagnostics`, executes its built-in check,
and returns a bounded typed receipt. A missing/offline receiver leaves the job
queued. Results include rootless/cgroup settings, image presence, recent-session
metadata, and the exact create/start/tmux failure of an isolated probe using the
agent's Docker API settings. Provider files, node credentials, arbitrary host
commands and existing agent logs are excluded. The probe's uniquely named
container and volume are cleaned up. Receipts survive a lost acknowledgement so
retry does not rerun a completed check.

An installation predating this protocol needs the hosted installer once. Later
receiver updates are owner-requested and remote: download the checksum-pinned
installer only from the saved HTTPS origin, refuse redirects, extract and compile
the embedded receiver, then replace only its private Python file atomically.
The installer shell is not executed. Runtime binaries, enrollment and running
agents are retained. The next timer invocation loads the new receiver.

Migration 112 stores diagnostic jobs and receiver observations. Report shapes
and sizes are validated before storage; a worker can report only its own job.

### Held-slot diagnosis

A project or global supervisor can call `worker.hold_diagnosis.request` with a
new `operation_id` and a `target` containing `machine_id`, `node_id`, the
launch's `boot_id`, the runtime `slot`, `expected_attempt_id` and
`expected_generation`. The server resolves the project's identity from the
sealed launch and slot assignment. The current receiver boot can differ from
the launch boot when a hold survives a restart. For a cancelling attempt with
an unreleased compute claim, the supervisor can also request a fresh diagnosis
when the slot appears available. This read requires the receiver boot to match
the launch boot. The receiver looks up the requested generation's journal,
including its retained history if a new attempt occupies the slot.

Repeat the operation ID with the same target to retry. Poll
`worker.hold_diagnosis.show` with that operation ID. A completed diagnosis can
include both an observed hold code and a precise evidence gap under
`result.diagnosis`. Read `result.status` for a receiver refusal and `reason`
for a server-side evidence gap, including an offline or older receiver. The
server accepts evidence for 60 seconds after the request and fences it against
changes in boot, hold and slot assignment. Request a new operation after the
window expires.

For an available slot, inspect `result.diagnosis.available_slot`. A stopped
state includes a local stop-proof digest for the exact launch. A running state
records a live observation. An unknown state names the evidence gap. The
diagnostic receipt is read-only. Source custody, effects and settlement still
use their normal owners.

The worker uses the same diagnostic endpoint and empty v1 poll body, with
`X-AQ-Receiver-Version: 2` and
`X-AQ-Receiver-Features: held_slot_diagnosis_v1` on polls. The flat job carries
only its kind, operation ID, node, historical boot, slot, expected attempt and
generation. Acknowledgements use the existing envelope with phase
`held_slot_diagnosis`. Readback is limited to the worker's enumerated codes and
typed IDs, timestamps, receipt digest and journal flags. Diagnosis leaves the
slot and node allocation unchanged.

### Recover sealed receipts for a held attempt

A supervisor with the enqueue scope can use `worker.receipt_recovery.request` with the diagnosed target, an operation UUID and a reason. The server checks project ownership against the historical launch, checks for a current worker hold or a recorded stop with released compute and a retained task claim, and dispatches only to an enrolled receiver advertising `receipt_recovery_v1`. The reason is kept in the server audit. The worker resolves its own local profile and handles the exact attempt through its sealed journal.

Read `worker.receipt_recovery.show` with the same operation UUID to see the replayed items, release, delivery handoff or refusal. Repeat the same request after a lost response. A reported handoff is checked against the current central report and its delivery facts. A successful recovery also requires positive compute release. Task completion and decisions continue through their ordinary settlement paths.

If the hold clears after dispatch and the acknowledgment is lost, a receiver advertising `receipt_recovery_cached_v1` can return its saved report for the same operation. It performs no further replay. The receiver has five minutes from first dispatch to redeliver through polling.
