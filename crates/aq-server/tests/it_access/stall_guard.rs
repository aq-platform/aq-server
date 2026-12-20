//! The follow-through reconciler's advisory guard (`stall::xact_lock`): the
//! transaction holding `pg_try_advisory_xact_lock` ends on every path. On
//! 2026-12-07 a guard sat `idle in transaction` on that lock for 60 s each
//! time its sweep was cancelled.
use aq_server::{
    stall::xact_lock::{GuardError, guarded},
    test_support::TestDb,
};
use sqlx::PgPool;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(5);

/// Sessions of this database left `idle in transaction` on the guard's lock.
async fn idle_guards(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() \
         AND state LIKE 'idle in transaction%' AND query LIKE '%pg_try_advisory_xact_lock%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Whether another session can take `key` now.
async fn free(pool: &PgPool, key: i64) -> bool {
    let mut tx = pool.begin().await.unwrap();
    let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(key)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    free
}

fn key() -> i64 {
    uuid::Uuid::new_v4().as_u64_pair().0 as i64
}

#[tokio::test]
async fn an_error_inside_the_guard_releases_the_lock_and_ends_the_transaction() {
    let db = TestDb::create().await;
    let pool = db.pool().await;
    let key = key();
    let held = guarded(&pool, key, BOUND, async {
        // The lock is held while the body runs on other connections.
        assert!(!free(&pool, key).await, "held during the body");
        Err::<(), _>(anyhow::anyhow!("owner command failed"))
    })
    .await;
    assert!(matches!(held, Err(GuardError::Body(_))), "{held:?}");
    assert!(free(&pool, key).await, "an error releases the lock");
    assert_eq!(
        idle_guards(&pool).await,
        0,
        "no session idle in transaction"
    );
}

#[tokio::test]
async fn a_body_past_its_bound_is_stopped_and_releases_the_lock() {
    let db = TestDb::create().await;
    let pool = db.pool().await;
    let key = key();
    let bound = Duration::from_millis(200);
    let held = guarded(
        &pool,
        key,
        bound,
        std::future::pending::<anyhow::Result<()>>(),
    )
    .await;
    assert!(
        matches!(held, Err(GuardError::Bound(b)) if b == bound),
        "{held:?}"
    );
    assert!(free(&pool, key).await, "a timeout releases the lock");
    assert_eq!(
        idle_guards(&pool).await,
        0,
        "no session idle in transaction"
    );
}

#[tokio::test]
async fn a_held_lock_skips_the_body_and_success_commits() {
    let db = TestDb::create().await;
    let pool = db.pool().await;
    let key = key();
    let mut other = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut *other)
        .await
        .unwrap();
    let skipped = guarded(&pool, key, BOUND, async { anyhow::Ok(1) }).await;
    assert!(matches!(skipped, Ok(None)), "{skipped:?}");
    other.rollback().await.unwrap();
    let ran = guarded(&pool, key, BOUND, async { anyhow::Ok(2) }).await;
    assert!(matches!(ran, Ok(Some(2))), "{ran:?}");
    assert!(
        free(&pool, key).await,
        "success commits and releases the lock"
    );
    assert_eq!(
        idle_guards(&pool).await,
        0,
        "no session idle in transaction"
    );
}
