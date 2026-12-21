//! `POST /v1/worker/profiled/source-custody`: the enrolled worker's authenticated statement
//! about local source custody of one of its own stopped attempts.
//!
//! The report is keyed to the original assignment (attempt ID and assignment generation) and
//! the attempt's recorded stop receipt. `absent` means the worker holds no checkout, sandbox,
//! quarantined copy, unpushed bundle or other local copy of the attempt's source. `present`
//! means it still holds one, so the attempt goes to recovery, not to a source-loss disposition.
//! Only the node credential of the attempt's own node, from the node's current boot, is accepted.
//!
//! The only write is the immutable report row (`profiled_stopped_source_custody`). The attempt,
//! its stop, its assignment, its claim and its retention are unchanged, and a refusal writes
//! nothing. The owner's stopped source-loss disposition
//! ([`super::disposition::source_loss`]) reads the newest report.
use crate::{AppState, admin_api::ApiJson, error::AppError, worker_api::AuthenticatedNode};
use aq_admission::Digest;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::HeaderMap,
    routing::post,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

pub const SCHEMA_VERSION: u32 = 1;
pub const ROUTE: &str = "/v1/worker/profiled/source-custody";
const MAX_BYTES: usize = 4096;
/// A worker clock this far ahead of the server is refused rather than trusted.
const CLOCK_SKEW_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalCustody {
    Absent,
    Present,
}
impl LocalCustody {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Present => "present",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub schema_version: u32,
    /// Node-scoped idempotency key; retry with the same bytes after any transport failure.
    pub operation_id: Uuid,
    /// The reporting worker's current boot.
    pub boot_id: Uuid,
    pub attempt_id: Uuid,
    /// The original assignment generation from the attempt's launch binding.
    pub assignment_generation: u64,
    /// Hex SHA-256 of the attempt's recorded stop receipt (`CurrentPhase::Stopped`).
    pub stop_receipt_digest: String,
    pub local_custody: LocalCustody,
    /// When the worker inspected its local state.
    pub observed_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema_version: u32,
    pub operation_id: Uuid,
    pub node_id: Uuid,
    pub boot_id: Uuid,
    pub attempt_id: Uuid,
    pub assignment_generation: u64,
    pub stop_receipt_digest: String,
    pub local_custody: LocalCustody,
    pub observed_at_ms: u64,
    pub request_digest: Digest,
    pub recorded_at_ms: u64,
}

pub(crate) fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

impl Report {
    /// Shape only; it says nothing about ownership or what the server recorded.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != SCHEMA_VERSION {
            return Err("schema_version");
        }
        if self.operation_id.is_nil() || self.boot_id.is_nil() || self.attempt_id.is_nil() {
            return Err("nil identity");
        }
        if self.assignment_generation == 0 || self.assignment_generation > i64::MAX as u64 {
            return Err("assignment_generation");
        }
        if !hex64(&self.stop_receipt_digest) {
            return Err("stop_receipt_digest");
        }
        if self.observed_at_ms == 0 || self.observed_at_ms > i64::MAX as u64 {
            return Err("observed_at_ms");
        }
        Ok(())
    }
    /// Canonical (sorted-key) JSON digest; an exact retry has the same digest.
    pub fn digest(&self) -> Result<Digest, &'static str> {
        let mut value = serde_json::to_value(self).map_err(|_| "encoding")?;
        value.sort_all_objects();
        Ok(Digest::of(
            &serde_json::to_vec(&value).map_err(|_| "encoding")?,
        ))
    }
}

/// Typed refusals. Each leaves server state unchanged; the worker keeps whatever it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The attempt is not this node's (indistinguishable from no such attempt).
    UnknownAttempt,
    /// The report names a boot other than the node's current one.
    StaleBoot,
    AssignmentMismatch,
    /// The attempt has no verified stop receipt yet.
    StopNotRecorded,
    StopReceiptMismatch,
    /// The worker clock is ahead of the server's by more than the allowed skew.
    ObservedInFuture,
    /// The same operation ID was recorded with different bytes.
    OperationConflict,
}
impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownAttempt => "source_custody_unknown_attempt",
            Self::StaleBoot => "source_custody_stale_boot",
            Self::AssignmentMismatch => "source_custody_assignment_mismatch",
            Self::StopNotRecorded => "source_custody_stop_not_recorded",
            Self::StopReceiptMismatch => "source_custody_stop_receipt_mismatch",
            Self::ObservedInFuture => "source_custody_observed_in_future",
            Self::OperationConflict => "source_custody_operation_conflict",
        }
    }
    fn detail(self) -> &'static str {
        match self {
            Self::UnknownAttempt => "this node owns no such attempt",
            Self::StaleBoot => "report from the node's current boot",
            Self::AssignmentMismatch => {
                "send the assignment generation from the attempt's launch binding"
            }
            Self::StopNotRecorded => "report the guardian stop or reconcile, then retry",
            Self::StopReceiptMismatch => "send the stop receipt digest from reconcile",
            Self::ObservedInFuture => "the worker clock is ahead of the server; retry later",
            Self::OperationConflict => {
                "retry with the original request bytes of the recorded operation"
            }
        }
    }
}
impl From<Refusal> for AppError {
    fn from(r: Refusal) -> Self {
        AppError::SourceLossRefused(r.code(), r.detail().into())
    }
}

