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
/// The attempt bound only stops a server that never recovers, so the test
/// reports that error instead of hanging.
pub async fn while_retryable<T, E, Fut>(
    retryable: impl Fn(&E) -> bool,
    mut step: impl FnMut() -> Fut,
) -> Result<T, E>
where
    Fut: Future<Output = Result<T, E>>,
{
    let mut attempts = 0u32;
    loop {
        match step().await {
            Err(error) if retryable(&error) && attempts < 400 => {
                attempts += 1;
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
