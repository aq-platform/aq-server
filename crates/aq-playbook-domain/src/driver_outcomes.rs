//! Map retained bridge outcomes into their engine dispatch and recovery status.
use crate::{Error, Result, intent_store::MessageResult};
use aq_playbook_host::runner::DispatchResult;
use serde_json::Value;
#[derive(Debug, Clone)]
pub enum DecisionResult {
    Accepted { handle: String },
    Completed { outcome: String, output: Value },
    Cancelled,
}
pub fn host_error(error: aq_playbook_host::Error) -> Error {
    match error {
        aq_playbook_host::Error::Overloaded => Error::Overloaded,
        _ => Error::Unknown,
    }
}
/// `playbook.driver.recover`'s answer when the owner thread did not reconcile:
/// a typed refusal, never `Unknown` (503). Recovery writes nothing outside the
/// engine's own reconciliation, so a caller (the supervisor follow-through)
/// can record the refusal instead of replaying a 503 every pass.
pub fn recover_error(error: aq_playbook_host::Error) -> Error {
    use aq_playbook_host::Error as Host;
    match error {
        Host::Overloaded => Error::Overloaded,
        // The driver was stopped or its owner thread is gone: fenced.
        Host::Stopped | Host::Thread => Error::Fenced,
        // The owner did not answer within the driver's deadline.
        Host::Unknown => Error::DeadlineElapsed,
        Host::Invalid => Error::Invalid,
        Host::Engine(_) | Host::Stale(_) | Host::NotFound(_) => Error::Conflict,
    }
}
/// An engine answer to a new event or admission: an unknown outcome or a
/// storage failure is `Unknown` (left pending, delivered again); a refusal
/// is `Invalid` (held).
pub fn delivery_error(error: aq_playbook_host::Error) -> Error {
    match error {
        aq_playbook_host::Error::Overloaded => Error::Overloaded,
        aq_playbook_host::Error::Unknown | aq_playbook_host::Error::Stopped => Error::Unknown,
        _ => Error::Invalid,
    }
}
/// What a quantum deferred. Capacity defers new work without preventing
/// retained work from reaching its drain and tick; any other failure of one
/// stage is kept, one reason per stage, while the rest of the quantum runs.
///
/// `exhausted` names each stage refused for capacity (task 38ec75aa): the
/// quantum's `playbook_capacity_exhausted` then says what held it.
#[derive(Default)]
pub struct Partial {
    pub overloaded: bool,
    pub reasons: Vec<String>,
    pub exhausted: Vec<String>,
}
impl Partial {
    /// `what` was refused for capacity; the rest of the quantum goes on.
    pub fn overload(&mut self, what: &str) {
        self.overloaded = true;
        if !self.exhausted.iter().any(|stage| stage == what) {
            self.exhausted.push(what.to_string());
        }
    }
    /// `result` of the stage `what`, which ends the quantum when it failed;
    /// a capacity refusal is named first.
    pub fn stage<T>(&mut self, what: &str, result: Result<T>) -> Result<T> {
        if matches!(result, Err(Error::Overloaded)) {
            self.overload(what);
        }
        result
    }
    /// Why the quantum's capacity was exhausted, if it was: the stages
    /// refused for capacity, or the stage the quantum stopped at.
    pub fn capacity_reason<T>(&self, result: &Result<T>) -> Option<String> {
        let refused = matches!(result, Err(Error::Overloaded)) || self.overloaded;
        if !refused {
            return None;
        }
        if self.exhausted.is_empty() {
            return Some("a quantum stage stopped: playbook_capacity_exhausted".into());
        }
        Some(self.exhausted.join("; "))
    }
    pub fn reason<T>(&mut self, result: &Result<T>) -> Option<String> {
        let failure = result
            .as_ref()
            .err()
            .filter(|error| **error != Error::Overloaded);
        if self.reasons.is_empty()
            && let Some(error) = failure
        {
            self.reasons.push(format!("quantum failed: {error}"));
        }
        let reasons = self.reasons.join("; ");
        (!reasons.is_empty()).then_some(reasons)
    }
    pub fn defer<T>(&mut self, what: &str, result: Result<T>) {
        match result {
            Ok(_) => {}
            Err(Error::Overloaded) => self.overload(what),
            Err(error) => self.reasons.push(format!("{what}: {error}")),
        }
    }
}
/// An asynchronous host command's `accepted` outcome is its durable handle.
pub use crate::host_values::dispatch_result as host_result;
pub fn decision_dispatch(result: Result<DecisionResult>) -> DispatchResult {
    match result {
        Ok(DecisionResult::Accepted { handle }) => DispatchResult::Accepted { handle },
        Ok(DecisionResult::Completed { outcome, output }) => {
            DispatchResult::Completed { outcome, output }
        }
        Ok(DecisionResult::Cancelled) => DispatchResult::Rejected {
            reason: "cancelled before question admission".into(),
        },
        Err(Error::Unknown) => DispatchResult::Unknown {
            reason: "decision owner result unknown; retained lookup required".into(),
        },
        Err(e) => DispatchResult::Rejected {
            reason: e.to_string(),
        },
    }
}

