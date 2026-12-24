# Retained-source inspection timeout (task 53ee2742)

Marketplace task `1e2a777c-5648-5c5d-8d52-93a244275416` repeatedly failed
at the final retained-source inspection on 2026-12-24. The supplied diagnostic
records `retention.inspect`, export handle
`66835849-d3f5-5edb-9ee5-4b7ba778673e`, and `timeout_ms=5000`.
The source checkpoint itself was reported healthy: result
`1b009ff8-bdf4-426a-aa1a-bde498ba827a`, checkpoint
`7ca0ab14e97223d37da207ae34f166039c5467c1`, source retention handle
`274f10ea-6d54-4631-80cf-91c40c414b18`.

## Established failure mechanism

`source_retention::profiled_base::inspect` used a hard-coded 5,000 ms
protocol and socket deadline, independent of `source_retention.git_deadline_ms`
(default 300,000 ms). Both initial export verification and the final publication
fence use this function. A response queued longer than five seconds therefore
failed even when it described healthy retained source. Its transport failure
became the generic `source_export_unavailable`.

An initial verification failure leaves the original export pending and uncharged;
a final inspection failure leaves it verified. After the orphan age, the reaper
can release either unused reservation. `orphans::next_offer_operation` derives a
new operation from a released receipt, allowing another reservation and export.
There was no persisted inspection-specific assembly gate to end that cycle.

The pinned aq-git revision `71a9f7bd3edf807403d548492361b75c4c70a89e`
uses `lifecycle.rs::inspect_retention` to read one `retention/<handle>.json`
record (`state/retention.rs::retention`). It does not scan or hash the bundle
contents for an exact-handle inspection. The request still crosses socket and
blocking-executor scheduling and binding admission. This rules out a direct
81.3 GB bundle scan in that handler, but does not measure live queue, metadata
I/O or scheduling delay. Aq-git also caps its own read execution budget at
10 seconds; the server's exchange bound leaves additional response room.

The regression tests control the peer response during offer assembly. One
advances Tokio's clock six seconds before returning a healthy inspection. The
other advances past the bounded inspection deadline, tests both pending and
verified exports, and exercises repeated recovery probes, worker polls and
hourly reaping. Neither test sleeps for the simulated inspection delay.

## Recovery behavior

Inspection now uses `min(git_deadline_ms, 20000)` for both the protocol deadline
and socket wait. The cap leaves publication time within the existing 30-second
observation lifetime. No verification or freshness requirement is relaxed.

A failed retention read records `source_retention_inspection_unavailable`, with
the assembly stage and `git_operation_id`, which is the inspected transfer's
retention handle. Its message names `retention.inspect` and `source.exports.show`.
Assembly checks this persisted hold before making another reservation.
Readiness recovery probes the exact recorded handle at the existing bounded
recheck interval, using the original stored request and the inspection permit.
Failed probes retain the hold; successful probes clear it with a comparison
against the observed hold, allowing ordinary assembly to verify current source
again. The probe never reserves, exports, releases or rewrites source. An unused
reservation may still be reaped once; failed probes cannot create hourly export
cycles. An explicit owner `task.retry` can request one full recheck if a reaped
transfer handle can no longer recover; it does not itself reserve or authorize
launch. Prepare and continuing-execution retain their existing two-second bounds.

## Live evidence still needed

The sandbox has neither the live aq-git store nor a diagnostics grant. The
supplied logs establish the server deadline failure, but do not distinguish Git
queue/lock contention, metadata/bundle work, or server scheduling pressure.
The reported 386 bundles / 81.3 GB and concurrent slow SQL/Graph failures are
context, not proof of one of those causes. Service-side timing evidence was
requested from the supervisor in message
`35466bc6-60bb-4251-a3ff-225527920396`. The global supervisor replied that none
is obtainable: platform diagnostics keep about three minutes of server log, the
server restarted at 06:35Z (boot `8e1eabab`), and the diagnostics surface has no
per-handle aq-git timings. Its later snapshot (387 bundles / 80.9 GB, no failed
or pending deletions, a 277 s `COPY` on `admission_artifacts`, upload refusals
under load, an `Overloaded` supervisor digest) suggests server-side load
contention, but is not proof for handle `66835849`. The recorded cause is
therefore the hard-coded five-second inspection deadline under load; the exact
share of Git queueing versus server scheduling remains unmeasured. Do not treat
the synthetic queue delay as proof of the live service bottleneck.

Protected CI and deployed pickup of Marketplace task `1e2a777c` from retained
result `1b009ff8` remain delivery/global-supervisor verification.

Local verification used the pinned aq-git source revision above (its Cargo.lock
SHA256 matches `vendor/git-candidate.json`) and Git 2.56.0. The sandbox's older
preinstalled aq-git rejected a feature during initial source admission; rebuilding
the pinned candidate allowed the real retained-patch recovery and fast-forward
scenario to pass. The export-pressure suite passes all 11 tests, including
receipt reuse, expiry, slow inspection, reaping, and explicit owner retry.
