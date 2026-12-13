# Graph Context limit

`settings.get global.store_limits.graph.context_relationship_limit` reads the limit and revision.
Its default is 200, the Context maximum in the pinned Graph API specification.
`settings.set` changes `global.store_limits.graph.context_relationship_limit` at its
current string `expected_revision`, with the new integer `value` and a fresh outer
`operation_id`.
Values outside 1 through 200 are rejected. Older stored limits use the default.
Human work/graph reads and production scheduling Context reads use this value on
each request, so changes require no restart. Explicit bounded adapter reads may
request a smaller limit, up to the same API maximum.

A truncated Context no longer decides readiness. Graph's
`GET /v1/workspaces/{ws}/nodes/{id}/readiness` aggregates every live `blocks`
edge regardless of Context bounds (`ready`, `total_blockers`,
`satisfied_blockers`, `unsatisfied_blocker_ids`,
`unsatisfied_blockers_truncated`), and aq-server reads it whenever a Context is
truncated. The work read lists the Context's blockers plus each unsatisfied
blocker the aggregate names, adds exact `blocker_counts`, and is `ready` when
Graph says so, `waiting` when a named blocker is unsatisfied. The scheduler
offers a task whose Context is truncated when the aggregate says `ready`; the
startup context then carries partial coverage (`edge_budget`). A task the
aggregate says is not ready is skipped with a `blocked` decision.

Only when the aggregate call itself fails does a truncated Context leave unheld
readiness unknown with a `context_truncated` reason. Known holds and
unsatisfied prerequisites retain their readiness precedence and also show the
truncation reason. Scheduler polls then skip the task with a
`context_truncated` decision and retain the last refusal for the project
digest, independently of capacity sampling. A later successful composition
clears that refusal. Refusals use the existing bounded retention; they describe
the last observation, rather than a fresh Graph read by the digest.

`task.graph.show` (`graph`) reports the relationships a truncated Context left
out from Graph's `omitted_relationships`: `omitted.relationships` (exact count
per edge type), `omitted.edges` (including them) and `omitted.edges_total`.
Graph's `GET .../relationships` pages the edges themselves; the work and graph
reads do not need it.

The offer path accepts such a truncated Context end to end. Its read
provenance is valid when the `truncated` flag matches Graph's response, and the
launch's graph access policy accepts `partial` coverage whose only reason is
`edge_budget` (every record and edge it holds stays in the exact scope). The
first-offer prerequisite-merge ancestry (`aq-delivery` `OfferAncestry`) needs
every completed blocker, not only the aggregate. For a truncated Context the
scheduler therefore pages `GET .../relationships?edge_type=blocks&direction=incoming`
(200 per page, at most 10,000 blockers, every page must make progress) and
uses that list only when it matches the page `total` and Graph's aggregate
says `ready` with the same `total_blockers`. Otherwise the offer waits with
`GraphContextIncomplete`, as before.
