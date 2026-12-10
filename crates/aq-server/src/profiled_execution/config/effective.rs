//! Project policy reads with stored entries taking precedence over the vault.
use super::{ProjectPolicy, ProjectPolicyRecord};
#[cfg(feature = "research_loops")]
use crate::error::db;
use crate::{AppState, error::AppError};
use sqlx::PgExecutor;
use uuid::Uuid;

#[cfg(feature = "research_loops")]
use aq_research::project_execution as stored;

#[cfg(feature = "research_loops")]
pub(crate) fn tables(_state: &AppState) -> bool {
    const PROJECT_EXECUTION_FORMAT: u32 = 261;
    #[cfg(feature = "test-support")]
    if let Some(format) = _state.store.fixture_profile {
        return format >= PROJECT_EXECUTION_FORMAT;
    }
    const { assert!(crate::STATE_FORMAT_VERSION >= PROJECT_EXECUTION_FORMAT) };
    true
}

pub(crate) async fn projects<'e>(
    state: &AppState,
    _db: impl PgExecutor<'e>,
) -> sqlx::Result<Vec<ProjectPolicy>> {
    let Some(config) = &state.config.profiled_execution else {
        return Ok(Vec::new());
    };
    #[cfg(feature = "research_loops")]
    if tables(state) {
        return stored::with_overrides(_db, &config.projects, |p| p.project_id).await;
    }
    Ok(config.projects.clone())
}

pub(crate) async fn enabled_projects<'e>(
    state: &AppState,
    db: impl PgExecutor<'e>,
) -> sqlx::Result<Vec<Uuid>> {
    Ok(projects(state, db)
        .await?
        .into_iter()
        .filter_map(|project| project.enabled.then_some(project.project_id))
        .collect())
}

pub(crate) async fn project<'e>(
    state: &AppState,
    _db: impl PgExecutor<'e>,
    id: Uuid,
) -> sqlx::Result<Option<ProjectPolicy>> {
    let Some(config) = &state.config.profiled_execution else {
        return Ok(None);
    };
    #[cfg(feature = "research_loops")]
    if tables(state)
        && let Some(entry) = stored::entry(_db, id).await?
    {
        return Ok(Some(entry.policy));
    }
    Ok(config
        .projects
        .iter()
        .find(|policy| policy.project_id == id)
        .cloned())
}

pub(crate) async fn record<'e>(
    state: &AppState,
    _db: impl PgExecutor<'e>,
    id: Uuid,
) -> Result<ProjectPolicyRecord, AppError> {
    let config = state
        .config
        .profiled_execution
        .as_deref()
        .ok_or_else(|| AppError::Conflict("profiled project policy not configured".into()))?;
    #[cfg(feature = "research_loops")]
    if tables(state)
        && let Some(entry) = stored::entry::<ProjectPolicy>(_db, id).await.map_err(db)?
    {
        return entry
            .policy
            .stored_record(entry.revision)
            .map_err(|_| AppError::Internal);
    }
    config.project_policy_record(id).map_err(AppError::Conflict)
}

/// Lock the binding even for a vault entry. A concurrent first override needs
/// the binding's exclusive lock before it can change the project's authority.
#[cfg(feature = "research_loops")]
pub(crate) async fn stored_record_locked(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<Option<ProjectPolicyRecord>, AppError> {
    if !tables(state) || state.config.profiled_execution.is_none() {
        return Ok(None);
    }
    sqlx::query("SELECT project_id FROM project_execution_bindings WHERE project_id=$1 FOR SHARE")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(db)?;
    stored::entry::<ProjectPolicy>(conn, id)
        .await
        .map_err(db)?
        .map(|entry| {
            entry
                .policy
                .stored_record(entry.revision)
                .map_err(|_| AppError::Internal)
        })
        .transpose()
}
