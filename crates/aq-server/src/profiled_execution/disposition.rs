//! Explicit owner abandonment of stopped, unsettled attempts. This is a terminal
//! server disposition of the attempt, not successful Graph completion or source/effect release.
//! It ends the attempt's lineage (`aq_machine_control::current_lineage_sql`): the attempt is
//! never replaced and its retained work is never reused, and an active task's next attempt is a
//! first attempt of a new lineage on the project's current source.
use super::settlement::actor::ActorPin;
use crate::{AppState, admin_api::ApiJson, authz::RequireOwner, error::AppError, store::User};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub operation_id: Uuid,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub task_id: Uuid,
    pub actor_id: Uuid,
    pub disposition: String,
    pub reason: String,
    pub stop_receipt_digest: String,
    pub recorded_at_ms: i64,
}

fn db(error: sqlx::Error) -> AppError {
    tracing::error!(%error, "stopped disposition storage failure");
    AppError::Conflict("stopped disposition storage unavailable; retry the same operation".into())
}
fn conflict() -> AppError {
    AppError::Conflict(
        "disposition requires an unsettled held attempt with verified stop proof or a launch closure".into(),
    )
}

fn replay(
    old: &[sqlx::postgres::PgRow],
    attempt: Uuid,
    request: &Request,
    actor: Uuid,
) -> Result<Receipt, AppError> {
    if old.len() != 1 {
        return Err(conflict());
    }
    let receipt: Receipt =
        serde_json::from_value(old[0].get("receipt")).map_err(|_| AppError::Internal)?;
    if receipt.attempt_id != attempt
        || receipt.operation_id != request.operation_id
        || receipt.reason != request.reason
        || receipt.actor_id != actor
    {
        return Err(conflict());
    }
    Ok(receipt)
}

/// Uses the same node -> attempt/hot locks as results, cancellation and
/// settlement. Historical receipts replay exactly, including after restart.
pub async fn abandon(
    state: &AppState,
    actor: &User,
    attempt: Uuid,
    request: &Request,
) -> Result<Receipt, AppError> {
    // Shared authorization and launch helpers also perform database I/O and can
    // return Internal. Keep their failures within this operation's refusal contract.
<<<<<<< HEAD
    abandon_inner(state, actor, attempt, request, i64::MIN)
=======
    abandon_inner(state, actor, attempt, request, false)
>>>>>>> refs/remotes/central/main
        .await
        .map_err(|error| {
            if matches!(error, AppError::Internal) {
                tracing::error!(?error, "stopped disposition dependency failure");
                AppError::Conflict(
                    "stopped disposition unavailable; retry the same operation".into(),
                )
            } else {
                error
            }
        })
}

/// The reason hold expiry records on the attempts it abandons.
pub const HOLD_EXPIRED: &str = "hold_expired";

<<<<<<< HEAD
/// No stopped attempt keeps its task for good (owner decision 2026-12-09). An attempt that
/// stopped at or before `cutoff_ms` and still holds its task with no result, or with a
/// settlement held since then, is abandoned as the owner would abandon it: its task runs
/// again on the project's current source. A result a delivery playbook holds is not ended
/// here (`aq_playbook_domain::delivery_decisions::expire_hold` returns it to an agent).
/// Returns the tasks released.
pub async fn expire(state: &AppState, owner: Uuid, cutoff_ms: i64) -> Result<Vec<Uuid>, AppError> {
    let stopped: Vec<Uuid> = sqlx::query_scalar(
        "SELECT a.attempt_id FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) \
         JOIN profiled_stopped_receipts s USING(attempt_id) \
         WHERE a.holds_task AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped' \
=======
const EXPIRY_READY: &str = "(h.state#>>'{retention,kind}' IN ('retained','not_required')
    AND h.state#>>'{effects,kind}'='quiescent'
    AND NOT EXISTS(SELECT 1 FROM profiled_delivery_evidence p WHERE p.attempt_id=a.attempt_id
        AND p.state='indeterminate')) IS TRUE";

/// Expire stopped holds once retention and effects are settled. Pending facts
/// extend the hold until a later pass can prove it is safe to release.
/// Returns the tasks released.
pub async fn expire(state: &AppState, owner: Uuid, cutoff_ms: i64) -> Result<Vec<Uuid>, AppError> {
    let stopped: Vec<(Uuid, bool)> = sqlx::query_as(&format!(
        "SELECT a.attempt_id,{EXPIRY_READY} AS ready FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) \
         JOIN profiled_stopped_receipts s USING(attempt_id) \
         WHERE a.holds_task AND h.state->>'status'='finished' AND h.state#>>'{{stop,kind}}'='stopped' \
>>>>>>> refs/remotes/central/main
         AND (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint<=$1 \
         AND (NOT EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id) \
           OR EXISTS(SELECT 1 FROM profiled_auto_settlements x WHERE x.attempt_id=a.attempt_id \
             AND x.disposition='held' AND x.updated_at_ms<=$1)) \
<<<<<<< HEAD
         ORDER BY a.attempt_id LIMIT 16",
    )
=======
         ORDER BY ready DESC,a.attempt_id LIMIT 16",
    ))
>>>>>>> refs/remotes/central/main
    .bind(cutoff_ms)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)?;
