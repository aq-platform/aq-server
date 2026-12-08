//! Wire allowlist from the worker's held_slot_diagnosis_v1 receiver.
use super::{Target, bad, conflict};
use crate::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::diagnostics) struct Report {
    pub(super) ok: bool,
    // The poll endpoint uses phase to route the receipt.
    #[serde(rename = "phase")]
    _phase: String,
    pub(super) details: Details,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Details {
    pub(super) status: ReportStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<Diagnosis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReportStatus {
    Observed,
    StaleNode,
    StaleBoot,
    StaleAttempt,
    WrongGeneration,
    Unavailable,
    Unsupported,
    InvalidScope,
}

impl Details {
    pub(super) fn verify(&self, ok: bool, target: &Target, task: Uuid) -> Result<()> {
        if ok != (self.status == ReportStatus::Observed) {
            return Err(bad("Inconsistent held-slot diagnostic status"));
        }
        let diagnosis = match (self.status, &self.diagnosis) {
            (ReportStatus::Observed | ReportStatus::Unavailable, Some(diagnosis)) => diagnosis,
            (ReportStatus::Observed, None) | (_, Some(_)) => {
                return Err(bad("Unexpected held-slot diagnostic evidence"));
            }
            (_, None) => return Ok(()),
        };
        if diagnosis.schema_version != 1 || diagnosis.observed_at_ms == 0 {
            return Err(bad("Invalid held-slot evidence version or time"));
        }
        if diagnosis.node_id != target.node_id
            || diagnosis.slot != target.slot
            || diagnosis.expected_attempt_id != target.expected_attempt_id
            || diagnosis.expected_generation != target.expected_generation
            || diagnosis
                .hold_attempt_id
                .is_some_and(|id| id != target.expected_attempt_id)
        {
            return Err(conflict("Held-slot diagnostic target changed"));
        }
        match (self.status, &diagnosis.journal_attempt) {
            (ReportStatus::Observed, Some(journal)) => {
                if journal.boot_id != target.boot_id
                    || journal.attempt_id != target.expected_attempt_id
                    || journal.generation != target.expected_generation
                    || journal.task_id != task
                {
                    return Err(conflict("Held-slot journal scope changed"));
                }
                if diagnosis.hold_attempt_id.is_none() && diagnosis.missing_evidence.is_none() {
                    return Err(bad("Held-slot marker attribution is missing"));
                }
                if let Some(digest) = &journal.stopped_receipt_digest
                    && !(digest.len() == 64
                        && digest
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                {
                    return Err(bad("Invalid held-slot receipt digest"));
                }
            }
            (ReportStatus::Unavailable, None)
                if diagnosis.hold_attempt_id.is_some() && diagnosis.missing_evidence.is_some() => {}
            _ => return Err(bad("Inconsistent held-slot journal evidence")),
        }
        Ok(())
    }

    pub(super) fn observed_at(&self) -> Option<u64> {
        self.diagnosis.as_ref().map(|d| d.observed_at_ms)
    }

    pub(super) fn scope_marker(&mut self) {
        if let Some(diagnosis) = &mut self.diagnosis
            && diagnosis.hold_attempt_id.is_none()
        {
            diagnosis.hold_code = None;
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Diagnosis {
    schema_version: u32,
    node_id: Uuid,
    slot: u32,
    observed_at_ms: u64,
    expected_attempt_id: Uuid,
    expected_generation: u64,
    hold_code: Option<HoldCode>,
    hold_attempt_id: Option<Uuid>,
    journal_attempt: Option<JournalAttempt>,
    missing_evidence: Option<EvidenceGap>,
    recovery_owner: RecoveryOwner,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalAttempt {
    boot_id: Uuid,
    journal_revision: u64,
    attempt_id: Uuid,
    generation: u64,
    task_id: Uuid,
    physical_stop_recorded: bool,
    stopped_receipt_digest: Option<String>,
    result_scope_recorded: bool,
    result_receipt_recorded: bool,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RecoveryOwner {
    AqOwner,
    EnrolledWorkerOwner,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum HoldCode {
    SandboxAbsent,
    CopyBackRefused,
    CredentialInWorkspace,
    JournalInconsistent,
    JournalUnreadable,
    PrepareDispositionUnknown,
    RecoveryRetry,
    LocalRecovery,
    LaunchClosurePending,
    NoSandboxExecutor,
    PrepareHistoryConflict,
    PrepareReconciliationScopeRefused,
    RecoveryExhausted,
    ResultScopeAbsent,
    SandboxAmbiguous,
    SandboxStagingUnproven,
    TerminalDetachFailed,
    TerminalRetentionJournaled,
    TerminalRetentionPending,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum EvidenceGap {
    HoldAbsent,
    SlotStateUnavailable,
    HoldUnreadable,
    CurrentStateMissing,
    CurrentStateUnavailable,
    SlotStateChanged,
    JournalAttemptMissing,
    StoppedReceiptInvalid,
    AllowlistedHoldCodeMissing,
    HoldAttemptInvalid,
    HoldAttemptMissing,
    HoldJournalAttemptMismatch,
    ExpectedAttemptMismatch,
    ExpectedGenerationMismatch,
    PhysicalStopMissing,
    StoppedReceiptMissing,
    ResultScopeMissing,
    ConsistentRecoveryHistoryMissing,
    SandboxExecutorMissing,
    UniqueSandboxIdentityMissing,
    SandboxStagingProofMissing,
    JournalFormat,
    JournalChecksum,
    JournalNodeMismatch,
    JournalInconsistent,
    JournalMissing,
    JournalUnreadable,
}
