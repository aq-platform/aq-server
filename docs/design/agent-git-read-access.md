# Read-only Git access for task attempts (server half)

**Status:** draft for owner review, 2026-12-09. Nothing here is built yet.
This task changes no code.

**Task:** `e7a3b1c9-4d2f-4a8e-b6c1-20261209f001` (server half). The aq-worker
half is task `e7a3b1c9-4d2f-4a8e-b6c1-20261209f002` (workspace remote setup).
It implements the contract in §9.

**Related:** spec 0016 §5 (central aq-git, node git grants), spec 0006 (agent
channel, grants, refusals), `docs/superpowers/specs/2026-11-20-supervisor-code-read-design.md`
(read-only fetch for supervisors).

## 1. Problem

Owner request, 2026-12-09: an agent gets only a snapshot of `main`. It has no
history, and it cannot check out an existing task or PR branch. So it does
repair and rebase work blind. It cannot run `git log`, `git blame` or
`git merge-base`, and it cannot look at the branch it was asked to fix.

This proposal lets an attempt **fetch**, read-only, a small set of refs from
the project's repository in central aq-git. The fetch goes through aq-server,
and aq-server authorizes every request. Writes stay as they are: the node
checkpoints the workspace, pushes the task ref under its own grant, and
delivery publishes (spec 0016 §5.1–§5.3).

## 2. What exists today (evidence)

Checked against this repository at `f1497a7f` (main when this task started).

| Piece | State | Evidence |
| --- | --- | --- |
| aq-server: config for aq-git's smart-HTTP socket | **Wired, optional.** `[delivery] git_http_socket`. It is unset by default. | `vault.production.example/config.toml:67` (commented out); `crates/aq-server/src/profiled_execution/git_grant.rs:16-18` (`socket()`); `docs/operations/delivery-enrollment.md:42` |
| aq-server: node fetch/push proxy | **Wired.** `GET/POST /v1/git/{repository}/{*path}` uses the node credential and `AQ-Attempt`. It forwards to the socket under the attempt's recorded grant. | `crates/aq-server/src/profiled_execution/git_grant.rs:59-68` (`routes`), `crates/aq-delivery/src/git_grant.rs:603-690,737-779` (`serve`, `forward`, `to_aq_git`) |
| aq-server: node sibling-workspace proxy (read or write) | **Wired.** `/v1/git/workspaces/{project}/{repository}/{*path}`. It refuses `receive-pack` for a read workspace. | `crates/aq-server/src/profiled_execution/git_grant/workspaces.rs:124-130`, `proxy()` |
| aq-server: supervisor read-only fetch | **Wired** when the socket is configured (`supervisor_full_access` is a default feature, `crates/aq-server/Cargo.toml:104`). `/v1/supervisor/git/{repository}/{*path}` serves fetches only, under a fixed read grant. | `crates/aq-supervisor-control/src/git.rs`; `aq_delivery::git_grant::serve_read` (`aq-delivery/src/git_grant.rs:692-735`); `protocol/commands/v1/routes.json:123` |
| aq-server: admission lane for transfers | **Wired.** `/v1/git/` and `/v1/supervisor/git/` are classified `GitTransfer`. | `crates/aq-server/src/admission.rs:77-79,119-121` |
| aq-git: second Unix socket for smart HTTP | **Optional at runtime.** The compose supervisor script passes `--git-http-socket` only when `AQ_GIT_HTTP_SOCKET` is set. The default is empty. | `scripts/dev-git-supervisor.sh:5-12`; `compose.yaml:126-129`; `compose.dev.yaml:132-135` |
| aq-git version pinned in **this** repo | **v0.2.0 (`e75f7b4`), which has no smart HTTP.** The vendored source contains no `git-http-socket` and no `git_http`. The pinned v0.2.0 binary in this sandbox (`/opt/aq/bin/aq-git --help`) has no such flag. The script comment says so: "Only an aq-git with git smart-HTTP accepts the flag". | `vendor/git-candidate.json`; `Dockerfile:3-8`; vendored source checked with `grep -rn git-http-socket` (no match) |
| Live ms1 | **Reported live, not verified here.** The supervisor code-read design says that on ms1 "aq-git's git-over-HTTP socket and the server's `[delivery] git_http_socket` are already live; the delivery pilot turned them on". It also says aq-git advertises only `refs/heads/main` and `refs/heads/aq/*` (`transfer.hideRefs`). The aq-git revision the task names (`a9b088e5`, `docs/aq-integration.md`) is not in this sandbox. | `docs/superpowers/specs/2026-11-20-supervisor-code-read-design.md:14-16`; `docs/operations/delivery-enrollment.md:18` |
| **Agent access to Git** | **None.** No agent route, grant or command reads Git. The agent channel refuses the `/v1/git/` namespace. The closest an agent gets is `result.review.patch`, one retained patch. | `protocol/commands/v1/routes.json:133,137` ("never reachable through the agent channel, which refuses this namespace"); `crates/aq-agent-grants/src/lib.rs:20-60` (`op::ALL` has no git operation); `aq commands` in this sandbox |

