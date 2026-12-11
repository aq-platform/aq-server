use super::*;
use aq_admission::{execution_spec::ProfiledExecutionSpec, transport::ProcessOutcome};
use sqlx::{Postgres, Transaction};

/// The sandbox driver can push its prepared HEAD even if the harness changed
/// nothing. Its bounded summary puts the copy-back evidence before free text.
pub(super) fn reports_no_changes(report: &ResultReport) -> bool {
    let mut fields = report.conclusion.as_str().split("; ");
    match fields.next() {
        Some("Changes: none" | "Changes: none (copy-back refused)") => true,
        Some(outcome) if outcome.starts_with("Outcome: ") => {
            fields.next() == Some("Changes: none") && fields.next() == Some("Copied: none")
        }
        _ => false,
    }
}

/// The report and its exact launch have been checked under the attempt lock.
/// Preserve a confirmed push (including a recorded push conflict).
pub(super) async fn bind_locked(
    tx: &mut Transaction<'_, Postgres>,
    report: &ResultReport,
    spec: &ProfiledExecutionSpec,
) -> Result<bool, AppError> {
    if !matches!(report.outcome, ProcessOutcome::Success)
        || report.source_receipt_ids.is_empty()
        || reports_no_changes(report)
    {
        return Ok(false);
    }
    let attempt = report.binding.attempt_id;
    let task_ref = aq_delivery::commands::task_branch(spec.task.task_id);
    let needs_source: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_git_grants
         WHERE attempt_id=$1 AND repository_id=$2 AND base=$3 AND task_ref=$4)
         AND NOT EXISTS(SELECT 1 FROM delivery_pushed_results WHERE report_id=$5)",
    )
    .bind(attempt)
    .bind(spec.source.repository_id)
    .bind(&spec.source.resolved_object.hex)
    .bind(&task_ref)
    .bind(report.report_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !needs_source {
        return Ok(false);
    }
    let Some((receipt, source)) =
        crate::source_retention::first_for_report_locked(tx, report, &spec.source).await?
    else {
        return Ok(false);
    };
    let inserted = sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head,source_receipt_id)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT(report_id) DO NOTHING",
    )
    .bind(report.report_id)
    .bind(attempt)
    .bind(task_ref)
    .bind(source.receipt.source.hex)
    .bind(receipt)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(inserted.rows_affected() == 1)
}

/// Called by the authorized redispatch endpoint when no retained identity exists.
pub(crate) async fn repair(
    state: &AppState,
    (project, report, revision): (Uuid, Uuid, &str),
    repository: Uuid,
) -> Result<(), AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    aq_profiled_state::result_reads::bound_waits(&mut tx)
        .await
        .map_err(db)?;
    let result = load_locked(state, &mut tx, report).await?;
    let view = authority::load_locked(
        state,
        &mut tx,
        &result.report.binding.session,
        Policy::IdentityOnly,
    )
    .await?;
    if result.spec.source.project_id != project
        || result.spec.source.repository_id != repository
        || result.receipt.report_digest.as_str() != revision
        || !result.is_current_report_head
        || !view.holds_task
        || view.revoked
        || view.cancellation_id.is_some()
        || crate::task_workspace_resume::checkpoint_required(&mut tx, view.attempt.attempt_id)
            .await?
    {
        return Err(conflict());
    }
    if bind_locked(&mut tx, &result.report, &result.spec).await? {
        crate::profiled_execution::settlement::record_facts_locked(state, &mut tx, &result).await?;
    }
    tx.commit().await.map_err(db)
}
