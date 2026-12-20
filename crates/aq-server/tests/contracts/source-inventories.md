# Workspace source inventories (server wire contract)

The server contract tests use disposable Git repositories and an executable
local peer for commands that require the separately packaged aq-git. The independent capability
IDs are `lfs_v1` and `submodule_v1`, each at version 1. Both the admitted and
qualified runtime and the selected environment's current and qualified harness
must advertise the affected capability. Ordinary sources require neither.
The shared legacy protocol has a closed required-capability allowlist. These
source IDs therefore remain optional runtime/environment advertisements; server
registration validation recognizes them separately, and source requirements are
sealed in the workspace fence rather than added to legacy offer documents.
A missing or stale source advertisement can still register for ordinary work.

Peer messages are carried in the existing protocol-version-1 command
socket envelope with repository ID and expected binding generation:

* `inspect`, params `{"oid":{"algorithm":"sha1","hex":"<commit>"}}`.
  Its existing result keeps `oid` and `tree`. Optional `source_inventory_v1`
  contains `repository_id`, `binding_generation`, `checkout_head`, optional
  `lfs_v1`, and a complete `submodules` array (empty for no children).
  A child contains `repository_id`, `binding_generation`, and `submodule_v1`.
  The latter has `parent_repository_id`, `parent_commit`, `modules_blob_oid`,
  `path`, and `gitlink_oid`. The trusted peer must derive these from the exact
  commit's tree and committed `.gitmodules`, resolving only registered children.
  Missing inventory is legacy Git. Null or malformed inventory refuses.
  For a classified but unsupported tree, the peer returns
  `source_refusal_v1` instead, with the same source identity, a repository-local
  `path` and a `cause` of `unsupported_filter`, `untrusted_endpoint` or
  `invalid_pointer`. Nested attributes, committed endpoint configuration and
  gitlinks are classified from the selected tree.
* `source.lfs_manifest`, params `{"descriptor":<lfs_v1>,"offset":N,"limit":N}`.
  The result echoes `descriptor` and `offset` and returns `bytes` as a JSON byte
  array, with at most 32 KiB of raw bytes per reply. Descriptor identity is
  repository ID, binding generation, checkout head, manifest SHA-256 and size.
  The server checks every echoed field, complete byte length and independent
  SHA-256 before accepting the manifest.
* Manifest bytes are an immutable JSON object with `repository_id`,
  `binding_generation`, `checkout_head`, and `entries`. Each entry contains
  `path`, `mode` (Git octal string `100644` or `100755`), `blob_oid`, `sha256`,
  and unsigned byte `size`. Unknown fields, duplicate/unsafe paths and malformed
  identities refuse. The per-manifest safety bound is 64 MiB; this inventory is
  never embedded in the grant, journal plan, or existing operation receipts.
* `source.lfs_check` takes `{"descriptor":<lfs_v1>}` and echoes the descriptor
  with `available: true` after verifying central storage contains all objects.
  The peer may fetch absent bytes using the repository's central credential
  profile. A failure uses `available: false` and
  `failure: {"sha256":...,"size":...,"cause":"missing"|"corrupt"|"denied"}`.
  Tokens and redirects stay within the trusted aq-git client. The HTTP
  listener never uses an upstream endpoint supplied by the node.
* `source.lfs_object` takes `{"descriptor":<lfs_v1>,"sha256":...,"size":...}`.
  The JSON header echoes these fields, followed immediately by exactly
  `size` raw bytes and EOF. An optional `failure` contains a cause from the
  same set instead of a body. The response carries bytes only on success.
* `source.prepare_return` receives `task_ref`, `lease`, `main_ref`, and
  `main`. Both object IDs use `{"algorithm":"sha1","hex":...}`. The peer
  prepares the merge centrally and compares both ref values before writing
  the existing task ref. Checkout preparation uses Git objects directly with
  repository hooks and filters disabled. If the task ref already contains
  main, the prepared commit can equal the lease. The result echoes `repository_id`,
  `binding_generation`, `inputs`, and the resulting `checkout` object ID.
  AQ fences the selected revision and default branch before preparation and
  discovers the features of the resulting commit. The durable task ref
  keeps the work if changed main requires another assignment.
* `source.lfs_checkpoint` takes `{"checkpoint":<scope>}` where scope contains
  `attempt_id`, the existing result `operation_id`, `task_ref`, `base` and
  `head`. The peer verifies the full commit range, including intermediate
  revisions, and echoes the scope and a `missing` list of SHA-256 and size
  pairs. `source.lfs_checkpoint_put` adds an `object` pair to the request
  and the existing operation ID to the envelope. The request contains the
  JSON line, exactly the object bytes, the single commit byte `0x01` and
  EOF. A peer commits verified bytes only when the complete framing, digest
  and range authority match. The result echoes the scope and the verified
  object pair. An interrupted or corrupt upload leaves no committed object.

The worker reads the existing supplemental grant route. Only siblings appear
in `workspaces`; a primary's descriptor is top-level `primary_lfs_v1`.
Sibling extensions are `lfs_v1` and `submodule_v1`. Absent fields are omitted.
A mapped child requires read-only access. Its gitlink must match the exact
checkout selected by the existing source/predecessor receipts, including resume.
An authenticated GET of
`/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{manifest_sha256}`
returns the verified immutable manifest for exactly that attempt's descriptor.
Authority is rechecked after transfer. A primary LFS descriptor must match its
own frozen primary source admission and, when present, its primary Git grant.
Primary and sibling features are also checked with legacy source transfer. No upstream URL or credential appears in
these schemas. Preparation, replay and renewal verify manifest bytes and current
scope/capabilities; receipt identities are unchanged.

