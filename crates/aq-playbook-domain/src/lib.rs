//! Fixed host contracts and typed grant scope. No generic SQL/endpoint/command proxy.

/// Give an individual AQ bridge transaction a bounded lock and statement wait.
pub async fn bridge_tx(pool: &sqlx::PgPool) -> Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('statement_timeout','2000ms',true),set_config('lock_timeout','500ms',true)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

pub mod artifacts;
pub mod catalog_view;
pub mod check_admission;
pub mod check_cancellations;
pub mod coding;
pub mod config_policy;
pub mod context_reads;
pub mod daily_schedules;
pub mod decision_effects;
pub mod delivery_decisions;
pub mod delivery_input;
mod delivery_review;
pub mod delivery_runs;
pub mod delivery_store;
pub mod driver_outcomes;
pub mod effect_store;
pub mod finding_episodes;
pub mod grants;
pub mod health_scans;
pub mod hold_notice;
pub mod host10;
pub mod host9;
pub mod host_operations;
pub mod host_rejection;
pub mod host_requests;
pub mod host_values;
pub mod inspection;
pub mod integration_receipts;
pub mod intent_store;
pub mod judgment_admission;
pub mod loaded_definitions;
pub mod manual_admission;
pub mod namespace_store;
pub mod playbook_view;
pub mod plugin_effects;
pub mod publication_evidence;
pub mod retry_check;
pub mod review_domain;
pub mod route_effect;
pub mod route_store;
mod step_inspection;

