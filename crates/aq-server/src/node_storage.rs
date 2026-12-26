//! SBX25 measured storage. Nodes report disk accounting with their inventory;
//! the central host samples its own root filesystem and database size. The
//! latest report per subject feeds placement (refusal above 85%) and the F4
//! `storage.pressure` episode (opens at 80%, resolves below 75%).
use crate::error::AppError;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use std::path::Path;
use uuid::Uuid;

/// Placement refuses a node whose used share is strictly above this.
pub const REFUSE_ABOVE_BPS: i32 = 8500;
pub use aq_notification_service::sources::{OPEN_AT_BPS, RESOLVE_BELOW_BPS};
/// Subject of the central host's own report.
pub const CENTRAL: &str = "central";
/// Central state root sampled with statvfs.
pub const CENTRAL_ROOT: &str = "/var/lib/aq";
const UNCHANGED_REFRESH_MS: i64 = 60_000;

/// Measured disk accounting. Older nodes omit the whole report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageReport {
    pub disk_total_bytes: u64,
    pub disk_used_bytes: u64,
    pub disk_free_bytes: u64,
    pub disk_reserved_bytes: u64,
    /// Central only: host-side sample from the host-control spool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_disk_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_disk_observed_at_ms: Option<i64>,
    #[serde(default)]
    pub preserved_count: u64,
    #[serde(default)]
    pub preserved_bytes: u64,
    /// Boat backends only: bytes held by retained snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_snapshot_bytes: Option<u64>,
    /// Central only: `pg_database_size` of the server database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_bytes: Option<u64>,
}

impl StorageReport {
    pub fn validate(&self) -> Result<(), AppError> {
        let valid_disk = self.disk_total_bytes > 0
            && [
                self.disk_used_bytes,
                self.disk_free_bytes,
                self.disk_reserved_bytes,
            ]
            .iter()
            .all(|&bytes| bytes <= self.disk_total_bytes);
        let stored_sizes = [
            self.disk_total_bytes,
            self.preserved_bytes,
            self.retained_snapshot_bytes.unwrap_or(0),
            self.database_bytes.unwrap_or(0),
        ];
        let representable = stored_sizes.iter().all(|&bytes| bytes <= i64::MAX as u64);
        if !valid_disk || !representable {
            return Err(AppError::BadRequest("invalid storage report".into()));
        }
        Ok(())
    }

    /// Used share of the disk in basis points (0..=10000).
    pub fn used_bps(&self) -> i32 {
        if self.disk_total_bytes == 0 {
            return 10_000;
        }
        let bps = u128::from(self.disk_used_bytes) * 10_000 / u128::from(self.disk_total_bytes);
        bps.min(10_000) as i32
    }

    /// statvfs accounting: blocks free to unprivileged users are `free`; the
    /// root-only remainder is `reserved`.
    pub fn from_statvfs(path: &Path) -> Option<Self> {
        let s = nix::sys::statvfs::statvfs(path).ok()?;
        let unit = s.fragment_size() as u64;
        let total = (s.blocks() as u64).checked_mul(unit)?;
        let bfree = (s.blocks_free() as u64).checked_mul(unit)?.min(total);
        let avail = (s.blocks_available() as u64).checked_mul(unit)?.min(bfree);
        Some(Self {
            disk_total_bytes: total,
            disk_used_bytes: total - bfree,
            disk_free_bytes: avail,
            disk_reserved_bytes: bfree - avail,
            ..Self::default()
        })
    }
}

/// Publish changes immediately. Identical samples refresh the stored clock at
/// most once per minute, so repeated inventory reports avoid rewriting the row.
pub async fn record(
    conn: &mut PgConnection,
    node_id: Option<Uuid>,
    report: &StorageReport,
    observed_at_ms: u64,
) -> Result<(), AppError> {
    report.validate()?;
    let value = serde_json::to_value(report).map_err(|_| AppError::Internal)?;
    let started = std::time::Instant::now();
    let result = sqlx::query(include_str!("node_storage/upsert.sql"))
        .bind(node_id.map_or_else(|| CENTRAL.to_owned(), |id| id.to_string()))
        .bind(node_id)
        .bind(report.used_bps())
        .bind(value)
        .bind(i64::try_from(observed_at_ms).map_err(|_| AppError::Internal)?)
        .bind(UNCHANGED_REFRESH_MS)
        .execute(conn)
        .await;
    if result.is_err() || started.elapsed().as_millis() >= 250 {
        tracing::warn!(
            job = if node_id.is_some() {
                "legacy_inventory"
            } else {
                "central_storage"
            },
            statement = "node_storage_reports.upsert",
            ?node_id,
            elapsed_ms = started.elapsed().as_millis(),
            failed = result.is_err(),
            "storage report upsert slow or deferred"
        );
    }
    result.map_err(crate::error::db)?;
    Ok(())
}

