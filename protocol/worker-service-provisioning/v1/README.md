# Worker service-provisioning evidence v1

Consumer: aq-worker task `fc84cd07` (server half: AQ task `bd9a1c5e`). A worker
that was asked for workspace services (for example `postgres`) reports, per
requested service, whether it provided it. A service it could not provide is
`unavailable` with reason code `required_service_unavailable` (or another
open string code), so supervisors can see why an attempt ran without its
database tests.

## Wire

The evidence is an optional top-level member `service_provisioning` of the JSON
document the worker posts to:

| Route | Document | Member position |
| --- | --- | --- |
| POST `/v1/worker/profiled/started` | `aq_admission::started::Request` | top level |
| POST `/v1/worker/profiled/launch-closure` | `aq_admission::granted_closure::Request` | top level |
| POST `/v1/worker/profiled-v2/started` | phase-terminal `StartedRequest` envelope | top level, a sibling of `original` |
| POST `/v1/worker/profiled-v2/launch-closure` | phase-terminal `ClosureRequest` envelope | top level, a sibling of `original` |

```json
{"service_provisioning":{"workspace_required":true,"backend":"native","services":[
  {"service":"postgres","status":"unavailable","reason":"required_service_unavailable",
   "detail":"the sandbox runtime has no PostgreSQL service"},
  {"service":"redis","status":"provided","version":"7.2.4"}]}}
```

- Schema: `crates/aq-admission/artifacts/service-provisioning.schema.json`
  (`aq_admission::service_provisioning::schema()`). Valid and invalid vectors:
  `crates/aq-admission/artifacts/service-provisioning.fixture.json`.
- Required envelope fields: `workspace_required` (boolean), `backend`
  (`docker_local`, `native`, `host`, or `synthetic`), and `services`.
- 0 to 16 services, names unique, `^[a-z0-9][a-z0-9._-]*$`, at most 64 bytes.
  `status` is `provided` or `unavailable`. `reason` is an optional open string
  (at most 64 bytes), including `postgres_capability_missing` and `service_start_failed`.
  `detail` (at most 512 bytes) and `version` (at most 64 bytes) are optional,
  without control characters. The encoded member is at most 16384 bytes.
  `null` is the same as an absent member.
- Unknown keys in the envelope and service entries are ignored. Open reason
  codes are preserved. An unknown status, a missing envelope field or a bad name is a 400
  whose message starts with `invalid service_provisioning` and names the
  problem.

## Compatibility

The Started and closure DTOs, their JSON schemas and the phase-terminal
contract digest derived from those schemas are frozen (see the compatibility
inventories in `crates/aq-admission/artifacts/`). The server therefore removes
the member before the frozen decoder runs: a request without it is decoded
from its original bytes, exactly as before, and the request digest, the
receipt and their replay rules never cover the evidence. A member placed
inside `original` is still an unknown field of the frozen DTO and is refused.

## Recording and visibility

After the owner accepts (or replays) the request, the server keeps the first
evidence of each kind for the attempt in `attempt_service_provisioning`
(migration 0267); a replay does not change it. It is shown as
`service_provisioning` on the attempt in task.work (`execution`) and in the
task history's `attempts` (see `protocol/human-graph/v1/README.md`). It is a
worker claim: it proves no service ran and grants nothing.
