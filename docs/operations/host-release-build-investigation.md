# Host release build reproduction and worker CI coverage

Task: `8dd41107-f5c7-4b0b-9de5-f5584e94771e`, widened revision 12.
Investigation date: 2026-12-23.

## Finding and limits

No host build root cause or introducing commit is established. This change
closes a confirmed CI coverage gap; it does not claim a production build repair.
The previous task candidate's theory that the installed adapter omits
`vendor/worker-native-sources.sha256` remains unverified. Its speculative
Dockerfile embedding change and fixed-context allowlist have been removed.

At `9170deea2d40001e827030b104e6429af4a9b61d`, all nine native source hashes
match the committed worker archive. Both that revision and control
`bb01e1be1ae93cbf44046b39f14cdbef1a56c0c8` pass their own worker/Git candidate
checks, archive checksum, cache planner and release-helper unit tests.
The control predates `worker-native-sources.sha256`. There is no evidence here
of a stale native source inventory at the failing revision.

Every attempted image build exits 127 before starting: `docker: command not
found`. There is no Docker socket, this sandbox has no Linux capabilities,
and `unshare -Ur true` returns `Operation not permitted`. Therefore neither
revision has been proved to build successfully, and no build bisect is claimed.
The supervisor confirmed in task comment `2e4f6a8b-0c1d-4e3f-9a5b-7c9d1e3f5a7b`
that no Docker verification route or failed-host log tail is available to this
attempt, and instructed proceeding with checksum/helper checks and CI coverage.

