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

## Prepaid credit preference

The owner can keep one provider account preferred past its included usage
limit while an expiring prepaid credit budget lasts. The preference is
account-scoped and has an end date. It is saved through the swarm limits
Settings endpoint with the usual operation id and revision fence:
`credit_preference: {provider, account_reference, ends_at_ms}` sets or replaces
the preference for that account, and `ends_at_ms: null` removes it. Settings
store at most 32 preferences, in `credit_preferences`.

The host producer (`scripts/refresh-provider-usage.py`) reads the credit status
from the `credits` block of the same Codex `account/rateLimits/read` response
that supplies the included windows: `has_credits`, `unlimited` and the decimal
`balance`, with their own observation time. With `--codex-account-email` the
producer first checks `account/read` and refuses the reading unless the
installed login is that ChatGPT account, the account the workers use. Missing or
malformed data is `unknown`, never a zero balance. The producer and server only
read credits. They never buy credits, enable automatic reloads or redeem resets.

Selection evaluates the preference per account (`credit_preference` in the score
trace):

| State | Meaning | Effect |
| --- | --- | --- |
| `active` | before the end, with a fresh (`stale_after_ms`) balance that is positive or unlimited | the hard ceiling does not apply to the account, and it ranks ahead of the other eligible accounts |
| `policy_expired` | the end has passed | normal balancing |
| `balance_missing` | no known credit status, or credits reported without a balance | normal balancing |
| `balance_stale` | the observation is older than `stale_after_ms`, or future-dated | normal balancing |
| `balance_exhausted` | zero or negative balance, or no credits | normal balancing |

The preference only reorders candidates that are otherwise eligible. Required
harnesses and providers, the intelligence level, provider and cell concurrency
limits, and provider cooldowns still apply. A quota refusal from the provider
makes the candidate unavailable until its cooldown ends, so the work moves to
another provider and returns once the account is reported available again. An
active preference also bounds the decision's lifetime by the balance's freshness
and the preference's end. The included-window usage in the trace stays as
reported.

`GET /api/v1/provider-usage` reports `prepaid_credits` (state, flags, balance and
observation) for each Codex account, apart from `reset_credits` (banked resets).
For an account with a preference it also reports
`credit_preference: {ends_at, selection_reason}`, evaluated the way selection
evaluates it.

### Antigravity usage on the dashboard

The host collector supports [Antigravity CLI 1.5.22 or later](https://antigravity.google/docs/cli/commands/usage/).
Sign in with the subscription used by the configured Google provider. Gemini API
keys do not support this quota command. Add these options to the existing
`scripts/refresh-provider-usage.py` invocation.

```
--antigravity /absolute/path/to/agy --antigravity-account owner-antigravity
```

Use the same account reference in the server configuration. The snapshot is
the existing sanitized usage file, mounted read-only on the server.

```toml
[[provider_quota]]
provider_id = "google"
account_ref = "owner-antigravity"
snapshot_file = "/var/lib/aq/provider-usage/usage.json"
```

The CLI response does not identify the account. Verify the mapping before
enabling collection. On hosts that switch logins, add
`--antigravity-guard /absolute/path/to/check-account`. This local executable
takes no arguments and should exit zero only while the account matches.
The collector checks before and after reading the CLI. A failed check removes
the Google reading on that refresh.

The dashboard shows five-hour and weekly percentages remaining for the
Gemini and Claude/GPT pools. An unused pool can have no scheduled reset.
Run the refresh every minute. A reading expires after two minutes or at the
reported reset, whichever comes first. Unsupported or missing percentages
stay unknown. A fresh operator observation takes precedence for its window.
These display readings leave scheduling and the intelligence registry unchanged.
