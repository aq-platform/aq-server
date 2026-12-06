# Worker suspension server contract v1

Consumer: aq-worker task `3f537b16-95e8-5fd3-93b9-fc70fff3a266` (audited worker
`48441b55`). This directory pins the **server** adapter to lifecycle protocol
`aq-lifecycle-protocol =0.1.0`, native admission `aq-admission =0.3.3`, and
execution permits `aq-session-host =0.1.7`. It does not change those published
packages. Source DTOs are in `crates/aq-lifecycle-api/src/server.rs`;
`schemas.json` contains independent JSON Schema documents keyed by message
name, and `fixtures.json` contains deterministic positive conformance vectors.
Both are mirrored in that crate's `artifacts/server-*.json` for consumers that
copy the contract crate. Regenerate/check using:

```
cargo run -p aq-lifecycle-api --example export --locked
cargo run -p aq-lifecycle-api --example export --locked -- --check
cargo test -p aq-lifecycle-api --locked
```

Runtime validation also applies the cross-field constraints below. The agent
must close local input admission before authoring its checkpoint, and keep it
closed through parking. A server receipt cannot establish that a worker closed
its local dispatch gate or stopped its writers.

## Authentication and routes

Worker routes use `Authorization: Bearer <node credential or delegated permit>`
over the authenticated worker listener. Credentials are never request-body
fields. A delegated permit is restricted to its current node/boot, attempt and
session; node authentication still requires the requested attempt to belong to
that node. Native attachment and profiled permit issuance also recheck the
current execution boot and live grant. Retention and reconciliation admit late
predecessor requests without granting execution authority. These are worker runner operations, not agent
graph grants. Worker calls require the ordinary `X-AQ-Request: 1` header.

| Method/path | RunnerOperation / owner grant | Request | Successful response |
| --- | --- | --- | --- |
| GET `/v1/execution/artifacts/retained/{receipt_id}` | FetchExecutionMaterial | `fetch_query` query fields | 200 octet-stream bytes |
| GET `/v1/worker/lifecycle/directives?attempt_id=…` | Observe | attempt UUID | `{suspend: Packet or null, disk_release: ArtifactRef or null, continuation: Packet or null}` |
| POST `/v1/worker/lifecycle/packets` | Observe | `packet` | `receipt` |
| POST `/v1/worker/lifecycle/effects` | Observe | `effects_request` | `effects_response` |
| POST `/v1/worker/lifecycle/continuation` | FetchExecutionMaterial | `continuation_request` | sealed Continuation `packet` |
| POST `/v1/execution/permits` | FetchExecutionMaterial | `permit_request` | `permit_issued` |
| POST `/api/v1/commands/wait.suspend` | owner / attempt.control | `{params:{wait_id}}` | sealed Suspend `packet` |
| POST `/api/v1/commands/question.answer` | owner / question.answer | `{operation_id,params:{operation_id,decision_id,expected_revision,answer}}` | dashboard action outcome |

The owner command operations already exist in the registered catalog. Tests
use the disposable fixture owner; this contract grants no principal additional
commands. An attempt's agent credential cannot issue owner decisions. The
answer command's `expected_revision` is a decimal string, and answers the
existing question UUID. The complete owner action schema and question routes
remain authoritative at `protocol/agent-questions/v1` and
`crates/aq-server/src/agent_access/questions/action.rs`.

## Receipt-addressed retention, including another worker node

The receipt is the UUID in the central `RetentionReceipt` returned by artifact
commit. Upload begin/chunk/commit are already implemented at
`crates/aq-server/src/lifecycle_artifacts.rs` with DTOs in
`crates/aq-lifecycle-api/src/artifact_upload.rs`. A receipt lookup never takes a
filesystem path or a remote URL. The fetch query carries the **reading**
attempt UUID, offset (default 0), and limit (default 262144; clamped to
1..262144). It returns 200 even for a partial range; offset at EOF returns empty
bytes, and offset beyond EOF is 400. Response headers are
`Content-Type: application/octet-stream`, `Cache-Control: no-store`,
`X-AQ-Artifact-Bytes` (total bytes) and `X-AQ-Artifact-Offset` (requested offset).
The consumer checks the completed byte count and digest against the receipt.

Any authenticated successor on the same project/task/lineage may fetch on
another node. The uploading node credential cannot impersonate that successor.
The retained row must still be committed, unreleased and unexpired. Missing,
released and expired receipts are 404; another lineage or unowned attempt is
403. The AQ server must retain its configured artifact staging storage across
server restarts; this route is cross-worker retrieval, not replication between
independent AQ server storage roots. GET has no operation ID and is safe to
repeat while retention is active. Upload operations use node-scoped operation
UUIDs and exact-payload digests; changed-payload replay is 409.

## Checkpoint request and receipt mediation

`wait.suspend` issues (or replays) the existing wait's sealed Suspend packet.
The worker obtains the identical packet through directives. Its
SuspensionIntent is the checkpoint request: exact predecessor Binding and
ContinuationRef, issued/deadline milliseconds, max summary bytes and retention
policy. The agent/worker adapter supplies a sealed Checkpoint packet on
`/packets`; it carries either Supplied SummaryClaim and its canonical digest,
or explicit Missing reason. No additional checkpoint authority is needed.

`fixtures.json` includes `suspend`, `checkpoint` and `checkpoint_receipt`.
`Receipt::validate_against(packet)` binds message UUID, body digest and receipt
class. At most one checkpoint is recorded for that suspension. Same message
UUID and digest replays the receipt; changed bytes or a second checkpoint
conflicts. An acknowledged checkpoint is immutable. Recording it does not
answer the question, approve a decision, release capacity, record a result or
verify physical stop. A Missing checkpoint cannot establish an effects fence.

