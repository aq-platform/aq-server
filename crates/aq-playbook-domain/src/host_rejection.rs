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

    /// Only the catalog command and classified fields belong on a decision.
    pub fn detail(&self, command: &str) -> String {
        format!(
            "command={command} class={} code={}",
            self.class.as_str(),
            self.code
        )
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
        "playbook_publication_held" => {
            return Rejection {
                class: Permanent,
                code: "publication_held",
                required_action: "inspect result.publication.show and authorize redispatch after resolving the original refusal",
            };
        }
        "command returned invalid outcome/output; external effect requires reconciliation" => {
            (Permanent, "invalid_output")
        }
        other => match ReadStep::of_reason(other) {
            Some(step) => return step.rejection(),
            None => (Permanent, "unclassified"),
        },
    };
    Rejection::new(class, code)
}

/// What an operator does about a delivery `work.read` that failed at the
/// same host step on consecutive delivery runs for one task.
const READ_STEP_ACTION: &str = "the delivery read of this task fails at the named host step on \
     every run, so waiting does not help: find the server log line 'delivery work.read failed \
     at a host step' for this task, fix that step's data or service, then let delivery announce \
     the result again; the supervisor was notified";

/// The step of the server's delivery `work.read` that could not answer
/// (task 89baa3bb). A step that fails with no known outcome on consecutive
/// delivery runs of one task is refused with [`ReadStep::reason`], so the
/// refusal and the supervisor's finding name the step instead of an
/// `outcome_unknown` that recurs at every repeat interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStep {
    /// Where the task is: its latest result, project and binding.
    Locate,
    /// The task's Graph node.
    GraphNode,
    /// The task's charged failures and ended attempts.
    Attempts,
    /// The task's input: its dependencies and recorded input.
    Input,
    /// The facts of the latest result (pull request, checks, report).
    ResultFacts,
    /// The latest result's conclusion (its final-message comment).
    Conclusion,
    /// The project's environments (catalog 2.5.0).
    Environments,
    /// The project facts a scoped playbook asked for.
    ProjectFacts,
    /// Retaining the answer as the effect's final row.
    Receipt,
}

/// The reason text of a refused read names its step after this prefix.
const READ_FAILED: &str = "playbook_read_failed:";

impl ReadStep {
    pub const ALL: [ReadStep; 9] = [
        Self::Locate,
        Self::GraphNode,
        Self::Attempts,
        Self::Input,
        Self::ResultFacts,
        Self::Conclusion,
        Self::Environments,
        Self::ProjectFacts,
        Self::Receipt,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Locate => "locate",
            Self::GraphNode => "graph_node",
            Self::Attempts => "attempts",
            Self::Input => "input",
            Self::ResultFacts => "result_facts",
            Self::Conclusion => "conclusion",
            Self::Environments => "environments",
            Self::ProjectFacts => "project_facts",
            Self::Receipt => "receipt",
        }
    }

    /// The stable code of a refusal at this step.
    const fn code(self) -> &'static str {
        match self {
            Self::Locate => "read_failed_locate",
            Self::GraphNode => "read_failed_graph_node",
            Self::Attempts => "read_failed_attempts",
            Self::Input => "read_failed_input",
            Self::ResultFacts => "read_failed_result_facts",
            Self::Conclusion => "read_failed_conclusion",
            Self::Environments => "read_failed_environments",
            Self::ProjectFacts => "read_failed_project_facts",
            Self::Receipt => "read_failed_receipt",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.as_str() == name)
    }

    fn of_reason(reason: &str) -> Option<Self> {
        Self::of(reason.strip_prefix(READ_FAILED)?)
    }

    /// The host's reason for a read refused at this step.
    pub fn reason(self) -> String {
        format!("{READ_FAILED}{}", self.as_str())
    }

    /// Not recoverable by waiting: it already recurred. The supervisor is
    /// told once per task and step ([`notify_supervisor`]).
    pub const fn rejection(self) -> Rejection {
        Rejection {
            class: FailureClass::Permanent,
            code: self.code(),
            required_action: READ_STEP_ACTION,
        }
    }
}

