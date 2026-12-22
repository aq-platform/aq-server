# Git qualification (private GitHub and Docker Desktop)

Git workspaces X8. `scripts/git-qualification.py` runs five independent
stages against one packaged candidate, which is the server image digest from
the signed release receipt of a protected main build. It writes one report per
candidate. X9 reads these reports for its staged rollout.

The driver runs in two places, and their results never mix:

| Where | Mode | What it proves |
| --- | --- | --- |
| `ci.yml` job `git qualification driver (fixtures)` | `fixture` | That the driver logic and its negative paths work. Fixtures are generated `file://` repositories, the GitHub API is a local stub with fake tokens, and Docker is the runner's Linux daemon. **This is not GitHub or Docker Desktop evidence.** |
| `git-qualification.yml` in the protected `git-qualification` environment | `trusted` | Live evidence for the candidate once each prerequisite exists. |

## Stages

| Stage | Checks | Prerequisites |
| --- | --- | --- |
| `pinned_logo` | Reads `ElectricJack/moss-and-spade-business-logic` at `f0acf853…` read-only. Checks that `design/moss-and-spade-logo.png` is a 131-byte pointer to a 150842-byte object. Hydrates the object through the packaged central Git LFS read probe and checks it against the pointer's SHA-256. Checks that an unrelated local commit leaves the pointer blob unchanged. | `git`, `git-lfs`, approved bindings, a read token for the owner, `AQ_QUAL_CENTRAL_LFS_URL` |
| `six_pins` | Reads `aq-platform/agent-queue` at `de1cf580…` read-only. Requires exactly the six gitlinks in `scripts/git-qualification.json`, each equal to its approved commit. Each `.gitmodules` URL must name the approved repository; it is compared and never fetched. Each child is fetched only from its approved repository, and each listed file must have its approved SHA-256. | `git`, approved bindings (`pins`), read tokens |
| `private_publication` | Works in the approved disposable private repository only. Makes a code-only commit (with no LFS objects) and two asset versions, publishes them with node Git to `aq-qualification/<digest[:12]>`, downloads both versions fresh and checks their SHA-256 against what was published, then deletes the run branch. | `git`, `git-lfs`, approved bindings (`disposable.publication`), a write token |
| `submodule_checkpoint` | Runs the single-child checkpoint and cold resume scenario: build a child under Docker, save a parent edit, restart the server, then restore on a second clean node after child main advances, with child squash and parent retry. The driver validates the scenario's evidence (see the seam below). | `AQ_QUAL_CHECKPOINT_SCENARIO`, disposable parent and child |
| `docker_desktop_copyback` | Copies a workspace into a container and back with `docker cp`, covering bytes, modes, symlinks, a writable `out/` tree and a mixed child asset. The stage passes only when `docker info` reports `Docker Desktop` **and** `submodule_checkpoint` passed with `runtime: docker_desktop`, which supplies the cold handoff. On any other daemon the result is stored as `evidence.linux_simulation` and the stage stays `pending` / `docker_desktop_absent`. | `docker`, a Docker Desktop daemon, the scenario on Docker Desktop |

Each stage measures transfer counts (Git objects and KiB, LFS objects), disk
bytes, peak child RSS (KiB) and restore or copy-back time.

## Report (`aq-git-qualification-1`)

The report path is `<report-dir>/sha256-<64 hex>.json`, named by the candidate
digest. Writes are atomic.

```json
{
  "schema": "aq-git-qualification-1",
  "candidate": {"digest": "sha256:<64 hex>", "commit": "<40 hex main commit>"},
  "mode": "trusted",
  "updated_at": "2026-12-22T12:00:00Z",
  "stages": {
    "<stage>": {
      "subject": {"candidate": {"digest": "sha256:<64 hex>", "commit": "<40 hex>"}, "mode": "trusted", "stage": "<stage>"},
      "status": "pass | fail | pending",
      "outcome": "passed | <code below>",
      "prerequisite": "<name> | null",
      "detail": "<redacted text>",
      "evidence": {"...": "stage specific; see the script"},
      "checked_at": "<UTC>",
      "checks": 1,
      "next_check_at": "<UTC> | null",
      "fingerprint": "sha256:<prerequisite state>"
    }
  }
}
```

