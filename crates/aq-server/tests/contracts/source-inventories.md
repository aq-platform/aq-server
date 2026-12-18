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

`workspaces::submodules::tests` cover parsing, identity, layout refusals and
a disposable Git parent pinning child A while child main moves to B.
`native_offers::git_grant::submodule_mappings` covers six mappings, distinct
refusals, recheck after mapping, revocation and the merge guard over
PostgreSQL. A real worker merging main and pushing the candidate is covered
by the worker task and the repository's automated checks, not here.
