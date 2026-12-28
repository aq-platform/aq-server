//! Bounded reconciliation of orphaned and settled source exports.
use crate::{AppState, authz::RequireOwner, error::AppError};
use axum::{Json, Router, extract::State, routing::post};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// How long an owner transaction may sit idle while its assembly reads,
/// exports and observes main on other connections. It was unbounded (`0`):
/// a stalled assembly left its control connection `idle in transaction`
/// (task d71e4a92). The longest single wait under the owner is a main sync
/// within `git_transfer_timeout_ms` (default 10 min). Past this bound
/// PostgreSQL ends the session and its lock; publication then refuses
/// through [`confirm_owner`] and a later poll owns the operation again.
pub const OWNER_IDLE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

async fn bound_idle(tx: &mut Transaction<'static, Postgres>) -> Result<(), AppError> {
    sqlx::query("SELECT set_config('idle_in_transaction_session_timeout',$1,true)")
        .bind(format!("{}ms", OWNER_IDLE.as_millis()))
        .execute(&mut **tx)
        .await
        .map(drop)
        .map_err(crate::error::db)
}

/// Fails once PostgreSQL has ended the owner session (and so its lock).
/// A success proves the lock was held throughout, and restarts the idle bound.
pub async fn confirm_owner(owner: &mut Transaction<'static, Postgres>) -> Result<(), AppError> {
    sqlx::query("SELECT 1")
        .execute(&mut **owner)
        .await
        .map(drop)
        .map_err(crate::error::db)
}

/// The producer holds this transaction through I/O and finalization. An age
/// alone never overrides a live operation. Transaction locks disappear on crash.
pub async fn own_operation(
    state: &AppState,
    operation: Uuid,
) -> Result<Transaction<'static, Postgres>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    // The guard stays live during external I/O, up to `OWNER_IDLE`.
    bound_idle(&mut tx).await?;
    lock_operation(&mut tx, operation).await?;
    Ok(tx)
}

/// [`own_operation`] for a reconciler, which never waits behind a live owner:
/// `None` while a producer or another reconciler holds the operation.
pub(crate) async fn try_own_operation(
    state: &AppState,
    operation: Uuid,
) -> Result<Option<Transaction<'static, Postgres>>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    bound_idle(&mut tx).await?;
    let owned = try_lock_operation(&mut tx, operation).await?;
    Ok(owned.then_some(tx))
}

/// Keep deterministic offer retries usable after a terminal release, without
/// reviving an old token. Each immutable receipt selects a fresh operation ID.
/// Lock every selected ID before inspecting it so cleanup cannot race admission.
pub async fn own_offer(
    state: &AppState,
    operation: Uuid,
) -> Result<(Transaction<'static, Postgres>, Uuid), AppError> {
    let mut owner = state.store.pool.begin().await.map_err(crate::error::db)?;
    bound_idle(&mut owner).await?;
    next_offer_operation(owner, operation, None).await
}

struct OfferSource<'a> {
    admission: &'a aq_admission::SourceAdmission,
    task: Uuid,
    required_handle: Option<Uuid>,
}

/// Adopt a spare verified export. Fixed successor sources also require the
/// original handle that proves the handoff or re-pin. The operation lock fences
/// other offers and orphan cleanup through publication.
pub(crate) async fn own_scheduled_offer(
    state: &AppState,
    operation: Uuid,
    source: &aq_admission::SourceAdmission,
    task: Uuid,
    required_handle: Option<Uuid>,
) -> Result<(Transaction<'static, Postgres>, Uuid), AppError> {
    let mut owner = state.store.pool.begin().await.map_err(crate::error::db)?;
    bound_idle(&mut owner).await?;
    let source = OfferSource {
        admission: source,
        task,
        required_handle,
    };
    if let Some(reusable) = reusable_offer(&mut owner, &source, None).await?
        && try_lock_operation(&mut owner, reusable).await?
        && reusable_offer(&mut owner, &source, Some(reusable)).await? == Some(reusable)
    {
        return Ok((owner, reusable));
    }
    next_offer_operation(owner, operation, Some(&source)).await
}

async fn reusable_offer(
    conn: &mut sqlx::PgConnection,
    source: &OfferSource<'_>,
    operation: Option<Uuid>,
) -> Result<Option<Uuid>, AppError> {
    let admission = source.admission;
    sqlx::query_scalar(include_str!("reusable_offer.sql"))
        .bind(admission.project_id)
        .bind(admission.project_revision.to_string())
        .bind(admission.repository_id.to_string())
        .bind(admission.repository_binding_generation.to_string())
        .bind(&admission.resolved_object.hex)
        .bind(source.task)
        .bind(operation)
        .bind(source.required_handle.map(|handle| handle.to_string()))
        .fetch_optional(conn)
        .await
        .map_err(crate::error::db)
}

async fn try_lock_operation(
    conn: &mut sqlx::PgConnection,
    operation: Uuid,
) -> Result<bool, AppError> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,719247032))")
        .bind(operation.to_string())
        .fetch_one(conn)
        .await
        .map_err(crate::error::db)
}

async fn lock_operation(conn: &mut sqlx::PgConnection, operation: Uuid) -> Result<(), AppError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,719247032))")
        .bind(operation.to_string())
        .execute(conn)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}

