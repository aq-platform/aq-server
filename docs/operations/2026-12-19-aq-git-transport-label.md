# December 19 "aq-git transport unavailable" after the 1d6dc129 deploy

After the deploy of main 1d6dc129 (Git LFS L9a, boot a4d11fe8, deploy
operation 747a1a6b), the combined host readiness check (database and playbook
driver) reported FAILING while `/health` was `ok`. Diagnostics at about 13:30
UTC showed:

- `default branch checks deferred error="aq-git transport unavailable; retry
  the same non-publication operation"` for every project, on every cycle;
- `main sync deferred project=aq-server reason=source_git_operation_failed
  git_error_code=remote_unavailable`.

Task 6a1f0d3e read these as "the server cannot reach aq-git". The source does
not support that reading. This note records what the two warnings mean, what
was changed and what is still unknown. No production log, readiness output or
host access was available (sandbox without the AQ CLI or diagnostics).

## What the warnings mean

**The default branch check never calls aq-git.**
`Delivery::observe_default_branch` (`crates/aq-delivery/src/commands/default_branch_checks.rs`)
makes one GitHub App read (`GitHubAdapter::default_branch_checks`: `GET
/branches/{branch}` and the head's check runs and statuses), then writes
PostgreSQL. Before task 1017809c it mapped every GitHub error to
`DeliveryError::Transport`, whose text is "aq-git transport unavailable; retry
the same non-publication operation". So the warning said "aq-git" for a
GitHub failure and dropped GitHub's reason: `github_unconfigured`,
`github_key_invalid`, `github_no_installation`, `github_retryable` (rate limit
or the 20% REST reserve), `github_status: <code>`, `github_transport` or
`github_protocol`. Any of them, even with no aq-git socket at all, produced
exactly the logged message.

**The main sync deferral is an answer from aq-git.**
`source_git_operation_failed` comes only from `GitReadRefused`, that is aq-git
answered `repo.retain_ref` with an error (see the December 11 note). A socket
failure or timeout would be `git_transport`. aq-git 0.2.0 at
71a9f7bd (the pin in `vendor/git-candidate.json`) returns `remote_unavailable`
when the remote `git` child it ran exits non-zero (`remote_git`,
`parse_advertised_ref`). A credential profile that cannot be loaded gives
`invalid_configuration`, not `remote_unavailable`. So the aq-git socket was
serving, credentials loaded, and the fetch from GitHub failed.

Both symptoms therefore point at the GitHub side (API from the server, Git
over HTTPS from aq-git), not at the aq-git socket.

## What was ruled out from the source

- **Image runtime.** The runtime stage still installs `ca-certificates`,
  `libcurl4`, `libssl3`. Git 2.56.0 is built the same way as before. The
  aq-git build moved from a vendored binary (9c013565) to a build from source
  71a9f7bd in #943 (merged 2026-12-18 20:26 UTC), so 1d6dc129 may be the first
  deploy carrying it.
- **aq-git 9c013565 → 71a9f7bd.** The CLI keeps `--state-dir`,
  `--git-executable` and `--listen` (`scripts/dev-git-supervisor.sh` is
  unchanged and valid). `--git-lfs-executable` is optional and defaults to
  `git-lfs` beside the selected Git (`/opt/aq-git-runtime/bin/git-lfs`, present
  in the image). The new `-c filter.lfs.*=` settings and the LFS `PATH`
  override apply only to LFS children, not to `repo.retain_ref`. The startup
  pending-import index runs off the accept loop. aq-git's own test
  `capabilities_respond_while_pending_import_index_is_building` covers that.
- **Readiness probe.** `/dependency-readyz` asks aq-git `capabilities` with a
  64 KiB frame limit and requires `repo.show`. The new contract is about
  1.2 KB and still lists `repo.show`.
- **L9a (1d6dc129).** Its changes (LFS backup pins, registered aq-git sweep,
  migration 0319) call aq-git only. None of them calls GitHub.

## Change (task 1017809c, PR #971)

The relabel was delivered separately by task 1017809c (main ffbe3caa).
`observe_default_branch` maps a GitHub App failure to `DeliveryError::Forge {
class, reason }` (`crates/aq-delivery/src/lib.rs`). The class is
`GitHubApiError::code`, and the reason has its credentials redacted and is
bounded to 512 bytes. It displays as "GitHub App read failed (<class>):
<reason>". Both callers (the main-sync cadence in `aq-server`
`profiled_execution/source/default_branch_checks.rs` and post-merge evidence in
`aq-delivery` `commands/host.rs`) log it with a `forge_error_class` field. A
real aq-git socket failure is still `DeliveryError::Transport`.

