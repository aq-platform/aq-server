//! Central absence of execution authorization. This never claims physical stop.
use crate::{AppState, error::AppError};
use aq_admission::{ArtifactRef, Digest, LaunchBinding, Text};
use serde::Deserialize;
use sqlx::Row;
use uuid::Uuid;
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCheckpoint {
    pub task_checkpoint_transfers: u32,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectCheckpoint {
    pub graph_operations: u32,
    pub created_records: u32,
    pub observation_sources: u32,
    pub observation_events: u32,
    pub mailbox_receipts: u32,
    pub uncertain_deliveries: u32,
    pub session_messages: u32,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureProof {
    pub schema_version: u32,
    pub closure_id: Uuid,
    pub operation_id: Uuid,
    pub binding: LaunchBinding,
    pub observed_record_revision: u64,
    pub closed_at_ms: u64,
    pub reason: String,
    pub applicable_deadline_ms: u64,
    pub material_leases_revoked: Vec<Uuid>,
    pub pending_deliveries_staled: Vec<Uuid>,
    pub pending_deliveries_staled_count: u32,
    pub source_checkpoint: SourceCheckpoint,
    pub effect_checkpoint: EffectCheckpoint,
}
impl ClosureProof {
    fn require_absence(&self, attempt: Uuid) -> Result<(), AppError> {
        if self.binding.attempt_id != attempt
            || self.schema_version != 1
            || self.closure_id.is_nil()
            || self.operation_id.is_nil()
            || self.observed_record_revision == 0
            || self.applicable_deadline_ms == 0
            || self.closed_at_ms < self.applicable_deadline_ms
            || ![
                "offer_expired",
                "preparation_expired",
                "cancelled",
                "worker_declined",
            ]
            .contains(&self.reason.as_str())
            || self.material_leases_revoked.len() > 64
            || self.material_leases_revoked.iter().any(Uuid::is_nil)
            || self.pending_deliveries_staled.len() > 256
            || self.pending_deliveries_staled.iter().any(Uuid::is_nil)
            || self.pending_deliveries_staled_count as usize != self.pending_deliveries_staled.len()
            || self.source_checkpoint.task_checkpoint_transfers != 0
            || [
                self.effect_checkpoint.graph_operations,
                self.effect_checkpoint.created_records,
                self.effect_checkpoint.observation_sources,
                self.effect_checkpoint.observation_events,
                self.effect_checkpoint.mailbox_receipts,
                self.effect_checkpoint.uncertain_deliveries,
                self.effect_checkpoint.session_messages,
            ]
            .iter()
            .any(|count| *count != 0)
        {
            return Err(AppError::Internal);
        }
        Ok(())
    }
}
pub struct Closure {
    pub proof: ClosureProof,
    pub artifact: ArtifactRef,
    pub bytes: Vec<u8>,
    pub changed: bool,
}
/// Trusted internal expiry owner; HTTP callers must use authenticated node
/// context and its locked credential recheck before invoking the locked variant.
pub async fn close_expired(
    state: &AppState,
    node: Uuid,
    attempt: Uuid,
) -> Result<Option<Closure>, AppError> {
    let mut tx = state
        .store
        .pool
        .begin()
        .await
        .map_err(|_| AppError::Internal)?;
    // Bound contention for housekeeping as well as direct internal callers.
    // Expiry is sampled only after node ownership below; a lock wait cannot
    // manufacture an earlier proof or authorize a grant.
    for sql in [
        "SET LOCAL lock_timeout='250ms'",
        "SET LOCAL statement_timeout='2s'",
    ] {
        sqlx::query(sql)
            .execute(&mut *tx)
            .await
            .map_err(|_| AppError::Internal)?;
    }
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| AppError::Internal)?
        .ok_or_else(|| AppError::NotFound("node not found".into()))?;
    let result = close_locked(state, &mut tx, node, attempt, None).await?;
    tx.commit().await.map_err(|_| AppError::Internal)?;
    if result.as_ref().is_some_and(|closure| closure.changed) {
        last_report(state, attempt).await;
    }
    Ok(result)
}

/// A window ran out on `attempt`: keeps how far its worker had come, for the
/// closure's detail in `task.work`. Best effort; the closure stands without it.
async fn last_report(state: &AppState, attempt: Uuid) {
    if !super::provider_limit::supported(state) {
        return;
    }
    const AT: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";
    let sql = format!(
        "INSERT INTO profiled_launch_errors(attempt_id,detail,reported_at_ms)
         SELECT a.attempt_id,COALESCE(
           (SELECT 'the server could not grant the prepared launch ('||(f.failure->>'stage')||': '||(f.failure->>'cause')||')'
              FROM profiled_phase_prepare_failures f WHERE f.attempt_id=a.attempt_id LIMIT 1),
           (SELECT 'the worker accepted the offer at '||to_char(to_timestamp(c.issued_at_ms/1000.0) AT TIME ZONE 'UTC',{AT})
                   ||' and reported nothing about its preparation after that'
              FROM profiled_v2_accepts c WHERE c.attempt_id=a.attempt_id LIMIT 1),
           'the worker never accepted the offer')
           ||'; the server last heard from its node at '
           ||COALESCE(to_char(n.last_seen_at AT TIME ZONE 'UTC',{AT}),'no time'),$2
           FROM execution_attempts a JOIN nodes n ON n.id=a.node_id WHERE a.attempt_id=$1
         ON CONFLICT(attempt_id) DO NOTHING"
    );
    let recorded = sqlx::query(&sql)
        .bind(attempt)
        .bind((state.clock)().timestamp_millis().max(1))
        .execute(&state.store.pool)
        .await;
    if let Err(error) = recorded {
        tracing::warn!(%attempt, ?error, "expired window's last worker report not recorded");
    }
}

/// `POST /v2/worker/launch-failure`: the node holding an offered or preparing
/// attempt will not launch it, and says at which stage and why. For a granted
/// launch that did not start it is the worker's error only ([`launch_error`]).
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decline {
    pub attempt_id: Uuid,
    pub stage: String,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
/// Retryable admission refusal, after the worker's bounded retries are exhausted.
pub const ADMISSION_RACE_REASON: &str = "admission_race";
pub const MAX_DECLINE_STAGE_BYTES: usize = 64;
pub const MAX_DECLINE_ERROR_BYTES: usize = 1024;

// Old workers attach the server's refusal to a preparation LaunchFailure. Match
// complete error-chain components, never a generic 409 or a partial reason.
fn legacy_admission_race(stage: &str, error: &str) -> bool {
    stage == "preparation"
        && error.split(": ").any(|part| {
            matches!(
                part.trim(),
                "pinned phase execution inputs changed"
                    | "capability snapshot changed"
                    | "installed capability snapshot changed"
            )
        })
}

/// The stages of the worker's own admission-race path (aq-worker #375): it
/// declines with one of them and sends no reason field.
fn race_stage(stage: &str) -> bool {
    matches!(stage, ADMISSION_RACE_REASON | "admission_race_exhausted")
}

/// A decline that says nothing about the node's harness, so it adds nothing to the
/// pair's launch failure streak: the node could not reach the server, or its sandbox
/// disk was below the headroom. Whole error-chain components, as the worker writes them.
fn outside_the_harness(error: &str) -> bool {
    error.split(": ").any(|part| {
        let part = part.trim();
        part.ends_with("transport failed")
            || part.contains("transport failed; ")
            || part == "sandbox_disk_headroom_unavailable"
    })
}

/// The worker's text for a 409 answer of a native endpoint. The control
/// failure on the wire is redacted to `conflict`, so the worker cannot name
/// the server's reason itself.
const NATIVE_CONFLICT: &str = "native endpoint returned 409 Conflict";

/// A preparation decline whose error chain holds the server's own 409.
fn server_refused_preparation(stage: &str, error: &str) -> bool {
    stage == "preparation" && error.split(": ").any(|part| part.trim() == NATIVE_CONFLICT)
}

/// The 409 a node got while preparing `attempt` came from the server's admission
/// fence when that fence still refuses the attempt: its frozen selection expired
/// or its inputs changed. The proposal (`/v1/worker/profiled-v2/proposal`), the
/// acceptance and the grant all run this fence first, and nothing was launched.
/// Such a refusal is an admission race, not a launch failure of the node and
/// harness. Read only: the transaction is rolled back. A fence that admits the
/// attempt, or an error other than a conflict, keeps the decline counted.
async fn admission_refuses(state: &AppState, node: Uuid, attempt: Uuid) -> bool {
    match fence_preparation(state, node, attempt).await {
        Ok(()) => false,
        Err(AppError::Conflict(reason)) => {
            tracing::info!(%attempt, node_id = %node, %reason,
                "declined preparation was refused by admission; not a launch failure");
            true
        }
        Err(error) => {
            tracing::warn!(%attempt, node_id = %node, ?error,
                "admission of a declined preparation not checked; counted as a launch failure");
            false
        }
    }
}

async fn fence_preparation(state: &AppState, node: Uuid, attempt: Uuid) -> Result<(), AppError> {
    let db = crate::error::db;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='3s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(db)?;
    }
    let row: Option<(Uuid, serde_json::Value, serde_json::Value)> = sqlx::query_as(
        "SELECT a.node_id,l.launch_binding,d.decision FROM execution_attempts a
           JOIN profiled_launches l USING(attempt_id)
           JOIN intelligence_decisions d ON d.decision_id=l.decision_id
          WHERE a.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((holder, binding, decision)) = row else {
        return Err(AppError::NotFound("attempt not found".into()));
    };
    if holder != node {
        return Err(AppError::Forbidden(
            "attempt is held by another node".into(),
        ));
    }
    let binding: LaunchBinding = serde_json::from_value(binding).map_err(|_| AppError::Internal)?;
    let decision: crate::intelligence::resolver::Decision =
        serde_json::from_value(decision).map_err(|_| AppError::Internal)?;
    let fenced =
        crate::intelligence::resolver::fence_for_preparation(state, &mut tx, &decision, &binding)
            .await;
    tx.rollback().await.map_err(db)?;
    fenced
}

/// Closes a declined attempt at once through [`close_locked`], with
/// `"<stage>: <error>"` as the closure's detail, prefixed by the optional
/// typed reason. Only the holding node may
/// decline, and only before a grant. A second decline, or one after another
/// no-grant closure, returns that closure unchanged.
pub async fn decline(
    state: &AppState,
    node: &crate::worker_api::AuthenticatedNode,
    request: &Decline,
) -> Result<Closure, AppError> {
    let (stage, error) = request.checked()?;
    // Checked before the closure below: the closed attempt is no longer admissible.
    let admission_race = request.reason.as_deref() == Some(ADMISSION_RACE_REASON)
        || race_stage(stage)
        || legacy_admission_race(stage, error)
        || (request.reason.is_none()
            && server_refused_preparation(stage, error)
            && admission_refuses(state, node.id(), request.attempt_id).await);
    // Every decline classified as an admission race carries the typed prefix, also a
    // legacy or fence-checked untyped one: the never-granted retry bound
    // (`aq_machine_control::attempts::counts`) reads it from the closure's detail, so
    // a race does not exhaust the task's bound while a real launch failure still does.
    let detail = match &request.reason {
        Some(reason) => format!("{reason}: {stage}: {error}"),
        None if admission_race && stage != ADMISSION_RACE_REASON => {
            format!("{ADMISSION_RACE_REASON}: {stage}: {error}")
        }
        None => format!("{stage}: {error}"),
    };
    let detail = bounded_detail(detail);
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    for sql in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='3s'",
    ] {
        sqlx::query(sql)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    }
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let holder: Option<(Uuid, String)> =
        sqlx::query_as("SELECT node_id,kind FROM execution_attempts WHERE attempt_id=$1")
            .bind(request.attempt_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    match holder {
        None => return Err(AppError::NotFound("attempt not found".into())),
        Some((holder, _)) if holder != node.id() => {
            return Err(AppError::Forbidden(
                "attempt is held by another node".into(),
            ));
        }
        Some((_, kind)) if kind != "profiled_v1" => {
            return Err(AppError::Conflict("not a native attempt".into()));
        }
        Some(_) => {}
    }
    // Read by profiled_close_ungranted (migration 322) for this transaction only.
    sqlx::query("SELECT set_config('aq.worker_decline',$1,true)")
        .bind(&detail)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::db)?;
    let closure = close_locked(state, &mut tx, node.id(), request.attempt_id, None)
        .await?
        .ok_or(AppError::Internal)?;
    tx.commit().await.map_err(crate::error::db)?;
    if closure.changed {
        tracing::warn!(attempt_id = %request.attempt_id, node_id = %node.id(), %stage, %error, admission_race, "worker declined the launch");
        if !admission_race && !outside_the_harness(error) {
            super::launch_health::failed(state, request.attempt_id, &detail).await;
        }
    }
    Ok(closure)
}

impl Decline {
    /// The trimmed stage and error of a well-formed report.
    fn checked(&self) -> Result<(&str, &str), AppError> {
        let (stage, error) = (self.stage.trim(), self.error.trim());
        if stage.is_empty()
            || stage.len() > MAX_DECLINE_STAGE_BYTES
            || error.is_empty()
            || self.error.len() > MAX_DECLINE_ERROR_BYTES
            || self.reason.as_ref().is_some_and(|reason| {
                reason.trim().is_empty() || reason.len() > MAX_DECLINE_STAGE_BYTES
            })
        {
            return Err(AppError::BadRequest(
                "decline needs a stage/reason of at most 64 bytes and an error of at most 1024 bytes"
                    .into(),
            ));
        }
        Ok((stage, error))
    }
}

/// The closure-detail byte bound, cut on a character boundary.
fn bounded_detail(mut detail: String) -> String {
    let mut end = detail.len().min(1100);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail.truncate(end);
    detail
}

/// The same report for a launch that already has its grant and whose agent has not
/// started: the launch is closed by its own owner (the worker's launch closure, or
/// the launch deadline), so this only keeps the worker's error for that closure and
/// for `task.work`. `Some(changed)` when the attempt is such a launch of this node;
/// None leaves the report to [`decline`].
pub async fn launch_error(
    state: &AppState,
    node: &crate::worker_api::AuthenticatedNode,
    request: &Decline,
) -> Result<Option<bool>, AppError> {
    let (stage, error) = request.checked()?;
    if !super::provider_limit::supported(state) {
        return Ok(None);
    }
    let db = crate::error::db;
    let granted: Option<bool> = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_typeof(h.state->'grant')='object',FALSE)
            AND NOT EXISTS(SELECT 1 FROM profiled_started_receipts s WHERE s.attempt_id=a.attempt_id)
           FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
          WHERE a.attempt_id=$1 AND a.node_id=$2 AND a.kind='profiled_v1'",
    )
    .bind(request.attempt_id)
    .bind(node.id())
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    if granted != Some(true) {
        return Ok(None);
    }
    let recorded = sqlx::query(
        "INSERT INTO profiled_launch_errors(attempt_id,detail,reported_at_ms) VALUES($1,$2,$3)
         ON CONFLICT(attempt_id) DO NOTHING",
    )
    .bind(request.attempt_id)
    .bind(bounded_detail(format!("{stage}: {error}")))
    .bind((state.clock)().timestamp_millis().max(1))
    .execute(&state.store.pool)
    .await
    .map_err(db)?;
    tracing::warn!(attempt_id = %request.attempt_id, node_id = %node.id(), %stage, %error,
        "worker reported the error of a granted launch that did not start");
    Ok(Some(recorded.rows_affected() > 0))
}

