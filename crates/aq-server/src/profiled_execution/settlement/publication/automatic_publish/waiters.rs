//! Accepted results whose publish found the destination held by another
//! publication. Nothing was sent for them. A waiter is durable: the server
//! resumes it through [`deliver_then_settle`] (the ordinary acceptance fence,
//! destination ownership and compare-and-set publication) once no operation
//! holds its destination, including after a restart. No worker POST or owner
//! retry is needed.
use super::*;

/// Waiters one reconciliation resumes at most.
const WAKE_LIMIT: i64 = 8;
/// Recheck after a wake that did not settle the publication: doubles per wake,
/// up to an hour. A released destination makes the waiter due at once.
const RECHECK_MS: i64 = 30_000;
const RECHECK_MAX_MS: i64 = 3_600_000;

/// What a reconciliation resumed: each report and its detached publication.
pub type Resumed = Vec<(
    Uuid,
    tokio::task::JoinHandle<Result<Option<AutoSettlement>>>,
)>;

/// Remembers `report_id` as a waiter on its destination, naming the
/// operation that holds it now (if it is still held).
pub(super) async fn wait(
    state: &AppState,
    delivery: &DeliveryService,
    (report_id, attempt): (Uuid, Uuid),
    (repository, target): (Uuid, &str),
) -> Result<Option<Uuid>> {
    let owner = delivery
        .destination_owner(repository, target)
        .await
        .map_err(|_| unavailable())?;
    let time = now(state)?;
    // Free again already: due at once, so the next reconciliation resumes it.
    sqlx::query(
        "INSERT INTO profiled_publication_waiters(report_id,attempt_id,repository_id,target,
            blocking_operation_id,waiting_since_ms,observed_at_ms,next_check_ms)
         VALUES($1,$2,$3,$4,$5,$6,$6,$6)
         ON CONFLICT(report_id) DO UPDATE SET repository_id=EXCLUDED.repository_id,
            target=EXCLUDED.target,blocking_operation_id=EXCLUDED.blocking_operation_id,
            observed_at_ms=EXCLUDED.observed_at_ms,next_check_ms=EXCLUDED.next_check_ms",
    )
    .bind(report_id)
    .bind(attempt)
    .bind(repository)
    .bind(DeliveryService::destination_key(target))
    .bind(owner)
    .bind(time)
    .execute(&state.store.pool)
    .await
    .map_err(db)?;
    Ok(owner)
}

/// The report no longer waits: its publication settled, or acceptance or the
/// delivery hold no longer applies.
pub(super) async fn forget(state: &AppState, report_id: Uuid) -> Result<()> {
    sqlx::query("DELETE FROM profiled_publication_waiters WHERE report_id=$1")
        .bind(report_id)
        .execute(&state.store.pool)
        .await
        .map_err(db)?;
    Ok(())
}

/// Bounded reconciliation: claims up to [`WAKE_LIMIT`] due waiters whose
/// destination no operation holds, and resumes each detached from the caller,
/// so a dropped caller never cancels a publication between dispatch and
/// receipt. A claim pushes the waiter's next check back, so a resumption that
/// holds again is retried later, never in a tight loop.
pub async fn resume_waiters(state: &AppState, delivery: &DeliveryService) -> Result<Resumed> {
    let time = now(state)?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "WITH due AS (
            SELECT w.report_id FROM profiled_publication_waiters w
            WHERE w.next_check_ms<=$1 AND NOT EXISTS(SELECT 1 FROM delivery_destinations d
                WHERE d.repository_id=w.repository_id AND lower(d.target)=w.target)
            ORDER BY w.next_check_ms,w.waiting_since_ms,w.report_id LIMIT $2
            FOR UPDATE SKIP LOCKED)
         UPDATE profiled_publication_waiters w
            SET next_check_ms=$1+LEAST($4,$3*power(2,LEAST(w.wakes,7))::bigint),wakes=w.wakes+1
         FROM due WHERE w.report_id=due.report_id RETURNING w.report_id",
    )
    .bind(time)
    .bind(WAKE_LIMIT)
    .bind(RECHECK_MS)
    .bind(RECHECK_MAX_MS)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)?;
    Ok(due
        .into_iter()
        .map(|report_id| {
            tracing::info!(%report_id, "publication destination released; resuming the waiting result");
            let (state, delivery) = (state.clone(), delivery.clone());
            let resumed = tokio::spawn(async move {
                Box::pin(deliver_then_settle(&state, &delivery, report_id)).await
            });
            (report_id, resumed)
        })
        .collect())
}
