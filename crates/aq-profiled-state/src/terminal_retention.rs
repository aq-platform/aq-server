//! `attempt.terminal_retention.confirm` v1 (`protocol/terminal-retention/v1`). A node confirms
//! that the server holds the exact stopped terminal attempt it still keeps locally, with that
//! attempt's recorded stop and its existing retention identity, using the original binding,
//! owner and grant identifiers. It works after the publication grant expired and grants
//! nothing: no execution, publication, result, release of retained material or task completion.
//! A confirmation is recorded once per attempt and replays exactly; a refusal changes nothing.
use crate::{Retention, Status, Stop, hot::HotState};
use aq_admission::{ArtifactRef, Digest, LaunchBinding, control::LaunchOwner};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const SCHEMA_VERSION: u32 = 1;
/// Request body bound; receipts are bounded by the same size (migration 0220 checks 8192).
pub const MAX_BYTES: usize = 8192;
pub const ROUTE: &str = "/v1/worker/profiled/terminal-retention";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub schema_version: u32,
    /// Node-scoped idempotency key; retry with the same bytes after any transport failure.
    pub operation_id: Uuid,
    /// The original launch binding, as the worker's journal recorded it.
    pub binding: LaunchBinding,
    /// The owner and grant the server reported in `CurrentPhase::Stopped`.
    pub owner: Owner,
    pub grant_id: Uuid,
    /// `CurrentPhase::Stopped.stopped_receipt`.
    pub stopped_receipt: ArtifactRef,
    pub retention: RetentionIdentity,
}

/// Field-for-field `aq_admission::control::LaunchOwner` (which has no equality).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub reservation_id: Uuid,
    pub guardian_id: Uuid,
    pub launch_id: Uuid,
}
impl From<&LaunchOwner> for Owner {
    fn from(o: &LaunchOwner) -> Self {
        Self {
            reservation_id: o.reservation_id,
            guardian_id: o.guardian_id,
            launch_id: o.launch_id,
        }
    }
}

/// The retention the worker relies on. Only the first two can be confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RetentionIdentity {
    /// The attempt's verified input export, as its `TransferManifest` names it
    /// (`artifact_id`, `manifest_digest`, `checkpoint.hex`): the admitted head.
    SourceExport {
        artifact_id: Uuid,
        manifest_digest: Digest,
        checkpoint: String,
    },
    /// A central retention receipt the server recorded for the attempt (`retention: retained`).
    Retained { receipt: ArtifactRef },
    /// Material the worker quarantined (for example a sandbox refused at copy-back). It is
    /// never a retention identity; the worker keeps it and names its admitted input instead.
    QuarantinedSandbox { checkpoint: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    TerminalRetentionConfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema_version: u32,
    pub operation_id: Uuid,
    pub request_digest: Digest,
    pub node_id: Uuid,
    pub attempt_id: Uuid,
    pub task_id: Uuid,
    pub disposition: Disposition,
    pub owner: Owner,
    pub grant_id: Uuid,
    pub stopped_receipt: ArtifactRef,
    pub retention_identity: RetentionIdentity,
    /// The server's reference for that retention (`aq.source-export/<artifact_id>` or the
    /// retained receipt itself).
    pub retention: ArtifactRef,
    pub recorded_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    UnknownAttempt,
    BindingMismatch,
    OwnerMismatch,
    RetentionQuarantined,
    StopNotRecorded,
    StoppedReceiptMismatch,
    RetentionUnknown,
    RetentionIdentityMismatch,
    OperationConflict,
}
impl RefusalCode {
    /// What the worker does next. Every refusal leaves server state unchanged, and the
    /// worker keeps its checkout, sandbox and local hold.
    pub fn action(self) -> &'static str {
        match self {
            Self::UnknownAttempt => {
                "keep the local hold: this node owns no such attempt; escalate to the owner"
            }
            Self::BindingMismatch => {
                "keep the local hold: send the original launch binding from the attempt journal"
            }
            Self::OwnerMismatch => {
                "keep the local hold: send the owner and grant_id from reconcile CurrentPhase::Stopped"
            }
            Self::RetentionQuarantined => {
                "keep the quarantined material: name the admitted source export or a retained receipt instead"
            }
            Self::StopNotRecorded => {
                "keep the local hold: report the guardian stop or reconcile, then retry"
            }
            Self::StoppedReceiptMismatch => {
                "keep the local hold: send stopped_receipt from reconcile CurrentPhase::Stopped"
            }
            Self::RetentionUnknown => {
                "keep the local hold: the server has no such retention for this attempt; escalate to the owner"
            }
            Self::RetentionIdentityMismatch => {
                "keep the local hold: the named retention differs from the server's; escalate to the owner"
            }
            Self::OperationConflict => {
                "retry with the original request bytes of the recorded operation"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub schema_version: u32,
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub code: RefusalCode,
    pub action: String,
}
impl Refusal {
    pub fn new(request: &Request, code: RefusalCode) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            operation_id: request.operation_id,
            attempt_id: request.binding.attempt_id,
            code,
            action: code.action().into(),
        }
    }
}

/// The 200 body. Transport and authentication failures stay ordinary API errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Confirmed { receipt: Box<Receipt> },
    Refused { refusal: Refusal },
}

fn checkpoint(hex: &str) -> bool {
    matches!(hex.len(), 40 | 64) && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}
