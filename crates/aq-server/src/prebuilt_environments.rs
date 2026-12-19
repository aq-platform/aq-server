//! Owner HTTP entry point for reviewed, prebuilt sandbox environments.
use crate::{AppState, authz::RequireOwner, error::AppError};
use aq_environments::prebuilt::{self, Error, Request};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::Extensions,
    routing::{get, post},
};
use serde_json::Value;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/environments/admit", post(admit))
        .route("/api/environments/{id}/{version}", get(read))
}

async fn admit(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    extensions: Extensions,
    Json(request): Json<Request>,
) -> Result<Json<Value>, AppError> {
    if aq_supervisor_control::read::delegated_supervisor(&extensions).is_some() {
        return Err(AppError::Forbidden(
            "the owner must approve prebuilt environment admission".into(),
        ));
    }
    if state
        .config
        .environment_base
        .as_ref()
        .is_some_and(|base| base.id == request.environment.id)
    {
        return Err(AppError::Conflict(
            "environment ID is configured as the AQ build base".into(),
        ));
    }
    prebuilt::admit(
        &state.store.pool,
        owner.id,
        (state.clock)().timestamp_millis(),
        request,
    )
    .await
    .map(Json)
    .map_err(|error| match error {
        Error::Invalid(message) => AppError::BadRequest(message),
        Error::Conflict(message) => AppError::Conflict(message.into()),
        Error::Database(error) => crate::error::db(error),
    })
}

async fn read(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((id, version)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    prebuilt::read(&state.store.pool, &id, &version)
        .await
        .map_err(crate::error::db)?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("no such prebuilt environment version".into()))
}
