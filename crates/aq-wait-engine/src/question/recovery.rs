//! Recovery plans over current, owner-verified checkpoint facts. The caller
//! must recheck the claim, decision and result under the action owner's guard.
//! A continuation request goes through normal admission, with the original
//! attempt history, spend and concurrency limits.
use super::{DecisionRevision, ResultLink, wire};
use uuid::Uuid;
use wire::Validate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pending,
    /// Approval already qualified by the decision owner's signoff policy.
    Approved,
    MoreWork,
    ChangesRequested,
}

#[derive(Clone, Copy, Debug)]
pub struct Decision<'a> {
    pub revision: DecisionRevision,
    pub attempt_id: Uuid,
    pub wait_id: Uuid,
    pub verdict: Verdict,
    pub binding: Binding<'a>,
}

#[derive(Clone, Copy, Debug)]
pub enum Binding<'a> {
    Exact(&'a ResultLink),
    Legacy {
        commit: &'a str,
        walkthrough_id: Uuid,
        ci_id: Uuid,
        /// The complete set of retained candidates for this checkpoint,
        /// excluding the current result if it is already supplied separately.
        candidates: &'a [Revision<'a>],
    },
    Unbound,
}

#[derive(Clone, Copy, Debug)]
pub enum Claim<'a> {
    Held {
        attempt_id: Uuid,
        parked: Option<&'a wire::ContinuationRef>,
    },
    /// The latest predecessor, with an owner-verified safe release and no holder.
    Released(Released),
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct Released {
    pub attempt_id: Uuid,
    pub release_id: Uuid,
    pub failure_id: Uuid,
    pub failed_at_ms: u64,
    /// The durable continuation request slot for this predecessor is occupied.
    pub continuation_requested: bool,
    /// Normal continuation admission has room under the current limits.
    pub admission_available: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Revision<'a> {
    pub link: &'a ResultLink,
    pub commit: &'a str,
    /// A verified, successful walkthrough receipt.
    pub walkthrough: Option<Receipt<'a>>,
    /// The current CI observation, if available.
    pub ci: Option<Ci<'a>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Receipt<'a> {
    pub id: Uuid,
    pub result: &'a ResultLink,
    pub commit: &'a str,
}

#[derive(Clone, Copy, Debug)]
pub struct Ci<'a> {
    pub receipt: Receipt<'a>,
    pub required_checks_passed: bool,
    pub checked_at_ms: u64,
    pub valid_until_ms: u64,
}