<<<<<<< HEAD
    if stopped.is_empty() {
=======
    let deferred: Vec<_> = stopped
        .iter()
        .filter_map(|(attempt, ready)| (!ready).then_some(attempt))
        .collect();
    if !deferred.is_empty() {
        tracing::debug!(target: crate::platform_diagnostics::DISPATCH_TICK_TARGET,
            attempts = ?deferred, "stopped attempt holds extended pending retention or effects");
    }
    if !stopped.iter().any(|(_, ready)| *ready) {
>>>>>>> refs/remotes/central/main
        return Ok(Vec::new());
    }
    let owner = state
        .store
        .find_user(owner)
        .await
        .map_err(|_| AppError::Internal)?
        .ok_or(AppError::Internal)?;
    let mut released = Vec::new();
<<<<<<< HEAD
    for attempt in stopped {
=======
    for (attempt, _) in stopped.into_iter().filter(|(_, ready)| *ready) {
>>>>>>> refs/remotes/central/main
        let request = Request {
            operation_id: Uuid::new_v5(&attempt, b"aq.hold-expired.abandon"),
            reason: HOLD_EXPIRED.into(),
        };
        // An attempt abandonment refuses (its result is being settled) stays for the next pass.
<<<<<<< HEAD
        match abandon_inner(state, &owner, attempt, &request, cutoff_ms).await {
=======
        match abandon_inner(state, &owner, attempt, &request, true).await {
>>>>>>> refs/remotes/central/main
            Ok(receipt) => released.push(receipt.task_id),
            Err(error) => {
                tracing::debug!(%attempt, ?error, "expired stopped attempt not abandoned")
            }
        }
    }
    Ok(released)
}

async fn abandon_inner(
    state: &AppState,
    actor: &User,
    attempt: Uuid,
    request: &Request,
<<<<<<< HEAD
    // A publication whose outcome was still unknown at this time is over: nothing of it can
    // land any more. `i64::MIN` keeps every unknown publication a refusal.
    publication_over_ms: i64,
=======
    from_expiry: bool,
>>>>>>> refs/remotes/central/main
) -> Result<Receipt, AppError> {
    if attempt.is_nil()
        || request.operation_id.is_nil()
        || request.reason.trim().is_empty()
        || request.reason.len() > 4096
    {
        return Err(AppError::BadRequest(
            "invalid disposition identity or reason".into(),
        ));
    }
    let actor = ActorPin::observe(state, actor).await?;
    let node: Uuid = sqlx::query_scalar(
        "SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?
    .ok_or_else(|| AppError::NotFound("profiled attempt not found".into()))?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("SET LOCAL statement_timeout='5s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    // Serialize reuse of an operation id across nodes as well as exact retries.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.stopped-disposition:{}", request.operation_id))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let row = sqlx::query("SELECT a.task_id,a.holds_task,h.state FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1 FOR UPDATE OF a,h")
        .bind(attempt).fetch_one(&mut *tx).await.map_err(db)?;
    actor.fence(&mut tx).await?;
    let old = sqlx::query(
        "SELECT receipt FROM profiled_stopped_dispositions WHERE attempt_id=$1 OR operation_id=$2",
    )
    .bind(attempt)
    .bind(request.operation_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    if !old.is_empty() {
        let receipt = replay(&old, attempt, request, actor.id())?;
        tx.commit().await.map_err(db)?;
        return Ok(receipt);
    }
    let hot: Value = row.get("state");
<<<<<<< HEAD
    let unsettled: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM profiled_settlement_evaluations WHERE attempt_id=$1 AND disposition='accepted') AND NOT EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=$1) AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE attempt_id=$1 AND disposition IN ('prepared','possible','confirmed')) AND NOT EXISTS(SELECT 1 FROM profiled_delivery_evidence WHERE attempt_id=$1 AND state='indeterminate' AND recorded_at_ms>$2)")
        .bind(attempt).bind(publication_over_ms).fetch_one(&mut *tx).await.map_err(db)?;
=======
    if from_expiry {
        // Recheck under the same attempt/hot locks as the disposition.
        let ready: bool = sqlx::query_scalar(&format!(
            "SELECT {EXPIRY_READY}
            FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
            WHERE a.attempt_id=$1"
        ))
        .bind(attempt)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !ready {
            return Err(conflict());
        }
    }
    let unsettled: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM profiled_settlement_evaluations WHERE attempt_id=$1 AND disposition='accepted') AND NOT EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=$1) AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE attempt_id=$1 AND disposition IN ('prepared','possible','confirmed')) AND NOT EXISTS(SELECT 1 FROM profiled_delivery_evidence WHERE attempt_id=$1 AND state='indeterminate')")
        .bind(attempt).fetch_one(&mut *tx).await.map_err(db)?;