The same grant prefix carries authenticated LFS object and checkpoint transfers.

* `GET /v1/git/grants/{attempt}/workspaces/lfs/{repository}/{sha256}/object?binding_generation=N&checkout_head=H&size=S`
  returns raw bytes with `aq-source-sha256` and `aq-source-size`. The client
  accepts the body only after clean EOF and independent size and digest
  verification.
* `POST /v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint` takes
  `{"operation_id":...,"binding_generation":N,"base":B,"head":H}` and returns
  `{"missing":[{"sha256":...,"size":S}]}` for a writable candidate range.
* `PUT /v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint/{sha256}?operation_id=O&binding_generation=N&base=B&head=H&size=S`
  takes one raw object and returns `{"sha256":...,"size":S}` after verification.
  After interruption the client repeats the missing-object request using
  the same operation and range before sending bytes again.

A pushed LFS sibling includes `checkpoint_operation_id` on the existing
workspace result document. The server verifies that sibling's range before
recording its result head for resume.

## Restart-safe checkpoint custody (Git LFS L9)

The native worker retains the LFS range before it pushes the task ref, so
the central ref need not have advanced to negotiate or upload. A range
`base..head` is admissible when `head` is the task ref's current value, or
the exact checkpoint of a retained source transfer (the staged candidate
imported through `artifact.import`) of the same attempt, node, repository and
binding generation. Its import operation is recorded on the receipt as the
staged candidate, bound to the original checkpoint operation and independent
of the terminal report ID. `base` is the admitted descriptor's checkout, or
for a plain primary branch (a first LFS addition) the frozen primary source's
start: the prepared return, the existing task branch lease, or the base of its
live Git grant. A read-only source, including a pinned child, never names a
range: only its own writable grant can. Cancellation, revocation or an expired
grant refuses every exchange.

* `source.lfs_checkpoint` now also returns `objects`: every LFS object
  (`sha256`, `size`) named by the tree of any commit of the range, reverted
  intermediate revisions included. `missing` must be a subset. A reply
  without `objects`, with duplicates or with a missing object outside
  `objects` is refused.
* A checkpoint upload whose object the peer already holds verified (a replay
  after a lost response) returns the verified pair without reading or
  committing bytes again. An object outside the range is refused.
* When the peer reports nothing missing, the server records one receipt per
  checkpoint operation (`lfs_source_receipts`, `lfs_source_objects`) with the
  repository ID, binding generation, task ref, base, head, staged candidate
  and the complete object list. A replay returns the same receipt; another
  range under the same operation is refused. A restart after the peer
  committed the last object and before the receipt converges on the next
  missing-object request, upload replay or acknowledgement.
* A pushed result is acknowledged only after the peer again reports nothing
  missing for the receipt's exact range (found by range, whatever the report
  and operation IDs). A missing, corrupt, unauthorized or wrong-generation
  object refuses with repository, generation, range, SHA-256, size and the
  checkpoint operation, and keeps the receipt and pushed work. An ordinary
  primary result without an LFS receipt keeps its legacy path and makes no
  LFS exchange.
<<<<<<< HEAD
=======
* `source.lfs_checkpoint` may add `failures`: `sha256`, `size` and `cause`
  (`corrupt` when the central copy failed size or SHA-256 verification,
  `denied` when the repository's central credential profile may not read
  it) for objects that are also in `missing`. Any other missing object is
  `missing`. A cause outside `missing`, or a duplicate, is refused. A
  `binding_generation_mismatch` refusal of any checkpoint exchange becomes a
  named refusal: the repository's central binding moved past the range's
  generation. The refusal text names the cause and the next action.
* A cancelled (or released) attempt's terminal report whose LFS gate refuses
  gets the existing terminal `execution cancelled` answer, so the worker
  stops retrying; nothing is acknowledged and the task ref keeps the work.
* `source.lfs_object` may carry `checkpoint` (the scope of a retained
  checkpoint receipt) instead of `descriptor`; the header echoes it. The
  object route serves an object outside the checkout's manifest only when an
  unreleased checkpoint receipt of the same task, repository and generation
  names it for a range whose head is the checkout or one of its ancestors.
  A successor therefore checks out any retained revision, a reverted
  intermediate one included, from central custody without the first worker
  or the upstream.
>>>>>>> refs/remotes/central/main
* Before acknowledging the parent, every inventory its plan admitted (base,
  read-only siblings and pinned children) is reauthorized, checked with
  `source.lfs_check` and recorded as an inventory receipt per exact manifest.
* `source.lfs_release` takes `{"objects":[...]}` with an `operation_id` in the
  envelope and returns `{"released":[...]}` echoing the objects. The source
  retention sweep finishes a task's receipts when the whole task passes its
  maximum age, then releases only objects that no unreleased receipt in that
  repository names. The release is recorded as `releasing` before the call and
  replayed with the same operation until confirmed. A receipt observed before
  a release began or finished is refused, so the worker repeats the
  missing-object request and uploads again.

