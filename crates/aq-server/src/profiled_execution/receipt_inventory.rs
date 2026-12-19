//! An enrolled node may compare its sealed outbox to its own retained attempt.
mod comparison;
mod wire;

use crate::{AppState, admin_api::ApiJson, error::AppError, worker_api};
use axum::{
    Json,
    extract::{FromRequest, Request, State},
};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) async fn read(
    State(state): State<AppState>,
    http: Request,
) -> Result<Json<Value>, AppError> {
    let node = worker_api::authenticate_context(&state, http.headers()).await?;
    let ApiJson(request) = ApiJson::<wire::Request>::from_request(http, &state).await?;
    request.validate()?;
    let _permit = super::phase_terminal::capacity::admit_history()?;
    let mut mismatches = Vec::new();
    let response = tokio::time::timeout(Duration::from_secs(4), async {
        let mut tx = state.store.pool.begin().await.map_err(|_| AppError::Busy)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|_| AppError::Internal)?;
        worker_api::snapshot_current_node(&mut tx, &node).await?;
        let mut items = Vec::with_capacity(request.items.len());
        for item in &request.items {
            let result = if node.id() == request.node_id {
                let row = sqlx::query(include_str!("receipt_inventory/retained.sql"))
                    .bind(node.id())
                    .bind(item.attempt_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|_| AppError::Internal)?;
                let verdict = comparison::inspect(&request, item, row.as_ref())?;
                if let (Err("digest_mismatch"), Some(row)) = (&verdict, row.as_ref()) {
                    mismatches.push((
                        item.attempt_id,
                        item.generation,
                        comparison::mismatch(item, row)?,
                    ));
                }
                verdict
            } else {
                Err("node_scope_mismatch")
            };
            let mut view = result.unwrap_or_else(wire::refused);
            view["attempt_id"] = json!(item.attempt_id);
            view["generation"] = json!(item.generation);
            items.push(view);
        }
        tx.commit().await.map_err(|_| AppError::Busy)?;
        Ok::<_, AppError>(Json(json!({"contract": wire::CONTRACT, "items": items})))
    })
    .await
    .map_err(|_| AppError::Busy)??;
    record_mismatches(&state, &request, mismatches).await;
    Ok(response)
}

/// Keep both sides of a `digest_mismatch` for `attempt.source_handoff.show`.
/// The comparison itself stays read-only; a lost write only loses evidence.
async fn record_mismatches(
    state: &AppState,
    request: &wire::Request,
    mismatches: Vec<(uuid::Uuid, u64, Value)>,
) {
    let at = (state.clock)().timestamp_millis();
    for (attempt, generation, evidence) in mismatches {
        let written = sqlx::query(
            "INSERT INTO receipt_inventory_mismatches(attempt_id,node_id,boot_id,generation,evidence,
                first_seen_at_ms,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6,$6)
             ON CONFLICT (attempt_id,node_id) DO UPDATE SET boot_id=EXCLUDED.boot_id,
                generation=EXCLUDED.generation,evidence=EXCLUDED.evidence,
                recorded_at_ms=EXCLUDED.recorded_at_ms",
        )
        .bind(attempt)
        .bind(request.node_id)
        .bind(request.boot_id)
        .bind(i64::try_from(generation).unwrap_or(i64::MAX))
        .bind(&evidence)
        .bind(at)
        .execute(&state.store.pool)
        .await;
        if let Err(error) = written {
            tracing::warn!(%attempt, %error, "receipt inventory mismatch evidence not recorded");
        }
    }
}

/// The central digests the inventory compares for one attempt on its node, or
/// `None` when the attempt has no retained launch on that node.
pub(crate) async fn expected_digests(
    conn: &mut sqlx::PgConnection,
    node: uuid::Uuid,
    attempt: uuid::Uuid,
) -> Result<Option<Value>, AppError> {
    let row = sqlx::query(include_str!("receipt_inventory/retained.sql"))
        .bind(node)
        .bind(attempt)
        .fetch_optional(conn)
        .await
        .map_err(|_| AppError::Internal)?;
    row.as_ref().map(comparison::expected).transpose()
}