/// The worker's error for the granted launch `attempt`, if it reported one.
pub(crate) async fn reported_launch_error(
    state: &AppState,
    attempt: Uuid,
) -> Result<Option<String>, AppError> {
    if !super::provider_limit::supported(state) {
        return Ok(None);
    }
    sqlx::query_scalar("SELECT detail FROM profiled_launch_errors WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(crate::error::db)
}

pub fn routes(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/v2/worker/launch-failure",
            axum::routing::post(decline_route),
        )
        .layer(axum::extract::DefaultBodyLimit::max(4096))
        .with_state(state.control_view())
}
async fn decline_route(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    crate::admin_api::ApiJson(request): crate::admin_api::ApiJson<Decline>,
) -> Result<axum::Json<serde_json::Value>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    if let Some(changed) = launch_error(&state, &node, &request).await? {
        return Ok(axum::Json(serde_json::json!({
            "attempt_id": request.attempt_id,
            "reason": "launch_error",
            "changed": changed,
        })));
    }
    let closure = decline(&state, &node, &request).await?;
    Ok(axum::Json(serde_json::json!({
        "attempt_id": request.attempt_id,
        "reason": closure.proof.reason,
        "changed": closure.changed,
    })))
}

/// Reuse the actual absence owner while the caller holds node ownership.
/// Cancellation must already be durably recorded in this same transaction.
pub(crate) async fn close_locked(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: Uuid,
    attempt: Uuid,
    cancellation: Option<Uuid>,
) -> Result<Option<Closure>, AppError> {
    // Same node -> exact attempt/hot order as grant issuance. History loading
    // below performs no external IO and cannot mint a live worker principal.
    let current = sqlx::query("SELECT l.launch_binding,h.state AS hot FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) JOIN profiled_launches l USING(attempt_id) WHERE a.attempt_id=$1 AND a.node_id=$2 FOR UPDATE OF a,h")
        .bind(attempt).bind(node).fetch_one(&mut **tx).await.map_err(|_|AppError::Internal)?;
    let binding: LaunchBinding =
        serde_json::from_value(current.get("launch_binding")).map_err(|_| AppError::Internal)?;
    let hot: crate::execution::authority::hot::HotState =
        serde_json::from_value(current.get("hot")).map_err(|_| AppError::Internal)?;
    hot.validate_against(&binding)
        .map_err(|_| AppError::Internal)?;
    let phase = super::phase_profile::for_attempt_locked(tx, attempt).await?;
    if hot.status == crate::execution::profiled::Status::Preparing
        && let Some(phase_profile) = phase
    {
        // Historical validators retain the exact Frozen/Refresh nominal types;
        // neither lease is reinterpreted as a legacy PreparationPlan.
        macro_rules! validate_phase {
            ($owner:path) => {{
                use $owner as owner;
                let history = owner::load_accepted_history_locked(tx, &binding).await?;
                let lease = &history.receipt.lease;
                let owner = hot
                    .owner
                    .as_ref()
                    .ok_or_else(|| AppError::Conflict("phase absence owner missing".into()))?;
                if lease.binding != binding
                    || Some(history.request.original.operation_id) != hot.preparation_operation_id
                    || lease.guardian_id != owner.guardian_id
                    || lease.launch_id != owner.launch_id
                    || lease.hold.reservation.reservation_id != owner.reservation_id
                {
                    return Err(AppError::Conflict(
                        "phase absence historical owner differs".into(),
                    ));
                }
            }};
        }
        match phase_profile {
            super::phase_profile::Profile::Frozen => validate_phase!(super::accepted_preparation),
            super::phase_profile::Profile::Refresh => validate_phase!(super::accepted_refresh),
        }
        sqlx::query(
            "SELECT set_config('aq.phase_no_grant_owner','aq.phase-no-grant-owner.1',true)",
        )
        .execute(&mut **tx)
        .await
        .map_err(|_| AppError::Internal)?;
    }
    let preparation:Option<serde_json::Value>=sqlx::query_scalar("SELECT r.response FROM profiled_authority_hot h LEFT JOIN profiled_execution_receipts r ON r.node_id=$2 AND r.operation_id=(h.state->>'preparation_operation_id')::UUID WHERE h.attempt_id=$1 AND h.state->>'status'='preparing'")
        .bind(attempt).bind(node).fetch_optional(&mut **tx).await.map_err(|_|AppError::Internal)?.flatten();
    let preparing:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM profiled_authority_hot WHERE attempt_id=$1 AND state->>'status'='preparing')").bind(attempt).fetch_one(&mut **tx).await.map_err(|_|AppError::Internal)?;
    if preparing && phase.is_none() {
        let document: aq_admission::transport::TransportDocument =
            serde_json::from_value(preparation.ok_or_else(|| {
                AppError::Conflict("accepted preparation authority unavailable".into())
            })?)
            .map_err(|_| AppError::Conflict("invalid accepted preparation authority".into()))?;
        if !matches!(
            document,
            aq_admission::transport::TransportDocument::PreparationPlan(_)
        ) || document.validate().is_err()
        {
            return Err(AppError::Conflict(
                "unsupported accepted preparation authority".into(),
            ));
        }
    }
    let now = (state.clock)().timestamp_millis();
    let sql = "SELECT * FROM profiled_close_ungranted($1,$2,$3,$4,$5,$6)";
    // Historical fixtures exercise the genuine pre-cancellation expiry owner.
    // Keep a sixth bind without changing the old SQL function's signature.
    #[cfg(feature = "test-support")]
    let sql = if state
        .store
        .fixture_profile
        .is_some_and(|version| version < 43)
        && cancellation.is_none()
    {
        "SELECT * FROM profiled_close_expired_ungranted($1,$2,$3,$4,$5) WHERE NOT $6"
    } else {
        sql
    };
    let row = sqlx::query(sql)
        .bind(node)
        .bind(attempt)
        .bind(now)
        .bind(Uuid::new_v4())
        .bind(cancellation.unwrap_or_else(Uuid::new_v4))
        .bind(cancellation.is_some())
        .fetch_optional(&mut **tx)
        .await
        .map_err(closure_error)?;
    row.map(|row| decode_closure(&row, attempt)).transpose()
}

