//! Owner-only, read-only terminal views of persistent supervisors. A producer's
//! authenticated identity is its conversation, never an enrolled worker node.
use super::*;
use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

pub(super) fn human_routes() -> Router<Service> {
    Router::new()
        .route(
            "/api/supervisors/{id}/terminal/connect",
            post(terminal::connect),
        )
        .route("/api/supervisors/{id}/terminal/live", get(stream::browser))
        .layer(DefaultBodyLimit::max(4096))
}
pub(super) fn producer_routes() -> Router<Service> {
    Router::new().route("/v1/supervisor/{id}/terminal-stream", get(stream::worker))
}
pub(super) async fn subject(s: &Service, id: Uuid) -> Result<(Uuid, bool)> {
    let (limits, _) = aq_role_settings::supervisor_limits(&s.pool)
        .await
        .map_err(|_| {
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Supervisor Settings unavailable",
            )
        })?;
    let live: Option<bool> = sqlx::query_scalar("SELECT c.enabled AND COALESCE(r.phase='running' AND r.heartbeat_at_ms>=$2,FALSE) FROM supervisor_controls c LEFT JOIN supervisor_sessions r USING(conversation_id) WHERE c.conversation_id=$1")
        .bind(id).bind(now().saturating_sub(limits.heartbeat_stale_ms as i64))
        .fetch_optional(&s.pool).await?;
    Ok((id, live.ok_or_else(missing)?))
}
