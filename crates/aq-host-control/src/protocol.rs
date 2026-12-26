//! The two files of the contract and the typed errors both sides use.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const REQUEST_SCHEMA: &str = "aq-host-request-1";
pub const RECEIPT_SCHEMA: &str = "aq-host-receipt-1";
/// The most bytes of a receipt's `detail`; the host truncates, the server checks.
pub const DETAIL_MAX_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Restart,
    Deploy,
    WorkerUpdate,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Restart => "restart",
            Kind::Deploy => "deploy",
            Kind::WorkerUpdate => "worker_update",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "restart" => Some(Kind::Restart),
            "deploy" => Some(Kind::Deploy),
            "worker_update" => Some(Kind::WorkerUpdate),
            _ => None,
        }
    }
}

/// Why a command was refused or an operation did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The owner's Setting for this command is off (the default).
    Disabled,
    /// The server file has no `[host_control]` section.
    NotConfigured,
    /// Another restart or deploy has not finished.
    InProgress,
    /// The last operation was too recent.
    CoolingDown,
    /// The operation failed the same way repeatedly; its fix task has not landed.
    RepeatedFailure,
    /// The commit is not a full 40-digit hexadecimal object name.
    InvalidCommit,
    /// The commit is not an ancestor of `origin/main` (or is not known).
    NotOnMain,
    /// The server could not refresh the deploy branch from `origin`.
    FetchFailed,
    /// The host could not build or fetch the commit. Nothing was changed.
    BuildFailed,
    /// The host's migration step failed. Nothing was changed.
    MigrationFailed,
    /// The service manager could not restart the server.
    ActivationFailed,
    /// The new build did not become healthy in time; see [`Outcome::RolledBack`].
    HealthCheckFailed,
    /// The rollback itself failed. The host needs the owner.
    RollbackFailed,
    /// The host wrote no receipt before the operation's deadline.
    HostTimeout,
    /// The server could not hand the request to the host (the spool is not writable).
    HostUnavailable,
}
impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotConfigured => "not_configured",
            Self::InProgress => "in_progress",
            Self::CoolingDown => "cooling_down",
            Self::RepeatedFailure => "repeated_failure",
            Self::InvalidCommit => "invalid_commit",
            Self::NotOnMain => "not_on_main",
            Self::FetchFailed => "fetch_failed",
            Self::BuildFailed => "build_failed",
            Self::MigrationFailed => "migration_failed",
            Self::ActivationFailed => "activation_failed",
            Self::HealthCheckFailed => "health_check_failed",
            Self::RollbackFailed => "rollback_failed",
            Self::HostTimeout => "host_timeout",
            Self::HostUnavailable => "host_unavailable",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        use ErrorCode::*;
        [
            Disabled,
            NotConfigured,
            InProgress,
            CoolingDown,
            RepeatedFailure,
            InvalidCommit,
            NotOnMain,
            FetchFailed,
            BuildFailed,
            MigrationFailed,
            ActivationFailed,
            HealthCheckFailed,
            RollbackFailed,
            HostTimeout,
            HostUnavailable,
        ]
        .into_iter()
        .find(|code| code.as_str() == text)
    }
    /// The HTTP status of a refusal.
    pub fn status(self) -> u16 {
        match self {
            Self::InvalidCommit => 400,
            Self::Disabled | Self::NotOnMain => 403,
            Self::InProgress | Self::CoolingDown | Self::RepeatedFailure => 409,
            _ => 503,
        }
    }
}

/// What the host did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Done: the server answers its health check (for a deploy, from the new build).
    Succeeded,
    /// Not done, and the host left the running build as it found it.
    Failed,
    /// A deploy was activated, failed, and the previous build runs again.
    RolledBack,
}
impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
        }
    }
}

/// The server's request to the host: `<spool>/requests/<operation_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub schema: String,
    pub operation_id: Uuid,
    pub kind: Kind,
    /// A deploy's commit (40 hex digits).
    pub commit: Option<String>,
    /// The commit that runs now, when the server knows it.
    pub previous_commit: Option<String>,
    /// How long the new build has to become healthy before the host rolls back.
    pub health_timeout_secs: u64,
    pub requested_at_ms: i64,
    /// After this the server has given up on the request; the host does not
    /// start it, so a host that was down never acts on an old request.
    pub expires_at_ms: i64,
    /// Why, as the caller gave it; for the host's own log.
    pub reason: String,
    /// Identifies exactly one receiver and its registered machine for worker updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerTarget {
    pub machine: String,
    pub receiver_node_id: Uuid,
}

impl WorkerTarget {
    pub fn valid(&self) -> bool {
        !self.receiver_node_id.is_nil()
            && (1..=63).contains(&self.machine.len())
            && self.machine.as_bytes()[0].is_ascii_alphanumeric()
            && self
                .machine
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    }
}

