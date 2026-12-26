# LFS delivery scenario with official clients (L11, client and remote part)

`scripts/lfs-delivery-scenario.py` runs Git LFS editing, offline recovery,
shared-cache, failure and returned-review cases. It uses the official `git`
and pinned `git-lfs` clients against `scripts/lfs_delivery_remote.py`, a
disposable authenticated smart-HTTP and Git LFS remote on loopback. Its runner
is X7's `handoff_scenarios.Runner`: the selection must be explicit and
nonempty, `--require-all` refuses a partial selection, a missing client fails
preflight before any case runs, a case with no assertions fails, every
teardown runs, and the evidence is sanitized. The run also fails if any
credential the remotes issued appears in `evidence.json`.

**This is client and remote evidence only.** It does not run the AQ server, the
packaged worker, central aq-git, delivery playbooks or a forge. Publication,
the settlement journal and the build gate are fixture models of the
protected-delivery contract; they are not the AQ implementations.

The asset fixture is shared with L9e (`scripts/lfs_custody_fixture.py`):
`design/.gitattributes` holds `*.bin filter=lfs diff=lfs merge=lfs -text`, and
`design/brand logo.bin` holds `bytes(range(256)) * 4096`. Revision 2 appends
`b'revision 2'` and a separate commit reverts it. Every checkout compares the
materialized file with its independent SHA-256 and length, and the raw Git
blob (`git cat-file blob`) with the independently built pointer.

## Running it

```sh
python3 scripts/test-lfs-delivery.py                      # remote, gate, journal, runner tests (plain Git)
python3 scripts/test-lfs-delivery.py --download-lfs       # plus every case with the pinned Git LFS
python3 scripts/lfs-delivery-scenario.py --require-all --git-lfs PATH --evidence-dir DIR
```

CI runs the second command in the `fmt and clippy` job, beside the L9e driver
tests, and uploads the evidence as the `lfs-delivery-clients` artifact.

## Cases and the L11 criteria

| Case | What it checks |
| --- | --- |
| `checkout-history` | A code-only commit keeps the pointer blob and its raw bytes. Edit and tip revert. Both objects are on the remote before review, and the reverted-to object uploads once. With the upstream offline, every revision checks out from the attempt's cache. Fresh clients verify every revision. The inventory carries path, mode, blob OID, SHA-256 and length. |
| `custody-restore` | A retained mirror fetches every object while the upstream is reachable. Then the upstream goes offline, worker one's checkout and cache are deleted, and the custody remote restarts. A clean node restores both versions, each downloaded once, with no upstream call. |
| `shared-cache` | Two concurrent attempts share one node store: the object downloads once. A warm attempt downloads nothing but is still authorized by a batch request. A revoked grant is refused even with a warm cache. A zero-exit skip-smudge checkout leaves a pointer, and the build gate refuses it. Editing one attempt's file leaves the cache and the other attempts intact. An additional source is readable under the same grant and refuses a push. |
| `failure-recovery` | A denied grant and an interrupted upload (no partial object) keep the local work and the prior remote head. A reply lost after the remote accepted the ref leaves the journal dispatched. A restarted driver settles from remote evidence without pushing again: one ref transition, one settlement, and the replay adds none. A dependent picks up the published head. Missing and corrupt objects fail the official client, never enter the cache and cannot start a build. |
| `returned-review` | A fresh client reads the PR head before merge. Main advances with an independent edit. A cold client merges it, builds the new authorized bytes from a fresh inventory and republishes. Main then advances with a conflicting edit to the same asset. The cold merge stops with both digests (stages 2 and 3) and both objects retained, and publication is refused. A clean resolution builds and publishes, and main fast-forwards to it under a lease. |

Each case records peak child RSS, storage bytes, remote transfer and request
counts, and its duration. Some cases also record fresh-clone and restore
times, and first and warm transfer times. The backend records the exact Git
and Git LFS versions and binary SHA-256s.

## Not covered here

These L11 requirements need the shipped server, packaged worker and central
aq-git, and are not exercised by this scenario:

- registration, scoped manifest and object requests through the worker API,
  and the native preparation and checkpoint receipt identities;
- the server's protected publication (`branch.publish`, PR, checks, merge),
  its settlement and the dependent's pickup;
- a server restart while the upstream and worker one are offline;
- direct child mounts combined with LFS.

The image stacks (`handoff_stack.py`, `lfs-custody-smoke.py`) use file
remotes inside the aq-git container and have no forge. Central aq-git reaches
an HTTPS upstream only through an `https_token` credential profile (as in
`lfs_cold_start.rs`), while this remote serves plain HTTP with Basic
credentials. Running these cases on the image stack needs an HTTPS remote
with a credential profile, a GitHub API stub reached through
`GitHubAppConfig.api_base`, and delivery playbook configuration in the stack.
L10's real-peer test
`it_native::native_initial_grant::published::actual_git::lfs_cold_start::lfs_first_branch_publication_uploads_reverted_history_before_ref_and_recovers_lost_reply`
covers the server and aq-git side of first publication, with a lost reply
and a fresh PR-head clone, without a worker.
