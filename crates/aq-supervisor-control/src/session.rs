//! Session leases have no central generation or bounded-turn dependency.
use crate::authority::{SCOPES, SupervisorPrincipal};
use aq_manual_sessions::Error;
use axum::http::StatusCode;
use sha2::Digest as _;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

fn rejected() -> Error {
    Error(
        StatusCode::UNAUTHORIZED,
        "supervisor session credential rejected",
    )
}
pub(crate) fn digest(token: &str) -> String {
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

pub async fn issue_credential(
    pool: &PgPool,
    conversation: Uuid,
    instance: Uuid,
    ttl: u64,
    now: u64,
) -> Result<String, Error> {
    let at = i64::try_from(now).map_err(|_| rejected())?;
    let expires = now
        .checked_add(ttl)
        .filter(|_| ttl > 0)
        .and_then(|n| i64::try_from(n).ok())
        .ok_or_else(rejected)?;
    let mut tx = pool.begin().await?;
    let current: Option<Uuid> = sqlx::query_scalar("SELECT s.instance_id FROM supervisor_sessions s JOIN supervisor_controls c USING(conversation_id) WHERE s.conversation_id=$1 AND c.enabled AND s.phase IN ('starting','running','restarting') FOR SHARE OF c,s")
        .bind(conversation).fetch_optional(&mut *tx).await?;
    if current != Some(instance) {
        return Err(rejected());
    }
    let token = {
        use rand::RngCore;
        let mut bytes = [0; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        format!("aqsv1_{}", hex::encode(bytes))
    };
    // Previous leases remain valid until expiry so replacing the staged file has
    // no authorization gap. Stop revokes every outstanding lease of the instance.
    sqlx::query("INSERT INTO supervisor_session_credentials(token_digest,conversation_id,instance_id,issued_at_ms,expires_at_ms) VALUES($1,$2,$3,$4,$5)")
        .bind(digest(&token)).bind(conversation).bind(instance).bind(at).bind(expires).execute(&mut *tx).await?;
    sqlx::query(
        "DELETE FROM supervisor_session_credentials WHERE conversation_id=$1 AND expires_at_ms<=$2",
    )
    .bind(conversation)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(token)
}

pub async fn revoke(pool: &PgPool, conversation: Uuid, now: u64) -> Result<(), Error> {
    sqlx::query("UPDATE supervisor_session_credentials SET revoked_at_ms=$2 WHERE conversation_id=$1 AND revoked_at_ms IS NULL")
        .bind(conversation).bind(i64::try_from(now).map_err(|_| rejected())?).execute(pool).await?;
    Ok(())
}

/// Write-locks the session row of the live lease `token` before the caller
/// authenticates a request that updates that row in the same transaction.
///
/// Authentication holds the session row `FOR SHARE` until the request commits.
/// Two requests that each hold that share lock and then update the row wait on
/// each other until one of them times out, so a writer takes the stronger lock
/// first: concurrent writers of one session then queue instead of deadlocking.
/// An unknown, expired or revoked token locks nothing; authentication refuses it.
pub async fn lock_for_update(
    tx: &mut Transaction<'_, Postgres>,
    token: &str,
    now: u64,
) -> std::result::Result<(), sqlx::Error> {
    let Ok(now) = i64::try_from(now) else {
        return Ok(());
    };
    sqlx::query("SELECT 1 FROM supervisor_session_credentials k JOIN supervisor_sessions s USING(conversation_id) WHERE k.token_digest=$1 AND k.revoked_at_ms IS NULL AND k.expires_at_ms>$2 AND k.instance_id=s.instance_id FOR NO KEY UPDATE OF s")
        .bind(digest(token)).bind(now).fetch_optional(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn authenticate(
    tx: &mut Transaction<'_, Postgres>,
    token: &str,
    scope: &str,
    now: u64,
) -> Result<Option<SupervisorPrincipal>, Error> {
    authenticate_digest(tx, &digest(token), scope, now).await
}

pub(crate) async fn authenticate_digest(
    tx: &mut Transaction<'_, Postgres>,
    token_digest: &str,
    scope: &str,
    now: u64,
) -> Result<Option<SupervisorPrincipal>, Error> {
    let row = sqlx::query("SELECT c.actor_id,c.session_id,i.project_id FROM supervisor_session_credentials k JOIN supervisor_sessions s USING(conversation_id) JOIN supervisor_controls c USING(conversation_id) JOIN supervisor_conversation_ids i USING(conversation_id) WHERE k.token_digest=$1 AND k.revoked_at_ms IS NULL AND k.expires_at_ms>$2 AND k.instance_id=s.instance_id AND c.enabled AND s.phase IN ('starting','running','restarting') FOR SHARE OF k,s,c")
        .bind(token_digest).bind(i64::try_from(now).map_err(|_| rejected())?).fetch_optional(&mut **tx).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if !SCOPES.contains(&scope) {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "supervisor credential lacks scope",
        ));
    }
    let actor = row.get("actor_id");
    crate::read::owner(tx, actor).await?;
    Ok(Some(SupervisorPrincipal {
        actor_id: actor,
        generation: 0,
        session_id: row.get("session_id"),
        scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
        project_id: row.get("project_id"),
    }))
}
