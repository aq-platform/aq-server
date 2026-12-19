<<<<<<< HEAD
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

## Host evidence at 16:54Z and what it rules out (successor attempt)

Global's diagnostics (boot b5ac4657 on 40bd376f, before ffbe3caa) showed
check waits failing with `github_transport: error sending request` and
`github_transport: error decoding response body` while GitHub REST quota was
healthy (4862/5000, no hold), `remote_unavailable` main syncs for every
project, slow PostgreSQL statements and a playbook `work.read` that arrived
2.3 s after its deadline. No advisory lock was held.

- **The GitHub text named only the stage.** `github::client::transport` kept
  `reqwest::Error::to_string()`, which is "error sending request" or "error
  decoding response body" and nothing of the cause. `bytes()` reports any
  body failure as "decoding", including a timeout. With
  `request_timeout_secs` at its default of 10 s, both strings fit a request
  that ran out of time as well as a dropped connection. **Changed:** the
  error now keeps the stage and adds a closed class read from the error chain:
  `timeout`, `dns`, `tls`, `connection_refused`, `network_unreachable`,
  `connection_reset`, `connection_closed`, `connect`, `body`, `request` or
  `other`. For example: `github_transport: error decoding response body
  (timeout)`. No text from the chain is kept, so no URL or credential can
  leak. Tests: `aq-delivery` `github::tests::transport::*`.
- **The server's HTTP stack did not change.** `Cargo.lock` has not changed
  since 2026-12-17 (reqwest 0.12.28, rustls with webpki roots, no gzip, no
  HTTP/2). The HTTP client is built once per adapter and shared.
- **aq-git 71a9f7bd retains GitHub refs correctly.** It was built from the
  pinned source (`cargo build --locked --release -p aq-git-cli`) and run with
  Git 2.56.0. `repo.register` followed by `repo.retain_ref refs/heads/main`
  against `github.com/aq-platform/aq-git` succeeded, both without a profile
  and with a `github_app` profile and grant file. Against
  `github.com/aq-platform/aq-server`, a first retain into an empty pool took
  54 s, 24.5 CPU-seconds and a peak child RSS of 227 MiB. An incremental
  retain 30 merges behind took 3 s, 1.8 CPU-seconds and 82 MiB. So nothing in
  the binary fails a fetch deterministically.