/// The evidence owner verified that this receipt resolves the named failure.
/// A new commit or a generic green check is insufficient to produce this fact.
#[derive(Clone, Copy, Debug)]
pub struct Resolution<'a> {
    pub receipt: Receipt<'a>,
    pub failure_id: Uuid,
    pub recorded_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fence {
    pub attempt_id: Uuid,
    pub decision: DecisionRevision,
    pub result: ResultLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    ClaimUnknown,
    AttemptChanged,
    DecisionPending,
    NoParkedQuestion,
    WalkthroughUnavailable,
    CiUnavailable,
    FailureUnresolved,
    ContinuationAlreadyRequested,
    AdmissionUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Review {
    /// Establish which result the decision reviewed.
    UnboundDecision,
    /// Review the current revision afresh.
    SupersededRevision,
    ChangesRequested,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Wait(Wait),
    Review {
        reason: Review,
        result: ResultLink,
    },
    GuardedSettlement {
        fence: Fence,
        walkthrough_id: Uuid,
        ci_id: Uuid,
    },
    WakeParked {
        fence: Fence,
        continuation: wire::ContinuationRef,
    },
    RequestContinuation {
        fence: Fence,
        release_id: Uuid,
        resolution_id: Uuid,
        /// The admission owner must persist at most one request under this
        /// key, even if concurrent evaluations present different receipts.
        operation_id: Uuid,
    },
}

pub fn evaluate(
    claim: Claim<'_>,
    decision: Decision<'_>,
    current: Revision<'_>,
    resolution: Option<Resolution<'_>>,
    now_ms: u64,
) -> Action {
    let review = |reason| Action::Review {
        reason,
        result: current.link.clone(),
    };
    let Some(reviewed) = decision.binding.resolve(current) else {
        return review(Review::UnboundDecision);
    };
    if reviewed != current.link {
        return review(Review::SupersededRevision);
    }
    let fence = Fence {
        attempt_id: decision.attempt_id,
        decision: decision.revision,
        result: current.link.clone(),
    };
    match (claim, decision.verdict) {
        (_, Verdict::ChangesRequested) => review(Review::ChangesRequested),
        (Claim::Unknown, _) => Action::Wait(Wait::ClaimUnknown),
        (Claim::Held { attempt_id, .. } | Claim::Released(Released { attempt_id, .. }), _)
            if attempt_id != decision.attempt_id =>
        {
            Action::Wait(Wait::AttemptChanged)
        }
        (Claim::Held { .. }, Verdict::Pending) => Action::Wait(Wait::DecisionPending),
        (Claim::Held { .. }, Verdict::Approved) => settlement(fence, current, now_ms),
        (Claim::Held { parked, .. }, Verdict::MoreWork) => match parked {
            Some(continuation)
                if continuation.wait.wait_id == decision.wait_id
                    && continuation.validate().is_ok() =>
            {
                Action::WakeParked {
                    fence,
                    continuation: continuation.clone(),
                }
            }
            _ => Action::Wait(Wait::NoParkedQuestion),
        },
        (Claim::Released(released), _) => {
            continuation(fence, released, current, resolution, now_ms)
        }
    }
}

impl<'a> Binding<'a> {
    fn resolve(self, current: Revision<'a>) -> Option<&'a ResultLink> {
        let Self::Legacy {
            commit,
            walkthrough_id,
            ci_id,
            candidates,
        } = self
        else {
            return match self {
                Self::Exact(link) if link.valid() => Some(link),
                _ => None,
            };
        };
        let mut matches = std::iter::once(current)
            .chain(candidates.iter().copied())
            .filter(|r| {
                r.commit == commit
                    && r.walkthrough
                        .is_some_and(|w| w.id == walkthrough_id && w.matches(*r))
                    && r.ci
                        .is_some_and(|ci| ci.receipt.id == ci_id && ci.receipt.matches(*r))
            })
            .map(|r| r.link);
        let first = matches.next()?;
        matches.all(|link| link == first).then_some(first)
    }
}

impl Receipt<'_> {
    fn matches(self, revision: Revision<'_>) -> bool {
        !self.id.is_nil()
            && self.result == revision.link
            && self.result.valid()
            && self.commit == revision.commit
            && matches!(self.commit.len(), 40 | 64)
            && self
                .commit
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

fn settlement(fence: Fence, current: Revision<'_>, now_ms: u64) -> Action {
    let Some(walkthrough) = current.walkthrough.filter(|w| w.matches(current)) else {
        return Action::Wait(Wait::WalkthroughUnavailable);
    };
    let Some(ci) = current.ci.filter(|ci| {
        ci.receipt.matches(current)
            && ci.required_checks_passed
            && ci.checked_at_ms > 0
            && ci.checked_at_ms <= now_ms
            && now_ms < ci.valid_until_ms
    }) else {
        return Action::Wait(Wait::CiUnavailable);
    };
    Action::GuardedSettlement {
        fence,
        walkthrough_id: walkthrough.id,
        ci_id: ci.receipt.id,
    }
}

fn continuation(
    fence: Fence,
    released: Released,
    current: Revision<'_>,
    resolution: Option<Resolution<'_>>,
    now_ms: u64,
) -> Action {
    if released.continuation_requested {
        return Action::Wait(Wait::ContinuationAlreadyRequested);
    }
    let Some(resolution) = resolution.filter(|r| {
        !released.release_id.is_nil()
            && !released.failure_id.is_nil()
            && r.failure_id == released.failure_id
            && r.receipt.matches(current)
            && released.failed_at_ms < r.recorded_at_ms
            && r.recorded_at_ms <= now_ms
    }) else {
        return Action::Wait(Wait::FailureUnresolved);
    };
    if !released.admission_available {
        return Action::Wait(Wait::AdmissionUnavailable);
    }
    Action::RequestContinuation {
        fence,
        release_id: released.release_id,
        resolution_id: resolution.receipt.id,
        operation_id: Uuid::new_v5(&released.attempt_id, b"checkpoint-recovery-continuation"),
    }
}

#[cfg(test)]
mod tests;
