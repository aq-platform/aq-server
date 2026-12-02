//! F1b: the generation-bound supervisor credential and the supervisor reply
//! writer. The author is derived from the credential only; the reply carries
//! the exact dispatch association of the turn it answers.
use super::*;
use axum::http::{HeaderMap, header::AUTHORIZATION};

pub use aq_supervisor_control::authority::{SCOPES, SupervisorPrincipal};
pub(super) fn rejected() -> AppError {
    AppError::Unauthenticated("supervisor credential rejected".into())
}
/// The supervisor bearer of a machine request.
pub(super) fn bearer(headers: &HeaderMap) -> Result<&str> {
    let value = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
    value
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(rejected)
}
fn authority_error(error: aq_manual_sessions::Error) -> AppError {
    let aq_manual_sessions::Error(status, message) = error;
    match status {
        axum::http::StatusCode::UNAUTHORIZED => AppError::Unauthenticated(message.into()),
        axum::http::StatusCode::FORBIDDEN => AppError::Forbidden(message.into()),
        axum::http::StatusCode::BAD_REQUEST => AppError::BadRequest(message.into()),
        axum::http::StatusCode::CONFLICT => AppError::Conflict(message.into()),
        _ => unavailable(),
    }
}
pub async fn issue_session_credential(
    pool: &PgPool,
    conversation: Uuid,
    instance: Uuid,
    ttl_ms: u64,
    at_ms: u64,
) -> Result<String> {
    aq_supervisor_control::session::issue_credential(pool, conversation, instance, ttl_ms, at_ms)
        .await
        .map_err(authority_error)
}
pub async fn authenticate(
    pool: &PgPool,
    bearer: &str,
    scope: &str,
    at_ms: u64,
) -> Result<SupervisorPrincipal> {
    aq_supervisor_control::authority::authenticate(pool, bearer, scope, at_ms)
        .await
        .map_err(authority_error)
}
pub async fn authenticate_in_transaction(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    bearer: &str,
    scope: &str,
    at_ms: u64,
) -> Result<SupervisorPrincipal> {
    aq_supervisor_control::authority::authenticate_in_transaction(pool, tx, bearer, scope, at_ms)
        .await
        .map_err(authority_error)
}

pub(super) fn author(p: &SupervisorPrincipal) -> Value {
    json!({"kind":"central_supervisor","actor_id":p.actor_id,"generation":p.generation,"session_id":p.session_id})
}
pub(super) fn reply_recipient(conversation: Uuid) -> Value {
    json!({"kind":"global_supervisor_reply","conversation_id":conversation})
}
