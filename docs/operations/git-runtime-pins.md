# Git and worker runtime pins

The product images ship aq-git, Git and Git LFS in both the central server
image (which also runs the `aq-git` service) and the standalone worker image.
Every input is selected by an exact protected identity:

| Input | Pin | Where |
| --- | --- | --- |
| aq-worker source | `1fb84d9f0e24b3f22d66178a7c20b228bfba3f50` on aq-worker `aq/e49651c7-6d0a-48bb-b1fa-8dbec030f6f8` (the head of aq-worker PR #411), archive `c400c626…` | `vendor/worker-candidate.json`, vendored archive |
| aq-git source | `1b13a48ca41847a02314bad6d500d61cda753e0d` on aq-git `main`, archive `13ea6cd9…` | `vendor/git-candidate.json`, fetched in the build |
| aq-git executable | built per image from that source; identity in its attestation | `/usr/share/agent-q/aq-git-build.json` |
| Git | 2.56.0 source release `26c56c29…` | vendored `vendor/aq-git-0.2.0/git-2.56.0.tar.xz` |
| Git LFS | official 3.8.1 linux-amd64 release `e72cf723…` | `vendor/git-candidate.json`, fetched in the build |

The worker pin is the head of the harness cutover PR, aq-worker #411: worker
`main` plus the re-landed harness CLI update (Claude 2.1.357, Codex 0.180.0,
OpenCode 1.19.6; catalog 0.1.6, admission 0.3.11). It is not on aq-worker
`main` yet, so `protected_ref` names the PR branch. Both PRs merge only with
the owner's OK; re-pin if the worker PR's head changes, and set `protected_ref`
back to `main` once the pinned revision is on it.

The worker source pins the same aq-git source, Git and Git LFS in its own
`packaging/native-runtime/pins.json`. `check-git-candidate.py` compares the two
and refuses any difference. That includes an older worker pin while the central
pin is current. The worker image carries that file as
`/usr/share/agent-q/worker-native-pins.json`, and the image check compares it
again.

The protected checks behind each pin are listed under `protected_checks` in
the manifests: aq-git correctness run 51736795282 and aq-worker check run 52003602162 (the pull-request check of `1fb84d9f`). Worker
CI proves the worker's own image. Product qualification still needs the
product image checks below.

## Refresh

Use Git 2.56.0, the `archiver` recorded in both manifests, so the archives
reproduce byte for byte. Refresh the worker first. The aq-git pin is taken from
the refreshed worker's own pin.

```sh
python3 scripts/refresh-runtime-inputs.py --git /path/to/git-2.56.0 worker \
  --revision <aq-worker commit on main> --protected-check <run URL> ...
python3 scripts/refresh-runtime-inputs.py --git /path/to/git-2.56.0 aq-git \
  --capabilities caps.json --protected-check <run URL>
```

`worker` refuses a revision that is not on aq-worker's protected `main`. It then
replaces `vendor/aq-worker-source.tar.gz`, updates `worker-candidate.json` and
its checksum, refreshes the public contract sources and their inventories,
and re-derives the shared session sources
(`vendor/aq-manual-session-0.1.0` and friends). `aq-git` refetches the aq-git
archive and the Git LFS release and checks them against the worker's pin and
aq-git's protected `main`. It rewrites `vendor/git-candidate.json` and
regenerates the build stages. `caps.json` is the output of
`aq-git --json capabilities` from an executable built from the new source. It
replaces the pinned capability contract, which the image check compares
exactly. Without `--capabilities` the previous contract is kept, and a changed
contract fails the image check.

Public contract refresh preserves server dependency manifests and refuses a
changed upstream package version, manifest, source inventory, or locally
edited contract. Those need an explicit dependency update before refreshing.
The worker command also derives `vendor/worker-native-sources.sha256` from the
archive. The candidate check and worker image build verify these production
entry points and LFS/submodule transport files before compilation; the image
retains that inventory. The X6r prerequisite merges, protected checks and
unchanged production source hashes are recorded in
[`X6r-worker-source-evidence.json`](../implementation/X6r-worker-source-evidence.json).

`python3 scripts/refresh-runtime-inputs.py stages [--check]` regenerates (or
checks) `scripts/Dockerfile.aq-git` and the blocks between
`# BEGIN/END PINNED AQ-GIT BUILD STAGES` in `Dockerfile` and
`Dockerfile.worker`. Do not edit those blocks by hand.

## Repeat build and rollback

`python3 scripts/refresh-runtime-inputs.py --git /path/to/git-2.56.0 verify`
refetches the aq-git source, the Git LFS release and the worker archive. It
requires byte-identical inputs and protected ancestry. Every image build also
refetches and checks the aq-git source and Git LFS release itself.

A rollback selects earlier pins. Either revert the refresh commit, or rerun
`worker` and `aq-git` with the previous revisions. The archives are
reproducible, so both give the previous manifests and digests exactly. For
deployed images, select the previous release's digests from its
`git-runtime-qualification.json` (below). Those images carry their own
candidates and attestations. Follow the worker's rollback procedure for state:
stop admission, keep the state volume, and reconcile before offering work.

## Admission limits of the central aq-git

The seven admission limits of aq-git (`max_child_waiters`, `max_connections`,
`max_admitted_requests`, `max_read_requests`, `max_sync_requests`,
`max_mutation_requests`, `max_heavy_operations`; 0 means no limit) are the
Setting `global.git_admission_limits`. Its defaults are aq-git's own. aq-git
keeps them in memory only, so the server sends the whole set with
`service.limits` when it starts, when the Setting changes, and whenever
`capabilities.limits.admission` differs from the Setting, which it checks once a
minute (a restarted aq-git is back on its defaults). An aq-git from before
`service.limits` answers `unsupported_feature` and keeps the limits of its
`git_limits.json`; that is not an error. The process limits of aq-git
(`max_children`, memory, output, `timeout`) stay in `git_limits.json`.

## Image checks

`scripts/smoke` and `scripts/execution-smoke` (`product-smoke.py`) run one
probe per image as the image user, with `--network none`
(`scripts/git_image_checks.py`). The probe requires:

- the embedded `git-candidate.json` equal to the candidate, and the installed
  `/usr/local/bin/aq-git` equal to the image's own build attestation (same
  source, archive, builder and build command, glibc within `max_glibc`);
