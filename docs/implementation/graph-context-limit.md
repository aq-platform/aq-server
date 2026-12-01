# Graph Context limit

`settings.profiles.limits.show` includes `limits.graph.context_relationship_limit`.
Its default is 200, the Context maximum in the pinned Graph API specification.
`settings.profiles.limits.set` replaces the limits object at its current revision;
keep the other fields from show and change `graph.context_relationship_limit`.
Values outside 1 through 200 are rejected. Older stored limits use the default.
Human work/graph reads and production scheduling Context reads use this value on
each request, so changes require no restart. Explicit bounded adapter reads may
request a smaller limit, up to the same API maximum.

Blocker readiness comes from Graph's `/nodes/{id}/readiness` aggregate, which
counts every prerequisite independently of the Context limit. Unsatisfied
blocker IDs remain visible even when those nodes were omitted from Context.
A fresh ready aggregate permits scheduling with a truncated Context; delivery
ancestry pages `/nodes/{id}/relationships` to obtain all incoming `blocks` edges.
Task graph views report `total_edges` and per-type `omitted_relationships`
counts supplied by Graph, while their node lists remain bounded.

When the aggregate or a required hierarchy read fails, readiness retains the
explicit `context_truncated` fallback. Scheduler polls record that decision and
retain the last refusal for the project digest. A later successful composition
clears the refusal. Refusals use the existing bounded retention; they describe
the last observation, rather than a fresh Graph read by the digest.