/// The rejection shown with an effect in run inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RejectionView {
    /// `timeout`, `stale_authority`, `unavailable` or `permanent`.
    pub class: String,
    pub code: String,
    pub required_action: String,
    /// What exactly was refused, naming the records in the way (a refused
    /// delivery command's [`RefusalCause::detail`]); null for a rejection
    /// whose code says it all.
    pub detail: Option<String>,
}

/// The private receipt key of a delivery command the host refused before it
/// started anything (task 76596966). The engine and a replay see only the
/// catalog's answer (`refused` with its `reason`, or `closed`); this key is
/// removed before either reads the row.
pub const REFUSAL_CAUSE: &str = "refusal_cause";

/// Why the host refused a delivery command before any operation started,
/// kept with the refused effect so run inspection and the agent's
/// `playbook.run.wait` name the cause and the next action. Before task
/// 76596966 a check run refused for `check_run_retained_result` showed only
/// `outcome: refused`, and the code was in the server log alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalCause {
    pub class: FailureClass,
    /// Stable snake_case code.
    pub code: &'static str,
    /// What was refused, naming the records in the way. Never payload text.
    pub detail: String,
    /// The next action, naming the command that clears the refusal.
    pub required_action: String,
}

impl RefusalCause {
    /// The receipt value kept under [`REFUSAL_CAUSE`], bounded as [`view`]
    /// reads it.
    pub fn receipt(&self) -> Value {
        json!({
            "class": self.class.as_str(),
            "code": self.code,
            "detail": bounded(&self.detail),
            "required_action": bounded(&self.required_action),
        })
    }

    /// The view shown in inspection.
    pub fn view(&self) -> RejectionView {
        RejectionView {
            class: self.class.as_str().into(),
            code: self.code.into(),
            required_action: bounded(&self.required_action).into(),
            detail: Some(bounded(&self.detail).into()),
        }
    }
}

/// At most 512 bytes, on a character boundary, without control characters.
fn bounded(text: &str) -> &str {
    let mut end = text.len().min(512);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = &text[..end];
    text.find(char::is_control).map_or(text, |at| &text[..at])
}

/// Reads the `cause` of a closed effect's receipt, or the
/// [`REFUSAL_CAUSE`] of a refused delivery command, if it is one this module
/// wrote: a known class, a snake_case code and a bounded action text.
pub fn view(receipt: &Value) -> Option<RejectionView> {
    let cause = receipt
        .get("cause")
        .or_else(|| receipt.get(REFUSAL_CAUSE))?;
    let class = cause["class"].as_str()?;
    let code = cause["code"].as_str()?;
    let action = cause["required_action"].as_str()?;
    let text_ok =
        |text: &str| (1..=512).contains(&text.len()) && !text.chars().any(char::is_control);
    let detail = match cause.get("detail") {
        None | Some(Value::Null) => None,
        Some(detail) => Some(detail.as_str().filter(|d| text_ok(d))?),
    };
    let known = ["timeout", "stale_authority", "unavailable", "permanent"].contains(&class);
    let code_ok =
        (1..=64).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    (known && code_ok && text_ok(action)).then(|| RejectionView {
        class: class.into(),
        code: code.into(),
        required_action: action.into(),
        detail: detail.map(str::to_owned),
    })
}

/// Raises an unrecoverable closure on the internal work failure path (a
/// supervisor first, then the owner's attention), at most once per command
/// and code for the task (or, without one, the run): a delivery that keeps
/// being refused for the same cause does not raise it again. `Some` when
/// this call raised it.
pub async fn notify_supervisor(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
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
    let failure = store::FailureCause {
        purpose: Purpose::PlaybookCall,
        affected: &affected,
        cause: &cause,
    };
    let raised = failure.record_in(tx, now_ms, (Reason::NoCandidate, &words));
    raised.await.map_err(|_| crate::Error::Unknown)
}

