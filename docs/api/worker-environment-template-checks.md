# Admitted-template check states on the environments ready route

A node reports which admitted environment templates it has pulled with
`POST /v1/worker/environments/ready`. Next to `ready` it may send `checks`:
its latest check state for each admitted template digest. The server keeps
the latest state per node and digest and shows a persisting uncertain or
failed state in `worker.list` (`GET /api/workers`), so operators see on which
node, and why, an admitted template cannot be confirmed.

## Request

```json
{
  "ready": ["sha256:<64 hex>"],
  "checks": [
    {
      "digest": "sha256:<64 hex>",
      "state": "uncertain",
      "error_category": "backend_failure",
      "first_seen_ms": 1766700000000,
      "last_seen_ms": 1766700480000,
      "repeat_count": 61
    }
  ]
}
```

- `ready` is unchanged. A body with only `ready` (current workers) is
  accepted and answered exactly as before: `{"ready": [<kept digests>]}`.
- `checks` is optional. Each entry has exactly these fields; any other field
  in the body or in an entry is refused with 400 `bad_request`, as before.
  - `digest`: `sha256:` and 64 lowercase hex digits; each digest at most once.
  - `state`: `pulled`, `absent`, `uncertain` or `failed`.
  - `error_category`: `backend_failure`, `not_found`, `transport` or `other`
    for `uncertain` and `failed`; `null` (or omitted) for `pulled` and
    `absent`.
  - `first_seen_ms`, `last_seen_ms`: epoch milliseconds when the node first
    and last saw this state for the digest; `0 < first_seen_ms <= last_seen_ms`.
  - `repeat_count`: consecutive node checks that gave this state, at least 1.
- At most 256 entries. An unknown state or category, or an entry breaking the
  rules above, refuses the whole report (400) and stores nothing.

## Storage

The table `environment_template_checks` holds one row per node and digest.
Each report replaces the node's rows: a digest it no longer lists is deleted,
and a report without `checks` clears the node's rows. As with `ready`, only
digests of admitted environment versions are kept. The column `reports`
counts the consecutive reports that carried the same state; a changed state
starts again at 1. `reported_at` is the server time of the latest report.

## Where it shows

`worker.list` (`GET /api/workers`) adds `template_checks` to a node's row
when it has an `uncertain` or `failed` check carried by at least two
consecutive reports (the field is omitted otherwise):

```json
"template_checks": [
  {
    "digest": "sha256:<64 hex>",
    "state": "uncertain",
    "error_category": "backend_failure",
    "since_ms": 1766700000000,
    "last_seen_ms": 1766700480000,
    "repeat_count": 61,
    "reports": 2,
    "reported_at": "2026-12-26T03:40:00Z"
  }
]
```

`since_ms` is the node's `first_seen_ms`. The entry disappears once the node
reports another state for the digest, stops reporting the digest, or sends a
report without `checks`.

## Worker side

The aq-worker change that sends `checks` is a separate follow-up to aq-worker
task f4d25245-3445-4f88-b303-49995a220728 ("aq-worker: send admitted-template
check states as `checks` on the environments ready route"). The worker should
send its full current check list with every ready report. Until then, workers
send only `ready` and nothing changes for them.
