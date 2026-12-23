# Machine CLI bundles (dashboard task 964fcef5)

Contract addition for aq-dashboard task `964fcef5-c992-4cbd-b93e-84f558716ee5`:
`GET /api/v1/swarm` now includes `machines[].cli_fetch_progress`. Each entry
contains `cli`, `version`, `bundle_digest` (nullable), `state`
(`pending`, `installed`, `failed`), `phase`, `started_at` (nullable RFC3339),
`updated_at` (RFC3339), `last_error` (nullable), and `fresh`.
The dashboard-read schema defines these fields. An empty array means no evidence,
not a completed fetch. Reports from revoked nodes are excluded.

Phases are deliberately coarse: `requested` means a server request is waiting
for a report, `awaiting_report` means the worker has not reported an outcome,
`installed` means the worker reported installation, and `waiting` carries its
fetch/install failure or catalog mismatch in `last_error`. The worker protocol
has no byte/percent counters or in-flight transfer phase; these are not invented.
`started_at` is the server request's acceptance time, not a download start;
it is null for reports without an owner request. `updated_at` is the latest
report reception time, or request acceptance time before a matching report.
`fresh=false` means the report is outside the configured inventory freshness
interval (or the request has no report). Stale phases remain visible for diagnosis
and must not be displayed as a currently active transfer. A newer request cannot
be satisfied by an older report or an installed report with another digest.

## Request one machine's update

`POST /api/v1/machines/{machine}/cli-update`, owner-only on the admin listener,
requires the existing dashboard CSRF header `x-aq-request: 1` and JSON:

```json
{"operation_id":"bba3827d-9832-43c1-8d7d-17b6c250d006","cli":"codex"}
```

`machine` is a live service machine's `SwarmMachine.id` (a server-held machine
key); legacy `node:<uuid>` identifiers are not supported. `cli` must be in the
server's compiled harness catalog. The target is that catalog's current version
and digest, never an arbitrary download URL. A 200 response is a durable audit
receipt containing `operation_id`, `machine`, `cli`, `version`, `bundle_digest`,
`requested_by`, and `requested_at_ms`. It confirms acceptance, not installation.
Retry the exact operation id/body/machine as the same owner to recover the same
receipt, including after a restart or catalog change. Reuse with another payload,
machine or actor returns 409. Unknown CLI/invalid key returns 422; a new request for an
unknown or revoked machine returns 404; authorization/CSRF refusals use the existing errors.

The receipt is committed with the machine's desired bundle request. The next
schema-3 `/v1/worker/control` reply for that machine includes the pin using the
existing `harnesses` contract and node-limit settings. A verified matching
installed report completes the request. A new operation id retries a failure.
The latest request for a CLI supersedes earlier pins; completed old pins cannot
resurface. Requests leave fleet settings and other machines unchanged. After
acknowledgement, ordinary provider-derived desired bundles resume. An already
installed current bundle is a successful no-op; this endpoint does not force a
reinstall. Old workers must upgrade to schema 3 to consume bundle requests;
catalog mismatch remains a reported failure rather than a claimed installation.

Schemas: `request.schema.json`, `receipt.schema.json`, and
`../../dashboard-read/v1/schema.json`. Regenerate/check with
`cargo run -p aq-server --example machine_cli_contract [-- --check]` and
`cargo run -p aq-server --example dashboard_contract [-- --check]`.
