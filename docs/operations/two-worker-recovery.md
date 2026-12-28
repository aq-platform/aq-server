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
| `unlanded-publication` | **X7d, production publication path.** The parent is delivered by pull request through the fake forge (see "Production publication path" below). The forge is offline while delivery pushes the result, so the push never lands: no task branch, no settlement, and the dependent is not ready. Once the forge is back, the host's automatic re-send of a push proven not landed publishes it. If that does not happen within 300 s, the case runs the owner's `result.publication.redispatch` instead. Exactly one push lands and one pull request merges. The parent settles once, there is no second attempt, and the dependent starts from the merge commit. |
| `lost-publication-reply` | **X7d.** The forge applies the push but closes the connection before replying, so the pusher sees a transport failure while the task branch is at the result. The owner's `result.publication.reconcile` of the dispatched publication records it as `published`, and repeating the same reconcile operation returns the same receipt. No second push lands, one pull request merges, and the parent settles once. The dependent starts from the merge commit. |
| `wrong-grant`, `revoked-grant` | `GET /v1/git/grants/{attempt}` is refused in three situations: with another node's credential, for an attempt that does not exist, and after the owning node is revoked. Each refusal carries a status, a code and a diagnostic. No second attempt starts. An attempt that loses the offer race at proposal or accept (`409`) never starts; the server arbitrated it, so it is not counted as a duplicate (owner decision, X7e). The managed handoff path itself fetches no grant. |
| `failed-handoff` | The predecessor's result is recorded, but central aq-git is unavailable. The server holds the successor at initial composition (`source_observation`, reason `git_service_unavailable`), before its candidate step; the X7b refusal `handoff_candidate_not_ready` with a reason is accepted too (owner decision, X7e). No attempt starts from the original base. Once aq-git is back, exactly one successor starts from the candidate. |

Out of scope (owner decision c2c9edf8, option c1):
- a successor after a node disconnects;
- the revoke-driven resume of a checkpoint's edits;
- aq-worker checkpoint salvage;
- any new publication-interrupt API.

These product gaps are tracked as separate tickets.

```sh
scripts/handoff-smoke --list
scripts/handoff-smoke --case checkpoint-handoff  # one case only
scripts/handoff-smoke --require-all              # every required case
python3 scripts/test-handoff-smoke.py            # driver tests (recorded backend)
python3 scripts/test-handoff-forge.py            # the fake forge, with real git over TLS
```

Without `--case` a run selects every required case. A run fails in any of
these situations:

- The selection is empty, or names an unknown case.
- `--require-all` is given and a required case is skipped.
- A fixture is missing. Preflight checks every fixture before any resource is created.
- A case makes no assertion.
- A teardown action fails. Teardown runs in reverse order on success and on error.

CI run 51068388492 passed all four cases (34 assertions) but left sandbox
container `eae699fcdd63`. The cleanup gap was in `checkpoint-runtime.py`:
`Session.cleanup` removed sandbox images and counted containers, but never
removed sandbox containers. Stopping a worker service does not guarantee
agent removal because it can leave agents for re-adoption. Teardown now
force-removes running and stopped containers selected by the session's
loaded template images before removing those images. It retries removal
three times, with one-second waits and fresh inventories to handle concurrent
automatic removal. Remaining container IDs and inventory failures are recorded
in cleanup evidence and fail the handoff run. Containers using unrelated
templates are reported if present on the dedicated daemon, but never removed.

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
- image and stack command records, and the command that reproduces the run;
- `backend_identities.timings`: durations in milliseconds for image preparation,
  runtime extraction, stack startup, seeding, execution configuration, each
  condition wait and each worker service stop. Failed phases retain their
  timing too. Case `duration_ms` includes that case's teardown, so a slow
  revoked-node shutdown is counted even after its grant assertions pass.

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

CI runs `scripts/handoff-smoke --require-all` in the `two-worker recovery`
job (`checkpoint-handoff` in `.github/workflows/ci.yml`). It downloads the
`lfs-custody-images-*` artifacts built in parallel by the worker, server and
Graph entries of `lfs-custody-images`. Both recovery suites use those same
images from the same workflow revision. `AQ_HANDOFF_IMAGES_DIR` enables the
existing loader, which checks the source revision, Cargo profile and loaded
image ID before using each image. Local runs still build their own images
unless that variable is set.

Every required case still runs on one shared disposable stack with
`--require-all`. The job remains part of the `tests` aggregate and `FULL_ONLY`
in `scripts/ci-scope.py`, and uploads the `two-worker-recovery` artifact.
Each image artifact also retains `logs/<group>/commands.json`, whose build
and save command timestamps measure image preparation separately from the
recovery job's image loading, stack startup and case durations.

### Wall-time investigation

