//! Which exact pending source exports hold a project's quota, and whether a
//! live owner is still working on each. Read-only: nothing here releases or
//! re-exports anything.
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// A granted transaction lock on the operation's owner key, the key
/// `own_operation` and the orphan reaper take: a producer or reconciler is
/// still working on `e.operation_id`. A crashed owner holds no lock.
pub(super) const LIVE_OWNER: &str = "EXISTS(SELECT 1 FROM pg_locks k WHERE k.locktype='advisory' AND k.granted AND k.objsubid=1 \
 AND k.database=(SELECT d.oid FROM pg_database d WHERE d.datname=current_database()) \
 AND k.classid::BIGINT=((hashtextextended(e.operation_id::TEXT,719247032)>>32)&4294967295) \
 AND k.objid::BIGINT=(hashtextextended(e.operation_id::TEXT,719247032)&4294967295))";
pub(super) const LINKED: &str = "(EXISTS(SELECT 1 FROM profiled_launch_source_exports l WHERE l.operation_id=e.operation_id) \
 OR EXISTS(SELECT 1 FROM source_bases b WHERE b.profiled_export_operation_id=e.operation_id))";
const REQUEST: &str = "convert_from(e.request_bytes,'UTF8')::JSONB";

/// The exact source an export bundles: the same project, repository, binding
/// generation and base commit make the same Git work, whatever task asked.
pub struct Source<'a> {
    pub project: Uuid,
    pub repository: Uuid,
    pub binding_generation: u64,
    pub base: &'a str,
}

/// Another pending export of exactly `source` (not `operation`) whose owner is
/// live. A new reservation for it would charge a second full bundle for work
/// that is already being exported or reconciled.
pub async fn in_flight(
    conn: &mut PgConnection,
    source: &Source<'_>,
    operation: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let sql = format!(
        "SELECT e.operation_id FROM profiled_source_exports e WHERE e.state='pending' AND e.project_id=$1 \
         AND e.operation_id<>$2 AND {REQUEST}->>'repository_id'=$3::TEXT \
         AND ({REQUEST}->>'binding_generation')::BIGINT=$4 AND {REQUEST}->'base'->>'hex'=$5 \
         AND {LIVE_OWNER} ORDER BY e.operation_id LIMIT 1"
    );
    sqlx::query_scalar(&sql)
        .bind(source.project)
        .bind(operation)
        .bind(source.repository.to_string())
        .bind(i64::try_from(source.binding_generation).unwrap_or(i64::MAX))
        .bind(source.base)
        .fetch_optional(conn)
        .await
}

/// One pending export, as the project diagnostic shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub operation_id: Uuid,
    pub created_at_ms: Option<i64>,
    pub reserved_bytes: i64,
    /// What it counts against the project's source-export metadata cap.
    pub metadata_bytes: i64,
    pub project_revision: Option<i64>,
    pub repository_id: Option<String>,
    pub binding_generation: Option<i64>,
    pub base: Option<String>,
    pub linked: bool,
    pub live_owner: bool,
}

/// All of a project's pending exports: their count and charges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub rows: i64,
    pub reserved_bytes: i64,
    pub metadata_bytes: i64,
}

/// The project's pending exports, oldest first, at most `limit`, and the
/// totals over all of them.
pub async fn pending(
    conn: &mut PgConnection,
    project: Uuid,
    limit: i64,
) -> Result<(Vec<Pending>, Totals), sqlx::Error> {
    let totals: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*),COALESCE(sum(reserved_bytes),0)::BIGINT,COALESCE(sum(octet_length(request_bytes)+4194304),0)::BIGINT \
         FROM profiled_source_exports WHERE state='pending' AND project_id=$1",
    )
    .bind(project)
    .fetch_one(&mut *conn)
    .await?;
    let sql = format!(
        "SELECT e.operation_id,e.created_at_ms,e.reserved_bytes,(octet_length(e.request_bytes)+4194304)::BIGINT AS metadata_bytes, \
         ({REQUEST}->>'project_revision')::BIGINT AS project_revision,{REQUEST}->>'repository_id' AS repository_id, \
         ({REQUEST}->>'binding_generation')::BIGINT AS binding_generation,{REQUEST}->'base'->>'hex' AS base, \
         {LINKED} AS linked,{LIVE_OWNER} AS live_owner \
         FROM profiled_source_exports e WHERE e.state='pending' AND e.project_id=$1 \
         ORDER BY e.created_at_ms NULLS FIRST,e.operation_id LIMIT $2"
    );
    let rows = sqlx::query(&sql)
        .bind(project)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
    let items = rows
        .into_iter()
        .map(|row| Pending {
            operation_id: row.get("operation_id"),
            created_at_ms: row.get("created_at_ms"),
            reserved_bytes: row.get("reserved_bytes"),
            metadata_bytes: row.get("metadata_bytes"),
            project_revision: row.get("project_revision"),
            repository_id: row.get("repository_id"),
            binding_generation: row.get("binding_generation"),
            base: row.get("base"),
            linked: row.get("linked"),
            live_owner: row.get("live_owner"),
        })
        .collect();
    let (rows, reserved_bytes, metadata_bytes) = totals;
    Ok((
        items,
        Totals {
            rows,
            reserved_bytes,
            metadata_bytes,
        },
    ))
}

/// The stored state of one export, read by the caller that holds its owner
/// lock: its project, state and whether a launch or source base links it.
pub async fn owned_state(
    conn: &mut PgConnection,
    operation: Uuid,
) -> Result<Option<(Uuid, String, bool)>, sqlx::Error> {
    let sql = format!(
        "SELECT e.project_id,e.state,{LINKED} AS linked FROM profiled_source_exports e WHERE e.operation_id=$1"
    );
    let row = sqlx::query(&sql)
        .bind(operation)
        .fetch_optional(conn)
        .await?;
    Ok(row.map(|r| (r.get("project_id"), r.get("state"), r.get("linked"))))
}

/// Terminal release receipts, newest first, independent of the pending page.
pub async fn recent_releases(
    conn: &mut PgConnection,
    project: Uuid,
    limit: i64,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('operation_id',operation_id,'state',state, \
         'released_at_ms',released_at_ms,'release_actor',release_actor, \
         'reserved_bytes',reserved_bytes,'charged_bytes',charged_bytes) \
         FROM profiled_source_exports WHERE project_id=$1 AND state='released' \
         ORDER BY released_at_ms DESC,operation_id LIMIT $2",
    )
    .bind(project)
    .bind(limit)
    .fetch_all(conn)
    .await
}
