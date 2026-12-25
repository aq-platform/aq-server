//! The server's side of provider account limits
//! ([`aq_machine_control::provider_limit`]): a typed provider-limit stop recorded
//! on its account, with one supervisor notice per new limit, and selection's mask.
use crate::{AppState, error::AppError};
use aq_machine_control::provider_limit;
use uuid::Uuid;

/// A test fixture frozen at an older schema has none of migration 369's tables.
pub(crate) fn supported(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    if (_state.store.fixture_profile).is_some_and(|v| v < provider_limit::FORMAT) {
        return false;
    }
    true
}

/// The result of `attempt` was a provider limit. Best effort, in its own
/// transaction: the record never blocks the result that reports it.
pub(crate) async fn reported(
    state: &AppState,
    attempt: Uuid,
    limit: aq_admission::transport::ProviderLimit,
) {
    if !supported(state) {
        return;
    }
    if let Err(error) = record(state, attempt, limit).await {
        tracing::warn!(%attempt, ?error, "provider limit not recorded on its account");
    }
}

async fn record(
    state: &AppState,
    attempt: Uuid,
    limit: aq_admission::transport::ProviderLimit,
) -> Result<(), AppError> {
    let db = crate::error::db;
    let now = (state.clock)().timestamp_millis();
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let settings = aq_role_settings::selection_defaults(&mut tx).await;
    let recheck = settings
        .map_err(|_| AppError::Internal)?
        .provider_limit_recheck_ms;
    let Some(until) = provider_limit::until(limit.reset_at_ms, recheck, now) else {
        return Ok(());
    };
    let reset_reported = limit.reset_at_ms.is_some();
    let recorded = provider_limit::record(&mut tx, attempt, (until, reset_reported), now);
    let Some(recorded) = recorded.await.map_err(db)? else {
        return Ok(());
    };
    tracing::warn!(%attempt, provider = %recorded.provider, account = %recorded.account,
        until_ms = recorded.until_ms, reset_reported, "provider account limited; not offered until then");
    if recorded.newly {
        use crate::agent_access::supervisor_conversation::system_message_in;
        let mut told = sqlx::Acquire::begin(&mut *tx).await.map_err(db)?;
        let at = u64::try_from(now).unwrap_or(1);
        match system_message_in(&mut told, recorded.project, &recorded.text(attempt), at).await {
            Ok(_) => told.commit().await.map_err(db)?,
            Err(error) => {
                told.rollback().await.map_err(db)?;
                tracing::warn!(%attempt, ?error, "provider limit notice not sent");
            }
        }
    }
    tx.commit().await.map_err(db)
}

/// Selection's mask of the accounts that are unavailable at `now_ms`.
pub(crate) async fn mask(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    credentials: &mut [aq_selection::AuthorizedCredential],
    now_ms: u64,
) -> Result<(), AppError> {
    if !supported(state) {
        return Ok(());
    }
    let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
    provider_limit::mask(conn, credentials, now)
        .await
        .map_err(crate::error::db)
}