Hosted run [50977904126](https://github.com/aq-platform/aq-server/actions/runs/50977904126),
job [157378891951](https://github.com/aq-platform/aq-server/actions/runs/50977904126/job/157378891951),
ran from 05:06:59 to 05:28:34 UTC on 2026-12-22: **21m35s**. The GitHub
jobs API reports 9s starting the sandbox daemon and **21m17s** in
`handoff-smoke --require-all` (05:07:14–05:28:31). The task's retained
measurements identify about 312s in `revoked-grant` and about 50s from owner
stop to successor pickup. Detailed historical job logs require repository
admin access (the logs API returned HTTP 403), so the historical split between
image builds and stack startup has not been independently measured here.

The workflow previously built the worker runtime/template, server and Graph
inside this job, sequentially, despite also building the same images for LFS
custody. Sharing the existing parallel image jobs removes those builds from
the recovery runner and avoids duplicate compilation. It adds no new image
jobs and changes neither the 15-minute budget nor case assertions or service
shutdown grace. The phase timings above expose the remaining waits rather
than inferring them from total job duration. A hosted run on main must still
confirm the recovery job is below 15 minutes; measure the image jobs and the
workflow critical path as well, since image preparation is now a dependency.

## Status

**`checkpoint-handoff` is green (2026-12-22).** Hosted run
https://github.com/aq-platform/aq-server/actions/runs/50958993523 (branch
`pin-worker-finishing-slots`, aq-worker pinned at 3ebb6195) passed with 18
assertions. Measurements: checkpoint 3.1 s, owner stop to handoff 28.0 s,
successor pickup 21.7 s, 2 source exports, 2 receipts.

The race that blocked it is fixed in aq-worker #367. In run 50941337944 the
server settled the successor as "stopped, slot freed" one second after its stop
receipt and before its source push and result. The push got `409 Conflict`
and the result was lost to a replacement attempt. The worker now lists a slot
as `finishing_attempt` from its attempt's stop until the attempt settles, and
waits for the server to accept that listing before it reports the stop.

Not yet passing:

- `wrong-grant` and `revoked-grant` (run 50947119668, before the race fix).
  - `wrong-grant`: both refusals were recorded. The "no duplicate attempt"
    check failed because the task also had two attempts on worker one's slot 2
    that failed at preparation (`409 Conflict` on `/v1/worker/profiled-v2/proposal`
    and `/accept`) and never started.
  - `revoked-grant`: `worker-revoked` never registered. Its runtime path is
    longer than the other workers' and exceeds the 103-byte socket limit
    ("socket path … exceeds 103 bytes; shorten runtime_root").
- `failed-handoff` (run 50961742448). The owner stop recorded its handoff.
  The driver withholds the candidate by stopping the aq-git container, and the
  server then holds the task earlier, at initial composition
  (`source_observation`, `git_service_unavailable`), never reaching the handoff
  candidate step that records `handoff_candidate_not_ready`.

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
  requires. The driver originally built aq-graph at the contract's
  `source_revision` (from `protocol/agent-access/v1/upstream/manifest.json`).
  A local run with that Graph got past the Graph read and stopped at the
  bundle check above. The registration route also needs workspace provisioning,
  added in aq-graph #20 after that contract revision. The shared recovery
  image uses its descendant 188f2a2548c1, which includes both capabilities.

The grant cases record the status the owning node reads. Under D1 no node Git
grant is issued, so the owner may read 404 "no git grant"; it must never be
refused for authority.

## Production publication path (X7d)

The X7 cases deliver the seed project by D1 fast-forward, which writes no
`delivery_git_grants` or `delivery_pushed_results` row. So
`result.publication.reconcile` answered 400 "exact retained result not found"
for them, and a push to an offline upstream ended as `rework_required`
(`delivery_unpublished`). Each publication case registers a separate forge repository and project.
This isolates its starting commit from the previously observed main of the
other case. Both use the dashboard registration path.

- **Fake forge.** `scripts/handoff_forge.py` runs as the Compose service
  `forge` and plays github.com. It is started only when a selected case names
  the `forge` fixture: `--require-all` selects it, and `--case
  checkpoint-handoff` does not.
  - Git smart HTTP is served over TLS through `git http-backend`. On the stack
    network the service carries the alias `github.com`, and its certificate
    comes from a CA generated for the run. Central aq-git trusts that CA
    through its system CA bundle, a read-only mount.
  - Every git request needs an installation token that the forge issued.
  - The REST and GraphQL API answers at the Enterprise-style base
    `http://forge:8080/api/v3`. It covers what onboarding, publication, the
    pull request and the merge read: installation and central-Git tokens,
    repository, branch rules, branches, `matching-refs`, `compare`, pulls,
    merge, checks, contents and `LOOK`. Any other request answers 404 and is
    recorded in the forge's events.
- **Vault and aq-git configuration.** `scripts/handoff_publication.py`
  appends `[onboarding]`, `[delivery]` (with `git_http_socket`) and
  `[delivery.github]` to the disposable vault. It also generates the App's
  RSA key, shares the private grant directory (0700) between the server and
  aq-git, and writes aq-git's credential map with the `aq-github-app`
  (`github_app`) profile.
- **Registration.** The project is registered through the dashboard route
  `POST /api/repositories/projects`, with mode `existing` and profile
  `aq-github-app`, until it is `bound`. That route enrolls it for delivery.
  The driver then sets `project.<id>.delivery.required_checks` to `[]`. Each
  case seeds its own main with the `settled` base, so the fixture
  agent concludes at once.
- **Server image.** Use the shared LFS image with scoped playbooks for
  delivery. The fixture seeds the server before it provisions execution.
  Enabling the one-time provider import at first boot would freeze the
  empty configuration and reject the execution settings on restart.
- **Fault modes.** The forge's control port sets its git transport:
  - `online`;
  - `offline`: Git refuses updates to task refs during receive-pack. Read-only preflight still works;
  - `lost_reply`: a push runs to completion, then its reply is lost.

  `once` returns to `online` after the first push it affects. These modes are
  the disposable upstream's own behaviour; the product sees them only through
  its ordinary Git transport. Neither the server nor aq-git has a fault hook
  or a test-only gate, and the recovery commands are the released ones.

The evidence of each publication case contains:
- the forge's mode changes;
- the publication operations and the `result.publication.show` answer;
- the reconcile or redispatch receipt;
- the pushes that landed (`landed`);
- the pull requests;
- the settlement.
