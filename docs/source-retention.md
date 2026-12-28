# Authenticated source retention

2026-11-13: aligned with the rolling-records principle
([architecture 0006](architecture/0006-records-are-rolling.md));
implementation pending.

AQ-09 exposes bounded source transfer on the worker listener. Node credentials
are resolved through the ordinary live central verifier. The attempt owner,
repository UUID, logical identity, binding generation, base OID, session,
generation and resolved spec digest come from the server's immutable offer.
An agent graph credential cannot authenticate these routes. The adapter does
not expose Git commands, paths, URLs or publication.

Checkpoint upload uses `POST /v1/execution/sources/begin` with
`{identity,operation_id,manifest:TransferManifest}`. The manifest's role must be
`checkpoint`. `PUT /v1/execution/sources/{transfer_id}/{manifest|bundle}` accepts
raw bytes with `operation_id`, `offset` and `digest` query parameters. Each
chunk is at most 256 KiB; request bodies have a separate 1 MiB cap. Exact
operation replay returns its durable response; changed payloads or incorrect
offsets fail. Files are fsynced before SQL offsets advance. Unacknowledged
trailing bytes are truncated on retry. Reservations are durable before files
are created. The max bundle is configurable up to aq-git's 1 GiB bound.

`POST /v1/execution/sources/status` and `/finalize` accept
`TransferStatusRequest`. Status uses the reserved control database pool;
bulk requests use a separate bounded semaphore. Node and attempt locks are
released before whole-file hashing or socket I/O. Validation protects a completed upload from concurrent expiry cleanup.
Definitely invalid pre-dispatch bytes are rejected and reclaimed; a durable
dispatch-intent flag prevents reclaiming any potentially imported bytes.
The import operation UUID is allocated once in SQL and preserved across lost or incompatible responses.
Publication into the private aq-git incoming area uses an atomic directory
rename. Put `staging_root` on the same filesystem as `git_root`. Unknown imports
remain pending, including after worker disappearance; no timeout invents a
receipt or renews assignment authority.

The only source import mapping is `artifact.import` with trusted repository,
generation, durable import UUID and a UUID transport artifact handle. The
adapter validates the actual aq-git manifest and every central receipt binding.
The transport manifest digest hashes exact uploaded bytes; aq-git's retention
receipt digest hashes its typed canonical manifest serialization. These are
separate values. Upload completion never means central retention. A retained
receipt does not accept an AQ attempt or authorize candidate publication. Late
attempts can retain their own source without restoring authority.

After the complete central receipt is committed, incoming transport files are
removed and their staging reservation released. Crash recovery retries this
cleanup. Expired uploads that have never entered import may be deleted;
pending imports are protected. Staging byte and transfer count reservations
bound uploads. Operator-provisioned base exports share the byte budget;
unknown exports retain their maximum reservation. The central aq-git retention
store independently owns retained objects and their release lifecycle.

An owner provisions a frozen base through
`POST /api/source-bases/provision` with `{attempt_id,operation_id,retention_handle}`.
The only mapping is `artifact.export` of the server's frozen base using that
trusted retained handle. Keep the same operation UUID after uncertainty.
The worker gets its typed descriptor at
`GET /v1/execution/sources/base/{attempt_id}`, then downloads chunks at
`GET /v1/execution/sources/base/{attempt_id}/{manifest|bundle}?offset=N&limit=N`.
The maximum download chunk is 256 KiB. Ownership and frozen binding checks
apply to every descriptor and chunk. AQ-08 scheduling/provisioning remains
outside this operator endpoint.

# Operator startup

The server image includes the executables but does not start or supervise an
aq-git daemon. Until REL-01 provides process ownership, an operator must run
and supervise the central service separately. Run it as the same numeric UID
as aq-server (the packaged server uses UID 10001). Keep its state, incoming
artifacts, staging directory and socket private to that identity; aq-git creates
its Unix socket with mode 0600. In separate containers, mount the same private
state and socket directories at these same paths with matching UID ownership.

As that service identity, with the parent directories already provisioned:

