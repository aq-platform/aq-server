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

## Antigravity: one Google consumer login shared with the host

Sign in once with `agy` on the host using its browser flow. Configure an enabled
`subscription-login` credential for provider `google`, `server_material_v1`
delivery, a `material_store`, and `secret_file` pointing to
`$HOME/.gemini/antigravity-cli/antigravity-oauth-token`. Keep that source file
owner-only (0600) and readable by the server. Import it with:

```sh
aq-server import-login --credential <id@version> --revision <n> \
  --source ~/.gemini/antigravity-cli/antigravity-oauth-token
```

Import checks consumer authentication, account email, a nonempty access and
refresh token, Bearer token type, RFC 3339 expiry with an offset, and positive
`expires_in`. An expired access token is accepted when refresh material is
present: the format records no refresh-token expiry, and `agy` must validate
and refresh it. Malformed logins are refused with a fixed error; token values
are never logged. Do not print or copy the file into task evidence.

Import creates a new operator version and supersedes old leases. Container
agents receive the whole file through the existing private material lease
with provider `google`, purpose `model-authentication`, and
`aq-material-version`. The worker installs only that login in its private HOME;
no sandbox signs in. Native and confined-worktree placement remain refused.
An API-key credential continues to use GeminiApiProxy. A subscription login
uses the signed-in Cloud Code route directly and its usage has subscription
allocation billing.

The shared-login rules above also apply to Google, including versioned worker
write-back, source adoption every 60 seconds, `provider.credential.reload`,
`needs_reload`, and atomic compare-and-swap publication back to `secret_file`.
Google freshness means the same `id_token_email` and a later token `expiry`;
the refresh token may change. Older versions and other accounts cannot replace
the current login through refresh. Operator import always wins. A rejected
login can be replaced on reload by a different login of the same account.
Retrying bytes already accepted from the same lease acknowledges their original
version without replacing the newest stored login or the shared source file.

On 2026-12-10, agy 1.5.27 refreshed the owner's login about four minutes before
access-token expiry and rewrote its access token and expiry in place. The refresh
token stayed unchanged in that single observation. Copies therefore kept working
across that refresh; the newest-wins rules still allow a future refresh to rotate
the refresh token.

Unlike Codex/Claude, no read-only Google validation endpoint is qualified by
this task. Google reload validates the file locally, without a network probe
or server-side token refresh; provider acceptance is checked by `agy`.
If the refresh token no longer works, sign in again on the host and import or
reload the new file. Sharing is coordinated through AQ's existing source-file
rules; it cannot prevent an unrelated host CLI from refreshing concurrently.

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
`sandbox_startup_v1`, `receiver_update_v1`, `service_restart_v1` or
`slot_release_v1`. A receiver update requires the lowercase SHA-256 checksum of
a hosted installer in `installer_sha256`. A slot release requires the number
of a slot the worker reports as held in `slot`.
`GET /api/worker-diagnostics` returns the latest job for each node and receiver
observations keyed by `node_id` and `receiver_id`, with `features` (a JSON array),
the last poll time `seen_at_ms`, `version` and `held_slot_boot_id`. These routes
require the owner role.

### Releasing a held slot

Only the owner or a global supervisor can order a release. Migration 0297
adds a private `slot_release_target` to new orders. It records the boot ID,
hold start time and code from the worker's fresh report for that slot. A
repeat submission with the same operation ID keeps its original target.

At an eligible poll, the server checks the latest report for the current
boot again. Stale, missing, superseded or ambiguous reports defer delivery.
A fresh report showing the hold gone or replaced completes an unclaimed
order with `ok: false`, phase `dispatch`, and error `slot_not_reported_held`
or `hold_changed`. No receiver was assigned and no release ran. Check the
current hold before ordering another release with a new operation ID.

Orders queued before migration 0297 have no target. If the slot is still
held, the server leaves the order queued. Have the operator inspect and
resolve that hold on the worker. Once a fresh report shows the slot clear,
a release-capable poll closes the obsolete order. A running order stays
assigned to its original receiver. That receiver can replay a cached
receipt when the slot clears. If a new hold replaces the old one, inspect
the receiver's saved receipt and reconcile the original operation before
requesting any further releases. A changed hold never causes automatic
completion of a running order.

Roll out the server before submitting releases. Older servers lack these
dispatch checks. The receiver wire format is unchanged and carries only
the slot number as the target. The server can compare reported holds up
to dispatch. It cannot detect a change on the worker after its last report.

### Receiver polling

The enrolled receiver polls `/v1/worker/diagnostics`, executes its built-in check,
and returns a bounded typed receipt. A missing/offline receiver leaves the job
queued. Results include rootless/cgroup settings, image presence, recent-session
metadata, and the exact create/start/tmux failure of an isolated probe using the
agent's Docker API settings. Provider files, node credentials, arbitrary host
commands and existing agent logs are excluded. The probe's uniquely named
container and volume are cleaned up. Receipts survive a lost acknowledgement so
retry does not rerun a completed check.