<<<<<<< HEAD
=======
## Backup custody (Git LFS L9)

A backup that references a source keeps the central LFS bytes it needs.
Owner routes (`RequireOwner`, JSON):

* `POST /api/source-retention/lfs-backups` with
  `{"operation_id","backup_id","task_id","expires_at_ms"}` captures every
  current custody receipt of the task: checkpoint ranges and inventories,
  read-only and pinned-child sources included. The peer first confirms the
  exact source (range coverage or `source.lfs_check`); a receipt any of
  whose objects began or finished a release after that is refused, as for a
  new receipt. The reply lists each reference (receipt, kind, repository,
  generation, range or manifest, objects). The same operation replays; a
  different request under it, or a second capture of the same backup and
  task, is refused. `lfs_backup_references` records one row per receipt.
* `POST /api/source-retention/lfs-backups/{backup}/restore` rechecks each
  live reference with the peer and reads every object back (inventories by
  descriptor, ranges by `checkpoint` scope), verifying size and SHA-256
  independently. A missing, corrupt or denied object refuses with the
  backup, receipt, repository, generation, source and object.
* `POST /api/source-retention/lfs-backups/{backup}/release` releases its
  references.

The release sweep treats an object as held while a receipt naming it is
unreleased or has a live backup reference, so bytes survive the task's own
release and every other consumer's. References expire at `expires_at_ms`
(the sweep marks them released first); when the final reference ends, the
next sweep releases the bytes once. Inventory receipts now record
`manifest_size` so a restore names the exact manifest again.

>>>>>>> refs/remotes/central/main
Executable peer and worker examples are in `lfs-checkpoint-peer.json`.
`aq-delivery` `offer_source::lfs::tests` sends the socket requests through the
client and replays the replies. `it_native`
`native_offers::git_grant::source_inventories::lfs_checkpoints` runs the HTTP
exchange against a disposable Git repository with
`design/.gitattributes` (`*.bin filter=lfs diff=lfs merge=lfs -text`) and
`design/brand logo.bin`, a revision 2 that is reverted, crash injection
before and after central acceptance and persistence, staged candidates, a
first LFS addition on a plain branch, shared-object release and cancellation.
<<<<<<< HEAD
=======
`lfs_recovery` drives the actual terminal result owner
(`results::record_pushed`) after the worker's own order (retain, push, stop,
report): missing, corrupt, denied and wrong-generation refusals of the
reverted intermediate object, database crashes before receipt and result
persistence with lost responses, cancelled, ordinary and read-only results,
a read-only secondary asset refused as a parent edit, retained-revision
reads by a successor with the upstream offline, and backup capture, restore
and final expiry.
>>>>>>> refs/remotes/central/main

`workspaces::extensions::tests` pins issue/resume JSON, independent capabilities,
substitution rejection, large inventories, chunked transfer, and disposable Git
history. It constructs LFS pointer blobs directly and checks the asset bytes
with `sha256sum`. When Git LFS is installed, the same test checks its clean
filter output against those pointers. The native
initial-grant source inventory tests run publication, preparation, authenticated
transfer, checkpoint upload, return replanning and renewal over disposable PostgreSQL state. Existing hosted-workspace
and workspace handoff tests cover services and ordinary sibling views. Protected
CI discovers these tests in the existing library and `it_native` binaries; the
feature configuration also runs the hosted-environment cases. Actual multi-service
worker launch/decoding is owned by the separate worker task.

## Registered aq-git reads and retention (Git LFS L9a)

The pinned aq-git service (`vendor/git-candidate.json`, revision
`71a9f7bd3edf807403d548492361b75c4c70a89e`) does not implement
`source.lfs_manifest`, `source.lfs_check`, `source.lfs_object` or
`source.lfs_release`. When its capabilities advertise
`git.historical_child_retention: "authorized_commit_v1"`, the server reads and
retains LFS assets with registered commands only:

* Manifest: `lfs.inventory` `{commit}` for the exact revision. The server
  checks repository ID, binding generation and commit, recomputes
  `inventory_sha256` over the canonical inventory, and maps the entries to
  the scoped AQ manifest below. A plan records the inventory digest and the
  live retention handle the source was admitted under (`asset_scopes`).
* Object: `lfs.read` `{commit,inventory_sha256,source:{kind:"retention",
  retention_handle},sha256,size,attempt_id?}` on the command socket. aq-git
  verifies handle, revision, inventory digest, SHA-256, size and the durable
  object before its header; the header echoes `repository_id`,
  `binding_generation`, `commit`, `inventory_sha256`, `sha256`, `size`,
  `encoding: "raw"` and `attempt_id`, and exactly `size` raw bytes follow.
  The server checks every echoed field and verifies length, SHA-256 and clean
  EOF itself before releasing the final chunk. An object outside the exact
  revision's manifest is refused (403); the legacy retained-range read is
  not used with a registered service.
* Backup capture: for each inventory receipt, `repo.show` supplies the
  repository identity and `repo.retain_commit` `{repository_identity,commit,
  retention_handle}` pins the exact revision under a new handle covered by
  the consumer's live handle. The operation (and handle) ID is derived from
  the capture operation and receipt, so a replay asks for the same handle.
  The handle is recorded on the reference (`pin_handle`, migration 0319).
  Every object is then opened under it with `lfs.read`. A checkpoint-range
  receipt has no registered handle and is refused with an actionable message.
