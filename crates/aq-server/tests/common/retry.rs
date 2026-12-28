//! Condition-based retry of a fixture step the server refuses as retryable.
//!
//! Under load a step can be refused with a retryable 503 (`Busy`, a lock or
//! statement timeout, an exhausted pool, or an inventory observation that went
//! stale before it committed). The refusal is the server's documented answer,
//! not a failure of the behaviour under test, so a fixture step repeats until
//! the server accepts it or refuses it for a reason a retry cannot change. No
//! test asserts on how long a step took or on a timeout.
#![allow(dead_code)]
use std::future::Future;

/// Repeats the step while `retryable` holds; returns the first other outcome.
/// A fixed attempt count would make success depend on how long another test
/// holds capacity. A server that never recovers leaves the test waiting.
pub async fn while_retryable<T, E, Fut>(
    retryable: impl Fn(&E) -> bool,
    mut step: impl FnMut() -> Fut,
) -> Result<T, E>
where
    Fut: Future<Output = Result<T, E>>,
{
    loop {
        match step().await {
            Err(error) if retryable(&error) => {
                tokio::task::yield_now().await;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            other => return other,
        }
    }
}

/// A server error a client is told to retry (HTTP 503).
pub fn busy(error: &aq_server::error::AppError) -> bool {
    error.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE
}

/// A playbook bridge refusal that did nothing and may be retried.
pub fn overloaded(error: &aq_playbook_domain::Error) -> bool {
    *error == aq_playbook_domain::Error::Overloaded
}

/// A released owner `task.retry` older than every attempt of `task`, as the
/// one that started them. The caller bypasses the guards and commits.
pub async fn owner_retry_before(
    tx: &mut sqlx::PgConnection,
    project: uuid::Uuid,
    task: uuid::Uuid,
    owner: uuid::Uuid,
) {
    let operation = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO dashboard_operations(operation_id,principal_id,owner_id,kind,scope,request_digest,disposition,response,created_at,updated_at)
        VALUES($1,$2,$2,'task.retry','{}','sha256:'||repeat('a',64),'confirmed',
            jsonb_build_object('operation_id',$1::text,'request_digest','sha256:'||repeat('a',64),'disposition','confirmed','scope','{}'::jsonb),
            to_timestamp(1),to_timestamp(1))")
        .bind(operation).bind(owner).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO owner_task_retry_intents(operation_id,project_id,project_revision,task_id,predecessor,request,next_check_at,released_at)
        VALUES($1,$2,1,$3,$4,'{}',to_timestamp(1),to_timestamp(1))")
        .bind(operation).bind(project).bind(task).bind(uuid::Uuid::new_v4())
        .execute(tx).await.unwrap();
}
