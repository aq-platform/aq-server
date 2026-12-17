//! Why a run or one of its candidates failed, in one word the run record
//! carries next to `reason` (`diagnostic`). The reason says what the queue
//! did (`deadline_exceeded` moves on to the next candidate, for example);
//! the diagnostic says what actually happened. A candidate stopped at its
//! budget, a candidate whose native never started, and a run no candidate
//! was eligible for are three different faults.
use crate::{Attempt, Reason, store::Row};
use serde::Serialize;

/// The failure details of a candidate that could not be launched. Runners
/// use these constants, so that [`Diagnostic::LaunchFailure`] is told from
/// them.
pub mod launch {
    /// The host has no runner for the candidate's harness.
    pub const NO_RUNNER: &str = "no runner for this harness on this host";
    /// The run's directories, files or login could not be set up.
    pub const NOT_PREPARED: &str = "native run could not be prepared";
    /// The native process could not be spawned.
    pub const NOT_STARTED: &str = "native run could not start";
    /// The harness's login file could not be read or used.
    pub const LOGIN_UNUSABLE: &str = "login file unusable";
    /// Codex's sandbox does not work on this host.
    pub const SANDBOX_CANNOT_START: &str = "codex sandbox cannot start on this host";

    /// Every detail above.
    pub const ALL: [&str; 5] = [
        NO_RUNNER,
        NOT_PREPARED,
        NOT_STARTED,
        LOGIN_UNUSABLE,
        SANDBOX_CANNOT_START,
    ];
}

/// What happened to a failed run, or to one candidate of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Diagnostic {
    /// The candidate ran and was stopped at the end of its budget, or its
    /// runner stopped reporting.
    CandidateTimeout,
    /// The candidate's native was never started: no runner for its harness,
    /// an unusable login, or a native that could not be prepared or spawned.
    LaunchFailure,
    /// The candidate ran and failed otherwise: a provider error, an
    /// unavailable login, or an answer of the wrong shape.
    CandidateError,
    /// The candidate was passed over while its login was busy.
    LoginBusy,
    /// The task deadline passed before a candidate could run: while the task
    /// was queued, or before the claimed candidate started.
    DeadlinePassed,
    /// No candidate was eligible: Settings resolve the purpose to none.
    NoEligibleCandidate,
    /// The server recorded the failure itself (a task left unrouted, spec
    /// 0011 §4 W6) for a supervisor and the owner; no model was asked.
    RecordedFailure,
}

impl Attempt {
    /// What happened to this candidate; `None` for the one that answered.
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        Some(match self.reason? {
            Reason::DeadlineExceeded if self.detail == crate::DEADLINE_PASSED => {
                Diagnostic::DeadlinePassed
            }
            Reason::DeadlineExceeded => Diagnostic::CandidateTimeout,
            Reason::LoginBusy => Diagnostic::LoginBusy,
            Reason::NoCandidate => Diagnostic::NoEligibleCandidate,
            Reason::ProviderError | Reason::ProviderUnavailable
                if launch::ALL.contains(&self.detail.as_str()) =>
            {
                Diagnostic::LaunchFailure
            }
            _ => Diagnostic::CandidateError,
        })
    }
}