```sh
umask 077
install -d -m 0700 /var/lib/aq/git /var/lib/aq/source-staging /run/aq-git
aq-git --state-dir /var/lib/aq/git \
  --git-executable /opt/aq-git-runtime/bin/git \
  --listen /run/aq-git/central.sock serve
```

Keep that foreground process under the operator's supervisor. From another
session with the same identity, verify its public socket before starting AQ:

```sh
aq-git --socket /run/aq-git/central.sock --json capabilities
```

Add the matching section to the vault's `config.toml`:

```toml
[source_retention]
staging_root = "/var/lib/aq/source-staging"
git_root = "/var/lib/aq/git"
git_socket = "/run/aq-git/central.sock"
bulk_concurrency = 2
incomplete_ttl_secs = 86400
keep_per_task = 2
max_age = 2592000 # seconds (30 days)
```

The two byte limits are not file keys (a file that still has them does not
load). They are the owner's Settings value `source-retention-limits`,
`{"limits": {"max_staging_bytes": ..., "max_bundle_bytes": ...,
"gc_socket_deadline_ms": ...}, "revision"}` at
`/api/settings/source-retention-limits`. The defaults are 64 GiB of staging,
1 GiB per bundle and a 5000 ms GC socket deadline (1000 to 300000 ms, the
range of `git_deadline_ms`; a value saved before the field existed reads as
5000). Every reservation and upload reads the saved value, and every GC sweep
tick reads the deadline, so a change applies to the next one without a
restart. The owner and a supervisor
with the `settings` scope can save it (`PUT` with `expected_revision` and
`operation_id`, as for the other limits).

Put both state and staging on the same filesystem for atomic publication.
Provision the central repository binding and retained base handle through the
public aq-git administrator CLI, then use the owner base-provision endpoint
above. Repository UUID, identity, generation and base must match the frozen
assignment. The server does not invent bindings, start the daemon, change
socket ownership or infer source durability when that service is unavailable.

### Limits still in server TOML (2026-11-30 audit)

The byte-limit move leaves these configurable limits, retention bounds and
timing values in the server file. They still require a restart;
this task records them for later migration to Settings.

| TOML prefix | Remaining keys |
| --- | --- |
| `source_retention` | `keep_per_task`, `max_age`, `bulk_concurrency`, `incomplete_ttl_secs`, `git_deadline_ms` |
| `enrollment` | `code_ttl_secs` |
| `workers` | `heartbeat_interval_secs`, `offline_after_secs` |
| `workers.heartbeat_log`, `workers.registration_history` | `keep`, `delete_batch` |
| `workers.limits` | `offer_assemblies`, `preparations`, `material_reads`, `phase_executions`, `source_reads`, `export_reads`, `control_requests`, `general_requests`, `bulk_transfers`, `renewal_requests`, `presence_requests`, `inventory_requests`, `observation_requests`, `observation_read_requests` |
| `workers.limits` | `connections`, `control_connections`, `renewal_connections`, `presence_connections`, `reserved_acquire_timeout_ms`, `reserved_statement_timeout_ms`, `reserved_lock_timeout_ms`, `reserved_idle_timeout_ms`, `inventory_freshness_ms`, `owner_lock_timeout_ms`, `revoke_drain_wait_ms`, `revoke_drain_tries` |
| `agent_access` | `credential_ttl_ms` |
| `supervisor_attachments` | `max_file_bytes`, `max_files_per_message` |
| `playbooks` | `drive_interval_ms`, `request_bytes` |
| `playbooks.engine_timeouts` | `statement_ms`, `lock_ms`, `open_ms` |
| `playbooks.retention` | `keep_finished`, `delete_batch` |
| `playbooks.engine_retention` | `event_replay_ms`, `admission_replay_ms`, `replay_keep`, `history_keep`, `audit_ms`, `artifact_keep` |
| `internal_work` | `poll_ms` |
| `delivery.github` | `request_timeout_secs` |
| `intelligence.qualified_harnesses[].limits` | `context_bytes`, `max_output_tokens`, `wall_time_ms`, `memory_bytes`, `cpu_millis`, `process_limit` (qualified runtime capabilities) |
| `profiled_execution.projects[].agent_grants` | `ceiling[].limits.max_created_tasks`, `ceiling[].limits.max_depth`, `add[].limits.max_created_tasks`, `add[].limits.max_depth`, `by_work_kind.<kind>.max_created_tasks` (authority bounds) |

