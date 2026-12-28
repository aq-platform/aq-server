use super::*;
use aq_lifecycle_api::{server::*, worker_lifecycle as lc};
pub fn fixtures() -> serde_json::Value {
    let binding = registration().binding;
    let continuation = lc::ContinuationRef {
        continuation_id: id(40),
        generation: 1,
        wait: lc::WaitRef {
            wait_id: id(41),
            generation: 1,
            predicate_digest: Digest::of(b"question predicate"),
        },
    };
    let suspend = lc::Packet::seal(
        id(42),
        lc::Message::Suspend(lc::SuspensionIntent {
            binding: binding.clone(),
            continuation: continuation.clone(),
            issued_at_ms: 100,
            deadline_ms: 300100,
            max_summary_bytes: 16384,
            retention_policy: artifact_ref("retention-policy"),
        }),
    )
    .unwrap();
    let summary = lc::SummaryClaim {
        text: lc::SummaryText::new("Waiting for the existing owner question").unwrap(),
        context_references: vec![],
        pending_operation_ids: vec![id(50)],
    };
    let checkpoint = lc::Checkpoint {
        binding: binding.clone(),
        continuation: continuation.clone(),
        claim: lc::CheckpointClaim::Supplied {
            summary_digest: canonical_digest(&summary).unwrap(),
            summary,
        },
    };
    let packet = lc::Packet::seal(id(43), lc::Message::Checkpoint(checkpoint.clone())).unwrap();
    let receipt = lc::Receipt {
        schema_version: lc::SCHEMA_VERSION,
        message_id: packet.body.message_id,
        body_digest: packet.body_digest.clone(),
        disposition: lc::ReceiptDisposition::CheckpointRecorded,
        through_sequence: None,
    };
    receipt.validate_against(&packet).unwrap();
    let fence = InputFence {
        binding: binding.clone(),
        continuation,
        checkpoint_digest: canonical_digest(&checkpoint).unwrap(),
    };
    let effects = EffectsRequest {
        fence: fence.clone(),
        operation_ids: vec![id(50)],
    };
    effects.validate_checkpoint(&checkpoint).unwrap();
    let reconciled = EffectsResponse {
        fence: fence.clone(),
        observation: lc::EffectsObservation::Reconciled {
            receipt: ArtifactRef {
                id: Text::new("aq-effects-ledger").unwrap(),
                version: Text::new("1").unwrap(),
                digest: canonical_digest(&effects).unwrap(),
            },
        },
    };
    let attachment: lc::ContinuationAttachment =
        serde_json::from_str(include_str!("../../artifacts/public-continuation.json")).unwrap();
    let continuation_request = ContinuationRequest {
        continuation_id: attachment.continuation.continuation_id,
        successor: attachment.successor.clone(),
        fresh_offer_digest: attachment.fresh_offer_digest.clone(),
    };
    let continuation_lookup = ContinuationLookup {
        successor: continuation_request.successor.clone(),
        fresh_offer_digest: continuation_request.fresh_offer_digest.clone(),
    };
    let continuation_identity = ContinuationIdentity {
        continuation_id: Some(continuation_request.continuation_id),
    };
    let acknowledgment_query = AcknowledgmentQuery {
        continuation: attachment.continuation.clone(),
        successor: attachment.successor.clone(),
    };
    let continuation_acknowledgment = ContinuationAcknowledgment {
        acknowledgment_receipt: Some(artifact_ref("aq-wait-ack")),
    };
    let continuation_packet =
        lc::Packet::seal(id(44), lc::Message::Continuation(Box::new(attachment))).unwrap();
    serde_json::json!({
        "suspend": suspend, "checkpoint": packet, "checkpoint_receipt": receipt,
        "effects_request": effects, "effects_pending": EffectsResponse { fence, observation: lc::EffectsObservation::Pending { operation_ids: vec![id(50)] } },
        "effects_reconciled": reconciled,
        "continuation_lookup": continuation_lookup,
        "continuation_identity": continuation_identity,
        "continuation_identity_without_handoff": ContinuationIdentity { continuation_id: None },
        "continuation_request": continuation_request, "continuation_packet": continuation_packet,
        "acknowledgment_query": acknowledgment_query,
        "continuation_acknowledgment": continuation_acknowledgment,
        "continuation_acknowledgment_pending": ContinuationAcknowledgment { acknowledgment_receipt: None },
        "fetch_query": FetchQuery { attempt_id: id(4), offset: 0, limit: fetch_limit() },
        "permit_request": PermitRequest { operation_id: id(60), attempt_id: id(4), manifest_digest: Digest::of(b"manifest"), machine_boot_id: id(6), now_boot_ms: 100, span_ms: 1000 },
        "permit_issued": PermitIssued { permit_id: id(61), permit: ExecutionPermit { session: binding.session, manifest_digest: Digest::of(b"manifest"), sequence: 1, issued_boot_ms: 100, expires_boot_ms: 1100 } }
    })
}
