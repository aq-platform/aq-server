//! Runtime execution policy for already bound projects.
use super::{
    config::{ProfiledConfig, ProjectPolicy},
    policies,
};
#[cfg(feature = "research_loops")]
use crate::authz::RequireOwner;
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_delivery::project_execution as stored;
#[cfg(feature = "research_loops")]
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

#[cfg(feature = "research_loops")]
pub(crate) fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/api/project-execution", post(owner_set))
        .layer(DefaultBodyLimit::max(65536))
}

#[cfg(feature = "research_loops")]
pub(crate) fn machine_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/supervisor/project-execution", post(supervisor_set))
        .layer(DefaultBodyLimit::max(65536))
}

#[cfg(feature = "research_loops")]
async fn owner_set(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(entry): Json<ProjectPolicy>,
) -> Result<Json<ProjectPolicy>, AppError> {
    let mut tx = policies::begin_install(&state).await?;
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM users WHERE id=$1 AND role='owner' FOR SHARE")
            .bind(owner.id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if owner.is_none() {
        return Err(AppError::Forbidden(
            "current owner authority required".into(),
        ));
    }
    save(&state, tx, entry, None).await.map(Json)
}

#[cfg(feature = "research_loops")]
async fn supervisor_set(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(entry): Json<ProjectPolicy>,
) -> Result<Json<ProjectPolicy>, AppError> {
    let bearer = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::Unauthenticated("supervisor credential required".into()))?;
    let mut tx = policies::begin_install(&state).await?;
    let at = (state.clock)()
        .timestamp_millis()
        .try_into()
        .map_err(|_| AppError::Internal)?;
    let principal = aq_supervisor_control::authority::authenticate_in_transaction(
        &state.store.pool,
        &mut tx,
        bearer,
        "settings",
        at,
    )
    .await
    .map_err(|error| match error.0 {
        StatusCode::UNAUTHORIZED => AppError::Unauthenticated(error.1.into()),
        StatusCode::FORBIDDEN => AppError::Forbidden(error.1.into()),
        _ => AppError::Internal,
    })?;
    if principal.project_id.is_some() {
        return Err(AppError::Forbidden(
            "global supervisor authority required".into(),
        ));
    }
    save(&state, tx, entry, None).await.map(Json)
}

pub(crate) async fn save(
    state: &AppState,
    mut tx: Transaction<'_, Postgres>,
    entry: ProjectPolicy,
    onboarding: Option<Uuid>,
) -> Result<ProjectPolicy, AppError> {
    entry.validate().map_err(AppError::BadRequest)?;
    if entry.enabled && state.config.terminals.is_none() {
        return Err(terminals_required());
    }
    let config = state
        .config
        .profiled_execution
        .as_deref()
        .ok_or_else(|| AppError::Conflict("profiled execution is not configured".into()))?;
    policies::fence_configuration_locked(&mut tx, config).await?;
    enforce_limit(&mut tx, config, Some(entry.project_id)).await?;
    let bound: Option<Uuid> = sqlx::query_scalar(
        "SELECT project_id FROM project_execution_bindings b WHERE project_id=$1 AND to_jsonb(b)->>'deleted' IS NULL FOR UPDATE",
    )
    .bind(entry.project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if bound.is_none() {
        return Err(AppError::NotFound("project binding not found".into()));
    }
    if let Some(operation) = onboarding {
        if !stored::enroll(&mut tx, entry.project_id, operation)
            .await
            .map_err(db)?
        {
            return Err(AppError::Conflict(
                "Project binding has changed since registration.".into(),
            ));
        }
        // A delayed retry must never overwrite a later policy change.
        if let Some(existing) = stored::entry(&mut *tx, entry.project_id)
            .await
            .map_err(db)?
        {
            tx.commit().await.map_err(db)?;
            return Ok(existing.policy);
        }
    }
    stored::save(&mut tx, entry.project_id, &entry)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(entry)
}

pub(super) async fn check_install(
    state: &AppState,
    conn: &mut PgConnection,
    config: &ProfiledConfig,
    changed: bool,
) -> Result<(), AppError> {
    if state.config.terminals.is_none() && stored::has_enabled(conn).await.map_err(db)? {
        return Err(terminals_required());
    }
    if changed {
        enforce_limit(conn, config, None).await?;
    }
    Ok(())
}

/// Both the vault installer and the setter hold the installer lock. Reading
/// Settings under a share lock keeps a concurrent limit edit ordered with them.
pub(crate) async fn enforce_limit(
    conn: &mut PgConnection,
    config: &ProfiledConfig,
    adding: Option<Uuid>,
) -> Result<(), AppError> {
    let vault = config.projects.iter().map(|p| p.project_id);
    let Some(count) = stored::count_if_added(conn, vault, adding)
        .await
        .map_err(db)?
    else {
        return Ok(());
    };
    let limit = aq_role_settings::profiled_project_limit(conn)
        .await
        .map_err(crate::role_settings::error)?;
    if count > limit {
        return Err(AppError::Conflict(format!(
            "profiled execution project limit ({limit}) reached"
        )));
    }
    Ok(())
}

fn terminals_required() -> AppError {
    AppError::Conflict("configure terminal protection before enabling profiled projects".into())
}
