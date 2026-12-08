use super::*;

const ATTEMPT: Uuid = Uuid::from_u128(1);
const WAIT_ID: Uuid = Uuid::from_u128(2);
const WALKTHROUGH: Uuid = Uuid::from_u128(3);
const CI: Uuid = Uuid::from_u128(4);
const FAILURE: Uuid = Uuid::from_u128(5);
const RELEASE: Uuid = Uuid::from_u128(6);
const RESOLUTION: Uuid = Uuid::from_u128(7);
const NOW: u64 = 300;
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_COMMIT: &str = "abcdef0123456789abcdef0123456789abcdef01";

fn link(digit: &str) -> ResultLink {
    ResultLink {
        result_id: Uuid::from_u128(8),
        revision: digit.repeat(64),
    }
}

fn receipt(id: Uuid, result: &ResultLink) -> Receipt<'_> {
    Receipt {
        id,
        result,
        commit: COMMIT,
    }
}

fn revision(link: &ResultLink) -> Revision<'_> {
    Revision {
        link,
        commit: COMMIT,
        walkthrough: Some(receipt(WALKTHROUGH, link)),
        ci: Some(Ci {
            receipt: receipt(CI, link),
            required_checks_passed: true,
            checked_at_ms: NOW - 10,
            valid_until_ms: NOW + 10,
        }),
    }
}

fn decision(result: &ResultLink) -> Decision<'_> {
    Decision {
        revision: DecisionRevision::new(Uuid::from_u128(9), 2),
        attempt_id: ATTEMPT,
        wait_id: WAIT_ID,
        verdict: Verdict::Approved,
        binding: Binding::Exact(result),
    }
}

fn fence(result: &ResultLink) -> Fence {
    Fence {
        attempt_id: ATTEMPT,
        decision: decision(result).revision,
        result: result.clone(),
    }
}

fn held(parked: Option<&wire::ContinuationRef>) -> Claim<'_> {
    Claim::Held {
        attempt_id: ATTEMPT,
        parked,
    }
}

#[test]
fn routes_current_claim_and_decision() {
    let result = link("a");
    let replaced = link("b");
    let current = revision(&result);
    let approved = decision(&result);
    let more_work = Decision {
        verdict: Verdict::MoreWork,
        ..approved
    };
    let parked = wire::ContinuationRef {
        continuation_id: Uuid::from_u128(10),
        generation: 2,
        wait: wire::WaitRef {
            wait_id: WAIT_ID,
            generation: 1,
            predicate_digest: wire::Digest::of(b"checkpoint question"),
        },
    };
    let other_wait = wire::ContinuationRef {
        wait: wire::WaitRef {
            wait_id: Uuid::from_u128(11),
            ..parked.wait.clone()
        },
        ..parked.clone()
    };
    let invalid_park = wire::ContinuationRef {
        generation: 0,
        ..parked.clone()
    };
    let replacement = Claim::Held {
        attempt_id: Uuid::from_u128(12),
        parked: None,
    };
    for (name, claim, decision, expected) in [
        (
            "unknown release status",
            Claim::Unknown,
            approved,
            Action::Wait(Wait::ClaimUnknown),
        ),
        (
            "the replacement holds the claim",
            replacement,
            approved,
            Action::Wait(Wait::AttemptChanged),
        ),
        (
            "the replacement's superseding revision needs its own review",
            replacement,
            Decision {
                binding: Binding::Exact(&replaced),
                ..approved
            },
            Action::Review {
                reason: Review::SupersededRevision,
                result: result.clone(),
            },
        ),
        (
            "waiting for a decision",
            held(Some(&parked)),
            Decision {
                verdict: Verdict::Pending,
                ..approved
            },
            Action::Wait(Wait::DecisionPending),
        ),
        (
            "qualified approval",
            held(None),
            approved,
            Action::GuardedSettlement {
                fence: fence(&result),
                walkthrough_id: WALKTHROUGH,
                ci_id: CI,
            },
        ),
        (
            "more work on the parked question",
            held(Some(&parked)),
            more_work,
            Action::WakeParked {
                fence: fence(&result),
                continuation: parked.clone(),
            },
        ),
        (
            "no parked continuation",
            held(None),
            more_work,
            Action::Wait(Wait::NoParkedQuestion),
        ),
        (
            "parked on another question",
            held(Some(&other_wait)),
            more_work,
            Action::Wait(Wait::NoParkedQuestion),
        ),
        (
            "invalid continuation",
            held(Some(&invalid_park)),
            more_work,
            Action::Wait(Wait::NoParkedQuestion),
        ),
        (
            "requested changes on the current revision",
            held(Some(&parked)),
            Decision {
                verdict: Verdict::ChangesRequested,
                ..approved
            },
            Action::Review {
                reason: Review::ChangesRequested,
                result: result.clone(),
            },
        ),
        (
            "review a superseding revision even if the old decision requested changes",
            held(Some(&parked)),
            Decision {
                verdict: Verdict::ChangesRequested,
                binding: Binding::Exact(&replaced),
                ..approved
            },
            Action::Review {
                reason: Review::SupersededRevision,
                result: result.clone(),
            },
        ),
        (
            "an unbound answer needs review",
            held(None),
            Decision {
                binding: Binding::Unbound,
                ..approved
            },
            Action::Review {
                reason: Review::UnboundDecision,
                result: result.clone(),
            },
        ),
    ] {
        assert_eq!(
            evaluate(claim, decision, current, None, NOW),
            expected,
            "{name}"
        );
    }
}

