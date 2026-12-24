# Supervisor full-access epic receipts

Epic: `24541482-b921-459d-b905-4897c4e1e629`.
Receipt review date: 2026-12-24.

This record connects the existing owner approval and cleanup tasks to the
ordinary-build and integrated acceptance evidence. It does not create a new
approval or change supervisor authority.

## Owner approval

Registered approval task: `76daee1a-feb3-4e40-bf6e-38b45ed36c2e`,
completed, content revision 19. Its owner-authored comment
`0846312c-5df2-4684-bbd3-a18400d1b428` (2026-12-21 07:49:25 UTC)
records:

- Decision `2393b2b7-fca0-5293-bbc6-6117b0700a08`, revision 2,
  answered **c1 Approve** at 2026-12-21 07:48:53 UTC.
- Vetted server revision `2dba39b24461735ac68b591aa8e98799c6e51f45`.
- Evidence: 73 passing owner-bridge tests from completed prerequisite
  `79da2fd8-2e17-4079-b762-9bc2d875969d`.
- Retirement task `bb7973a7` released by that signoff.

The [original vetting report](supervisor-owner-bridge-vetting-79da2fd8.md)
describes global and project supervisor coverage, the admission-audit gap,
and fixture and deployment limits. Its statements that approval and flag
retirement were pending describe its earlier revision, not current status.

## Cleanup merge

Registered cleanup task: `bb7973a7-d73a-455e-b002-60c1e0d1a8cb`,
completed, content revision 12.
[PR #1018](https://github.com/aq-platform/aq-server/pull/1018) merged as
`854d6f1e6203e493658e9211cd36a454ad53f011` on 2026-12-24.
The tested main is `c7dd3944184be55f7d41afcced4a392f9736aa80`, which contains
that merge. Phase 2 repository reads are also present in the owner-bridge
suite, including bound-repository fetch, project isolation and push refusal.

## Current verification

Verification uses the sandbox's disposable PostgreSQL 17.12, repository-pinned
Rust 1.96.1, `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo`. No retired flag is supplied.

`cargo build -p aq-server --locked` exited 0: the ordinary server build passed
without the retired flag (27m21s, first build). An initial invocation failed
before compilation because the sandbox has no `HOME`; setting the dedicated
`CARGO_HOME` above allowed the build to complete.

`cargo test -p aq-server --locked -j 1 --test it_dashboard supervisor_turns::owner:: -- --test-threads=2`
exited 0: 73 passed, 0 failed, 0 ignored, 341 filtered out; test execution
took 82.79 seconds. The first test build took 81m48s including its wait for
the ordinary build's Cargo lock. This is the integrated acceptance receipt
for the combined ordinary server, registry, supervisor-control and Git-read
paths at the tested revision. It includes both supervisor scopes' owner
effects and replay, audit attribution, refusal without an owner effect,
disabled-control and approver-demotion checks, and repository fetch/refresh
and isolation checks.

`cargo fmt --all --check` and `python3 scripts/check-test-targets.py` both
exited 0. A reference scan of `crates`, `scripts`, `.github`, `deploy`, `.aq`
and root files found `supervisor_full_access` only in
`crates/aq-supervisor-host/src/github/queue_cleanup/fixtures/compare-b68ef309-304f5fb0.json`,
a historical GitHub comparison response. No executable code, manifest or
active workflow still references the retired flag. The old
`/v1/supervisor/read` and `/v1/supervisor/admin` nests are absent from the
supervisor-control sources and published route inventory.

## Integration and completion boundary

AQ's workspace fetch returned main
`c7dd3944184be55f7d41afcced4a392f9736aa80`, identical to this attempt's
base and head. No newer target changes or prepared conflict paths were
supplied. Publication and any later target integration belong to AQ.

Keep the epic open until the approval, cleanup merge, passing ordinary build
and passing integrated check are all recorded. A completed task status alone
is not a substitute for these receipts. The local integration suite uses
fixture adapters; it does not prove deployed image identity or live external
provider, Graph or Git service behavior. Hosted checks on this documentation
revision and publication remain delivery work.
