//! Installed server lifecycle wire values. See protocol/worker-lifecycle/v1.
use crate::{record, *};
use worker_lifecycle as lc;

record!(InputFence {
    binding: Binding,
    continuation: ContinuationRef,
    checkpoint_digest: Digest
});
impl Validate for InputFence {
    fn validate(&self) -> Result<(), ContractError> {
        self.binding.validate()?;
        self.continuation.validate()
    }
}
impl InputFence {
    /// Only an acknowledged, immutable checkpoint can close the input set.
    pub fn validate_checkpoint(&self, checkpoint: &Checkpoint) -> Result<(), ContractError> {
        checkpoint.validate()?;
        ensure(self.binding == checkpoint.binding, "input fence binding")?;
        ensure(
            self.continuation == checkpoint.continuation,
            "input fence continuation",
        )?;
        ensure(
            self.checkpoint_digest == canonical_digest(checkpoint)?,
            "input fence checkpoint",
        )
    }
}
record!(EffectsRequest {
    fence: InputFence,
    operation_ids: Vec<Uuid>
});
impl Validate for EffectsRequest {
    fn validate(&self) -> Result<(), ContractError> {
        self.fence.validate()?;
        unique_ids(&self.operation_ids, lc::MAX_REFS)
    }
}
impl EffectsRequest {
    pub fn validate_checkpoint(&self, checkpoint: &Checkpoint) -> Result<(), ContractError> {
        self.fence.validate_checkpoint(checkpoint)?;
        unique_ids(&self.operation_ids, lc::MAX_REFS)?;
        let lc::CheckpointClaim::Supplied { summary, .. } = &checkpoint.claim else {
            return Err(ContractError::Invalid("input set unavailable"));
        };
        let mut wanted = summary.pending_operation_ids.clone();
        let mut got = self.operation_ids.clone();
        wanted.sort();
        got.sort();
        ensure(wanted == got, "input fence operation set")
    }
}
record!(EffectsResponse {
    fence: InputFence,
    observation: lc::EffectsObservation
});
record!(ContinuationLookup {
    successor: Binding,
    fresh_offer_digest: Digest
});
/// An admitted launch has either the handoff UUID or an explicit null.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("required" = ["continuation_id"]))]
pub struct ContinuationIdentity {
    #[serde(deserialize_with = "Option::deserialize")]
    pub continuation_id: Option<Uuid>,
}
record!(ContinuationRequest {
    continuation_id: Uuid,
    successor: Binding,
    fresh_offer_digest: Digest
});
// The bound successor worker asks for AQ's agent acknowledgment receipt of
// the continuation attachment it was issued (worker-lifecycle/v1).
record!(AcknowledgmentQuery {
    continuation: ContinuationRef,
    successor: Binding
});
impl Validate for AcknowledgmentQuery {
    fn validate(&self) -> Result<(), ContractError> {
        self.continuation.validate()?;
        self.successor.validate()
    }
}
/// AQ's recorded `ContinuationAcknowledged.acknowledgment_receipt`, or an
/// explicit null until the successor agent has acknowledged the attachment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("required" = ["acknowledgment_receipt"]))]
pub struct ContinuationAcknowledgment {
    #[serde(deserialize_with = "Option::deserialize")]
    pub acknowledgment_receipt: Option<ArtifactRef>,
}
record!(Directives {
    suspend: Option<lc::Packet>,
    disk_release: Option<ArtifactRef>,
    continuation: Option<lc::Packet>
});
record!(PermitRequest {
    operation_id: Uuid,
    attempt_id: Uuid,
    manifest_digest: Digest,
    machine_boot_id: Uuid,
    now_boot_ms: u64,
    span_ms: u64
});
// Wire projection of aq-session-host 0.1.7 ExecutionPermit.
record!(ExecutionPermit {
    session: SessionIdentity,
    manifest_digest: Digest,
    sequence: u64,
    issued_boot_ms: u64,
    expires_boot_ms: u64
});
record!(PermitIssued {
    permit_id: Uuid,
    permit: ExecutionPermit
});
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchQuery {
    pub attempt_id: Uuid,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "fetch_limit")]
    pub limit: usize,
}
pub fn fetch_limit() -> usize {
    256 * 1024
}

pub fn schemas() -> serde_json::Value {
    serde_json::json!({
        "effects_request": schemars::schema_for!(EffectsRequest),
        "effects_response": schemars::schema_for!(EffectsResponse),
        "continuation_lookup": schemars::schema_for!(ContinuationLookup),
        "continuation_identity": schemars::schema_for!(ContinuationIdentity),
        "continuation_request": schemars::schema_for!(ContinuationRequest),
        "acknowledgment_query": schemars::schema_for!(AcknowledgmentQuery),
        "continuation_acknowledgment": schemars::schema_for!(ContinuationAcknowledgment),
        "directives": schemars::schema_for!(Directives),
        "fetch_query": schemars::schema_for!(FetchQuery),
        "retention_receipt": schemars::schema_for!(lc::RetentionReceipt),
        "permit_request": schemars::schema_for!(PermitRequest),
        "permit_issued": schemars::schema_for!(PermitIssued),
        "packet": schemars::schema_for!(lc::Packet),
        "receipt": schemars::schema_for!(lc::Receipt)
    })
}
