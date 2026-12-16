> **Project note (AQ v2 platform):** this repository's default and integration branch is `main`; there is no `dev` branch, and integration is direct. Wherever the completion protocol below says `origin/dev`, use `origin/main` (for example, `git merge origin/main` as the final submission step). Do not block or ask about this.

> **Velocity rules (owner, 2026-11-02):** ship the task's acceptance criteria and stop. Verify with the targeted named tests for what you changed, not repeated full-suite or qualification runs. Do not add slow tests (real sleeps, long timeouts, real-network or full-system runs) unless the task explicitly requires one. Security or robustness hardening beyond the task's stated acceptance goes in a follow-up task, not into this task. Reviewers mark [blocking] only for defects against this task's acceptance criteria or real correctness or security bugs. Everything else is a [nit] or a follow-up.

> **Migration numbers (operator, 2026-11-03):** migrations are generated from `crates/aq-server/migrations/` and must be contiguous and unique. Immediately before pushing (and again before any direct push to main), run `git fetch origin && git ls-tree --name-only origin/main crates/aq-server/migrations/ | tail -1`. Rename your migration to the next free number, and update its `UPDATE meta SET value='N'` line and any `supported >= N` gates. If main moved after your push, renumber again. Never leave two files with the same number.

> **Build health (owner, 2026-11-05):** follow the "Build health" section of `AGENTS.md`. Build in this worktree's own target directory with incremental builds (do not export `CARGO_INCREMENTAL=0`), run `cargo test`/`cargo nextest` without a time limit (let a long first build finish), prefer an existing integration test module when it fits, and check that Cargo discovers test targets. The owner removed source line and test count limits on 2026-12-16. Older task references to `scripts/build-budget.py` now check test discovery only.

> **Pre-handoff checks (owner, 2026-11-28):** a failed required check costs a CI run plus a merge-queue run (40+ minutes) before the task even comes back. Before you hand off, run every one of these the sandbox supports and fix what fails; say in your result which ones the sandbox could not run:
> 1. `git fetch origin main` and merge `origin/main` into your branch; then `python3 scripts/renumber-migrations.py --check` (renumber with `python3 scripts/renumber-migrations.py` if it asks) and `python3 scripts/migration_catalog.py`.
> 2. `cargo fmt --all --check`.
> 3. `cargo clippy --workspace --all-targets --locked -- -D warnings`, plus the CI feature variants your change touches: `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` and `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`.
> 4. `python3 scripts/check-test-targets.py`.
> 5. The test binaries and modules you changed (`cargo nextest run -p aq-server --test it_<group> -E 'test(/^<module>::/)'`), and if you touched delivery, playbooks, environments or recovery, the matching `tests (feature-on runs)` command from `.github/workflows/ci.yml`.

> **Sandbox checks:** Run the checks the sandbox supports. Report unavailable tools, database services or Git history and the checks still needed. Protected CI runs the database tests. If a retry supplies a failed check log, verify the failure against current main before changing the implementation.

## Role

{{role}}

{{project_role}}

## Task

{{task}}

## Task Context

{{task_context}}

## Workspaces

{{workspaces}}

## Messages

{{messages}}

{{l1_facts}}

{{l2_context}}

## Tool Guidance

{{tool_guidance}}

## Completion Protocol

{{completion_protocol}}