The aq-git refusals of main sync now carry a sanitized remote failure class
(`main_sync::remote_failure_class`: `dns`, `tls`, `connect_timeout`,
`connection_refused`, `network_unreachable`, `connection_reset`, `auth`,
`repository_not_found` or `http_<status>`). The `main sync deferred` warning
logs it as `git_failure_class` and never logs git's stderr text.

This makes both deferrals show their real cause. **It does not restore
readiness or the main sync.** The cause of the GitHub failures is not
established.

## Idle transactions seen at 15:55Z (attempt after 818aa58c)

The 15:55Z diagnostics showed a session `idle in transaction (ClientRead)` for
43 s on `SELECT pg_try_advisory_xact_lock`, and the hypothesis was a leaked
transaction holding the playbook driver's lock. The source does not support
that:

- **The 43 s session is the stall follow-through reconciler, by design.**
  `stall::followthrough::sweep` runs its sweep under `stall::xact_lock::guarded`
  (key `RECONCILER = 0x41514654`, `SWEEP_BOUND` 45 s). The guard's last
  statement is `SELECT pg_try_advisory_xact_lock($1)`. Its connection then
  stays idle while the sweep's body uses other connections (graph, aq-git
  ancestry evidence), and it sets `idle_in_transaction_session_timeout` to
  bound + 15 s = 60 s. 43 s is inside the 45 s bound. That key is used by
  nothing else, and the playbook driver takes no lock the guard holds.
- **Reproduced on disposable PostgreSQL 17.** Replaying the guard's statements
  (timeout scaled to 6 s) gives the same `pg_stat_activity` row the diagnostics
  `STATEMENTS` query reports: `idle in transaction | Client | ClientRead |
  SELECT pg_try_advisory_xact_lock(1095845460)`. PostgreSQL then ends it with
  `FATAL: terminating connection due to idle-in-transaction timeout`, and no
  advisory lock stays held.
- **The other sites that end on that statement release promptly or are
  bounded too.** Delivery `lock_refresh` (`aq.delivery.refresh/<repository>`),
  the supervisor digest and `cross_project::lock_task` all run more statements
  or end the transaction right after the lock. Source-export owners
  (`orphans::try_own_operation`) stay idle during aq-git I/O by design, bounded
  by `OWNER_IDLE` (15 min). sqlx 0.8.6 flushes the queued `ROLLBACK` of a
  dropped transaction when the connection is released (`return_to_pool` pings
  it), so cancelling a step does not leave a transaction open.
- **Namespace 83e72304 bound to project `e0000000-…0002`** is the installation
  routing namespace. It is pinned to the installation's host project, and
  `require_installation_workspace` (`playbooks/service/namespace.rs`) lets it
  serve every project's admissions. The `e0000000-…` IDs are the production
  defaults (`AQ_GRAPH_WORKSPACE`, `docs/operations.md`), not test fixtures.

The `delivery_dispatch` tick of that namespace (claimed 5, completed 0) means
each claimed step returned "still running" (`run_step` gave `None`). The
`failed` count would show a step error. A wait or merge step returns `None`
while GitHub has not answered, so this fits the GitHub failure above. The tick
does not log which command each claimed operation was or why it waited.

## Still needed (operator, with host access)

1. The default branch check warning once main ffbe3caa or later is deployed:
   its `forge_error_class` and reason identify the forge failure. Also the
   `git_failure_class` of `main sync deferred`.
2. aq-git's stderr for the `repo.retain_ref` failures of aq-server (`docker
   compose logs aq-git`), and `aq-git --socket /run/aq-git/central.sock --json
   repo show` for its binding's `remote_url` and `credential_profile`.
3. Whether GitHub is reachable from the `edge` network: from the aq-git
   container, `git ls-remote` of the remote with the profile's token;
   from the server, the App's `GET /rate_limit`.
4. The combined check's per-component result: `aq-server readiness`,
   `aq-server dependency-readiness` (`database`, `graph`, `aq_git`) and `aq
   playbook status` (`automatic_driver_state`, `automatic_driver_reason`).
   Nothing above shows the aq-git readiness component failing. If `aq_git`
   reads `ready`, the FAILING part is the database or the playbook driver.
5. For the stalled delivery dispatch: `SELECT command_name, observed_at_ms,
   request->>'pull_request' FROM playbook_host_operations WHERE
   namespace_id='83e72304-…' AND status='running'`. Also the `failed` count of
   the `delivery dispatch tick: operations` debug line, and any `delivery step
   failed; retried next pass` warnings.

## Regression coverage

- `aq-delivery` `commands::default_branch_checks::tests` (task 1017809c):
  forge network failure, auth failure, rate-limit hold, unconfigured App,
  credential redaction, and a genuine aq-git transport failure that still
  reads as aq-git.
- `aq-delivery` `main_sync::tests::remote_failures_are_reduced_to_a_closed_class`
  and `main_sync::follower::tests::a_remote_unavailable_deferral_logs_the_sanitized_failure_class`.
