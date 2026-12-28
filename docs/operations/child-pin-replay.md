# Child source custody and portable container replay

The M10 additions to `check-child-source-custody.sh` qualify a specific part
of the parent/child path: one and six registered projects, exact historical
pins after main advances, authenticated retained bundles, and a mixed child
with a 1,048,576-byte LFS asset. They reuse the two-worker suite's scenario
runner (`handoff_scenarios.Runner`), release identities, assertion accounting,
sanitization and teardown. They do **not** qualify two run-native workers,
Graph child-first delivery, squash settlement or lost publication responses.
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
Linux without extra capabilities. Both containers exist concurrently. Their builds hash every proof and asset,
reject writes to child files, and write output and a source edit only in the
parent. Receiver one's store is removed before receiver two runs. Evidence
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

## Child-first delivery (M10 joined real-peer case)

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
state, not a live aq-graph; the packaged two-worker image suite does not yet
run submodule cases. Report those parts separately from this real-peer result.
