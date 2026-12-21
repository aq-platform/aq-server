//! Guarded source-loss disposition. Unknown custody always refuses; recoverable
//! source stays with its recovery owner. Worker observations carry no release authority.
use super::*;
use crate::worker_api::{AuthenticatedNode, authenticate_context, lock_current_node};
use aq_admission::LaunchBinding;
use axum::http::HeaderMap;
use sqlx::{Postgres, Transaction};

const MAX_AGE_MS: i64 = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustodyReport {
    pub operation_id: Uuid,
    pub binding: LaunchBinding,
    pub boot_id: Uuid,
    pub stop_receipt_digest: String,
    pub observed_at_ms: i64,
    pub worktree_present: bool,
    pub sandbox_present: bool,
    pub checkpoints_present: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardedRequest {
    pub operation_id: Uuid,
    pub reason: String,
    pub custody_operation_id: Uuid,
}

fn refused() -> AppError {
    AppError::Conflict("source loss not proven: recover retained or local material first; unknown custody or effects require reconciliation".into())
}

/// The enrolled custodian reports all worktrees, sandbox/copy-back material and
/// local checkpoints for the exact launch. A freed slot is never absence proof.
pub async fn record_custody(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &CustodyReport,
) -> Result<Value, AppError> {
    if node.delegated().is_some() {
        return Err(AppError::Forbidden(
            "source custody requires node credential".into(),
        ));
    }
    let now = (state.clock)().timestamp_millis();
    if report.operation_id.is_nil() || report.observed_at_ms <= 0 || report.observed_at_ms > now {
        return Err(AppError::BadRequest(
            "invalid custody identity or time".into(),
        ));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for statement in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='5s'",
    ] {
        sqlx::query(statement).execute(&mut *tx).await.map_err(db)?;
    }
    lock_current_node(&mut tx, node).await?;
    let row = sqlx::query(
        "SELECT a.node_id,l.launch_binding,h.state,
         encode(sha256(s.receipt_bytes),'hex') AS stop,
         (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS stopped_at
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_stopped_receipts s USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(report.binding.attempt_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .filter(|r| r.get::<Uuid, _>("node_id") == node.id())
    .ok_or_else(refused)?;
    let binding: LaunchBinding =
        serde_json::from_value(row.get("launch_binding")).map_err(|_| AppError::Internal)?;
    let hot: Value = row.get("state");
    let boot: Option<String> = sqlx::query_scalar("SELECT COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}') FROM execution_nodes e LEFT JOIN delegated_node_boots d USING(node_id) WHERE e.node_id=$1")
        .bind(node.id()).fetch_optional(&mut *tx).await.map_err(db)?.flatten();
    if binding != report.binding
        || boot.as_deref() != Some(report.boot_id.to_string().as_str())
        || hot["stop"]["kind"] != "stopped"
        || hot["status"] != "finished"
        || row.get::<String, _>("stop") != report.stop_receipt_digest
        || hot["stop"]["receipt"]["digest"] != report.stop_receipt_digest
        || report.observed_at_ms < row.get::<i64, _>("stopped_at")
    {
        return Err(refused());
    }
    let value = json!(report);
    let old: Option<Value> =
        sqlx::query_scalar("SELECT report FROM stopped_source_custody WHERE operation_id=$1")
            .bind(report.operation_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(old) = old {
        return if old == value {
            Ok(old)
        } else {
            Err(refused())
        };
    }
    let previous: Option<i64> = sqlx::query_scalar(
        "SELECT (report->>'observed_at_ms')::bigint FROM stopped_source_custody WHERE attempt_id=$1 ORDER BY sequence DESC LIMIT 1"
    ).bind(binding.attempt_id).fetch_optional(&mut *tx).await.map_err(db)?;
    if now - report.observed_at_ms > MAX_AGE_MS
        || previous.is_some_and(|at| report.observed_at_ms <= at)
    {
        return Err(refused());
    }
    sqlx::query("INSERT INTO stopped_source_custody(operation_id,attempt_id,node_id,boot_id,report,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(report.operation_id).bind(binding.attempt_id).bind(node.id()).bind(report.boot_id)
        .bind(&value).bind(now).execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(value)
}

pub(super) async fn verify_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    custody: Uuid,
) -> Result<Value, AppError> {
    // Read the full effect ledger even if recoverable source makes disposal refuse.
    let mut hot: crate::execution::authority::hot::HotState = serde_json::from_value(
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?,
    )
    .map_err(|_| AppError::Internal)?;
    let crate::execution::profiled::Stop::Stopped { receipt: stop } = &hot.stop else {
        return Err(refused());
    };
    let (effects, receipt, _) =
        super::super::stopped_settlement::effects_locked(tx, attempt, stop).await?;
    if effects == "reconciled" {
        hot.effects = crate::execution::profiled::Effects::Quiescent {
            receipt: receipt.ok_or_else(refused)?,
        };
        sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
            .bind(attempt)
            .bind(json!(hot))
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    let row = sqlx::query(
        "SELECT c.operation_id,c.report,c.boot_id,n.revoked_at IS NULL AS enrolled,
         COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}') AS current_boot
         FROM stopped_source_custody c JOIN nodes n ON n.id=c.node_id
         JOIN execution_nodes e ON e.node_id=c.node_id LEFT JOIN delegated_node_boots d ON d.node_id=c.node_id
         WHERE c.attempt_id=$1 ORDER BY c.sequence DESC LIMIT 1",
    ).bind(attempt).fetch_optional(&mut **tx).await.map_err(db)?.ok_or_else(refused)?;
    let report: CustodyReport =
        serde_json::from_value(row.get("report")).map_err(|_| AppError::Internal)?;
    let now = (state.clock)().timestamp_millis();
    if custody.is_nil()
        || row.get::<Uuid, _>("operation_id") != custody
        || !row.get::<bool, _>("enrolled")
        || row.get::<Option<String>, _>("current_boot").as_deref()
            != Some(report.boot_id.to_string().as_str())
        || now < report.observed_at_ms
        || now - report.observed_at_ms > MAX_AGE_MS
        || report.worktree_present
        || report.sandbox_present
        || report.checkpoints_present
        || matches!(
            hot.retention,
            crate::execution::profiled::Retention::Retained { .. }
        )
    {
        return Err(refused());
    }
    let protected: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM source_transfers WHERE attempt_id=$1 AND (state<>'rejected' OR dispatch_intent OR NOT staging_released))
         OR EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$1)
         OR EXISTS(SELECT FROM profiled_launch_source_exports WHERE attempt_id=$1)
         OR EXISTS(SELECT FROM source_bases WHERE attempt_id=$1)
         OR EXISTS(SELECT FROM task_holds_current t JOIN execution_attempts a USING(task_id)
                   WHERE a.attempt_id=$1 AND t.ends_on->>'on'<>'new_attempt')",
    ).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    let expiry: Value = sqlx::query_scalar(&format!(
        "SELECT {EXPIRY_FACTS} FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1"
    )).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    let publication_pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM playbook_host_operations op JOIN execution_attempts a ON op.subject_id=a.task_id::text
          WHERE a.attempt_id=$1 AND op.status='running' AND op.request ? 'result_ready')"
    ).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    if protected
        || publication_pending
        || expiry["owner_decision"] != false
        || expiry["publication_indeterminate"] != false
    {
        return Err(refused());
    }
    // Read aq-git under the attempt fence, including an unchanged input branch:
    // it is still recoverable source. Unavailable is distinct from absent.
    let grant = sqlx::query("SELECT g.repository_id,g.task_ref,(l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation FROM delivery_git_grants g JOIN profiled_launches l USING(attempt_id) WHERE g.attempt_id=$1")
        .bind(attempt).fetch_optional(&mut **tx).await.map_err(db)?.ok_or_else(refused)?;
    let target = aq_delivery::commands::GitTarget {
        repository_id: grant.get("repository_id"),
        binding_generation: grant
            .get::<Option<i64>, _>("generation")
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(refused)?,
    };
    let retention = state.source_retention.as_ref().ok_or_else(refused)?;
    let head = aq_delivery::commands::SocketGit::new(&retention.config.git_socket)
        .show_ref(&target, &grant.get::<String, _>("task_ref"))
        .await
        .map_err(|_| refused())?;
    if head.is_some() || effects != "reconciled" {
        return Err(refused());
    }
    Ok(
        json!({"custody_operation_id":custody,"local":report,"central_task_ref":grant.get::<String,_>("task_ref"),"central_head":head,"effects":"reconciled","effects_receipt":hot.effects}),
    )
}

pub(super) async fn write(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(attempt): Path<Uuid>,
    ApiJson(r): ApiJson<GuardedRequest>,
) -> Result<Json<Receipt>, AppError> {
    Ok(Json(
        abandon_inner(
            &state,
            &actor,
            attempt,
            &Request {
                operation_id: r.operation_id,
                reason: r.reason,
            },
            None,
            Some(r.custody_operation_id),
        )
        .await?,
    ))
}

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v1/worker/profiled/source-custody",
            axum::routing::post(report),
        )
        .layer(DefaultBodyLimit::max(8192))
        .with_state(state.control_view())
}
async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(r): ApiJson<CustodyReport>,
) -> Result<Json<Value>, AppError> {
    let node = authenticate_context(&state, &headers).await?;
    Ok(Json(record_custody(&state, &node, &r).await?))
}
