//! Releasing staging capacity keeps the original request and a terminal receipt.
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// Caller holds the shared staging lock. Try operation locks rather than wait:
/// a live producer can be waiting for staging while holding its operation lock.
pub async fn reconcile(
    conn: &mut PgConnection,
    now: i64,
    age: i64,
    dry_run: bool,
    actor: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query("SELECT e.operation_id,e.project_id,e.created_at_ms,e.reserved_bytes FROM profiled_source_exports e WHERE e.state='pending' AND e.created_at_ms <= $1 AND NOT EXISTS(SELECT 1 FROM profiled_launch_source_exports l WHERE l.operation_id=e.operation_id) AND NOT EXISTS(SELECT 1 FROM source_bases b WHERE b.profiled_export_operation_id=e.operation_id) AND pg_try_advisory_xact_lock(hashtextextended(e.operation_id::TEXT,719247032)) ORDER BY e.created_at_ms,e.operation_id LIMIT 64 FOR UPDATE OF e SKIP LOCKED")
        .bind(now.saturating_sub(age)).fetch_all(&mut *conn).await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let operation_id: Uuid = row.get("operation_id");
        if !dry_run {
            sqlx::query("UPDATE profiled_source_exports SET state='released',charged_bytes=0,released_at_ms=$2,release_actor=$3 WHERE operation_id=$1 AND state='pending'")
                .bind(operation_id).bind(now).bind(actor).execute(&mut *conn).await?;
        }
        items.push(json!({
            "operation_id": operation_id,
            "project_id": row.get::<Uuid, _>("project_id"),
            "created_at_ms": row.get::<i64, _>("created_at_ms"),
            "reserved_bytes": row.get::<i64, _>("reserved_bytes"),
            "released": !dry_run,
        }));
    }
    Ok(items)
}