The installed `~/.local/share/aq/deploy/host-control/release.py` is outside the
repository and was not read or changed. Remaining suspects are its context
assembly and feature pin (`project_environments,supervisor_full_access,provider_records`
versus CI's additional `scoped_playbooks`), Docker/cosign environment, caches,
disk and memory. `6d4d155e9` added the native source COPY/check, followed by
`fd5a3da27` and `edc44771b`; their timing is a lead, not causal evidence.
Obtain the private `release-build.log` tail for `af2dc2ee`/`465222cc` before
attributing or repairing the host failure. No host service, credential,
required-check setting or failure-reporting implementation was changed.

## Pristine revision reproduction

Each source tree was extracted directly from the read-only Git history, with
no local task changes. For each full revision below, these commands succeeded:

```sh
mkdir -p /tmp/aq-release-repro/$revision
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source archive "$revision" |
  tar -xf - -C /tmp/aq-release-repro/$revision
cd /tmp/aq-release-repro/$revision
```

The worker arguments below are the values `release.yml` reads from each
committed candidate, migration catalog and protocol constant. Its default
`release` cargo profile is retained. Server and supervisor commands use
`server-image.yml`'s `ci-image` profile and exact `CARGO_FEATURES`.
All output/cache files were kept under `/tmp`.

### 9170deea2d40001e827030b104e6429af4a9b61d

Working directory: `/tmp/aq-release-repro/9170deea2d40001e827030b104e6429af4a9b61d`.

```sh
docker build --progress=plain -f Dockerfile.worker --target worker --build-arg AQ_SOURCE_REVISION=377bdb59a1b91ec88fd86b3b1d1208fbb534eae7 --build-arg AQ_WORKER_ARCHIVE_SHA256=dcf6cd01943e1a638b352271bf691da0b6afaa40bff546afc065012adf192de3 --build-arg AQ_VERSION=0.5.1 --build-arg AQ_STATE_FORMAT=344 --build-arg AQ_PROTOCOL_MAX=1 .
```

Exit 127: `bash: line 1: docker: command not found`. No image stage ran.

```sh
docker build --progress=plain -f Dockerfile --target server --build-arg AQ_SOURCE_REVISION=9170deea2d40001e827030b104e6429af4a9b61d --build-arg AQ_VERSION=0.1.0 --build-arg AQ_STATE_FORMAT=344 --build-arg AQ_PROTOCOL_MAX=1 --build-arg CARGO_PROFILE=ci-image --build-arg CARGO_FEATURES=project_environments,supervisor_full_access,provider_records,scoped_playbooks .
```

Exit 127: `bash: line 1: docker: command not found`. No image stage ran.

```sh
docker build --progress=plain -f Dockerfile.supervisor-host --build-arg AQ_SOURCE_REVISION=9170deea2d40001e827030b104e6429af4a9b61d --build-arg CARGO_PROFILE=ci-image --build-arg CARGO_FEATURES=project_environments,supervisor_full_access,provider_records,scoped_playbooks .
```

Exit 127: `bash: line 1: docker: command not found`. No image stage ran.

| Command (in the archive unless specified) | Outcome |
| --- | --- |
| `python3 scripts/migration_catalog.py` | Exit 0 |
| `(cd vendor && sha256sum --check worker-candidate.sha256)` | Exit 0 |
| `(cd /tmp/aq-release-repro/9170deea-native && sha256sum --check /tmp/aq-release-repro/9170deea2d40001e827030b104e6429af4a9b61d/vendor/worker-native-sources.sha256)` | Exit 0; 9/9 OK (archive members extracted separately) |
| `python3 scripts/check-worker-candidate.py --official` | Exit 0 |
| `python3 scripts/check-git-candidate.py --official` | Exit 0 |
| `python3 scripts/supervisor-release-cache.py --tree /tmp/aq-release-repro/9170deea2d40001e827030b104e6429af4a9b61d --tree-id e22d96b79bf75727def1eda2b402678ef5cebcda --features project_environments,supervisor_full_access,provider_records,scoped_playbooks --out /tmp/aq-release-repro/9170deea-supervisor.Dockerfile` | Exit 0 |
| `python3 scripts/test-release-pair.py` | Exit 0; 12 passed, 0 failed, 0 ignored |
| `python3 scripts/test-release-images.py` | Exit 0; 15 passed, 0 failed, 0 ignored |
| `python3 scripts/test-supervisor-release-cache.py` | Exit 0; 12 passed, 0 failed, 0 ignored |
| `python3 scripts/test-log-build.py` | Exit 0; 8 passed, 0 failed, 0 ignored |
| `python3 scripts/log-build.py --log-file /tmp/aq-release-repro/9170deea-child.log -- python3 -c 'print("stage: reproduction"); print("success")'` | Exit 0 |

### bb01e1be1ae93cbf44046b39f14cdbef1a56c0c8

Working directory: `/tmp/aq-release-repro/bb01e1be1ae93cbf44046b39f14cdbef1a56c0c8`.

```sh
docker build --progress=plain -f Dockerfile.worker --target worker --build-arg AQ_SOURCE_REVISION=d7e5762bd4e207964b7685e40546a7b34f86d441 --build-arg AQ_WORKER_ARCHIVE_SHA256=c4a0133d6617494902a48c89dceb9c7e7543b9db6b5999a8518c2fdb624280ea --build-arg AQ_VERSION=0.5.1 --build-arg AQ_STATE_FORMAT=337 --build-arg AQ_PROTOCOL_MAX=1 .
```

Exit 127: `bash: line 1: docker: command not found`. No image stage ran.

```sh
docker build --progress=plain -f Dockerfile --target server --build-arg AQ_SOURCE_REVISION=bb01e1be1ae93cbf44046b39f14cdbef1a56c0c8 --build-arg AQ_VERSION=0.1.0 --build-arg AQ_STATE_FORMAT=337 --build-arg AQ_PROTOCOL_MAX=1 --build-arg CARGO_PROFILE=ci-image --build-arg CARGO_FEATURES=project_environments,supervisor_full_access,provider_records,scoped_playbooks .
```

Exit 127: `bash: line 1: docker: command not found`. No image stage ran.

```sh
docker build --progress=plain -f Dockerfile.supervisor-host --build-arg AQ_SOURCE_REVISION=bb01e1be1ae93cbf44046b39f14cdbef1a56c0c8 --build-arg CARGO_PROFILE=ci-image --build-arg CARGO_FEATURES=project_environments,supervisor_full_access,provider_records,scoped_playbooks .
```

Exit 127: `bash: line 1: docker: command not found`. No image stage ran.

| Command (in the archive unless specified) | Outcome |
| --- | --- |
| `python3 scripts/migration_catalog.py` | Exit 0 |
| `(cd vendor && sha256sum --check worker-candidate.sha256)` | Exit 0 |
| `worker-native-check` | absent at control revision |
| `python3 scripts/check-worker-candidate.py --official` | Exit 0 |
| `python3 scripts/check-git-candidate.py --official` | Exit 0 |
| `python3 scripts/supervisor-release-cache.py --tree /tmp/aq-release-repro/bb01e1be1ae93cbf44046b39f14cdbef1a56c0c8 --tree-id 441444ef2a45c90e276e116dec3a95f1d0457c4d --features project_environments,supervisor_full_access,provider_records,scoped_playbooks --out /tmp/aq-release-repro/bb01e1be-supervisor.Dockerfile` | Exit 0 |
| `python3 scripts/test-release-pair.py` | Exit 0; 12 passed, 0 failed, 0 ignored |
| `python3 scripts/test-release-images.py` | Exit 0; 15 passed, 0 failed, 0 ignored |
| `python3 scripts/test-supervisor-release-cache.py` | Exit 0; 12 passed, 0 failed, 0 ignored |
| `test-log-build.py` | absent at control revision |

`release-images.py supervisor-base` needs a real digest-pinned server image
and registry/cosign/Docker access to verify the published pair. The direct
attempt below was refused on both revisions (exit 1):

```sh
python3 scripts/release-images.py supervisor-base --commit "$revision" \
  --features project_environments,supervisor_full_access,provider_records,scoped_playbooks \
  --server-image "ghcr.io/aq-platform/aq-server:sha-$revision"
```

Error: `AQ image verification failed: expected a digest-pinned server image
from ghcr.io/aq-platform/aq-server`. This is an invalid local probe input,
not a reproduction of the host failure. No real built-image digest is available
here. The registry/signature and fallback boundaries are covered only by
`test-release-images.py` (15 passing tests at each revision).

## CI behavior and regression evidence

`ci.yml` now builds `Dockerfile.worker --target worker` from the committed
vendor files, on pull requests and merge groups for changes beyond operations
Markdown. It also runs on main/manual CI when that suite is selected. The
job passes the same five worker arguments as `release.yml`, with
`CARGO_PROFILE=ci-image` as required for CI. It reaches the native-source
`sha256sum --check` step and the production controller build; it never pushes
an image. The existing required `tests` aggregate now requires this job to
succeed whenever selected, so no required-check configuration change is needed.

`python3 scripts/test-ci-scope.py` passes 7 tests. The new
`Selection.test_worker_build_blocks_the_required_aggregate_on_pr_and_queue`
executes the aggregate's real Python for both events: success passes; failure,
skipped and cancelled worker builds fail. Running that test against main's
unchanged workflow fails with `'worker-image' not found` (1 expected failure).

`python3 scripts/test-release-build-preflight.py` passes 11 tests, including
`WorkerTreeTests.test_dockerfile_native_checksum_command_rejects_mismatch`.
It extracts the nine inventoried files and runs the same `sha256sum --check`
command as the Dockerfile: correct inventory exits 0; replacing the first hash
with 64 zeros exits 1 with `crates/aq-worker/Cargo.toml: FAILED` and
`WARNING: 1 computed checksum did NOT match`. A separate local run against the
pristine 9170deea extraction confirmed those exact outcomes. The Docker build
itself remains unverified locally.

The retained preflight checks COPY inputs and context-file pins in every stage
reached by the server, worker/synthetic and supervisor product targets, plus
worker candidate integrity. It no longer assumes an unseen host context list.

`scripts/log-build.py` and `aq-host-control` receipt handling retain the
6f1d0c0a behavior. `python3 scripts/test-log-build.py` passes 8 tests, including
a real failing subprocess with a bounded, redacted diagnostic tail and
preserved exit status. Hosted CI on the exact published head and a later
approved host deploy/boot remain delivery evidence; no run IDs or deploy
success are asserted here.
