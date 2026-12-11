//! Held-slot evidence and receipt recovery for both global and project supervisor sessions.
use crate::read::{Auth, Clock, Refused, bearer};
use aq_manual_sessions::{held_slot_diagnostics as held_slot, receipt_recovery};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::HeaderMap,
    routing::{get, post},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub(super) fn routes<S: Clone + Send + Sync + 'static>(pool: PgPool, clock: Clock) -> Router<S> {
    Router::new()
        .route("/v1/supervisor/held-slot-diagnostics", post(request))
        .route(
            "/v1/supervisor/held-slot-diagnostics/{operation_id}",
            get(show),
        )
        .route(
            "/v1/supervisor/receipt-recoveries/{operation_id}",
            get(show_recovery),
        )
        .with_state(bearer(pool.clone(), clock.clone(), "graph.read"))
        // Recovery makes the worker replay receipts, so it needs the enqueue scope.
        .merge(
            Router::new()
                .route("/v1/supervisor/receipt-recoveries", post(request_recovery))
                .with_state(bearer(pool, clock, "enqueue")),
        )
        .layer(DefaultBodyLimit::max(4096))
}

async fn request(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Json(req): Json<held_slot::Request>,
) -> Result<Json<Value>, Refused> {
    let mut permit = auth(headers).await?;
    let observation = held_slot::request(
        &mut permit.guard,
        permit.supervisor.actor_id,
        permit.project,
        req,
    )
    .await?;
    permit
        .guard
        .commit()
        .await
        .map_err(aq_manual_sessions::Error::from)?;
    Ok(Json(observation))
}

async fn show(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Path(operation_id): Path<Uuid>,
) -> Result<Json<Value>, Refused> {
    let mut permit = auth(headers).await?;
    Ok(Json(
        held_slot::show(&mut permit.guard, permit.project, operation_id).await?,
    ))
}

async fn request_recovery(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Json(req): Json<receipt_recovery::Request>,
) -> Result<Json<Value>, Refused> {
    let mut permit = auth(headers).await?;
    let observation = receipt_recovery::request(
        &mut permit.guard,
        permit.supervisor.actor_id,
        permit.project,
        req,
    )
    .await?;
    permit
        .guard
        .commit()
        .await
        .map_err(aq_manual_sessions::Error::from)?;
    Ok(Json(observation))
}

async fn show_recovery(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Path(operation_id): Path<Uuid>,
) -> Result<Json<Value>, Refused> {
    let mut permit = auth(headers).await?;
    Ok(Json(
        receipt_recovery::show(&mut permit.guard, permit.project, operation_id).await?,
    ))
}
