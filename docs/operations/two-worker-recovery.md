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

The image backend still refuses in preflight and is not registered as a CI
job. CI runs only the driver tests, which are not image results.

Git workspaces X7a supplies the runtime the backend is to use
([checkpoint-runtime.md](checkpoint-runtime.md)): the `checkpoint-runtime`
and `checkpoint-template` targets of `Dockerfile.worker` and their CI
preflight. The rest of the backend is not built. Reading the pinned worker
(`vendor/worker-candidate.json`, aq-worker `d7e5762b`) and this server shows
that the cases above cannot be produced as written. The owner must choose a
path before the backend is written:

- **Successor after a disconnect.** The server starts no successor on its
  own when a node disappears. A replacement needs stop proof
  (`aq-profiled-state/src/replacement.rs`). The only external way to get it
  for a dead node is the owner revoking the node (`worker.revoke`,
  migration `0154_node_revocation_releases.sql`). That release excludes
  attempts that already have agent Graph operations.
- **Same edits on worker two.** On the managed path (no `node_git`), the
  agent's checkpoints stay in worker one's aq-git until a stopped capture
  exports them. `run-native` handles one attempt per fresh store, and
  `reconcile-native` does not salvage interrupted work into central Git
  (only service mode's `salvage_interrupted` does). A revoked attempt's
  successor starts from the launch export, not the checkpoint. A handoff
  candidate needs a recorded result with confirmed saved source
  (`profiled_execution/handoff.rs`).
- **Fixture agent.** The pinned `managed_checkpoint_agent.py` creates
  `check.sh` with mode `x` and requires a red first run. A successor that
  starts from its checkpoint fails before any request, so a handoff needs a
  successor-aware fixture in an extra test template.
- **Failed handoff.** When the handoff candidate is not ready, the server
  logs a warning and starts the successor from the original base
  (`profiled_execution/handoff.rs`, `ready_candidate`). It records no hold,
  reason or next action, so this case would fail against the current server.
- **Interrupted publication.** No public interface interrupts delivery
  between the push and the settlement. A blocked upstream leaves the result
  indeterminate, and recovery needs the operator command
  `result.publication.reconcile`.
- **Wrong or revoked grant.** The managed path fetches no Git grant. Grant
  refusals are observable only on the `node_git` path or by calling
  `GET /v1/git/grants/{attempt}` and the Git proxy directly with another
  node's credential.

The stack setup is also unproven in CI. `compose.dev.yaml`, aq-graph,
central aq-git, `scripts/profiled.py`, credential leases, `run-native` with a
sandbox launch, and publication to a remote have run only on the desktop
stack (`scripts/demo.sh`).
