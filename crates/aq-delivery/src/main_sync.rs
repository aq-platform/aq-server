//! Following main (spec 0016 §4). Central aq-git
//! syncs a project's default branch from its remote and retains the head
//! (`repo.retain_ref`). This module makes that call, records each retained
//! head in `profiled_main_syncs`, and answers two questions: which head an
//! offer starts from, and whether a handle is one a sync returned for a head.
//! It decides nothing about results. Every limit is a Settings value
//! (`delivery-limits`).
use crate::{DeliveryError, OperationContext, Result, protocol::WireResult, source_checks::hex40};
use aq_role_settings::delivery::DeliveryLimits;
use aq_role_settings::refusals::SourceFailure;
use aq_worker_protocol::ObjectId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor, PgPool, Row};
use uuid::Uuid;

mod ancestry;
mod follower;
pub mod retain_state;
pub use ancestry::{OfferAncestry, commit_contains};
pub use follower::{MainFollower, RetainProgress, sync_bound};
pub use retain_state::{GitRefusal, Park, RetainOperation, RetainState};

/// The named ref of one repository binding that a project follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub project_id: Uuid,
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub reference: String,
}
impl Scope {
    pub fn new(
        project_id: Uuid,
        repository_id: Uuid,
        binding_generation: u64,
        reference: &str,
    ) -> Self {
        let reference = reference.to_owned();
        Self {
            project_id,
            repository_id,
            binding_generation,
            reference,
        }
    }
    fn valid_identity(&self) -> bool {
        !self.project_id.is_nil()
            && !self.repository_id.is_nil()
            && (1..=i64::MAX as u64).contains(&self.binding_generation)
    }
    fn valid_branch(&self) -> bool {
        self.reference.starts_with("refs/heads/")
            && self.reference.len() <= 1024
            && !self.reference.chars().any(char::is_control)
    }
    fn validate(&self) -> Result<()> {
        if !self.valid_identity() || !self.valid_branch() {
            return Err(DeliveryError::InvalidInput("invalid main sync scope"));
        }
        Ok(())
    }
}

/// The retained commit and handle named by an admission at its observation time.
#[derive(Clone, Copy)]
pub struct ObservedHead<'a> {
    pub head: &'a str,
    pub handle: Uuid,
    pub observed_at_ms: u64,
}

/// One head central aq-git synced from the remote and retained for a scope.
/// It is also the evidence an admission carries for a followed named ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MainSync {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub reference: String,
    /// The retained commit (40 lowercase hex digits).
    pub head: String,
    /// The aq-git retention handle `repo.retain_ref` returned for `head`.
    pub retention_handle: Uuid,
    /// When aq-git synced the ref (its reply), in milliseconds.
    pub synced_at_ms: u64,
}
impl MainSync {
    pub fn scope(&self) -> Scope {
        Scope {
            project_id: self.project_id,
            repository_id: self.repository_id,
            binding_generation: self.binding_generation,
            reference: self.reference.clone(),
        }
    }
    pub fn validate(&self) -> bool {
        self.schema_version == 1
            && self.scope().validate().is_ok()
            && hex40(&self.head)
            && !self.retention_handle.is_nil()
            && (1..=i64::MAX as u64).contains(&self.synced_at_ms)
    }
    /// Synced less than `freshness_ms` before `now_ms`, and not after it.
    pub fn fresh(&self, now_ms: u64, freshness_ms: u64) -> bool {
        now_ms >= self.synced_at_ms && now_ms - self.synced_at_ms < freshness_ms
    }
    /// This record independently confirms the scope, retained commit, handle and observation time.
    pub fn proves(&self, scope: &Scope, observation: ObservedHead<'_>) -> bool {
        self.validate()
            && self.scope() == *scope
            && self.head == observation.head
            && self.retention_handle == observation.handle
            && self.synced_at_ms <= observation.observed_at_ms
    }
}

