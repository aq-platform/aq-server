//! Project deletion (`project.delete`), for the owner and the global
//! supervisor. A deleted project leaves the project lists (`project.list`, the
//! dashboard reads, `task.overview`) and its project supervisor is stopped.
//! The binding row stays as a tombstone (its `deleted` column): the revision
//! history, the operation receipts and the task, result and audit history that
//! cite the project's id still resolve. Nothing outside AQ is touched; the
//! GitHub repository and the Graph workspace are never deleted.
//!
//! The project must be disabled and quiet first: no attempt holds one of its
//! tasks (live, or stopped and held), no result waits for a delivery decision
//! and no owner operation on it is still open. A refusal names each blocker.
use super::*;
use aq_delivery::project_execution::deletion::{Blocker, blockers};
use aq_supervisor_control::read::{DelegatedSupervisor, acting_supervisor};
use axum::{
    Extension,
    http::StatusCode,
    response::{IntoResponse, Response},
};

/// The longest reason a deletion records.
const REASON_BYTES: usize = 4096;
/// The refusal of any later binding change of a deleted project.
pub(crate) const DELETED: &str = "project_deleted";
/// The typed refusal code of a deletion with blockers.
const BLOCKED: &str = "project_delete_blocked";
/// The predicate of a project that is not deleted, for a query that names
/// `project_execution_bindings` as `b`. It reads the column through the row's
/// JSON so that stores migrated before the column (test fixture profiles)
/// read every project as not deleted.
pub(crate) const NOT_DELETED: &str = "to_jsonb(b)->>'deleted' IS NULL";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeleteRequest {
    operation_id: Uuid,
    expected_revision: u64,
    reason: String,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/api/projects/{id}/delete", post(delete))
}

async fn delete(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    Path(id): Path<Uuid>,
    Json(request): Json<DeleteRequest>,
) -> Result<Response> {
    // A project supervisor never deletes a project, not even its own. The
    // owner bridge refuses it first; this holds for any other delegation.
    let supervisor = supervisor.map(|Extension(s)| s).or_else(acting_supervisor);
    if supervisor.is_some_and(|s| s.project_id.is_some()) {
        return Err(AppError::Forbidden(
            "a project supervisor cannot delete a project".into(),
        ));
    }
    let reason = request.reason.trim();
    if id.is_nil()
        || request.operation_id.is_nil()
        || request.expected_revision == 0
        || request.expected_revision >= i64::MAX as u64
    {
        return Err(bad("invalid delete identity/revision"));
    }
    if reason.is_empty() || reason.len() > REASON_BYTES {
        return Err(bad("invalid delete reason"));
    }
    let digest = aq_profiles::digest(&json!({"kind":"delete","project_id":id,"request":request}))
        .map_err(|_| bad("invalid project mutation"))?;
    if let Some(receipt) =
        existing_receipt(&state.store.pool, actor.id, request.operation_id, &digest).await?
    {
        return Ok(Json(receipt).into_response());
    }
    let deletion = Deletion {
        actor: actor.id,
        supervisor: supervisor.map(|s| s.actor_id),
        project: id,
        operation: request.operation_id,
        expected: request.expected_revision,
        reason,
        digest: &digest,
    };
    match deletion.commit(&state).await? {
        Ok(receipt) => Ok(Json(receipt).into_response()),
        Err(blockers) => {
            let codes: Vec<&str> = blockers.iter().map(|b| b.code).collect();
            let body = json!({
                "error": BLOCKED,
                "message": format!("project cannot be deleted yet: {}", codes.join(", ")),
                "project_id": id,
                "blockers": blockers,
            });
            Ok((StatusCode::CONFLICT, Json(body)).into_response())
        }
    }
}

struct Deletion<'a> {
    actor: Uuid,
    /// The global supervisor acting as the owner, if it asked.
    supervisor: Option<Uuid>,
    project: Uuid,
    operation: Uuid,
    expected: u64,
    reason: &'a str,
    digest: &'a str,
}
impl Deletion<'_> {
    /// Deletes the project under the binding write lock, with its receipt in
    /// the same transaction, or answers its blockers and changes nothing.
    async fn commit(&self, state: &AppState) -> Result<std::result::Result<Value, Vec<Blocker>>> {
        let id = self.project;
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('aq-project-binding-write-v1',0))",
        )
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(row) = sqlx::query(
            "SELECT payload_digest,response FROM project_execution_operations WHERE actor_id=$1 AND operation_id=$2",
        )
        .bind(self.actor)
        .bind(self.operation)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        {
            if row.get::<String, _>("payload_digest") != self.digest {
                return Err(conflict("operation ID reused with changed content"));
            }
            return Ok(Ok(row.get("response")));
        }
        let row = sqlx::query(
            "SELECT revision,binding,validated_at_ms,binding_observation,deleted IS NOT NULL AS deleted FROM project_execution_bindings WHERE project_id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or_else(|| AppError::NotFound("project not found".into()))?;
        if row.get::<bool, _>("deleted") {
            return Err(conflict(DELETED));
        }
        let mut current = record(row)?;
        if current.revision != self.expected {
            return Err(conflict("project revision changed"));
        }
        let blockers = blockers(&mut tx, id, current.binding.enabled)
            .await
            .map_err(db)?;
        if !blockers.is_empty() {
            return Ok(Err(blockers));
        }
        let operations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_execution_operations")
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        let history: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_execution_binding_history")
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if operations >= 100_000 || history >= 100_000 {
            return Err(conflict("project policy retention quota reached"));
        }
        let now = (state.clock)().timestamp_millis().max(1);
        current.revision = self.expected + 1;
        let deleted = json!({
            "by": self.actor,
            "supervisor_actor_id": self.supervisor,
            "reason": self.reason,
            "at_ms": now,
            "operation_id": self.operation,
            "revision": current.revision,
        });
        sqlx::query(
            "UPDATE project_execution_bindings SET revision=$2,deleted=$3 WHERE project_id=$1",
        )
        .bind(id)
        .bind(current.revision as i64)
        .bind(&deleted)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // The revision history keeps the binding as it was; the deletion
        // itself (who, why, when) is the tombstone and this receipt.
        let value = serde_json::to_value(&current).map_err(|_| AppError::Internal)?;
        sqlx::query("INSERT INTO project_execution_binding_history(project_id,revision,record,actor_id,created_at_ms) VALUES($1,$2,$3,$4,$5)")
            .bind(id)
            .bind(current.revision as i64)
            .bind(&value)
            .bind(self.actor)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        // Stop the project supervisor: the host stops a disabled control's
        // session and its credential no longer authenticates.
        let stopped: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE supervisor_controls SET enabled=FALSE,revision=revision+1,updated_at_ms=$2 WHERE enabled AND conversation_id IN (SELECT conversation_id FROM project_supervisor_conversations WHERE project_id=$1) RETURNING conversation_id",
        )
        .bind(id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let response = json!({
            "operation_id": self.operation,
            "project_id": id,
            "revision": current.revision,
            "disposition": "deleted",
            "deleted": deleted,
            "supervisors_stopped": stopped,
        });
        sqlx::query("INSERT INTO project_execution_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,$3,$4)")
            .bind(self.actor)
            .bind(self.operation)
            .bind(self.digest)
            .bind(&response)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        tracing::info!(project = %id, actor = %self.actor, "project deleted");
        Ok(Ok(response))
    }
}