/// The host's answer: `<spool>/receipts/<operation_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: String,
    pub operation_id: Uuid,
    pub outcome: Outcome,
    /// Set for `failed` and `rolled_back`.
    pub error: Option<ErrorCode>,
    /// What the host saw, bounded to [`DETAIL_MAX_BYTES`].
    pub detail: String,
    /// The commit the server runs now, when the host knows it.
    pub commit: Option<String>,
    pub finished_at_ms: i64,
    /// A failed step's supervisor rollout: the failing `prove_delivery` probe
    /// and the redacted, bounded tail of the rollout log. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<crate::rollout::RolloutFailure>,
}
impl Receipt {
    pub fn new(request: &Request, outcome: Outcome, error: Option<ErrorCode>) -> Self {
        Self {
            schema: RECEIPT_SCHEMA.into(),
            operation_id: request.operation_id,
            outcome,
            error,
            detail: String::new(),
            commit: None,
            finished_at_ms: 0,
            rollout: None,
        }
    }
    /// A receipt a server may trust: right schema, a typed error exactly when
    /// the outcome is not a success, and a bounded detail.
    pub fn well_formed(&self) -> bool {
        self.schema == RECEIPT_SCHEMA
            && self.detail.len() <= DETAIL_MAX_BYTES
            && (self.outcome == Outcome::Succeeded) == self.error.is_none()
            && self.commit.as_deref().is_none_or(valid_commit)
            && self
                .rollout
                .as_ref()
                .is_none_or(|r| self.outcome != Outcome::Succeeded && r.well_formed())
    }
}

pub const PROGRESS_SCHEMA: &str = "aq-host-progress-1";
/// The most phases a progress file lists; a deploy that rolls back has six.
pub const PROGRESS_MAX_PHASES: usize = 16;

/// A step of the host's sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Build,
    Migrate,
    Activate,
    Restart,
    Health,
    Rollback,
}

/// A phase and when the host started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub phase: Phase,
    pub at_ms: i64,
}

/// The phases the host has started, oldest first:
/// `<spool>/progress/<operation_id>.json`, rewritten as each one starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub schema: String,
    pub operation_id: Uuid,
    pub phases: Vec<Mark>,
}
impl Progress {
    pub fn well_formed(&self) -> bool {
        self.schema == PROGRESS_SCHEMA && self.phases.len() <= PROGRESS_MAX_PHASES
    }
}

/// A full, lowercase object name. Anything shorter or with other characters is
/// refused, so a commit can never be read as an option or a revision expression.
pub fn valid_commit(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `text` cut to at most [`DETAIL_MAX_BYTES`] at a character boundary.
pub fn bounded(text: &str) -> String {
    let mut end = text.len().min(DETAIL_MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_lowercase_object_name_is_a_commit() {
        assert!(valid_commit(&"a1".repeat(20)));
        for bad in [
            "",
            "main",
            "--upload-pack=x",
            &"A1".repeat(20),
            &"a1".repeat(19),
            &format!("{}\n", "a".repeat(39)),
            &format!("{}~1", "a".repeat(38)),
        ] {
            assert!(!valid_commit(bad), "{bad:?}");
        }
    }

    #[test]
    fn error_codes_round_trip_and_refusals_have_statuses() {
        for code in [
            ErrorCode::Disabled,
            ErrorCode::NotConfigured,
            ErrorCode::InProgress,
            ErrorCode::CoolingDown,
            ErrorCode::InvalidCommit,
            ErrorCode::NotOnMain,
            ErrorCode::FetchFailed,
            ErrorCode::BuildFailed,
            ErrorCode::MigrationFailed,
            ErrorCode::ActivationFailed,
            ErrorCode::HealthCheckFailed,
            ErrorCode::RollbackFailed,
            ErrorCode::HostTimeout,
            ErrorCode::HostUnavailable,
        ] {
            assert_eq!(ErrorCode::parse(code.as_str()), Some(code));
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                serde_json::json!(code.as_str())
            );
        }
        assert_eq!(ErrorCode::InProgress.status(), 409);
        assert_eq!(ErrorCode::Disabled.status(), 403);
        assert_eq!(ErrorCode::FetchFailed.status(), 503);
    }

    #[test]
    fn a_receipt_is_well_formed_only_with_an_error_exactly_when_not_succeeded() {
        let request = Request {
            schema: REQUEST_SCHEMA.into(),
            operation_id: Uuid::nil(),
            kind: Kind::Restart,
            commit: None,
            previous_commit: None,
            health_timeout_secs: 5,
            requested_at_ms: 1,
            expires_at_ms: 2,
            reason: "r".into(),
            worker: None,
        };
        let ok = Receipt::new(&request, Outcome::Succeeded, None);
        assert!(ok.well_formed());
        assert!(
            !Receipt::new(&request, Outcome::Succeeded, Some(ErrorCode::BuildFailed)).well_formed()
        );
        assert!(!Receipt::new(&request, Outcome::Failed, None).well_formed());
        let mut long = ok.clone();
        long.detail = "x".repeat(DETAIL_MAX_BYTES + 1);
        assert!(!long.well_formed());
        assert_eq!(
            bounded(&"é".repeat(DETAIL_MAX_BYTES)).len(),
            DETAIL_MAX_BYTES
        );
    }
}