/// Check the admission observation against a serialized [`MainSync`].
pub fn proves(evidence: Option<&Value>, scope: &Scope, observation: ObservedHead<'_>) -> bool {
    evidence
        .and_then(|value| serde_json::from_value::<MainSync>(value.clone()).ok())
        .is_some_and(|synced| synced.proves(scope, observation))
}

/// The `repo.retain_ref` result: `{ref, head:{algorithm,hex}, retention_handle, synced_at_ms}`.
#[derive(Debug, Clone, Deserialize)]
struct Retained {
    #[serde(rename = "ref")]
    reference: String,
    head: ObjectId,
    retention_handle: Uuid,
    synced_at_ms: u64,
}
impl WireResult for Retained {
    fn validate(&self, _: &OperationContext, _: &str, params: &Value) -> bool {
        params["ref"] == self.reference.as_str()
            && hex40(&self.head.hex)
            && !self.retention_handle.is_nil()
            && (1..=i64::MAX as u64).contains(&self.synced_at_ms)
    }
}

/// The delivery limits from Settings (their defaults until saved).
pub async fn limits(pool: &PgPool) -> Result<DeliveryLimits> {
    aq_role_settings::delivery_limits(pool)
        .await
        .map(|(limits, _)| limits)
        .map_err(|error| match error {
            aq_role_settings::Error::Database(error) => DeliveryError::Database(error),
            _ => DeliveryError::InvalidInput("delivery limits unavailable"),
        })
}

/// Safe categories for scheduling. Receipt and database payloads stay private.
pub fn source_failure(error: &DeliveryError) -> SourceFailure {
    match error {
        DeliveryError::Transport => SourceFailure::GitTransport,
        DeliveryError::Protocol => SourceFailure::GitProtocol,
        DeliveryError::Database(_) => SourceFailure::SourceDatabase,
        DeliveryError::GitReadBusy { .. } => SourceFailure::GitReadBusy,
        DeliveryError::GitReadRefused { .. } => SourceFailure::GitOperationFailed,
        DeliveryError::ObservationExpired => SourceFailure::ObservationExpired,
        _ => SourceFailure::InvalidObservation,
    }
}

/// The sanitized class of the remote failure behind an aq-git refusal, such as
/// `remote_unavailable` after `git fetch` exited non-zero: one of a closed set
/// of identifiers read from aq-git's message and details (git's stderr). The
/// text itself is never kept, so no remote URL or credential can leak.
pub fn remote_failure_class(error: &crate::GitError) -> Option<&'static str> {
    let mut text = error.message.to_ascii_lowercase();
    detail_strings(&error.details, &mut text);
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if let Some(class) = http_status_class(&text) {
        return Some(class);
    }
    if has(&["ssl", "tls", "certificate", "gnutls"]) {
        Some("tls")
    } else if has(&[
        "could not resolve host",
        "name or service not known",
        "temporary failure in name resolution",
        "nodename nor servname",
        "dns",
    ]) {
        Some("dns")
    } else if has(&["timed out", "timeout"]) {
        Some("connect_timeout")
    } else if has(&["connection refused"]) {
        Some("connection_refused")
    } else if has(&["network is unreachable", "no route to host"]) {
        Some("network_unreachable")
    } else if has(&[
        "connection reset",
        "early eof",
        "unexpected disconnect",
        "broken pipe",
    ]) {
        Some("connection_reset")
    } else if has(&[
        "authentication failed",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "permission denied",
    ]) {
        Some("auth")
    } else if has(&["repository not found", "not found"]) {
        Some("repository_not_found")
    } else {
        None
    }
}

/// The string values of aq-git's details (not their keys), lowercased.
fn detail_strings(value: &serde_json::Value, text: &mut String) {
    match value {
        serde_json::Value::String(s) => {
            text.push('\n');
            text.push_str(&s.to_ascii_lowercase());
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| detail_strings(v, text)),
        serde_json::Value::Object(map) => map.values().for_each(|v| detail_strings(v, text)),
        _ => {}
    }
}

