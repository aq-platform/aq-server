# Graph Context limit

`settings.profiles.limits.show` includes `limits.graph.context_relationship_limit`.
Its default is 200, the Context maximum in the pinned Graph API specification.
`settings.profiles.limits.set` replaces the limits object at its current revision;
keep the other fields from show and change `graph.context_relationship_limit`.
Values outside 1 through 200 are rejected. Older stored limits use the default.
Human work/graph reads and production scheduling Context reads use this value on
each request, so changes require no restart. Explicit bounded adapter reads may
request a smaller limit, up to the same API maximum.

A truncated Context leaves unheld readiness unknown with a `context_truncated`
reason. Known holds and unsatisfied prerequisites retain their readiness
precedence and also show the truncation reason. Scheduler polls skip truncated
tasks with a `context_truncated` decision and retain the last refusal for the
project digest, independently of capacity sampling. A later successful
composition clears that refusal. Refusals use the existing bounded retention;
they describe the last observation, rather than a fresh Graph read by the digest.
No blocker paging is performed.
