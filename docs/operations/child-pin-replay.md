# Child source custody and portable container replay

The portable one/six-child exports in `check-child-source-custody.sh` qualify
one part of the parent/child path: one and six registered projects, exact historical
pins after main advances, authenticated retained bundles, and a mixed child
with a 1,048,576-byte LFS asset. They reuse the two-worker suite's scenario
runner (`handoff_scenarios.Runner`), release identities, assertion accounting,
sanitization and teardown. They do **not** qualify two run-native workers or settlement. The joined
server-owner case below separately covers child delivery, Graph completion
and both settlements.
The packaged plain handoff is green after the worker's finishing-slot fix;
[two-worker-recovery.md](two-worker-recovery.md) records that result.

The real-peer tests are explicitly selected (zero selected tests fails):

- `native_initial_grant::published::actual_git::child_replay::one_private_child_exports_exact_offline_replay`
- `native_initial_grant::published::actual_git::child_replay::six_private_children_export_exact_offline_replay`

Each uses disposable PostgreSQL, the pinned central Git service and distinct
child repository/project identities. Parent P records A, each child main
advances to B, all upstreams disappear, and central Git restarts **before**
the server prepares the assignment. Authenticated grants bind repository,
generation, exact child revision, parent commit, modules blob and literal
path. Fresh bundle receivers verify the child files. The mixed child verifies
the independently computed digest, pointer blob, size and object read;
revocation or missing bytes denies the read, and repair restores it under the
same assignment. The fixture seeds central LFS custody; it is not a claim
about cold upstream fetching (the existing L9d case covers that path).

Set `AQ_TEST_CHILD_REPLAY_ROOT` to retain the authenticated bundles and
`replay.json` documents. The protected feature job does this and retains the
`child-pin-replay` artifact, including Docker evidence. To run the registered
qualification in an environment with the provisioned tools and database:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export AQ_TEST_CHILD_REPLAY_ROOT=/tmp/child-pin-replay/fixtures
export AQ_TEST_CHILD_REPLAY_EVIDENCE=/tmp/child-pin-replay/evidence
bash crates/aq-server/tests/check-child-source-custody.sh
```

The fixtures come only from `it_native` runs. In CI's `domains` scope the
script skips the M10 fixture run and the Docker replay, with a message, when
`it_native` is outside the changed domains (for example an `it_profiled`-only
change). Whenever `it_native` runs, the replay keeps `--require-all`.

The Python driver independently validates the fixture before creating any
container. It restores both receivers from bundles, verifies staged pins and
metadata, materializes the asset from the authenticated object bytes, and
exposes expanded child trees through Docker read-only bind mounts. Containers
run with the caller's UID and GID so they can write the parent bind mount on
Linux without extra capabilities. Both builds reach a start barrier, and the
driver checks that both containers are running before releasing either.
It checks each container's exit status as well as its output. Their builds hash every proof and asset,
reject writes to child files, and write output and a source edit only in the
parent. Receiver one's store is removed before receiver two's export is read. Evidence
includes Docker runtime/version and image identity, inspected mounts, exported
archive digest and mounted entries, file hashes, storage bytes, shell peak RSS
(the shell process only), assertion counts and teardown results.

The portable inputs can be downloaded from that artifact and replayed with
Docker Desktop, with the fixture and temporary directories on a shared host
filesystem. The daemon must resolve the same host paths as the CLI:

```sh
docker pull ubuntu@sha256:008173c23f95b170204355c12626cb5a965d779a7e1283b09e9cffbb1bf33ca3
python3 scripts/child_pin_replay.py --fixture-root /tmp/child-pin-replay/fixtures \
  --evidence-dir /tmp/child-pin-replay/desktop-evidence \
  --case pins-1 --case pins-6 --require-all
