# Owner retry and delivery return admission

The f52809dd incident exposed two independent ways to authorize replacement.
`replacement/admission.rs::result_retry_hold` accepted a released owner retry
for its exact predecessor, but also accepted `RECORDED_POLICY_RETRY_SQL` for
a later result without checking whether an owner retry had already started
that lineage. `settlement/automatic.rs::return_once` could create that later
`work.return` settlement. Consequently the gen8 owner retry could be followed
by a gen9 delivery return without another owner approval. The remaining retry
budget was a safety bound, not evidence of authorization for that extra start.
A prepared offer could also reuse its older predecessor's release: the release
path returned early for an already-released predecessor, and final publication
accepted that predecessor's retry receipt without checking for a later start.

`release_with_policy_input` already skipped writing a second release when the
predecessor was released. Its caller nevertheless returned the same
`replacement_release` receipt and listed the predecessor as an affected
execution attempt. Two separate retries could therefore report identical
confirmation without creating either a release or an attempt.

Admission now recognizes an owner-retried lineage from durable retry intents
and assignment generations (including retries that only overrode a limit). A
failure of that start does not authorize the next one. Delivery's recorded
`work.return` of its result does: the playbook counts returns and stops at the
project's `max_returns` (changed 2026-12-24; until then the server refused such
a return as `stale_result`, and each failed check became a hold). Selection,
release, and final publication also reject stale predecessors once a later start
consumed the release.
An explicit retry of the exact predecessor remains valid; intervening
never-granted offers do not consume it. Fresh starts and stopped dispositions
separate lineages. Retry receipts distinguish a new release from an existing
release, and neither claims to have created an execution attempt. A new release
uses `replacement_release`; an already-existing release uses
`existing_replacement_release`. Both IDs name the predecessor, not a new attempt.

The regression in `native_offers::holds` covers an expired offer, the first
owner-authorized run, refusal of the extra delivery return (including a retained
pre-fix decision), duplicate retry receipts, another expired offer, and the next
explicitly authorized start. It polls another slot while a claim is live and
checks that failure of the last start admits no automatic extra attempt.
Generation labels in that test refer to the incident's roles, not absolute
fixture generation numbers.

The incident's production store and physical worker journal are unavailable in
this sandbox. This source analysis identifies the authorization and receipt
faults; it does not establish the precise physical overlap of gen8 and gen9.

## Sandbox validation

Rust commands used `export CARGO_TARGET_DIR=/tmp/aq-target`.

- `cargo test -p aq-server --locked --test it_native owner_retry_delivery_return_requires_another_single_start_authorization -- --exact`: initially failed compilation with E0609 in the new test. The generation field access was corrected.
- `cargo test -p aq-server --locked --test it_native native_offers::holds::owner_retry_delivery_return_requires_another_single_start_authorization -- --exact`: compiled and ran one test; exit 101 at fixture setup because `DATABASE_URL` is unset. The regression assertions and pre-fix failure could not be exercised. Subsequent source changes are covered by the final Clippy compilation, not another database run.
- `cargo fmt --all --check`: passed.
- `python3 scripts/migration_catalog.py`: passed, 279 migrations.
- `python3 scripts/build-budget.py`: passed ceilings only (74 integration test binaries, aq-server below 150,000 lines); no `origin/main` ratchet comparison was possible.
- `python3 scripts/renumber-migrations.py --check`: unavailable because the sandbox has no Git repository/history. No migration was added.
- `cargo nextest --version`: unavailable (`no such command`). Database-backed feature runs were not run. `/aq/main` is absent, so that comparison source was unavailable too.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed, exit 0.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`: passed, exit 0.
- `cargo clippy -p aq-server --locked --lib --test it_native -- -D warnings`: passed on the final Rust sources, exit 0, including compilation of both modified tests.

The source diff was reviewed. No migration or build-budget change was made.
