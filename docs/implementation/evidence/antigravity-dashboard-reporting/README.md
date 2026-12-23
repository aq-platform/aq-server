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

The first run of the added HTTP test failed on an integer-versus-floating-point
JSON assertion for the existing OpenAI row. The assertion was corrected and
the full quota module rerun successfully; no production behavior changed.

## Live verification still required

This sandbox has PostgreSQL 17, but no Antigravity CLI, production snapshot,
Dashboard checkout/browser, or host access. A request for redacted live
collector arguments, Google source mapping, snapshot metadata and supported
CLI pool output was sent to the supervisor (message
`655c4d98-b0a5-426e-b368-47f99eb92a1f`). No cause is inferred from absent data.
Compare the installed Dashboard header against the existing pool contract;
no Dashboard implementation change is justified without that evidence.

After identifying and repairing the live cause under existing rollout
approvals, record one normal refresh and the resulting Google API row with
its pool IDs, percentages, reset times and observation freshness, followed by
the Dashboard display. Redact account identity and omit all login material.
A fresh sandbox fixture is not evidence of a production refresh or UI render.