fn db(error: sqlx::Error) -> AppError {
    crate::error::db(error)
}

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(ROUTE, post(report_route))
        .layer(DefaultBodyLimit::max(MAX_BYTES))
        .with_state(state.control_view())
}
async fn report_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(report): ApiJson<Report>,
) -> Result<Json<Receipt>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    Ok(Json(record(&state, &node, &report).await?))
}

/// Node credential only: a delegated attempt permit is execution authority, not custody.
pub async fn record(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &Report,
) -> Result<Receipt, AppError> {
    if node.delegated().is_some() {
        return Err(AppError::Forbidden(
            "local source custody reports require the node credential".into(),
        ));
    }
    report
        .validate()
        .map_err(|m| AppError::BadRequest(format!("invalid source custody report: {m}")))?;
    let digest = report.digest().map_err(|_| AppError::Internal)?;
    let now = u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|ms| *ms > 0)
        .ok_or(AppError::Internal)?;
    let attempt = report.attempt_id;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for sql in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='5s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(db)?;
    }
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let row = sqlx::query(
        "SELECT a.node_id,(l.launch_binding->>'assignment_generation')::bigint AS generation,h.state
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1 AND a.kind='profiled_v1' FOR SHARE OF a,h",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    // Ownership first: a node learns nothing of another node's attempt, a replay included.
    let Some(row) = row.filter(|r| r.get::<Uuid, _>("node_id") == node.id()) else {
        return Err(Refusal::UnknownAttempt.into());
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!(
            "aq.stopped-source-custody:{}:{}",
            node.id(),
            report.operation_id
        ))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let stored: Option<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT request_digest,receipt FROM profiled_stopped_source_custody
         WHERE node_id=$1 AND operation_id=$2",
    )
    .bind(node.id())
    .bind(report.operation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some((stored_digest, receipt)) = stored {
        if stored_digest != digest.as_str() {
            return Err(Refusal::OperationConflict.into());
        }
        tx.commit().await.map_err(db)?;
        return serde_json::from_value(receipt).map_err(|_| AppError::Internal);
    }
    let boot: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}')
         FROM nodes n LEFT JOIN execution_nodes e ON e.node_id=n.id
         LEFT JOIN delegated_node_boots d ON d.node_id=n.id
         WHERE n.id=$1 AND n.revoked_at IS NULL",
    )
    .bind(node.id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .flatten();
    if boot.and_then(|b| b.parse::<Uuid>().ok()) != Some(report.boot_id) {
        return Err(Refusal::StaleBoot.into());
    }
    let generation: Option<i64> = row.get("generation");
    if generation.and_then(|g| u64::try_from(g).ok()) != Some(report.assignment_generation) {
        return Err(Refusal::AssignmentMismatch.into());
    }
    let hot: serde_json::Value = row.get("state");
    let stop: Option<String> = sqlx::query_scalar(
        "SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let recorded_stop = hot["status"] == "finished"
        && hot["stop"]["kind"] == "stopped"
        && stop.is_some()
        && hot["stop"]["receipt"]["digest"].as_str() == stop.as_deref();
    if !recorded_stop {
        return Err(Refusal::StopNotRecorded.into());
    }
    if stop.as_deref() != Some(report.stop_receipt_digest.as_str()) {
        return Err(Refusal::StopReceiptMismatch.into());
    }
    if report.observed_at_ms > now.saturating_add(CLOCK_SKEW_MS) {
        return Err(Refusal::ObservedInFuture.into());
    }
    let receipt = Receipt {
        schema_version: SCHEMA_VERSION,
        operation_id: report.operation_id,
        node_id: node.id(),
        boot_id: report.boot_id,
        attempt_id: attempt,
        assignment_generation: report.assignment_generation,
        stop_receipt_digest: report.stop_receipt_digest.clone(),
        local_custody: report.local_custody,
        observed_at_ms: report.observed_at_ms,
        request_digest: digest.clone(),
        recorded_at_ms: now,
    };
    sqlx::query(
        "INSERT INTO profiled_stopped_source_custody(node_id,operation_id,attempt_id,boot_id,
            assignment_generation,stop_receipt_digest,local_custody,request_digest,receipt,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(node.id())
    .bind(report.operation_id)
    .bind(attempt)
    .bind(report.boot_id)
    .bind(report.assignment_generation as i64)
    .bind(&report.stop_receipt_digest)
    .bind(report.local_custody.as_str())
    .bind(digest.as_str())
    .bind(serde_json::to_value(&receipt).map_err(|_| AppError::Internal)?)
    .bind(now as i64)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(%attempt, node = %node.id(), custody = report.local_custody.as_str(),
        "local source custody of a stopped attempt reported; nothing changed");
    Ok(receipt)
}
