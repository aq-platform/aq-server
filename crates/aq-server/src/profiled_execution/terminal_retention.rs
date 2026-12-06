//! `attempt.terminal_retention.confirm` (`protocol/terminal-retention/v1`): a node confirms
//! that the server holds its exact stopped terminal attempt, the recorded stop and the
//! attempt's existing retention identity, after the publication grant expired. The contract
//! and its decision are `aq_profiled_state::terminal_retention`. The only write is the
//! immutable confirmation record: no hot state, task claim, result, retention release or
//! completion changes, and a refusal writes nothing.
use crate::{
    AppState, admin_api::ApiJson, error::AppError, execution::authority::hot::HotState,
    worker_api::AuthenticatedNode,
};
use aq_admission::LaunchBinding;
use aq_profiled_state::terminal_retention::{
    self as contract, Export, Receipt, Recorded, Refusal, RefusalCode, Reply, Request,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::HeaderMap,
    routing::post,
};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

fn db(error: sqlx::Error) -> AppError {
    crate::error::db(error)
}

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(contract::ROUTE, post(confirm_route))
        .layer(DefaultBodyLimit::max(contract::MAX_BYTES))
        .with_state(state.control_view())
}
async fn confirm_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<Request>,
) -> Result<Json<Reply>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    Ok(Json(confirm(&state, &node, &request).await?))
}

/// Node credential only: a delegated attempt permit is execution authority, not custody.
pub async fn confirm(
    state: &AppState,
    node: &AuthenticatedNode,
    request: &Request,
) -> Result<Reply, AppError> {
    if node.delegated().is_some() {
        return Err(AppError::Forbidden(
            "terminal retention confirmation requires the node credential".into(),
        ));
    }
    request
        .validate()
        .map_err(|m| AppError::BadRequest(format!("invalid terminal retention request: {m}")))?;
    let digest = request.digest().map_err(|_| AppError::Internal)?;
    let attempt = request.binding.attempt_id;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for sql in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='5s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(db)?;
    }
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let row = sqlx::query("SELECT a.node_id,a.task_id,l.launch_binding,h.state FROM execution_attempts a JOIN profiled_launches l USING(attempt_id) JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1 AND a.kind='profiled_v1' FOR SHARE OF a,h")
        .bind(attempt).fetch_optional(&mut *tx).await.map_err(db)?;
    let refuse = |code: RefusalCode| {
        Ok(Reply::Refused {
            refusal: Refusal::new(request, code),
        })
    };
    // Ownership first: a node learns nothing of another node's attempt, a replay included.
    let Some(row) = row.filter(|r| r.get::<Uuid, _>("node_id") == node.id()) else {
        return refuse(RefusalCode::UnknownAttempt);
    };
    // Concurrent first requests for one attempt or one operation record once; the other replays.
    for key in [
        format!("aq.terminal-retention:{attempt}"),
        format!(
            "aq.terminal-retention:{}:{}",
            node.id(),
            request.operation_id
        ),
    ] {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(key)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    let stored = sqlx::query_scalar::<_, serde_json::Value>("SELECT receipt FROM profiled_terminal_retention_confirmations WHERE attempt_id=$1 OR (node_id=$2 AND operation_id=$3)")
        .bind(attempt).bind(node.id()).bind(request.operation_id)
        .fetch_all(&mut *tx).await.map_err(db)?
        .into_iter().map(serde_json::from_value).collect::<Result<Vec<Receipt>, _>>()
        .map_err(|_| AppError::Internal)?;
    if !stored.is_empty() {
        return Ok(match contract::replay(&digest, attempt, &stored) {
            Ok(receipt) => Reply::Confirmed {
                receipt: Box::new(receipt),
            },
            Err(code) => Reply::Refused {
                refusal: Refusal::new(request, code),
            },
        });
    }
    let binding: LaunchBinding =
        serde_json::from_value(row.get("launch_binding")).map_err(|_| AppError::Internal)?;
    let hot: HotState = serde_json::from_value(row.get("state")).map_err(|_| AppError::Internal)?;
    let stop: Option<String> = sqlx::query_scalar(
        "SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let export = match &request.retention {
        contract::RetentionIdentity::SourceExport { .. } => linked_export(&mut tx, attempt).await?,
        _ => None,
    };
    let recorded = Recorded {
        node_id: node.id(),
        binding: &binding,
        hot: &hot,
        stop_receipt_digest: stop.as_deref(),
        export: export.as_ref(),
    };
    let retention = match contract::decide(request, node.id(), Some(&recorded)) {
        Ok(retention) => retention,
        Err(code) => return refuse(code),
    };
    let recorded_at_ms = u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|ms| *ms > 0)
        .ok_or(AppError::Internal)?;
    let receipt = Receipt {
        schema_version: contract::SCHEMA_VERSION,
        operation_id: request.operation_id,
        request_digest: digest.clone(),
        node_id: node.id(),
        attempt_id: attempt,
        task_id: row.get("task_id"),
        disposition: contract::Disposition::TerminalRetentionConfirmed,
        owner: request.owner.clone(),
        grant_id: request.grant_id,
        stopped_receipt: request.stopped_receipt.clone(),
        retention_identity: request.retention.clone(),
        retention,
        recorded_at_ms,
    };
    sqlx::query("INSERT INTO profiled_terminal_retention_confirmations(attempt_id,node_id,operation_id,request_digest,receipt) VALUES($1,$2,$3,$4,$5)")
        .bind(attempt).bind(node.id()).bind(request.operation_id).bind(digest.as_str())
        .bind(serde_json::to_value(&receipt).map_err(|_| AppError::Internal)?)
        .execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(%attempt, node = %node.id(), retention = receipt.retention.id.as_str(),
        "terminal retention confirmed; nothing granted or released");
    Ok(Reply::Confirmed {
        receipt: Box::new(receipt),
    })
}

/// The attempt's verified input export; `None` when none is linked or it is inconsistent.
async fn linked_export(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Option<Export>, AppError> {
    let linked = match super::source_exports::load_linked_locked(tx, attempt).await {
        Ok(linked) => linked,
        Err(AppError::Conflict(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let manifest = linked.manifest();
    Ok(Some(Export {
        artifact_id: manifest.artifact_id,
        manifest_digest: manifest.manifest_digest.clone(),
        checkpoint: manifest.checkpoint.hex.clone(),
        reference: linked.retention_reference()?,
    }))
}
