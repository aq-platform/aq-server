//! The consecutive delivery runs whose `work.read` of one task failed at the
//! same host step with no known outcome (task 89baa3bb), kept on the task's
//! `delivery_tasks` row. Several failures within one run count once, a
//! failure at another step starts the count again, and a settled read clears
//! it.
use aq_playbook_domain::{Result, host_rejection::ReadStep};
use sqlx::PgPool;
use uuid::Uuid;

/// The run at which the same step's failure is refused with its typed cause:
/// the first run's failure may be transient, the second is not.
pub(super) const REFUSE_AFTER_RUNS: i32 = 2;

/// Counts the failure of run `run` at `step` and answers how many
/// consecutive runs have now failed at that step.
pub(super) async fn record(
    pool: &PgPool,
    task: Uuid,
    step: ReadStep,
    run: &str,
    now_ms: i64,
) -> Result<i32> {
    Ok(sqlx::query_scalar(
        "INSERT INTO delivery_tasks(task_id,read_failure_step,read_failure_run,read_failure_runs,read_failed_at_ms)
         VALUES($1,$2,$3,1,$4)
         ON CONFLICT(task_id) DO UPDATE SET
           read_failure_runs=CASE
             WHEN delivery_tasks.read_failure_step IS DISTINCT FROM EXCLUDED.read_failure_step THEN 1
             WHEN delivery_tasks.read_failure_run=EXCLUDED.read_failure_run THEN delivery_tasks.read_failure_runs
             ELSE LEAST(delivery_tasks.read_failure_runs+1,1000000) END,
           read_failure_step=EXCLUDED.read_failure_step,
           read_failure_run=EXCLUDED.read_failure_run,
           read_failed_at_ms=EXCLUDED.read_failed_at_ms
         RETURNING read_failure_runs",
    )
    .bind(task)
    .bind(step.as_str())
    .bind(run)
    .bind(now_ms)
    .fetch_one(pool)
    .await?)
}

/// A read of `task` settled: no failure is consecutive with the next one.
pub(super) async fn clear(pool: &PgPool, task: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE delivery_tasks SET read_failure_step=NULL,read_failure_run=NULL,read_failure_runs=0,read_failed_at_ms=NULL
         WHERE task_id=$1 AND read_failure_step IS NOT NULL",
    )
    .bind(task)
    .execute(pool)
    .await?;
    Ok(())
}
