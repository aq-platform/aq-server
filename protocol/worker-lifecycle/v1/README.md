# Worker suspension server contract v1

Consumer: aq-worker task `3f537b16-95e8-5fd3-93b9-fc70fff3a266` (audited worker
`48441b55`). This directory pins the **server** adapter to lifecycle protocol
`aq-lifecycle-protocol =0.1.0`, native admission `aq-admission =0.3.5`, and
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
that node. Native continuation lookup, attachment and profiled permit issuance
also recheck the current execution boot and live grant. Retention and
reconciliation admit late predecessor requests without granting execution
authority. Worker calls require the ordinary `X-AQ-Request: 1` header.

| Method/path | RunnerOperation / owner grant | Request | Successful response |
| --- | --- | --- | --- |
| GET `/v1/execution/artifacts/retained/{receipt_id}` | FetchExecutionMaterial | `fetch_query` query fields | 200 octet-stream bytes |
| GET `/v1/worker/lifecycle/directives?attempt_id=…` | Observe | attempt UUID | `{suspend: Packet or null, disk_release: ArtifactRef or null, continuation: Packet or null}` |
| POST `/v1/worker/lifecycle/packets` | Observe | `packet` | `receipt` |
| POST `/v1/worker/lifecycle/effects` | Observe | `effects_request` | `effects_response` |
| POST `/v1/worker/lifecycle/continuation/lookup` | FetchExecutionMaterial | `continuation_lookup` | `continuation_identity` |
| POST `/v1/worker/lifecycle/continuation` | FetchExecutionMaterial | `continuation_request` | sealed Continuation `packet` |
| POST `/v1/worker/lifecycle/continuation/acknowledgment` | Observe | `acknowledgment_query` | `continuation_acknowledgment` |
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
ProfiledExecutionSpec (`vendor/aq-admission-0.3.5/src/transport.rs` and
`execution_spec.rs`). The worker never fabricates a successor: it obtains the
one AQ hands the task claim to (below) through that authority. POST
`/continuation` then binds it to the retained suspension. The route creates no
attempt, grant, replacement or task hold. The attachment `admission_id` is the
existing native execution grant UUID.

Send the exact `successor` Binding and the canonical digest of its retained
`NativeOffer.offered.offer` as `fresh_offer_digest`. The route reloads and
verifies the original native publication and live admitted successor under
authority locks. Missing/ungranted, cancelled, stopped, expired, different boot,
binding or offer bytes cannot attach, and neither can any attempt other than the
suspension's handoff successor (409). The wait must have a ready outcome,
parking must be RetainedSuspended, and the exact central receipts must still
exist and be active. Remaining budgets come from the original task's existing
wake ledger and configured policy, never request fields. The attachment carries
the predecessor, successor, exact outcome, retained references, pending
operation UUIDs and remaining budgets. Same continuation/successor/offer replays
the stored packet without refreshing budgets; another tuple is 409.

### Discover an admitted successor before attachment

After receiving the native grant, POST the exact `successor` Binding and
`fresh_offer_digest` to `/v1/worker/lifecycle/continuation/lookup`. The lookup
uses the same runner credentials and live admission checks as attachment. It
returns HTTP 200 with `{"continuation_id":"<uuid>"}` for the attempt that
received the handoff, or `{"continuation_id":null}` for an ordinary admitted
launch. An unknown or unowned attempt is refused (403). A known attempt with a
mismatched Binding or offer digest, or without live admission, is refused (409).

Use the returned UUID with the same Binding and digest in POST
`/v1/worker/lifecycle/continuation`. The lookup is safe to repeat because it
only reads the handoff record. Attachment still verifies retention and the
ready wait outcome. `GET /v1/worker/lifecycle/directives` returns the successor
packet once attachment exists.

### Compute release, drain, claim release and successor creation

This is a server-owned contract (migration 0230,
`crates/aq-server/src/hibernation/handoff.rs`). Its steps are:

