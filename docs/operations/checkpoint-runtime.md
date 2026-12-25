# Managed checkpoint test runtime (CI only)

Git workspaces X7a supplies a reusable runtime for the managed checkpoint
qualification. X7 extends it to a second node; this document is its
interface. Nothing here is pushed, deployed or given credentials. The
production `worker` and the `synthetic-runtime` targets are unchanged: the new
stages are appended to `Dockerfile.worker` after every product target.

## Pinned inputs

Every input is pinned, and the driver refuses a mismatch before anything is built.

| Input | Identity |
| --- | --- |
| Worker source | aq-worker `e7c19cdb149e35bf57511c21cee21632b8f5bcae` (0.5.1), `vendor/aq-worker-source.tar.gz` SHA-256 `763a66f27331bd0a31d5843e4fb9e047b7ddcdf616e32954ee5dc6dc76843752` |
| aq-git | 0.2.0 at `1b13a48ca41847a02314bad6d500d61cda753e0d`, source archive `13ea6cd9707e80462bf831211da9fb2eb3ec4de94ed263905996fe70c5122857`, built by worker-base's `aq-git-build` stage (attestation `/usr/share/agent-q/aq-git-build.json`) |
| Git / Git LFS | 2.56.0 (`26c56c296b38c0695b26fa95f475f1d01704d2d38e73465ca30b0b2f5dc789d3`) / official 3.8.1 (`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`), from worker-base |
| tmux | 3.4 (`551ab8dea0bf505c0ad6b7bb35ef567cdde0ccb84357df142c254f35a23e19aa`) with the worker's `packaging/tmux/tmux-3.4-vs16-padding.patch` (`2d87c9026274d8d024114eea34524c9edab7d7e1f640c852d98a38e6cd4dabf4`) |
| Fixture | the worker archive's `tools/qualification/`: `qualify-managed-checkpoints.py` `500ab378…4f02db`, `managed_checkpoint_agent.py` `89aa2162…e81d4`, `tests/test_managed_checkpoints.py` `f81fb9f3…a8bbf2` |
| Builder / base | `rust:1.96.1-bookworm@sha256:a339861a…02663`, `debian:bookworm-slim@sha256:99c0b25c…6f3` |

`python3 scripts/checkpoint-runtime.py inputs` prints these identities and
the full digests of the archive members it read. The worker, session host and
agent client are built with the CI image profile on every run, so their bytes
are not pinned in advance. Each image records its own installed identities
when it is built, and every CI run retains them as evidence (see below).

## Targets

`Dockerfile.worker` adds five CI-only stages:

- `checkpoint-inputs` verifies the archive again and extracts only the
  fixture, the native pins and the tmux patch.
- `checkpoint-tmux` builds patched tmux 3.4 with libevent linked statically.
- `checkpoint-build` is `FROM build`. It builds `aq-worker` with
  `-p aq-worker --features project_environments`, then `aq-session-host` and
  `aq-agent`, from the same verified source. It does not copy
  `packaging/native-runtime/Dockerfile`'s `--features aq-worker/project_environments`:
  aq-worker's self dev-dependency takes that name, so Cargo enables nothing and
  the agent channel has no checkpoint route.
- `checkpoint-runtime` is `FROM worker-base`.
- `checkpoint-template` is the matching Docker-local template.

The runtime image (`checkpoint-runtime`) contains:

| Path | Content |
| --- | --- |
| `/usr/local/bin/aq-worker`, `aq-session-host`, `aq-agent` | the native worker and companions, one revision |
| `/usr/local/bin/aq-git`, `/opt/aq-git-runtime/bin/{git,git-lfs}` | from worker-base |
| `/usr/local/bin/tmux` (also `/usr/bin/tmux`) | patched tmux 3.4 |
| `/opt/aq-checkpoint/qualification/` | the deterministic fixture and its tests |
| `/usr/share/agent-q/checkpoint-runtime.json` | installed identities recorded at build time (program paths, SHA-256, sizes, versions, fixture digests) |
| `/usr/share/agent-q/checkpoint-native-pins.json`, `checkpoint-tmux.patch` | the worker source's own pins and patch |
| `/usr/local/lib/aq-checkpoint-runtime-probe.py` | the probe (`scripts/checkpoint-runtime-probe.py`) |

It also has Bash, curl, procps, Python 3.11 and tini. It runs as UID 10001
with entrypoint `tini -- aq-worker`.

The template (`checkpoint-template`) has Bash, `/usr/bin/python3`, curl,
patched `/usr/local/bin/tmux`, and users `runner` (10001) and `agent` (10002).
The fixture agent is installed as `/opt/aq/bin/claude`, so
`claude --version` reports `2.1.318 (deterministic AQ qualification fixture)`.
`/usr/share/aq-sandbox/checkpoint-template.sha256` records its digests.

## Build and run

These commands need Docker with BuildKit. Use `AQ_IMAGE_CARGO_PROFILE` to
override the default `ci-image` profile.

```sh
python3 scripts/checkpoint-runtime.py build     # prints both image IDs
```

This is equivalent to running the following for each target, from a context
holding only the files in `CONTEXT_FILES`:

