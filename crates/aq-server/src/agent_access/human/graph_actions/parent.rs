//! `task.parent.set`: Graph's parent assignment after typed project, lifecycle
//! and cycle checks against fresh reads of the new parent and its ancestry.
use super::*;

impl GraphPayload for TaskParentSet {
    common!(
        "task.parent.set",
        "task",
        aq_agent_grants::op::TASK_CREATE_SUBTASK
    );
    fn valid(&self) -> bool {
        TaskParentSet::valid(self)
    }
    fn reason_required() -> bool {
        true
    }
    fn parent_set(&self) -> Option<&TaskParentSet> {
        Some(self)
    }
    fn operations(&self, c: &Current<'_>) -> ApiResult<Vec<Value>> {
        Ok(vec![self.operation(c.subject, c.version)])
    }
}

/// Why `payload` cannot move the task `node` of `workspace`, as a reason
/// code; a parent Graph does not have is not in the project.
pub(super) async fn refusal(
    state: &AppState,
    rt: &Runtime,
    (workspace, node): (Uuid, &Value),
    payload: &TaskParentSet,
) -> Result<Option<&'static str>> {
    let at = (workspace, node);
    let Some(id) = payload.parent_id.filter(|id| node["id"] != json!(id)) else {
        return Ok(payload.refusal(at, None, None));
    };
    let path = format!("/v1/workspaces/{workspace}/nodes/{id}");
    let parent = match rt.human_get(&path, &[], 1_000_000).await {
        Ok(raw) if contract::upstream_valid("Node", &raw) => raw,
        Ok(_) => return Err(unavailable()),
        Err(AppError::NotFound(_)) => return Ok(payload.refusal(at, None, None)),
        Err(error) => return Err(error),
    };
    if let Some(reason) = payload.refusal(at, Some(&parent), None) {
        return Ok(Some(reason));
    }
    let depth = aq_agent_grants::draft_scope::MAX_ANCESTRY;
    let ancestry = super::super::context_at(state, workspace, id, depth, "incoming").await?;
    Ok(payload.refusal(at, Some(&parent), Some(&ancestry)))
}
