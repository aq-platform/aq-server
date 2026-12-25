> **Target branch.** This repository integrates into `main`. Follow the workspace permissions for your assignment. AQ may supply a pinned base and handle Git operations itself.

> **Velocity rules (owner, 2026-11-02):** ship the task's acceptance criteria and stop. Verify with the targeted named tests for what you changed, not repeated full-suite or qualification runs. Do not add slow tests (real sleeps, long timeouts, real-network or full-system runs) unless the task explicitly requires one. Security or robustness hardening beyond the task's stated acceptance goes in a follow-up task, not into this task. Reviewers mark [blocking] only for defects against this task's acceptance criteria or real correctness or security bugs. Everything else is a [nit] or a follow-up.

> **Before handoff.** Follow [Adding a migration in AGENTS.md](../AGENTS.md#adding-a-migration) for branch synchronization, conflict resolution and version ordering. Finish your changes before integrating the target and calculating migration numbers. Report any sync still needed.

> **Build health.** Follow [Build health](../AGENTS.md#build-health). Use this worktree's own target directory with incremental builds. The owner removed source line and test count limits on 2026-12-16. Use `python3 scripts/check-test-targets.py` for test discovery.

> **One cargo job in a task sandbox.** A task sandbox has a memory limit (6 GiB in the sandbox execution profile, less where the project binding caps it), and several rustc processes building aq-server at once exceed it: the kernel then kills the build, and a suite is left unverified. Before any cargo command in a sandbox, `export CARGO_BUILD_JOBS=1`, and run tests one binary at a time. Do not raise the job count to save time.

> **Focused checks.** Check formatting with `cargo fmt --all --check`. Run Clippy and tests for affected targets, including applicable feature configurations from `.github/workflows/ci.yml`. Run required CI checks where available and record the exact commands and results.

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