**Answer to criterion 1:** the endpoint exists and is wired for **nodes** and
**supervisors**, and only where the deployment sets both `AQ_GIT_HTTP_SOCKET`
on an aq-git that supports it and `[delivery] git_http_socket` on the server.
The aq-git pinned in this repository does not support it. ms1 runs one that
does, as documented. Nothing serves it to **agents**. This proposal adds that
path.

One more fact shapes the design. The node proxy forwards only the client
headers in `FORWARDED` (`aq-delivery/src/git_grant.rs:48-55`). `Git-Protocol`
is not among them. So aq-git always sees a protocol v0 request. In stateless
HTTP v0, `git upload-pack` serves only objects reachable from the refs it
advertised itself. Protocol v2 drops that rule ("wants can be anything").
§4.3 relies on the v0 behaviour.

## 3. Shape

```
sandbox: git fetch aq ──HTTP──▶ in-sandbox bridge ──▶ /aq/channel/aq.sock
   (no credential)                (aq-worker, §9)            │
                                                             ▼
                       node AgentChannel proxy: strips Authorization,
                       injects the attempt's aqa_ credential (spec 0006 §5.1)
                                                             │
                                                             ▼
             aq-server  GET  /v1/agent/git/{repository}/info/refs?service=git-upload-pack
                        POST /v1/agent/git/{repository}/git-upload-pack
               1. authenticate the agent credential (existing)
               2. check the git.read grant and the live attempt
               3. resolve the attempt's ref allowlist
               4. limits and audit
               5. filter the advertisement and check the wants
                                                             │
                                                             ▼
               aq-git git socket ([delivery] git_http_socket), fixed read grant
```

- **Path.** `/v1/agent/git/{repository}/{*path}` on the machine listener. The
  channel already forwards the `/v1/agent/` prefix (spec 0006 §5.1), so the
  channel needs no new prefix rule. The node namespace `/v1/git/` stays
  refused by the channel. That keeps the confused-deputy boundary simple: an
  agent request can never carry node authority. The route gets its own class,
  `agent_git`, in `protocol/commands/v1/routes.json`. It cannot be a registry
  command because the body is git's wire protocol, not JSON. `agent_legacy`
  is the wrong class because it describes routes being retired.
- **Methods.** Only `GET info/refs?service=git-upload-pack` and
  `POST git-upload-pack` are forwarded. Everything else is refused before
  aq-git sees it (§4.1).
- **Discovery.** The agent command `git.access.show` (`aq git access show`,
  grant `git.read @ attempt:self`) and the node route
  `GET /v1/git/grants/{attempt}/agent-read` (node credential) both return the
  document in §9.2.