>>>>>>> refs/remotes/central/main
    // A published delivery no longer blocks: a result delivered while its settlement was
    // still held is never settled again, and the owner had no way to release its claim.
    let stop: Option<String> = sqlx::query_scalar("SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1")
        .bind(attempt).fetch_optional(&mut *tx).await.map_err(db)?;
    let stopped = hot["status"] == "finished"
        && hot["stop"]["kind"] == "stopped"
        && stop.is_some()
        && hot["stop"]["receipt"]["digest"].as_str() == stop.as_deref();
    // A granted launch its worker closed before the agent started: its stop proof is the
    // launch closure's receipt. The server keeps such an attempt for an operator when the
    // closure does not prove that nothing ran, and this is that operator's action.
    let closed =
        hot["status"] == "cancelling" && hot["revoked"] == true && hot["stop"]["kind"] == "unknown";
    let stop = if stopped || !closed {
        stop
    } else {
        sqlx::query_scalar("SELECT receipt_digest FROM profiled_launch_closures WHERE attempt_id=$1 AND encode(sha256(receipt_bytes),'hex')=receipt_digest")
            .bind(attempt).fetch_optional(&mut *tx).await.map_err(db)?
    };
    if !row.get::<bool, _>("holds_task") || !unsettled || !(stopped || closed) || stop.is_none() {
        // Granted and never started: it may still start until its grant expires or its launch
        // deadline passes, and then the server closes it itself.
        let deadline = super::closure::settlement::launch_deadline_ms(&mut tx).await?;
        let pending = aq_machine_control::lapse::pending(&mut tx, attempt, deadline).await;
        return Err(match pending.map_err(crate::machine_api::mapped)? {
            Some((_, at)) => AppError::Conflict(format!(
                "this granted attempt has not started and may still start until its launch deadline or grant expiry at {}; the server then closes it as {} and frees its task and node, without a disposition",
                chrono::DateTime::from_timestamp_millis(at)
                    .unwrap_or_default()
                    .to_rfc3339(),
                aq_machine_control::lapse::REASON
            )),
            None => conflict(),
        });
    }
    let recorded_at_ms = (state.clock)().timestamp_millis();
    if recorded_at_ms <= 0 {
        return Err(AppError::Internal);
    }
    let receipt = Receipt {
        operation_id: request.operation_id,
        attempt_id: attempt,
        task_id: row.get("task_id"),
        actor_id: actor.id(),
        disposition: "abandoned".into(),
        reason: request.reason.clone(),
        stop_receipt_digest: stop.ok_or_else(conflict)?,
        recorded_at_ms,
    };
    sqlx::query("SELECT set_config('aq.stopped_disposition_owner','1',true)")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("INSERT INTO profiled_stopped_dispositions(attempt_id,task_id,operation_id,actor_id,receipt) VALUES($1,$2,$3,$4,$5)")
        .bind(attempt).bind(receipt.task_id).bind(request.operation_id).bind(actor.id())
        .bind(json!(receipt)).execute(&mut *tx).await.map_err(db)?;
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // Close launch-scoped access; retained source and unresolved effects keep
    // their existing owner records and are never declared quiescent here.
    super::journal::revoke(&mut tx, attempt).await?;
    refuse_abandoned_retries(&mut tx, attempt, (state.clock)()).await?;
    tx.commit().await.map_err(db)?;
    Ok(receipt)
}

