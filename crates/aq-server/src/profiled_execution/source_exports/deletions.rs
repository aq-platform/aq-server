//! PostgreSQL journals the intent before unlinking from the shared aq-git store.
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_delivery::source_transport::files::{BundleInventory, Installation};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::HashSet, io, path::Path};
use uuid::Uuid;

const PAGE: i64 = 64;
const RETRY_MS: i64 = 60_000;
const DUE: &str =
    "SELECT d.retry_at_ms,d.operation_id,e.project_id FROM profiled_source_bundle_deletions d
     JOIN profiled_source_exports e USING(operation_id)
     WHERE e.state='released' AND d.deleted_at_ms IS NULL AND d.retry_at_ms<=$1
       AND ($2::UUID IS NULL OR d.operation_id=$2)
     ORDER BY d.retry_at_ms,d.operation_id LIMIT $3";

#[derive(Default, Serialize)]
pub(super) struct Report {
    pub(super) bundles: u64,
    pub(super) bytes: u64,
    already_absent: u64,
    failed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    inventory_error: Option<String>,
}

fn open(root: &Path) -> io::Result<Installation> {
    let installation = Installation::open(root).map_err(io::Error::other)?;
    installation.id().map_err(io::Error::other)?;
    Ok(installation)
}

pub(super) async fn drain(state: &AppState, operation: Option<Uuid>) -> Result<Report, AppError> {
    let mut report = Report::default();
    let Some(runtime) = &state.source_retention else {
        return Ok(report);
    };
    let now = (state.clock)().timestamp_millis();
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let operations: Vec<(i64, Uuid, Uuid)> =
        sqlx::query_as(&format!("{DUE} FOR UPDATE OF d SKIP LOCKED"))
            .bind(now)
            .bind(operation)
            .bind(PAGE)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
    if operations.is_empty() {
        return Ok(report);
    }

    let root = runtime.config.git_root.clone();
    let outcomes = tokio::task::spawn_blocking(move || {
        let installation = open(&root);
        operations
            .into_iter()
            .map(|(_, op, project)| {
                let outcome = match &installation {
                    Ok(store) => store.delete_released_bundle(op, project),
                    Err(error) => Err(io::Error::other(error.to_string())),
                };
                (op, outcome)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| {
        tracing::warn!(%error, "aq-git bundle deletion task failed");
        AppError::Internal
    })?;
    for (op, outcome) in outcomes {
        match outcome {
            Ok(bytes) => {
                report.bundles += u64::from(bytes.is_some());
                report.bytes += bytes.unwrap_or(0);
                report.already_absent += u64::from(bytes.is_none());
                sqlx::query("UPDATE profiled_source_bundle_deletions SET deleted_at_ms=$2,deleted_bytes=$3,last_error=NULL WHERE operation_id=$1")
                    .bind(op).bind(now).bind(bytes.unwrap_or(0) as i64)
                    .execute(&mut *tx).await.map_err(db)?;
            }
            Err(error) => {
                report.failed += 1;
                tracing::warn!(operation_id=%op, %error, "aq-git bundle deletion will retry");
                sqlx::query("UPDATE profiled_source_bundle_deletions SET retry_at_ms=$2,last_error=$3 WHERE operation_id=$1")
                    .bind(op).bind(now.saturating_add(RETRY_MS)).bind(error.to_string())
                    .execute(&mut *tx).await.map_err(db)?;
            }
        }
    }
    tx.commit().await.map_err(db)?;
    Ok(report)
}

pub(super) async fn preview(
    state: &AppState,
    candidates: Vec<(Uuid, Uuid)>,
) -> Result<Report, AppError> {
    let Some(runtime) = &state.source_retention else {
        return Ok(Report::default());
    };
    let mut report = Report::default();
    let present = bundle_operations(state).await.unwrap_or_else(|error| {
        report.inventory_error = Some(error.to_string());
        Vec::new()
    });
    let mut operations: Vec<(i64, Uuid, Uuid)> = sqlx::query_as(
        "SELECT CASE WHEN d.deleted_at_ms IS NULL THEN d.retry_at_ms ELSE 0 END AS due,
                d.operation_id,e.project_id
         FROM profiled_source_bundle_deletions d JOIN profiled_source_exports e USING(operation_id)
         WHERE e.state='released'
           AND ((d.deleted_at_ms IS NULL AND d.retry_at_ms<=$1)
             OR (d.deleted_at_ms IS NOT NULL AND d.operation_id=ANY($2)))
         ORDER BY due,d.operation_id LIMIT $3",
    )
    .bind((state.clock)().timestamp_millis())
    .bind(&present)
    .bind(PAGE)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)?;
    operations.extend(candidates.into_iter().map(|(op, project)| (0, op, project)));
    operations.sort_unstable();
    let mut seen = HashSet::new();
    operations.retain(|&(_, operation, _)| seen.insert(operation));
    operations.truncate(PAGE as usize);
    let root = runtime.config.git_root.clone();
    tokio::task::spawn_blocking(move || {
        let installation = open(&root);
        for (_, operation, project) in operations {
            match installation
                .as_ref()
                .map_err(|error| io::Error::other(error.to_string()))
                .and_then(|store| store.profiled_bundle_bytes(operation, project))
            {
                Ok(Some(bytes)) => {
                    report.bundles += 1;
                    report.bytes += bytes;
                }
                Ok(None) => report.already_absent += 1,
                Err(_) => report.failed += 1,
            }
        }
        report
    })
    .await
    .map_err(|error| {
        tracing::warn!(%error, "aq-git bundle deletion preview failed");
        AppError::Internal
    })
}

async fn inventory(state: &AppState) -> io::Result<BundleInventory> {
    let root = state
        .source_retention
        .as_ref()
        .ok_or_else(|| io::Error::other("source retention is not configured"))?
        .config
        .git_root
        .clone();
    tokio::task::spawn_blocking(move || open(&root)?.bundles())
        .await
        .map_err(io::Error::other)?
}

async fn bundle_operations(state: &AppState) -> io::Result<Vec<Uuid>> {
    if state.source_retention.is_none() {
        return Ok(Vec::new());
    }
    let inventory = inventory(state).await?;
    Ok(inventory
        .bundles
        .into_iter()
        .map(|(id, _)| id)
        .chain(inventory.unreadable)
        .collect())
}

/// A dispatched export can finish after its server owner releases it. Retry
/// even unreadable members, so diagnostics can report the failed deletion.
pub(crate) async fn requeue_late_bundles(state: &AppState) -> anyhow::Result<()> {
    let operations = bundle_operations(state).await?;
    if operations.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE profiled_source_bundle_deletions d
                 SET deleted_at_ms=NULL,deleted_bytes=NULL,retry_at_ms=0
                 FROM profiled_source_exports e
                 WHERE d.operation_id=e.operation_id AND e.state='released'
                   AND d.deleted_at_ms IS NOT NULL AND d.operation_id=ANY($1)",
    )
    .bind(&operations)
    .execute(&state.store.pool)
    .await?;
    Ok(())
}

pub(crate) async fn diagnostics(state: &AppState) -> Result<Value, AppError> {
    let (pending, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(last_error) FROM profiled_source_bundle_deletions
         WHERE deleted_at_ms IS NULL",
    )
    .fetch_one(&state.store.pool)
    .await
    .map_err(db)?;
    let mut result = json!({
        "bundle_count":null, "bundle_bytes":null,
        "pending_deletions":pending, "failed_deletions":failed,
    });
    if state.source_retention.is_some() {
        match inventory(state).await {
            Ok(inventory) => {
                result["bundle_count"] = json!(inventory.bundles.len());
                result["bundle_bytes"] = json!(
                    inventory
                        .bundles
                        .iter()
                        .map(|(_, bytes)| bytes)
                        .sum::<u64>()
                );
                result["unreadable_entries"] = json!(inventory.unreadable.len());
            }
            Err(error) => result["inventory_error"] = json!(error.to_string()),
        }
    }
    Ok(result)
}