impl Row {
    /// What happened to a failed run; `None` while it is not failed. A run
    /// the server recorded has no candidate and its deadline is its creation
    /// ([`crate::store::Queue::record_failure`]); a run no candidate was
    /// eligible for has none either but was given a deadline. Otherwise the
    /// candidate that ended the run says it, unless none ran.
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        if self.status != "failed" {
            return None;
        }
        if self.candidates.is_empty() {
            return Some(match self.deadline_at_ms == self.created_at_ms {
                true => Diagnostic::RecordedFailure,
                false => Diagnostic::NoEligibleCandidate,
            });
        }
        // A task whose deadline passed while queued has no attempt for it
        // (`attempts` ends with the candidates it went through before).
        let queued = self.detail.as_deref() == Some(crate::store::QUEUED_PAST_DEADLINE);
        match self.attempts.last() {
            Some(attempt) if !queued => attempt.diagnostic(),
            _ => Some(Diagnostic::DeadlinePassed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Way;

    fn attempt(reason: Option<Reason>, detail: &str) -> Attempt {
        Attempt {
            provider: "anthropic".into(),
            model: "m".into(),
            way: Way::Login,
            reason,
            detail: detail.into(),
            elapsed_ms: 240,
        }
    }

    #[test]
    fn attempts_tell_a_timeout_from_a_launch_failure() {
        use Diagnostic::*;
        for (reason, detail, expected) in [
            (None, "", None),
            (
                Some(Reason::DeadlineExceeded),
                "claude did not answer within 234 ms",
                Some(CandidateTimeout),
            ),
            (
                Some(Reason::DeadlineExceeded),
                "runner did not report",
                Some(CandidateTimeout),
            ),
            (
                Some(Reason::DeadlineExceeded),
                crate::DEADLINE_PASSED,
                Some(DeadlinePassed),
            ),
            (
                Some(Reason::ProviderError),
                launch::NOT_STARTED,
                Some(LaunchFailure),
            ),
            (
                Some(Reason::ProviderUnavailable),
                launch::NO_RUNNER,
                Some(LaunchFailure),
            ),
            (
                Some(Reason::ProviderUnavailable),
                launch::LOGIN_UNUSABLE,
                Some(LaunchFailure),
            ),
            (
                Some(Reason::ProviderUnavailable),
                "usage limit reached",
                Some(CandidateError),
            ),
            (
                Some(Reason::InvalidOutput),
                "not one of the choices",
                Some(CandidateError),
            ),
            (Some(Reason::LoginBusy), "codex login busy", Some(LoginBusy)),
        ] {
            assert_eq!(attempt(reason, detail).diagnostic(), expected, "{detail}");
        }
    }

    fn row(candidates: usize, attempts: Vec<Attempt>, detail: &str, deadline_ms: i64) -> Row {
        let affected = crate::Affected {
            kind: "task".into(),
            id: "5eab3daa".into(),
            project_id: None,
        };
        let cause = crate::store::FailureCause {
            purpose: crate::Purpose::RoutingClassification,
            affected: &affected,
            cause: "unrouted@4",
        };
        let candidate = crate::Candidate {
            provider: "anthropic".into(),
            model: "m".into(),
            reasoning: None,
            harness: Some("claude".into()),
            way: Way::Login,
            credential_index: 0,
        };
        Row {
            id: uuid::Uuid::nil(),
            purpose: crate::Purpose::RoutingClassification,
            workspace_kind: "none".into(),
            request: cause.request(detail),
            candidates: vec![candidate; candidates],
            candidate_index: 0,
            status: "failed".into(),
            blocking: false,
            runner: None,
            claimed_at_ms: None,
            deadline_at_ms: 1_000 + deadline_ms,
            created_at_ms: 1_000,
            finished_at_ms: Some(1_000 + deadline_ms),
            attempts,
            answer: None,
            usage: None,
            reason: Some(Reason::DeadlineExceeded),
            detail: Some(detail.into()),
            affected_kind: affected.kind.clone(),
            affected_id: affected.id.clone(),
            project_id: None,
            escalate: true,
            escalation: "supervisor".into(),
            supervisor_attempts: 0,
            diagnosis: None,
            retry_of: None,
            escalated_at_ms: None,
        }
    }

    /// The four runs of 2026-12-06 told apart: the three with no candidate
    /// were failures the server recorded for tasks left unrouted, the
    /// fourth a retry whose candidates were stopped at their budget.
    #[test]
    fn runs_tell_a_recorded_failure_from_no_candidate_and_a_timeout() {
        use Diagnostic::*;
        let unrouted = "This task has been ready for more than 10 minutes and has no route.";
        assert_eq!(
            row(0, vec![], unrouted, 0).diagnostic(),
            Some(RecordedFailure)
        );
        let none = "no candidate is configured for this purpose";
        assert_eq!(
            row(0, vec![], none, 1_000).diagnostic(),
            Some(NoEligibleCandidate)
        );
        let timeouts = vec![
            attempt(
                Some(Reason::DeadlineExceeded),
                "claude did not answer within 241 ms",
            ),
            attempt(
                Some(Reason::DeadlineExceeded),
                "codex did not answer within 21 ms",
            ),
        ];
        let detail = "codex did not answer within 21 ms";
        assert_eq!(
            row(2, timeouts, detail, 1_000).diagnostic(),
            Some(CandidateTimeout)
        );
        let launch = vec![attempt(Some(Reason::ProviderError), launch::NOT_STARTED)];
        assert_eq!(
            row(1, launch, launch::NOT_STARTED, 1_000).diagnostic(),
            Some(LaunchFailure)
        );
        let queued = crate::store::QUEUED_PAST_DEADLINE;
        let busy = vec![attempt(Some(Reason::LoginBusy), "codex login busy")];
        assert_eq!(
            row(2, busy, queued, 1_000).diagnostic(),
            Some(DeadlinePassed)
        );
        assert_eq!(
            row(2, vec![], queued, 1_000).diagnostic(),
            Some(DeadlinePassed)
        );
        // The supervisor is told which it is.
        let notice = crate::notice::supervisor(&row(0, vec![], unrouted, 0));
        assert!(notice.contains("Diagnostic: recorded_failure"), "{notice}");
        assert!(notice.contains("no model was asked"), "{notice}");
        let answered = Row {
            status: "answered".into(),
            ..row(1, vec![attempt(None, "")], "", 1_000)
        };
        assert_eq!(answered.diagnostic(), None);
    }
}
