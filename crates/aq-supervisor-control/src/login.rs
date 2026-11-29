//! Long-running supervisors P5: who may lease a supervisor's provider login
//! (`/v1/supervisor/login`) and write its refreshes back. Only a live session
//! credential of the session's current instance does; a per-turn credential,
//! another instance's or a revoked one does not.
use aq_manual_sessions::Error;
use axum::http::StatusCode;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// The supervisor session a login request is made for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginHolder {
    pub conversation: Uuid,
    pub provider: String,
    pub harness: String,
}

fn rejected() -> Error {
    Error(
        StatusCode::UNAUTHORIZED,
        "supervisor session credential rejected",
    )
}

/// Authenticates `token` inside the transaction that leases or writes back
/// the login, holding the credential, session and control rows for it.
/// A lease needs an enabled supervisor whose session is starting, running or
/// restarting. A write-back (`write_back`) is also accepted while the session
/// stops, so the last refresh of a stopping CLI is kept, as for a manual
/// session.
pub async fn authenticate(
    tx: &mut Transaction<'_, Postgres>,
    token: &str,
    write_back: bool,
    now: u64,
) -> Result<LoginHolder, Error> {
    let now = i64::try_from(now).map_err(|_| rejected())?;
    let row = sqlx::query("SELECT s.conversation_id,s.provider,s.harness FROM supervisor_session_credentials k JOIN supervisor_sessions s USING(conversation_id) JOIN supervisor_controls c USING(conversation_id) WHERE k.token_digest=$1 AND k.revoked_at_ms IS NULL AND k.expires_at_ms>$2 AND k.instance_id=s.instance_id AND ((c.enabled AND s.phase IN ('starting','running','restarting')) OR ($3 AND s.phase='stopping')) FOR SHARE OF k,s,c")
        .bind(crate::session::digest(token))
        .bind(now)
        .bind(write_back)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(rejected)?;
    Ok(LoginHolder {
        conversation: row.get("conversation_id"),
        provider: row.get("provider"),
        harness: row.get("harness"),
    })
}
