//! Operator-safe account of why the host rejected, or recovery closed, a
//! command (task c7a1e3f0). The engine keeps the host's own reason private
//! (its inspection says only "Host detail omitted from public inspection"),
//! so the host classifies that reason itself. It records the class, a stable
//! code and the action an operator must take, and logs them. Only the exact
//! reason texts below are recognised. Any other text is `unclassified` and is
//! never echoed, so no task, session or payload data can reach a receipt or
//! a log line through this path.
use crate::FailureClass;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

/// The reason the server's host adapter gives the engine when a command's
/// outcome is not known (storage or a service did not answer in time).
pub const HOST_OUTCOME_UNKNOWN: &str = "host effect outcome unknown; retained lookup required";

/// What an operator does when the cause is transient: nothing at once. The
/// delivery workflow announces the result again after its decision repeat.
const WAIT: &str = "none: delivery announces the result again after the decision repeat \
     interval; if it recurs, check the server's database and graph gateway";
const REAUTHORIZE: &str = "renew the delivery source grant or restart the playbook runtime \
     owner, then let delivery announce the result again; the supervisor was notified";
const FIX_CONTRACT: &str = "compare the delivery playbook's command contract with the \
     server's host catalog and reinstall the playbook; the supervisor was notified";

/// The classified cause of one rejected or closed command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub class: FailureClass,
    /// Stable snake_case code; names no task, run or payload.
    pub code: &'static str,
    pub required_action: &'static str,
}

impl Rejection {
    const fn new(class: FailureClass, code: &'static str) -> Self {
        let required_action = match class {
            FailureClass::Timeout | FailureClass::Unavailable => WAIT,
            FailureClass::StaleAuthority => REAUTHORIZE,
            FailureClass::Permanent => FIX_CONTRACT,
        };
        Self {
            class,
            code,
            required_action,
        }
    }

    /// Waiting can help: the delivery workflow's own repeat recovers it.
    /// Otherwise the authority or the contract must change, and a
    /// supervisor is told (once per cause).
    pub fn recoverable(&self) -> bool {
        matches!(
            self.class,
            FailureClass::Timeout | FailureClass::Unavailable
        )
    }

    /// The `cause` object kept in the effect row's receipt.
    pub fn receipt(&self) -> Value {
        json!({
            "class": self.class.as_str(),
            "code": self.code,
            "required_action": self.required_action,
        })
    }

    /// The internal-work failure cause: one per command and code for an item.
    pub fn supervisor_cause(&self, command: &str) -> String {
        format!("playbook_command_refused:{command}:{}", self.code)
    }

    /// The supervisor's words: what failed and what to do. No data.
    pub fn supervisor_words(&self, command: &str) -> String {
        format!(
            "The delivery playbook's {command} command for this task was refused by the \
             server ({}, {}), so its delivery run was closed without an effect. Required \
             action: {}.",
            self.class.as_str(),
            self.code,
            self.required_action
        )
    }
}

/// Classifies the reason the engine holds for a command (`None` when the
/// host never answered, for example across a server restart).
pub fn classify(reason: Option<&str>) -> Rejection {
    use FailureClass::*;
    let Some(reason) = reason else {
        return Rejection::new(Unavailable, "no_host_answer");
    };
    let (class, code) = match reason {
        aq_playbook_host::HOST_DEADLINE_EXPIRED => (Timeout, "deadline_expired_at_host"),
        aq_playbook_host::HOST_DEADLINE_ELAPSED => (Timeout, "deadline_elapsed_at_host"),
        "command deadline expired before dispatch" => (Timeout, "deadline_expired_in_engine"),
        "operation deadline elapsed with unresolved external outcome" => {
            (Timeout, "operation_deadline_elapsed")
        }
        aq_playbook_host::DELIVERY_ADMISSION_EXPIRED => (Timeout, "expired_before_admission"),
        "playbook_scope_refused" => (StaleAuthority, "scope_refused"),
        "playbook_runtime_fenced" => (StaleAuthority, "runtime_fenced"),
        "authority revoked" => (StaleAuthority, "authority_blocked"),
        "grant binding refused" => (StaleAuthority, "grant_binding_refused"),
        "playbook_storage_unknown" => (Unavailable, "storage_unknown"),
        "playbook_capacity_exhausted" => (Unavailable, "capacity_exhausted"),
        HOST_OUTCOME_UNKNOWN => (Unavailable, "outcome_unknown"),
        "playbook_invalid_request" => (Permanent, "invalid_request"),
        "playbook_identity_conflict" => (Permanent, "identity_conflict"),
        "command returned invalid outcome/output; external effect requires reconciliation" => {
            (Permanent, "invalid_output")
        }
        _ => (Permanent, "unclassified"),
    };
    Rejection::new(class, code)
}