- **`remote_unavailable` is a non-auth, non-timeout failure of the git child.**
  aq-git maps git's authentication text to `remote_auth_failed`, its own
  deadline to `git_timeout`, and an unreadable or expired grant to
  `invalid_configuration`. Everything else that makes `git ls-remote` or
  `git fetch` exit non-zero is `remote_unavailable`: DNS, connect, TLS, a
  reset or truncated transfer, or a child killed by a signal (for example the
  OOM killer). **aq-git clears git's stderr before it answers**
  (`RemoteAuth::finish`) and the message is fixed ("Remote Git command
  failed"). So the `git_failure_class` added by #971 stays empty for every
  refusal from aq-git 0.2.0 at 71a9f7bd. Classifying it needs an aq-git
  change: a closed class in the error details. That change belongs to the
  aq-git repository.
- **Resource caps.** `compose.yaml` gives aq-git `cpus: 0.25` and
  `mem_limit: 256m`, shared by the service and every git child. The server
  has 0.5 CPU and 512 MiB, PostgreSQL 0.5 CPU. A first fetch of aq-server
  (227 MiB in one child) cannot fit beside the service under the aq-git cap.
  Any rebuild of that pool would be killed and reported as
  `remote_unavailable`. That cannot explain the small repositories failing
  too.
- **What one cause would explain both.** The server's HTTPS calls to GitHub
  and aq-git's git-over-HTTPS share only the host's egress (the `edge`
  network, DNS) and the host's CPU. Failures at both the request and the
  body stage, together with late deadlines and slow PostgreSQL statements,
  fit either egress trouble or a starved host. Neither one is a defect in
  this repository's code. The new class tells them apart: `timeout` points
  to load, while `dns`, `connect`, `connection_reset`, `connection_closed`
  or `tls` point to egress.

## Still needed (operator, with host access)

0. After this change is deployed: the class in `github_transport: <stage>
   (<class>)` from check waits and the default branch check.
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

- `aq-delivery` `github::tests::transport`: a request timeout, a body that
  stalls past the timeout, a body cut short, a hangup before the response, a
  refused connection and a failed TLS handshake each name their class, and
  no URL, path or credential appears in the error.

- `aq-delivery` `commands::default_branch_checks::tests` (task 1017809c):
  forge network failure, auth failure, rate-limit hold, unconfigured App,
  credential redaction, and a genuine aq-git transport failure that still
  reads as aq-git.
- `aq-delivery` `main_sync::tests::remote_failures_are_reduced_to_a_closed_class`
  and `main_sync::follower::tests::a_remote_unavailable_deferral_logs_the_sanitized_failure_class`.
=======
# December 19 GitHub transport cause label

Production `github_transport` errors previously carried only reqwest's
generic description, for example `github_transport: error decoding response
body`. That text does not say whether the request timed out, the peer closed
the connection, or name resolution or TLS failed, so a readiness repair could
not tell host load from a network fault.

## Cause classes

The GitHub client (`crates/aq-delivery/src/github/client.rs`) now appends
exactly one cause class to every transport error, for example
`github_transport: error decoding response body (timeout)`. The class comes
from walking the reqwest error's source chain (reqwest `is_timeout`,
`is_connect`, `is_body` and `is_request`, hyper error kinds and
`std::io::ErrorKind`). Only the class is added. The message never includes a
URL, path, query, header or credential, and no text from the source chain is
copied into it.

| Class | Meaning | Usual interpretation |
| --- | --- | --- |
| `timeout` | The client's request timeout expired, before the response or while the body was streaming. | Host load: the GitHub side, the aq-server process or a capped container is too slow. |
| `dns` | The resolver failed for the API host. | Network. |
| `tls` | TCP connected, but the TLS handshake failed or ended early. | Network (an intercepting proxy, or a wrong endpoint). |
| `connection_refused` | Nothing listened on the address. | Network or endpoint configuration. |
| `network_unreachable` | No route to the network or host, or the network is down. | Network. |
| `connection_reset` | The peer reset or aborted the connection, or the pipe broke. | Network. |
| `connection_closed` | The peer closed the connection before the response, or before the promised body length. | Network. |
| `connect` | A connect failure with no more specific cause. | Network. |
| `body` | A body or decode failure with no more specific cause. | Inspect further. |
| `request` | A request failure with no more specific cause. | Inspect further. |
| `other` | Any other reqwest failure. | Inspect further. |

So `timeout` points to host load. `dns`, `connect`, `connection_reset`,
`connection_closed` and `tls` point to the network.

`tls` is inferred from an `InvalidData` or `UnexpectedEof` I/O error during
the connect phase. tokio-rustls reports rustls handshake errors that way, and
aq-delivery does not depend on rustls directly to downcast them. A `dns`
result relies on hyper-util's fixed `dns error` connect message.

Local socket tests in `crates/aq-delivery/src/github/tests/transport.rs`
cover the following cases: timeout before any response, a stalled body
(`timeout`), a body cut short and a hangup before the response (both
`connection_closed`), a refused connection, and a failed TLS handshake.

## Related findings (not changed here)

- aq-git discards git's stderr, so a failing git transfer through aq-git
  reports no cause. That fix belongs to aq-git and is routed separately.
- `compose.yaml` caps `aq-git` at 0.25 CPU and 256 MiB of memory. A full
  aq-server sync was measured at 227 MiB, close to the limit. Under that cap,
  CPU throttling and memory pressure appear as `timeout` here, not as
  network classes. This document does not change any compose limit.
>>>>>>> refs/remotes/central/main