The poll and receipt body version stays 1. Scoped receivers on the same node
use the same enrollment and supply these headers on every poll, receipt and
receipt replay.

| Header | Value |
| --- | --- |
| `X-AQ-Receiver-Version` | `2` |
| `X-AQ-Receiver-ID` | `hosted` or `local_diagnosis` |
| `X-AQ-Receiver-Features` | Comma-separated job kind names the receiver supports |

Hosted receivers may advertise all four owner job kinds,
`held_slot_diagnosis_v1`, `receipt_recovery_v1` and `receipt_recovery_cached_v1`.
A receiver that compares new terminal acknowledgments to the exact sealed
request also advertises `receipt_recovery_ack_v1` as a capability.
A `local_diagnosis` receiver can advertise `held_slot_diagnosis_v1` and
`slot_release_v1`. A local receiver with a capable pinned worker can also
advertise the same receipt recovery features as a hosted receiver. The server
ignores other features from the local receiver. A diagnosis-only installation
cannot claim receipt recovery jobs.
Each scoped job requires the matching feature. An ineligible poll returns HTTP 200 with
`{"operation_id":null}` and the job stays queued until an eligible receiver
polls. Owner jobs and held-slot diagnoses are assigned to the claiming
receiver ID. On the owner-job receipt path, submitting a receipt before
claim or from another node or receiver returns HTTP 404. A changed receipt
from the assigned receiver returns HTTP 409.
A malformed receiver advertisement, including a repeated receiver ID or
version header, returns HTTP 400.
The feed exposes the assigned `receiver_id` and preserves the submitted report,
including distinct `unsupported` and `identity_mismatch` outcomes.

The `legacy` receiver ID in readback covers requests without a receiver ID.
Version 1 receivers with no capability headers can still run
`sandbox_startup_v1`. A receiver with no ID can advertise `slot_release_v1`,
or the held-slot diagnosis and receipt recovery features with version 2.
Legacy slot release and held-slot diagnosis accept headerless receipt replays
for claims made with no ID. Receipt recovery requires a v2 advertisement
naming `receipt_recovery_v1` on both polls and receipts.
Legacy receivers advertise no installer or restart capability. An operator
can bootstrap a legacy hosted node by running the hosted installer on the
machine. The remote deployer needs a fresh hosted receiver that advertises
`receiver_update_v1` before it opens a drain. An in-flight update claimed before
this migration ends with `receiver_unverified`. Check the host before starting
a new operation.

For a remote update, the hosted receiver downloads the checksum-pinned
installer only from the saved HTTPS origin and refuses redirects. It extracts
and compiles the embedded receiver, then atomically replaces its private Python file.
The installer shell is not executed. Runtime binaries, enrollment and running
agents are retained. The next timer invocation loads the new receiver.

Report shapes and sizes are validated before storage.

### Held-slot diagnosis

A project or global supervisor can call `worker.hold_diagnosis.request` with a
new `operation_id` and a `target` containing `machine_id`, `node_id`, the
launch's `boot_id`, the runtime `slot`, `expected_attempt_id` and
`expected_generation`. The server resolves the project's identity from the
sealed launch and slot assignment. The current receiver boot can differ from
the launch boot when a hold survives a restart. For a cancelling attempt
with a compute claim, the supervisor can also request diagnosis when a
fresh report shows the slot available. This requires the receiver to be
on the launch boot.

Repeat the operation ID with the same target to retry. Poll
`worker.hold_diagnosis.show` with that operation ID. A completed diagnosis can
include both an observed hold code and a precise evidence gap under
`result.diagnosis`. Read `result.status` for a receiver refusal and `reason`
for a server-side evidence gap, including an offline or older receiver. The
server accepts evidence for 60 seconds after the request and fences it against
changes in boot, hold and slot assignment. Request a new operation after the
window expires.

The worker uses the same diagnostic endpoint and empty v1 poll body, with
`held_slot_diagnosis_v1` among its advertised features. The flat job carries
only its kind, operation ID, node, historical boot, slot, expected attempt and
generation. Acknowledgements use the existing envelope with phase
`held_slot_diagnosis`. Readback is limited to the worker's enumerated codes and
typed IDs, timestamps, receipt digest and journal flags.

For an available slot, inspect `result.diagnosis.available_slot`. A
`stopped` result carries a stop-proof digest validated by the worker for the targeted
attempt, boot and generation. An unknown or running state leaves the
compute claim held. `slot_reused` describes another occupant without
disclosing its identity.