* Backup restore reads every object back under the reference's own handle
  and verifies length, SHA-256 and EOF independently.
* Release sweep: after expiry, ended references' handles are released with
  `retention.inspect` and `retention.release` (an already released handle is
  the same outcome) and recorded in `pin_released_at_ms`. A batch of objects
  no receipt or live reference holds is then confirmed with `maintenance`
  `{kind:"lfs"}` under the batch's recorded operation ID: aq-git deletes the
  bytes no live handle covers and keeps bytes another consumer's handle
  still covers. A failed call leaves the batch `releasing` and the next pass
  repeats it.

A peer that does not advertise the registered protocol keeps the legacy
`source.lfs_*` exchanges above. The checkpoint write path with the registered
service is the verified candidate exchange below (Git LFS L9b); the legacy
`source.lfs_checkpoint` and `source.lfs_checkpoint_put` exchanges remain only
for a peer that does not advertise it.

### Worker read contract

The canonical worker contract is the existing authenticated
`/v1/git/grants/{attempt}/workspaces/lfs/{repository}` prefix.
`lfs-workspace-read.json` holds executable examples with request headers and
exact response bytes for the `design/brand logo.bin` fixture:

* `GET /{manifest_sha256}` returns `content-type: application/json`,
  `cache-control: no-store` and the exact hashed manifest bytes: compact JSON
  `{"repository_id","binding_generation","checkout_head","entries":[{"path",
  "mode","blob_oid","sha256","size"}]}` in that field order. `checkout_head`
  is the granted commit. The bytes hash to the descriptor's
  `manifest_sha256` and have its `manifest_size`.
* `GET /{sha256}/object?binding_generation=N&checkout_head=H&size=S` streams
  the raw object with `content-type: application/octet-stream`,
  `cache-control: no-store`, `aq-source-sha256` and `aq-source-size`.
* Every request rechecks the node, the attempt's current grant, the plan and
  the retention handle, also when the worker already holds the bytes. A
  different generation, revision, size, object, manifest digest, repository
  or attempt is 403; no credential is 401. A corrupt or short central object
  is refused before any byte; an interrupted stream ends without clean EOF.

Changes against the previously shipped worker (`vendor/aq-worker-source.tar.gz`):
the worker posted `manifest`, `authorize` and `object` to
`/v1/worker/profiled/source/{attempt}/lfs/{member}` and decoded an
entries-only manifest with unknown fields denied. The server has never served
those routes. The worker must use the GET routes above and accept the scoped
manifest, checking `repository_id`, `binding_generation` and `checkout_head`
against its descriptor. The previously documented routes and bytes are
unchanged. `extensions::tests::lfs_workspace_read_examples_are_the_server_bytes`
checks the examples against the server's types locally;
`it_native` `actual_git::lfs_assets` compares the live responses of the pinned
aq-git with them in protected CI (`tests/check-child-source-custody.sh`).

## Verified checkpoint exchange (Git LFS L9b)

