# Two-worker recovery test

`scripts/handoff-smoke` runs the recovery cases of Git workspaces X7 against
the current product, through supported interfaces only. No case adds or uses a
server fault hook, failpoint or test-only gate. None exists.

| Case | Proves |
| --- | --- |
| `checkpoint-handoff` | Worker one's attempt saves a checkpoint. Its node service then stops gracefully (SIGTERM to `aq-worker run --service-config`). That posts `POST /v1/worker/handoffs` (an `attempt_handoffs` row with reason `service_stop`) and records the attempt's result with the saved work. Worker two continues from the candidate that `successor_base` (`crates/aq-server/src/profiled_execution/handoff.rs`) builds from that result, and finds the same edits. The parent settles once, and then the dependent is picked up from the settled commit. |
| `interrupted-publication` | The disposable upstream is taken offline during protected delivery. Once it is restored, the existing `result.publication.reconcile` command settles exactly once and unblocks the dependent. No duplicate attempt is made. |
| `wrong-grant`, `revoked-grant` | `GET /v1/git/grants/{attempt}` is refused in three situations: with another node's credential, for an attempt that does not exist, and after the owning node is revoked. Each refusal carries a status, a code and a diagnostic. No attempt is added. The managed handoff path itself fetches no grant. |
| `failed-handoff` | The predecessor's result is recorded, but central aq-git is unavailable, so the successor's candidate cannot be built. The task is held with the X7b refusal `handoff_candidate_not_ready`, which names its reason, the service, the next action and the predecessor. No attempt starts from the original base. Once aq-git is back, exactly one successor starts from the candidate. |

Out of scope (owner decision c2c9edf8, option c1):
- a successor after a node disconnects;
- the revoke-driven resume of a checkpoint's edits;
- aq-worker checkpoint salvage;
- any new publication-interrupt API.

These product gaps are tracked as separate tickets.

```sh
scripts/handoff-smoke --list
scripts/handoff-smoke --case checkpoint-handoff  # current CI selection
scripts/handoff-smoke --require-all              # full matrix, including pending fault cases
python3 scripts/test-handoff-smoke.py            # driver tests (recorded backend)
```

A run fails in any of these situations:

- The selection is empty, or names an unknown case.
- `--require-all` is given and a required case is skipped.
- A fixture is missing. Preflight checks every fixture before any resource is created.
- A case makes no assertion.
- A teardown action fails. Teardown runs in reverse order on success and on error.

## Image backend

`scripts/handoff_stack.py` needs Docker with BuildKit and the dedicated
rootless sandbox daemon (`scripts/ci-sandbox-socket`, `AQ_SANDBOX_SOCKET`).
It does the following:

1. Builds two targets of `Dockerfile.worker` from the pinned worker source
   ([checkpoint-runtime.md](checkpoint-runtime.md)):
   - `checkpoint-runtime`, the X7a native runtime;
   - `handoff-template`, the X7a template whose `/opt/aq/bin/claude` is
     `scripts/handoff-fixture-agent.py`.
2. Loads the template on the sandbox daemon and checks its fixture version.
3. Copies `aq-worker`, `aq-session-host`, `aq-agent`, the patched tmux, aq-git
   and the Git runtime out of the runtime image. Each program must match the
   SHA-256 the image recorded at build time.