- **Forwarding** reuses `aq_delivery::git_grant`'s `to_aq_git` with the fixed
  read grant `READ_GRANT` that supervisors use (base 40 zeros, a dummy task
  ref, `max_push_bytes` 1). Those headers only satisfy aq-git's syntax check.
  No push is ever forwarded. The new code goes in a small workspace crate
  (`aq-agent-git`): pkt-line filter, request checker and limits. That keeps
  the aq-server lib near zero net lines, since its line budget is at its
  ratchet.

## 4. Authorization model

### 4.1 Read-only

- Allowed: `GET .../info/refs?service=git-upload-pack` and
  `POST .../git-upload-pack`. These are the v0 ref advertisement and the
  fetch. With v0, the ref listing is the advertisement. There is no separate
  v2 `ls-refs`, because `Git-Protocol` is never forwarded (§2).
- Refused with **403 `read_only`**, never forwarded and audited:
  - `info/refs?service=git-receive-pack`;
  - `POST git-receive-pack`;
  - any other path, method or query.
- The agent's writes still leave only through the node: checkpoint, push of
  `refs/heads/aq/<task-id>` under the node grant, and delivery publish. This
  design adds no write path.

### 4.2 Who and when

A request is served only when all of the following hold, checked in one short
transaction at the start of each HTTP request:

1. **Agent credential.** The `aqa_` bearer authenticates, with the existing
   `agent_access::authenticate_locked`. That covers verifier match, not
   revoked, not expired, and the binding `generation`, `session_id` and
   `boot_id` matching the live attempt, else `stale_generation`
   (`crates/aq-server/src/agent_access.rs:678-740`).
2. **Grant.** The sealed grants hold `git.read @ attempt:self`. This is a new
   operation in `aq_agent_grants::op`. It is resolved like every other grant
   (spec 0006 §6.3: profile, then project ceiling, then owner overrides, then
   inheritance), and an owner removal narrows a live attempt at once.
3. **Live attempt.** The attempt has `holds_task`, its hot authority is not
   revoked, it has no cancellation, and it has recorded no result report.
   This is the same predicate the node workspace proxy uses
   (`git_grant/workspaces/attempt.sql`).
4. **Repository.** `{repository}` is the `repository_id` of the attempt's own
   project binding (`profiled_launches.execution_spec.source.repository_id`),
   and that binding is enabled. Sibling repositories from
   `task.workspace.request` are out of scope (§10).
5. **Assignment generation.** The attempt's frozen ref grant row (§4.4) has
   the attempt's current `assignment_generation`
   (`profiled_launches.launch_binding->>'assignment_generation'`). A new
   assignment generation needs a new frozen row, so a grant never carries over
   to another assignment.

Refusals use spec 0006 §6.8 codes in a `text/plain` body. git prints the body
to the user as `remote:` lines, as the supervisor route already does.

| Status | Code | When |
| --- | --- | --- |
| 401 | `session_revoked`, `session_expired`, `unauthorized` | Credential checks (existing) |
| 403 | `grant_missing` | No `git.read` |
| 403 | `scope_denied` | Another repository, or the attempt is not live (result recorded, cancelled, not holding its task) |
| 403 | `read_only` | Any push route |
| 403 | `ref_not_granted` | A `want` that is not the current head of an allowed ref (§4.3). The message says to run `git fetch` again, because an allowed ref that moved between advertisement and fetch also lands here |
| 400 | `bad_request` | Malformed pkt-lines, unsupported capability (`filter`, `deepen-not`), or a request body over the cap |
| 404 | `agent_git_unavailable` | No `git_http_socket` configured |
| 413 | `fetch_too_large` | Response byte cap reached (the stream is cut, so git reports an early EOF; the audit row says why) |
| 429 | `quota_exceeded` | Rate or concurrency cap (`Retry-After` set) |
| 503 | `unavailable` | Database, Settings or aq-git unavailable, or the transfer deadline passed |

### 4.3 The ref allowlist and how it is enforced

The allowlist for an attempt is:

1. `refs/heads/main`: the followed branch, as central aq-git keeps it
   (spec 0016 §5.1). `HEAD` is served only as a symref to it.