Configured playbook deployments also retain their grant expiry
(`playbooks.deployments[].expires_at_ms`) and schedule intervals
(`playbooks.deployments[].schedules[].every_ms`). Definition bodies in
`profiled_execution.definition_bodies[].body` and playbook `artifact_file`
contents are versioned artifact policy, which may carry its own execution
bounds. Collection-size and protocol validation ceilings are defined in code,
not exposed as TOML limit keys.

The audit follows `Config` in `crates/aq-server/src/config.rs` through its
nested configuration types, including `SourceRetentionConfig`,
`aq_machine_control::limits::LaunchLimits`, the playbook host retention and
timeout types, and `aq_intelligence_config::IntelligenceConfig`.
`playbook_authoring` is already removed in favour of `authoring-limits`.
`max_expanded_bytes` is an aq-git bound and is absent from the server config.

## Reviewing a retained result's exact diff

`POST /v1/agent/results/patch` (command `result.review.patch`, see
[`protocol/agent-results/v1`](../protocol/agent-results/v1/README.md)) gives a
reviewing attempt that holds `result.read` at project scope the exact patch
between the base and head AQ recorded for one result revision. The server
reads it from central aq-git through the `diff.patch` query, on the same
`git_socket`, for the recorded root repository and binding generation, and
returns it only after the answer's format, both commit OIDs, size, decoded
length and sha256 were checked.

**Required aq-git capability.** The service must list the operation
`diff.patch` in `capabilities.operations` and a positive
`limits.diff_patch_bytes` (aq-git PR 24 or later; the maximum is 4194304 raw
bytes). Check it with:

```sh
aq-git --socket /run/aq-git/central.sock --json capabilities
```

An older aq-git (including the v0.2.0 release) lacks both. The route then
answers `patch.served: false, reason: "unsupported"` together with the manual
`retrieve` steps; the other result routes are unaffected. Deploying the
server before upgrading aq-git is safe: no patch is served until the
capability appears, and the server asks `capabilities` before every query, so
no restart is needed after the upgrade.

# Reproducible aq-git package

`vendor/git-candidate.json` (candidate format 2) pins aq-git by its protected
source: revision `1b13a48ca41847a02314bad6d500d61cda753e0d` on aq-git `main`
(protected correctness run 51736795282) and the SHA-256 of
`git archive --format=tar.gz REVISION` made with Git 2.56.0
(`13ea6cd9707e80462bf831211da9fb2eb3ec4de94ed263905996fe70c5122857`). No
executable is pinned in advance. That run's Ubuntu executable needs
GLIBC_2.39 and Bookworm provides 2.36. So each image builds aq-git from the
verified source with the pinned Rust 1.96.1 Bookworm builder
(`cargo build --locked --release -p aq-git-cli`). The build refuses an
executable that needs a newer glibc than the candidate's `max_glibc`. It
records its own attestation at `/usr/share/agent-q/aq-git-build.json`: source,
builder, rustc, binary SHA-256 and size, and the newest glibc symbol required.
Source and executable checksums stay distinct. Image checks compare each
installed executable with the attestation of the image that carries it.

The generated stages in `scripts/Dockerfile.aq-git`, embedded in `Dockerfile`
and `Dockerfile.worker`, fetch the exact commit in the build. They reproduce
the archive with the pinned Git, check the digest, embedded commit and
`Cargo.lock`, and install official Git LFS 3.8.1 after checking its release
digest. `python3 scripts/check-git-candidate.py --official` verifies the
manifest, the vendored Git release and the generated stages. It also requires
the pinned worker source (`packaging/native-runtime/pins.json`) to name the
same aq-git source and Git/Git LFS releases. A stale worker pin fails even when
the central pin is current. Refresh, repeat-build verification, rollback and
the image checks are in
[operations/git-runtime-pins.md](operations/git-runtime-pins.md).

