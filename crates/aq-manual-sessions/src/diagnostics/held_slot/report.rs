//! Wire allowlist from the worker's held_slot_diagnosis_v1 receiver.
use super::{Target, bad, conflict};
use crate::Result;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// Optional receipt sections this server reads; sent on every dispatched job.
pub(super) const ACCEPTED_SECTIONS: [&str; 1] = ["post_stop_v1"];
const MAX_COMPLETION_WAITS: usize = 7;

// An optional field that may be absent but never JSON null.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

// Absent stays None; JSON null is kept as Some(None) so replays compare bytes.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

fn canonical_uuid<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Uuid, D::Error> {
    let text = String::deserialize(d)?;
    match Uuid::parse_str(&text) {
        Ok(id) if !id.is_nil() && id.hyphenated().to_string() == text => Ok(id),
        _ => Err(serde::de::Error::custom(
            "expected a canonical lowercase UUID",
        )),
    }
}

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
    expected_identity: Option<aq_dashboard_contract::HeldSlotIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<Diagnosis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_evidence: Option<UnavailableReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReportStatus {
    Observed,
    StaleNode,
    StaleBoot,
    StaleAttempt,
    WrongGeneration,
    AssignmentMismatch,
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
        if self.status == ReportStatus::AssignmentMismatch {
            let Some(expected) = &self.expected_identity else {
                return Err(bad("Assignment mismatch lacks expected identity"));
            };
            if !expected.validate() {
                return Err(bad("Invalid held-slot expected identity"));
            }
        } else if self.expected_identity.is_some() {
            return Err(bad("Unexpected held-slot expected identity"));
        }
        if let Some(reason) = &self.missing_evidence {
            if self.status != ReportStatus::Unavailable {
                return Err(bad("Unexpected unavailable reason"));
            }
            // Cached legacy reports can acquire a receiver-side label on replay.
            if let Some(d) = &self.diagnosis
                && !matches!(reason, UnavailableReason::LegacyDiagnosisUnavailable)
                && !matches!(reason, UnavailableReason::Gap(gap) if Some(gap) == d.missing_evidence.as_ref())
            {
                return Err(bad("Conflicting held-slot evidence"));
            }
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
        if let Some(failures) = &diagnosis.recovery_failures
            && (diagnosis.hold_attempt_id.is_none()
                || matches!(
                    failures.last_cause,
                    FailureCause::Hold(HoldCode::LocalRecovery)
                ))
        {
            return Err(bad("Invalid held-slot recovery history"));
        }
        if let Some(waits) = &diagnosis.completion_waits {
            if waits.len() > MAX_COMPLETION_WAITS
                || waits
                    .iter()
                    .enumerate()
                    .any(|(i, w)| waits[..i].iter().any(|seen| seen.wait == w.wait))
            {
                return Err(bad("Invalid held-slot completion waits"));
            }
            if waits
                .iter()
                .any(|w| w.attempt_id != target.expected_attempt_id)
            {
                return Err(conflict("Held-slot completion wait scope changed"));
            }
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

    // A newer receiver labels a cached unavailable report from an older worker.
    // A lost acknowledgment may therefore replay the same evidence with this
    // one extra marker. Keep the original receipt and compare every other field.
    pub(super) fn replays(mut self, previous: Self) -> bool {
        if previous.missing_evidence.is_none()
            && self.missing_evidence == Some(UnavailableReason::LegacyDiagnosisUnavailable)
        {
            self.missing_evidence = None;
        }
        self == previous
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
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery_failures: Option<RecoveryFailures>,
    // post_stop_v1: latest attempt-scoped receipt per completion wait.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    completion_waits: Option<Vec<CompletionWait>>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CompletionWait {
    #[serde(deserialize_with = "canonical_uuid")]
    attempt_id: Uuid,
    wait: WaitStage,
    state: WaitState,
    observed_at_ms: u64,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitStage {
    Notify,
    CopyBack,
    OutcomeClaim,
    SourceRetention,
    StopReport,
    ReconcileNative,
    NativeUpload,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitState {
    Started,
    Completed,
    BoundExceeded,
    Failed,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResultFailure {
    OwnerUnavailable,
    ExecutionUnavailable,
    StorageUncertain,
    StopUnknown,
    SourceRetentionUnknown,
    ReportUnknown,
    ReportUploadPending,
    ScopeChanged,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryFailures {
    count: u32,
    last_cause: FailureCause,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum FailureCause {
    LastPassInterrupted,
    SourceTransportUnconfirmed,
    SourceAccessRefused,
    SourceRecoveryFailed,
    #[serde(untagged)]
    Hold(HoldCode),
}

// Receiver failures are not journal evidence or physical stop proofs.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnavailableReason {
    DiagnosisCommandFailed,
    DiagnosisCommandTimedOut,
    DiagnosisCommandUnavailable,
    DiagnosisEvidenceInvalid,
    DiagnosisOutputInvalid,
    DiagnosisOutputTooLarge,
    LegacyDiagnosisUnavailable,
    ProfileScopeInvalid,
    #[serde(untagged)]
    Gap(EvidenceGap),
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
    // post_stop_v1 fields; older workers omit them.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    report_intent_recorded: Option<bool>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "Option::is_none"
    )]
    result_failure: Option<Option<ResultFailure>>,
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
    ResultSourceRetentionFailed,
    ResultSourceWorkspaceChanged,
    ResultSourceWorkspaceMissing,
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
    ExactOutputRetentionReceiptMissing,
    InvalidDiagnosticScope,
    NativeTemplateUnavailable,
    NodeEnrollmentUnavailable,
    NodeIdentityMismatch,
    NodeNotEnrolled,
    ProfileUnavailable,
    RecoveryFailuresInvalid,
    RecoveryFailuresUnreadable,
    RecoveryInProgress,
    ServiceConfigurationUnavailable,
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
    fn assignment_mismatch_requires_typed_identity_and_cannot_supply_stop_evidence() {
        for identity in [
            json!({"status":"known","attempt_id":Uuid::from_u128(99),
                "assignment_generation":u64::MAX,"boot_id":Uuid::from_u128(98)}),
            json!({"status":"unknown","missing_evidence":"hold_unreadable"}),
        ] {
            let raw = json!({"status":"assignment_mismatch","expected_identity":identity});
            let details: Details = serde_json::from_value(raw.clone()).unwrap();
            assert!(details.verify(false, &target(), Uuid::nil(), false).is_ok());
            assert!(details.verify(true, &target(), Uuid::nil(), false).is_err());
            assert!(!details.proves_stop());
            assert_eq!(json!(details), raw);
            let mut with_diagnosis = raw.clone();
            with_diagnosis["diagnosis"] = receipt(&target())["diagnosis"].clone();
            let details: Details = serde_json::from_value(with_diagnosis).unwrap();
            assert!(
                details
                    .verify(false, &target(), Uuid::nil(), false)
                    .is_err()
            );
        }
        let missing: Details =
            serde_json::from_value(json!({"status":"assignment_mismatch"})).unwrap();
        assert!(
            missing
                .verify(false, &target(), Uuid::nil(), false)
                .is_err()
        );
        let invalid: Details = serde_json::from_value(json!({"status":"assignment_mismatch",
            "expected_identity":{"status":"known","attempt_id":Uuid::nil(),
                "assignment_generation":1,"boot_id":Uuid::from_u128(2)}}))
        .unwrap();
        assert!(
            invalid
                .verify(false, &target(), Uuid::nil(), false)
                .is_err()
        );
        let unexpected: Details = serde_json::from_value(json!({"status":"unavailable",
            "expected_identity":{"status":"unknown","missing_evidence":"hold_absent"}}))
        .unwrap();
        assert!(
            unexpected
                .verify(false, &target(), Uuid::nil(), false)
                .is_err()
        );
    }

    #[test]
    fn an_unavailable_receiver_can_report_a_reason_without_journal_evidence() {
        let raw = json!({"status":"unavailable","missing_evidence":"diagnosis_command_timed_out"});
        let details: Details = serde_json::from_value(raw.clone()).unwrap();
        assert!(details.verify(false, &target(), Uuid::nil(), false).is_ok());
        assert!(!details.proves_stop());
        assert_eq!(json!(details), raw);

        let mut observed = receipt(&target());
        observed["missing_evidence"] = raw["missing_evidence"].clone();
        let details: Details = serde_json::from_value(observed).unwrap();
        assert!(details.verify(true, &target(), Uuid::nil(), true).is_err());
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
        for (attempt, ok) in [(t.expected_attempt_id, true), (Uuid::from_u128(4), false)] {
            let mut waits = receipt(&t);
            waits["diagnosis"]["completion_waits"] = json!([{"attempt_id":attempt,
                "wait":"stop_report","state":"completed","observed_at_ms":1}]);
            assert_eq!(verify(waits, true).is_ok(), ok);
        }
    }
}

#[cfg(test)]
mod post_stop_tests {
    use super::*;
    use serde_json::{Value, json};

    const TASK: Uuid = Uuid::from_u128(5);

    fn target() -> Target {
        Target {
            machine_id: "laptop".into(),
            node_id: Uuid::from_u128(1),
            boot_id: Uuid::from_u128(2),
            slot: 8,
            expected_attempt_id: Uuid::from_u128(0xabc3),
            expected_generation: 2,
        }
    }

    fn legacy() -> Value {
        let t = target();
        json!({"status":"observed","diagnosis":{
            "schema_version":1,"node_id":t.node_id,"slot":8,"observed_at_ms":1,
            "expected_attempt_id":t.expected_attempt_id,"expected_generation":2,
            "hold_code":"recovery_exhausted","hold_attempt_id":t.expected_attempt_id,
            "missing_evidence":null,"recovery_owner":"aq_owner",
            "journal_attempt":{"boot_id":t.boot_id,"journal_revision":4,
                "attempt_id":t.expected_attempt_id,"generation":2,"task_id":TASK,
                "physical_stop_recorded":true,"stopped_receipt_digest":null,
                "result_scope_recorded":true,"result_receipt_recorded":false}
        }})
    }

    fn post_stop() -> Value {
        let mut v = legacy();
        let attempt = target().expected_attempt_id;
        v["diagnosis"]["completion_waits"] = json!([
            {"attempt_id":attempt,"wait":"source_retention","state":"bound_exceeded",
             "observed_at_ms":1_798_280_400_000u64},
            {"attempt_id":attempt,"wait":"notify","state":"completed","observed_at_ms":u64::MAX},
        ]);
        let journal = &mut v["diagnosis"]["journal_attempt"];
        journal["report_intent_recorded"] = json!(true);
        journal["result_failure"] = json!("report_upload_pending");
        v
    }

    fn parse(v: &Value) -> serde_json::Result<Details> {
        serde_json::from_value(v.clone())
    }

    fn verify(v: &Value) -> bool {
        parse(v).is_ok_and(|d| d.verify(true, &target(), TASK, false).is_ok())
    }

    #[test]
    fn legacy_and_post_stop_receipts_verify_and_round_trip_exactly() {
        let mut null_failure = post_stop();
        null_failure["diagnosis"]["journal_attempt"]["result_failure"] = Value::Null;
        null_failure["diagnosis"]["journal_attempt"]["report_intent_recorded"] = json!(false);
        let mut empty = legacy();
        empty["diagnosis"]["completion_waits"] = json!([]);
        for raw in [legacy(), post_stop(), null_failure, empty] {
            assert!(verify(&raw), "{raw}");
            assert_eq!(json!(parse(&raw).unwrap()), raw);
        }
        // Absent and null result_failure stay distinct receipts.
        let mut absent = post_stop();
        absent["diagnosis"]["journal_attempt"]
            .as_object_mut()
            .unwrap()
            .remove("result_failure");
        let mut null = post_stop();
        null["diagnosis"]["journal_attempt"]["result_failure"] = Value::Null;
        assert!(!parse(&absent).unwrap().replays(parse(&null).unwrap()));
    }

    #[test]
    fn malformed_or_out_of_scope_stage_evidence_is_refused() {
        let wait = |field: &str, value: Value| {
            let mut v = post_stop();
            v["diagnosis"]["completion_waits"][0][field] = value;
            v
        };
        let journal = |field: &str, value: Value| {
            let mut v = post_stop();
            v["diagnosis"]["journal_attempt"][field] = value;
            v
        };
        let attempt = target().expected_attempt_id;
        let mut cases = vec![
            wait("attempt_id", json!(Uuid::from_u128(9))),
            wait("attempt_id", json!(attempt.to_string().to_uppercase())),
            wait("attempt_id", json!(attempt.simple().to_string())),
            wait("attempt_id", json!(Uuid::nil())),
            wait("wait", json!("transcript")),
            wait("state", json!("pending")),
            wait("observed_at_ms", json!(true)),
            wait("observed_at_ms", json!(-1)),
            wait("observed_at_ms", json!(1.5)),
            wait("path", json!("/fixture/local")),
            journal("report_intent_recorded", Value::Null),
            journal("report_intent_recorded", json!("yes")),
            journal("result_failure", json!("disk_full")),
            journal("result_failure_text", json!("fixture free text")),
        ];
        let mut null_waits = post_stop();
        null_waits["diagnosis"]["completion_waits"] = Value::Null;
        cases.push(null_waits);
        let mut duplicate = post_stop();
        duplicate["diagnosis"]["completion_waits"][1]["wait"] = json!("source_retention");
        cases.push(duplicate);
        let mut too_many = post_stop();
        too_many["diagnosis"]["completion_waits"] = json!(
            [
                "notify",
                "copy_back",
                "outcome_claim",
                "source_retention",
                "stop_report",
                "reconcile_native",
                "native_upload",
                "notify"
            ]
            .map(|w| json!({"attempt_id":attempt,"wait":w,"state":"started","observed_at_ms":1}))
        );
        cases.push(too_many);
        for raw in cases {
            assert!(!verify(&raw), "{raw}");
        }
    }

    #[test]
    fn a_replay_with_changed_stage_evidence_is_not_a_replay() {
        let stored = || parse(&post_stop()).unwrap();
        assert!(parse(&post_stop()).unwrap().replays(stored()));
        for change in [
            ("/diagnosis/completion_waits/0", "state", json!("completed")),
            (
                "/diagnosis/journal_attempt",
                "report_intent_recorded",
                json!(false),
            ),
            (
                "/diagnosis/journal_attempt",
                "result_failure",
                json!("scope_changed"),
            ),
        ] {
            let mut changed = post_stop();
            changed.pointer_mut(change.0).unwrap()[change.1] = change.2;
            assert!(!parse(&changed).unwrap().replays(stored()), "{}", change.1);
        }
        assert!(!parse(&legacy()).unwrap().replays(stored()));
    }
}