2. `refs/heads/aq/<task-id>`: the attempt's own task ref. This is the
   delivery grant's `task_ref` when one exists, else derived from the task
   ID. It is advertised only if the branch exists. That is the case for a
   returned task or a handed-off task.
3. **Explicitly granted refs** for the task (§4.4), for example the branch of
   the task whose PR this task repairs.

Every entry is one exact ref name. Patterns are not allowed. Only
`refs/heads/main` and `refs/heads/aq/<uuid>` of a task **in the same project
and repository** can be granted. Those are the only refs central aq-git
holds and advertises. Try refs (`TRY_PREFIX`) are never listed, and another
task's branch is listed only when it was granted explicitly.

aq-git exposes every `refs/heads/aq/*` ref. So aq-server enforces the
allowlist itself, at both steps of the v0 protocol:

- **Advertisement.** The server reads aq-git's `info/refs` response (at most
  4 MiB) and parses its pkt-lines. It drops every ref, and its peeled `^{}`
  line, that is not in the allowlist. If the first line was dropped, it moves
  the capability list onto the first kept line, or onto the
  `capabilities^{}` placeholder when no ref is left. From the capability list
  it removes `filter`, `deepen-not`, `allow-tip-sha1-in-want` and
  `allow-reachable-sha1-in-want`, and it rewrites `symref=` to keep only
  `HEAD:refs/heads/main`. It does not forward `Accept-Encoding` on this
  request, so the response is plain.
- **Fetch.** The server decodes the `upload-pack` request body. git gzips
  bodies over 1 KiB, so a `Content-Encoding: gzip` body is decoded within the
  request cap and forwarded decoded. Then it checks:
  - every `want <oid>` is the **current** head of an allowed ref, read from a
    fresh advertisement that the server fetches from aq-git and filters the
    same way. Any other want gives `ref_not_granted`. The server keeps no state
    between requests, so a ref that moved between advertisement and fetch is
    refused the same way, and `git fetch` run again succeeds. `main` moves
    only at sync, and the own ref only when the node pushes at the end;
  - `filter` and `deepen-not` are refused. `deepen-not` makes upload-pack
    resolve an arbitrary ref name. `filter` (partial clone) would later need
    fetches of objects that are not ref tips;
  - `deepen`, `deepen-since`, `shallow`, `have` and `done` pass through;
  - a capability the client asks for must have been in the filtered
    advertisement.
- **Why this is enough.** With v0 over stateless HTTP, upload-pack serves only
  objects reachable from the wanted tips. The wants are checked to be allowed
  tips. So the pack holds only history of allowed refs. `Git-Protocol` must
  stay unforwarded on this route. The route test asserts that it is dropped.
- **Defence in depth (recommended before default-on, §8 step 5).** This needs
  an aq-git release. aq-git accepts a server-set header
  `AQ-Visible-Refs: <ref> <ref> …` and runs that upload-pack with
  `-c uploadpack.hideRefs=refs/ -c uploadpack.hideRefs=!<ref>` for each
  listed ref. aq-git then refuses non-allowed objects itself, even if the
  server's parser has a bug.

**Known residual leak.** In negotiation, upload-pack ACKs `have` lines for
objects it holds. A client that already knows an object ID can learn whether
the project's repository contains it. This reveals nothing it did not
already know except presence. Hiding it would mean refusing `have`s that are
not reachable from allowed refs, which needs aq-git's help. It is listed in
§7.

### 4.4 Explicit ref grants

- **Task level:** new table `task_git_read_grants(task_id, ref, source_task_id,
  reason, granted_by, granted_at, revoked_at, revoked_by)`. At most 16 live
  rows per task. `ref` must be `refs/heads/aq/<source_task_id>` with the
  source task in the same project, or `refs/heads/main`. That is the same
  project and repository.
- **Who can grant:**
  - the owner, with the owner-only action `task.git_read.grant` and
    `task.git_read.revoke`. Changing grants is owner-only (spec 0006 §6.2);
  - the supervisor, through its action registry, for tasks in its projects;
  - the delivery playbook, when it creates a repair task for a result. This
    is a follow-up host command. Until it exists, the playbook asks the
    supervisor.

  An agent can never grant refs, not to itself and not to a subtask it
  creates.
