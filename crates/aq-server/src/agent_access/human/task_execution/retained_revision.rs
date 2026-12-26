//! The retained retry's Graph revision uses its durable, immutable retry request
//! as the replay source. Response loss repeats the same idempotency key and body.
use super::*;
use crate::source_retention::task_ref::TaskRef;

pub(super) async fn record(
    state: &AppState,
    request: &ActionRequest,
    p: &Retry,
    mut outcome: Outcome,
) -> Result<Outcome> {
    if outcome.disposition != actions::Disposition::Confirmed {
        return Ok(outcome);
    }
    if !applies(state, p.operation_id).await? {
        return Ok(outcome);
    }
    let task: Uuid = request.subject.id.parse().map_err(|_| invalid())?;
    let expected = graph_actions::version(&p.expected_version).ok_or_else(invalid)?;
    let binding = crate::project_bindings::current(state, p.project_id).await?;
    let workspace = binding.binding.graph_workspace_id;
    let graph = super::super::runtime(state)?;
    let service = crate::agent_access::settlement_service_identity(graph, workspace)?;
    let saved: Option<(Vec<u8>, Uuid, i64, Value)> =
        sqlx::query_as("SELECT body,workspace_id,project_revision,service_identity FROM dashboard_graph_intents WHERE operation_id=$1")
            .bind(p.operation_id)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(crate::error::db)?;
    let bytes = if let Some((bytes, pinned_workspace, revision, pinned_service)) = saved {
        if pinned_workspace != workspace
            || revision != binding.revision as i64
            || pinned_service != service
        {
            return Ok(Outcome::unknown());
        }
        bytes
    } else {
        let raw = current(graph, workspace, task, "task").await?;
        let mut metadata = raw["metadata"].as_object().cloned().unwrap_or_default();
        metadata.insert(
            "aq:retained_integration_retry".into(),
            json!(p.operation_id),
        );
        let body = json!({
            "idempotency_key":format!("aq-dashboard-action:{}", p.operation_id),
            "reason": request.reason,
            "operations":[{"op":"update_node","id":task,"expected_version":expected,"patch":{"metadata":metadata}}]
        });
        let bytes = serde_json::to_vec(&body).map_err(|_| AppError::Internal)?;
        sqlx::query("INSERT INTO dashboard_graph_intents(operation_id,project_id,project_revision,project_binding,workspace_id,service_identity,idempotency_key,body)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
        .bind(p.operation_id).bind(p.project_id).bind(binding.revision as i64).bind(json!(binding.binding))
        .bind(workspace).bind(service).bind(format!("aq-dashboard-action:{}", p.operation_id)).bind(bytes)
        .execute(&state.store.pool).await.map_err(crate::error::db)?;
        sqlx::query_scalar("SELECT body FROM dashboard_graph_intents WHERE operation_id=$1")
            .bind(p.operation_id)
            .fetch_one(&state.store.pool)
            .await
            .map_err(crate::error::db)?
    };
    let (status, reply) =
        crate::agent_access::settlement_post(super::super::runtime(state)?, workspace, bytes)
            .await?;
    if status.is_success()
        && super::super::super::settlement_response_valid(&reply)
        && reply["results"][0]["id"] == json!(task)
        && reply["results"][0]["version"].as_u64() == Some(expected + 1)
    {
        outcome.affected_entities.push(existing::entity(
            "task",
            task,
            Some((expected + 1).to_string()),
        ));
        Ok(outcome)
    } else {
        Ok(Outcome::unknown())
    }
}

pub(super) async fn applies(state: &AppState, operation: Uuid) -> Result<bool> {
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    if !holds::has_overrides(&mut conn)
        .await
        .map_err(|_| AppError::Internal)?
    {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_limit_overrides WHERE operation_id=$1
         AND hold_code='retained_integration_attempt_exhausted')",
    )
    .bind(operation)
    .fetch_one(&mut *conn)
    .await
    .map_err(crate::error::db)
}

/// The refusal of a retry whose task ref is absent and whose retained checkpoint can recreate
/// it, but central Git could not be read or updated now: the same retry recreates it.
pub(super) const TASK_REF_UNAVAILABLE: &str = "retained_integration_task_ref_unavailable";
/// The refusal of a retry whose task ref is absent and whose retained checkpoint is gone or
/// does not match: only a fresh retry (`fresh=true`, an unrecoverable handoff) moves the task.
pub(super) const TASK_REF_UNRECOVERABLE: &str = "retained_integration_task_ref_unrecoverable";
/// Blocking refs of a missing task ref: the retained source transfer (or the task, when the
/// attempt has none) and whether its artifact can recreate the ref.
const SOURCE_RECOVERABLE: &str = "retained_source_recoverable";
const SOURCE_UNVERIFIED: &str = "retained_source_unverified";
const SOURCE_UNRECOVERABLE: &str = "retained_source_unrecoverable";

