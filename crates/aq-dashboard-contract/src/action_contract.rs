//! dashboard-actions-1 request, operation and outcome types.
pub mod playbooks;
pub mod receipts;
use super::{Envelope, Scope};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EntityRef {
    #[serde(rename = "type")]
    #[schemars(length(min = 1, max = 64))]
    pub entity_type: String,
    #[schemars(length(min = 1, max = 128))]
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[1-9][0-9]{0,39}$"))]
    pub revision: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub operation_id: Uuid,
    #[schemars(
        length(max = 128),
        regex(pattern = "^[a-z][a-z0-9_]*(\\.[a-z][a-z0-9_]*)+$")
    )]
    pub kind: String,
    pub subject: EntityRef,
    pub expected_versions: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 1024))]
    pub reason: Option<String>,
    pub payload: Value,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Pending,
    Confirmed,
    Conflict,
    Rejected,
    Unknown,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    LookupOriginal,
    RefreshAndReview,
    None,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ActivationCounts {
    pub activated: u32,
    pub skipped: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub operation_id: Uuid,
    pub disposition: Disposition,
    #[schemars(regex(pattern = "^sha256:[0-9a-f]{64}$"))]
    pub request_digest: String,
    pub scope: Scope,
    #[schemars(with = "super::Timestamp")]
    pub created_at: String,
    #[schemars(with = "super::Timestamp")]
    pub updated_at: String,
    #[schemars(length(max = 1))]
    pub subject_refs: Vec<EntityRef>,
    #[schemars(length(max = 100))]
    pub receipt_refs: Vec<EntityRef>,
    #[schemars(length(max = 100))]
    pub affected_entities: Vec<EntityRef>,
    pub recovery: Recovery,
    /// Live versions observed when the disposition is `conflict`; empty otherwise.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("maxProperties" = 32))]
    pub current_versions: BTreeMap<String, String>,
    /// Why a non-confirmed operation did not confirm, when its domain owner names a reason (absent
    /// otherwise). `busy`: the owner's rows were contended, nothing was changed, and a new
    /// submission may succeed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 64), regex(pattern = "^[a-z][a-z0-9_]*$"))]
    pub reason: Option<String>,
    /// Non-confirmed only: the subjects that blocked the operation, for example the attempt
    /// that holds the task or the blocker that is not visible. Absent when nothing names one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 8))]
    pub blocking_refs: Vec<EntityRef>,
    /// Non-confirmed only: the command that settles the first blocking subject, when one does
    /// (for example `attempt.cancel` for a running attempt that holds the task).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        length(min = 1, max = 128),
        regex(pattern = "^[a-z][a-z0-9_]*(\\.[a-z][a-z0-9_]*)+$")
    )]
    pub settle_command: Option<String>,
    /// Counts for a confirmed `task.activate.subtree` operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<ActivationCounts>,
    /// Delivery of the message a confirmed `session.message.send` or `session.nudge`
    /// queued, observed when the operation is returned. `confirmed` means only that
    /// the message is queued in the session mailbox; this says whether it reached
    /// the session. Absent for other kinds. Never part of the retained receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<MessageDelivery>,
}
/// Where one session-addressed mailbox message is on its way to the agent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Accepted and waiting for the session's worker to claim it.
    Queued,
    /// The worker received it and has not yet handed it to the harness.
    Claimed,
    /// The worker handed it to the harness; the agent has not acknowledged it.
    HandedToHarness,
    /// The agent recorded a `received` or `read` receipt.
    Delivered,
    /// Kept in the inbox and never injected (see `reason`).
    Held,
    /// Not claimed within the claim bound. A later claim still moves it on.
    Expired,
    /// It will not reach the session automatically (see `reason`).
    Failed,
}
/// Why a message is held, expired or failed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryReason {
    /// No worker claimed the message before `claim_deadline`.
    NotClaimed,
    /// The recipient attempt ended or its launch binding was revoked first.
    AttemptEnded,
    /// The worker reported that the harness may or may not have received it.
    DeliveryUnknown,
    /// A nudge stored inbox-only: input was unknown or a human held the pane.
    InboxOnly,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MessageDelivery {
    pub message_id: Uuid,
    pub state: DeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<DeliveryReason>,
    /// The agent's receipt (`received` or `read`), when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^(received|read)$"))]
    pub receipt: Option<String>,
    #[schemars(with = "super::Timestamp")]
    pub accepted_at: String,
    /// When a message still unclaimed is reported `expired`.
    #[schemars(with = "super::Timestamp")]
    pub claim_deadline: String,
    /// When the current state was recorded (handoff, receipt or failure).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<super::Timestamp>")]
    pub updated_at: Option<String>,
}
impl Operation {
    /// Apply a bounded, internally consistent domain outcome to the admitted receipt.
    pub fn with_outcome(
        &self,
        outcome: Outcome,
        timestamp: String,
        valid_reason: impl Fn(&str) -> bool,
    ) -> Option<Self> {
        let mut completed = self.clone();
        if outcome.receipt_refs.len() <= 100
            && outcome.affected_entities.len() <= 100
            && outcome
                .receipt_refs
                .iter()
                .chain(&outcome.affected_entities)
                .all(EntityRef::valid)
            && (outcome.disposition == Disposition::Confirmed
                || (outcome.receipt_refs.is_empty() && outcome.affected_entities.is_empty()))
            && (outcome.current_versions.is_empty()
                || (outcome.disposition == Disposition::Conflict
                    && outcome.current_versions.len() <= 32
                    && outcome
                        .current_versions
                        .iter()
                        .all(|(k, v)| safe(k, 128) && revision(v))))
            && outcome
                .reason
                .is_none_or(|r| outcome.disposition != Disposition::Confirmed && valid_reason(r))
            && outcome.valid_blockers()
            && outcome.activation.is_none_or(|counts| {
                outcome.disposition == Disposition::Confirmed
                    && counts.activated as usize == outcome.affected_entities.len()
            })
        {
            completed.disposition = outcome.disposition;
            completed.receipt_refs = outcome.receipt_refs;
            completed.affected_entities = outcome.affected_entities;
            completed.current_versions = outcome.current_versions;
            completed.reason = outcome.reason.map(str::to_owned);
            let blockers = outcome.blockers.map(|b| *b).unwrap_or_default();
            completed.blocking_refs = blockers.refs;
            completed.settle_command = blockers.settle_command.map(str::to_owned);
            completed.activation = outcome.activation;
        } else {
            completed.disposition = Disposition::Unknown;
        }
        if completed.disposition == self.disposition
            && completed.receipt_refs == self.receipt_refs
            && completed.affected_entities == self.affected_entities
            && completed.current_versions == self.current_versions
            && completed.reason == self.reason
            && completed.blocking_refs == self.blocking_refs
            && completed.settle_command == self.settle_command
            && completed.activation == self.activation
        {
            return None;
        }
        completed.recovery = match completed.disposition {
            Disposition::Pending | Disposition::Unknown => Recovery::LookupOriginal,
            Disposition::Conflict | Disposition::Rejected => Recovery::RefreshAndReview,
            Disposition::Confirmed => Recovery::None,
        };
        completed.updated_at = timestamp.max(self.updated_at.clone());
        if serde_json::to_vec(&completed).map_or(true, |v| v.len() > 60000) {
            completed = self.clone();
            completed.disposition = Disposition::Unknown;
        }
        Some(completed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub enum ActionVersion {
    #[serde(rename = "dashboard-actions-1")]
    V1,
}
pub type OperationResponse = Envelope<Operation, ActionVersion>;
pub fn safe(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
pub fn revision(value: &str) -> bool {
    value.len() <= 40
        && value
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && value.bytes().all(|b| b.is_ascii_digit())
}
impl EntityRef {
    pub fn valid(&self) -> bool {
        safe(&self.entity_type, 64)
            && safe(&self.id, 128)
            && self.revision.as_deref().is_none_or(revision)
    }
}
/// Why an `ActionRequest` is refused before authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    Invalid,
    TooLarge,
}
impl ActionRequest {
    fn valid_identity(&self) -> bool {
        !self.operation_id.is_nil() && valid_kind(&self.kind) && self.subject.valid()
    }
    fn valid_versions(&self) -> bool {
        self.expected_versions.len() <= 32
            && self
                .expected_versions
                .iter()
                .all(|(key, value)| safe(key, 128) && revision(value))
    }
    fn valid_fields(&self) -> bool {
        let valid_reason = self
            .reason
            .as_deref()
            .is_none_or(|reason| safe(reason, 1024));
        self.valid_identity() && self.valid_versions() && valid_reason
    }
    pub fn check(&self, max_bytes: usize) -> Result<(), RequestError> {
        if !self.valid_fields() {
            return Err(RequestError::Invalid);
        }
        let len = serde_json::to_vec(self)
            .map_err(|_| RequestError::Invalid)?
            .len();
        if len > max_bytes {
            return Err(RequestError::TooLarge);
        }
        Ok(())
    }
}
pub fn valid_kind(kind: &str) -> bool {
    kind.len() <= 128
        && kind.contains('.')
        && kind.split('.').all(|part| {
            part.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}
/// Domain adapters report only evidence they own; a transport failure is Unknown.
#[derive(Debug)]
pub struct Outcome {
    pub disposition: Disposition,
    pub receipt_refs: Vec<EntityRef>,
    pub affected_entities: Vec<EntityRef>,
    /// Conflict evidence only: the live versions a caller must refresh to.
    pub current_versions: BTreeMap<String, String>,
    /// Reason code for a non-confirmed operation (see [`Operation::reason`]).
    pub reason: Option<&'static str>,
    /// Non-confirmed only: what blocked the operation and what settles it. Boxed so that
    /// `Outcome`, often the `Err` of a `Result`, stays small (`clippy::result_large_err`).
    pub blockers: Option<Box<Blockers>>,
    pub activation: Option<ActivationCounts>,
}
/// The subjects that blocked a non-confirmed [`Outcome`] and the command that settles them.
#[derive(Debug, Default)]
pub struct Blockers {
    /// What blocked the operation (see [`Operation::blocking_refs`]).
    pub refs: Vec<EntityRef>,
    /// The command that settles the blocker (see [`Operation::settle_command`]).
    pub settle_command: Option<&'static str>,
}
impl Outcome {
    pub fn pending() -> Self {
        Self {
            disposition: Disposition::Pending,
            ..Self::unknown()
        }
    }
    pub fn unknown() -> Self {
        Self {
            disposition: Disposition::Unknown,
            receipt_refs: vec![],
            affected_entities: vec![],
            current_versions: BTreeMap::new(),
            reason: None,
            blockers: None,
            activation: None,
        }
    }
    /// Name the subjects that blocked a non-confirmed outcome and the command that settles them.
    pub fn blocked_by(
        mut self,
        refs: Vec<EntityRef>,
        settle_command: Option<&'static str>,
    ) -> Self {
        self.blockers = (!refs.is_empty() || settle_command.is_some()).then(|| {
            Box::new(Blockers {
                refs,
                settle_command,
            })
        });
        self
    }
    /// Blockers are bounded, well formed and only explain a non-confirmed outcome.
    pub fn valid_blockers(&self) -> bool {
        self.blockers.as_deref().is_none_or(|b| {
            let named = !b.refs.is_empty() || b.settle_command.is_some();
            (!named || self.disposition != Disposition::Confirmed)
                && b.refs.len() <= 8
                && b.refs.iter().all(EntityRef::valid)
                && b.settle_command.is_none_or(valid_kind)
        })
    }
    pub fn conflict(current_versions: BTreeMap<String, String>) -> Self {
        Self {
            disposition: Disposition::Conflict,
            current_versions,
            ..Self::unknown()
        }
    }
    /// A definite refusal that changed nothing, with its reason code.
    pub fn refused(reason: &'static str) -> Self {
        Self {
            disposition: Disposition::Rejected,
            reason: Some(reason),
            ..Self::unknown()
        }
    }
    pub fn confirmed(receipt_refs: Vec<EntityRef>, affected_entities: Vec<EntityRef>) -> Self {
        Self {
            disposition: Disposition::Confirmed,
            receipt_refs,
            affected_entities,
            ..Self::unknown()
        }
    }
}
