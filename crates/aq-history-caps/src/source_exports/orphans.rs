//! Releasing staging capacity keeps the original request and a terminal receipt.
use super::pressure::{LINKED, LIVE_OWNER};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// The caller holds both the operation owner lock and the shared staging lock.
/// A committed launch link takes precedence even if publication returned a DB error.
pub async fn release_owned(
    conn: &mut PgConnection,
    operation: Uuid,
    project: Uuid,
    now: i64,
    actor: &str,
) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "UPDATE profiled_source_exports e SET state='released',charged_bytes=0, \
         verified_bytes=NULL,verified_digest=NULL,released_at_ms=$2,release_actor=$3 \
         WHERE e.operation_id=$1 AND e.project_id=$4 \
         AND e.state IN ('pending','verified') AND NOT {LINKED}"
    );
    let result = sqlx::query(&sql)
        .bind(operation)
        .bind(now)
        .bind(actor)
        .bind(project)
        .execute(conn)
        .await?;
    Ok(result.rows_affected() != 0)
}

/// Caller holds the shared staging lock. Try operation locks rather than wait:
/// a live producer can be waiting for staging while holding its operation lock.
pub async fn reconcile(
    conn: &mut PgConnection,
    now: i64,
    age: i64,
    dry_run: bool,
    actor: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    // Limit the page before taking any locks. The live-owner snapshot keeps
    // busy operations from filling the page; the try-lock closes that race.
    // Old verified exports without created_at_ms use their verification time.
    let sql = format!(
        "WITH candidates AS MATERIALIZED ( \
           SELECT e.operation_id FROM profiled_source_exports e \
           WHERE e.state IN ('pending','verified') AND NOT {LINKED} AND NOT {LIVE_OWNER} \
           AND COALESCE(e.created_at_ms,(convert_from(e.verified_bytes,'UTF8')::jsonb->>'observed_at_ms')::bigint) <= $1 \
           ORDER BY e.created_at_ms,e.operation_id LIMIT 64 \
         ) \
         SELECT e.operation_id,e.project_id,e.created_at_ms,e.reserved_bytes \
         FROM candidates JOIN profiled_source_exports e USING (operation_id) \
         WHERE pg_try_advisory_xact_lock(hashtextextended(candidates.operation_id::TEXT,719247032)) \
         ORDER BY e.created_at_ms,e.operation_id FOR UPDATE OF e SKIP LOCKED"
    );
    let rows = sqlx::query(&sql)
        .bind(now.saturating_sub(age))
        .fetch_all(&mut *conn)
        .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let operation_id: Uuid = row.get("operation_id");
        let project_id: Uuid = row.get("project_id");
        let released =
            !dry_run && release_owned(conn, operation_id, project_id, now, actor).await?;
        items.push(json!({
            "operation_id": operation_id,
            "project_id": project_id,
            "created_at_ms": row.get::<Option<i64>, _>("created_at_ms"),
            "reserved_bytes": row.get::<i64, _>("reserved_bytes"),
            "released": released,
        }));
    }
    Ok(items)
}