impl Request {
    /// Shape only; it says nothing about ownership or what the server recorded.
    pub fn validate(&self) -> Result<(), &'static str> {
        use aq_session_protocol::Validate;
        if self.schema_version != SCHEMA_VERSION {
            return Err("schema_version");
        }
        let owner = [
            self.owner.reservation_id,
            self.owner.guardian_id,
            self.owner.launch_id,
        ];
        if self.operation_id.is_nil() || self.grant_id.is_nil() || owner.iter().any(Uuid::is_nil) {
            return Err("nil identity");
        }
        self.binding.validate().map_err(|_| "binding")?;
        self.stopped_receipt
            .id
            .validate()
            .map_err(|_| "stopped_receipt")?;
        self.stopped_receipt
            .version
            .validate()
            .map_err(|_| "stopped_receipt")?;
        match &self.retention {
            RetentionIdentity::SourceExport {
                artifact_id,
                checkpoint: c,
                ..
            } if artifact_id.is_nil() || !checkpoint(c) => Err("retention"),
            RetentionIdentity::Retained { receipt }
                if receipt.id.validate().is_err() || receipt.version.validate().is_err() =>
            {
                Err("retention")
            }
            RetentionIdentity::QuarantinedSandbox { checkpoint: c } if !checkpoint(c) => {
                Err("retention")
            }
            _ => Ok(()),
        }
    }
    /// Canonical (sorted-key) JSON digest; an exact retry has the same digest.
    pub fn digest(&self) -> Result<Digest, &'static str> {
        let mut value = serde_json::to_value(self).map_err(|_| "encoding")?;
        value.sort_all_objects();
        Ok(Digest::of(
            &serde_json::to_vec(&value).map_err(|_| "encoding")?,
        ))
    }
}

/// The attempt's verified input export, as the server linked it.
#[derive(Debug, Clone)]
pub struct Export {
    pub artifact_id: Uuid,
    pub manifest_digest: String,
    pub checkpoint: String,
    pub reference: ArtifactRef,
}

/// What the server recorded for the attempt, read under the caller's locks.
pub struct Recorded<'a> {
    pub node_id: Uuid,
    pub binding: &'a LaunchBinding,
    pub hot: &'a HotState,
    /// Hex SHA-256 of the attempt's `profiled_stopped_receipts.receipt_bytes`, if any.
    pub stop_receipt_digest: Option<&'a str>,
    /// `None` when no verified export is linked (or it is inconsistent).
    pub export: Option<&'a Export>,
}

/// Checks in a fixed order, so an identical retry gets the same answer while the record is
/// unchanged. Ownership comes first: another node's attempt is indistinguishable from none.
/// Returns the server's retention reference to confirm.
pub fn decide(
    request: &Request,
    node: Uuid,
    recorded: Option<&Recorded<'_>>,
) -> Result<ArtifactRef, RefusalCode> {
    let Some(r) = recorded.filter(|r| r.node_id == node) else {
        return Err(RefusalCode::UnknownAttempt);
    };
    if *r.binding != request.binding {
        return Err(RefusalCode::BindingMismatch);
    }
    let owner = r.hot.owner.as_ref().map(|o| Owner {
        reservation_id: o.reservation_id,
        guardian_id: o.guardian_id,
        launch_id: o.launch_id,
    });
    let grant = r.hot.grant.as_ref().map(|g| g.grant_id);
    if owner.as_ref() != Some(&request.owner) || grant != Some(request.grant_id) {
        return Err(RefusalCode::OwnerMismatch);
    }
    if matches!(
        request.retention,
        RetentionIdentity::QuarantinedSandbox { .. }
    ) {
        return Err(RefusalCode::RetentionQuarantined);
    }
    let Stop::Stopped { receipt: stop } = &r.hot.stop else {
        return Err(RefusalCode::StopNotRecorded);
    };
    // Only a guardian stop recorded with its receipt bytes is the attempt's physical stop.
    if r.hot.status != Status::Finished || r.stop_receipt_digest != Some(stop.digest.as_str()) {
        return Err(RefusalCode::StopNotRecorded);
    }
    if *stop != request.stopped_receipt {
        return Err(RefusalCode::StoppedReceiptMismatch);
    }
    match &request.retention {
        RetentionIdentity::SourceExport {
            artifact_id,
            manifest_digest,
            checkpoint,
        } => {
            let e = r.export.ok_or(RefusalCode::RetentionUnknown)?;
            let same = e.artifact_id == *artifact_id
                && e.manifest_digest == manifest_digest.as_str()
                && e.checkpoint == *checkpoint;
            same.then(|| e.reference.clone())
                .ok_or(RefusalCode::RetentionIdentityMismatch)
        }
        RetentionIdentity::Retained { receipt } => match &r.hot.retention {
            Retention::Retained { receipt: held } if held == receipt => Ok(held.clone()),
            Retention::Retained { .. } => Err(RefusalCode::RetentionIdentityMismatch),
            _ => Err(RefusalCode::RetentionUnknown),
        },
        RetentionIdentity::QuarantinedSandbox { .. } => Err(RefusalCode::RetentionQuarantined),
    }
}

/// An earlier confirmation of this attempt, or of this operation on this node.
pub fn replay(
    request_digest: &Digest,
    attempt: Uuid,
    stored: &[Receipt],
) -> Result<Receipt, RefusalCode> {
    match stored {
        [r] if r.attempt_id == attempt && r.request_digest == *request_digest => Ok(r.clone()),
        _ => Err(RefusalCode::OperationConflict),
    }
}

#[cfg(test)]
#[path = "terminal_retention_tests.rs"]
mod tests;
