//! Owner retry of a failed cancellation, including reports that never published.
use super::*;

pub(super) async fn authorized(
    tx: &mut Transaction<'_, Postgres>,
    result: &results::RecordedResult,
    operation: Option<Uuid>,
) -> Result<bool> {
    let Some(operation) = operation else {
        return Ok(false);
    };
    let attempt = result.report.binding.attempt_id;
    if !matches!(
        result.report.outcome,
        aq_admission::transport::ProcessOutcome::Failed
    ) || !result.report.pending_effect_ids.is_empty()
        || !aq_machine_control::owner_retry::authorized(
            tx,
            operation,
            result.spec.task.task_id,
            attempt,
        )
        .await
        .map_err(db)?
    {
        return Ok(false);
    }
    // Prove the exact cancellation and exclude any merge that may have landed.
    // Replacement still requires retained source and the complete final ledger;
    // absence of publication is never itself proof that effects are quiescent.
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_cancelled_settlements c
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE c.attempt_id=$1 AND h.state#>>'{stop,kind}'='stopped'
           AND h.state#>>'{stop,receipt,digest}'=c.stop_receipt_digest
           AND h.state->>'cancellation_id'=c.cancellation_id::text)
         AND NOT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$2 AND decision='completed')
         AND NOT EXISTS(SELECT 1 FROM profiled_delivery_evidence WHERE attempt_id=$1
           AND state IN ('indeterminate','published'))
         AND NOT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE attempt_id=$1)
         AND NOT EXISTS(SELECT 1 FROM playbook_host_operations
           WHERE subject_id=$3::uuid::text AND request#>>'{result_ready,attempt_id}'=$1::uuid::text
             AND command_name='pull_request.merge' AND status NOT IN ('conflict','refused','not_mergeable'))",
    )
    .bind(attempt)
    .bind(result.report.report_id)
    .bind(result.spec.task.task_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}
