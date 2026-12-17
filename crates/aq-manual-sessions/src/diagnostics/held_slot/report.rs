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
    pub(super) fn verify(
        &self,
        ok: bool,
        target: &Target,
        task: Uuid,
        available: bool,
    ) -> Result<()> {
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
        if let Some(evidence) = &diagnosis.available_slot {
            if !available
                || self.status != ReportStatus::Observed
                || diagnosis.hold_attempt_id.is_some()
                || diagnosis.hold_code.is_some()
                || diagnosis.journal_attempt.is_some()
            {
                return Err(conflict("Unexpected available-slot diagnosis"));
            }
            return evidence.verify(target, diagnosis.missing_evidence.as_ref());
        }
        if available {
            return Err(bad("Available-slot diagnosis lacks scoped evidence"));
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

    // Call only after verifying the entire receipt against its dispatch.
    pub(super) fn proves_stop(&self) -> bool {
        self.diagnosis
            .as_ref()
            .and_then(|diagnosis| diagnosis.available_slot.as_ref())
            .is_some_and(|evidence| evidence.state == PhysicalState::Stopped)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    available_slot: Option<AvailableSlot>,
    missing_evidence: Option<EvidenceGap>,
    recovery_owner: RecoveryOwner,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum PhysicalState {
    Stopped,
    Running,
    Unknown,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AvailableSlot {
    state: PhysicalState,
    reason: Option<EvidenceGap>,
    launched: Option<bool>,
    boot_id: Option<Uuid>,
    generation: Option<u64>,
    journal_revision: Option<u64>,
    stop_proof_digest: Option<String>,
    reused_by_attempt_id: Option<Uuid>,
    inventory_stale: Option<bool>,
}
impl AvailableSlot {
    fn verify(&self, target: &Target, gap: Option<&EvidenceGap>) -> Result<()> {
        if self.reason.as_ref() != gap
            || self.reused_by_attempt_id == Some(target.expected_attempt_id)
        {
            return Err(bad("Inconsistent available-slot evidence"));
        }
        if self.state == PhysicalState::Unknown {
            return if gap.is_some() && self.stop_proof_digest.is_none() {
                Ok(())
            } else {
                Err(bad(
                    "An unknown physical state requires a gap and no stop proof",
                ))
            };
        }
        if self.boot_id != Some(target.boot_id)
            || self.generation != Some(target.expected_generation)
            || self.journal_revision.is_none()
            || self.launched != Some(true)
            || gap.is_some()
        {
            return Err(conflict("Available-slot journal scope changed"));
        }
        let valid = match self.state {
            PhysicalState::Stopped => self.stop_proof_digest.as_ref().is_some_and(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }),
            PhysicalState::Running => {
                self.stop_proof_digest.is_none() && self.inventory_stale == Some(true)
            }
            PhysicalState::Unknown => unreachable!(),
        };
        if !valid {
            return Err(bad("Inconsistent available-slot physical evidence"));
        }
        Ok(())
    }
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
    ExpectedBootMismatch,
    AmbiguousAttemptHistory,
    HistoryScanLimit,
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

#[cfg(test)]
mod available_tests {
    use super::*;
    use serde_json::{Value, json};

    fn target() -> Target {
        Target {
            machine_id: "laptop".into(),
            node_id: Uuid::from_u128(1),
            boot_id: Uuid::from_u128(2),
            slot: 8,
            expected_attempt_id: Uuid::from_u128(3),
            expected_generation: 2,
        }
    }

    fn receipt(t: &Target) -> Value {
        json!({"status":"observed","diagnosis":{
            "schema_version":1,"node_id":t.node_id,"slot":8,"observed_at_ms":1,
            "expected_attempt_id":t.expected_attempt_id,"expected_generation":2,
            "hold_code":null,"hold_attempt_id":null,"journal_attempt":null,
            "missing_evidence":null,"recovery_owner":"enrolled_worker_owner",
            "available_slot":{"state":"stopped","reason":null,"launched":true,"boot_id":t.boot_id,
                "generation":2,"journal_revision":17,"stop_proof_digest":"a".repeat(64),
                "reused_by_attempt_id":Uuid::from_u128(4),"inventory_stale":null}
        }})
    }

    #[test]
    fn available_stop_requires_the_requested_boot_generation_and_proof() {
        let t = target();
        let verify = |v: Value, available| {
            serde_json::from_value::<Details>(v).unwrap().verify(
                true,
                &t,
                Uuid::from_u128(5),
                available,
            )
        };
        assert!(verify(receipt(&t), true).is_ok());
        assert!(verify(receipt(&t), false).is_err());
        for (key, wrong) in [
            ("boot_id", json!(Uuid::from_u128(9))),
            ("generation", json!(3)),
            ("journal_revision", Value::Null),
            ("launched", json!(false)),
            ("stop_proof_digest", Value::Null),
            ("stop_proof_digest", json!("bad")),
            ("reused_by_attempt_id", json!(t.expected_attempt_id)),
        ] {
            let mut candidate = receipt(&t);
            candidate["diagnosis"]["available_slot"][key] = wrong;
            assert!(verify(candidate, true).is_err(), "{key}");
        }
        let mut unknown = receipt(&t);
        unknown["diagnosis"]["missing_evidence"] = json!("journal_attempt_missing");
        let evidence = &mut unknown["diagnosis"]["available_slot"];
        evidence["state"] = json!("unknown");
        evidence["reason"] = json!("journal_attempt_missing");
        assert!(verify(unknown.clone(), true).is_err());
        unknown["diagnosis"]["available_slot"]["stop_proof_digest"] = Value::Null;
        assert!(verify(unknown, true).is_ok());
    }
}
