//! The server's side of node and harness launch health
//! ([`aq_machine_control::launch_health`]): the current Settings, and a failure
//! recorded with its once-per-streak supervisor notice.
use crate::{AppState, error::AppError};
use aq_machine_control::launch_health::{self, Limits};
use uuid::Uuid;

pub(crate) fn limits(d: &aq_profiles::roles::SelectionDefaults) -> Limits {
    Limits {
        streak_limit: d.launch_failure_streak_limit,
        initial_delay_ms: d.launch_retry_backoff.initial_delay_ms,
        max_delay_ms: d.launch_retry_backoff.max_delay_ms,
    }
}

/// A test fixture frozen at an older schema has no launch health table.
pub(crate) fn supported(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    {
        const FORMAT: u32 = 332;
        if _state.store.fixture_profile.is_some_and(|v| v < FORMAT) {
            return false;
        }
    }
    true
}

/// The last error of node and harness `pair` while it is inside its backoff, or while
/// another task's attempt holds its one offer at a time; `None` lets the offer go.
pub(crate) async fn backing_off(
    state: &AppState,
    pair: (Uuid, &str, Uuid),
    task: Uuid,
    defaults: &aq_profiles::roles::SelectionDefaults,
) -> Result<Option<String>, AppError> {
    if !supported(state) {
        return Ok(None);
    }
    let now = (state.clock)().timestamp_millis();
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    launch_health::backing_off(&mut conn, pair, task, now, limits(defaults))
        .await
        .map_err(crate::error::db)
}

/// The launch of `attempt` failed with `error`. Best effort, in its own transaction: a
/// health record never blocks the closure that reports it.
pub(crate) async fn failed(state: &AppState, attempt: Uuid, error: &str) {
    if !supported(state) {
        return;
    }
    if let Err(error) = record(state, attempt, error).await {
        tracing::warn!(%attempt, ?error, "launch failure not counted for its node and harness");
    }
}

async fn record(state: &AppState, attempt: Uuid, error: &str) -> Result<(), AppError> {
    let db = crate::error::db;
    let now = (state.clock)().timestamp_millis();
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let settings = aq_role_settings::selection_defaults(&mut tx).await;
    let settings = settings.map_err(|_| AppError::Internal)?;
    // R5: the same launch error on several attempts becomes one fix task.
    if crate::recovery_repairs::supported(state) {
        crate::recovery_repairs::launch_failed(&mut tx, attempt, error, now)
            .await
            .map_err(db)?;
    }
    let notice = launch_health::failed(&mut tx, attempt, error, now, limits(&settings));
    if let Some(notice) = notice.await.map_err(db)? {
        use crate::agent_access::supervisor_conversation::system_message_in;
        let mut told = sqlx::Acquire::begin(&mut *tx).await.map_err(db)?;
        let at = u64::try_from(now).unwrap_or(1);
        match system_message_in(&mut told, notice.project, &notice.text(), at).await {
            Ok(_) => told.commit().await.map_err(db)?,
            Err(error) => {
                told.rollback().await.map_err(db)?;
                tracing::warn!(%attempt, ?error, "launch failure streak notice not sent");
                // The next failure of the streak tries again.
                launch_health::untold(&mut tx, notice.node, &notice.harness)
                    .await
                    .map_err(db)?;
            }
        }
        tracing::warn!(node_id = %notice.node, harness = %notice.harness, streak = notice.streak,
            "node and harness reached the launch failure streak limit");
    }
    tx.commit().await.map_err(db)
}

/// The launch of `attempt` reached the agent's first turn. Best effort.
pub(crate) async fn succeeded(state: &AppState, attempt: Uuid) {
    if !supported(state) {
        return;
    }
    let mut conn = match state.store.pool.acquire().await {
        Ok(conn) => conn,
        Err(error) => {
            tracing::warn!(%attempt, ?error, "launch success not recorded");
            return;
        }
    };
    if let Err(error) = launch_health::succeeded(&mut conn, attempt).await {
        tracing::warn!(%attempt, ?error, "launch success not recorded");
    }
}