After a positive stop, `result.compute_settlement` reports whether the
compute claim was released and lists the remaining effects or source
blockers. The existing effect and retention owners still supply those
facts. Replay the original native stop and result receipts through their
normal routes when they are missing centrally. The diagnostic digest
serves as compute stop evidence. The native stopped acknowledgement
continues to own result and terminal-retention receipt handling.

### Recover after a missing journal

A restarted service can ask for the original guardian of a revoked, cancelling
assignment through the node-authenticated `GET /v1/worker/lost-attempts` route.
The `boot_id` parameter identifies the current registration. The returned
assignment names the original registration. A fresh slot inventory must agree
with the receiver that reported the missing journal. The server skips attempts
with stop evidence, reported results, known effects or no linked source export.

The missing journal alone leaves the slot reserved. A compatible service
checks for retained work and verifies a machine reboot or teardown of the
prior service invocation. Only then can it submit an external stop proof to
the existing POST route with the same current registration parameter.
The server rechecks the reservation before applying the ordinary lost-attempt
rules. Success frees compute. The task may still be held by its retry policy.
Workers with a sealed journal continue to use normal receipt recovery.

### Recover sealed receipts for a held attempt

When a matched worker journal has stopped but the server lost its terminal
receipts, a project or global supervisor with the `enqueue` scope calls
`worker.receipt_recovery.request` with the held-slot `target`, a new
`operation_id` and an audit `reason` (1 to 512 characters). The server resolves
the project from the sealed launch and slot assignment, as for diagnosis. It
then requires a current worker hold for that slot, a cancelling unreleased
claim, or a recorded stop with released compute and a retained task claim.
A recorded stop with released compute is addressed by its own attempt,
generation and boot even after another claim reuses its slot: neither the
request nor the receipt inventory refuses it with `slot_reassigned`, and the
new occupant is never read or changed. An unreleased claim whose slot another
claim uses is still refused.
Migration 254 keeps these operations in `worker_receipt_recoveries`, apart from
the read-only diagnosis queue. The reason stays in the server audit.

Re-read `worker.receipt_recovery.show` before acting on a failure. The status
and blocker describe the original request. The separate `current_attempt`
field checks the exact original assignment. When `receipts_reconciled` is true,
the server has a stop, a result, released compute, retained source and
quiescent effects. A recorded Git push can establish source custody even
when the report has no transfer receipt IDs. Check the report and delivery
decision. An earlier receiver failure alone gives no reason to restart the
worker or cancel a successor. A null observation means the assignment could
not be matched. `slot_reassigned` in `current_attempt` reports that another
claim now uses the original slot; it does not block recovery of a stopped,
released attempt. This read grants no permission to release or retry work.

While `receipts_reconciled` is false, `current_attempt.custody_blocker` names
the first missing central evidence: `compute_not_released`, `result_missing`,
`stop_unproven`, `source_not_pushed` (AQ Git holds no pushed head for the
report), `source_unrecorded` (the head is pushed but retention is not yet
recorded), `effects_unreconciled` or `attempt_unfinished`. An accepted
`recovered` or `already_complete` acknowledgment whose delivered handoff names
the current report also triggers the completed-facts sweep while delivery is
still pending. The sweep records retained source from the pushed task ref or a
confirmed import receipt, and quiescent effects from a final ledger. It replays
nothing and decides, releases or retries nothing.

The job goes out on the diagnostics poll only to a receiver that sends
`X-AQ-Receiver-Version: 2` and names `receipt_recovery_v1` in
`X-AQ-Receiver-Features`. It has the held-slot job's shape: `operation_id`,
`kind` `receipt_recovery_v1`, `node_id`, the original `boot_id`, `slot`,
`expected_attempt_id` and `expected_generation`. It never carries `machine_id`
or the reason. The worker checks its sealed outbox and identity and queries the
receipt-inventory-v2 endpoint. It replays only the missing items through the
unchanged `profiled-v2/stopped` and `profiled/results` routes, using the
original bytes and push headers. This operation writes no execution state.

A matching inventory item can include `stopped` alongside `started`. Both carry
`request_digest`, `ack_digest` and `ack_body_b64` over the original protocol
wire encoding. The server validates the stored acknowledgment against the
paired request before returning it. A refusal discloses neither acknowledgment.

A stopped claim can still occupy compute when its original result is missing.
One automatic continuation is possible after an earlier automatic recovery
recorded the exact stop during its dispatch window and returned a conflict
with no inventory refusal or reported replay. The server requires the verified
diagnosis, matching cancellation and phase stop, original assignment, fresh
available slot, a new receiver boot and `receipt_recovery_ack_v1`. It reuses the
normal recovery job and the original assignment boot. Redelivery preserves
the new operation ID. A further refusal ends automatic recovery. A recorded
result, stale report or changed scope prevents this continuation. Neither the
diagnosis nor the continuation releases compute or declares success.

