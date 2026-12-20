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
- `compose.yaml` capped `aq-git` at 0.25 CPU and 256 MiB of memory. A full
  aq-server sync was measured at 227 MiB, close to the limit. Under that cap,
  CPU throttling and memory pressure appear as `timeout` here, not as
  network classes. Task 6a1f0d3e later confirmed and fixed this limit; see
  the next section.

## Root cause: the aq-git memory ceiling

Task 6a1f0d3e (after deploy bf7e55a3) reproduced the `remote_unavailable` main
sync of aq-server from the repository, without host logs.

**Measurement.** aq-git was built from the pinned source (71a9f7bd,
`cargo build --locked --release -p aq-git-cli`) and served with Git 2.56.0.
The test registered `https://github.com/aq-platform/aq-server.git` and ran
`repo.retain_ref refs/heads/main` into an empty pool, as the main sync does. A
sampler summed the RSS of the aq-git process and every descendant every 20 ms.
The sandbox had no writable cgroup and no Docker, so the 256 MiB cap itself
could not be applied. The peaks below are compared against it instead.

| Repository (first retain) | Peak tree RSS | Peak anonymous | `git index-pack` | CPU-s | Wall | Pool |
| --- | --- | --- | --- | --- | --- | --- |
| aq-server (82,515 objects) | **260 MiB** | **243 MiB** | 246 MiB | ~20 | 46 s | 439 MB |
| aq-git | 49 MiB | 17 MiB | 17 MiB | 1.8 | 6 s | 52 MB |
| aq-worker | 43 MiB | 11 MiB | 11 MiB | 2.3 | 5 s | 34 MB |
| aq-dashboard | 38 MiB | 7 MiB | 8 MiB | 4.7 | 13 s | 118 MB |
| aq-graph | 39 MiB | 9 MiB | 12 MiB | 0.4 | 2 s | 7 MB |

Repeated on 2026-12-20 against aq-server main 448bdcf18 (the commit then
deployed), with the same aq-git 71a9f7bd build and Git 2.56.0: the first retain
of aq-server peaked at 262 MiB tree RSS and 245 MiB anonymous memory (`git`
248 MiB). It took 46 s wall time and left a 442 MB pool. Main at that commit
still capped aq-git at 256 MiB, so the cause was unchanged by that deploy.

`git pack-objects` serving a full aq-server clone from that pool, with aq-git's
pack settings, peaked at 494 MiB RSS but only 53 MiB anonymous; the rest is the
mapped pack, which the kernel can reclaim.

**Cause.** One cgroup holds the aq-git service and every git child, and it
also charges the page cache of the 438 MiB pack being written. 243 MiB of
anonymous memory cannot fit 256 MiB beside that. The memory killer would end
the largest process, `git index-pack`. aq-git maps any non-zero exit of the remote
git child to `remote_unavailable` (`remote_git` in aq-git
`repository/mod.rs`). The failed fetch leaves no objects in the pool, so the
next main-sync pass fetches everything again and fails the same way, every
cycle. Only aq-server is over the cap. The 13:30Z diagnostics in the task
named only aq-server for `remote_unavailable`. The default branch warnings of
the other projects were GitHub API reads from the server process, which do not
use aq-git (see above). An incremental retain needs much less (about 82 MiB at
30 merges behind), so the loop starts only when the pool is empty or rebuilt.
The repository does not show why the aq-server pool was empty after the
1d6dc129 deploy.

**Not explained by this.** The 16:54Z host notes reported `remote_unavailable`
main syncs for every project. A first retain of every other project fits in
256 MiB with room to spare, and main sync retains scopes one at a time
(`main_sync::follower::sync_bound`). So those failures need a second cause,
such as egress trouble during the same window, when the server's own GitHub
calls also failed with `github_transport`. After deploy bf7e55a3, the git
stderr tail and exit signal from aq-git (e3266445) and `git_failure_class`
tell the two apart: a memory kill reads as signal 9 with no network message.

**What it is not.** CPU: at 0.25 vCPU the 20 CPU-second fetch needs at least
80 s, inside aq-git's 300 s child timeout and the 10 min
`git_transfer_timeout_ms` deadline, and a timeout would read `git_timeout` or
`deadline_exceeded`, not `remote_unavailable`. Readiness: aq-server opens a new
socket connection for each probe (`aq_human_http::readiness::git_ready`) and
for each aq-git call, and the aq-git `capabilities` answer is served from a
cached report. So there is no stale connection to recover from, and readiness
follows aq-git as soon as it serves again.

**Git memory settings.** aq-git runs every git child with fixed `-c` settings
(`pack.threads=2`, `pack.windowMemory=16m`, `pack.deltaCacheSize=16m`) and
clears `GIT_CONFIG_*`. So this repository cannot change them. Replaying the
received pack through `git index-pack --stdin --fix-thin`:

| Settings | Peak RSS | Peak anonymous | CPU-s |
| --- | --- | --- | --- |
| aq-git's (`pack.threads=2`) | 245 MiB | 241 MiB | 11.8 |
| `pack.threads=1` | 131 MiB | 127 MiB | 11.3 |
| `pack.threads=2`, `core.deltaBaseCacheLimit=16m` | 246 MiB | 242 MiB | 11.7 |

One index-pack thread halves the peak at no CPU cost (0.25 vCPU gains nothing
from a second thread). That is a follow-up for the aq-git repository.

**Fix.** `compose.yaml` raises the aq-git memory ceiling from 256 MiB to
512 MiB (`mem_limit` and `memswap_limit`), about twice the measured peak. That
leaves room for a concurrent clone (53 MiB anonymous), the service and page
cache. The host budget was already full (4.0 vCPU, 6,979,321,856 bytes, the
1 GB host reserve). So the 256 MiB comes from the sandbox user slice
(`deploy/systemd/aq-sandbox-user.slice.conf`, `MemoryMax` 3G to 2816M), and
the totals are unchanged. A sandbox's own memory limit must fit inside
2.75 GiB. The slice is installed on the host by hand, so it must be
reinstalled (`systemctl daemon-reload`) for the host reserve to return to
1 GB. Until then the host keeps 0.75 GB. The aq-git CPU ceiling stays at 0.25.

**Regression checks.** `scripts/test-compose-limits.py` (CI, no Docker)
requires the aq-git ceiling to hold the measured peak with 50 % headroom,
with no swap beyond it, and the production budget to still fit the host.
`aq-human-http` `readiness::tests::git_probe_recovers_when_aq_git_restarts_on_the_same_socket`
shows the readiness probe going degraded while aq-git is down (stale socket
left behind) and ready again once a new aq-git serves the same path, with no
server restart.

**Reproduce.** Build aq-git as above, then run
`aq-git --state-dir S --git-executable <git 2.56.0> --listen S/central.sock serve`.
Send `repo.register` (`{"identity":"repro","mode":"central","remote_url":"https://github.com/aq-platform/aq-server.git","allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"]}`,
binding generation 0), then `repo.retain_ref` (`{"ref":"refs/heads/main"}`,
generation 1), with `aq-git --socket S/central.sock --json --input req.json request`.
Sample `VmRSS` and `RssAnon` of the server and its descendants while it runs.

**Still to confirm on the host after deploy:** the aq-git container's OOM
count (`docker inspect --format '{{.State.OOMKilled}}'`, and `memory.events`
`oom_kill` for its cgroup) stops rising, and the aq-server main sync succeeds.
Then check that no `remote_unavailable` deferral appears for 15 minutes and
readiness stays green.
