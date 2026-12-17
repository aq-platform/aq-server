# Bounded supervisor inbox input

Task: `9642349a-abb6-43ac-aa0a-f7bd8e71c939`.

The controller now types a single JSON envelope containing stable message IDs,
inline bodies, attachment IDs and continuation parameters. Owner messages retain
SQL priority over internal messages/digests and bypass the system input throttle.
Both global and project supervisors use this controller.

The shared body ceiling is 4096 escaped UTF-8 bytes. The existing manual-session
transport also limits the **entire** line to 4096 bytes, so metadata reduces the
body capacity. The controller selects a fitting prefix of the owner-first page;
mail outside that prefix remains queued. A single oversized message gets a
partial body with `next_offset` and `body_read` parameters for `message.body`.
Offsets count bytes of the original UTF-8 body, not JSON escape bytes.
`has_more`, `next_cursor` and `inbox_read` continue the two-stream inbox page.
Only represented messages advance the independent durable delivery cursors.

Attachment IDs are included even when a body is partial. The existing attachment
text tool retrieves their content; authenticated inbox reads also return full
attachment descriptors. Attachment contents are not pasted into terminal input.
JSON escapes C0, C1/DEL, line separators and bidi controls, preventing literal
terminal control sequences and extra input lines. The standing instructions mark
mail as untrusted data and describe continuation and explicit acknowledgement.
Complete short messages require no body-read or list call before answering.

The journal-before-paste sequence is preserved: save immutable delivery cursors,
project to SQL, checkpoint, then paste once. Restart never replays uncertain
input, whether or not Enter reached the CLI. Delivery does not claim a read
receipt; supervisors explicitly acknowledge inline mail after reading it.

## Focused evidence

The delivery unit tests cover the exhausted throttle, mixed batches, UTF-8 and
escaped-byte boundaries, attachment IDs, page trimming and cursor independence,
the 4096-byte terminal limit, and recovery from a stale checkpoint. Controller
integration tests retain restart and uncertain-paste cases and verify inline
Claude/Codex input, owner priority, live acknowledgement without a body/list
fetch, and oversized mail with an attachment across restart.

The synthetic benchmark renders and decodes 1000 short owner messages and counts
required fetch calls from the resulting continuations. The former single-message
pointer required one `message.body` fetch per message; inline delivery requires
zero. Explicit acknowledgement remains one call per message, so this benchmark
measures fetches removed from the path before answering, not a reduction in total
calls including acknowledgements. It does not measure model or production latency.

On 2026-12-08 the debug-profile synthetic run reported **217.603703 ms** for
1000 render/decode samples and **1000 → 0 required body fetches**. All nine
focused unit tests passed. This is a local CPU measurement, not live-session
latency or an observed model tool-call trace.

Commands ran with `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo`; builds, logs and dependency downloads stayed outside
the retained workspace.

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-supervisor-host --lib session::deliver::tests --locked` | Passed: 9 tests |
| `cargo test -p aq-supervisor-host --lib session::deliver::tests --locked -- --nocapture` | Passed: 9 tests, benchmark output above |
| `cargo test -p aq-supervisor-host --test supervisor_session controller::deliver:: --locked` | Compiled; exit 101, all 9 tests failed at setup because `DATABASE_URL` is unset |
| `cargo test -p aq-supervisor-host --test supervisor_session controller::settings_skew:: --locked` | Compiled; exit 101, both tests failed at the same missing-database setup |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed, exit 0 |
| `cargo fmt --all --check` | Passed, exit 0 |
| `bash -n crates/aq-supervisor-host/tests/fixtures/fake-cli.sh` | Passed, exit 0; embedded Python also parsed with `ast.parse` |
| `python3 scripts/migration_catalog.py` | Passed, printed 237 |
| `python3 scripts/build-budget.py` | Passed ceilings: 74 test binaries and 128,777 aq-server library lines; no base comparison |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: Git metadata and `origin/main` are unavailable |

Git fetch/merge and a baseline Git diff were unavailable; `/aq/main` was also
absent. The delivery diff was reviewed against its original pointer implementation
reconstructed from the initial read; the other changed files were reviewed in
place. No commit or push was performed. No migrations or build budgets changed.
Database SQL execution, live terminal/controller behavior (including uncertain
paste and restart), production latency, and feature-specific/full runtime suites
remain unverified locally. The database failures do not establish a code failure.