1. **Compute release.** A RetainedSuspended parking report recorded on
   `/packets` (after the acknowledged checkpoint), **and** the predecessor's
   own stopped-writer proof recorded by the Stopped owner
   (`/v1/worker/profiled/stopped`: the Started guardian and pane, kernel
   `waitpid` ECHILD, and the hot authority's exact `aq.native-stopped` receipt).
   Together they release the predecessor's compute: the SQL proof
   `hibernation_parked_stopped` makes `native_attempt_holds_compute` false, and
   the slot guard (`native_compute_reuse_proven`) and the publication gate
   (`compute::free_locked`) then let the slot be assigned again. The stored
   release (`execution_attempt_compute`) follows whichever of the two lands
   last. Neither fact alone releases anything. The parking report's
   `stop`/`compute_released` fields are worker claims, and a stop without
   retained parking keeps the claim holder's compute, as before.
2. **Installer drain eligibility.** The same release removes the predecessor
   from the machine's used count (`management::capacity().machine_used`), so
   installers that wait for a drained machine (server subscription logins) may
   proceed. A stopped predecessor is never a running attempt for
   `worker.stop` handoff requests.
3. **Claim and question stay.** The predecessor keeps `holds_task` and its open
   wait. A question answered while it is parked is delivered to the wait
   (`delivery.kind = "wait"`), not as task mail, although its stop revoked the
   agent credential. B4 replacement is held (`hibernation_suspended`) while the
   suspension is directed (until its deadline), held, or retained without a
   ready wait outcome. The native poll offers nothing for the task, and
   `replacement::release` refuses under its locks. The poll's remembered hold
   includes the suspension and resume-intent rows, so a ready outcome is
   assessed on the very next poll.
4. **Predecessor claim release.** Once the wait has a ready resume intent and
   the predecessor is retained and stopped, the ordinary B4 owner releases the
   predecessor's claim with its durable `profiled_replacement_releases` record.
   It needs the predecessor's stop, retained source and quiescent effects
   receipts, and the lineage budget.
5. **Successor creation.** The next native poll on any eligible node publishes
   the successor (`inputs.replacement` names the predecessor). In the same
   publication transaction AQ records it as `handoff_attempt_id`. That column
   is set once and is immutable, and only that attempt can receive the
   continuation (a database guard also refuses a `successor_attempt_id` that
   differs from it). The successor is accepted and granted through the existing
   routes. A replayed poll redelivers the same offer, and a replayed
   `/continuation` returns the same packet with the same continuation identity.

`hibernation::parking_release(continuation_id)` reads this state:
`compute_released`, `slot_free`, `drain_eligible`, `task_claim_held`,
`outcome_ready` and `handoff_attempt_id`.

After installing the attachment the agent acknowledges through the existing
`/v1/agent/waits/ack` route (`protocol/agent-waits/v1`). For a suspended wait,
that acknowledgment must match the issued attachment's admission UUID, binding,
continuation, outcome and attachment digest. Only then may the worker send the
exact BootstrapAck on `/packets`. The existing AQ acknowledgment receipt is
required; neither acknowledgment settles the original task or result. Any
settlement of the predecessor's result stays a `suspended` hold.

### Read the agent acknowledgment receipt

The agent talks to AQ directly, so the worker obtains AQ's receipt from
POST `/v1/worker/lifecycle/continuation/acknowledgment`. The request is the
exact `continuation` ContinuationRef and the `successor` Binding from the
attachment (`acknowledgment_query`). The response (`continuation_acknowledgment`)
is `{"acknowledgment_receipt": ArtifactRef}`, the `acknowledgment_receipt` of
the `continuation_acknowledged` response AQ recorded on `/v1/agent/waits/ack`
for that attachment's admission UUID and continuation, or an explicit
`{"acknowledgment_receipt": null}` while the agent has not acknowledged (also
for the handoff successor before attachment). Put the returned receipt
unchanged in the BootstrapAck's `acknowledgment_receipt`; poll again while it
is null. The read changes nothing and is safe to repeat, including after the
BootstrapAck has been recorded.

Only the node holding the successor attempt may read, with the node credential
or a delegated permit for that attempt and session (RunnerOperation Observe).
The Binding must equal the current authority binding, and the continuation
must be attached to exactly that Binding (or, before attachment, handed off to
that attempt). A foreign node, a stale or different Binding (including the
predecessor's) is 403; an unknown continuation is 404; a ContinuationRef whose
generation or wait differs from the suspension is 409. A refusal never carries
a receipt.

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
packet, directive, continuation lookup, attachment, acknowledgment receipt and
retained fetch responses use `Cache-Control: no-store`.

Focused runtime fixtures:

* `crates/aq-server/tests/it_profiled/lifecycle_artifacts.rs`: receipt fetch,
  authenticated cross-node successor fetch, permits, exact checkpoint fences,
  unknown operations and changed-set/digest refusals.
* `crates/aq-server/tests/it_profiled/profiled_results/questions.rs`:
  `registered_suspend_then_answer_preserves_pending_approval_and_result` uses
  registered owner commands on a disposable waiting question; it checks the
  unanswered state before answering, command replay, unchanged pending review
  and original result, and no replacement attempt.
* `crates/aq-server/tests/it_native/native_offers/hibernation.rs`: the
  native published/accepted/granted predecessor parks with real retention
  receipts and its actual stop. Registered `wait.suspend` and `question.answer`
  run, and the native poll/accept/prepare routes hand the claim to exactly one
  successor that looks up the continuation UUID before attaching. The fixture
  also covers lookup on an ordinary admitted launch and refusals for ungranted,
  unknown and mismatched bindings. Separate cases cover retained parking
  without a stop and a stop without retained parking. Its
  `hibernation/acknowledgment.rs` reads the acknowledgment receipt as null
  before attachment and before the agent's `/v1/agent/waits/ack`, then reads
  the recorded receipt and sends the exact BootstrapAck on `/packets`; a
  foreign node, stale continuation and binding generations, an unknown
  continuation and the predecessor's binding are refused.
* `crates/aq-server/tests/it_profiled/profiled_results/waits.rs`: sealed
  checkpoint/parking/continuation/BootstrapAck replay and stale-generation
  rejection. These older fixtures use synthetic retention and successor
  admission and do not establish a live Docker suspension.

No original Review Marketplace decision is part of this workflow. Running a
live worker suspension, producing the production harness checkpoint and input
fence, and launching the continuation are aq-worker responsibilities. The
server issues the suspension intent, records the checkpoint and validates the
fence when reconciling effects.

## Contract changelog

- **Native successor discovery (option a).** Added a read-only lookup by
  admitted successor binding and offer digest. It uses the durable handoff
  recorded at offer publication, so the worker can obtain the UUID before
  attachment while existing offer, directives and attachment payloads keep
  their v1 formats. The existing attachment route remains the owner of
  attachment creation. This change unblocks aq-worker task
  `3f537b16-95e8-5fd3-93b9-fc70fff3a266`.
- **Agent acknowledgment receipt read (2026-12-28).** Added POST
  `/v1/worker/lifecycle/continuation/acknowledgment` with the new
  `acknowledgment_query` and `continuation_acknowledgment` messages, so the
  bound successor worker can obtain AQ's `/v1/agent/waits/ack` receipt and
  send the exact BootstrapAck. A separate read route keyed by the continuation
  was chosen over a `bootstrap_ack` field on `directives`: every v1 message
  denies unknown fields, so a new directives field would break consumers that
  decode the published `directives` schema strictly, while a new route leaves
  all existing payloads unchanged. Keying it by the exact ContinuationRef and
  successor Binding also lets the route refuse stale generations and other
  bindings explicitly, as attachment does. Additive and backward compatible;
  the aq-worker consumer is a separate task.