4. Starts a disposable `compose.yaml` + `compose.dev.yaml` stack (PostgreSQL,
   Graph, central aq-git and the server built from this checkout with the
   repository's `ci-image` Cargo profile).
5. Seeds it with `dev-stack.py` against a local bare upstream
   (`/var/lib/aq/remotes/handoff.git` in central aq-git's disposable volume), enables settlement,
   and retires the E0 placeholder task.
6. Configures profiled execution with `scripts/profiled.py` (D1 delivery:
   fast-forward of the upstream's main), pinned to the copied programs and the
   template. Before recreating the server it creates the private 0700
   result-media root named by the generated `[result_media]` section, as
   `demo.sh media` does: the server opens that root at startup, never creates
   it, and exits without it. It also creates the private 0700 state directory
   that the generated native template names (`node/state` in the stack), as
   `scripts/node-run.py` does. Every node registration validates the enrolled
   template, and that check requires the directory before the service points
   each slot at its own state. It then checks the scoped-presence
   qualification that the template names, the same way the pinned aq-worker
   does before each slot registers. The check covers the
   `aq.scoped-material-presence-qualification/<name>` id, the pinned body, and
   the adapter, evidence, runtime and TTL that body names. It imports a
   disposable login generated at run time and passed only on stdin, which the
   fixture never uses.
7. Enrolls two service machines (`aq-worker service enroll`, one node each,
   distinct machine keys, configuration, state and runtime roots) and runs
   them as processes on the runner.

The nodes run on the runner rather than in containers because the docker-local
backend bind-mounts worker-side paths (the agent channel, the transcript and
the worker binary). The sandbox daemon resolves those paths on its own
filesystem.

The fixture agent acts according to the base it finds:

- **First attempt** (no `notes/checkpoint.txt`): makes the edit in
  `handoff_scenarios.PLAIN_EDIT`, records a checkpoint and waits; only a
  handoff ends it.
- **Successor**: checks the edit byte for byte, writes `resumed.txt` naming
  its digest, and concludes.
- **Dependent** (`resumed.txt` present): adds `dependent.txt` and concludes.

The driver reads facts from the following places:

- the sandbox (`/tmp/aq-handoff-fixture.json`);
- read-only SQL on the attempts, launch exports and execution grants for worker
  pickup, handoff rows and retained source receipts for checkpoint identity,
  and settlement and delivery evidence for the published commit;
- Graph `/ready`;
- the upstream's `main`.

Evidence goes to `$AQ_HANDOFF_EVIDENCE_DIR`, or to a temporary directory whose
path the run prints. `evidence.json` holds:

- the pinned worker and Git candidates;
- image IDs, the template's sandbox ID and the copied program digests;
- each case's outcome and assertion count, with a sanitized event timeline;
- transfer and receipt counts, measured store bytes, the node's peak RSS and
  timing;
- image and stack command records, and the command that reproduces the run.

`logs/` keeps the build, stack, node and SQL output. Credential-shaped values
are redacted.

Under GitHub Actions a failed run also prints up to eight `::error`
annotations. The first one for a failed case gives its error, the events it
reached, its measurements and the commands that failed. The others hold each
node's log tail, the server log tail and the handoff and refusal rows. A check
run's annotations can be read without repository access, for example from
`GET /repos/aq-platform/aq-server/check-runs/<job id>/annotations`. The job
log and the artifact both need credentials. When a wait times out, its error
names what was still missing. For pickup, that is the task's attempts and offer
refusals. For the checkpoint, it is the fixture's observation. For the graceful
stop, it is the handoff row, result head, source receipt IDs and source
transfers, each checked separately.

The driver stops a node with SIGTERM and waits for the `shutdown_grace_ms`
that enrollment wrote to its `service.toml` (120 s by default), plus the
service's 30 s stop margin and 30 s of slack. Only then does it kill the node.

CI runs `scripts/handoff-smoke --case checkpoint-handoff` in the `two-worker recovery`
job (`checkpoint-handoff` in `.github/workflows/ci.yml`). That job is part of
the `tests` aggregate and `FULL_ONLY` in `scripts/ci-scope.py`, and uploads the
`two-worker-recovery` artifact.

## Status

The owner's order is:

1. Get the plain `checkpoint-handoff` case green in that required job. The
   previous merge-queue run of the full matrix failed.
2. Qualify the fault cases and enable `--require-all` in the same job.

The image backend implements every case except one step: it does not yet
drive `result.publication.reconcile`, so `interrupted-publication` fails with
a pending error. That command is documented in
[retained-publication-recovery.md](retained-publication-recovery.md) as an
owner or supervisor `aq run` command for task-branch publication. Whether it
applies to this project's fast-forward delivery is still open.

The plain handoff's image result is pending. Its first packaged merge-group
run (50654662070) stopped in setup when the server recreated with the
generated `[result_media]` section exited. The root that section names did not
exist, and the server requires it at startup. Setup step 6 now creates it.
The second run (50662773108, group on main 006b407e) and the third
(50672101443, group on main 0d227fa3) completed setup. Both then timed out
after 600 s in `checkpoint-handoff`, waiting for the task to run on worker-one,
with no attempt and no offer refusal. Worker-one's log showed the cause. Its
enrolled native template names the state directory `node/state` in the stack,
which nothing had created, so every registration failed validation. The node
never registered, so it was never offered the task, and the server refused its
transport observations (403, no registered boot). Setup step 6 now creates the
directory. The pickup timeout also reports whether the node registered.

The fourth run (50694307060, group on main 66811b8b) got past that point and
timed out the same way. Worker slots 1 and 2 failed every attempt with
`presence qualification identity`, and the server refused their transport
observations (403, `identity=claimed`). `profiled.py` named the node's
scoped-presence qualification `aq.scoped-material-presence-qualification`
with no suffix. The deployment-name rename had dropped its original suffix.
aq-worker (`QualifiedPresenceProfile::from_definition`) and aq-server
(presence `Loaded::load`) accept only an id in that namespace with a suffix,
so no slot registered. `profiled.py` now generates
`aq.scoped-material-presence-qualification/claude-docker-local-result-local-v1`,
and `repin-template.py` selects that id by default. Setup step 6 fails
straight away, naming the problem, if the generated qualification would be
refused. Earlier driver fixes still apply. The stop waits out the `shutdown_grace_ms` that
enrollment always writes, plus the stop margin. A timed-out wait names the
missing evidence in a public annotation.
Read the hosted run's
`two-worker-recovery` artifact for the image scenario outcome. The driver
tests (`scripts/test-handoff-smoke.py`) exercise a recorded backend.

The X7b change (#972) is in main. A successor whose candidate is not ready is
held with a recorded `handoff_candidate_not_ready` refusal and never falls back
to the original base. The `failed-handoff` case asserts that hold.
