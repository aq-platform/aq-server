//! Owner-authorized replacement of a stopped failed result whose partial checkpoint AQ Git
//! confirmed on the task ref, when no delivery decision or settlement ever reached it.
use super::*;
use aq_machine_control::failed_checkpoint::{self as proofs, Gap};

pub(crate) use proofs::REASON;

/// The head AQ Git shows now on the attempt's granted task ref (`Some(None)`: no such branch),
/// read before any lock is taken and only for an owner's retry of this case. `None`: not read,
/// or AQ Git did not answer. The locked [`evidence`] checks the recorded proofs again.
pub(super) async fn shown_head(
    state: &AppState,
    report: Uuid,
    owner_operation: Option<Uuid>,
) -> Result<Option<Option<String>>> {
    if owner_operation.is_none() {
        return Ok(None);
    }
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let attempt: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT a.task_id,a.attempt_id FROM profiled_result_reports r
         JOIN execution_attempts a USING(attempt_id) WHERE r.report_id=$1",
    )
    .bind(report)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    let Some((task, attempt)) = attempt else {
        return Ok(None);
    };
    if !matches!(
        proofs::recorded(&mut conn, task, attempt, report)
            .await
            .map_err(db)?,
        Some(Ok(_))
    ) {
        return Ok(None);
    }
    drop(conn);
    let retention = state.source_retention.as_deref();
    let socket = retention.map(|r| r.config.git_socket.as_path());
    Ok(aq_delivery::git_grant::granted_ref_head(&state.store.pool, socket, attempt).await)
}

/// The evidence an owner's retry records for the exact current failed result, or the first
/// proof it is missing. `None` when the result is not this case.
pub(super) async fn evidence(
    tx: &mut Transaction<'_, Postgres>,
    result: &results::RecordedResult,
    owner_operation: Uuid,
    shown: Option<Option<String>>,
) -> Result<Option<std::result::Result<Value, Gap>>> {
    let task = result.spec.task.task_id;
    let attempt = result.report.binding.attempt_id;
    let report = result.report.report_id;
    if !aq_machine_control::owner_retry::authorized(tx, owner_operation, task, attempt)
        .await
        .map_err(db)?
    {
        return Ok(None);
    }
    let Some(recorded) = proofs::recorded(tx, task, attempt, report)
        .await
        .map_err(db)?
    else {
        return Ok(None);
    };
    let head = match recorded {
        Ok(head) if result.is_current_report_head => head,
        Ok(_) => return Ok(Some(Err(Gap::HeadSuperseded))),
        Err(gap) => return Ok(Some(Err(gap))),
    };
    if let Err(gap) = proofs::live(&head, shown.as_ref().map(Option::as_deref)) {
        return Ok(Some(Err(gap)));
    }
    if !result.report.pending_effect_ids.is_empty() {
        return Ok(Some(Err(Gap::EffectsOutstanding)));
    }
    Ok(Some(Ok(json!({
        "decided_by": "owner_failed_checkpoint_retry",
        "owner_operation_id": owner_operation,
        "head": head,
        "report": result.receipt_artifact,
    }))))
}
