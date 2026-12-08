//! A transaction-scoped advisory lock held while a bounded body runs on other
//! connections. The lock-holding transaction always ends: it commits when the
//! body succeeds and rolls back when the body fails, exceeds its bound, or the
//! lock is taken elsewhere. PostgreSQL also ends it (`idle_in_transaction_session_timeout`)
//! if this process stops driving it, for example when the caller's future is
//! dropped and the connection's queued rollback is never flushed. On
//! 2026-12-07 a guard set that timeout to 0 and sat `idle in transaction` on
//! `pg_try_advisory_xact_lock` for 60 s each time its sweep was cancelled.
use sqlx::PgPool;
use std::{future::Future, time::Duration};

/// How long past the body's bound PostgreSQL lets the idle guard live.
pub const IDLE_MARGIN: Duration = Duration::from_secs(15);

/// Why a guarded body did not complete.
#[derive(Debug, thiserror::Error)]
pub enum GuardError<E> {
    /// The body ran longer than its bound and was stopped.
    #[error("guarded body exceeded its {0:?} bound")]
    Bound(Duration),
    /// The body failed. The guard rolled back.
    #[error("guarded body failed: {0}")]
    Body(E),
    /// Beginning, locking or ending the guard transaction failed.
    #[error("advisory guard: {0}")]
    Database(#[from] sqlx::Error),
}

/// Runs `body` while this process holds `pg_try_advisory_xact_lock(key)`.
/// `Ok(None)` when another session holds the lock (the body does not run).
/// Every path ends the guard transaction before it returns.
pub async fn guarded<T, E>(
    pool: &PgPool,
    key: i64,
    bound: Duration,
    body: impl Future<Output = Result<T, E>>,
) -> Result<Option<T>, GuardError<E>> {
    let mut guard = pool.begin().await?;
    let idle = format!("{}ms", (bound + IDLE_MARGIN).as_millis());
    let locked = async {
        // The guard connection is idle while the body uses other
        // connections; the timeout ends it only if this process stops.
        sqlx::query("SELECT set_config('idle_in_transaction_session_timeout',$1,true)")
            .bind(&idle)
            .execute(&mut *guard)
            .await?;
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock($1)")
            .bind(key)
            .fetch_one(&mut *guard)
            .await
    }
    .await;
    let locked = match locked {
        Ok(locked) => locked,
        Err(error) => {
            end(guard).await;
            return Err(error.into());
        }
    };
    if !locked {
        end(guard).await;
        return Ok(None);
    }
    match tokio::time::timeout(bound, body).await {
        Ok(Ok(value)) => {
            guard.commit().await?;
            Ok(Some(value))
        }
        Ok(Err(error)) => {
            end(guard).await;
            Err(GuardError::Body(error))
        }
        Err(_) => {
            end(guard).await;
            Err(GuardError::Bound(bound))
        }
    }
}

/// Rolls the guard back. A failed rollback is logged: the pool's release
/// check discards a broken connection, and PostgreSQL's idle timeout ends a
/// stalled one, so no session keeps the lock.
async fn end(guard: sqlx::Transaction<'_, sqlx::Postgres>) {
    if let Err(error) = guard.rollback().await {
        tracing::warn!(%error, "advisory guard rollback failed; its connection is discarded");
    }
}
