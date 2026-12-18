//! Additional history is part of the frozen Home offer, never resolved from
//! client-supplied Git arguments or the role/project as it happens to be today.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct History {
    pub allow_merge: bool,
    pub optional_history: bool,
    pub branches: BTreeMap<String, Pin>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Pin {
    pub head: String,
    pub retention_handle: Uuid,
}

pub async fn frozen(pool: &PgPool, attempt: Uuid) -> sqlx::Result<History> {
    let value: Option<sqlx::types::Json<History>> = sqlx::query_scalar(
        "SELECT scope->'home_history' FROM task_workspace_offer_fences
         WHERE attempt_id=$1 AND scope ? 'home_history'",
    )
    .bind(attempt)
    .fetch_optional(pool)
    .await?;
    Ok(value.map(|v| v.0).unwrap_or_default())
}

#[derive(Clone)]
pub(super) struct Retained(pub Uuid);

// Called after the live grant check, for this attempt's Home repository only.
pub(super) async fn authorize<B>(
    pool: &PgPool,
    attempt: Uuid,
    request: &mut Request<B>,
) -> Result<(), Refusal> {
    if let Some(value) = request.headers().get("aq-fetch-retained") {
        let handle = value
            .to_str()
            .ok()
            .and_then(|v| Uuid::try_parse(v).ok())
            .ok_or(Refusal::BadRequest("invalid Git retention handle"))?;
        let history = frozen(pool, attempt)
            .await
            .map_err(|_| Refusal::Unavailable)?;
        if !history
            .branches
            .values()
            .any(|pin| pin.retention_handle == handle)
        {
            return Err(Refusal::Forbidden("branch outside attempt grant"));
        }
        request.extensions_mut().insert(Retained(handle));
    }
    Ok(())
}
