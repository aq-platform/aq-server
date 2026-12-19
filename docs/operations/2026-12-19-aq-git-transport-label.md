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

## Regression coverage

- `aq-delivery` `commands::default_branch_checks::tests` (task 1017809c):
  forge network failure, auth failure, rate-limit hold, unconfigured App,
  credential redaction, and a genuine aq-git transport failure that still
  reads as aq-git.
- `aq-delivery` `main_sync::tests::remote_failures_are_reduced_to_a_closed_class`
  and `main_sync::follower::tests::a_remote_unavailable_deferral_logs_the_sanitized_failure_class`.