The acknowledgment uses the existing `{operation_id, report}` envelope with
phase `receipt_recovery`. Its `details` are `status`, `refusal` (an inventory
refusal code or null), `replayed`, `release`, `handoff` and
`inventory_contract` (`receipt-inventory-v2`). `ok` is true only for
`recovered` or `already_complete`. A success also needs a delivered handoff for
the current central report with delivery facts, the recorded stop on that node
and released compute. Otherwise the acknowledgment is refused. A repeated
identical acknowledgment is accepted, and a changed one gets 409.

Read `worker.receipt_recovery.show` with the operation ID. `status` is
`queued`, `running`, `completed`, `refused` (the receiver's typed blocker is in
`result.details`) or `unavailable` (the server-side `blocker`, for example
`receiver_unsupported`, `slot_reassigned`, `stale_boot` or `recovery_expired`).
Repeat the same request after a lost response. The receiver must claim the job
within 60 seconds, and then has five minutes to report. If the hold clears
after dispatch and the acknowledgment is lost, a receiver that also names
`receipt_recovery_cached_v1` is handed the job again with that kind, and it
returns its saved report without replaying again. Task completion, effects and
source retention still settle through their ordinary owners.

### Resolve a digest_mismatch refusal

A receipt recovery refused with `digest_mismatch` means the worker's sealed
outbox disagrees with what the server recorded for the attempt. Replaying
cannot fix it, so the attempt keeps its stopped claim with source custody
pending. `task.work` then names the next action `inspect_source_handoff`.

When `task.work` suggests `attempt.source_handoff.show` in `recovery.inspection`,
check the live report and Git heads before taking action. This also applies
when the worker returned `already_complete` but source custody is still pending.
A new matching recovery can produce the same status. AQ includes its operation
ID in the supervisor notice so the supervisor can review the latest evidence.

When the receipt inventory refuses with `digest_mismatch`, it keeps both
sides for that attempt and node in `receipt_inventory_mismatches` (migration
315). This is evidence only and never replaces a central receipt.

`attempt.source_handoff.show` (`project_id`, `attempt_id`) is read-only. It
returns:

- the newest receipt recovery for the exact assignment, with its refusal and
  the worker's `handoff`;
- `digests.expected`, the server's current started and stopped request digests
  and report body digest, plus the report ID, pushed and prepared refs and
  whether the report says no changes;
- `digests.inventory`, the worker's observed digests from its last refused
  comparison, with `expected` and `differs` as recorded then;
- the task ref head in AQ Git;
- any recorded disposition;
- `blockers` and the `eligible` dispositions.

The owner, the global supervisor or the attempt's project supervisor can then
use `attempt.source_handoff.dispose` with a new `operation_id`, the refused
`recovery_operation_id`, the current `report_id`, a `reason` and one of these
dispositions:

- `no_changes`: the current report says the checkout is unchanged.
- `retained_source` with `git_head`: AQ Git must confirm that the attempt's
  task ref holds this head when the command runs.

The command is refused unless the recovery is the assignment's newest one and
was refused with `digest_mismatch`, the attempt still holds its task, its stop
is verified, compute is released, effects are quiescent and ordinary
reconciliation has not already retained the source.

### Settle a no-change attempt after a completed recovery

A no-change attempt never pushes source, so no source receipt arrives for it
even when its receipt recovery completed (`recovered` or `already_complete`,
no refusal). `task.work` still names `inspect_source_handoff`. For this case
`attempt.source_handoff.dispose` also accepts `no_changes`, with the completed
recovery as `recovery_operation_id`, when all of these hold:

- the recovery is the assignment's newest one and completed without refusal;
- the current report says the checkout is unchanged;
- AQ Git shows the attempt's task ref at the grant's prepared head (its lease,
  or else its base). `attempt.source_handoff.show` reports both heads under
  `git`;
- the claim is held, the stop is verified, compute is released and effects
  are quiescent.

`retained_source` is refused after a completed recovery. Otherwise the typed
blockers are `no_eligible_recovery`, `task_ref_unconfirmed`,
`task_ref_not_at_prepared_head`, `report_not_unchanged`, `compute_held`,
`effects_not_quiescent`, `stop_unverified`, `no_report`, `claim_released` and
`source_already_retained`. The recorded evidence names the completed recovery,
the prepared head and the task ref head.

When the command succeeds, the disposition becomes the attempt's
retained-source receipt (`aq.source-handoff-disposition/<operation_id>`). The
audit row in `source_handoff_dispositions` records the actor, reason and
recorded evidence. The report, stop and effect receipts are unchanged, and
the attempt is not abandoned. The ordinary replacement owner then releases
the claim. The response's `release` is `released`, or `held` with the hold
that still applies, such as a delivery policy hold. Resolve that hold with its
own command. Repeating the same operation returns the same receipt and retries
the release.
