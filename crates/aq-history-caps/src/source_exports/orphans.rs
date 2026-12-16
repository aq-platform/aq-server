//! Releasing staging capacity keeps the original request and a terminal receipt.
use super::pressure::{LINKED, LIVE_OWNER};
use serde::Serialize;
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

#[derive(Serialize)]
pub struct Reconciled {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    created_at_ms: Option<i64>,
    reserved_bytes: i64,
    pub released: bool,
}

/// Caller holds the shared staging lock. Try operation and export-row locks:
/// the producer can be holding either while waiting for staging or publication.
pub async fn reconcile(
    conn: &mut PgConnection,
    now: i64,
    age: i64,
    dry_run: bool,
    actor: &str,
) -> Result<Vec<Reconciled>, sqlx::Error> {
    // Limit the page before taking any locks. The live-owner snapshot keeps
    // busy operations from filling the page; the try-lock closes that race.
    // Old verified exports without created_at_ms use their verification time.
    let sql = format!(
        "WITH candidates AS MATERIALIZED ( \
           SELECT e.operation_id FROM profiled_source_exports e \
           WHERE e.state IN ('pending','verified') AND NOT {LIVE_OWNER} \
           AND (CASE WHEN {LINKED} THEN e.state='verified' AND NOT profiled_source_export_protected(e.operation_id) \
                 ELSE COALESCE(e.created_at_ms,(convert_from(e.verified_bytes,'UTF8')::jsonb->>'observed_at_ms')::bigint) <= $1 END) \
           ORDER BY e.created_at_ms,e.operation_id LIMIT 64 \
         ) \
         SELECT e.operation_id,e.project_id,e.created_at_ms,e.reserved_bytes,{LINKED} AS linked \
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
        let released = if dry_run {
            false
        } else if row.get("linked") {
            // Preserve the verification for historical receipt reads. Recheck
            // eligibility with the export row and operation locked.
            sqlx::query(
                "UPDATE profiled_source_exports SET state='released',charged_bytes=0, \
                 released_at_ms=$2,release_actor=$3 WHERE operation_id=$1 AND state='verified' \
                 AND NOT profiled_source_export_protected(operation_id)",
            )
            .bind(operation_id)
            .bind(now)
            .bind(actor)
            .execute(&mut *conn)
            .await?
            .rows_affected()
                != 0
        } else {
            release_owned(conn, operation_id, project_id, now, actor).await?
        };
        items.push(Reconciled {
            operation_id,
            project_id,
            created_at_ms: row.get("created_at_ms"),
            reserved_bytes: row.get("reserved_bytes"),
            released,
        });
    }
    Ok(items)
}