Rules for consumers (X9):

- Accept a stage only from a report whose `mode` is `trusted` and whose `candidate.digest` is the exact digest being rolled out. Fixture reports are never evidence.
- `pass` is the only passing status. `pending` means "not yet verifiable": its `prerequisite` names what is missing. `fail` means the candidate or a fixture is wrong.
- Stages are independent. Gate each rollout stage only on the qualification stages it needs.
- The driver refuses to merge a run into a report whose `schema`, `candidate` or `mode` differs, so a replayed report cannot pass as another candidate.
- A stage absent from `stages` has never been checked. Treat it as pending.
- Stage subjects bind observations to the report candidate, mode and stage.
  Earlier observations without a subject are rechecked. See the
  [staged rollout runbook](git-workspace-rollout.md).

### Outcomes

Each outcome has a distinct code, and every `detail` is redacted.

| Outcome | Status | Meaning |
| --- | --- | --- |
| `missing_tool` | pending | `git`, `git-lfs` or `docker` is not installed (named) |
| `missing_credentials` | pending | There is no private token directory, or the owner's token is missing |
| `missing_installation` | pending | The GitHub App is not installed for the owner (`github_app_installation:<owner>`) |
| `missing_grant` | pending | The token cannot see the repository (`grant:<owner>/<name>`). This is never a pass. |
| `missing_bindings` | pending | No approved bindings, or a required entry is absent |
| `missing_runtime` | pending | `central_git_lfs` or `docker_daemon` is unavailable |
| `missing_scenario` | pending | No checkpoint scenario, or none on Docker Desktop |
| `docker_desktop_absent` | pending | The daemon is not Docker Desktop. The Linux simulation is kept as evidence. |
| `github_unavailable` | pending | The GitHub API is unreachable or returned 5xx |
| `credential_rejected` | fail | GitHub returned 401 for the token (fake or revoked) |
| `metadata_changed` | fail | The repository ID, visibility, name, pin set or declared URL differs from the approved binding |
| `commit_unavailable` | fail | The repository no longer serves the exact commit |
| `pointer_changed` | fail | The logo is not the 131-byte pointer to a 150842-byte object |
| `stale_pin` | fail | A gitlink or restored commit is not the approved commit |
| `wrong_hash` | fail | A child file, hydrated object, fresh download or restored file has the wrong SHA-256 |
| `pointer_not_preserved` | fail | An unrelated edit changed the pointer blob |
| `fixture_not_disposable` | fail | A write targeted a repository that is not approved, prefixed (`aq-qual-`), private and disposable |
| `copyback_mismatch` | fail | Archive copy-back changed bytes, modes, links or output |
| `scenario_failed`, `invalid_evidence` | fail | The scenario exited non-zero or its evidence is incomplete or inconsistent |
| `git_error` | fail | Any other Git failure (stderr redacted) |

### Rechecks

A `pending` or `fail` stage is rechecked when either of these holds:

- Its `next_check_at` has passed. The first revisit is after 1 h, then the delay doubles up to 24 h, for at most 12 checks (`revisit` in `scripts/git-qualification.json`).
- Its `fingerprint` changed, meaning tokens, bindings, the central LFS URL, the scenario, tools or the Docker daemon kind appeared or changed. This applies even after the 12 checks are used up.

A passed stage is not rerun unless `--force` is given. `recheck` covers every
trusted report in the directory.

## Safety

- Tokens come from a private (`0700`, owner-only) directory and never from argv or the report. `mint-tokens` signs an App JWT with `openssl` and mints two kinds of installation token per owner: one read token scoped to the read-only fixtures (`contents: read`), and one write token scoped to the approved disposable repositories only (`contents: write`). If an owner has no installation, it is recorded as missing.
- If GitHub refuses an owner's repository list, minting checks each
  requested repository individually. The driver records a missing grant
  against that repository and keeps other scopes available. The checkpoint
  scenario can read `<owner>.write.<repository>` for a narrowly scoped
  fixture token, or `<owner>.write` when the full approved list is available.