- **Frozen per attempt:** at offer time, the live task-level rows are copied
  into `agent_git_read_refs(attempt_id, assignment_generation, ref, why,
  source_task_id, reason)`. `why` is `main`, `own_task` or `granted`. A
  request needs the frozen row **and**, for `granted`, the task-level row
  still unrevoked. So a revocation narrows a live attempt on its next
  request. A new grant reaches the next attempt only. That is spec 0006
  §6.3's narrowing and widening rule.
- **Expiry:** authority ends with the attempt. That happens at result
  recorded, cancellation, closure, revocation or credential expiry (§5),
  because §4.2 is checked on every request. The frozen rows stay as the
  record of what was granted. They grant nothing once the attempt ends.

## 5. Credentials

- **No GitHub credential reaches the agent.** GitHub App tokens are minted and
  held only by trusted components (central aq-git and the server's App;
  `docs/operations/delivery-enrollment.md:13`). Agent traffic ends at
  aq-server, which talks to aq-git over a local Unix socket. aq-git's origin
  remote is never exposed, and the read grant forwards no push.
- **No new token.** The access credential is the attempt's existing `aqa_`
  agent credential, which is already attempt-scoped and version-fenced:
  - it is issued and rotated by `/v2/worker/agent-session`;
  - it expires at `min(ttl, grant_expires_at_ms)`;
  - it is revoked on closure, cancellation and disposition
    (`profiled_execution/{closure/service.rs,cancellation.rs,disposition.rs,phase_terminal/closure.rs}`;
    spec 0006 §2.3; `cancellation.rs:136-188`).

  The node's channel proxy holds it and injects it, so it never enters the
  sandbox (spec 0006 §5.2). The workspace's git config holds no credential, no
  credential helper and no `extraHeader`.
- **Stop and cancel:**
  - the server revokes the verifier, so the next request fails 401;
  - the node closes the channel socket (spec 0006 §5.4), which also cuts any
    transfer in flight;
  - as a backstop, the server rechecks §4.2 items 1–3 every 15 s while it
    streams a response, and it ends the stream when they no longer hold.

  The route does **not** hold row locks during a transfer. The node workspace
  proxy does, but an agent fetch can last minutes and must not delay a
  cancellation.

## 6. History depth and limits

- **Full history** for allowed refs. The server sets no shallow limit and
  forces no depth. Rebase, merge-base, blame and bisect need history, and the
  objects are the project's own code on refs the attempt may read anyway. An
  agent may ask for `--depth` or `--shallow-since` itself. Those pass through.
  Partial clone (`filter`) is refused (§4.3).
- **Limits.** These go in a new Settings value, `agent-git-limits`, owned by
  the owner like `delivery-limits`. Proposed defaults:

  | Limit | Default | Enforcement |
  | --- | --- | --- |
  | `max_fetch_response_bytes` (one upload-pack response) | 2 GiB | A counting body cuts the stream; `413 fetch_too_large` in the audit row |
  | `max_attempt_fetch_bytes` (sum over the attempt) | 8 GiB | Checked before each request against the audit total; 429 |
  | `max_requests_per_minute` (per attempt, all git requests) | 60 | Token bucket; 429 + `Retry-After` |
  | `max_concurrent_per_attempt` | 2 | 429 |
  | `max_concurrent_total` (all agents, server-wide) | 8 | 429. Stays below aq-git's read concurrency (aq-git 0.2.0 reports `concurrent_reads: 32`), so node clones and pushes keep their capacity |
  | request body (declared and after gzip decoding) | 1 MiB declared, 8 MiB decoded | 400 |
  | advertisement read from aq-git | 4 MiB | 503 (a repository with that many `aq/*` refs needs cleanup) |
  | transfer deadline | `delivery-limits.git_transfer_timeout_ms` (600 000 ms) | Same as the node route |

