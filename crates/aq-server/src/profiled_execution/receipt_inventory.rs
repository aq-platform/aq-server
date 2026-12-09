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
    tokio::time::timeout(Duration::from_secs(4), async {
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
                comparison::inspect(&request, item, row.as_ref())?
            } else {
                Err("node_scope_mismatch")
            };
            let mut view = result.unwrap_or_else(wire::refused);
            view["attempt_id"] = json!(item.attempt_id);
            view["generation"] = json!(item.generation);
            items.push(view);
        }
        tx.commit().await.map_err(|_| AppError::Busy)?;
        Ok(Json(json!({"contract": wire::CONTRACT, "items": items})))
    })
    .await
    .map_err(|_| AppError::Busy)?
}