When aq-git's capabilities advertise `git.lfs.source_exchange:
"verified_range_v1"`, a writable LFS range is staged as a Git bundle before
any missing-object negotiation, so the worker never needs prior retention of
a candidate it has not pushed. The routes stay under the existing
authenticated `/v1/git/grants/{attempt}/workspaces/lfs/{repository}` prefix
and keep the existing JSON shapes; one route is new. A range is
`{operation_id, binding_generation, base, head}`: the checkpoint operation
UUID, the binding generation, and the hex commit IDs. Authority is the one
described for L9 above (the primary's admitted or plain-branch start, or a
writable sibling's own grant; never a read-only source or pinned child), and
it is rechecked after every transfer.

1. `PUT /checkpoint/bundle?operation_id=O&binding_generation=N&base=B&head=H&transfer_id=T&size=S&sha256=D`
   with the raw bundle as the body. The bundle is a v2 Git bundle that
   advertises exactly `refs/aq-git/transfers/{T}` at `H` and has `B` among
   its prerequisites (for example `git bundle create f refs/aq-git/transfers/T ^B`).
   `T` is stable per repository and checkpoint. The server checks the size
   and SHA-256 of the body and the header, writes the artifact manifest from
   its own state (repository ID and identity, binding generation, range,
   prerequisites, transfer, bundle size and digest, the node as producer)
   and publishes manifest and bundle under aq-git's private
   `artifacts/incoming/<artifact_handle>`. The reply echoes the request
   fields. A replay, or a concurrent identical request, returns the same
   reply without reading the body again. A different range, transfer or
   bundle under the same checkpoint operation and repository, or a transfer
   ID already used elsewhere, is 409. Staging conveys no permission to
   publish.
2. `POST /checkpoint` with the range as JSON returns `{"missing":[{"sha256","size"}]}`.
   The server asks aq-git's `POST /<repository>/aq-lfs/candidate`
   (`{artifact_handle, source}`) to import the staged artifact. aq-git
   verifies the bundle and every revision of the range, the base and reverted
   intermediate commits included. Its 409 `lfs_object_unavailable` lists the
   missing objects; the server checks the attempt, repository, generation,
   operation, base and source it echoes. Without a staged bundle the request
   is 409.
3. `PUT /checkpoint/{sha256}?operation_id=O&binding_generation=N&base=B&head=H&size=S`
   streams one raw object to aq-git's `PUT /<repository>/aq-lfs/objects/<sha256>`
   (`AQ-LFS-Source: H`, `AQ-LFS-Size: S`). The reply is `{"sha256","size"}`
   once aq-git confirmed the exact scope, size and SHA-256 and the server's
   own count and digest of the body agree. A short, long or corrupt body is
   400 and installs nothing; an object outside the range is 403.
4. The worker repeats `POST /checkpoint` until `missing` is empty. aq-git
   then returns its import receipt (transfer retention handle, and for a
   range with LFS objects the coverage `{coverage_sha256, revisions,
   objects}`). The server records it on the import and records the L9
   custody receipt in the same transaction (objects: every object aq-git
   listed during the exchange plus the objects of the accepted head; aq-git's
   transfer retention holds the complete coverage). A replay returns
   `{"missing":[]}` from the recorded import. The incoming artifact is then
   removed; the retention sweep repeats a failed removal and removes the
   staging of attempts that ended without acceptance after the incomplete
   transfer TTL.
5. The worker pushes the accepted head with the existing protected task ref
   push (or try ref, or a writable sibling's own task ref). The grant proxy
   reads the update's new commit and, when an accepted import of this
   attempt names exactly that commit, task ref and try ref, forwards the push
   with that import's `AQ-Operation`, `AQ-Attempt`, `AQ-Binding-Generation`
   and its base as `AQ-Base`. aq-git's hook then admits exactly that commit.
   Any other push keeps its per-request operation; aq-git refuses it if the
   range uses LFS.
6. The terminal result (primary) or the workspace result (sibling, with the
   top-level `checkpoint_operation_id` beside `workspaces`) is acknowledged
   only when an accepted import of exactly that range and operation and its
   custody receipt exist. Otherwise the refusal names the repository,
   generation, range and operation and the next action.

Every exchange of one import carries the same scope to aq-git: the import
operation as `AQ-Operation`, `AQ-Attempt`, `AQ-Binding-Generation`, the range
base as `AQ-Base`, the task ref and, for a primary with `environment_try`,
the attempt's try ref. The import operation is created once per attempt,
checkpoint operation and repository and recorded with the transfer, artifact
handle, bundle size and digest (`lfs_checkpoint_imports`, migration 0334), so
a restart, a lost reply or a concurrent identical request resumes the same
aq-git operation instead of starting another. Writable siblings that share
one checkpoint operation get one import each, isolated by repository.

`lfs-checkpoint-exchange.json` holds the deterministic request and response
examples for both sides: staging, missing, upload, completion, replay, the
scoped push headers and a sibling result with `checkpoint_operation_id`.
`extensions::checkpoint::exchange::tests` checks them against the server's
types and its bundle header rules. `it_native`
`native_offers::git_grant::source_inventories::lfs_exchange` runs the routes
over PostgreSQL against a scripted socket peer for faults (wrong authority,
digest, generation and range, read-only origin, restart, lost reply,
concurrent replay and sibling isolation); that peer is not evidence of wire
compatibility. `actual_git::lfs_assets::checkpoint` runs the exchange, the
refusals, an aq-git restart, a lost candidate reply, the scoped push and a
clean client's offline restore of both revisions (Git history through the
node's endpoint, asset bytes from central custody under the transfer)
against the pinned aq-git and Git LFS in protected CI
(`tests/check-child-source-custody.sh`).

The retention sweep releases aq-git's transfer handle (`retention.release`
of the transfer ID) once the checkpoint's custody receipt has finished and
no live backup reference names it, and records `handle_released_at_ms`.
A task branch that still points at the accepted head keeps its own LFS
bytes in aq-git.

Owner backups (`POST /api/source-retention/lfs-backups`, unchanged) capture
the custody receipt of an accepted range too. Its reference holds the
import's transfer handle instead of creating its own: the sweep above keeps
the handle while a live reference names the receipt, so the backup still
restores after the receipt finished and every other consumer went. Capture
and restore walk the range in aq-git (`inspect` for parents, `contains` to
stop at the base's history, `lfs.inventory` per revision) until each
receipt object is named by a revision, and read it with `lfs.read` under the
transfer handle at that revision; restore verifies size and SHA-256 of the
bytes independently. The reverted intermediate revision is restored this
way. The capture transaction locks the receipt and the import, so a receipt
that finishes, or a transfer that is released, while the capture runs is
refused, never referenced. A replay of the capture operation, or a
concurrent identical request, returns the recorded references; the same
operation with another request, or the same backup and task under another
operation, is 409. A capture interrupted before its references commit
created nothing in aq-git and is retried as is. A checkpoint receipt
without an accepted L9b import (the legacy exchange) is still refused with
an actionable message. Once the final reference ends, the next sweep
releases the transfer handle.

## Cold start from the upstream (Git LFS L9d)

`repo.sync` and `repo.retain_ref` bring Git objects and pointers only, and
aq-git `artifact.export` refuses a revision whose tracked objects are not in
central custody. Before the first export of a revision and before a grant
binds reads to a handle, the server runs one shared preparation
(`extensions::registered::prepare`) against the registered command socket:

1. `capabilities`: a peer without the registered protocol is unchanged.
2. `repo.show`: the binding generation must match; `no_attributes_v1` stops
   here.
3. `lfs.inventory` `{commit}` gives `inventory_sha256` and the objects. An
   ordinary revision (no tracked objects) stops here: no Git LFS request.
4. Local custody first: `lfs.fetch` `{commit,inventory_sha256,source:{kind:
   "retention",retention_handle}}` under the consumer's live handle, which
   holds the exact commit. Present and verified objects need nothing more, so
   offline, resumed and unpublished checkpoint work never contacts the
   upstream.
5. Only when objects are missing or corrupt and the consumer has upstream
   authority: `repo.observation` `{refs:[ref]}` resolves the latest completed
   observation of that allowed ref in the current generation, including one a
   coalesced sync completed for another caller. Then `lfs.fetch`
   `{commit,inventory_sha256,source:{kind:"observation",observation_id,ref}}`.
   aq-git checks that the ref is allowed and that the commit is the observed
   head or its ancestor, loads the binding's HTTPS credential and runs the
   official client for the missing objects only. No upstream locator or
   credential reaches AQ or a worker.

Upstream authority by consumer: the primary export uses the source's
configured named ref (an immutable, handoff, retained or leased source is
local custody only); a read-only sibling and a mapped direct child use the
ref AQ follows for that project (its latest `profiled_main_syncs` reference,
else its configured named ref). A retention handle, task ref or operation ID
never selects an upstream.

Each `lfs.fetch` operation ID is UUIDv5 of the consumer's operation (export,
child pin or grant scope handle) and the exact request parameters, and the
fetch uses the transfer deadline (`git_deadline_ms`). aq-git leaves
`lfs_object_unavailable`, `lfs_object_corrupt`, `lfs_credentials_unavailable`,
`lfs_grant_revoked` and `lfs_remote_denied` pending, so a later poll or a
restart repeats the same operation after repair and never starts a second
transfer for the same observation. aq-git installs each object only after
verifying its length and SHA-256: a failure leaves no partial bytes, no
export and no grant. The receipt must echo repository, generation, commit,
inventory digest and the object and byte counts.

A refusal is the task's recorded `workspace_source_unavailable` reason,
naming repository, generation, revision, the ref and the exact aq-git code,
for example `... revision R: Git LFS objects unavailable via refs/heads/main
(lfs_object_unavailable): the authorized upstream does not provide every
tracked object. Next: ...`. Only that task is skipped; the poll continues.

The worker contract above is unchanged. `it_native`
`actual_git::lfs_cold_start` runs this against the pinned aq-git, Git LFS
3.8.1 and aq-git's own loopback HTTPS Git LFS fixture in protected CI.

## Direct child mounts (Git submodules M7)

Children are decided by the server, not by the peer. `source_inventory_v1`
reports facts of the exact commit only:

* `submodules[]`: every mode-160000 entry as `submodule_v1` (`path`,
  `gitlink_oid`, `modules_blob_oid`, parent identity). `repository_id` and
  `binding_generation` are now optional peer statements; when present they
  must agree with the server's mapping.
* optional `modules_v1`: `{"blob_oid","text"}`, the committed `.gitmodules`
  (at most 16 KiB). The server checks the Git blob SHA-1 of `text` against
  `blob_oid` and every gitlink's `modules_blob_oid`, then parses it itself.
* optional `path_conflicts[]`: non-directory tree entries (for example
  symlinks) on a declared path or its ancestors.

An owner maps a literal parent path and the reviewed declaration identity
(SHA-256 of the canonical `{name, path, keys}`, URL included) to a registered
child project, repository and binding generation:
`POST /api/projects/{parent}/submodules`, listed by `GET`, revoked by
`DELETE /api/projects/{parent}/submodules/{mapping}`, and validated against
one exact parent commit by `POST /api/projects/{parent}/submodules/check`
(each declared path, its declaration identity, mapping and outcome). A mapping
requires the child binding's standing `workspace.share.read` (or `write`) for
the parent; no per-run request or question is created. A declared URL or
`update` setting never authorizes anything and is never run.

Source preparation (offer assembly) resolves every declared gitlink of the
selected parent commit. Each mapped child becomes one standing approved
read-only task source pinned at the gitlink (`task_workspace_submodule_sources`
records its mapping), so the existing fence, grant list, bundle transfer and
resume paths serve it. A change to those rows makes the next poll replan
(`workspace_expansion_offer_scope_changed`). Refusals happen before any
checkout and are recorded as the task's offer refusal `submodule_source` with
`cause` (`submodule_unregistered`, `submodule_unauthorized`,
`submodule_revision_unavailable`, `submodule_layout_unsupported`,
`submodule_metadata_changed`), `path`, `required_oid`, `source`, `service`
and `action`; an unchanged refusal is not recorded again, so its
`recorded_at_ms` is the last change. Mapping changes clear these refusals and
the node skip memory so waiting work is assessed again on the next poll; the
skip memory otherwise expires after 25 s.

Revocation: removing a mapping removes its standing task sources in the same
transaction. A changed child binding (share removed, disabled, rebound) no
longer matches the pinned revision, so the live grant list, initial grant and
renewal refuse, and the next assignment prunes and re-derives the source from
current authority.

Return with `update_from_main`: when the lease's inventory does not cover
main's (a new or moved gitlink, changed declarations, a new LFS rule, or LFS
entries the lease lacks), the plan carries a fence-only `merge_v1` guard. The
primary Git grant is still served so the node can merge and keep the candidate
on the task branch, but the workspace grant, initial grant and renewal refuse,
so the stale plan never launches. The next assignment starts from the
candidate the server reads from aq-git itself and plans its exact inventory.
When the task ref or main is classified at assignment, `source.prepare_return`
(above) merges centrally first and the grant no longer asks the node to merge,
so `merge_v1` only guards a main that moved between observation and assignment.

`workspaces::submodules::tests` cover parsing, identity, layout refusals and
a disposable Git parent pinning child A while child main moves to B.
`native_offers::git_grant::submodule_mappings` covers six mappings, distinct
refusals, recheck after mapping, revocation and the merge guard over
PostgreSQL. A real worker merging main and pushing the candidate is covered
by the worker task and the repository's automated checks, not here.

## Scheduling and disk accounting (Git workspaces X5)

Offer assembly derives source needs from the actual primary (or prepared
return) commit and every additional source before selection. Only
environments whose current and qualified harness advertise every needed
feature are candidates; a linked child with assets needs both `lfs_v1` and
`submodule_v1`. A worker that lacks a feature, or whose admitted runtime no
longer advertises it, records `workspace_source_unavailable` naming the
missing capability, the responsible party (worker runtime and environment
qualification), the next action and the automatic recheck. It does not stop
other work: ordinary tasks stay eligible on that worker. An unchanged wait is
not recorded again (`recorded_at_ms` is the last change) and creates no
attempt. When the worker comes back with its features, or with more disk,
the same task is offered once.

Disk is counted once. Placement compares the slot's available disk with the
source bundle plus the plan's supplemental LFS bytes (one cached copy per
object and source, plus each checkout path). A short slot records
`slot_resources_short` with the required and available bytes. The negotiated
preparation hold (`ResourceHold.source_disk_bytes`) carries only the policy's
base source reservation. The worker journal accounts for supplemental
checkout and cache bytes during hydration, so a worker with exactly the
placement need accepts the plan the scheduler selected, cold or warm.

`native_offers::git_grant::source_inventories::scheduler_matrix` runs the
ordinary, asset-only (primary without siblings), linked-only and combined
cases on compatible, legacy, stale and low-space nodes, an unrelated task
beside a waiting one, and resumption after capability or space returns,
including when the capability change fires no wake and the server restarts
(new store, no in-process skip memory): the durable wait is rechecked on the
next poll and the same task is placed once.
`source_inventories::disk_accounting` places a nonempty inventory at exactly
its need and accepts the actual v2 hold before and after hydration.

## Child-first pin updates (Git submodules M9)

A parent task may update one mapped child's pin only from the verified
delivery of a writable child task that blocks it. The structured request is
recorded with the parent task; creating it authorizes nothing.

Executable flow (owner API; `$AQ` is the server, `$P` the parent project,
`$C` the child project, `$PT`/`$CT` the parent and child tasks):

```sh
# 1. The child task and the parent task already exist (task.create). The real
#    Graph dependency makes the child block the parent:
curl -X POST "$AQ/api/human/projects/$P/tasks/$PT/cross-project-dependencies" \
  -H 'X-AQ-Request: 1' -H 'content-type: application/json' \
  -d '{"operation_id":"<uuid>","expected_version":"<parent version>","blocker_project_id":"'$C'","blocker_id":"'$CT'"}'
