use super::*;

#[path = "../../../tests/support/settlement_eligibility.rs"]
mod fixture;
use fixture::{REVIEW_SUBJECT_CHANGES, Synthetic, pin};

#[test]
fn synthetic_unknown_process_outcome_still_requires_real_independent_settlement_bases() {
    let f = Synthetic::new_outcome(aq_admission::transport::ProcessOutcome::Unknown);
    f.result.receipt.validate_for(&f.result.report).unwrap();
    assert_eq!(f.reason(), None);
    let mut evidence = f.evidence();
    evidence.external_effects = None;
    assert_eq!(
        evaluate_pilot(&f.result, &f.source, &evidence)
            .unwrap()
            .reason,
        Some(Reason::ExternalDispositionUnavailable)
    );
}

#[test]
fn synthetic_combined_decision_requires_new_exact_subject_and_two_matching_views() {
    let mut f = Synthetic::new();
    f.external.receipt = f.review.receipt.clone();
    assert_eq!(f.reason(), Some(Reason::ExternalDispositionMismatch));
    let combined = pin(
        "synthetic-explicit-code-and-effects-subject",
        b"full code/source/ledger/external scope",
    );
    f.review.combined_subject = Some(combined.clone());
    assert_eq!(f.reason(), Some(Reason::ExternalDispositionMismatch));
    f.external.combined_subject = Some(combined);
    assert_eq!(f.reason(), None);
    f.external.combined_subject = Some(pin("different-combined-subject", b"changed effect scope"));
    assert_eq!(f.reason(), Some(Reason::ExternalDispositionMismatch));
}
#[test]
fn synthetic_pure_plan_requires_every_independent_owner_product() {
    let f = Synthetic::new();
    assert_eq!(f.reason(), None);
    assert!(f.result.report.pending_effect_ids.is_empty());
    let mut e = f.evidence();
    e.external_effects = None;
    assert_eq!(
        evaluate_pilot(&f.result, &f.source, &e).unwrap().reason,
        Some(Reason::ExternalDispositionUnavailable)
    );
    let mut e = f.evidence();
    e.applicability = None;
    assert_eq!(
        evaluate_pilot(&f.result, &f.source, &e).unwrap().reason,
        Some(Reason::ApplicabilityUnavailable)
    );
    let mut e = f.evidence();
    e.review = None;
    assert_eq!(
        evaluate_pilot(&f.result, &f.source, &e).unwrap().reason,
        Some(Reason::ReviewUnavailable)
    );
    let mut e = f.evidence();
    e.aq_effects = None;
    assert_eq!(
        evaluate_pilot(&f.result, &f.source, &e).unwrap().reason,
        Some(Reason::AqEffectsUnavailable)
    );
}
#[test]
fn synthetic_policy_and_revision_changes_never_inherit_approval() {
    let mut f = Synthetic::new();
    f.result.is_current_report_head = false;
    assert_eq!(f.reason(), Some(Reason::SupersededReport));
    let mut f = Synthetic::new();
    f.result
        .outcome
        .required_checks
        .push(aq_admission::outcome::RequiredCheck {
            id: aq_admission::Label::new("actual-tests-required").unwrap(),
            validator: pin("unsupported-check", b"not executed"),
        });
    assert_eq!(f.reason(), Some(Reason::RequiredChecksUnsupported));
    let mut f = Synthetic::new();
    f.result.outcome.review = ReviewRequirement::PolicyActor;
    assert_eq!(f.reason(), Some(Reason::UnsupportedOutcome));
    let mut f = Synthetic::new();
    f.policy.artifact.digest = Digest::of(b"new policy");
    assert_eq!(f.reason(), Some(Reason::UnsupportedPolicy));
    let mut f = Synthetic::new();
    f.review.subject.source.resulting_object.hex = "3".repeat(40);
    assert_eq!(f.reason(), Some(Reason::ReviewMismatch));
    let mut f = Synthetic::new();
    f.review.approved = false;
    assert_eq!(f.reason(), Some(Reason::ReviewRejected));
}
#[test]
fn synthetic_review_mismatches_precede_rejection_and_missing_effects() {
    for (index, change) in REVIEW_SUBJECT_CHANGES.iter().enumerate() {
        let mut f = Synthetic::new();
        change(&mut f.review.subject);
        f.review.approved = false;
        let mut evidence = f.evidence();
        evidence.aq_effects = None;
        let plan = evaluate_pilot(&f.result, &f.source, &evidence).unwrap();
        assert_eq!(plan.disposition, Disposition::Stale, "case {index}");
        assert_eq!(plan.reason, Some(Reason::ReviewMismatch), "case {index}");
    }
}

#[test]
fn synthetic_reconciliation_and_applicability_remain_bound_to_original_facts() {
    let mut f = Synthetic::new();
    f.aq = AqEffectsSnapshot::synthetic(&f.result, LedgerDisposition::NeedsReconciliation);
    assert_eq!(f.reason(), Some(Reason::AqEffectsUnsettled));
    let mut f = Synthetic::new();
    f.external.ledger = Digest::of(b"different exhaustive ledger");
    assert_eq!(f.reason(), Some(Reason::ExternalDispositionMismatch));
    let mut f = Synthetic::new();
    f.external.receipt = f.review.receipt.clone();
    assert_eq!(f.reason(), Some(Reason::ExternalDispositionMismatch));
    let mut f = Synthetic::new();
    f.current.cancelled = true;
    assert_eq!(f.reason(), Some(Reason::Cancelled));
    let mut f = Synthetic::new();
    f.current.changed = true;
    assert_eq!(f.reason(), Some(Reason::ChangedInputs));
}

#[test]
fn synthetic_declared_pending_effects_are_not_erased_by_a_closed_empty_ledger() {
    let f = Synthetic::with_pending(
        aq_admission::transport::ProcessOutcome::Unknown,
        vec![Uuid::new_v4()],
    );
    f.result.receipt.validate_for(&f.result.report).unwrap();
    assert_eq!(f.reason(), Some(Reason::DeclaredEffectsPending));
}