fn decode_closure(row: &sqlx::postgres::PgRow, attempt: Uuid) -> Result<Closure, AppError> {
    let bytes: Vec<u8> = row.get("body_bytes");
    let digest: String = row.get("body_digest");
    let proof: ClosureProof = serde_json::from_slice(&bytes).map_err(|_| AppError::Internal)?;
    aq_session_protocol::Validate::validate(&proof.binding).map_err(|_| AppError::Internal)?;
    let actual = Digest::of(&bytes);
    if actual.as_str() != digest {
        return Err(AppError::Internal);
    }
    proof.require_absence(attempt)?;
    Ok(Closure {
        artifact: ArtifactRef {
            id: Text::new(format!("aq.never-granted/{}", proof.closure_id))
                .map_err(|_| AppError::Internal)?,
            version: Text::new("1").map_err(|_| AppError::Internal)?,
            digest: actual,
        },
        proof,
        bytes,
        changed: row.get("changed"),
    })
}

fn closure_error(error: sqlx::Error) -> AppError {
    #[cfg(feature = "test-support")]
    if let Some(database) = error.as_database_error() {
        let stage = match database.message() {
            "actual sealed/common assignment binding mismatch" => "sealed_binding",
            "typed phase absence owner required" => "typed_owner_marker",
            "actual phase acceptance absence join refused" => "phase_acceptance_join",
            "accepted preparation authority unavailable/unsupported" => "legacy_acceptance_join",
            "actual grant/source/effect records contradict no-execution proof" => "effect_absence",
            "central no-grant proof contradicts current owners" => "proof_guard",
            "actual owner-verified release record required" => "claim_release_guard",
            "claim remains held until actual Graph completion receipt" => "settlement_claim_guard",
            _ => "unclassified_sql_refusal",
        };
        return AppError::Conflict(format!(
            "ungranted closure refused by current owners [{}:{stage}]",
            database.code().as_deref().unwrap_or("unknown")
        ));
    }
    let _ = error;
    AppError::Conflict("ungranted closure refused by current owners".into())
}

