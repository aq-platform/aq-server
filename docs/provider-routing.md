# Provider usage and availability routing

Queued selection scores every eligible candidate instead of ordering providers by
legacy `prefer`, `providers`, or `harnesses` lists. Existing class, credential,
installation, environment, node slot, provider limit and cell limit checks still
apply. Reservations count as occupied capacity. Admission rechecks capacity when
claiming the offer.

The server collects the same provider-account observations as
`GET /api/v1/provider-usage`, using a shared quota cache. It uses the preferred
window, matching the selection's credential account. Remaining percent per hour
is `(100 - used_percent) / hours_until_reset`, with a one-minute minimum horizon.
An observation is usable only before its reset and staleness deadline. Unknown,
stale, expired or future-dated observations contribute availability alone.

Availability is the smaller free fraction of provider and intelligence-cell
capacity (unlimited capacity has fraction one). The score is the weighted mean
of availability and remaining budget per hour (normalized by the mean across
eligible accounts), divided by provider occupancy plus one. This balances equal
accounts across concurrent launches. With usage-only weighting, accounts with
three times the remaining hourly budget receive three times the concurrent
work, until a capacity limit binds. Candidates at the hard ceiling are ranked
after every eligible candidate below it. Full cells are excluded. Exact score
ties retain the deterministic profile and installed-harness order.

Settings defaults live in the existing swarm limits JSON: availability weight 1,
usage weight 1, hard ceiling 95 percent, staleness 300000 ms. The owner may save
`balancing` alongside provider or cell limits through the swarm limits Settings
endpoint, using its usual operation id and revision fence.

The `host_v13` routing catalog extends the frozen `host_v11` catalog with
`work.route` version `1.1.0`. Its optional `balancing` object overrides the
Settings policy for that route. Omitted policy uses Settings; omitted properties
within an explicit object use the defaults above. The object accepts
`availability_weight`, `usage_weight`, `hard_ceiling_percent`, `stale_after_ms`,
`required_harnesses`, and `required_providers`. Empty requirement lists permit
any otherwise eligible composition. A requirement filters candidates and never
bypasses capacity or credentials. Policy is retained in route history and compact
task metadata. Older catalogs and artifacts remain frozen; enabling `host_v13`
uses the normal new-namespace procedure.

An owner route (`task.route.set`) is different: its `harnesses` and `providers`
are limits, not preferences. Selection treats them as `required_harnesses` and
`required_providers` of the route's policy (where the route's own `balancing`
states none, with the default weights otherwise). The route is read from task
metadata at every placement, so a retry is limited the same way. A node without
a listed harness and provider serves no candidate for the task. A historical
compact route stored with `i: pinned` (the current writer always stores `any`)
keeps its lists as preferences, owner or router, so spare capacity on another
provider can still serve it.

Every candidate trace records provider/cell headroom, raw account and preferred
window usage, freshness, remaining budget per hour, ceiling status, weights and
score. These traces are retained in the resolved selection and its decision.
Usage freshness/reset deadlines also bound the offer's lifetime. The swarm read
adds `provider_split`, a map counting current slot holders by provider, including
starting reservations; unknown providers have their own entry.