/// Raises the finding of a delivery run that ended at playbook step `step`
/// because its `command` had no answer (task 171e1ace), on the same internal
/// work failure path as [`notify_supervisor`]: once per task, command and
/// step, with `words` naming the run and the cause. `Some` when this call
/// raised it.
pub async fn notify_run_closed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    now_ms: i64,
    (task, project): (uuid::Uuid, uuid::Uuid),
    command: &str,
    step: &str,
    words: &str,
) -> crate::Result<Option<uuid::Uuid>> {
    use aq_internal_work::{Affected, Purpose, Reason, store};
    let affected = Affected {
        kind: "task".into(),
        id: task.to_string(),
        project_id: Some(project),
    };
    let cause = run_closed_cause(command, step);
    let failure = store::FailureCause {
        purpose: Purpose::PlaybookCall,
        affected: &affected,
        cause: &cause,
    };
    let raised = failure.record_in(tx, now_ms, (Reason::NoCandidate, words));
    raised.await.map_err(|_| crate::Error::Unknown)
}

/// The internal-work failure cause of a delivery run that ended at `step`
/// for want of a `command` answer ([`notify_run_closed`]).
pub fn run_closed_cause(command: &str, step: &str) -> String {
    format!("playbook_run_closed:{command}:{step}")
}

/// The recorded causes of the named intents the host refused or closed,
/// and of the delivery commands it refused before they started anything
/// ([`REFUSAL_CAUSE`]).
pub async fn closed_causes(
    db: &mut sqlx::PgConnection,
    namespace: &crate::Namespace,
    intents: &[String],
) -> crate::Result<std::collections::BTreeMap<String, RejectionView>> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT intent_id,receipt FROM playbook_effects WHERE namespace_id=$1 AND generation=$2 \
         AND intent_id=ANY($3) AND (status='expired' OR receipt ? 'refusal_cause' OR
             (command_name='work.read' AND status='refused' AND receipt ? 'host_refusal'))",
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
        detail: None,
    }
}

/// The branch of the server's playbook host that answered a dispatched
/// command (task f2779dda). The engine hands every command to the host
/// through one call; these are the ways that call can end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchPath {
    PluginArtifactLookup,
    PluginRunLookup,
    /// The registered host adapter of a catalog or plugin command
    /// (`work.read`, delivery and routing commands among them).
    HostAdapter,
    /// A plugin command whose pinned contract is no longer installed: the
    /// adapter runs without the plugin.
    UnavailablePlugin,
    /// The command's authority names no playbook grant; nothing was called.
    GrantBinding,
    /// `decision.request` of a profile without host adapters.
    DecisionOwner,
    /// `operation.get` of a profile without host adapters.
    OperationLookup,
    /// The mailbox (`message.send`) of a profile without host adapters.
    Mailbox,
}

impl DispatchPath {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PluginArtifactLookup => "plugin_artifact_lookup",
            Self::PluginRunLookup => "plugin_run_lookup",
            Self::HostAdapter => "host_adapter",
            Self::UnavailablePlugin => "unavailable_plugin",
            Self::GrantBinding => "grant_binding",
            Self::DecisionOwner => "decision_owner",
            Self::OperationLookup => "operation_lookup",
            Self::Mailbox => "mailbox",
        }
    }
}

/// The one operator-visible line for a dispatched command the host refused
/// (`rejected`) or could not settle (`unknown`), written where the host
/// answers the engine, whichever branch answered. The engine's own receipt
/// (`operation_rejected`) keeps no reason and public inspection redacts the
/// host's, and a refusal before the host's effect row exists leaves no row,
/// so this line is how an operator finds the cause (task f2779dda).
///
/// It carries the command's name, its run and intent ids, fixed categories
/// ([`DispatchPath`], the [`classify`] class and code) and clocks. The
/// host's reason text is only classified, never copied, and no input,
/// output, grant or session value is read, so none can reach the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchRefusal {
    pub command: String,
    pub intent: String,
    pub run: String,
    /// `rejected` or `unknown`.
    pub answer: &'static str,
    pub path: DispatchPath,
    pub cause: Rejection,
    pub deadline_at_ms: i64,
    /// The host's clock when it took the command.
    pub received_ms: i64,
    /// The host's clock when it answered.
    pub answered_ms: i64,
}