```

The manifest is a test replay record, not an authorization credential. The
server independently issues and checks the actual grants in the real-peer
producer. The driver never imports archive entries into a task checkout.
Local archive-shape tests compare parent outputs with mounted entries present
and absent; those tests do not claim to exercise the worker's copy-back code.
The pinned worker's existing `submodule_docker` tests own that behavior.

Local checks require Git and Python only:

```sh
python3 scripts/test-child-pin-replay.py
python3 scripts/test-handoff-smoke.py
```

These include wrong pin, parent, metadata and generation, corrupt/missing
assets, duplicate child identities, unsafe/overlapping paths, changed staged
pins, archive shapes, empty/unknown/partial selection and teardown on command
failure. They are fixture results, not evidence that a real peer or Docker ran.

The protected custody script also explicitly selects these M10 server cases:

- `native_initial_grant::published::actual_git::pin_candidate::delivered_mixed_child_restores_a_and_c_offline_under_independent_custody`
- `native_initial_grant::published::actual_git::pin_candidate::six_children_keep_other_pins_while_delivered_mixed_child_restores_a_and_c_offline`

They extend the existing real-peer candidate/publication test with a mixed
child. A holds the canonical asset above; C holds those bytes plus `revision 2`.
The child task tip T and squash C differ. A subsequent main commit reverts the
asset change, so even its surviving main tree cannot substitute for C. The
six-child case adds five distinct
projects whose main advances to B, while their pins remain at A. Only the mixed
child changes in the parent candidate. After all child upstreams disappear and
central Git restarts, fresh receivers verify the A/C bundles, pointer blobs,
inventories and independently hashed raw LFS reads under their separate durable
receipts. The current assignment can read C but cannot substitute A. Revocation
and missing C bytes deny its read; restoring them reuses the same assignment
without another pickup. A remains readable under its own receipt while C's bytes
are missing. After parent candidate publication and another Git restart, both
receipts still cover their exact asset bytes.

These cases use the existing synthetic Graph peer and seed its child completion
and verified delivery evidence, as the M9b fixture does. The child squash is a
real Git commit; the parent candidate, authenticated source push and repeated
publication use the real pinned service. They do not prove a Graph-driven child
publication, an actual server process restart, native-worker execution or
automatic settlement. Their output distinguishes child delivery **proof counts**
from settlement counts. LFS custody is seeded, so this does not replace the cold
upstream-fetch qualification. Both names are selected separately from the
original M9b case, with `--no-tests=fail`.

M10's scope was narrowed to server-side coverage at task revision 19.
The joined server-owner case below covers the child/result/Graph/parent join.
Packaged workers, container mounts and packaged cold recovery are the M10b
cases in the next section (`d13cb87f-0ceb-4dbf-ad14-2a5ca1609d57`). Hosted
real-peer and container results must be reported separately from local
fixture results.

## Packaged two-worker cases (M10b)

`scripts/child-pin-smoke.py` runs on the LFS custody sibling's disposable stack
(`scripts/lfs-custody-smoke.py`, X7's `handoff_stack.py`): PostgreSQL, Graph,
central aq-git, the server image and two separately enrolled run-native
worker services whose sandboxes run on the dedicated rootless Docker daemon.
The protected `child-pin-custody` job runs it with `--require-all` and keeps
the `child-pin-custody` artifact (evidence.json and logs). It uses the same
images as the LFS matrix and the same selection (full scope or image inputs).

Each child has its own empty Graph workspace so only the parent schedules
builds. Each test node gets one slot before enrollment. The two workers talk
directly to the server, without the interruption proxies used by the LFS
checkpoint fault cases.

Six child projects are registered with distinct repositories through aq-git
`repo.register` and the owner project API. Each child binding grants
`workspace.share.read` to the parent. The owner check
(`POST /api/projects/{parent}/submodules/check`) must report the fixture's
declaration digest before any `POST /api/projects/{parent}/submodules` mapping.
Child 0 is the mixed child (`design/brand logo.bin`, LFS). Its history is A,
then C (`revision 2` appended), then main B (the asset reverted, another
proof). Children 1-5 have A and B. A and C enter central custody through
aq-git's own quiescent head checkpoint, the L9a fixture path. Main B's handle
retains each child's history. Every child upstream is removed before a parent
assignment is prepared. The parent commit carries mode 160000 gitlinks, a
committed `.gitmodules` and a manifest of the bytes the agent must find. The
manifest grants nothing. The parent source is switched by a new immutable
profiled policy, which restarts the server. The template's fixture agent
(`scripts/child_pin_fixture.py`) hashes every child file under its mount,
proves both an append and a create are refused, and writes its output and a
source edit in the parent only.

| Case | What it requires |
| --- | --- |
| `pins-1-handoff` | Worker one builds against A. Its sandbox shows one read-only bind per child. The grant's workspace list keeps repository, generation, exact revision, parent commit, `.gitmodules` blob, path and gitlink together. The asset at A is read under the child's own grant. Owner stop, then server restart. Worker two has no cached objects, resumes from the retained result with the same digest and reads A from central custody only. Results keep the gitlink and `.gitmodules` and commit no child file. Exactly two attempts. |
| `mixed-retained-c` | The parent pins C. The grant allows C and rejects A. A stays readable centrally under its own handle while C is missing. Restoring C repairs the same assignment without another pickup. Revoking and restoring a share through the owner API changes the project revision. The old grant stays invalid and one fresh assignment reads C with the new grant. |
| `pins-6-concurrent` | Six distinct children at A, both worker caches emptied. Two attempts build at once on two workers. Each has its own per-attempt read-only snapshot. Staged pins equal the gitlinks. Both results are parent-only. |
| `child-refusals` | An unmapped child (`submodule_unregistered`), a revoked share (`submodule_unauthorized`) and a gitlink absent from custody (`submodule_revision_unavailable`) are refused, with path and action, before any attempt starts. Each repair yields exactly one pickup and a parent-only result. |

The job log ends with `M10B_CASE` and `M10B_RUN` lines (outcome, case and
assertion counts). The evidence records the sandbox daemon's Docker version,
the template identity, the inspected mounts, staged pins, per-worker store and
Git cache bytes, the worker services' peak RSS and the sandbox memory reported
by `docker stats`. These are Linux rootless-daemon results. Docker Desktop is
still the portable replay above. Archive shapes with mounted entries present and
absent are the pinned worker's `without_children` behavior; this driver checks
the copied-back parent in central Git. Child-first pin delivery, a lost
publication answer and an interrupted parent update stay with M10's server
cases. Local driver tests (a recorded backend with injected faults, and the
fixture and aq-git shell with real Git) are not image results:

```sh
python3 scripts/test-child-pin-smoke.py
```

## Joined delivery and settlement

`native_initial_grant::published::actual_git::pin_candidate::child_delivery_and_graph_completion_unblock_one_parent_and_settle_once`
is selected independently by `check-child-source-custody.sh` with
`--no-tests=fail` and success output retained. It uses the pinned aq-git,
disposable PostgreSQL, native admission/start/stop/result owners and the actual
`work.complete` settlement owner for both tasks. The Graph and forge are finite
local peers, not live services or native worker processes.

The parent first polls with an open child dependency and gets no attempt or pin
authorization. The child then receives a native offer, stages its LFS range
before pushing the scoped task ref, and records its successful result. A result
alone leaves the dependency open. The local forge actually squashes T onto B,
yielding C; the delivery verifier checks its exact task-branch and protected-base
observation, and the merge recording owner persists the receipt. `work.complete`
validates the Graph completion receipt and releases the child claim. The main
follower refreshes the actual retained C before upstream loss. Only the Graph
peer's accepted completion mutation changes the dependency to completed.
No child merge-evidence SQL row or completed dependency is preloaded in this case.

The parent then receives its offer, reads the exact retained child C after
upstream removal and aq-git restart, pushes its unchanged-pin edit and publishes
the trusted A-to-C candidate. Its local forge squash and `work.complete` produce
the second settlement. Fresh server memory and a restarted aq-git replay both
settlements and parent publication without another Graph write or child ref
change. Both project policies stay enabled; another worker poll sees no offers
and the database still has exactly one child and one parent attempt.
A concurrent parent pin B refuses the stale update while A, B and C
remain in central custody. Output includes:

```text
M10_JOINED_SETTLEMENT child_settlements=1 parent_settlements=1 child_republished=false graph_completion_writes=2
M10_RESTART_POLL offers=0 attempts=2 enabled_projects=2
M10_JOINED_PIN old_a=... concurrent_b=... delivered_c=... candidate=... stale_pin_refused=true
```

This is executable server-owner evidence; the forge protection observation is a
fixture with no hosted check claims. Live protected delivery and packaged workers
remain separate qualifications.

## Custody and publication replay with seeded child settlement

`native_initial_grant::published::actual_git::pin_candidate::authorized_pin_update_is_published_only_through_the_real_aq_git_candidate`
runs in the same script against the pinned aq-git. Its child is a mixed child:
`design/brand logo.bin` is LFS-tracked, A holds revision 1 and the task's
squash delivery C holds revision 2 (`revision 2` appended). The case:

- keeps the parent unavailable (`delivery_ancestry_wait`, no authorization)
  while the child's Graph task is open, then offers it once the task completes;
- removes the child upstream and restarts aq-git before the offer, so C, its
  bundle and its asset come from central custody only;
- restores C in a fresh receiver under the child's own read grant and reads
  the revision 2 asset by digest and size; a revoked share (403) or missing
  bytes block only that read while the parent source stays readable, and
  repair recovers the same read;
- refuses a pushed pin change, builds exactly one A -> C candidate (replays,
  lost answers, an interrupted creation and a lost publication answer reuse it),
  keeps both pins when main moves the pin itself, and publishes a parent tree
  with the gitlink at C and no expanded child files;
- restarts the server (fresh in-memory state over the same database) and aq-git,
  replays the result and publication, and checks that the child repository's
  refs, its delivery intents (zero) and the single pin authorization are
  unchanged: no child republish.

It prints an `m10-child-first` evidence line. The child's delivery is a
recorded merge-evidence row and the Graph dependency is the offer gate's task
state, not a live aq-graph. The packaged two-worker submodule cases are the
M10b section above. Report those parts separately from this real-peer result.