pub mod supervisor_digest;
pub mod view_store;
pub mod work_mutations;
use aq_playbook_host::{
    model::*,
    runner::{Authority, Intent},
};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// One playbook namespace generation and what it is scoped to.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    pub namespace_id: Uuid,
    pub generation: i64,
    pub name: String,
    pub workspace_id: Uuid,
    pub project_id: Uuid,
    pub owner_user_id: Uuid,
}
impl Namespace {
    pub fn validate(&self) -> Result<()> {
        let ids = [
            self.namespace_id,
            self.workspace_id,
            self.project_id,
            self.owner_user_id,
        ];
        let valid_name = (1..=128).contains(&self.name.len()) && !self.name.contains('\0');
        if ids.iter().any(Uuid::is_nil) || self.generation <= 0 {
            return Err(Error::Invalid);
        }
        if !valid_name {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    pub fn engine_namespace(&self) -> String {
        format!("aq/{}/{}", self.namespace_id, self.generation)
    }
}
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("playbook_invalid_request")]
    Invalid,
    #[error("playbook_scope_refused")]
    Forbidden,
    /// A fresh mutation's deadline had passed when the host came to start it.
    /// Nothing was done. Its text is the reason the engine records. A pure
    /// observation the engine handed over is read even then (task 8b2822d4).
    #[error("{}", aq_playbook_host::HOST_DEADLINE_EXPIRED)]
    DeadlineExpired,
    /// A fresh mutation's deadline passed while the host was carrying it out,
    /// before its final row committed. The row was not recorded; any change
    /// outside that transaction stays as it is. Before this class existed the
    /// host answered `playbook_scope_refused`, which reads as stale authority.
    #[error("{}", aq_playbook_host::HOST_DEADLINE_ELAPSED)]
    DeadlineElapsed,
    #[error("playbook_identity_conflict")]
    Conflict,
    #[error("playbook_publication_held")]
    PublicationHeld,
    #[error("playbook_capacity_exhausted")]
    Overloaded,
    #[error("playbook_runtime_fenced")]
    Fenced,
    #[error("playbook_storage_unknown")]
    Unknown,
    /// A binding rollback's recorded target (this digest) is neither
    /// installed in the engine nor kept by AQ. Nothing was changed.
    #[error("playbook_rollback_target_unavailable")]
    RollbackUnavailable(String),
    /// A host command refused for a reason its contract has no outcome for
    /// (catalog 2.11.0's `loop_not_found`). Nothing was done. Its text is the
    /// reason the engine records, so the policy's error edge sees it.
    #[error("{0}")]
    Refused(&'static str),
}
pub type Result<T> = std::result::Result<T, Error>;

/// What kind of failure a host refusal is, for operators: whether waiting
/// can help, the authority must change, the host's storage or a service was
/// unavailable, or the request itself is wrong. It names no task, session
/// or payload, so it can go in an operator-safe receipt or log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// The command's deadline passed (before or during the host's work).
    Timeout,
    /// The grant, its revision, its expiry or the runtime owner refused.
    StaleAuthority,
    /// Storage or a service did not answer, or was at capacity.
    Unavailable,
    /// The request is invalid or conflicts with a recorded one.
    Permanent,
}
impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::StaleAuthority => "stale_authority",
            Self::Unavailable => "unavailable",
            Self::Permanent => "permanent",
        }
    }
}
impl Error {
    /// The operator-facing class of this error ([`FailureClass`]).
    pub fn class(&self) -> FailureClass {
        match self {
            Error::DeadlineExpired | Error::DeadlineElapsed => FailureClass::Timeout,
            Error::Forbidden | Error::Fenced => FailureClass::StaleAuthority,
            Error::Overloaded | Error::Unknown => FailureClass::Unavailable,
            Error::Invalid
            | Error::Conflict
            | Error::PublicationHeld
            | Error::RollbackUnavailable(_)
            | Error::Refused(_) => FailureClass::Permanent,
        }
    }
}
impl From<aq_playbook_host::Error> for Error {
    fn from(error: aq_playbook_host::Error) -> Self {
        match error {
            aq_playbook_host::Error::Overloaded => Self::Overloaded,
            _ => Self::Unknown,
        }
    }
}
impl From<sqlx::Error> for Error {
    /// A lock or statement timeout, a deadlock or an exhausted connection pool
    /// means the statement did not run: the caller may retry (`Overloaded`),
    /// not "storage unknown".
    fn from(error: sqlx::Error) -> Self {
        let statement_timeout = error
            .as_database_error()
            .and_then(|d| d.code())
            .is_some_and(|c| c == "57014");
        if aq_machine_control::is_contention(&error)
            || statement_timeout
            || matches!(error, sqlx::Error::PoolTimedOut)
        {
            Self::Overloaded
        } else {
            Self::Unknown
        }
    }
}
/// A failed pass of the rolling deletion of finished bridge rows: which
/// table, the class of the failure and, for a storage failure, the
/// database's own identity of it (SQLSTATE, constraint, table and, for a
/// foreign key, the referenced key). It never names row contents.
#[derive(Debug)]
pub struct PruneFailure {
    pub table: &'static str,
    pub error: Error,
    pub storage: Option<String>,
}
impl PruneFailure {
    pub fn new(table: &'static str, error: Error) -> Self {
        Self {
            table,
            error,
            storage: None,
        }
    }
    /// `error` from the deletion statement of `table`.
    pub fn storage(table: &'static str, error: sqlx::Error) -> Self {
        let storage = error.as_database_error().map(|db| {
            let mut found = format!("sqlstate {}", db.code().unwrap_or_default());
            if let Some(constraint) = db.constraint() {
                found.push_str(&format!(", constraint {constraint}"));
            }
            if let Some(table) = db.table() {
                found.push_str(&format!(", table {table}"));
            }
            // Only a foreign key's detail: it names the key, not the row.
            let referenced = db
                .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                .filter(|pg| pg.code() == "23503")
                .and_then(|pg| pg.detail());
            if let Some(detail) = referenced {
                found.push_str(&format!(
                    ": {}",
                    detail.chars().take(240).collect::<String>()
                ));
            }
            found
        });
        Self {
            table,
            error: error.into(),
            storage,
        }
    }
}
impl std::fmt::Display for PruneFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.table, self.error)?;
        match &self.storage {
            Some(storage) => write!(f, " ({storage})"),
            None => Ok(()),
        }
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Invalid
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Recipient {
    Task {
        workspace_id: Uuid,
        project_id: Uuid,
        task_id: Uuid,
    },
    Session {
        workspace_id: Uuid,
        project_id: Uuid,
        task_id: Uuid,
        session_id: Uuid,
        attempt_id: Uuid,
        generation: u64,
    },
}
impl Recipient {
    pub fn scope(&self) -> (Uuid, Uuid, Uuid) {
        match *self {
            Self::Task {
                workspace_id,
                project_id,
                task_id,
            }
            | Self::Session {
                workspace_id,
                project_id,
                task_id,
                ..
            } => (workspace_id, project_id, task_id),
        }
    }
    pub fn validate(&self) -> Result<()> {
        let (w, p, t) = self.scope();
        if [w, p, t].iter().any(Uuid::is_nil) {
            return Err(Error::Invalid);
        }
        if let Self::Session {
            session_id,
            attempt_id,
            generation,
            ..
        } = self
            && (session_id.is_nil()
                || attempt_id.is_nil()
                || *generation == 0
                || *generation > i64::MAX as u64)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GrantScope {
    pub workspace_id: Uuid,
    pub project_id: Uuid,
    pub recipients: Vec<Recipient>,
    pub capabilities: BTreeSet<String>,
}
impl GrantScope {
    pub fn validate(&self) -> Result<()> {
        if self.workspace_id.is_nil() || self.project_id.is_nil() {
            return Err(Error::Invalid);
        }
        if self.capabilities != BTreeSet::from(["message.send".into()]) {
            return Err(Error::Invalid);
        }
        self.validate_recipients()?;
        if canonical_bytes(self).map_err(|_| Error::Invalid)?.len() > 32768 {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    fn validate_recipients(&self) -> Result<()> {
        if !(1..=128).contains(&self.recipients.len()) {
            return Err(Error::Invalid);
        }
        let mut seen = BTreeSet::new();
        for recipient in &self.recipients {
            recipient.validate()?;
            let (workspace, project, _) = recipient.scope();
            if (workspace, project) != (self.workspace_id, self.project_id) {
                return Err(Error::Invalid);
            }
            if !seen.insert(serde_json::to_string(recipient)?) {
                return Err(Error::Invalid);
            }
        }
        Ok(())
    }
    pub fn permits(&self, r: &Recipient) -> bool {
        self.recipients.contains(r)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageInput {
    pub recipient: Recipient,
    pub thread_id: Uuid,
    pub body: String,
}
impl MessageInput {
    pub fn validate(&self) -> Result<()> {
        self.recipient.validate()?;
        if self.thread_id.is_nil() || !(1..=16384).contains(&self.body.len()) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
pub fn authority(grant_id: Uuid, revision: i64) -> Authority {
    Authority {
        actor: format!("aq.playbook.grant/{grant_id}/{revision}"),
        scope: "project".into(),
        capabilities: BTreeSet::from(["message.send".into()]),
    }
}
pub fn recipient_schema() -> Schema {
    let base = || {
        BTreeMap::from([
            ("workspace_id".into(), Schema::string(36)),
            ("project_id".into(), Schema::string(36)),
            ("task_id".into(), Schema::string(36)),
        ])
    };
    let kind = |name: &str| Schema::String {
        max_length: 16,
        values: BTreeSet::from([name.into()]),
    };
    let mut task = base();
    task.insert("kind".into(), kind("task"));
    let mut session = base();
    session.insert("kind".into(), kind("session"));
    session.insert("session_id".into(), Schema::string(36));
    session.insert("attempt_id".into(), Schema::string(36));
    session.insert(
        "generation".into(),
        Schema::Integer {
            minimum: 1,
            maximum: i64::MAX,
        },
    );
    Schema::Union {
        variants: vec![Schema::object(task), Schema::object(session)],
    }
}
pub fn message_contract() -> CommandContract {
    let fixed = |value: &str| Schema::String {
        max_length: 64,
        values: BTreeSet::from([value.into()]),
    };
    let output = Schema::object(BTreeMap::from([
        (
            "api_version".into(),
            Schema::Integer {
                minimum: 1,
                maximum: 1,
            },
        ),
        ("operation_id".into(), Schema::string(36)),
        ("message_id".into(), Schema::string(36)),
        ("recipient".into(), recipient_schema()),
        ("thread_id".into(), Schema::string(36)),
        ("cursor".into(), Schema::string(32)),
        ("disposition".into(), fixed("queued")),
        ("node_delivery".into(), fixed("not_attempted")),
        ("harness_delivery".into(), fixed("not_attempted")),
        ("notification_delivery".into(), fixed("not_attempted")),
    ]));
    CommandContract {
        name: "message.send".into(),
        version: "1".into(),
        input: Schema::object(BTreeMap::from([
            ("recipient".into(), recipient_schema()),
            ("thread_id".into(), Schema::string(36)),
            ("body".into(), Schema::string(16384)),
        ])),
        outcomes: BTreeMap::from([("queued".into(), output)]),
        capabilities: BTreeSet::from(["message.send".into()]),
        scopes: BTreeSet::from(["project".into()]),
        effect: Effect::Mutation,
        recovery: Recovery::Reconcilable,
        asynchronous: None,
        cancellation: true,
        public_result_fields: BTreeSet::from(["message_id".into(), "disposition".into()]),
        sensitive_input_fields: BTreeSet::from(["body".into()]),
        sensitive_output_fields: BTreeSet::new(),
        max_payload_bytes: 65536,
        deadline_ms: 5000,
    }
}
pub fn operation_event() -> EventContract {
    EventContract {
        name: "aq.operation.updated".into(),
        version: "1".into(),
        payload: Schema::object(BTreeMap::from([
            ("operation_id".into(), Schema::string(36)),
            ("message_id".into(), Schema::string(36)),
            (
                "disposition".into(),
                Schema::String {
                    max_length: 16,
                    values: BTreeSet::from(["queued".into()]),
                },
            ),
        ])),
        trusted_producers: BTreeSet::from(["aq.host.bridge@1".into()]),
        scopes: BTreeSet::from(["project".into()]),
        correlation_fields: BTreeSet::from(["operation".into()]),
        subject_field: Some("task".into()),
        revision_field: None,
        max_payload_bytes: 1024,
        retention_ms: 86400000,
        sensitive_payload_fields: BTreeSet::new(),
    }
}
pub fn registry() -> Registry {
    let c = message_contract();
    let e = operation_event();
    Registry {
        commands: BTreeMap::from([(c.name.clone(), c)]),
        events: BTreeMap::from([(e.name.clone(), e)]),
    }
}
pub fn validate_intent(intent: &Intent, grant_id: Uuid, revision: i64) -> Result<MessageInput> {
    if intent.authority != authority(grant_id, revision) {
        return Err(Error::Forbidden);
    }
    message_input(intent)
}
pub fn message_input(intent: &Intent) -> Result<MessageInput> {
    if intent.command != message_contract() {
        return Err(Error::Forbidden);
    }
    validate_intent_identity(intent)?;
    let input: MessageInput = serde_json::from_value(intent.input.clone())?;
    input.validate()?;
    Ok(input)
}
pub fn validate_intent_identity(intent: &Intent) -> Result<()> {
    if intent.input_digest != digest(&intent.input)? {
        return Err(Error::Invalid);
    }
    let valid_id = |id: &str| (1..=512).contains(&id.len());
    let names_valid = valid_id(&intent.id) && valid_id(&intent.run);
    if !names_valid || intent.deadline_at_ms <= 0 {
        return Err(Error::Invalid);
    }
    Ok(())
}
pub fn digest(value: &impl Serialize) -> Result<String> {
    aq_playbook_host::model::digest(value).map_err(|_| Error::Invalid)
}
pub fn stable_id(domain: &str, namespace: Uuid, generation: i64, key: &str) -> Result<Uuid> {
    let bytes =
        canonical_bytes(&(domain, namespace, generation, key)).map_err(|_| Error::Invalid)?;
    let hash = hash_bytes(&bytes);
    let data = hex::decode(hash.strip_prefix("sha256:").ok_or(Error::Invalid)?)
        .map_err(|_| Error::Invalid)?;
    let mut id: [u8; 16] = data[..16].try_into().map_err(|_| Error::Invalid)?;
    id[6] = (id[6] & 15) | 0x80;
    id[8] = (id[8] & 63) | 0x80;
    Ok(Uuid::from_bytes(id))
}

pub fn grant_identity(value: &Authority) -> Result<(Uuid, i64)> {
    let (id, revision) = grant_actor(value)?;
    if value != &authority(id, revision) {
        return Err(Error::Forbidden);
    }
    Ok((id, revision))
}
/// Actor parsing is not authorization. Every profile2 callback separately
/// compares full authority/capabilities with the locked immutable grant.
pub fn grant_actor(value: &Authority) -> Result<(Uuid, i64)> {
    let suffix = value
        .actor
        .strip_prefix("aq.playbook.grant/")
        .ok_or(Error::Forbidden)?;
    let (id, revision) = suffix.split_once('/').ok_or(Error::Forbidden)?;
    let id: Uuid = id.parse().map_err(|_| Error::Forbidden)?;
    let revision: i64 = revision.parse().map_err(|_| Error::Forbidden)?;
    if id.is_nil() || revision <= 0 {
        return Err(Error::Forbidden);
    }
    let project = cfg!(feature = "scoped_playbooks")
        && value.scope.strip_prefix("project:").is_some_and(|raw| {
            raw.parse::<Uuid>()
                .is_ok_and(|id| !id.is_nil() && id.to_string() == raw)
        });
    if value.actor != authority(id, revision).actor || (value.scope != "project" && !project) {
        return Err(Error::Forbidden);
    }
    Ok((id, revision))
}
/// The refusal of a rollback whose target cannot be restored: which
/// artifact, that nothing changed, and how to recover.
fn rollback_unavailable(code: &str, artifact: &str) -> serde_json::Value {
    json!({"code": code, "disposition": "refused", "retryable": false, "artifact": artifact,
           "message": format!("The recorded rollback target {artifact} is no longer installed and AQ \
               keeps no copy of it. Nothing was changed: the binding keeps its current artifact and \
               its rollback history. Install that artifact again (POST /api/playbooks/artifacts) \
               and retry the rollback, or activate another artifact.")})
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let code = self.to_string();
        let unknown = self == Error::Unknown;
        let retryable = self == Error::Overloaded;
        let status = match self {
            Error::Invalid => StatusCode::BAD_REQUEST,
            Error::Forbidden | Error::DeadlineExpired | Error::DeadlineElapsed => {
                StatusCode::NOT_FOUND
            }
            Error::Conflict | Error::PublicationHeld | Error::Fenced | Error::Refused(_) => {
                StatusCode::CONFLICT
            }
            Error::RollbackUnavailable(ref artifact) => {
                return (
                    StatusCode::CONFLICT,
                    Json(rollback_unavailable(&code, artifact)),
                )
                    .into_response();
            }
            Error::Overloaded => StatusCode::TOO_MANY_REQUESTS,
            Error::Unknown => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status,Json(json!({"code":code,"disposition":if unknown{"unknown"}else{"refused"},"retryable":retryable}))).into_response()
    }
}

#[cfg(test)]
mod failure_class_tests {
    use super::{Error, FailureClass};

    /// A deadline is never reported as stale authority, and the class an
    /// operator sees tells waiting apart from changing the grant.
    #[test]
    fn each_host_error_has_one_operator_class() {
        let cases = [
            (Error::DeadlineExpired, FailureClass::Timeout),
            (Error::DeadlineElapsed, FailureClass::Timeout),
            (Error::Forbidden, FailureClass::StaleAuthority),
            (Error::Fenced, FailureClass::StaleAuthority),
            (Error::Overloaded, FailureClass::Unavailable),
            (Error::Unknown, FailureClass::Unavailable),
            (Error::Invalid, FailureClass::Permanent),
            (Error::Conflict, FailureClass::Permanent),
            (
                Error::RollbackUnavailable("digest".into()),
                FailureClass::Permanent,
            ),
        ];
        for (error, class) in cases {
            assert_eq!(error.class(), class, "{error}");
        }
        assert_eq!(
            Error::DeadlineElapsed.to_string(),
            aq_playbook_host::HOST_DEADLINE_ELAPSED
        );
        assert_ne!(
            Error::DeadlineElapsed.to_string(),
            Error::Forbidden.to_string()
        );
        // The host may retire a routing run only on the expiry before dispatch.
        assert_ne!(
            aq_playbook_host::HOST_DEADLINE_ELAPSED,
            aq_playbook_host::HOST_DEADLINE_EXPIRED
        );
        assert_eq!(FailureClass::StaleAuthority.as_str(), "stale_authority");
    }
}

#[test]
fn grant_actor_recognizes_only_canonical_enabled_project_scopes() {
    let id = Uuid::from_u128(23);
    let mut grant = authority(id, 1);
    assert_eq!(grant_actor(&grant).unwrap(), (id, 1));
    grant.scope = format!("project:{id}");
    assert_eq!(
        grant_actor(&grant).is_ok(),
        cfg!(feature = "scoped_playbooks")
    );
    for bad in [
        "project:",
        "project:untrusted",
        "project:00000000-0000-0000-0000-000000000000",
        "project:00000000000000000000000000000001",
    ] {
        grant.scope = bad.into();
        assert!(grant_actor(&grant).is_err());
    }
}

#[cfg(feature = "project_environments")]
pub mod placement_preflight;
pub mod workspace_scope;