/// The rejection shown with an effect in run inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RejectionView {
    /// `timeout`, `stale_authority`, `unavailable` or `permanent`.
    pub class: String,
    pub code: String,
    pub required_action: String,
}

/// Reads the `cause` of a closed effect's receipt, if it is one this module
/// wrote: a known class, a snake_case code and a bounded action text.
pub fn view(receipt: &Value) -> Option<RejectionView> {
    let cause = receipt.get("cause")?;
    let class = cause["class"].as_str()?;
    let code = cause["code"].as_str()?;
    let action = cause["required_action"].as_str()?;
    let known = ["timeout", "stale_authority", "unavailable", "permanent"].contains(&class);
    let code_ok =
        (1..=64).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    let action_ok = (1..=512).contains(&action.len()) && !action.chars().any(char::is_control);
    (known && code_ok && action_ok).then(|| RejectionView {
        class: class.into(),
        code: code.into(),
        required_action: action.into(),
    })
}

/// Raises an unrecoverable closure on the internal work failure path (a
/// supervisor first, then the owner's attention), at most once per command
/// and code for the task (or, without one, the run): a delivery that keeps
/// being refused for the same cause does not raise it again. `Some` when
/// this call raised it.
pub async fn notify_supervisor(
    pool: &sqlx::PgPool,
    now_ms: i64,
    (intent, task, project): (
        &aq_playbook_host::runner::Intent,
        Option<uuid::Uuid>,
        uuid::Uuid,
    ),
    rejection: &Rejection,
) -> crate::Result<Option<uuid::Uuid>> {
    use aq_internal_work::{Affected, Purpose, Reason, store};
    let affected = match task {
        Some(task) => Affected {
            kind: "task".into(),
            id: task.to_string(),
            project_id: Some(project),
        },
        None => Affected {
            kind: "playbook_run".into(),
            id: intent.run.clone(),
            project_id: Some(project),
        },
    };
    let command = intent.command.name.as_str();
    let cause = rejection.supervisor_cause(command);
    let words = rejection.supervisor_words(command);
    let raised = store::Queue::at(pool, now_ms).record_failure(
        store::FailureCause {
            purpose: Purpose::PlaybookCall,
            affected: &affected,
            cause: &cause,
        },
        (Reason::NoCandidate, &words),
    );
    raised.await.map_err(|_| crate::Error::Unknown)
}

/// The recorded causes of the named intents that recovery closed, by intent.
pub async fn closed_causes(
    db: &mut sqlx::PgConnection,
    namespace: &crate::Namespace,
    intents: &[String],
) -> crate::Result<std::collections::BTreeMap<String, RejectionView>> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT intent_id,receipt FROM playbook_effects WHERE namespace_id=$1 AND generation=$2 \
         AND intent_id=ANY($3) AND status='expired'",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(intents)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(intent, receipt)| Some((intent, view(&receipt)?)))
        .collect())
}