- Git runs with `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, no credential helper and no terminal prompt, so host credentials cannot turn a missing grant into a pass. Read-only clones get an unusable push URL.
- Writes and cleanup check `fixture_not_disposable` first. Cleanup deletes only the run branch, and only on the disposable repository.
- Before a report is written, it is scanned for every token and for common secret shapes (`gh*_`, `github_pat_`, `Authorization:`, `x-access-token:`, PEM keys). If any is found, the run is refused and nothing is written. Scenario evidence is scanned the same way.

## Trusted workflow configuration

`git-qualification.yml` runs after every successful `server-image` push build
of main, every 6 h, and on dispatch. It resolves the candidate from the
verified release receipt (`load_receipt` in `scripts/release-pair.py`, which
pulls no image). It restores earlier reports from the Actions cache, runs the
candidate, rechecks the others, deletes the tokens, and saves and uploads the
reports. Configure these in the `git-qualification` environment:

| Name | Kind | Unlocks |
| --- | --- | --- |
| `AQ_QUAL_BINDINGS` | variable (JSON) | All GitHub stages (see below) |
| `AQ_QUAL_APP_ID`, `AQ_QUAL_APP_PRIVATE_KEY` | variable, secret | Token minting |
| `AQ_QUAL_CENTRAL_LFS_URL` | variable | `pinned_logo` |
| `AQ_QUAL_CHECKPOINT_SCENARIO` | variable (path) | `submodule_checkpoint` |
| `AQ_QUAL_RUNNER` | variable (JSON labels) | A Docker Desktop self-hosted runner for `docker_desktop_copyback` |

The bindings JSON looks like this:

```json
{
  "repositories": {
    "ElectricJack/moss-and-spade-business-logic": {"id": 0, "private": true},
    "aq-platform/agent-queue": {"id": 0, "private": false},
    "aq-platform/aq-server": {"id": 0, "private": false},
    "aq-platform/aq-qual-publication": {"id": 0, "private": true, "disposable": true}
  },
  "pins": {"aq-server": {"repository": "aq-platform/aq-server", "commit": "<40 hex>",
                         "files": {"Cargo.toml": "<sha256 hex>"}}},
  "disposable": {"publication": "aq-platform/aq-qual-publication",
                 "submodule_parent": "aq-platform/aq-qual-parent",
                 "submodule_child": "aq-platform/aq-qual-child"}
}
```

`pins` needs all six children. Every repository a stage touches needs its
numeric `id` and its `private` flag.

## Seams for in-progress work

- **Checkpoint scenario (M10, task 2730928f).** `AQ_QUAL_CHECKPOINT_SCENARIO`
  names an executable called with `--candidate D --commit C --parent P --child C --evidence FILE`
  and `AQ_QUAL_TOKEN_DIR` in its environment. The driver checks both private
  repository IDs using their scoped write tokens before starting the scenario.
  The JSON evidence includes `candidate` with the exact `digest` and `commit`,
  distinct `build_node` and `restore_node`, `server_restarted` set to true,
  `child_commit`, `child_main_after`, `restored_child_commit`, `parent_commit`,
  `restored_parent_commit`, equal `files` and `restored_files` SHA-256 maps,
  a nonempty `child_squash`, `parent_retry` set to true, `runtime` and
  `measurements`. A `linux_simulation` result remains pending for Desktop
  verification. A `docker_desktop` result also requires a Desktop daemon.
- **Central Git LFS read probe.** `pinned_logo` hydrates through `AQ_QUAL_CENTRAL_LFS_URL`, which points at the packaged aq-git's protected read endpoint for the candidate. Until that is set, the stage stays pending with `central_git_lfs`.

## Commands

```sh
python3 scripts/test-git-qualification.py -v              # hermetic tests
python3 scripts/git-qualification.py fixture-run --report-dir /tmp/q
python3 scripts/git-qualification.py preflight --candidate sha256:… --commit … [--bindings F --token-dir T]
python3 scripts/git-qualification.py run --candidate sha256:… --commit … --report-dir R [--stage S] [--force]
python3 scripts/git-qualification.py recheck --report-dir R [--bindings F --token-dir T]
```

Exit codes are `0` when no stage failed (pending is allowed), `1` when a stage
failed and `2` when the run was refused (bad candidate, mismatched report or
leaked secret). `fixture-run` also exits `1` unless the three Git stages pass.