/// `http_<status>` for git's "The requested URL returned error: <status>".
fn http_status_class(text: &str) -> Option<&'static str> {
    let at = text.find("returned error:")? + "returned error:".len();
    let status = text[at..].trim_start().get(..3)?;
    Some(match status {
        "400" => "http_400",
        "401" => "http_401",
        "403" => "http_403",
        "404" => "http_404",
        "408" => "http_408",
        "429" => "http_429",
        "500" => "http_500",
        "502" => "http_502",
        "503" => "http_503",
        "504" => "http_504",
        s if s.bytes().all(|b| b.is_ascii_digit()) => "http_error",
        _ => return None,
    })
}

/// Serialize a main sync with a decision based on the scope's latest head.
pub async fn lock_scope(db: &mut PgConnection, scope: &Scope) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 234))")
        .bind(format!(
            "{}:{}:{}:{}",
            scope.project_id, scope.repository_id, scope.binding_generation, scope.reference
        ))
        .execute(db)
        .await?;
    Ok(())
}

/// Record one retained head. A handle keeps the head it was first recorded
/// with; aq-git reuses a handle only for an unchanged head.
pub async fn record(pool: &PgPool, synced: &MainSync, now_ms: u64) -> Result<()> {
    if !synced.validate() || now_ms > i64::MAX as u64 {
        return Err(DeliveryError::InvalidInput("invalid main sync"));
    }
    let mut tx = pool.begin().await?;
    lock_scope(&mut tx, &synced.scope()).await?;
    let kept: Option<String> = sqlx::query_scalar(
        "INSERT INTO profiled_main_syncs(project_id,repository_id,binding_generation,reference,\
         retention_handle,head,synced_at_ms,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8) \
         ON CONFLICT(project_id,repository_id,binding_generation,reference,retention_handle) \
         DO UPDATE SET synced_at_ms=GREATEST(profiled_main_syncs.synced_at_ms,EXCLUDED.synced_at_ms),\
         recorded_at_ms=EXCLUDED.recorded_at_ms WHERE profiled_main_syncs.head=EXCLUDED.head \
         RETURNING head",
    )
    .bind(synced.project_id)
    .bind(synced.repository_id)
    .bind(synced.binding_generation as i64)
    .bind(&synced.reference)
    .bind(synced.retention_handle)
    .bind(&synced.head)
    .bind(synced.synced_at_ms as i64)
    .bind(now_ms as i64)
    .fetch_optional(&mut *tx)
    .await?;
    if kept.as_deref() != Some(synced.head.as_str()) {
        return Err(DeliveryError::IdempotencyConflict);
    }
    tx.commit().await?;
    Ok(())
}

/// The most recently synced head recorded for `scope`.
pub async fn latest<'e>(executor: impl PgExecutor<'e>, scope: &Scope) -> Result<Option<MainSync>> {
    scope.validate()?;
    let row = sqlx::query(
        "SELECT head,retention_handle,synced_at_ms FROM profiled_main_syncs \
         WHERE project_id=$1 AND repository_id=$2 AND binding_generation=$3 AND reference=$4 \
         ORDER BY synced_at_ms DESC,recorded_at_ms DESC LIMIT 1",
    )
    .bind(scope.project_id)
    .bind(scope.repository_id)
    .bind(scope.binding_generation as i64)
    .bind(&scope.reference)
    .fetch_optional(executor)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let synced = MainSync {
        schema_version: 1,
        project_id: scope.project_id,
        repository_id: scope.repository_id,
        binding_generation: scope.binding_generation,
        reference: scope.reference.clone(),
        head: row.get("head"),
        retention_handle: row.get("retention_handle"),
        synced_at_ms: u64::try_from(row.get::<i64, _>("synced_at_ms"))
            .map_err(|_| DeliveryError::Protocol)?,
    };
    if !synced.validate() {
        return Err(DeliveryError::Protocol);
    }
    Ok(Some(synced))
}

