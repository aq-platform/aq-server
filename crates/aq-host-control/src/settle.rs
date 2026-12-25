//! How the server turns a host receipt, or the lack of one, into an outcome.
use crate::protocol::{ErrorCode, Kind, Outcome, Receipt};
use crate::rollout::RolloutFailure;

/// Where an operation stands. `Requested` is the only state with no outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Requested,
    Succeeded,
    Failed,
    RolledBack,
    TimedOut,
    Refused,
}
impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
            Self::TimedOut => "timed_out",
            Self::Refused => "refused",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Requested,
            Self::Succeeded,
            Self::Failed,
            Self::RolledBack,
            Self::TimedOut,
            Self::Refused,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    pub state: State,
    pub error: Option<ErrorCode>,
    pub detail: String,
    /// A failed supervisor rollout's probe and log tail, checked and redacted again.
    pub rollout: Option<RolloutFailure>,
}

/// The outcome a receipt gives the operation. A deploy that reports success
/// must name the commit it was asked for: a receipt that does not is a failure,
/// so the deployed commit is never recorded from a receipt for something else.
pub fn from_receipt(kind: Kind, commit: Option<&str>, receipt: &Receipt) -> Settlement {
    let detail = receipt.detail.clone();
    let rollout = receipt.rollout.as_ref().map(RolloutFailure::sanitized);
    match receipt.outcome {
        Outcome::Succeeded if kind == Kind::Deploy && receipt.commit.as_deref() != commit => {
            Settlement {
                state: State::Failed,
                error: Some(ErrorCode::ActivationFailed),
                detail: "the host reported success for another commit".into(),
                rollout: None,
            }
        }
        Outcome::Succeeded => Settlement {
            state: State::Succeeded,
            error: None,
            detail,
            rollout: None,
        },
        Outcome::Failed => Settlement {
            state: State::Failed,
            error: receipt.error,
            detail,
            rollout,
        },
        Outcome::RolledBack => Settlement {
            state: State::RolledBack,
            error: receipt.error,
            detail,
            rollout,
        },
    }
}

/// The outcome of an operation whose deadline passed with no receipt.
pub fn timed_out() -> Settlement {
    Settlement {
        state: State::TimedOut,
        error: Some(ErrorCode::HostTimeout),
        detail: "the host wrote no receipt before the deadline".into(),
        rollout: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{REQUEST_SCHEMA, Request};
    use uuid::Uuid;

    const NEW: &str = "1111111111111111111111111111111111111111";

    fn receipt(outcome: Outcome, error: Option<ErrorCode>, commit: Option<&str>) -> Receipt {
        let request = Request {
            schema: REQUEST_SCHEMA.into(),
            operation_id: Uuid::nil(),
            kind: Kind::Deploy,
            commit: None,
            previous_commit: None,
            health_timeout_secs: 1,
            requested_at_ms: 0,
            expires_at_ms: 1,
            reason: String::new(),
            worker: None,
        };
        Receipt {
            commit: commit.map(str::to_string),
            detail: "seen".into(),
            ..Receipt::new(&request, outcome, error)
        }
    }

    #[test]
    fn each_outcome_maps_to_its_state_and_keeps_the_typed_error() {
        let ok = from_receipt(
            Kind::Deploy,
            Some(NEW),
            &receipt(Outcome::Succeeded, None, Some(NEW)),
        );
        assert_eq!((ok.state, ok.error), (State::Succeeded, None));
        let restart = from_receipt(
            Kind::Restart,
            None,
            &receipt(Outcome::Succeeded, None, None),
        );
        assert_eq!(restart.state, State::Succeeded);
        let back = from_receipt(
            Kind::Deploy,
            Some(NEW),
            &receipt(
                Outcome::RolledBack,
                Some(ErrorCode::HealthCheckFailed),
                Some("2".repeat(40).as_str()),
            ),
        );
        assert_eq!(
            (back.state, back.error, back.detail.as_str()),
            (
                State::RolledBack,
                Some(ErrorCode::HealthCheckFailed),
                "seen"
            )
        );
        let failed = from_receipt(
            Kind::Deploy,
            Some(NEW),
            &receipt(Outcome::Failed, Some(ErrorCode::BuildFailed), None),
        );
        assert_eq!(
            (failed.state, failed.error),
            (State::Failed, Some(ErrorCode::BuildFailed))
        );
    }

    #[test]
    fn a_deploy_success_for_another_commit_is_not_a_success() {
        let other = "2".repeat(40);
        for commit in [Some(other.as_str()), None] {
            let s = from_receipt(
                Kind::Deploy,
                Some(NEW),
                &receipt(Outcome::Succeeded, None, commit),
            );
            assert_eq!(
                (s.state, s.error),
                (State::Failed, Some(ErrorCode::ActivationFailed))
            );
        }
    }

    #[test]
    fn states_round_trip_and_a_missing_receipt_is_a_typed_timeout() {
        for state in [
            State::Requested,
            State::Succeeded,
            State::Failed,
            State::RolledBack,
            State::TimedOut,
            State::Refused,
        ] {
            assert_eq!(State::parse(state.as_str()), Some(state));
        }
        let t = timed_out();
        assert_eq!(
            (t.state, t.error),
            (State::TimedOut, Some(ErrorCode::HostTimeout))
        );
    }
}
