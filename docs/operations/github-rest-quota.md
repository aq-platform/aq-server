# GitHub REST quota

`platform.diagnostics` includes `github_rest`. `forge` reports each API base and
installation's process-lifetime request counts, ranked by repository and pull
request (commit/check routes count against the repository). `top_consumer` names
the largest caller. `not_modified` counts conditional responses that reuse a
validated body. `gh_proxy.consumers` ranks supervisors by actual REST exchanges
in the diagnostics throughput window, including pagination and watch requests.
The supervisor ID is the audit actor ID. Old audit rows without counts contribute
commands only. GraphQL exchanges are excluded from both REST counters.
A `gh run watch` invocation normally polls every three seconds regardless of
how infrequently supervisors launch it. The proxy supplies a 60-second interval
when none was explicit, reducing its default watch request rate twentyfold;
explicit intervals are preserved.

Forge GETs with ETags send `If-None-Match` on subsequent reads, including across
newly constructed clients. A 304 reuses only the corresponding bounded cached
JSON body; errors never return cached success. REST writes invalidate validators.
This cuts charged quota for repeated check-await and delivery observations,
whose several REST reads every polling interval otherwise multiply per PR.
The cache holds at most 256 responses of at most 256 KiB per installation.

All forge REST calls using installation tokens share a serialized budget per
API base and installation. Response headers update the remaining quota and reset
time, including quota spent by supervisors or other external users. Admission
reserves a request before sending and stops at `ceil(limit / 5)` remaining.
A retryable error leaves observation undecided; diagnostics distinguishes
`github_quota_reserve`, `github_quota_exhausted` and `github_rate_limited`, with
reset/backoff timestamps. After reset the next request refreshes the budget.
Secondary limits obey Retry-After, with a 60-second fallback; missing primary
reset headers use a one-hour fallback. GraphQL uses a separate GitHub budget.

Counters and validators reset on server restart. The first response discovers
the quota; this is not a distributed reservation across server replicas, nor can
it prevent another application from spending the reserve. gh measurements are
recorded when the proxy command completes, so an active long-running watch is
not reflected yet. HTTP traces are stripped from returned stderr and are not
stored; only the exchange count is added to the existing command audit.
Production diagnostics are needed to establish the live top consumer and the
reduction on installation 186563138; sandbox regression tests use local HTTP.
