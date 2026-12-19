# Two-worker recovery test

`scripts/handoff-smoke` runs the recovery cases of Git workspaces X7. Each
case runs against a backend through public interfaces:

| Case | Proves |
| --- | --- |
| `checkpoint-handoff` | Worker one saves a managed checkpoint. Worker one and the upstream remote then disconnect and the server restarts. Worker two resumes from the checkpoint commit with the same edits. The retained operation identity still resolves, and a repeated reconciliation leaves one settlement. The dependent starts from the settled result. |
| `interrupted-publication` | Protected delivery is interrupted after the push. Reconciliation settles once and unblocks the dependent. No duplicate attempt is made. |
| `wrong-grant`, `revoked-grant` | A grant for another attempt or revision, or a revoked grant, launches nothing. The refusal is diagnosable, and no attempt is added. |
| `failed-handoff` | Worker two cannot get the candidate. The hold names its reason, the responsible service, the next action and the last change. No attempt is spent. Recovery resumes the same candidate once. |

```sh
scripts/handoff-smoke --list
scripts/handoff-smoke --require-all              # CI selection: every required case
scripts/handoff-smoke --case checkpoint-handoff  # one case while developing
python3 scripts/test-handoff-smoke.py            # driver tests (recorded backend)
```

A run fails in any of these situations:

- The selection is empty, or names an unknown case.
- `--require-all` is given and a required case is skipped.
- A fixture is missing. Preflight checks every fixture before any resource is created.
- A case makes no assertion.
- A teardown action fails. Teardown runs in reverse order on success and on error.

Evidence goes to `$AQ_HANDOFF_EVIDENCE_DIR`, or to a temporary directory whose
path the run prints. `evidence.json` contains:

- the pinned `worker-candidate.json` and `git-candidate.json`
- the backend's image identities
- each case's outcome and assertion count
- a sanitized event timeline
- transfer and receipt counts
- measured store bytes, memory and timing
- the command that reproduces the run

Credential-shaped values are redacted.

`scripts/handoff_scenarios.py` provides the reusable parts:

- the runner
- deterministic synthetic repositories: a plain parent change, the X5 LFS
  repository (built without git-lfs, with independently computed digests)
  and the X5 parent and child gitlink pair
- wrong and revoked grant mutations
- measurement helpers

## Image backend status

The image backend needs digest-pinned images in
`AQ_HANDOFF_NATIVE_RUNTIME_IMAGE` and `AQ_HANDOFF_TEMPLATE_IMAGE`. It also
needs the dedicated sandbox daemon from `scripts/ci-sandbox-socket`.

The native runtime image is a worker runtime that can execute
`aq-worker run-native` with a deterministic agent. That requires the worker,
the session host, the agent client, tmux and a harness executable, all built
from the vendored worker candidate. The product `Dockerfile.worker` ships only
`aq-worker` and the Git runtime. Its legacy `synthetic-runtime` target drives
`run-execution`, which cannot validate this path.

Until such a runtime is packaged, the image backend refuses in preflight. It
names each missing prerequisite and is not registered as a CI job. CI runs
only the driver tests, which are not image results.

### Path to a deterministic native runtime

The pinned worker source (`vendor/worker-candidate.json`, aq-worker
`d7e5762b`) already provides a deterministic agent path. A worker-source change
is not needed for it:

- Building `aq-worker` with `--features test-support` adds
  `run-native --development-loopback --development-provider http://127.0.0.1:PORT/`
  (`crates/aq-worker/src/bin/aq-worker/native_fixture.rs`). Real Codex then
  talks to a local scripted Responses endpoint instead of OpenAI, as
  `tools/packaging/probe_codex_tools.py` does in the worker repository.
  Production builds omit the flag.
- The fixture refuses unless the worker binary is confined at
  `/opt/aq-qualification/aq-worker` on a read-only mount
  (`native_fixture::verify_environment`). The worker's
  `scripts/native-runner-fixture.py` shows the expected state layout.
- The executor is `codex-trusted-node-named-readonly-result-local-v1`. aq-server
  already has the server half (`profiled_execution/producer/result_startup.rs`).
  The only server-backed `run-native` configuration in this repository,
  `scripts/profiled.py`, defines `claude-docker-local-result-local-v1` with a
  real Claude credential. So the image backend also needs Codex intelligence and
  profile definitions with program pins observed in the built image.
- The worker's `packaging/native-runtime/Dockerfile` builds the worker, session
  host, `aq-agent`, aq-git, Git, Git LFS, tmux and Codex. It builds
  `project_environments`, not `test-support`. So the test runtime needs a CI-only
  variant of that recipe, and the result must never be pushed.

Each of these steps has to be built and run with Docker and the sandbox daemon.
No result exists yet.