# 2. The parent carries the structured pin update (idempotent by operation_id):
curl -X POST "$AQ/api/projects/$P/submodules/pin-updates" \
  -H 'X-AQ-Request: 1' -H 'content-type: application/json' \
  -d '{"operation_id":"<uuid>","parent_task_id":"'$PT'","child_task_id":"'$CT'",
       "path":"deps/shared","old_oid":"<A>","modules_blob_oid":"<.gitmodules blob>",
       "declaration_sha256":"<from POST /api/projects/$P/submodules/check>",
       "child_repository_id":"<child repository>","child_binding_generation":1}'
# 3. Inspect it: authorization (delivered_oid, delivery_receipt_id) and the
#    latest refusal with cause, source, service, action and refused_at_ms.
curl "$AQ/api/projects/$P/submodules/pin-updates/$PT"
# Withdraw (also invalidates any sealed plan that still names it):
curl -X DELETE "$AQ/api/projects/$P/submodules/pin-updates/$PT" -H 'X-AQ-Request: 1'
```

The path must be mapped (M7) with the same reviewed declaration and child
binding, and the child binding must still share read access with the parent.
`submodule_pin_updates` keeps one request per parent task; the request and,
once written, its authorization are immutable.

Source preparation of the parent decides at every poll, before any checkout:

* The parent's Graph Context must hold a live `blocks` edge from the child
  task, which must be `completed`; otherwise `submodule_pin_pending`.
* Completion alone never authorizes a commit. AQ reads only its own delivery
  evidence for exactly the child task, project, repository and generation:
  `delivery_merge_evidence.merge_sha` (a merge or squash, distinct from the
  task tip) or `independent_delivery_decisions.delivered_head`. Receipts of
  other tasks, repositories or generations are ignored (and named in the
  refusal). Several delivered commits are ambiguous. The commit must exist in
  the child repository and be contained in its protected main (`ref.show`,
  then `contains` with `strict_commit_ancestry_v1`). Otherwise
  `submodule_delivery_unverified`; AQ rechecks a delayed receipt on the next
  poll, never spends an attempt and never guesses the task tip.
* The parent commit must still record the expected old pin A
  (`submodule_pin_conflict` for a stale request or conflicting main movement),
  with the same `.gitmodules` blob and reviewed declaration
  (`submodule_metadata_changed`) and child binding (`submodule_unauthorized`).
  A parent that already records C is ordinary work at C.

These refusals use the existing `submodule_source` offer refusal and are also
stored on the request (`refusal`, `refused_at_ms`); an unchanged refusal is
not recorded again. The first verified receipt is written once by
compare-and-set (`delivered_oid`, `delivery_receipt_id`, `delivery_source`,
`authorized_at_ms`).

An authorized transition mounts the child source at C while `submodule_v1`
still names the gitlink A (`task_workspace_submodule_sources.delivered_oid`).
The parent commit retains both A (`source_child_dependencies.role =
'gitlink'`) and C (`'delivered'`); the child bundle served is C's. The plan
seals the authorization and `GET /v1/git/grants/{attempt}/workspaces` serves
it as top-level `submodule_pin_update_v1`:

```json
{"schema_version":1,"operation":"submodule.pin_update","operation_id":"…",
 "attempt_id":"…","parent_binding_generation":1,
 "payload":{"parent_repository_id":"…","parent_commit":"<parent head>",
   "modules_blob_oid":"…","path":"deps/shared","old_oid":"<A>",
   "child_repository_id":"…","child_binding_generation":1,
   "delivered_oid":"<C>","delivery_receipt_id":"…"}}
