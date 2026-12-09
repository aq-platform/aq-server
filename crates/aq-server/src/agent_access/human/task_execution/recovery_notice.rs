//! Hand expired evidence waits to the supervisor while the original claim is live.
use crate::{AppState, agent_access::supervisor_conversation, error::AppError};
use sqlx::Row;
use uuid::Uuid;

pub(crate) async fn deliver(state: &AppState) -> Result<(), AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    // Operations from before this sweep was deployed are eligible under the
    // same predicates. Never send instructions for an already replaced holder.
    let row = sqlx::query(include_str!("recovery_notice.sql"))
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::db)?;
    let Some(row) = row else { return Ok(()) };
    let task: Uuid = row.get("task_id");
    let attempt: Uuid = row.get("predecessor");
    let operation: Uuid = row.get("operation_id");
    let project: Uuid = row.get("project_id");
    let body = format!(
        "Recover held task {task} in project {project}. Attempt {attempt} still holds the task. \
         Retry {operation} expired waiting for its original evidence. Inspect the current task, \
         stopped result, retained source and worker or delivery receipts. Request reconciliation \
         from the responsible component, and track a next check until settlement. Check the \
         owner's existing answer or exact result feedback before requesting a decision. \
         An expired timer alone cannot authorize abandoning the attempt or repeating its effects."
    );
    supervisor_conversation::system_message_with_operation(
        &mut tx,
        Some(project),
        &body,
        crate::execution::api::now(state),
        operation,
    )
    .await?;
    tx.commit().await.map_err(crate::error::db)
}
