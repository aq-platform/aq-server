//! Who may lease and write back a supervisor's provider login
//! (`/v1/supervisor/login`): only a long-running session's own credential,
//! never a per-turn generation credential. The server serves the lease from
//! its versioned login store; this answers which session asks and for which
//! provider.
use aq_manual_sessions::Error;
use axum::http::StatusCode;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// The live session a credential belongs to, locked for the transaction.
pub struct Holder {
    pub conversation: Uuid,
    pub provider: String,
}

fn rejected() -> Error {
    Error(
        StatusCode::UNAUTHORIZED,
        "supervisor session credential rejected",
    )
}

/// The session of `bearer` while its instance is current. A lease needs an
/// enabled control with a running phase and its approving owner. A write-back
/// is also accepted while the session is stopping, so the last refresh of a
/// stopped CLI reaches the store before stop revokes the credential.
pub async fn holder(
    tx: &mut Transaction<'_, Postgres>,
    bearer: &str,
    now: u64,
    write_back: bool,
) -> Result<Holder, Error> {
    if !crate::authority::well_formed(bearer) {
        return Err(rejected());
    }
    let at = i64::try_from(now).map_err(|_| rejected())?;
    let row: Option<(Uuid, Uuid, String)> = sqlx::query_as("SELECT s.conversation_id,c.actor_id,s.provider FROM supervisor_session_credentials k JOIN supervisor_sessions s USING(conversation_id) JOIN supervisor_controls c USING(conversation_id) WHERE k.token_digest=$1 AND k.revoked_at_ms IS NULL AND k.expires_at_ms>$2 AND k.instance_id=s.instance_id AND ((c.enabled AND s.phase IN ('starting','running','restarting')) OR ($3 AND s.phase='stopping')) FOR SHARE OF k,s,c")
        .bind(crate::session::digest(bearer)).bind(at).bind(write_back).fetch_optional(&mut **tx).await?;
    let (conversation, actor, provider) = row.ok_or_else(rejected)?;
    if !write_back {
        crate::read::owner(tx, actor).await?;
    }
    Ok(Holder {
        conversation,
        provider,
    })
}
