# AQ playbook owner foundation

An internal embedding of the exact aq-playbooks source pinned in
`vendor/aq-playbooks-source-0.2.0-e8b8241f.json`. By default, no domain commands or events
are registered. Explicit AQ adapters remain the embedding owner's responsibility.
The CLI and synthetic host are not dependencies. There is no automatic driver,
production registration, worker launch, supervisor, notification dispatcher or
public HTTP API in this crate.

`Owner::start` creates one dedicated synchronous OS thread. Its factory creates
storage/connections and performs migrations on that thread. PostgreSQL owns its
`aq_playbooks` schema and session advisory namespace lock; AQ supplies a stable
namespace and a new UUID incarnation. Reopening with another live connection is
refused. MemoryStorage is for tests/development, not cross-process fencing.

Requests and response serialization have bounded envelopes (default256KiB,
hard1MiB). Work/control/read queues are separate (default32/8/8, hard128/32/32);
read-only requests (`Inspect`, `Runs`, `Binding`, `InstalledArtifact`, the
catalog and active artifacts) wait on the read queue, served after control and
ahead of work, so a full work queue never refuses an inspection. Tick is
explicit and bounded (default8 transitions, hard64); `Drive` takes its own bounds
(transitions up to 4096, and a time budget) and hands each command a transition
created to the host before the next transition. There is no unbounded polling
loop or waiter registry. Control has priority **between** synchronous engine calls.
A stuck call cannot be interrupted. Timed-out admitted requests return Unknown;
they can still commit. In particular, raw Admit has no caller idempotency key and
must not be blindly retried. The next AQ-owned durable admission bridge must add
that contract before mounting a mutation API.

Drop never joins on an async executor or creates a replacement owner. A blocked
thread retains its storage/ownership until its actual call returns. Stop reaches
a call boundary, releases the namespace, and retires the queue; it proves no
external process stop. All domain effects remain unavailable. Last-handle drop
abandons pending queue replies conservatively and releases only after an active
call returns. The operator must not replace a stalled owner by assuming timeout
is proof of cessation.

For protected PostgreSQL, construct the authenticated TLS client inside the
factory, with its own connect deadline, then call `protected::storage`. It requires
a keyring and finite statement/lock deadlines (1ms–30s, lock<=statement), configured
before schema work. The host supplies verified TLS for remote DBs; this crate does
not turn a caller-created client into TLS. Disposable loopback tests explicitly
use NoTls. A production startup adapter/configuration is still pending.

`read_keyring` accepts a <=4096-byte regular file owned by the current uid, with
no group/other permission bits, opened no-follow/nonblocking. Use an operator-owned
private directory, never an agent-writable root. JSON has `active_key_id` and
`keys` (1–16 key-id→64-hex-character values); original key IDs and retired keys
must be retained for existing ciphertext. Key bytes and connection strings are
not exposed in inspection. No plaintext mode is silently selected by the protected
factory. The general storage factory exists for tests and explicit host adapters;
calling it does not attest production protection or authority.

Tests use synthetic pure artifacts and disposable PostgreSQL, including protected
envelopes, wrong-key refusal, owner exclusivity/restart, exact artifact integrity,
queue overload, unknown timeout, and nonblocking drop. The separate aq-server
fixture holds synchronous initialization while actual HTTP readyz/renew/cancel
operations progress. It does not qualify a native harness or production host.

PB04's 25ms budget remains unmet: transition count bounds do not imply wall-time
bounds, and retained namespace snapshots/indexes still have measured history cost.
See `docs/implementation/AQ-12-through-17-plan.md` for the twelve command owners,
durable outbox/recovery and later integration gates.

## Explicit registered owner (0.1.1)

The default `Owner::start` still registers nothing. `start_registered` accepts a
trusted exact finite registry and an owning DomainHost factory after actual
engine namespace acquisition. It supports only the twelve specified command
names and reconcilable effects; installation/restart rejects changed or unknown
contracts. This is not a wire-supplied authority permit. The concrete AQ service
adapter lives in aq-server (`crates/aq-server/src/playbooks/host_adapters.rs`).
It registers all twelve commands. `judgment.request` is served by the server's
internal work service (`playbooks/internal_judgments.rs`). `check.request` has no
executor bound, so it refuses (`playbooks/runtime.rs`).

The0.1.1 version consumed the separately qualified exact a463e59 source publication
(runner/Postgres0.1.1, unchanged model0.1.0); the original42/0.1.0 vendor source
remains retained unchanged. `AdmitOnce` uses immutable engine receipts, while
historical Admission lookup cannot create a run or renew authority. Explicit
Reconcile and Cancel Host modes separate lookup/stop from fresh dispatch. Public
inspection uses the existing bounded sanitized projection. Event acceptance,
fanout and run progress remain separate operations and acknowledgements.

