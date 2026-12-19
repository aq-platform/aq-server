//! A supervisor can buy time to investigate without pausing the task.
//! Both expiry paths recheck the deadline under the same attempt lock.
use super::*;
use crate::profiled_execution::disposition::EXPIRY_FACTS;
use aq_playbook_domain::delivery_decisions::{owner_gated, stopped_hold_expires};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Extend {
    operation_id: Uuid,
    attempt_id: Uuid,
    reason: String,
    next_action: String,
}

pub(super) async fn extend(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
    Json(input): Json<Extend>,
) -> Result<Json<Value>, AppError> {
    validate(
        input.operation_id,
        &[(&input.reason, 2048), (&input.next_action, 512)],
    )?;
    let task = authorize(&state, key).await?;
    let (limits, _) = aq_role_settings::delivery_limits(&state.store.pool)
        .await
        .map_err(crate::role_settings::error)?;
    let mut tx = mutation(&state, task, input.operation_id).await?;
    let who = actor(user.id);
    let original: Option<Value> =
        sqlx::query_scalar("SELECT to_jsonb(x) FROM task_hold_extensions x WHERE operation_id=$1")
            .bind(input.operation_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(receipt) = original {
        if receipt["project_id"] != json!(task.project)
            || receipt["task_id"] != json!(task.task)
            || receipt["attempt_id"] != json!(input.attempt_id)
            || receipt["actor"] != who
            || receipt["reason"] != input.reason
            || receipt["next_action"] != input.next_action
        {
            return Err(conflict("operation ID already used for another extension"));
        }
        return Ok(Json(receipt));
    }

    let stopped: Option<i64> = sqlx::query_scalar(
        "SELECT (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id) JOIN profiled_stopped_receipts s USING(attempt_id)
         WHERE a.attempt_id=$1 AND a.task_id=$2 AND a.holds_task
           AND l.execution_spec#>>'{lifecycle,project_id}'=$3
           AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped'
         FOR UPDATE OF a,h")
        .bind(input.attempt_id).bind(task.task).bind(task.project.to_string())
        .fetch_optional(&mut *tx).await.map_err(db)?;
    let stopped =
        stopped.ok_or_else(|| conflict("the stopped attempt no longer holds this task"))?;
    let held: Option<(Uuid, i64, Option<String>)> = sqlx::query_as(
        "SELECT d.result_id,d.decided_at_ms,d.reason FROM delivery_decisions d
         JOIN profiled_result_heads r ON r.report_id=d.result_id
         WHERE r.attempt_id=$1 AND d.task_id=$2 AND d.decision='held'
           AND NOT EXISTS(SELECT FROM task_holds_current h WHERE h.task_id=d.task_id AND h.reason=ANY($3))
           AND NOT EXISTS(SELECT FROM retained_publication_redispatch_requests q WHERE q.report_id=d.result_id)
         FOR UPDATE OF d",
    )
    .bind(input.attempt_id)
    .bind(task.task)
    .bind(&aq_machine_control::holds::OWNER_GATED_TASK_HOLDS[..])
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let (result, since) = if let Some((result, since, reason)) = held {
        if owner_gated(reason.as_deref()) || reason.as_deref() == Some("not_mergeable") {
            return Err(conflict("this delivery hold does not expire automatically"));
        }
        if crate::playbooks::host_adapters::delivery_repairs::supported(&state)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM delivery_repairs WHERE original_result=$1)",
            )
            .bind(result)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?
        {
            return Err(conflict(
                "this result is already waiting on a delivery repair",
            ));
        }
        (Some(result), since)
    } else {
        let facts: Value = sqlx::query_scalar(&format!(
            "SELECT {EXPIRY_FACTS} FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1"))
            .bind(input.attempt_id).fetch_one(&mut *tx).await.map_err(db)?;
        if !stopped_hold_expires(facts) {
            return Err(conflict("no eligible stopped hold to extend"));
        }
        (None, stopped)
    };
    let now = (state.clock)().timestamp_millis();
    let interval = limits.hold_followup_interval_ms as i64;
    let until = now
        .max(since.saturating_add(interval))
        .saturating_add(interval);
    let receipt = sqlx::query_scalar::<_,Value>(
        "INSERT INTO task_hold_extensions AS x
        (attempt_id,operation_id,project_id,task_id,result_id,actor,reason,next_action,recorded_at_ms,expires_at_ms)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
        ON CONFLICT (attempt_id) DO NOTHING RETURNING to_jsonb(x)")
        .bind(input.attempt_id).bind(input.operation_id).bind(task.project).bind(task.task)
        .bind(result).bind(who).bind(input.reason).bind(input.next_action).bind(now).bind(until)
        .fetch_optional(&mut *tx).await.map_err(db)?
        .ok_or_else(|| conflict("this attempt already has an extension; check task.work"))?;
    tx.commit().await.map_err(db)?;
    Ok(Json(receipt))
}