- **Admission.** `/v1/agent/git/` is classified `GitTransfer` in
  `admission.rs`, beside `/v1/git/`. It is not counted under the 30 s Bulk
  deadline.
- **Freshness.** Before an advertisement, the route runs the supervisor
  route's `freshness::Refreshes::ensure`, so `main` is current with origin.
  That call is shared and deduplicated, so many agents do not cause many
  syncs.

## 7. Audit

There is one row per git HTTP request in a new table,
`agent_git_transfers`:

| Column | Content |
| --- | --- |
| `id`, `aq_operation` | Row ID. `aq_operation` is the `aq-operation` UUID sent to aq-git, which links the row to aq-git's own logs. |
| `attempt_id`, `task_id`, `project_id`, `repository_id`, `assignment_generation` | Who and what |
| `kind` | `advertise`, `upload_pack` or `refused` |
| `refs` | jsonb. For `advertise`, the refs advertised with their heads. For `upload_pack`, each `want` with the allowed ref it matched. For `refused`, the requested path and the offending want or capability. |
| `request_bytes`, `response_bytes` | Bytes on the wire to and from aq-server (response counted by the same counting body that enforces the cap) |
| `status`, `code` | HTTP status and refusal code, if any |
| `started_at`, `finished_at` | `finished_at` is null while running, or when the server stopped mid-transfer |

- The row is written **before** forwarding and completed afterwards. So a
  transfer cut by a crash still leaves a record.
- Refusals also write the spec 0006 §6.7 `command_audit` decision, with
  command `git.fetch`.
- One `git fetch` is one `advertise` row plus one or more `upload_pack` rows,
  one per negotiation round. The last round carries the pack. The dashboard's
  session inspection can sum them per attempt (follow-up).
- Retention: rows are kept under `aq-row-retention` for 90 days. The owner
  sets this.

## 8. Rollout

1. **Owner review** of this document and the open questions in §11.
2. **aq-server (one task):**
   - the `git.read` grant operation;
   - migration with `task_git_read_grants`, `agent_git_read_refs` and
     `agent_git_transfers`;
   - the `aq-agent-git` crate;
   - the route, the discovery command and the node discovery route;
   - the `agent-git-limits` Setting;
   - the owner and supervisor grant actions;
   - the `routes.json` entry and the admission class.

   The route is mounted only with `[delivery] git_http_socket`. No profile
   holds `git.read` yet, so nothing changes for existing attempts.
3. **aq-worker (`…f002`):** the §9 contract. It does nothing when discovery
   answers 404, so it can ship before or after step 2.
4. **Pilot** on the ms1 scratch project:
   - grant `git.read` through an owner override for chosen tasks;
   - run one returned-task repair and one cross-task repair (explicit grant);
   - check the audit rows and byte counts;
   - check that another task's branch is refused by name and by object ID;
   - check that `git push aq` fails.
5. **aq-git `AQ-Visible-Refs`** (§4.3 defence in depth): one aq-git release
   and repin. Recommended before step 6.
6. **Default on:** add `git.read @ attempt:self` to the `aq.coding` default
   grant set (spec 0006 §6.6) for projects whose central aq-git serves smart
   HTTP. Update the runner note so agents know about `git fetch aq`.
7. **Rollback:** remove `git.read` from the default set or the project
   ceiling. Live attempts narrow immediately (§4.4). The worker's discovery
   then answers 404 for new attempts.

## 9. Interface contract for aq-worker

This section was posted on 2026-12-09 as comment
`8289b23c-ad1e-4316-ba58-79eb4be51c4f` on this task, for the counterpart task
`e7a3b1c9-4d2f-4a8e-b6c1-20261209f002`. That task should reference the comment.
This sandbox could not read or edit the counterpart task: `aq task show` for it
answered `not_found`.

### 9.1 Server endpoints