## Confirmed admission recovery (0.1.2)

Host0.1.2 consumed the separately versioned exact d3bd349 source
archive (runner/Postgres0.1.2, unchanged model/compiler0.1.0). The old host1.1
source and engine archives remain immutable. Confirmed Unknown→Accepted resumes
the same blocked invoke before final completion; cancellation and authority
checks remain separate. No automatic repair of old already-stranded1.1 states or
online mixed-version namespace adoption is qualified. AQ uses a deliberately new
namespace/source pin for this runtime; existing origins are not restamped. This
is a correctness fix, not PB04 performance closure.


## Current catalog inspection (0.1.3)

Host0.1.3 consumes exact component source0173673 (runner/Postgres/CLI0.1.3,
unchanged model/compiler0.1.0). The new additive
`Owner::inspect_catalog(CatalogQuery, deadline)` sends a private typed read message
through the existing owner thread and delegates to that Engine's actual storage.
Existing public Request and Error enum variants and serialization are unchanged;
`CatalogCallError` preserves typed catalog conflicts/unsupported results without
adding a legacy wire operation. Reads use the bounded read queue and cannot
starve stop/cancellation control priority.

A single actual bounded query after Engine acquisition establishes
`Owner::catalog_supported()`. The result metadata is discarded. The support flag
never claims cached current contents or later health; bootstrap need not query
the engine. Later ownership loss, unsupported profiles or corrupt projections
remain errors, never empty lists or startup-configuration fallbacks. Stop clears
support before its acknowledgement. `Owner::catalog_support()` returns a weak
live handle: capability checks can observe stop/thread exit without engine I/O
or extending the owner client lifetime. No State snapshot fallback is permitted.

Component migration4/writer-format2 fences previously opened legacy writers.
Retire a prior owner before deployment; do not apply this candidate to an active
legacy database as a metadata preview. The consumer source qualification and
no-canonical-change boundary are tracked in
[API-05 current catalog](../../docs/implementation/API-05-current-catalog.md).

## Live-state engine (0.2.0, 5b86e0f)

The host consumes exact component source 5b86e0f (model, compiler, runner,
postgres, simulation and CLI all 0.2.0). The current pin is
`vendor/aq-playbooks-source-0.2.0-e8b8241f.json` (see the next section). This engine drains a namespace an
older engine wrote, a bounded amount per commit. `Limits::engine_retention`
(`[playbooks.engine_retention]`: `event_replay_ms`, `admission_replay_ms`,
`replay_keep`, `history_keep`, `audit_ms`; the engine's defaults) is written
into the namespace's retention policy at open, in one commit, only when it
differs from the stored policy. A finished run leaves the
State as history; `Request::Inspect` serves live State plus history, while
`Request::Runs` lists live runs only. `Request::AdmitOnce` and `Request::Event`
take an optional `requested_at_ms` and call the engine's `admit_once_at` /
`admit_event_at`; aq-server sends `None`. A repeat of a forgotten key with an
old request time would return the new `Error::Stale`, the outcome of that one
request; `Error::NotFound` names what the engine no longer holds (a forgotten
event, for `Fanout`). `drive::run` and `drive::retry` drive and reopen with a
bounded backoff; `protected::Timeouts` are the engine session deadlines. The engine has no namespace limits: the
`EngineConfig` limits in `Limits` are accepted and ignored. A storage wrapper
must forward `persists_history`, `history_page` and `delete_history`, or
`Engine::new` refuses it. See
[the vendor note](../../docs/implementation/playbook-authoring-B1-interim-vendor.md).

## Bounded artifact retention (0.2.0, 7e1d8b9)

The host now consumes aq-playbooks protected main 7e1d8b9 (crate versions
still 0.2.0, so the pin carries the commit in its name; it replaces c6c3f18).
The host API did not change. The engine now disposes of installed artifacts
nothing references, keeping the newest `artifact_keep` (default 4, not set by
`[playbooks.engine_retention]`) activated artifacts of each source as the
rollback window. Re-activating a digest outside that window answers
`NotFound` unless it is installed again. Compatibility evidence (c6c3f18
namespace advanced by 7e1d8b9, reopened by c6c3f18 and again by 7e1d8b9) is in
[playbook-runner-7e1d8b9.md](../../docs/implementation/playbook-runner-7e1d8b9.md).