/// The view of a rejection the host answered directly (no closure row yet).
pub fn view_of(rejection: &Rejection) -> RejectionView {
    RejectionView {
        class: rejection.class.as_str().into(),
        code: rejection.code.into(),
        required_action: rejection.required_action.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    /// Every reason the server's host adapter or the engine gives has one
    /// class, and a deadline is never reported as stale authority.
    #[test]
    fn every_host_and_engine_reason_has_one_class() {
        let errors = [
            Error::Invalid,
            Error::Forbidden,
            Error::DeadlineExpired,
            Error::DeadlineElapsed,
            Error::Conflict,
            Error::Overloaded,
            Error::Fenced,
            Error::Unknown,
        ];
        for error in errors {
            let rejection = classify(Some(&error.to_string()));
            assert_eq!(rejection.class, error.class(), "{error}");
            assert_ne!(rejection.code, "unclassified", "{error}");
        }
        let engine = [
            (
                "command deadline expired before dispatch",
                FailureClass::Timeout,
            ),
            (
                "operation deadline elapsed with unresolved external outcome",
                FailureClass::Timeout,
            ),
            ("authority revoked", FailureClass::StaleAuthority),
            ("grant binding refused", FailureClass::StaleAuthority),
            (HOST_OUTCOME_UNKNOWN, FailureClass::Unavailable),
            (
                aq_playbook_host::DELIVERY_ADMISSION_EXPIRED,
                FailureClass::Timeout,
            ),
        ];
        for (reason, class) in engine {
            assert_eq!(classify(Some(reason)).class, class, "{reason}");
        }
        // No answer at all (a dispatch the previous server boot never
        // answered) is transient, not a refusal.
        let lost = classify(None);
        assert_eq!(
            (lost.class, lost.code),
            (FailureClass::Unavailable, "no_host_answer")
        );
        assert!(lost.recoverable());
    }

    /// An unknown reason is never echoed into a receipt or a log field.
    #[test]
    fn an_unknown_reason_is_unclassified_and_not_echoed() {
        let secret = "session sk-canary task body";
        let rejection = classify(Some(secret));
        assert_eq!(
            (rejection.class, rejection.code),
            (FailureClass::Permanent, "unclassified")
        );
        let receipt = json!({"reason": "x", "cause": rejection.receipt()}).to_string();
        assert!(!receipt.contains("canary"));
        assert!(!rejection.supervisor_words("work.read").contains("canary"));
        assert!(!rejection.recoverable());
    }

    /// Transient causes wait for the delivery repeat; authority and contract
    /// causes need an operator and notify a supervisor once per cause.
    #[test]
    fn required_actions_follow_the_class() {
        let wait = classify(Some(HOST_OUTCOME_UNKNOWN));
        assert!(wait.recoverable() && wait.required_action.starts_with("none:"));
        let stale = classify(Some("playbook_scope_refused"));
        assert!(!stale.recoverable() && stale.required_action.contains("grant"));
        assert_eq!(
            stale.supervisor_cause("work.read"),
            "playbook_command_refused:work.read:scope_refused"
        );
        let permanent = classify(Some("playbook_invalid_request"));
        assert!(!permanent.recoverable() && permanent.required_action.contains("contract"));
    }

    /// The inspection view reads back exactly what the closure wrote and
    /// nothing a forged or legacy receipt carries.
    #[test]
    fn the_view_reads_only_a_well_formed_cause() {
        let rejection = classify(Some("playbook_runtime_fenced"));
        let receipt = json!({"reason": aq_playbook_host::DELIVERY_ADMISSION_EXPIRED,
            "cause": rejection.receipt()});
        assert_eq!(view(&receipt), Some(view_of(&rejection)));
        // A legacy closure row has no cause.
        assert_eq!(view(&json!({"reason": "x"})), None);
        for forged in [
            json!({"class": "secret", "code": "c", "required_action": "a"}),
            json!({"class": "timeout", "code": "Has Spaces", "required_action": "a"}),
            json!({"class": "timeout", "code": "c", "required_action": "line\nbreak"}),
            json!({"class": "timeout", "code": "c", "required_action": "a".repeat(513)}),
        ] {
            assert_eq!(view(&json!({"cause": forged})), None);
        }
    }
}
