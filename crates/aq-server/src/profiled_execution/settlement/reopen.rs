use super::{automatic, owner::*};
use crate::{AppState, profiled_execution::results};
use aq_machine_control::fresh::{self, FreshStart, ReleasedAttempt};
use aq_project_policy::ProjectRecord;
use serde_json::json;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// End the completed attempt's lineage in the same transaction that journals
/// the versioned Graph reopen. Graph still owns the task state and receipt.
pub(crate) async fn recover_unretained_completion(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    project: &ProjectRecord,
    (task, report, content_revision): (Uuid, Uuid, Option<u64>),
    (operation, actor, reason): (Uuid, Uuid, &str),
) -> Result<Option<&'static str>> {
    const NO_COMPLETION: &str = "unretained_completion_not_found";
    sqlx::query("SELECT set_config('lock_timeout','500ms',true),set_config('statement_timeout','2000ms',true)")
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let r = match results::load_locked(state, tx, report).await {
        Ok(r) => r,
        Err(crate::error::AppError::NotFound(_)) => return Ok(Some(NO_COMPLETION)),
        Err(error) => return Err(error),
    };
    if !r.is_current_report_head
        || r.spec.task.task_id != task
        || r.spec.task.workspace_id != project.binding.graph_workspace_id
        || r.spec.lifecycle.project_id != project.binding.project_id
    {
        return Ok(Some(NO_COMPLETION));
    }
    let Some(row) = aq_profiled_state::graph_completion::lock_row(tx, report)
        .await
        .map_err(db)?
    else {
        return Ok(Some(NO_COMPLETION));
    };
    let receipt: Option<serde_json::Value> = row.get("receipt");
    if row.get::<String, _>("disposition") != "confirmed"
        || !receipt.is_some_and(|v| {
            v["task_id"] == json!(task)
                && v["workspace_id"] == json!(r.spec.task.workspace_id)
                && v["content_revision"].as_u64().is_some()
                && v["content_revision"].as_u64() == content_revision
        })
    {
        return Ok(Some(NO_COMPLETION));
    }
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_attempts WHERE task_id=$1 AND holds_task)",
    )
    .bind(task)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if held {
        return Ok(Some("task_held_by_attempt"));
    }
    if automatic::deliverable::merged_locked(tx, &r)
        .await?
        .is_some()
        || automatic::reviewed_revision::receipt(tx, report)
            .await?
            .is_some()
        || automatic::deliverable::source_locked(tx, &r)
            .await?
            .is_some()
    {
        return Ok(Some("result_source_already_retained"));
    }
    let import_pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM source_transfers
         WHERE attempt_id=$1 AND import_operation_id=ANY($2)
           AND state='import_pending' AND dispatch_intent)",
    )
    .bind(r.report.binding.attempt_id)
    .bind(&r.report.source_receipt_ids)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if import_pending {
        return Ok(Some("source_import_pending"));
    }
    let facts = automatic::refresh_stopped_facts_locked(state, tx, &r).await?;
    if facts.source_retained {
        return Ok(Some("result_source_already_retained"));
    }
    if !facts.effects_quiescent {
        return Ok(Some("effects_unknown"));
    }
    let clock = (state.clock)();
    fresh::record(
        tx,
        ReleasedAttempt {
            task,
            released: r.report.binding.attempt_id,
        },
        &FreshStart {
            operation_id: operation,
            hold_code: fresh::UNRETAINED_COMPLETION.into(),
            reason: reason.into(),
            actor: actor.to_string(),
            recorded_at_ms: clock.timestamp_millis(),
            project_revision: project.revision,
        },
        clock,
    )
    .await?;
    Ok(None)
}