#[test]
fn settlement_requires_current_walkthrough_and_passing_ci() {
    let result = link("a");
    let old = link("b");
    let current = revision(&result);
    let ci = current.ci.unwrap();
    for (name, current, now, expected) in [
        (
            "missing walkthrough",
            Revision {
                walkthrough: None,
                ..current
            },
            NOW,
            Wait::WalkthroughUnavailable,
        ),
        (
            "older walkthrough",
            Revision {
                walkthrough: Some(receipt(WALKTHROUGH, &old)),
                ..current
            },
            NOW,
            Wait::WalkthroughUnavailable,
        ),
        (
            "missing CI",
            Revision {
                ci: None,
                ..current
            },
            NOW,
            Wait::CiUnavailable,
        ),
        ("stale CI", current, ci.valid_until_ms, Wait::CiUnavailable),
        (
            "future CI",
            current,
            ci.checked_at_ms - 1,
            Wait::CiUnavailable,
        ),
        (
            "failing or incomplete checks",
            Revision {
                ci: Some(Ci {
                    required_checks_passed: false,
                    ..ci
                }),
                ..current
            },
            NOW,
            Wait::CiUnavailable,
        ),
        (
            "CI on another revision of the same commit",
            Revision {
                ci: Some(Ci {
                    receipt: receipt(CI, &old),
                    ..ci
                }),
                ..current
            },
            NOW,
            Wait::CiUnavailable,
        ),
        (
            "CI on another commit",
            Revision {
                ci: Some(Ci {
                    receipt: Receipt {
                        commit: OTHER_COMMIT,
                        ..ci.receipt
                    },
                    ..ci
                }),
                ..current
            },
            NOW,
            Wait::CiUnavailable,
        ),
    ] {
        assert_eq!(
            evaluate(held(None), decision(&result), current, None, now),
            Action::Wait(expected),
            "{name}"
        );
    }
}

#[test]
fn legacy_decisions_require_one_result_with_all_recorded_evidence() {
    let result = link("a");
    let old = link("b");
    let current = revision(&result);
    let older = revision(&old);
    let duplicate = [current];
    let ambiguous = [older];
    let historical = [Revision {
        ci: Some(Ci {
            receipt: receipt(Uuid::from_u128(13), &old),
            ..older.ci.unwrap()
        }),
        ..older
    }];
    let settlement = Action::GuardedSettlement {
        fence: fence(&result),
        walkthrough_id: WALKTHROUGH,
        ci_id: CI,
    };
    let unbound = Action::Review {
        reason: Review::UnboundDecision,
        result: result.clone(),
    };
    for (name, candidates, commit, walkthrough_id, ci_id, expected) in [
        (
            "exact record",
            &[][..],
            COMMIT,
            WALKTHROUGH,
            CI,
            settlement.clone(),
        ),
        (
            "duplicate record of the same result",
            &duplicate[..],
            COMMIT,
            WALKTHROUGH,
            CI,
            settlement,
        ),
        (
            "same evidence on multiple revisions",
            &ambiguous[..],
            COMMIT,
            WALKTHROUGH,
            CI,
            unbound.clone(),
        ),
        (
            "wrong commit",
            &[][..],
            OTHER_COMMIT,
            WALKTHROUGH,
            CI,
            unbound.clone(),
        ),
        (
            "missing recorded walkthrough",
            &[][..],
            COMMIT,
            Uuid::nil(),
            CI,
            unbound.clone(),
        ),
        (
            "missing recorded CI",
            &[][..],
            COMMIT,
            WALKTHROUGH,
            Uuid::nil(),
            unbound,
        ),
        (
            "approval identifies only a superseded revision",
            &historical[..],
            COMMIT,
            WALKTHROUGH,
            Uuid::from_u128(13),
            Action::Review {
                reason: Review::SupersededRevision,
                result: result.clone(),
            },
        ),
    ] {
        let decision = Decision {
            binding: Binding::Legacy {
                commit,
                walkthrough_id,
                ci_id,
                candidates,
            },
            ..decision(&result)
        };
        assert_eq!(
            evaluate(held(None), decision, current, None, NOW),
            expected,
            "{name}"
        );
    }
}

