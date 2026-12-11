//! Bounded supervisor runtime metadata shared by the controller and read API.
use serde::Serialize;
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[derive(Serialize)]
pub struct Event {
    pub key: String,
    pub at_ms: u64,
    pub kind: &'static str,
    pub detail: Value,
}

pub async fn append(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    instance: Uuid,
    events: &[Event],
) -> sqlx::Result<()> {
    if !events.is_empty() {
        sqlx::query("SELECT append_supervisor_telemetry($1,$2,$3)")
            .bind(conversation)
            .bind(instance)
            .bind(sqlx::types::Json(events))
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}
