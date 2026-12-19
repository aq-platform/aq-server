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