- `git version 2.56.0` and `git-lfs/3.8.1`, directly and through `git lfs`; a
  missing client fails;
- PATH that selects `/opt/aq-git-runtime/bin` first, with `git`, `git-lfs`,
  `/usr/bin/git` and `/usr/bin/git-lfs` resolving to the pinned runtime;
- `aq-git --json capabilities` equal to the pinned contract. A missing or
  unexpected operation or a different source-contract field fails;
- an offline round trip with hooks disabled. A planted pre-commit hook must
  not run, and LFS must install no hooks. The LFS clean must give the pointer
  computed independently on the host, and checkout must restore the exact asset
  bytes from the local store. A plain file must survive the same round trip;
- for the worker image, the packaged worker pin must equal the central
  candidate, the worker's embedded manifest and native source inventory must
  match the selected inputs, and `aq-worker --version` must include the exact
  selected revision as well as its package version.

Each run writes `git-runtime-qualification.json` beside `evidence.json`. It
holds the image IDs and repository digests, each image's aq-git attestation,
and the exact git and worker candidates: the inputs a later rollback selects.
CI retains it in the `foundation-compatibility` and `synthetic-execution`
artifacts. The release workflow retains it for the pushed digests as
`release-image-qualification`.

## Reproducing

- **Fixture and mocked driver tests** (no Docker, network or credentials):
  `python3 scripts/test-worker-candidate.py` (public contract refresh,
  source inventories, obsolete contract reference, edited inputs and official
  override refusals),
  `python3 scripts/test-git-candidate.py` (manifest, generated stages, stale
  worker pins, fetch by identity from a local fixture repository, protected
  ancestry, refresh/rollback reproducibility, Git LFS release tampering) and
  `python3 scripts/test-git-image-checks.py` (the image judgement and
  `product-smoke.py verify_git_images`, fed with fixture probe output). These
  are not image results.
- **Real images** go through the existing tooling only. CI's `smoke (built
  images)` and `real daemon and standalone synthetic worker` jobs build the
  product images from a frozen source snapshot and run the probe. A release
  tag runs `release.yml`, which builds and pushes the digest-pinned images and
  runs `scripts/execution-smoke` against those digests with
  `AQ_SMOKE_OFFICIAL=1`. Locally, with Docker:
  `AQ_SMOKE_EVIDENCE_DIR=/tmp/evidence scripts/smoke`, or pin images with
  `AQ_SMOKE_SERVER_IMAGE=<repo@sha256:…> AQ_SMOKE_WORKER_IMAGE=<repo@sha256:…>`.

The private asset read probe from aq-git's protected build needs an
authorized grant and credentials, so it is not part of these checks. Run it
separately in the packaged central environment when authorized.
