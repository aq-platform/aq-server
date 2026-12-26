# Task agents running playbooks (S7)

With `scoped_playbooks`, a task's default grants include `playbook.run.start`,
`playbook.run.show` and `playbook.run.wait` at `project:self`. Project ceilings,
profile restrictions and inherited grants still apply. The flag is off by default.

From a task sandbox, use the generic CLI command parameters:

```sh
aq playbook run start --param playbook_id=review
aq playbook run wait --param run_id=RUN_ID --param timeout_ms=30000
aq playbook run show --param run_id=RUN_ID
```

Start also accepts `entry`, `input` (JSON), and `operation_id`. It selects `main`
when available, otherwise the sole manual entry; multiple entries require a name.
A playbook without entries refuses with an explanation. The source ID resolves to
its active binding. Server sources and sources owned by the caller's project are
available, including children with their root's ownership. There are no new
playbook kinds or command restrictions.

The project and `started_by_task` come from the authenticated task binding. A task
cannot supply another project, provenance, authority or depth. Execution retains
the live activation's playbook grant. Admission records `started_by_task` and
`run_depth` atomically; a task-bound operation ID replays its admission.

`global.playbooks.max_run_depth` defaults to 3. An ordinary task starts at depth 1.
A task created by `work.ensure` inherits the creating run's root admission depth,
including when the creating run is an engine child call. Its next run adds one.
Event and owner root admissions have depth 0. Refusals name the Setting. Both
synchronous work receipts and asynchronous tracked work identify the creating run.

Show and wait first resolve the engine run's root to its retained project. Other
projects' runs and missing runs answer 404. Wait returns `status`, `outcome` and
`output`; terminal statuses are `completed`, `failed`, and `cancelled`. An elapsed
wait returns `{"status":"running","outcome":null,"output":null}` with
`run_status` (the last observed engine status, or null), `requested_timeout_ms`,
`applied_timeout_ms` and `capped`. A zero wait is an immediate observation.

One request waits at most 10 s (`MAX_WAIT_MS` in `playbooks/agent_runs.rs`), and
ends at least 2 s before the admission deadline the gate passes to the handler
as `RequestDeadline` (15 s on the general lane). A longer `timeout_ms` is capped
and answers `running` with `capped: true`, instead of the 503 `request deadline
exceeded` it used to get, so the caller waits again. `aq playbook run wait` does
that itself: it sends waits of at most 10 s (`PLAYBOOK_WAIT_SLICE_MS`) until the
run ends or the whole `timeout_ms` has passed. No other `/v1/agent/` route
long-polls: the wait and wake loops in `agent_access/waits.rs` and
`agent_access/wakes.rs` are background tasks, and `aq question wait` polls
`question.show` from the CLI. With the feature enabled, engine inspection retains the
run's output in history so waiting after settlement still returns it. Public
human inspection projections continue to omit output.

Focused coverage includes grant/registry discovery, manual-entry selection,
nesting boundaries and forbidden caller fields, output after engine settlement,
and `messaging::playbook_runs::task_starts_waits_and_observes_only_own_project_runs`
against PostgreSQL. The latter checks real task credentials, start replay,
provenance, zero-wait running/completed outcomes, and project refusals.

The runner changes are a local patch over the pinned aq-playbooks revision
`c21c35fee1d0e335431c6fb17f2883978eec0d3f`. The source manifest
`vendor/aq-playbooks-source-0.2.0-c21c35fe.json` records the patched byte lengths
and SHA-256 hashes for `crates/aq-playbooks-runner/Cargo.toml` (the feature
declaration) and `crates/aq-playbooks-runner/src/inspection.rs` (gated output).
Its `local_patches` section preserves their upstream lengths and hashes. The
upstream archive, archive digest and source revision remain the upstream
provenance; they do not identify the patched closure. All other files keep
their upstream hashes. Run `python3 scripts/check-playbook-source.py` to verify
the complete vendored closure, including the local patch.