## Exact InputFence and pending effects

The request is `{fence:{binding,continuation,checkpoint_digest},operation_ids}`.
Here `checkpoint_digest` is the canonical digest of the **whole Checkpoint**,
not its Packet, claim or summary. All three fence fields must match the
acknowledged checkpoint, and the binding must also match authenticated current
attempt authority. Operation UUIDs must be unique, non-nil, at most 32, and
exactly equal the checkpoint's pending operation set (order does not matter).
An empty frozen set is valid. Dropping an unknown operation, changing the
checkpoint digest, or using another attempt/continuation is refused.

The response echoes the entire fence. `observation` is `Pending` with the
sorted unresolved UUIDs, or `Reconciled` with an ArtifactRef. The receipt digest
is the canonical digest of EffectsRequest with operation_ids sorted. This
prevents a receipt for another checkpoint or attempt proving this input set.
Reconciliation is read-only and may progress Pending -> Reconciled across
retries; it does not replay or dispatch an effect. It observes committed,
attempt-scoped terminal graph operations (confirmed/conflict/rejected),
execution permit/artifact responses and source-transfer responses. An unknown
operation, an operation in another attempt, or one in another effect owner's
ledger stays Pending: presence in a node's unrelated ledger is insufficient.
This is AQ response reconciliation, not proof of external-effect quiescence or
physical stop. Workers must retain unknown effects and use Held until their
actual owner can reconcile them; a narrowed list cannot authorize parking.

## Native continuation and successor permits

Native admission remains the existing poll/accept/prepare/initial-grant flow,
with its exact server-derived lifecycle Binding in OfferedLaunch and
ProfiledExecutionSpec (`vendor/aq-admission-0.3.3/src/transport.rs` and
`execution_spec.rs`). The worker first obtains a fresh native successor through
that authority. POST `/continuation` then binds it to the retained suspension.
It does not create an attempt, grant, replacement, or task hold. The attachment
`admission_id` is the existing native execution grant UUID.

Send the exact `successor` Binding and the canonical digest of its retained
`NativeOffer.offered.offer` as `fresh_offer_digest`. The route reloads and
verifies the original native publication and live admitted successor under
authority locks. Missing/ungranted, cancelled, stopped, expired, different boot,
binding or offer bytes cannot attach. The wait must have a ready outcome,
parking must be RetainedSuspended, and the exact central receipts must still
exist and be active. Remaining budgets come from the original task's existing
wake ledger and configured policy, never request fields. The attachment carries
the predecessor, successor, exact outcome, retained references, pending
operation UUIDs and remaining budgets. Same continuation/successor/offer replays
the stored packet without refreshing budgets; another tuple is 409.

No change here authorizes automatic predecessor claim release or creates a
successor. If the native owner has not admitted one, the worker must stay held;
it must not fabricate admission from the wake scheduler's proposed UUIDs.
After installing the attachment the agent acknowledges through the existing
`/v1/agent/waits/ack` route (`protocol/agent-waits/v1`). For a suspended wait,
that acknowledgment must match the issued attachment's admission UUID, binding,
continuation, outcome and attachment digest. Only then may the worker send the
exact BootstrapAck on `/packets`. The existing AQ acknowledgment receipt is
required; neither acknowledgment settles the original task or result.

`/v1/execution/permits` is the deployed equivalent backing
`SuccessorCredentials::issue`. The request uses the successor's native attempt,
exact manifest digest, machine boot UUID and local boot-clock milliseconds.
Span must be 1..120000 ms with no overflow. A profiled attempt needs an issued
grant; stopped/cancelled/released attempts refuse. Permit sequences increase
per attempt and pin the manifest digest. Same node/operation/payload replays
the original permit; changed payload is 409. The consumer must also enforce
its native grant/deadline and call ExecutionPermit::validate_at locally; a
permit alone creates no native authority.

## Errors and conformance evidence

Worker errors use AQ `{error,message}` bodies: 400 malformed/unsupported input,
401 missing/invalid credential, 403 scope/binding/boot denial, 404 missing
suspension/receipt, 409 changed payload, stale fence or incompatible lifecycle
state, 413 oversized body, 503 unavailable retention/capacity/database. Axum
query/JSON extraction may use its ordinary 4xx rejection body. Retry uncertain
mutations with identical identifiers and bytes; never interpret an error or
transport timeout as a successful receipt. Packets are bounded by the existing
65536-byte lifecycle limit, effects/permits by 16384 bytes. Successful lifecycle
packet/directive/continuation and retained fetch responses are no-store.

Focused runtime fixtures:

* `crates/aq-server/tests/it_profiled/lifecycle_artifacts.rs`: receipt fetch,
  authenticated cross-node successor fetch, permits, exact checkpoint fences,
  unknown operations and changed-set/digest refusals.
* `crates/aq-server/tests/it_profiled/profiled_results/questions.rs`:
  `registered_suspend_then_answer_preserves_pending_approval_and_result` uses
  registered owner commands on a disposable waiting question; it checks the
  unanswered state before answering, command replay, unchanged pending review
  and original result, and no replacement attempt.
* `crates/aq-server/tests/it_profiled/profiled_results/waits.rs`: sealed
  checkpoint/parking/continuation/BootstrapAck replay and stale-generation
  rejection. These older fixtures use synthetic retention and successor
  admission and do not establish a live Docker suspension.

No original Review Marketplace decision is part of this workflow. Running a
live worker suspension, local input gating, dispatch/parking/recovery and
continuation launch remain the aq-worker task's responsibility.