- **Agent transfer:**
  - `GET /v1/agent/git/{repository_id}/info/refs?service=git-upload-pack`
  - `POST /v1/agent/git/{repository_id}/git-upload-pack`

  Both run on the machine listener and are authenticated by the attempt's
  agent credential, which the channel proxy injects as
  `Authorization: Bearer aqa_…`. No other header carries authority. The
  server drops `Git-Protocol` and every `AQ-*` header a client sends.
- **Node discovery:** `GET /v1/git/grants/{attempt}/agent-read` with the node
  credential. It returns 404 when the attempt holds no `git.read`, when no
  endpoint is configured, or when the project binding has no repository.
- **Agent discovery:** command `git.access.show` (`aq git access show`). It
  returns the same document.

### 9.2 Discovery document

```json
{
  "repository_id": "<uuid>",
  "path": "/v1/agent/git/<repository_id>",
  "assignment_generation": 1,
  "refs": [
    {"ref": "refs/heads/main", "why": "main"},
    {"ref": "refs/heads/aq/<task-id>", "why": "own_task", "exists": true},
    {"ref": "refs/heads/aq/<other-task-id>", "why": "granted",
     "source_task_id": "<uuid>", "reason": "repair source"}
  ],
  "limits": {"max_fetch_response_bytes": 2147483648,
             "transfer_timeout_ms": 600000}
}
```

### 9.3 What the worker does

1. **Before the harness starts,** call node discovery. On 404, set up nothing.
   That is today's behaviour.
2. **Transport inside the sandbox.** Stock git cannot speak HTTP over a Unix
   socket. Provide a loopback bridge in the sandbox, for example
   `127.0.0.1:<port>` forwarding to `/aq/channel/aq.sock`, started before the
   harness and stopped with it. Another mechanism is fine if it keeps stock
   `git fetch` working and puts no credential in the sandbox. The remote URL
   is `http://127.0.0.1:<port>/v1/agent/git/<repository_id>`. It is not
   secret. Also write it to `/aq/in/env` as `AQ_GIT_REMOTE`.
3. **Workspace remote.** Set up remote `aq` in the workspace repository with
   one fetch refspec per allowed ref,
   `+<ref>:refs/remotes/aq/<ref without refs/heads/>`. For example, `main`
   maps to `refs/remotes/aq/main` and the own ref maps to
   `refs/remotes/aq/aq/<task-id>`. Also set:
   - `remote.aq.tagOpt = --no-tags`;
   - `remote.aq.pushurl = aq-read-only://push-disabled`, so `git push aq`
     fails locally with a clear message.

   Seeding the history from the node's own clone of central aq-git, without
   a second transfer, is recommended. The `.git` directory stays out of the
   retained checkpoint, as it is today.
4. **Channel proxy (`AgentChannel`).**
   - Forward `/v1/agent/git/` for GET and POST. It is under the existing
     `/v1/agent/` prefix. Keep refusing `/v1/git/`.
   - **Stream** responses without buffering them whole, up to
     `max_fetch_response_bytes`.
   - Accept request bodies up to 1 MiB, and pass `Content-Encoding: gzip`
     through untouched.
   - Allow a request to run as long as `transfer_timeout_ms`.
   - Keep stripping client `Authorization` and injecting the attempt
     credential.
5. **Stop, cancel or expiry.** Close the channel, which ends transfers in
   flight, and stop the bridge. The sandbox holds nothing to revoke.
6. **Never** put GitHub tokens, the node credential, the `aqa_` credential,
   the central aq-git socket or an origin URL into the sandbox or the git
   config. The existing `aqa_` leak scan stays in force.
7. **Errors** reach git as HTTP status plus a `text/plain` code (§4.2). The
   worker does not retry on the agent's behalf.

## 10. Out of scope

- Any write by the agent. Pushes, tags and ref changes still go only through
  checkpoint, the node push and publish.
- Branches that exist only on GitHub, such as human-authored PR branches not
  named `aq/<task-id>`. Central aq-git does not hold them. Exposing one would
  need aq-git to retain it under a granted name first (a `repo.retain_ref`
  extension).
- Sibling repositories approved through `task.workspace.request`. They could
  reuse this route later with their own allowlist.