/// End approvals of this predecessor in the same transaction as abandonment.
/// Otherwise their derived owner_retry_pending hold survives the ended lineage.
async fn refuse_abandoned_retries(
    tx: &mut sqlx::PgConnection,
    attempt: Uuid,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), AppError> {
    use crate::dashboard_api::actions::{Operation, Outcome};
    if !aq_machine_control::owner_retry::available(tx)
        .await
        .map_err(db)?
    {
        return Ok(());
    }
    let responses: Vec<sqlx::types::Json<Operation>> = sqlx::query_scalar(
        "SELECT d.response FROM dashboard_operations d JOIN owner_task_retry_intents i USING(operation_id)
         WHERE i.predecessor=$1 AND i.released_at IS NULL
         AND d.disposition IN ('pending','unknown') FOR UPDATE OF d",
    )
    .bind(attempt)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for sqlx::types::Json(original) in responses {
        let completed = original
            .with_outcome(
                Outcome::refused("retry_predecessor_abandoned"),
                now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                aq_machine_control::holds::valid_code,
            )
            .ok_or(AppError::Internal)?;
        sqlx::query("UPDATE dashboard_operations SET disposition='rejected',response=$2,updated_at=GREATEST(updated_at,$3) WHERE operation_id=$1")
            .bind(original.operation_id).bind(json!(completed)).bind(now)
            .execute(&mut *tx).await.map_err(db)?;
    }
    Ok(())
}

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/api/execution/attempts/{id}/disposition",
            get(read).post(write),
        )
        .route(
            "/api/execution/attempts/{id}/external-settlement",
            axum::routing::post(super::settlement::publication::ancestry::settle_external),
        )
        .route(
            "/api/execution/projects/{project}/attempts/{id}/closed-launch-settlement",
            axum::routing::post(settle_closed),
        )
        .layer(DefaultBodyLimit::max(8192))
        .with_state(state.control_view())
}
async fn write(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(id): Path<Uuid>,
    ApiJson(request): ApiJson<Request>,
) -> Result<Json<Receipt>, AppError> {
    Ok(Json(abandon(&state, &actor, id, &request).await?))
}
/// `attempt.settle_closed_launch`: the attested settlement of a closed launch that does not
/// prove nonstart (`aq_machine_control::closed_launch`); never a disposition. Idempotent.
async fn settle_closed(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((project, attempt)): Path<(Uuid, Uuid)>,
    ApiJson(r): ApiJson<Request>,
) -> Result<Json<Value>, AppError> {
    use super::closure::settlement::{ClosureSettlement::Held, settle_and_release};
    use aq_machine_control::closed_launch::{Attestation, admit, receipt};
    let (pool, mc) = (&state.store.pool, crate::machine_api::mapped);
    let retention = state.source_retention.as_deref();
    let socket = retention.map(|r| r.config.git_socket.as_path());
    let head = aq_delivery::git_grant::granted_ref_head(pool, socket, attempt).await;
    let actor = (actor.id, actor.email);
    let a = Attestation::new(r.operation_id, r.reason, project, actor, head);
    admit(pool, attempt, &a).await.map_err(mc)?;
    let settled = settle_and_release(&state, attempt, Some(&a)).await?;
    match (receipt(pool, attempt, &a).await.map_err(mc)?, settled) {
        (Some(r), s) => Ok(Json(json!({"attestation": r, "settlement": s}))),
        (None, Held(code)) => Err(AppError::Conflict(code.into())),
        (None, _) => Err(AppError::Conflict("closed_launch_not_held".into())),
    }
}
async fn read(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(id): Path<Uuid>,
) -> Result<Json<Receipt>, AppError> {
    let value: Value =
        sqlx::query_scalar("SELECT receipt FROM profiled_stopped_dispositions WHERE attempt_id=$1")
            .bind(id)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(db)?
            .ok_or_else(|| AppError::NotFound("stopped disposition not found".into()))?;
    Ok(Json(
        serde_json::from_value(value).map_err(|_| AppError::Internal)?,
    ))
}