#[test]
fn released_predecessor_requires_fresh_resolution_and_normal_admission() {
    let result = link("a");
    let previous = link("b");
    let current = revision(&result);
    let decision = decision(&result);
    let released = Released {
        attempt_id: ATTEMPT,
        release_id: RELEASE,
        failure_id: FAILURE,
        failed_at_ms: NOW - 100,
        continuation_requested: false,
        admission_available: true,
    };
    let resolution = Resolution {
        receipt: receipt(RESOLUTION, &result),
        failure_id: FAILURE,
        recorded_at_ms: NOW - 5,
    };
    for (name, claim, evidence, expected) in [
        (
            "approval and green CI alone",
            released,
            None,
            Wait::FailureUnresolved,
        ),
        (
            "unrelated commit",
            released,
            Some(Resolution {
                receipt: Receipt {
                    commit: OTHER_COMMIT,
                    ..resolution.receipt
                },
                ..resolution
            }),
            Wait::FailureUnresolved,
        ),
        (
            "same commit on a different result revision",
            released,
            Some(Resolution {
                receipt: receipt(RESOLUTION, &previous),
                ..resolution
            }),
            Wait::FailureUnresolved,
        ),
        (
            "another failure",
            released,
            Some(Resolution {
                failure_id: Uuid::from_u128(14),
                ..resolution
            }),
            Wait::FailureUnresolved,
        ),
        (
            "receipt predates failure",
            released,
            Some(Resolution {
                recorded_at_ms: released.failed_at_ms - 1,
                ..resolution
            }),
            Wait::FailureUnresolved,
        ),
        (
            "future receipt",
            released,
            Some(Resolution {
                recorded_at_ms: NOW + 1,
                ..resolution
            }),
            Wait::FailureUnresolved,
        ),
        (
            "release is not verified",
            Released {
                release_id: Uuid::nil(),
                ..released
            },
            Some(resolution),
            Wait::FailureUnresolved,
        ),
        (
            "another predecessor is current",
            Released {
                attempt_id: Uuid::from_u128(15),
                ..released
            },
            Some(resolution),
            Wait::AttemptChanged,
        ),
        (
            "the admission limits refuse the continuation",
            Released {
                admission_available: false,
                ..released
            },
            Some(resolution),
            Wait::AdmissionUnavailable,
        ),
        (
            "the request already occupies the predecessor slot",
            Released {
                continuation_requested: true,
                ..released
            },
            Some(resolution),
            Wait::ContinuationAlreadyRequested,
        ),
    ] {
        assert_eq!(
            evaluate(Claim::Released(claim), decision, current, evidence, NOW),
            Action::Wait(expected),
            "{name}"
        );
    }

    let claim = Claim::Released(released);
    assert_eq!(
        evaluate(
            claim,
            Decision {
                verdict: Verdict::Pending,
                ..decision
            },
            current,
            Some(resolution),
            NOW,
        ),
        Action::Wait(Wait::DecisionPending),
        "a resolved attempt failure cannot answer the owner's pending checkpoint",
    );
    let expected = Action::RequestContinuation {
        fence: fence(&result),
        release_id: RELEASE,
        resolution_id: RESOLUTION,
        operation_id: Uuid::new_v5(&ATTEMPT, b"checkpoint-recovery-continuation"),
    };
    for now in [NOW, NOW + 1, NOW + 10_000] {
        assert_eq!(
            evaluate(claim, decision, current, Some(resolution), now),
            expected
        );
    }
    let mut duplicate = resolution;
    duplicate.receipt.id = Uuid::from_u128(16);
    let Action::RequestContinuation { operation_id, .. } =
        evaluate(claim, decision, current, Some(duplicate), NOW)
    else {
        panic!("a second resolution should address the same continuation slot");
    };
    assert!(
        matches!(expected, Action::RequestContinuation { operation_id: first, .. } if first == operation_id)
    );
}
