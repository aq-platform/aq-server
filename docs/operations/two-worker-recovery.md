# Two-worker recovery test

`scripts/handoff-smoke` runs the recovery cases of Git workspaces X7 against
the current product, through supported interfaces only. No case adds or uses a
server fault hook, failpoint or test-only gate. None exists.

Every task runs on the `fixture` harness (aq-worker
`aq_handoff_note::harness::FIXTURE_HARNESS`): Claude's docker-local result
recipe, run with the template image's own CLI, which in the handoff template is
the scripted agent `scripts/handoff-fixture-agent.py`. The fixture has no harness
catalog entry, so the node installs no CLI bundle and no provider login is
used. The server offers it only to a node whose configuration declares it.
Setup declares it on both workers (`AQ_STACK_HARNESS=fixture` for
`scripts/profiled.py`) and saves three Settings documents copied from the
server's defaults: the `fixture-sandbox` execution profile, the
`fixture-developer` role and the `fixture` intelligence profile.

| Case | Proves |
| --- | --- |
| `checkpoint-handoff` | Worker one's attempt saves a checkpoint. The owner then stops worker one's machine (the `worker.stop` action, `POST /api/v1/actions`). The server records an `attempt_handoffs` row with reason `owner_stop`, the node stops the agent and records the attempt's result with the saved work, and its service then stops gracefully (SIGTERM to `aq-worker run --service-config`). A SIGTERM alone hands nothing off: since aq-worker #333 (P20) a service stop leaves a running agent for re-adoption. Worker two continues from the candidate that `successor_base` (`crates/aq-server/src/profiled_execution/handoff.rs`) builds from that result, and finds the same edits. The parent settles once, and then the dependent is picked up from the settled commit. |
| `interrupted-publication` | **Not part of X7; a known product gap (owner decision 2026-12-21).** Optional and never selected by default. The intent: the disposable upstream is taken offline during protected delivery; once it is restored, the existing `result.publication.reconcile` command settles exactly once and unblocks the dependent, with no duplicate attempt. See "Known gap: interrupted publication" below. |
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
scripts/handoff-smoke --case checkpoint-handoff  # the plain handoff only
scripts/handoff-smoke --require-all              # every required case (interrupted-publication is optional)
python3 scripts/test-handoff-smoke.py            # driver tests (recorded backend)
```

Without `--case` a run selects every required case. A run fails in any of
these situations:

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

**Not green (2026-12-22). Blocked by a server/worker race at attempt end.**

Hosted run https://github.com/aq-platform/aq-server/actions/runs/50941337944
(head 16e9d673b; aq-worker pinned at 54aa2f7a with the fixture harness and the
Podman copy-back fix) got through the handoff. Worker one ran the fixture, which
saved its checkpoint. The owner stop recorded an `owner_stop` handoff with
candidate 3ba29831, and that candidate descends from the saved checkpoint. The
successor started on worker two from 3ba29831. It made its edit and its agent
commit, then exited. Worker two's copy-back from the stopped Podman container
succeeded.

The successor never reported a result. At 01:24:50 the server's stopped-attempt
settlement (aq-server 55f9b988, 2026-12-20) settled it: "effects terminal, source
retained". This was one second after its stop receipt and before the worker's
source push. At 01:24:51 the worker's push was refused with `409 Conflict`, and
worker two held its slot as `result_source_retention_failed`. The server then
admitted a replacement attempt. The case timed out after 600 s waiting for the
result.

The settlement owner reads "a fresh slot report that does not list the slot" as
"slot freed". aq-worker's slot report lists only slots held for recovery, and a
slot that is still finishing its attempt is not one of them. In this run the
stop receipt came before the source push and the result, and a settlement sweep
fell in between. The end of an attempt changed in aq-worker after the deployed
c4f7411b (3756b642 and 44149ca6, 2026-12-20). The live server's settlements of
c4f7411b attempts show `result=true`, so the result reached them first. That
points to production meeting this race once a worker built from current
aq-worker main is rolled out (inferred, not reproduced on a live node). The fix
is a product change, outside X7.

Earlier blocker, fixed: a stopped Podman container's archive names its members
`/...` rather than `work/...`, and aq-worker main since f4cce4aa refused every
such copy-back. Fixed in aq-worker #364 (54aa2f7a); the hosted run above
copied back from worker two's stopped Podman container.

Seen on the way, and handled in the driver:

- `scripts/profiled.py` named the three refresh-profile definitions without
  their namespace suffix (`aq.accepted-preparation-refresh-policy/<profile>`
  and the two refresh qualifications), so the proposal route was never
  mounted (404 on every launch).
- The long phase (schema 3) admits only catalog docker-local harnesses
  (`PhasePolicy::validate_for_manifest`), so the fixture runs the short phase:
  schema 2, a 120 s execution lease, the short refresh contract. The fixture
  reports no observations, and a successor that ran past 120 s lost its grant
  ("the attempt grant ended"). The cases' attempts are shorter than that.
- `Dockerfile.worker`'s `checkpoint-build` passed
  `--features aq-worker/project_environments`. aq-worker's self
  dev-dependency takes that name, so Cargo enabled nothing, and the agent
  channel had no checkpoint route (404 on `/v1/agent/workspace/commits`).
  `packaging/native-runtime/Dockerfile` in aq-worker uses the same flag (fixed on
  aq-worker `fix/native-runtime-features`; the published worker image builds
  with `-p aq-worker --features` and was never affected).
- Since aq-worker #333 (P20), a service stop leaves a running agent for
  re-adoption and posts no handoff. The case hands off with the owner's
  `worker.stop` action, then stops the service, then lets the machine take
  work again (`worker.start`). Owner decision: this owner-stop handoff is
  what "graceful stop" means for X7.
- The node's result commit builds on the agent's checkpoint, so the case
  checks ancestry in central aq-git, not equality.

Before the fixture harness: selection refused every launch with
`harness_bundle_unavailable` (`aq_selection::harness_catalog::check_model`),
because the checkpoint runtime reports no installed bundle.

Driver fixes on the way to this point, each from a failed run:

- Runs 50654662070, 50662773108, 50672101443 and 50694307060 (merge group)
  failed on setup gaps that the driver now covers: the `[result_media]` root,
  the node state directory, and the presence qualification id suffix.
- Run 50830312841 (dispatch, b38a8178): every slot reported "launch template
  image not resolved". aq-worker's docker-local backend accepts only a
  digest-pinned template reference. The driver now takes it from the sandbox
  daemon's `RepoDigests`.
- Runs 50836506442 (e1b5d4d3) and 50842280645 (3036b997): every poll was
  refused at "Graph task context read", and task admission answered 503
  "Graph read unavailable". The Graph that compose.dev.yaml builds by default,
  and the released image in compose.yaml, both answer Context without
  `omitted_relationships`, which the server's retained Graph contract
  requires. The driver now builds aq-graph at the contract's
  `source_revision` (from `protocol/agent-access/v1/upstream/manifest.json`).
  A local run with that Graph got past the Graph read and stopped at the
  bundle check above.

The grant cases record the status the owning node reads. Under D1 no node Git
grant is issued, so the owner may read 404 "no git grant"; it must never be
refused for authority.

## Known gap: interrupted publication

`result.publication.reconcile` does not apply to this stack's D1 fast-forward
delivery. Reconcile resolves the result through
`aq_delivery::retained_publication::identity`. That needs a
`delivery_git_grants` row and a `delivery_pushed_results` row on
`refs/heads/aq/<task>`. D1 attempts have neither, so it answers 400 "exact
retained result not found". A D1 push to an offline upstream is a definitive
aq-git rejection (`preflight_observation_unavailable`). The evidence is
recorded as unpublished, and settlement is `rework_required`
(`delivery_unpublished`). Nothing retries, and a replacement is held with
`replacement_after_unpublished_delivery_needs_new_source`. Recovering it needs
a product change, so the case is optional and never selected by default.
