//! The retained retry's Graph revision uses its durable, immutable retry request
//! as the replay source. Response loss repeats the same idempotency key and body.
use super::*;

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
    let saved: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT body FROM dashboard_graph_intents WHERE operation_id=$1")
            .bind(p.operation_id)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(crate::error::db)?;
    let bytes = if let Some(bytes) = saved {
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
        let service = crate::agent_access::settlement_service_identity(graph, workspace)?;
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
    } else if status == axum::http::StatusCode::CONFLICT {
        Ok(Outcome::refused("retained_retry_task_revision_changed"))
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