/// Nodes among `nodes` whose latest report is above the refusal line.
pub async fn pressured(conn: &mut PgConnection, nodes: &[Uuid]) -> Result<Vec<Uuid>, AppError> {
    sqlx::query_scalar(
        "SELECT node_id FROM node_storage_reports WHERE node_id = ANY($1) AND used_bps > $2",
    )
    .bind(nodes)
    .bind(REFUSE_ABOVE_BPS)
    .fetch_all(conn)
    .await
    .map_err(|_| AppError::Internal)
}

/// The latest report per node among `nodes`, with its used share and
/// observation time. A stored report that no longer parses is omitted.
pub async fn latest(
    conn: &mut PgConnection,
    nodes: &[Uuid],
) -> Result<Vec<(Uuid, StorageReport, i32, u64)>, AppError> {
    let rows: Vec<(Uuid, serde_json::Value, i32, i64)> = sqlx::query_as(
        "SELECT node_id, report, used_bps, observed_at_ms FROM node_storage_reports \
         WHERE node_id = ANY($1)",
    )
    .bind(nodes)
    .fetch_all(conn)
    .await
    .map_err(|_| AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(node, report, bps, at)| {
            Some((
                node,
                serde_json::from_value(report).ok()?,
                bps,
                u64::try_from(at).ok()?,
            ))
        })
        .collect())
}

/// Sample the central root filesystem and database size into the `central`
/// report. A missing root (development hosts) records nothing.
pub async fn sample_central(
    pool: &sqlx::PgPool,
    root: &Path,
    now_ms: u64,
) -> Result<bool, AppError> {
    let root = root.to_owned();
    let Some(mut report) = tokio::task::spawn_blocking(move || StorageReport::from_statvfs(&root))
        .await
        .map_err(|_| AppError::Internal)?
    else {
        return Ok(false);
    };
    let mut conn = pool.acquire().await.map_err(|_| AppError::Internal)?;
    let size: i64 = sqlx::query_scalar("SELECT pg_database_size(current_database())")
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| AppError::Internal)?;
    report.database_bytes = u64::try_from(size).ok();
    record(&mut conn, None, &report, now_ms).await?;
    Ok(true)
}

/// SBX22(a) node preserve event: one `sandbox.preserved` notification per
/// event, carrying the node, bytes held and the preservation expiry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreservedEvent {
    pub event_id: Uuid,
    pub attempt_id: Uuid,
    pub preserved_bytes: u64,
    pub expires_at_ms: u64,
}

pub fn routes(state: crate::AppState) -> axum::Router<crate::AppState> {
    axum::Router::new()
        .route(
            "/v1/worker/storage/preserved",
            axum::routing::post(preserved),
        )
        .layer(axum::extract::DefaultBodyLimit::max(4096))
        .with_state(state)
}

async fn preserved(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    headers: axum::http::HeaderMap,
    axum::Json(event): axum::Json<PreservedEvent>,
) -> Result<axum::Json<serde_json::Value>, AppError> {
    use crate::notifications::Error;
    let auth = crate::worker_api::authenticate_context(&state, &headers).await?;
    let policy =
        crate::notifications::policy::Policy::new(crate::notifications::api::service(&state));
    match policy
        .observe_preserved(
            event.event_id,
            crate::notifications::sources::Preservation {
                node: auth.node().id,
                attempt: event.attempt_id,
                bytes: event.preserved_bytes,
                expires_at_ms: event.expires_at_ms,
            },
        )
        .await
    {
        Ok(result) => Ok(axum::Json(
            serde_json::json!({ "observed": result.is_some() }),
        )),
        Err(Error::Invalid) => Err(AppError::BadRequest("invalid preserve event".into())),
        Err(Error::NotFound) => Err(AppError::NotFound("attempt not found on node".into())),
        Err(_) => Err(AppError::Internal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn storage_upsert_bounds_unchanged_refreshes_and_publishes_pressure_changes() {
        let test = crate::test_support::TestDb::create().await;
        let store = test.store().await;
        let pool = &store.report_pool;
        let mut conn = pool.acquire().await.unwrap();
        let current = || {
            sqlx::query_as::<_, (i64, i32)>(
                "SELECT observed_at_ms,used_bps FROM node_storage_reports WHERE subject='central'",
            )
            .fetch_one(pool)
        };
        let mut report = StorageReport {
            disk_total_bytes: 100,
            disk_used_bytes: 70,
            disk_free_bytes: 30,
            ..Default::default()
        };
        record(&mut conn, None, &report, 1).await.unwrap();
        record(&mut conn, None, &report, 60_000).await.unwrap();
        assert_eq!(current().await.unwrap(), (1, 7000));
        record(&mut conn, None, &report, 60_001).await.unwrap();
        assert_eq!(current().await.unwrap(), (60_001, 7000));
        report.disk_used_bytes = 86;
        report.disk_free_bytes = 14;
        record(&mut conn, None, &report, 60_002).await.unwrap();
        assert_eq!(current().await.unwrap(), (60_002, 8600));
        report.disk_used_bytes = 60;
        report.disk_free_bytes = 40;
        record(&mut conn, None, &report, 60_001).await.unwrap();
        assert_eq!(current().await.unwrap(), (60_002, 8600));
    }
}