```

Every peer must agree on all nine payload fields. `submodule-pin-update.json`
holds the positive fixture and an identical-looking envelope with an untrusted
receipt; only the former agrees with AQ's sealed authorization. Every fence
(grant list, initial grant, renewal, child bundle) rechecks the stored
request, authorization and receipt, the parent head, the mapping and the
share. A withdrawn or changed request makes the sealed plan stale. The
trusted worker (aq-node-git `pin_update`) applies
`update-index --cacheinfo 160000,<C>,<path>` itself, journals both source
receipts and replays an interrupted update once against the actual old pin.

Result and final checks: when the plan has children, an acknowledged parent
result may change a gitlink only by adopting protected main's own value. A
pushed source never carries a pin change, not even the sealed A -> C (aq-git's
Git HTTP `pre-receive`, `artifact.import`, checkpoints and try refs refuse it
too). Any pin edit (including adding or removing a gitlink) refuses the
result with the path, both values and the next action, and keeps the pushed
task branch.

Publication (M9b): before a successful result of a parent whose plan sealed a
transition is recorded, AQ issues aq-git `candidate.create` with the sealed
parent commit as `base`, the unchanged-pin transport source (the confirmed
pushed head or retained source, retained under a deterministic operation; no
source for a pin-only update) and one `pin_update`. Its
`delivery_receipt_id` is the child's completed `repo.retain_commit`
operation for C: the active `source_child_pins.pin_id` of the parent commit's
`delivered` dependency, rechecked as held in aq-git. The protected delivery
evidence stays the separate proof stored in `submodule_pin_updates`. The
candidate operation is deterministic for the authorization, parent commit and
source, so a lost answer, a restart or a parent retry with the same source
replays one candidate. `submodule_pin_candidates` keeps both identities (the
transport source and the checked candidate). The candidate must record exactly
C at the path, keep `.gitmodules` and every other pin of the source, and
contain the source. A delivery result's `delivery_pushed_results.head` is
the candidate, so `branch.publish` publishes that candidate (`publish` with
its `candidate_id`), and the pull request, checks and settlement bind to it.
The central automatic candidate path freezes the same transition, rebuilt
for a moved base only while that base still records A with the reviewed
metadata. Refusals (`pin_update_denied`, `pin_conflict`, `binding_conflict`,
revoked share, released child receipt) record evidence on the request and
keep the work.
Before automatic publication of a parent with a pin update, the final
candidate is checked against the protected main it applies to: rights and
the receipt are current, main still records A (or C), and the candidate
records exactly C with unchanged metadata. Otherwise the result is held,
never published, and the evidence is recorded on the request. AQ never
publishes the child from the parent task.

`workspaces::submodules::pin_update::tests` pin the envelope fixture, the
gitlink judgement and the blocker reading. `native_offers::git_grant::
submodule_pin_updates` runs the flow over PostgreSQL with a real disposable
child repository (A, child main B, task tip T squash-delivered as C, later
main E): pending and unverified refusals, unrelated receipts, exactly one
authorization, the served envelope and mount at C, both retained pins,
stale, untrusted, guessed-tip, metadata and revocation refusals, and
withdrawal. `native_initial_grant::published::actual_git::pin_candidate`
(explicitly selected by `tests/check-child-source-custody.sh` against the
pinned aq-git) runs a real offer, refused and accepted Git HTTP pushes,
pin-plus-edit and pin-only candidates, replay, interrupted creation, parent
retry, a real Started/Stopped/result report whose recorded delivery head and
retained-publication identity are the candidate, task-branch and automatic
publication, a moved main, and aq-git's
refusals of stale, wrong-path, altered-metadata, unrelated, wrong-generation,
task-tip and released receipts. Real worker execution and a real forge merge
are covered by their owning repositories' checks.
