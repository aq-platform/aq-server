//! Releasing staging capacity keeps the original request and a terminal receipt.
use super::pressure::LINKED;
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

/// The operation owner locks granted now, read once per scan: the keys of
/// [`super::pressure::LIVE_OWNER`], as a set the scan anti-joins by hash.
const LIVE_OWNERS: &str = "SELECT k.classid::BIGINT AS classid,k.objid::BIGINT AS objid FROM pg_locks k \
 WHERE k.locktype='advisory' AND k.granted AND k.objsubid=1 \
 AND k.database=(SELECT d.oid FROM pg_database d WHERE d.datname=current_database())";

/// The reaper's candidate page: at most 64 eligible exports, each returned
/// only once its operation lock and export row lock are taken. `$1` is the
/// age cutoff. [`reconcile`] runs exactly this statement.
///
/// It runs every second, so each part is evaluated once per scan, not once
/// per export (task d5580838): the granted owner locks and the protected
/// linked exports are sets, computed first. Eligibility is unchanged: no live
/// owner, and linked exports verified and unprotected, unlinked ones aged.
pub fn candidate_scan_sql() -> String {
    // Limit the page before taking any locks. The live-owner snapshot keeps
    // busy operations from filling the page; the try-lock closes that race.
    // Old verified exports without created_at_ms use their verification time.
    format!(
        "WITH live AS MATERIALIZED ({LIVE_OWNERS}), \
         linked AS MATERIALIZED ( \
           SELECT e.operation_id FROM profiled_source_exports e WHERE e.state='verified' AND {LINKED} \
         ), \
         protected AS MATERIALIZED ( \
           SELECT p.operation_id FROM profiled_source_exports_protected( \
             ARRAY(SELECT operation_id FROM linked)) AS p(operation_id) \
         ), \
         candidates AS MATERIALIZED ( \
           SELECT e.operation_id FROM profiled_source_exports e \
           WHERE e.state IN ('pending','verified') \
           AND NOT EXISTS(SELECT 1 FROM live k \
             WHERE k.classid=((hashtextextended(e.operation_id::TEXT,719247032)>>32)&4294967295) \
             AND k.objid=(hashtextextended(e.operation_id::TEXT,719247032)&4294967295)) \
           AND (CASE WHEN {LINKED} THEN e.state='verified' \
                   AND NOT EXISTS(SELECT 1 FROM protected p WHERE p.operation_id=e.operation_id) \
                 ELSE COALESCE(e.created_at_ms,(convert_from(e.verified_bytes,'UTF8')::jsonb->>'observed_at_ms')::bigint) <= $1 END) \
           ORDER BY e.created_at_ms,e.operation_id LIMIT 64 \
         ) \
         SELECT e.operation_id,e.project_id,e.created_at_ms,e.reserved_bytes,{LINKED} AS linked \
         FROM candidates JOIN profiled_source_exports e USING (operation_id) \
         WHERE pg_try_advisory_xact_lock(hashtextextended(candidates.operation_id::TEXT,719247032)) \
         ORDER BY e.created_at_ms,e.operation_id FOR UPDATE OF e SKIP LOCKED"
    )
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
    let sql = candidate_scan_sql();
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
