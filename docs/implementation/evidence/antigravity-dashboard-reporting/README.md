# Antigravity Dashboard reporting

Task: `628c020f-5f6b-4891-8dea-dbc76ea8589f`.
Initial server base and deployed revision reported by
`GET /v1/agent/server/deployment`: `337ffda13b443415a0cde0cc69dc304c7c3a4e10`.
No credentials or provider login files were read during this investigation.

## Observation path

The owner-reported response has the two Google pools and four null windows.
An empty legacy `windows` array is expected. Null pool readings alone do not
identify a collection, account mapping, freshness or rendering failure.
Supervisor message `313cec3a-8135-4f1b-8082-b41049547a3a` independently
confirmed this shape in a live Dashboard read at approximately 19:00 UTC on
2026-12-23: `gemini` and `claude_and_gpt`, both windows with null percentage,
reset and observation. Bounded platform diagnostics contained no collector
evidence; host inspection is being coordinated through AQ Server supervision.

There are two supported inputs to the server's existing Dashboard read:

- Authenticated intelligence observations are persisted in
  `intelligence_observations`, checked against the current credential scope,
  and projected by quota pool/window. Expired observations and reset windows
  do not supply a balance.
- `scripts/refresh-provider-usage.py` invokes the configured `agy usage --json`
  without a model prompt. It publishes only sanitized, explicitly mapped
  Google account percentages and reset times to the atomic usage snapshot.
  `[[provider_quota]]` must map that provider/account to the server-visible
  snapshot file. Snapshot fallback was introduced in `d5335502e` (PR #803).
  The `antigravity_cli_usage` source expires at observation plus two minutes,
  or the reported reset, whichever is earlier. Failed collection retains the
  original observation time; a failed account guard drops the Google row.

`dashboard_api::service::provider_usage` joins the configured Google account
with both inputs. A current authenticated observation takes priority for its
window. A fresh snapshot supplies a display fallback. Neither reading the
Dashboard nor publishing a CLI snapshot creates an admission attestation.
The response remains the existing `dashboard.provider_usage` contract.
The later pool-limit change (`92018154a`, PR #997) assigns the Claude/GPT pool
its own limit provider; this investigation does not change that policy.

The published [CLI usage documentation](https://antigravity.google/docs/cli/commands/usage/)
was fetched successfully (HTTP 200) during this investigation. It still
documents `agy usage --json` for CLI 1.5.22 and later, without a model turn.
It explicitly allows a percentage or a count and notes that some enterprise
accounts have no per-model quota bars. It does not publish the JSON bucket
schema, so it cannot establish whether the installed response has drifted.
No percentage is inferred from counts or the absence of a quota summary.
A direct check with all `remaining_fraction` fields absent confirmed that the
collector rejects the response as `no current percentage quotas`, rather
than publishing invented zeroes.

## Deterministic verification

The collector test
`test_antigravity_cli_refresh_publishes_both_pools_and_windows` invokes a local
stub executable through the actual CLI subprocess path, validates the
`usage --json` arguments, and reads the atomically published snapshot. It
covers both windows in both pools, a reported zero, a full bucket without a
reset, explicit account attribution, and retention on unavailable collection.

The database-backed HTTP test
`dashboard_aggregation::quota::antigravity_cli_snapshot_reaches_dashboard_with_account_and_freshness`
reads the same snapshot contract through `/api/v1/provider-usage`. It checks
both pools/windows, reset and freshness metadata, unchanged OpenAI reporting,
no admission-observation writes, expiry, account mismatch and missing files.
The existing observation-ingestion test covers persistence through the
supported observations API and pool projection after a reset.

Local checks (PostgreSQL 17.12; `CARGO_TARGET_DIR=/tmp/aq-target`,
`CARGO_HOME=/tmp/aq-cargo`, Python bytecode disabled):

| Command | Result |
| --- | --- |
| `python3 scripts/test_provider_usage.py` | 16 passed |
| `cargo test -p aq-provider-quota --locked` | 15 passed; doc tests passed (0 cases) |
| `cargo test -p aq-server --locked --test it_dashboard -- dashboard_aggregation::quota::` | 3 passed |
| `cargo test -p aq-selection --locked --test selection -- antigravity::` | 8 passed |
| `python3 scripts/check-test-targets.py` | All integration entry points have targets |
| `cargo fmt --all --check` | Passed |
| `cargo clippy -p aq-server --test it_dashboard --locked -- -D warnings` | Passed |
| `cargo clippy -p aq-server --test it_dashboard --all-features --locked -- -D warnings` | Passed |

The first run of the added HTTP test failed on an integer-versus-floating-point
JSON assertion for the existing OpenAI row. The assertion was corrected and
the full quota module rerun successfully; no production behavior changed.

AQ's authorized `workspace/fetch` for `main` returned
`337ffda13b443415a0cde0cc69dc304c7c3a4e10`, already the supplied base.
`git -C /tmp/aq-sync merge --no-edit origin/main` reported already up to date
with the complete coverage tree overlaid. AQ's `Merge main` recording retained
`0f15016187c7e2038428c656e48716d54ae4eb7a`. The resolved tree matches the
workspace; `git -C /tmp/aq-sync diff --check` passed. No unresolved paths or
new migrations exist. `python3 scripts/renumber-migrations.py --root /tmp/aq-sync --base origin/main --check`
reported no renumbering needed, and `python3 scripts/migration_catalog.py`
passed. A later main advance still requires AQ synchronization before delivery.

At 21:18 UTC, a subsequent authorized fetch found `main` at
`c3bf8b40e7321ede28a2e29236a62d00ba3bcd1b`. The recorded task branch was
fetched through AQ, merged with that target in `/tmp/aq-sync-latest`, and
the complete resolved tree copied back without `.git`. The merge had no
conflicts. AQ recorded both parents as
`d094cbc98ba96ac9d99012687dd52e5812d48dee`. The diff against the updated target
still contains only the two regression tests and this evidence note.
The upstream changes do not alter Antigravity collection or projection.
After integration, the same commands again passed: collector tests (16),
Dashboard quota tests (3), provider-quota tests (15), Antigravity selection
tests (8), formatting, test discovery and migration ordering/catalog checks
(no task migration). Both default-feature and all-feature Clippy rechecks
also passed with warnings denied.

AQ recorded the initial coverage/evidence tree as
`2e1160f0777037d698f93d0fb902b1a68c594f6c`. Starting the hosted `checks`
playbook through `POST /v1/agent/playbooks/start` returned `overloaded`,
`effect: unknown`, and no run or operation ID (request
`8929f2e4-14be-41f0-baa2-330c3cf0a8ef`). No duplicate start was submitted.
Supervisor message `621905a5-c281-46f7-9be1-d7218a2f0e86` requests
reconciliation of that admission. Hosted CI is unverified.
Session message `9bc0582a-f0db-410f-8f97-ae6e2db18d61` confirms that bounded
project run/admission views and platform diagnostics found no matching receipt;
the admission outcome remains unknown and must not be retried without a key.

## Live verification still required

This sandbox has PostgreSQL 17, but no Antigravity CLI, production snapshot,
Dashboard checkout/browser, or host access. A request for redacted live
collector arguments, Google source mapping, snapshot metadata and supported
CLI pool output was sent to the supervisor (message
`655c4d98-b0a5-426e-b368-47f99eb92a1f`). No cause is inferred from absent data.
Compare the installed Dashboard header against the existing pool contract;
no Dashboard implementation change is justified without that evidence.
Session message `9bc0582a-f0db-410f-8f97-ae6e2db18d61` reports that global
host execution is disabled in Settings, and the AQ Server controller's
provider terminal is at its weekly quota limit. Existing collector and
atomic-replacement/mount diagnostic requests are retained as `7156` and
`7160`. These access limits explain the missing investigation evidence;
they do not identify the cause of the Google reporting failure. No Settings
or controller credentials were changed. The task remains open for the normal
refresh and Dashboard readback.
Session message `b49509d0-2753-4458-9a3e-b6b0c7ef082e` rechecked the live
nulls at 19:18 UTC and reports the controller's quota reset at 22:00 UTC.
At that readback there was no open owner question for this task; the missing
input was the authorized operator's diagnostics, rather than an unrequested
rollout approval.

By 22:20 UTC, neither the diagnostics nor an operational suspension directive
had arrived after the reported reset. Owner question
`1f8ccedf-ad2b-432f-aba1-cf462460e853` now asks which available operator route
will supply the missing evidence (recommended), or whether to keep waiting
for the controller. Its original wait is
`431b2e86-7d48-56cd-ab65-0e93ae21a6e9`. This is an access/coordination decision;
no additional rollout approval or Settings/credential change is requested.
The cause, functional repair and live Dashboard readback remain unverified.

After identifying and repairing the live cause under existing rollout
approvals, record one normal refresh and the resulting Google API row with
its pool IDs, percentages, reset times and observation freshness, followed by
the Dashboard display. Redact account identity and omit all login material.
A fresh sandbox fixture is not evidence of a production refresh or UI render.