```sh
docker build -f Dockerfile.worker --target checkpoint-runtime \
  --build-arg AQ_SOURCE_REVISION=e7c19cdb149e35bf57511c21cee21632b8f5bcae \
  --build-arg AQ_WORKER_ARCHIVE_SHA256=763a66f27331bd0a31d5843e4fb9e047b7ddcdf616e32954ee5dc6dc76843752 \
  --build-arg AQ_VERSION=0.5.1 --build-arg CARGO_PROFILE=ci-image -t aq-checkpoint-runtime:local .
```

Hosted CI runs the whole preflight. It starts the dedicated rootless daemon
first, never the runner's Docker socket.

```sh
scripts/ci-sandbox-socket            # exports AQ_SANDBOX_SOCKET and XDG_RUNTIME_DIR
AQ_CHECKPOINT_EVIDENCE_DIR=/tmp/checkpoint-evidence python3 scripts/checkpoint-runtime.py ci
```

`ci` runs these steps in order:

1. Verify the inputs.
2. Check the dedicated daemon is rootless with systemd cgroup v2.
3. Build both targets.
4. Require that the runtime's recorded identity names the pinned worker.
5. Save the template and load it on the sandbox daemon. The template's
   identity is the config digest in the saved archive. Podman names the
   loaded image by that digest. A build daemon that uses the containerd
   image store names the same image by its manifest digest instead, so the
   two image IDs differ. The sandbox image ID must equal the config digest.
   That digest, not the build daemon's ID, goes to the probe and to X7.
6. Launch the template there with `--network none`. It checks the Claude
   fixture version, Python, curl, Bash and tmux.
7. Launch the runtime on the build daemon with `--read-only`,
   `--cap-drop ALL`, `--network none` and the socket owner's UID. The
   socket's directory is mounted at `/run/aq-sandbox`. The runtime runs
   `probe check`, which:
   - compares every program and fixture file with the recorded identities,
     and requires the pinned versions and aq-git's attestation digest;
   - runs `ldd` on every dynamic ELF;
   - checks `aq-worker run-native/check-native/git-features --help`,
     `aq-agent result submit/status --help`, the session host loader and
     aq-git's pinned operation contract;
   - starts a private tmux server and checks the VS16 width model;
   - requires that the socket is a socket owned by the non-root worker UID,
     on a rootless systemd cgroup v2 daemon, with the template present;
   - runs `AgentAndPublication` (8 tests) and `CentralBootstrap` (1 test)
     with `AQ_CHECKPOINT_TEST_GIT=/usr/local/bin/aq-git`. Exactly those 9 must
     pass. Any skip, failure, missing test or extra test fails the run.

`ci` always removes the probe container, the template on the sandbox daemon
and both host images. It records the remaining sandbox containers and writes
`checkpoint-runtime.json` with commands, logs, images, identities, probe
evidence and cleanup. The CI job `native checkpoint test runtime` uploads it
as the `checkpoint-runtime` artifact.

It fails, with the reason in the evidence, on any of these:

- a missing artifact: input file, archive member, program, fixture file,
  Docker, `AQ_SANDBOX_SOCKET` or the socket itself;
- a bad input hash or embedded commit;
- Dockerfile pins that drifted from the worker's `pins.json`;
- a failed build or launch;
- a changed installed byte;
- a skipped required test.

## Consuming it in X7

Take the image IDs and installed digests from the evidence of the run you
rely on: `images.checkpoint-runtime` (build daemon ID),
`sandbox_template.sandbox_image_id` (the template's ID on the sandbox daemon,
equal to `sandbox_template.config_digest`), and the `identity` and `probe`
sections. `images.checkpoint-template` is the build daemon's ID for the
template; it can be a manifest digest that the sandbox daemon does not use.
Rebuilt binaries have new digests. Configure the node for the ordinary
managed checkpoint path:

- Executor `claude-docker-local-result-local-v1`. Host `helper` is
  `/usr/local/bin/aq-session-host` and `tmux` is `/usr/local/bin/tmux`, each
  pinned by the digest in the identity record. Set
  `claude_executable: /opt/aq/bin/claude` and `template` to
  `sandbox_template.sandbox_image_id`, which must also appear in
  `docker_local.templates`.
- Leave `agent_channel` at its default, which is required.
- Omit `node_git` and disable direct workspace push on the binding (managed
  bundle path).
- Use `docker_local.socket` `/run/aq-sandbox/podman.sock`, owned by the
  worker UID.
- Run `/opt/aq-checkpoint/qualification/qualify-managed-checkpoints.py` with
  `--worker /usr/local/bin/aq-worker --aq-git /usr/local/bin/aq-git --publication-path managed`,
  as described in the worker's `docs/operations/managed-checkpoint-qualification.md`.
  Generate any lease material the Claude material owner needs as disposable
  fixture material on the disposable server.

This preflight does not run `run-native`, an aq-server, a provider, a lease,
or a second node. Those, and confirming that the template is accepted by a
live Docker-local launch, belong to X7.

## Local checks without Docker

```sh
python3 scripts/test-checkpoint-runtime.py -v            # driver, probe and refusals
python3 scripts/checkpoint-runtime.py fixture-tests      # the 8 AgentAndPublication tests
AQ_CHECKPOINT_TEST_GIT=/path/to/pinned/aq-git \
  python3 scripts/checkpoint-runtime.py fixture-tests --require-central   # plus CentralBootstrap
```