/// `handle` is one a sync of `scope` returned for exactly `head`.
pub async fn accepts<'e>(
    executor: impl PgExecutor<'e>,
    scope: &Scope,
    handle: Uuid,
    head: &str,
) -> Result<bool> {
    scope.validate()?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_main_syncs WHERE project_id=$1 AND repository_id=$2 \
         AND binding_generation=$3 AND reference=$4 AND retention_handle=$5 AND head=$6)",
    )
    .bind(scope.project_id)
    .bind(scope.repository_id)
    .bind(scope.binding_generation as i64)
    .bind(&scope.reference)
    .bind(handle)
    .bind(head)
    .fetch_one(executor)
    .await?)
}

/// The scopes of `projects` (project, followed named ref) whose execution
/// binding exists and is enabled.
pub async fn bound(pool: &PgPool, projects: &[(Uuid, String)]) -> Result<Vec<Scope>> {
    let ids: Vec<Uuid> = projects.iter().map(|(id, _)| *id).collect();
    let rows = sqlx::query(
        "SELECT project_id,binding FROM project_execution_bindings WHERE project_id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut scopes = Vec::new();
    for row in rows {
        let (project, binding): (Uuid, Value) = (row.get("project_id"), row.get("binding"));
        let repository = binding["repository_id"]
            .as_str()
            .and_then(|s| s.parse().ok());
        let generation = binding["repository_binding_generation"].as_u64();
        let (Some(repository_id), Some(binding_generation)) = (repository, generation) else {
            continue;
        };
        if binding["enabled"] != true {
            continue;
        }
        for (_, reference) in projects.iter().filter(|(id, _)| *id == project) {
            scopes.push(Scope {
                project_id: project,
                repository_id,
                binding_generation,
                reference: reference.clone(),
            });
        }
    }
    Ok(scopes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol;
    use serde_json::json;
    fn synced() -> MainSync {
        MainSync {
            schema_version: 1,
            project_id: Uuid::new_v4(),
            repository_id: Uuid::new_v4(),
            binding_generation: 2,
            reference: "refs/heads/main".into(),
            head: "a".repeat(40),
            retention_handle: Uuid::new_v4(),
            synced_at_ms: 1000,
        }
    }
    #[test]
    fn a_record_is_fresh_only_inside_the_settings_window() {
        let s = synced();
        assert!(s.fresh(1000, 30_000));
        assert!(s.fresh(30_999, 30_000));
        assert!(!s.fresh(31_000, 30_000));
        assert!(!s.fresh(999, 30_000), "synced after now is not fresh");
        assert!(s.fresh(1500, 1000) && !s.fresh(2000, 1000));
    }
    #[test]
    fn a_record_proves_only_its_exact_scope_head_and_handle() {
        let s = synced();
        let scope = s.scope();
        let observed = ObservedHead {
            head: &s.head,
            handle: s.retention_handle,
            observed_at_ms: 1000,
        };
        assert!(s.proves(&scope, observed));
        assert!(
            !s.proves(
                &scope,
                ObservedHead {
                    observed_at_ms: 999,
                    ..observed
                }
            ),
            "observed before the sync"
        );
        let later = ObservedHead {
            observed_at_ms: 2000,
            ..observed
        };
        assert!(!s.proves(
            &scope,
            ObservedHead {
                head: &"b".repeat(40),
                ..later
            }
        ));
        assert!(!s.proves(
            &scope,
            ObservedHead {
                handle: Uuid::new_v4(),
                ..later
            }
        ));
        let mut other = scope.clone();
        other.reference = "refs/heads/other".into();
        assert!(!s.proves(&other, later));
        other = scope.clone();
        other.binding_generation = 3;
        assert!(!s.proves(&other, later));
    }

    #[test]
    fn malformed_sync_evidence_is_rejected() {
        let s = synced();
        for bad in [
            MainSync {
                schema_version: 2,
                ..s.clone()
            },
            MainSync {
                head: "0".repeat(40),
                ..s.clone()
            },
            MainSync {
                retention_handle: Uuid::nil(),
                ..s.clone()
            },
            MainSync {
                synced_at_ms: 0,
                ..s.clone()
            },
            MainSync {
                reference: "refs/tags/v1".into(),
                ..s.clone()
            },
        ] {
            assert!(!bad.validate(), "{bad:?}");
        }
    }
    #[test]
    fn the_retain_ref_reply_must_name_the_requested_ref_and_a_real_handle() {
        let context = OperationContext {
            operation_id: Uuid::new_v4(),
            repository_id: Uuid::new_v4(),
            binding_generation: 1,
        };
        let params = json!({"ref":"refs/heads/main"});
        let reply = |result: Value| {
            let mut raw = serde_json::to_vec(&json!({"protocol_version":1,
                "request_id":context.operation_id,"operation_id":context.operation_id,
                "ok":true,"result":result}))
            .unwrap();
            raw.push(b'\n');
            protocol::decode::<Retained>(raw, &context, "repo.retain_ref", &params)
        };
        let valid = json!({"ref":"refs/heads/main","head":{"algorithm":"sha1","hex":"a".repeat(40)},
            "retention_handle":Uuid::new_v4(),"synced_at_ms":1000});
        assert!(reply(valid.clone()).unwrap().outcome.is_ok());
        for (field, bad) in [
            ("ref", json!("refs/heads/other")),
            ("head", json!({"algorithm":"sha1","hex":"0".repeat(40)})),
            ("head", json!({"algorithm":"sha256","hex":"a".repeat(64)})),
            ("retention_handle", json!(Uuid::nil())),
            ("synced_at_ms", json!(0)),
        ] {
            let mut value = valid.clone();
            value[field] = bad;
            assert!(reply(value).is_err(), "{field}");
        }
    }

    fn git_error(message: &str, details: serde_json::Value) -> crate::GitError {
        serde_json::from_value(json!({"code": "remote_unavailable", "message": message,
            "details": details, "retry": "manual"}))
        .unwrap()
    }

    #[test]
    fn remote_failures_are_reduced_to_a_closed_class() {
        let cases = [
            (
                "fatal: unable to access 'https://h/r.git/': Could not resolve host: h",
                Some("dns"),
            ),
            (
                "Failed to connect to h port 443 after 130000 ms: Connection timed out",
                Some("connect_timeout"),
            ),
            (
                "Failed to connect to h port 443: Connection refused",
                Some("connection_refused"),
            ),
            (
                "SSL certificate problem: unable to get local issuer certificate",
                Some("tls"),
            ),
            ("The requested URL returned error: 403", Some("http_403")),
            ("The requested URL returned error: 503", Some("http_503")),
            ("The requested URL returned error: 418", Some("http_error")),
            (
                "could not read Username for 'https://h': terminal prompts disabled",
                Some("auth"),
            ),
            (
                "Failed to connect to h port 443: Network is unreachable",
                Some("network_unreachable"),
            ),
            (
                "RPC failed; curl 56 Recv failure: Connection reset by peer",
                Some("connection_reset"),
            ),
            ("something else entirely", None),
        ];
        for (stderr, class) in cases {
            // aq-git may put git's stderr in its message or in a details string.
            assert_eq!(
                remote_failure_class(&git_error(stderr, json!({}))),
                class,
                "{stderr}"
            );
            assert_eq!(
                remote_failure_class(&git_error("git fetch failed", json!({"stderr": [stderr]}))),
                class,
                "{stderr}"
            );
        }
        // Detail keys are not classified, only their values.
        assert_eq!(
            remote_failure_class(&git_error("git fetch failed", json!({"timeout_ms": 5}))),
            None
        );
    }
}