impl DispatchRefusal {
    /// `None` when the host completed or admitted the command.
    pub fn of(
        intent: &aq_playbook_host::runner::Intent,
        result: &aq_playbook_host::runner::DispatchResult,
        path: DispatchPath,
        (received_ms, answered_ms): (i64, i64),
    ) -> Option<Self> {
        use aq_playbook_host::runner::DispatchResult::{Rejected, Unknown};
        let (answer, cause) = match result {
            Rejected { reason } => ("rejected", classify(Some(reason))),
            Unknown { reason } => {
                // Whatever the reason's words, the outcome is not known.
                let cause = Some(classify(Some(reason)))
                    .filter(|cause| cause.code != "unclassified")
                    .unwrap_or(Rejection::new(FailureClass::Unavailable, "outcome_unknown"));
                ("unknown", cause)
            }
            _ => return None,
        };
        Some(Self {
            command: intent.command.name.clone(),
            intent: intent.id.clone(),
            run: intent.run.clone(),
            answer,
            path,
            cause,
            deadline_at_ms: intent.deadline_at_ms,
            received_ms,
            answered_ms,
        })
    }

    /// Writes the line (a warning, so it is also kept for
    /// `platform.diagnostics`).
    pub fn emit(&self) {
        tracing::warn!(
            command = %self.command,
            intent = %self.intent,
            run = %self.run,
            answer = self.answer,
            path = self.path.as_str(),
            class = self.cause.class.as_str(),
            code = self.cause.code,
            required_action = self.cause.required_action,
            deadline_at_ms = self.deadline_at_ms,
            received_ms = self.received_ms,
            remaining_at_receipt_ms = self.deadline_at_ms.saturating_sub(self.received_ms),
            answered_ms = self.answered_ms,
            host_ms = self.answered_ms.saturating_sub(self.received_ms),
            "playbook host {} a dispatched command",
            if self.answer == "rejected" {
                "refused"
            } else {
                "could not settle"
            }
        );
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
            Error::PublicationHeld,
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
        assert_eq!(
            rejection.detail("work.read"),
            "command=work.read class=permanent code=unclassified"
        );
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
            stale.detail("branch.publish"),
            "command=branch.publish class=stale_authority code=scope_refused"
        );
        assert_eq!(
            stale.supervisor_cause("work.read"),
            "playbook_command_refused:work.read:scope_refused"
        );
        let permanent = classify(Some("playbook_invalid_request"));
        assert!(!permanent.recoverable() && permanent.required_action.contains("contract"));
    }

    /// A subscriber that keeps each event as `LEVEL message field=value ...`.
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    impl tracing::Subscriber for Capture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(String);
            impl tracing::field::Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write;
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
            let mut fields = Fields(event.metadata().level().to_string());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A dispatched delivery `work.read` whose input, retained reply and
    /// handle all carry `private`.
    fn read_intent(private: &str) -> aq_playbook_host::runner::Intent {
        use aq_playbook_host::{model::Registry, runner::*};
        let catalog: Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.9.0/registry.json"
        ))
        .unwrap();
        Intent {
            id: "sha256:intent-under-test".into(),
            run: "event-sha256:run-under-test".into(),
            step: "read".into(),
            invocation: 1,
            deadline_at_ms: 1_000,
            command: catalog.commands["work.read"].clone(),
            input: json!({"subject": {"id": private, "revision": 1}, "note": private}),
            input_digest: format!("sha256:{private}"),
            authority: crate::authority(uuid::Uuid::from_u128(7), 1),
            status: IntentStatus::Dispatched,
            cancel_requested: false,
            cancel_dispatched: false,
            handle: Some(private.into()),
            result: Some(("observed".into(), json!({"conclusion": private}))),
            reason: Some(private.into()),
            late_results: Vec::new(),
            completion_event: None,
            dispatch_sequence: Some(1),
        }
    }

    /// Task f2779dda: a refusal the host answered before any effect row
    /// gives one warning with the run, the intent, the branch and the
    /// classified cause, and nothing of the input, the reason text, a
    /// returned value or a credential.
    #[test]
    fn a_dispatch_refusal_logs_fixed_categories_and_ids_only() {
        use aq_playbook_host::runner::DispatchResult;
        // Built at run time: no credential-shaped literal in the source.
        let credential = ["sk", "-ant-", "api03-", &"Q".repeat(24)].concat();
        let private = format!("PRIVATE_TASK_BODY {credential}");
        let intent = read_intent(&private);
        let lines = std::sync::Arc::default();
        let capture = Capture(std::sync::Arc::clone(&lines));
        let answers = [
            (
                aq_playbook_host::PluginLookupFailure::ArtifactPins.outcome(),
                DispatchPath::PluginArtifactLookup,
                ("unknown", FailureClass::Unavailable, "outcome_unknown"),
            ),
            (
                aq_playbook_host::PluginLookupFailure::Run.outcome(),
                DispatchPath::PluginRunLookup,
                ("unknown", FailureClass::Unavailable, "outcome_unknown"),
            ),
            (
                DispatchResult::Rejected {
                    reason: Error::Overloaded.to_string(),
                },
                DispatchPath::HostAdapter,
                ("rejected", FailureClass::Unavailable, "capacity_exhausted"),
            ),
            (
                DispatchResult::Rejected {
                    reason: "grant binding refused".into(),
                },
                DispatchPath::GrantBinding,
                (
                    "rejected",
                    FailureClass::StaleAuthority,
                    "grant_binding_refused",
                ),
            ),
            // A reason that is not one of the host's fixed texts is never echoed.
            (
                DispatchResult::Rejected {
                    reason: private.clone(),
                },
                DispatchPath::Mailbox,
                ("rejected", FailureClass::Permanent, "unclassified"),
            ),
            (
                DispatchResult::Unknown {
                    reason: private.clone(),
                },
                DispatchPath::DecisionOwner,
                ("unknown", FailureClass::Unavailable, "outcome_unknown"),
            ),
        ];
        tracing::subscriber::with_default(capture, || {
            for (result, path, (answer, class, code)) in &answers {
                let refusal = DispatchRefusal::of(&intent, result, *path, (400, 450)).unwrap();
                assert_eq!(
                    (refusal.answer, refusal.cause.class, refusal.cause.code),
                    (*answer, *class, *code)
                );
                refusal.emit();
            }
        });
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), answers.len(), "{lines:?}");
        for (line, (_, path, (answer, _, code))) in lines.iter().zip(&answers) {
            assert!(line.starts_with("WARN"), "{line}");
            for expected in [
                "command=work.read",
                "intent=sha256:intent-under-test",
                "run=event-sha256:run-under-test",
                &format!("answer=\"{answer}\""),
                &format!("path=\"{}\"", path.as_str()),
                &format!("code=\"{code}\""),
                "deadline_at_ms=1000",
                "received_ms=400",
                "remaining_at_receipt_ms=600",
                "answered_ms=450",
                "host_ms=50",
            ] {
                assert!(line.contains(expected), "{expected} not in {line}");
            }
            for leaked in ["PRIVATE_TASK_BODY", &credential, "api03", "QQQQ"] {
                assert!(!line.contains(leaked), "{leaked} in {line}");
            }
        }
        // A completed or admitted command is not a refusal: no line.
        let done = [
            DispatchResult::Completed {
                outcome: "observed".into(),
                output: json!({"conclusion": private}),
            },
            DispatchResult::Accepted {
                handle: private.clone(),
            },
        ];
        for result in &done {
            assert_eq!(
                DispatchRefusal::of(&intent, result, DispatchPath::HostAdapter, (0, 0)),
                None
            );
        }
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

    /// A read refused at a host step (task 89baa3bb) names that step in its
    /// code and keeps a cause the inspection view and the supervisor's
    /// finding accept; a step name the host does not know is not one.
    #[test]
    fn a_read_refused_at_a_step_names_the_step() {
        for step in ReadStep::ALL {
            let rejection = classify(Some(&step.reason()));
            assert_eq!(rejection, step.rejection());
            assert_eq!(rejection.class, FailureClass::Permanent);
            assert!(!rejection.recoverable(), "{step:?}");
            assert_eq!(rejection.code, format!("read_failed_{}", step.as_str()));
            assert_eq!(ReadStep::of(step.as_str()), Some(step));
            let receipt = json!({"cause": rejection.receipt()});
            assert_eq!(view(&receipt), Some(view_of(&rejection)), "{step:?}");
            assert_eq!(
                rejection.supervisor_cause("work.read"),
                format!(
                    "playbook_command_refused:work.read:read_failed_{}",
                    step.as_str()
                )
            );
        }
        assert_eq!(
            classify(Some("playbook_read_failed:secret")).code,
            "unclassified"
        );
    }
}