aq-git `1b13a48c` keeps protocol 1, artifact format 1 and state format 1, and
every operation of the previous pin (`71a9f7bd`), so retained sources keep
their readers. It adds `service.limits`. `71a9f7bd` added the workspace source contract (`lfs_v1`,
`direct_submodules`, gitlink protection and historical child retention) and
the `lfs.*`, `submodules` and `repo.retain_commit` operations.

Bookworm's distribution Git2.39 fails aq-git's Git2.43 minimum. The recipe also
builds retained upstream Git2.56.0, the latest source release listed by the
[official Git installation page](https://git-scm.com/install/) when checked on
2026-10-30. The [kernel.org archive checksum list](https://www.kernel.org/pub/software/scm/git/sha256sums.asc)
is retained alongside the exact archive. Its SHA256 is pinned in the candidate
manifest and recipe. HTTPS helpers and curl/SSL/expat/zlib runtime libraries are
included. Git helpers use a relocatable runtime prefix. Server/worker images must copy both `/usr/local/bin/aq-git` and
`/opt/aq-git-runtime`, put its `bin` first on PATH, and install the recipe's
runtime libraries. The recipes also link `/usr/bin/git` to the pinned runtime,
so the component and worker defaults select Git 2.56.0. The whole application
base image need not change.

The previous release pin is documented in `docs/implementation/A3b.md`.
Earlier qualification evidence is in `docs/evidence/m4-git-*.{json,log}`. The process/socket scenario
imports source centrally, stops and removes the complete worker volume, then
constructs a candidate from central retention. These are local qualification
results, with no hosted-production, performance or power-loss claim.

# Settled task cleanup (SBX24)

## Finding: finished attempts and transfer retentions (2026-12-18)

An aq-git `resource: transfer` is used for both input base exports and uploaded
checkpoints. Attempt `status: finished` alone does not authorize either release.
The reported count of 15 active handles cannot identify their owners or prove
that all 15 are leaks; match each handle to `profiled_source_exports.operation_id`
or `source_transfers.artifact_id` first. This sandbox has no deployment data.
Legacy owner-provisioned bases (`source_retention/base.rs`, `source_bases`) are
a separate path and are not collected by the native export queue described here.

**Native input exports had a leak.** `source_retention/profiled_base.rs::verify_export_with_slot`
creates an `artifact.export` whose retention handle is the export operation UUID.
`profiled_execution/source_exports/orphans.rs::reconcile` released its SQL staging
reservation, and `source_exports/deletions.rs::drain` deleted `objects.bundle`,
but neither released the aq-git transfer ref. Bundle deletion is not Git retention
release. Such refs could survive indefinitely and continue to block a binding
change with `binding_in_use`.

For these native exports, the release trigger is terminal SQL export release,
after all consumers pass `profiled_source_export_protected` (migration 0307): no live task/attempt,
confirmed source custody, and no outstanding replacement dependency. Normal
settlement clears the task claim after Graph confirmation
(`profiled_execution/settlement/completion.rs::refresh_settled_attempt`). This
keeps input exports through execution, delivery and settlement; shared replacement
inputs wait for every consumer. Failed, unlinked offer exports use their existing
orphan/owner release rules instead.

Migration 0312 queues existing SQL-released exports and journals future releases.
`source_retention/gc/exports.rs::reconcile` drains eight due entries at startup
and on each minute's GC tick. It takes the original export owner lock, rechecks
consumer protection, waits for a completed central export operation, inspects
the exact repository/binding/handle/base ref, and persists a guarded release
request before dispatch. A lost response replays that same operation; only a
matching confirmed reply records release. Missing, pending, foreign or uncertain
export operations and mismatched inspections remain deferred. It releases the
export's own operation UUID, never the source's upstream `source_retention_handle`.

**Checkpoint retention is intentional.** `source_retention/gc.rs::{SETTLED,
task_protected,release_reason,retained_checkpoints}` implements the task-level
policy below. Finishing an attempt, acknowledging its result or deleting its
bundle is not the checkpoint release trigger. With defaults, even a settled task
keeps its newest two checkpoint handles for 30 days. Binding changes can remain
blocked by these intentional retentions, other live attempts or other Git pins.

### Reconciling existing leaked input-export retentions

After upgrading, the migration backfill and ordinary GC reconcile the backlog
without SQL edits or direct deletion of aq-git files. The owner can also invoke
`source.exports.orphans` (`POST /api/source-exports/orphans`) with
`{"dry_run":true}` to inspect `transfer_retentions.candidates`, then
`{"dry_run":false}` to apply the same guarded release path. This command also
performs its existing SQL orphan and bundle reconciliation. Each page contains
at most eight due retentions; deferred entries retry after 60 seconds so they do
not starve later pages. Review `released` and `deferred`, and the durable
`source_export_retention_releases` request/response/released_at audit. A dry run
does no retention Git I/O. Do not infer physical object reclamation from a
confirmed ref release: aq-git owns object GC.

The regression `profiled_source_exports::bundles::linked_bundle_waits_for_terminal_custody_after_claim_release`
covers protected custody, durable intent, a lost reply, replay and historical
manifest reads. `migrated_transfer_retention_backlog_releases_with_the_same_guards`
covers pre-upgrade releases and a live exporter lock.
`transfer_retention_defers_pending_exports_mismatched_refs_and_unconfirmed_replies`
covers deferred exports and refusal to record unconfirmed releases. Existing
`profiled_results::settlement_owner39::source_retention_gc` tests cover the
separate checkpoint policy.

## Checkpoint policy

When source retention is configured, the server sweeps settled tasks on startup
and every minute, eight tasks per tick. Confirmed human or automatic task
completion, or server-owned `published` delivery evidence, makes a task eligible.
An execution result acknowledgement alone is not task acceptance. A task with
any held attempt is protected, including preserved attempts that still own
source or effects. Unknown execution authority and uncertain stops are protected
as well. Native attempts use current hot authority, not historical projections.

The newest `keep_per_task` checkpoint handles across a task's attempts remain
(default 2, ordered by transfer creation time with transfer UUID as the tie
breaker). After `max_age` seconds from the latest settlement fact (default
2592000, 30 days), every eligible checkpoint handle may be released. Zero
`keep_per_task` releases all eligible handles immediately; `max_age` must be
positive. Open tasks never expire through this policy.

Each release first inspects the handle, then durably records its exact generation,
refs, reason and operation UUID in `source_retention_releases`. Retries preserve
that request after socket uncertainty. Only a matching confirmed release records
`released_at` and the response.

The inspection gives aq-git the GC socket deadline (`gc_socket_deadline_ms`,
5 s by default). The release gives aq-git 10 s, which is aq-git 0.2.0's whole
budget for `retention.release` (it caps longer requests). The sweep waits the
GC socket deadline beyond either budget for aq-git's own answer, so 10 s for an
inspection and 15 s for a release by default. Releasing a
transfer handle reads every record of aq-git's operation journal, so its cost
grows with that journal, not with bundle size: about 1.6 s for 50,000 records
and 6.4 s for 200,000 with aq-git 0.2.0 on a local disk. When a release
overruns its budget, aq-git answers `deadline_exceeded` and keeps the operation
pending. A replay with the same budget repeats the same scan and never
converges. A saved release request is therefore replayed with the current
budget. Its request ID, operation UUID and parameters are unchanged, and aq-git
does not count `deadline_ms` in an operation's identity. The saved row itself
is not rewritten, so intents recorded with the earlier 5 s budget complete on
the next sweep without a manual replay. A journal that needs more than 10 s per
release can only be fixed in aq-git. Import receipts and release records leave with
their task's run records ([spec 0008](specs/0008-sealed-history-retention.md)
phase B, following
[architecture 0006](architecture/0006-records-are-rolling.md); pending: today
they are kept).
The server never deletes aq-git store paths. Reconstructible cache eviction stays
with aq-git: `repo.cache-evict` is worker-only and explicitly refuses central
retained pools. This sweep therefore invokes `retention.release`, leaving object
reclamation to aq-git's lifecycle rather than attempting central cache eviction.

## Reading GC timing evidence

Every sweep tick gets a sweep UUID. The sweep logs on the target
`aq_server::source_retention::gc::evidence`: one `git_call` event for each
aq-git call (`retention.inspect`, `retention.release`) and one `checkpoint`
event for each checkpoint it acts on. A failed task still logs
`source retention GC deferred` with the same `sweep` and the task's `elapsed_ms`.
That line also names the aq-git call that stopped the task: `operation`
(`retention.inspect` or `retention.release`), `handle` (the retention handle
UUID), `stage`, `cause` (the call's `outcome`, or `repository_held`),
`call_elapsed_ms`, and `configured_deadline_ms` (the Setting in force).
`retryable=true` with `error=Maintenance(..)` marks a transient deferral (a
deadline or a held repository). The next tick retries every deferred task. A
deadline is never reported as `Internal`. These fields are `-` when the task failed outside an aq-git call.
Successful events are `INFO`; timeouts, failures and deferrals are `WARN`.
The fields are UUIDs, fixed names, whole milliseconds and a reply byte count.
Payloads, refs, object IDs, error text, credentials and paths are never logged.

Join events on `sweep`, `task`, `transfer` and `handle`. `operation_id` is the release
operation UUID stored in `source_retention_releases`. `request_id` is the
aq-git wire request ID, so aq-git logs that record it can be joined too. All
`*_ms` values count from the start of that call or checkpoint. `-` means the
stage was not reached.

For `git_call`:

- `stage` is the stage in flight when the call ended. The stages are
  `admission`, `connect`, `dispatch` (request write), `reply` (waiting for
  aq-git) and `confirm` (checking the reply). The marks are `connected_ms`,
  `dispatched_ms`, `first_byte_ms` and `replied_ms`. `elapsed_ms` is the whole
  call, `deadline_ms` how long the server waits for the reply (the budget
  plus the GC socket deadline), `git_deadline_ms` the budget the request gave
  aq-git (the GC socket deadline for an inspection, 10000 ms for a release)
  and `configured_deadline_ms` the GC socket deadline Setting in force.
- `reply` shows whether aq-git answered: `none` (no byte arrived), `partial`
  (bytes but no complete frame) or `complete`.
- `outcome` is `confirmed`, `busy` (bulk capacity was full, so no call was
  made), `failed` (I/O error at `stage`), `closed` (aq-git closed without a
  byte), `invalid` (bad frame), `unconfirmed` (a reply arrived but did not
  confirm the request) or `timed_out`.

`outcome=timed_out stage=reply reply=none` with a small `dispatched_ms` means
aq-git accepted the connection and the request but sent nothing within the
wait. `outcome=unconfirmed` with `replied_ms` past `git_deadline_ms` is
usually aq-git's own `deadline_exceeded` after an overrun. The release
operation stays pending in aq-git and the next sweep replays it. `stage=connect` means the connection itself did not complete.
`reply=partial` means aq-git started to answer and did not finish.

For `checkpoint`, `intent` is `created` (this sweep recorded the release
request), `existing` (another sweep recorded it first) or `saved` (an earlier
sweep recorded it and it is replayed unchanged, so there is no inspection). The
marks are `inspected_ms`, `intent_recorded_ms`, `intent_confirmed_ms`,
`authority_checked_ms`, `release_replied_ms` and `recorded_ms`. `step` names the
step in flight when a `disposition=deferred` checkpoint stopped: `inspect`,
`intent`, `intent_confirm`, `authority`, `release` or `record`, or `held`.
aq-git serializes one repository's operations, so a maintenance hold there
makes each call for that repository wait out the deadline. After one call
for a repository times out, the tick defers that repository's later
candidates without calling aq-git (`step=held`, `cause=repository_held`).
Other repositories continue, and the next tick tries the held repository
again. Released and
protected checkpoints show `done`. The largest gap between consecutive marks,
or between the last mark and `elapsed_ms`, shows which step used the time.

This evidence records timings only. It does not identify a cause, and it does
not change the authority checks, retries or the release records.
