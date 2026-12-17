# Workspace source inventories (server wire contract)

The X2 tests use local recorded peers. No live aq-git, worker decoder, LFS
producer, or scheduler implementation is claimed. The independent capability
IDs are `lfs_v1` and `submodule_v1`, each at version 1. Both the admitted and
qualified runtime and the selected environment's current and qualified harness
must advertise the affected capability. Ordinary sources require neither.
The shared legacy protocol has a closed required-capability allowlist. These
source IDs therefore remain optional runtime/environment advertisements; server
registration validation recognizes them separately, and source requirements are
sealed in the workspace fence rather than added to legacy offer documents.
A missing or stale source advertisement can still register for ordinary work.

Assumed peer messages, carried in the existing protocol-version-1 command
socket envelope with repository ID and expected binding generation:

* `inspect`, params `{"oid":{"algorithm":"sha1","hex":"<commit>"}}`.
  Its existing result keeps `oid` and `tree`. Optional `source_inventory_v1`
  contains `repository_id`, `binding_generation`, `checkout_head`, optional
  `lfs_v1`, and a complete `submodules` array (empty for no children).
  A child contains `repository_id`, `binding_generation`, and `submodule_v1`.
  The latter has `parent_repository_id`, `parent_commit`, `modules_blob_oid`,
  `path`, and `gitlink_oid`. The trusted peer must derive these from the exact
  commit's tree and committed `.gitmodules`, resolving only registered children.
  Missing inventory is legacy ordinary Git; null or malformed inventory refuses.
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

`workspaces::extensions::tests` pins issue/resume JSON, independent capabilities,
substitution rejection, large inventories, chunked transfer, and disposable Git
history. It constructs LFS pointer blobs directly (git-lfs is unavailable in the
sandbox), comparing the asset bytes with `sha256sum` independently. The native
initial-grant source inventory tests run publication, preparation, authenticated
transfer and renewal over disposable PostgreSQL state. Existing hosted-workspace
and workspace handoff tests cover services and ordinary sibling views. Protected
CI discovers these tests in the existing library and `it_native` binaries; the
feature configuration also runs the hosted-environment cases. Actual multi-service
worker launch/decoding is owned by the separate worker task.
