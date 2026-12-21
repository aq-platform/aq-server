# X6r packaged worker refresh

Selected protected aq-worker main at inspection: `24dd8c02e92da5a3b0e6947e03c88669a6f73d36`.
GitHub's public branch response reported `protected: true`. The protection-settings
endpoint required authentication; no credentials were requested or used. Public
check-run results were read for each prerequisite merge and this candidate.

| Prerequisite | Merged revision | PR | Ancestry at selection |
| --- | --- | --- | --- |
| L9c | `85f6f868f3c2aecc3087e9cb93d4a076b1789825` | aq-worker #343 | 2 commits ahead, 0 behind |
| M8r | `8fae3b6bc81a44330b1166597a2a5b3d2c37c592` | aq-worker #344 | 16 commits ahead, 0 behind |
| M9a | `7a8296bd0b363226dc39845f69ce010127e211ed` | aq-worker #326 | 43 commits ahead, 0 behind |

The public `compare/<merge>...<candidate>` responses all reported `ahead` and
identified the prerequisite itself as merge base. Four production files were
fetched at those merges from `raw.githubusercontent.com` and compared byte for
byte with the selected archive: L9c's `transport/lfs.rs` and `lfs/candidate.rs`,
M8r's worker `native/hydration.rs`, and M9a's `pin_update.rs`. All four are
unchanged. Exact hashes, PR heads, merges, check names, successful conclusions
and job URLs are in [the source evidence](X6r-worker-source-evidence.json).
These include the tests, contracts, packaged native Git workspaces, offline LFS
image and build/publish checks, both at the merges and selected revision.