pub fn message_result(result: MessageResult) -> DispatchResult {
    match result {
        MessageResult::Queued(receipt) => DispatchResult::Completed {
            outcome: "queued".into(),
            output: receipt,
        },
        MessageResult::Cancelled => DispatchResult::Rejected {
            reason: "cancelled before mailbox admission".into(),
        },
    }
}
pub fn message_dispatch(result: Result<MessageResult>) -> DispatchResult {
    match result {
        Ok(result) => message_result(result),
        Err(Error::Unknown) => DispatchResult::Unknown {
            reason: "mailbox admission outcome unknown; retained lookup required".into(),
        },
        Err(error) => DispatchResult::Rejected {
            reason: error.to_string(),
        },
    }
}

pub fn retained_dispatch<T>(
    retained: Result<Option<T>>,
    completed: impl FnOnce(T) -> DispatchResult,
    missing: &str,
) -> DispatchResult {
    match retained {
        Ok(Some(result)) => completed(result),
        _ => DispatchResult::Unknown {
            reason: missing.into(),
        },
    }
}

#[cfg(test)]
mod partial_tests {
    use super::*;
    #[test]
    fn a_capacity_refusal_names_its_stages_once_and_other_failures_stay_reasons() {
        let mut partial = Partial::default();
        assert_eq!(partial.capacity_reason(&Ok(())), None);
        partial.defer(
            "collecting decision events",
            Err::<(), _>(Error::Overloaded),
        );
        partial.defer(
            "collecting decision events",
            Err::<(), _>(Error::Overloaded),
        );
        partial.defer("ticking runs", Err::<(), _>(Error::Unknown));
        partial.overload("delivering events");
        let ended = partial.stage("ticking runs", Err::<(), _>(Error::Overloaded));
        assert_eq!(ended, Err(Error::Overloaded));
        assert!(partial.overloaded);
        assert_eq!(
            partial.capacity_reason(&Ok(())).as_deref(),
            Some("collecting decision events; delivering events; ticking runs")
        );
        assert_eq!(partial.reasons, ["ticking runs: playbook_storage_unknown"]);
        // A quantum that stopped for capacity before any stage recorded it.
        let early = Partial::default();
        let reason = early.capacity_reason::<()>(&Err(Error::Overloaded));
        assert!(reason.unwrap().contains("playbook_capacity_exhausted"));
    }
}

#[cfg(test)]
mod recover_error_tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse};

    #[test]
    fn driver_recovery_failures_are_typed_and_never_503() {
        use aq_playbook_host::Error as Host;
        for (error, code) in [
            (Host::Overloaded, "playbook_capacity_exhausted"),
            (Host::Stopped, "playbook_runtime_fenced"),
            (Host::Thread, "playbook_runtime_fenced"),
            (Host::Unknown, aq_playbook_host::HOST_DEADLINE_ELAPSED),
            (Host::Invalid, "playbook_invalid_request"),
            (Host::Engine("refused".into()), "playbook_identity_conflict"),
            (Host::Stale("old".into()), "playbook_identity_conflict"),
            (Host::NotFound("gone".into()), "playbook_identity_conflict"),
        ] {
            let mapped = recover_error(error);
            assert_eq!(mapped.to_string(), code);
            let status = mapped.into_response().status();
            assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{code}");
            assert!(status.is_client_error(), "{code}: {status}");
        }
    }
}
