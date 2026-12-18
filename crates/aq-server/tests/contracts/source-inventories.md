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
A child keeps its reviewed read or write access. Its gitlink must match the exact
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