/// The outcome of a retry refused for its missing task ref, naming whether the retained
/// artifact can recreate it and the command that does (`task.retry`; `fresh=true` when the
/// artifact is gone).
fn missing_ref(task: Uuid, recovery: &TaskRef) -> Option<Outcome> {
    let (code, kind, transfer) = match recovery {
        TaskRef::Present | TaskRef::Restored { .. } => return None,
        TaskRef::Pending {
            transfer,
            verified: true,
        } => (TASK_REF_UNAVAILABLE, SOURCE_RECOVERABLE, transfer),
        TaskRef::Pending { transfer, .. } => (TASK_REF_UNAVAILABLE, SOURCE_UNVERIFIED, transfer),
        TaskRef::Unrecoverable { transfer } => {
            (TASK_REF_UNRECOVERABLE, SOURCE_UNRECOVERABLE, transfer)
        }
    };
    let subject = transfer.unwrap_or(task);
    tracing::info!(%task, code, kind, %subject, "retained integration retry refused: its task ref is missing");
    Some(Outcome::refused(code).blocked_by(
        vec![existing::entity(kind, subject, None)],
        Some("task.retry"),
    ))
}

/// The retained integration of `task` in `project`'s current binding and its central task
/// ref: whether it is there, recreated now (`restore`), or recoverable at all. `None` when the
/// task has no current retained integration in this binding.
async fn task_ref(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    restore: bool,
) -> Result<Option<TaskRef>> {
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let plan = crate::profiled_execution::local_integration::active(&mut conn, task).await?;
    let predecessor = owner_retry::predecessor(&mut conn, task)
        .await
        .map_err(|_| AppError::Internal)?;
    let Some(plan) = plan else {
        return Ok(None);
    };
    let generation =
        aq_delivery::binding_refs::current(&mut *conn, plan.repository, plan.generation)
            .await
            .map_err(crate::error::db)?;
    drop(conn);
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    if plan.project != project
        || plan.repository != binding.repository_id
        || generation != binding.repository_binding_generation
    {
        return Ok(None);
    }
    let target = aq_delivery::commands::GitTarget {
        repository_id: plan.repository,
        binding_generation: generation,
    };
    let recovery = crate::source_retention::task_ref::recover;
    Ok(Some(
        recovery(state, (task, predecessor), &target, restore).await?,
    ))
}

/// Whether `task`'s retained integration can never resume: its task ref is absent from
/// central aq-git and no retained checkpoint can recreate it. Writes nothing.
pub(super) async fn unrecoverable(state: &AppState, project: Uuid, task: Uuid) -> Result<bool> {
    Ok(matches!(
        task_ref(state, project, task, false).await?,
        Some(TaskRef::Unrecoverable { .. })
    ))
}

/// Refuse permanent input gaps before recording any budget or release effect. A task ref
/// central aq-git lost is first recreated from the retained checkpoint it was pushed from.
pub(super) async fn refusal(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    raw: &Value,
) -> Result<Option<Outcome>> {
    let refused = |code| Ok(Some(Outcome::refused(code)));
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    if !crate::profiled_execution::local_integration::retries_available(&mut conn).await? {
        return refused("retained_integration_retry_unavailable");
    }
    let plan = crate::profiled_execution::local_integration::active(&mut conn, task).await?;
    let Some(plan) = plan else {
        return refused("retained_integration_input_unavailable");
    };
    let generation =
        aq_delivery::binding_refs::current(&mut *conn, plan.repository, plan.generation)
            .await
            .map_err(crate::error::db)?;
    drop(conn);
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    if plan.project != project
        || plan.repository != binding.repository_id
        || generation != binding.repository_binding_generation
        || plan.task.workspace_id != binding.graph_workspace_id
    {
        return refused("retained_integration_repository_changed");
    }
    let revision = aq_admission::TaskRevision {
        workspace_id: binding.graph_workspace_id,
        task_id: task,
        version: raw["version"].as_u64().ok_or_else(unavailable)?,
        content_revision: raw["content_revision"].as_u64().ok_or_else(unavailable)?,
    };
    let context = super::super::runtime(state)?
        .scheduling_context_latest(&revision, state)
        .await;
    let Ok(context) = context else {
        return refused("retained_integration_context_unavailable");
    };
    let edges = context.context["edges"]
        .as_array()
        .filter(|_| !context.truncated);
    let content = edges.and_then(|edges| {
        aq_profiled_state::task_content::of(&task.to_string(), &context.context["node"], edges)
    });
    if content.as_ref() != Some(&plan.original_content) {
        return refused("retained_integration_task_changed");
    }
    if state.source_retention.is_none() {
        return refused(TASK_REF_UNAVAILABLE);
    }
    match task_ref(state, project, task, true).await? {
        Some(recovery) => Ok(missing_ref(task, &recovery)),
        // The integration changed after the checks above: nothing was written.
        None => refused(TASK_REF_UNAVAILABLE),
    }
}