async fn next_offer_operation(
    mut owner: Transaction<'static, Postgres>,
    mut operation: Uuid,
    source: Option<&OfferSource<'_>>,
) -> Result<(Transaction<'static, Postgres>, Uuid), AppError> {
    loop {
        lock_operation(&mut owner, operation).await?;
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM profiled_source_exports WHERE operation_id=$1")
                .bind(operation)
                .fetch_optional(&mut *owner)
                .await
                .map_err(crate::error::db)?;
        match state.as_deref() {
            Some("released") => {
                // Historical stores have neither released rows nor the release columns.
                let released: i64 = sqlx::query_scalar(
                    "SELECT released_at_ms FROM profiled_source_exports WHERE operation_id=$1",
                )
                .bind(operation)
                .fetch_one(&mut *owner)
                .await
                .map_err(crate::error::db)?;
                operation = Uuid::new_v5(&operation, &released.to_be_bytes());
            }
            Some("verified")
                if let Some(source) = source
                    && reusable_offer(&mut owner, source, Some(operation))
                        .await?
                        .is_none() =>
            {
                // A fresh start can have the same Graph revision and base as the
                // abandoned attempt. Its deterministic key must still pass the reuse check.
                operation = Uuid::new_v5(&operation, b"next scheduled source export");
            }
            _ => return Ok((owner, operation)),
        }
    }
}

/// Settle a failed assembly before letting any retry or reaper take ownership.
pub(in crate::profiled_execution) async fn release_offer(
    state: &AppState,
    mut owner: Transaction<'static, Postgres>,
    operation: Uuid,
    project: Uuid,
) -> Result<(), AppError> {
    use crate::error::db;
    use aq_history_caps::source_exports as storage;
    storage::set_timeouts(&mut owner).await.map_err(db)?;
    storage::lock_staging(&mut owner).await.map_err(db)?;
    let released = storage::orphans::release_owned(
        &mut owner,
        operation,
        project,
        (state.clock)().timestamp_millis(),
        "offer_assembly",
    )
    .await
    .map_err(db)?;
    owner.commit().await.map_err(db)?;
    if released && let Err(error) = super::deletions::drain(state, Some(operation)).await {
        tracing::warn!(%operation, ?error, "released source bundle deletion deferred");
    }
    Ok(())
}

/// Dry run and release use the same current eligibility predicate and locks.
/// Each page is bounded; released rows leave the candidate set on the next tick.
pub async fn reconcile(state: &AppState, dry_run: bool, actor: &str) -> Result<Value, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    aq_history_caps::source_exports::set_timeouts(&mut tx)
        .await
        .map_err(crate::error::db)?;
    aq_history_caps::source_exports::lock_staging(&mut tx)
        .await
        .map_err(crate::error::db)?;
    let age = aq_role_settings::selection_defaults(&mut tx)
        .await
        .map_err(|_| AppError::Internal)?
        .source_export_orphan_age_ms;
    let now = (state.clock)().timestamp_millis();
    let items = aq_history_caps::source_exports::orphans::reconcile(
        &mut tx, now, age as i64, dry_run, actor,
    )
    .await
    .map_err(crate::error::db)?;
    tx.commit().await.map_err(crate::error::db)?;
    let bundles = if dry_run {
        let operations = items
            .iter()
            .map(|item| (item.operation_id, item.project_id))
            .collect();
        super::deletions::preview(state, operations).await?
    } else {
        super::deletions::drain(state, None).await?
    };
    let released = items.iter().filter(|item| item.released).count();
    if !dry_run && (released > 0 || bundles.bundles > 0) {
        tracing::info!(
            released_exports = released,
            deleted_bundles = bundles.bundles,
            deleted_bytes = bundles.bytes,
            "source exports reconciled"
        );
    }
    Ok(json!({
        "dry_run":dry_run,"max_age_ms":age,"items":items,
        "released_exports":released,"bundle_deletions":bundles,
    }))
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/api/source-exports/orphans", post(command))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    #[serde(default = "yes")]
    dry_run: bool,
}
fn yes() -> bool {
    true
}
async fn command(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(body): Json<Command>,
) -> Result<Json<Value>, AppError> {
    let inventory = if body.dry_run {
        Ok(())
    } else {
        super::deletions::requeue_late_bundles(&state).await
    };
    let mut report = reconcile(&state, body.dry_run, &owner.id.to_string()).await?;
    report["transfer_retentions"] = serde_json::to_value(
        crate::source_retention::gc::exports::reconcile(&state, body.dry_run).await?,
    )
    .map_err(|_| AppError::Internal)?;
    if let Err(error) = inventory {
        report["bundle_deletions"]["inventory_error"] = json!(error.to_string());
    }
    Ok(Json(report))
}

#[cfg(test)]
mod tests {
    use super::Command;
    #[test]
    fn release_requires_explicitly_disabling_dry_run() {
        let default: Command = serde_json::from_str("{}").unwrap();
        assert!(default.dry_run);
        let release: Command = serde_json::from_str(r#"{"dry_run":false}"#).unwrap();
        assert!(!release.dry_run);
        assert!(serde_json::from_str::<Command>(r#"{"dry_run":false,"force":true}"#).is_err());
    }
}
