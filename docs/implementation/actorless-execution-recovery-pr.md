PR description: Preserve retry authorization through execution recovery

A recovery attempt whose required check fails can be held as
`actorless_lineage`, requiring another supervisor retry even when its lineage
already has retry authorization. Follow the predecessor's durable
`profiled_replacement_releases` receipt as well as a `rework_required`
settlement when checking that authorization. The release must belong to the
same task and precede the successor's offer expiry. It carries authorization
from earlier in the chain when a result exists; it does not grant new
authorization or reset budgets. Recorded automatic policy retries, including
execution releases without a result, remain authorized.

Follow-up to [#661](https://github.com/aq-platform/aq-server/pull/661)
(84aaace4, task e151). That fix covered recovery after delivery or settlement
returned a result. Its tests explicitly seeded `rework_required` settlement
rows. Execution recovery can instead release a stopped, retained, quiescent
predecessor through B4 without such a settlement row. The guard then stopped
at that edge and treated the recovery as actorless. #661's stated lineage
authorization intent should cover this case; its recovery-edge detection and
fixtures did not.

Regression coverage models an owner-authorized retry, a failed execution with
a retained report and replacement release but no settlement, and a recovery
whose required `tests (shard 3/6)` check fails. It asserts automatic
`work.return`, `rework_required`, and no delivery wait requiring another
owner retry. A companion test preserves the hold for legacy execution
recovery with a report but no authorization.
A no-result recovery also returns automatically under current main's recorded
policy authorization, without requiring an owner action. The existing #661
settlement-recovery tests remain in the same module.

The sandbox has no Git history, so the original #661 diff could not be read;
the explanation above comes from the retained guard, its task-e151 comments
and regression fixtures.

Rework after protected CI exposed PostgreSQL SQLSTATE 428C9 in the two
retained-result execution-recovery cases: the fixture copied a whole result
row, including the generated `result_origin_phase_attempt_id`. It now names
only writable columns, preserving origin evidence and letting PostgreSQL
compute the generated value. This changes test setup only; the lineage guard
and the five behavioral cases are retained.

Local rework validation:

- `cargo test -p aq-server --locked --test it_profiled -- recovery_lineage::`
  compiled and selected all five cases; all five failed at database setup
  because `DATABASE_URL` is unset, before any behavioral assertion.
- `cargo test -p aq-server --locked --features project_environments --test it_profiled -- recovery_lineage::`
  also compiled and selected all five cases; all five failed at the same
  missing-`DATABASE_URL` setup, before any behavioral assertion. `cargo nextest`
  is not installed, so this uses the focused libtest equivalent.
- `cargo clippy --workspace --all-targets --locked -- -D warnings` passed.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` passed.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` passed.
- `cargo fmt --all --check` passed.
- `python3 scripts/migration_catalog.py` passed (281 migrations).
- `python3 scripts/build-budget.py` passed local ceilings only.
- `python3 scripts/renumber-migrations.py --check` could not compare with
  `origin/main` because this checkout has no Git metadata. No migration changed.

Disposable PostgreSQL could not be started: `initdb` refuses root, and the
sandbox denies switching to an unprivileged user. Protected-group CI and
exact commit ancestry cannot be verified here; `/aq/main` is also absent.