The candidate's actual upstream CI runs are
[50689350395](https://github.com/aq-platform/aq-worker/actions/runs/50689350395)
and [50689350417](https://github.com/aq-platform/aq-worker/actions/runs/50689350417).
All 10 candidate check runs succeeded. These qualify upstream's worker images;
they are not results for this server product's rebuilt images.

## Inputs and build evidence

- Worker 0.5.1, archive SHA-256
  `c2aa3056b78370315ddc45395544bf535b246463592aa570067d3eaaffda6cd8`;
  Cargo.lock SHA-256 `d8d22290cd859c5b767e333a2f45be872c3eb4e1f37e3345dc0b5172215c7c31`.
- Foundation protocol 1, execution protocol 2, worker journal 4, controller journal 1.
- Both central and worker still select aq-git 0.2.0 at
  `71a9f7bd3edf807403d548492361b75c4c70a89e`, source SHA-256
  `711d850f9fd1b60f2f65351f369ca15dfeac2b8a27af5e245e28813bfc979225`.
- Git 2.56.0, source SHA-256
  `26c56c296b38c0695b26fa95f475f1d01704d2d38e73465ca30b0b2f5dc789d3`;
  official Git LFS 3.8.1 linux-amd64 release SHA-256
  `e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`.
- Bookworm builder/runtime digests and glibc 2.36 ceiling are unchanged in
  `vendor/git-candidate.json`. The build still compiles the worker from the
  verified source archive with its archive-specific cache.

The worker refresh now also derives public contract bytes and their inventory,
refusing locally edited inputs or changed dependency versions/manifests/source
sets. The one public contract change is upstream's additive `WorkerDecline`.
Shared session sources are derived by the existing vendor tool.

Nine native production source/build-entry files are recorded in
`vendor/worker-native-sources.sha256`. The official candidate check reproduces
that inventory. Dockerfile.worker checks it against extracted source **before**
compiling and embeds it in the image. The existing offline image probe now
checks the inventory, worker manifest, and executable version
`aq-worker 0.5.1+24dd8c02e92da5a3b0e6947e03c88669a6f73d36`.
This binds build inputs to the expected revision; actual product build and
runtime results remain pending CI.

## Local commands

Run from the aq-server root. Caches and build outputs are under `/tmp`.

```sh
python3 scripts/refresh-runtime-inputs.py worker \
  --revision 24dd8c02e92da5a3b0e6947e03c88669a6f73d36 \
  --protected-check https://github.com/aq-platform/aq-worker/actions/runs/50689350395 \
  --protected-check https://github.com/aq-platform/aq-worker/actions/runs/50689350417
python3 scripts/refresh-runtime-inputs.py verify
```

Both passed using `git version 2.56.0`. The refresh was repeated and reproduced
the same candidate. `verify` refetched worker and aq-git from protected main,
and the official Git LFS release, with matching identities and byte-identical
worker archive.

| Exact command | Final outcome |
| --- | --- |
| `python3 scripts/check-worker-candidate.py --official` | pass; archive, public contracts, native and session sources |
| `python3 scripts/test-worker-candidate.py` | 8 tests pass, including refresh and negative paths |
| `python3 scripts/worker_session_vendor.py` | pass; derived sources match |
| `python3 scripts/test-worker-session-vendor.py` | 3 tests pass |
| `python3 scripts/check-session-contract.py` | pass; session protocol 0.1.0 at `bb6bbc09e3cf36969770d98e64cc393e49d4f72d` |
| `python3 scripts/test-observation-parsers.py` | 15 tests pass |
| `python3 scripts/check-git-candidate.py --official` | pass; central/worker runtime inputs agree |
| `python3 scripts/refresh-runtime-inputs.py stages --check` | pass; no generated stage drift |
| `python3 scripts/test-git-candidate.py` | 24 tests pass |
| `python3 scripts/test-git-image-checks.py` | 26 mocked driver tests pass |
| `python3 scripts/test-checkpoint-runtime.py -v` | 28 tests pass, including the archive's 8 agent/publication fixture tests; no real image run |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo python3 scripts/check-test-targets.py` | pass; all integration entry points have targets |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo cargo fmt --all --check` | pass |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo cargo test --locked -p aq-protocol@0.1.7` | 9 unit tests pass, 0 doctests |
| `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo cargo clippy --locked -p aq-protocol@0.1.7 --all-targets -- -D warnings` | pass |

The excluded shared-session packages cannot be tested with workspace `-p`
selection (Cargo refused that invocation). For additional local tests, the three
packages and their recursive path dependencies (8 packages total) were copied,
without changing their source or package manifests, into
`/tmp/x6r-session-tests`, with a temporary workspace manifest and a copy of the
server lockfile. The exact command was:

```sh
CARGO_TARGET_DIR=/tmp/aq-session-target CARGO_HOME=/tmp/aq-cargo \
  cargo test --offline --manifest-path /tmp/x6r-session-tests/Cargo.toml \
  -p aq-agent-channel -p aq-handoff-note -p aq-manual-session
```

It passed 23 channel, 36 handoff and 6 manual-session unit tests (65 total),
and 0 doctests. This is local library testing, not packaged runtime evidence.
The following command also passed with warnings denied, including the channel's
`environment-try` production feature:

```sh
CARGO_TARGET_DIR=/tmp/aq-session-target CARGO_HOME=/tmp/aq-cargo \
  cargo clippy --offline --manifest-path /tmp/x6r-session-tests/Cargo.toml \
  -p aq-agent-channel -p aq-handoff-note -p aq-manual-session --lib \
  --features aq-agent-channel/environment-try -- -D warnings
```

Feature-enabled channel tests that depend on the unvendored aq-node-git test
backend remain upstream's responsibility; local feature-enabled library lint
checks compilation without importing that backend.

Negative paths include obsolete worker executables with current Git clients,
edited worker manifests/archives, missing native evidence, obsolete contract
references, changed runtime sources, different worker aq-git pins, and refused
unprotected fixture revisions. The parser fixture's obsolete revision was
detected and updated; parser digests did not change. The checkpoint build-context
check caught the added checksum input; its context list was updated and its
main comparison permits only the three intended source-verification additions.
The first refresh refused the changed public contract; the existing worker
command now derives that contract rather than bypassing the comparison.

## Rollback and delivery limits

Previous worker: `d7e5762bd4e207964b7685e40546a7b34f86d441`, 0.5.1,
archive SHA-256 `c4a0133d6617494902a48c89dceb9c7e7543b9db6b5999a8518c2fdb624280ea`,
lock SHA-256 `29b60ffc101a141ef4c1f4d0d76e39adea3509286aacd0e578b664dcde05be3f`,
checks `50356327197` and `50356327233` in aq-worker. Revert this server refresh
for the previous source set, or use the existing worker command with that full
revision and those check URLs. Git/aq-git/Git LFS identities do not change.
For image rollback, select a previous product qualification's immutable image
digests; none were built, pushed or deployed here.

No Docker executable/socket was available or needed. Product `scripts/smoke`
and `scripts/execution-smoke`, release image qualification and hosted CI are
pending; no local fixture result is claimed as an image pass. Packaged
multi-worker qualification remains L11/M10's responsibility. No host changes,
production writes, live credentials, or sibling checkout were used.

AQ supplied main/base/head `2b446ac6a9cba25c05dfd44cec1c002db68525c8`.
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main head`
passed. This managed checkout has no prepared ref or flagged conflict paths.
No merge or version renumbering was needed against the supplied main; AQ must
recheck the live target at delivery because the mounted history is frozen.
Commits and publication are left to AQ. No unresolved conflict paths.

## Follow-up: deployment-name inventory (2026-12-21)

The retained server-image run `50693707675` failed its deploy-tests job at
`python3 scripts/check-deployment-names.py`. This failure reproduced in the
supplied tree: the source-evidence file records an exact upstream check name,
and the refreshed protocol moved two retained compatibility fixture lines.
The inventory now records that evidence and the new line numbers. Vendored
source bytes, upstream check names and the exhaustive checker are unchanged.

Checks rerun in this attempt (all passed):

- `python3 scripts/check-deployment-names.py`: 175 inventoried files.
- `PYTHONPATH=/tmp/x6r-test-deps PYTHONDONTWRITEBYTECODE=1 python3 -m pytest -q -p no:cacheprovider scripts/test-deploy.py scripts/test-deployment-names.py`:
  70 tests; includes the checked-out-tree inventory drift rejection.
- `python3 scripts/check-worker-candidate.py --official`.
- `python3 scripts/worker_session_vendor.py`.
- `python3 scripts/check-session-contract.py`.
- `python3 scripts/check-git-candidate.py --official`.
- `python3 scripts/refresh-runtime-inputs.py stages --check`: no drift.
- `python3 scripts/refresh-runtime-inputs.py verify`: refetched protected inputs;
  reproduced worker and AQ Git archive digests and official Git LFS digest above.
- `python3 scripts/test-worker-candidate.py`: 8 tests.
- `python3 scripts/test-worker-session-vendor.py`: 3 tests.
- `python3 scripts/test-observation-parsers.py`: 15 tests.
- `python3 scripts/test-git-candidate.py`: 24 tests.
- `python3 scripts/test-git-image-checks.py`: 26 mocked driver tests.
- `python3 scripts/test-checkpoint-runtime.py -v`: 28 tests.
- `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo cargo fmt --all --check`.

The Python scripts ran with `PYTHONDONTWRITEBYTECODE=1`. Python test dependencies
and Cargo caches are under `/tmp`. The first formatting invocation without
`CARGO_HOME` refused because this sandbox has no `HOME`; the explicit cache
invocation above passed. No Rust sources changed in this follow-up.

All four recorded prerequisite source hashes were rechecked against the archive
and match. A fresh public GitHub API read reports protected worker main
`ab8d674f8477580e2225dc32057b64bedafa5919`; the already-pinned matching candidate
remains selected. Its 10 public check runs still report success. Local image
driver fixtures remain distinct from actual product image CI qualification.

AQ prepared a clean merge of server main
`66811b8bd763e1106d79fe903573068417668160`; the ancestry check
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared`
passed. AQ's workspace fetch returned the same main. No conflict markers or
unresolved paths were found in the task's changed paths. The inventory diff was
reviewed. No version or migration numbers changed. Publication remains with AQ.

The remaining deploy-tests commands also passed locally:
`python3 scripts/test-release-pair.py` (12 tests) and
`python3 scripts/test-release-images.py` (15 tests).

AQ retained the correction as `f16281475163bef64af07fd83353ed03231ad8e2`.
The hosted checks request (the equivalent of
`aq playbook run start --param playbook_id=checks --param 'input={"task":"d24d62c3-764a-504f-8521-2a9bd80185f5"}'`)
returned `run-00000000000fff82`. The CLI itself is absent here, so this used
AQ's channel playbook endpoint. Polling with `timeout_ms=1000` reports running;
a longer wait returned a request deadline error. Repeated start requests with
operation `b65bc3a8-3401-4d78-8875-a6d7a9d9dd08` returned that same run identity.
No successful hosted result is claimed. At the last public GitHub check, the
task branch still named `6d4d155e9d148fad8c7484f4f6dae048dcddb6b0` and its
server-image run `50693707675` still failed. Publication of the correction,
server-image checks on the final head, and full product image scenarios remain
pending with AQ. The supervisor was notified with the retained commit and run
identities. A final AQ fetch again returned the integrated server main above.
