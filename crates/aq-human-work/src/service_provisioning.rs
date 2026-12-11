//! The service-provisioning evidence an attempt's worker reported with its
//! Started or launch-closure request (task bd9a1c5e), for task.work and the
//! attempt history. A worker claim, shown as recorded.
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use uuid::Uuid;

/// Per attempt, its reports in order (`started` before `launch_closure`):
/// `[{report, recorded_at_ms, workspace_required, backend, services}]`. Attempts without evidence are absent.
pub async fn by_attempt(
    pool: &PgPool,
    attempts: &[Uuid],
) -> Result<HashMap<Uuid, Value>, sqlx::Error> {
    let mut shown: HashMap<Uuid, Value> = HashMap::new();
    if attempts.is_empty() {
        return Ok(shown);
    }
    let rows = sqlx::query(
        "SELECT attempt_id,report,evidence,recorded_at_ms FROM attempt_service_provisioning \
         WHERE attempt_id=ANY($1) ORDER BY attempt_id,report DESC",
    )
    .bind(attempts)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let evidence: Value = row.try_get("evidence")?;
        let report = json!({
            "report": row.try_get::<String, _>("report")?,
            "recorded_at_ms": row.try_get::<i64, _>("recorded_at_ms")?,
            "workspace_required": evidence["workspace_required"],
            "backend": evidence["backend"],
            "services": evidence["services"],
        });
        let entry = shown
            .entry(row.try_get("attempt_id")?)
            .or_insert_with(|| json!([]));
        if let Some(list) = entry.as_array_mut() {
            list.push(report);
        }
    }
    Ok(shown)
}
