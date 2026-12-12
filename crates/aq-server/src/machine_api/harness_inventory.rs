//! Fresh authenticated machine bundle reports shared by its enrolled slots.
use crate::error::AppError;
use aq_protocol::HarnessBundleStatus;
use aq_selection::{InstalledHarness, harness_catalog::BundleInventory};
use sqlx::PgConnection;
use uuid::Uuid;

#[cfg(feature = "test-support")]
const BUNDLE_INVENTORY_FORMAT: u32 = 279;

pub(super) async fn record(
    conn: &mut PgConnection,
    node: Uuid,
    now: i64,
    report: &[HarnessBundleStatus],
) -> Result<(), AppError> {
    #[cfg(feature = "test-support")]
    if aq_machine_control::slots::schema_version(conn)
        .await
        .map_err(crate::machine_api::mapped)?
        < BUNDLE_INVENTORY_FORMAT
    {
        return Ok(());
    }
    let value = serde_json::to_value(report).map_err(|_| AppError::Internal)?;
    sqlx::query(
        "INSERT INTO node_harness_bundles(node_id, reported_at_ms, harnesses) VALUES($1, $2, $3)
         ON CONFLICT(node_id) DO UPDATE
         SET reported_at_ms = excluded.reported_at_ms, harnesses = excluded.harnesses
         WHERE node_harness_bundles.reported_at_ms <= excluded.reported_at_ms",
    )
    .bind(node)
    .bind(now)
    .bind(value)
    .execute(conn)
    .await
    .map_err(crate::error::db)?;
    Ok(())
}

pub(crate) async fn attach(
    conn: &mut PgConnection,
    node: Uuid,
    boot: Uuid,
    now: u64,
    harnesses: &mut [InstalledHarness],
) -> Result<(), AppError> {
    #[cfg(feature = "test-support")]
    if aq_machine_control::slots::schema_version(conn)
        .await
        .map_err(crate::machine_api::mapped)?
        < BUNDLE_INVENTORY_FORMAT
    {
        return Ok(());
    }
    let oldest = now.saturating_sub(aq_machine_control::limits::current().inventory_freshness_ms);
    let value: Option<serde_json::Value> = sqlx::query_scalar("SELECT b.harnesses FROM node_harness_bundles b JOIN nodes reporter ON reporter.id=b.node_id JOIN nodes target ON target.id=$1 JOIN execution_nodes e ON e.node_id=target.id WHERE (reporter.id=target.id OR reporter.machine_key=target.machine_key) AND reporter.revoked_at IS NULL AND e.state#>>'{identity,boot_id}'=$2 AND b.reported_at_ms >= $3 AND b.reported_at_ms <= $4 AND b.reported_at_ms >= COALESCE((e.state#>>'{native,registered_at_ms}')::bigint,0) ORDER BY b.reported_at_ms DESC LIMIT 1 FOR SHARE OF b")
        .bind(node).bind(boot.to_string()).bind(oldest as i64).bind(now as i64).fetch_optional(conn).await.map_err(crate::error::db)?;
    let report: Vec<HarnessBundleStatus> = value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| AppError::Internal)?
        .unwrap_or_default();
    for h in harnesses {
        h.bundle = report
            .iter()
            .find(|b| b.name == h.harness)
            .map(|b| BundleInventory {
                installed: b.installed,
                version: b.version.clone(),
                bundle_digest: b.bundle_digest.clone(),
                runnable_models: b.runnable_models.clone(),
                unsupported_models: b.unsupported_models.clone(),
            });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