pub use aq_machine_control::attempts::AttemptCounts;
pub fn check_retry_bound(counts: AttemptCounts) -> Result<AttemptCounts, AppError> {
    match counts.never_granted_bound_exhausted() {
        true => Err(AppError::Conflict(
            "never-granted retry budget exhausted".into(),
        )),
        false => Ok(counts),
    }
}
pub async fn attempt_counts(pool: &sqlx::PgPool, task: Uuid) -> Result<AttemptCounts, AppError> {
    let mut conn = pool.acquire().await.map_err(|_| AppError::Internal)?;
    attempt_counts_locked(&mut conn, task).await
}
pub async fn attempt_counts_locked(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
) -> Result<AttemptCounts, AppError> {
    let settings = aq_role_settings::selection_defaults(conn).await;
    let max = settings
        .map_err(|_| AppError::Internal)?
        .max_never_granted_offers;
    let counts = aq_machine_control::attempts::counts(conn, task, max).await;
    counts.map_err(|_| AppError::Internal)
}

pub async fn next_generation(pool: &sqlx::PgPool, task: Uuid) -> Result<u64, AppError> {
    let last:Option<i64>=sqlx::query_scalar("SELECT max(COALESCE((state#>>'{offer,binding,assignment_generation}')::BIGINT,(state#>>'{offer,attempt,generation}')::BIGINT)) FROM execution_attempts WHERE task_id=$1").bind(task).fetch_one(pool).await.map_err(|_|AppError::Internal)?;
    last.unwrap_or(0)
        .checked_add(1)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| AppError::Conflict("assignment generation exhausted".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_race_prefix_is_the_one_the_never_granted_bound_reads() {
        assert_eq!(
            format!("{ADMISSION_RACE_REASON}: "),
            aq_machine_control::attempts::ADMISSION_RACE_DETAIL
        );
    }

    #[test]
    fn the_workers_race_stages_are_admission_races() {
        assert!(race_stage("admission_race") && race_stage("admission_race_exhausted"));
        assert!(!race_stage("preparation") && !race_stage("admission_race_other"));
    }

    #[test]
    fn transport_errors_and_low_sandbox_disk_say_nothing_about_the_harness() {
        for error in [
            "phase transport failed; disposition unknown",
            "native request transport failed; disposition unknown",
            "reserve: native endpoint transport failed: connection reset",
            "native grant withheld: sandbox_disk_headroom_unavailable: 34008973312 available, 34359738368 required",
        ] {
            assert!(outside_the_harness(error), "{error}");
        }
        for error in [
            "guardian exited before identity",
            "docker image pull failed",
            "the agent said its transport failed today",
            "sandbox_disk_headroom_unavailable_elsewhere",
        ] {
            assert!(!outside_the_harness(error), "{error}");
        }
    }

    #[test]
    fn only_a_preparation_decline_carrying_the_servers_409_is_checked_against_admission() {
        for error in [
            "native endpoint returned 409 Conflict",
            "reserve_with_workspaces: native endpoint returned 409 Conflict",
        ] {
            assert!(server_refused_preparation("preparation", error), "{error}");
            assert!(
                !server_refused_preparation("harness_bundle", error),
                "{error}"
            );
        }
        for error in [
            "docker image pull failed",
            "native endpoint returned 409 Conflict while pulling",
            "native endpoint returned 500 Internal Server Error",
        ] {
            assert!(!server_refused_preparation("preparation", error), "{error}");
        }
    }
}