- Protocol v2. It could be enabled once aq-git enforces `AQ-Visible-Refs`.

## 11. Risks and open questions

**Risks**

| Risk | Mitigation |
| --- | --- |
| A parser bug in the advertisement filter or the want check serves another task's branch | Strict pkt-line parsing that refuses anything unknown; table tests; v2 never forwarded; aq-git `AQ-Visible-Refs` before default-on |
| `have` ACK oracle: presence of a known object ID | Accepted for the pilot (same project only). It closes only with aq-git help |
| Unmerged work of other tasks, possibly with mistakes or secrets, read by another agent | Exact-ref grants only, set by the owner, supervisor or playbook. The node's secret scan before commit still applies (spec 0016 §5.3) |
| Agent fetches crowd out node clones and pushes on aq-git | `max_concurrent_total` below aq-git's read slots, and the `GitTransfer` admission lane |
| Large repositories (vendored tarballs make history heavy) | Per-response and per-attempt byte caps; the agent may use `--depth`; seeding history from the node clone (§9.3.3) |
| The channel proxy's framing bounds (B6b) buffer or cut large responses | Contract §9.3.4. The pilot measures a full `main` fetch |
| `/v1/agent/` is the prefix that spec 0006 §9 plans to retire | The contract names `/v1/agent/git/` explicitly. A retirement must keep it or move it with a matching channel change |
| A long transfer outlives a cancellation | Channel close, the 15 s recheck, and the transfer deadline. No locks are held |
| Audit table growth | One row per request; row retention |

**Open questions for the owner**

1. Should `git.read` be in the `aq.coding` default set (step 6), or only
   granted per task?
2. Are the default limits right (2 GiB per fetch, 8 GiB per attempt, 60
   requests per minute)?
3. Must aq-git `AQ-Visible-Refs` land before the pilot, or only before
   default-on (as proposed)?
4. May the supervisor grant refs, or only the owner and the delivery
   playbook?

## 12. Test plan

- **Unit (`aq-agent-git`):**
  - advertisement filter: first-line capability move, empty result,
    `^{}` peeled lines, `HEAD` symref rewrite, capability stripping, size cap,
    malformed pkt-lines;
  - request checker: allowed and disallowed wants, a want at an allowed ref's previous head, `filter` and
    `deepen-not` refused, `deepen` and `shallow` passed, gzip decoding with
    the decoded-size cap (gzip bomb), malformed lines;
  - limit arithmetic.
- **Integration (`it_access`, new module `agent_git_read`, fake aq-git socket
  from `aq_delivery::git_grant::fake`):**
  - credential matrix: none, revoked, expired, `stale_generation`;
  - no `git.read` gives `grant_missing`;
  - another repository gives `scope_denied`;
  - result recorded, cancelled, or not holding its task gives `scope_denied`;
  - receive-pack advertisement and POST give 403, with nothing forwarded;
  - allowed fetch is forwarded with the read grant headers, and
    `Git-Protocol` and client `AQ-*` are not forwarded;
  - an explicit grant revoked mid-attempt is refused on the next request;
  - byte cap cut, 429 on rate and concurrency;
  - an audit row for each served and refused request, with refs and bytes;
  - node discovery: 404 without the grant;
  - `routes.json` route review passes.
- **Real git, once per release (not per PR, following the velocity rules):**
  run against an aq-git with smart HTTP and a stock git client through a
  loopback bridge. Clone `main` with full history, fetch the own ref and a
  granted ref, and check that each of these fails:
  - fetch of another `aq/*` ref by name;
  - fetch of another `aq/*` ref by object ID;
  - `git push`;
  - `git fetch --filter=blob:none`.

  This runs in the execution smoke on a stack with `AQ_GIT_HTTP_SOCKET` set,
  or as the step 4 pilot on ms1.
- **aq-worker side:** its own tests per §9. An end-to-end check that no
  `aqa_` string and no GitHub token appears in the sandbox, its git config or
  the transcript.
