//! Owner and supervisor controls for first publication and queue admission.
use crate::{
    AppState,
    authz::RequireOwner,
    error::{AppError, db},
};
use aq_delivery::admission_holds::{Mode, Revision, Task};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds",
            get(show).post(record),
        )
        .route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds/release",
            post(release),
        )
        .route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds/settle",
            post(settle),
        )
}

/// Refusal codes for a hold whose result is retained but no longer current.
pub(crate) const RESULT_RELEASED: &str = "delivery_result_released";
pub(crate) const RESULT_SUPERSEDED: &str = "delivery_result_superseded";
pub(crate) const RESULT_CURRENT: &str = "delivery_result_current";
pub(crate) const RESULT_NOT_RETAINED: &str = "delivery_result_not_retained";
pub(crate) const RESULT_DELIVERED: &str = "delivery_result_delivered";
pub(crate) const RESULT_SETTLED: &str = "delivery_result_already_settled";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hold {
    operation_id: Uuid,
    mode: Mode,
    reason: String,
    release_condition: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    operation_id: Uuid,
    hold_id: Uuid,
    result_id: Uuid,
    pull_request: Option<i64>,
    published_head: Option<String>,
    evidence: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settle {
    operation_id: Uuid,
    hold_id: Uuid,
    result_id: Uuid,
    evidence: String,
}

fn conflict(message: &str) -> AppError {
    AppError::Conflict(message.into())
}

async fn authorize(state: &AppState, (project, task): (Uuid, Uuid)) -> Result<Task, AppError> {
    if aq_supervisor_control::read::acting_supervisor()
        .and_then(|actor| actor.project_id)
        .is_some_and(|scope| scope != project)
    {
        return Err(AppError::Forbidden(
            "delivery hold belongs to a different project".into(),
        ));
    }
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    let graph = state.agent_access.as_ref().ok_or(AppError::Busy)?;
    let node =
        crate::agent_access::settlement_node(graph, binding.graph_workspace_id, task).await?;
    if !node.is_some_and(|node| node["kind"] == "task" && node["deleted"] != true) {
        return Err(AppError::NotFound("task in this project".into()));
    }
    Ok(Task { project, task })
}

pub(crate) async fn inspect(
    state: &AppState,
    project: Uuid,
    task: Uuid,
) -> Result<Vec<Value>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let holds: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_admission_holds WHERE project_id=$1 AND task_id=$2)",
    )
    .bind(project)
    .bind(task)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if !holds {
        return Ok(vec![]);
    }
    let task = Task { project, task };
    task.lock(&mut tx).await.map_err(db)?;
    let revision = task.revision(&mut tx).await.map_err(db)?;
    let mut holds = task.inspect(&mut tx, &revision).await.map_err(db)?;
    let Some(retained) = task.retained(&mut tx).await.map_err(db)? else {
        return Ok(holds);
    };
    for hold in &mut holds {
        let settlement: Option<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(s) FROM delivery_admission_settlements s WHERE hold_id=$1 AND result_id=$2",
        )
        .bind(
            hold["hold_id"]
                .as_str()
                .and_then(|id| id.parse::<Uuid>().ok())
                .ok_or(AppError::Internal)?,
        )
        .bind(retained.result_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        hold["retained_result"] = retained_view(&retained, settlement);
    }
    Ok(holds)
}

/// What `task.delivery.show` reports about a result that a hold may name but
/// that is no longer the current revision (Task aaa2b304).
fn retained_view(
    retained: &aq_delivery::admission_holds::Retained,
    settlement: Option<Value>,
) -> Value {
    let state = if settlement.is_some() {
        "settled_not_deliverable"
    } else if retained.superseded {
        "superseded"
    } else {
        "released"
    };
    json!({
        "result_id": retained.result_id,
        "attempt_id": retained.attempt_id,
        "successor_attempt_id": retained.successor_attempt_id,
        "state": state,
        "settlement": settlement,
    })
}

/// The specific refusal for a release or settlement that names the task's
/// retained result instead of its current revision.
fn retained_refusal(retained: &aq_delivery::admission_holds::Retained) -> AppError {
    let (result, attempt) = (retained.result_id, retained.attempt_id);
    if retained.superseded {
        return AppError::DeliveryHoldRefused(
            RESULT_SUPERSEDED,
            format!(
                "result {result} of attempt {attempt} is retained, but a newer attempt of the task has started; it can no longer be approved for delivery. Settle it with task.delivery.settle, or approve the newer attempt's result"
            ),
        );
    }
    AppError::DeliveryHoldRefused(
        RESULT_RELEASED,
        format!(
            "result {result} is retained, but its attempt {attempt} no longer holds the task (task.retry released it), so delivery cannot approve it. Settle it as not deliverable with task.delivery.settle"
        ),
    )
}

async fn show(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, AppError> {
    authorize(&state, key).await?;
    Ok(Json(json!({"holds": inspect(&state, key.0, key.1).await?})))
}

fn actor(owner: Uuid) -> Value {
    match aq_supervisor_control::read::acting_supervisor() {
        Some(supervisor) => json!({"kind":"supervisor","id":supervisor.actor_id,"owner_id":owner}),
        None => json!({"kind":"owner","id":owner}),
    }
}

fn validate(operation: Uuid, text: &[(&str, usize)]) -> Result<(), AppError> {
    if operation.is_nil()
        || text
            .iter()
            .any(|(value, limit)| value.trim().is_empty() || value.len() > *limit)
    {
        return Err(AppError::BadRequest(
            "an operation ID and bounded non-empty evidence are required".into(),
        ));
    }
    Ok(())
}

async fn mutation(
    state: &AppState,
    task: Task,
    operation: Uuid,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.delivery.hold-operation/{operation}"))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    task.lock(&mut tx).await.map_err(db)?;
    let now = (state.clock)().timestamp_millis().max(1) as u64;
    aq_supervisor_control::owner::fence(&mut tx, now)
        .await
        .map_err(|_| AppError::Forbidden("supervisor owner lease changed".into()))?;
    Ok(tx)
}

async fn record(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
    Json(input): Json<Hold>,
) -> Result<Json<Value>, AppError> {
    validate(
        input.operation_id,
        &[(&input.reason, 2048), (&input.release_condition, 512)],
    )?;
    let task = authorize(&state, key).await?;
    let mut tx = mutation(&state, task, input.operation_id).await?;
    let now = (state.clock)().timestamp_millis().max(1);
    let owner = actor(user.id);
    let existing: Option<Value> =
        sqlx::query_scalar("SELECT to_jsonb(h) FROM delivery_admission_holds h WHERE hold_id=$1")
            .bind(input.operation_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(saved) = existing {
        if saved["project_id"] == json!(task.project)
            && saved["task_id"] == json!(task.task)
            && saved["mode"] == input.mode.as_str()
            && saved["reason"] == input.reason
            && saved["release_condition"] == input.release_condition
            && saved["owner"] == owner
        {
            return Ok(Json(saved));
        }
        return Err(conflict("operation ID reused with changed hold"));
    }
    let revision = task.revision(&mut tx).await.map_err(db)?;
    if let Some(result) = revision.result_id {
        let started: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM playbook_host_operations o
                 WHERE o.subject_id=$1::uuid::text AND o.request->>'project'=$2
                   AND o.request#>>'{result_ready,result_id}'=$3
                   AND (($5 AND o.command_name IN ('branch.publish','branch.renumber_migrations','pull_request.open')
                             AND (o.request?'delivery_admission_started' OR o.status IN ('published','opened')))
                     OR (o.command_name='pull_request.merge'
                             AND (o.request?'delivery_admission_started' OR o.request?'queue_enqueue' OR o.status='merged'))))
             OR EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$4)
             OR EXISTS(SELECT 1 FROM profiled_delivery_landings WHERE report_id=$4)
             OR EXISTS(SELECT 1 FROM profiled_result_reports r JOIN profiled_delivery_evidence e USING(attempt_id)
                          WHERE r.report_id=$4 AND e.state IN ('published','indeterminate'))
             OR ($5 AND EXISTS(SELECT 1 FROM retained_publication_dispatches WHERE report_id=$4))",
        ).bind(task.task).bind(task.project.to_string()).bind(result.to_string()).bind(result)
         .bind(input.mode == Mode::Publish).fetch_one(&mut *tx).await.map_err(db)?;
        if started {
            return Err(conflict(
                "delivery dispatch already started for this result",
            ));
        }
    }
    let saved: Value = sqlx::query_scalar(
        "INSERT INTO delivery_admission_holds AS h
         (hold_id,project_id,task_id,mode,reason,release_condition,owner,activation,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING to_jsonb(h)",
    )
    .bind(input.operation_id)
    .bind(task.project)
    .bind(task.task)
    .bind(input.mode.as_str())
    .bind(input.reason)
    .bind(input.release_condition)
    .bind(owner)
    .bind(sqlx::types::Json(revision))
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(saved))
}

async fn release(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
    Json(input): Json<Release>,
) -> Result<Json<Value>, AppError> {
    validate(input.operation_id, &[(&input.evidence, 2048)])?;
    let task = authorize(&state, key).await?;
    let mut tx = mutation(&state, task, input.operation_id).await?;
    let now = (state.clock)().timestamp_millis().max(1);
    let mode: String = sqlx::query_scalar(
        "SELECT mode FROM delivery_admission_holds WHERE hold_id=$1 AND project_id=$2 AND task_id=$3",
    ).bind(input.hold_id).bind(task.project).bind(task.task)
     .fetch_optional(&mut *tx).await.map_err(db)?
     .ok_or_else(|| AppError::NotFound("delivery hold for this task".into()))?;
    let actor = actor(user.id);
    let omitted = input.pull_request.is_none() && input.published_head.is_none();
    let mut current = Revision {
        result_id: Some(input.result_id),
        pull_request: input.pull_request,
        published_head: input.published_head,
    };
    let existing: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM delivery_admission_releases r WHERE operation_id=$1",
    )
    .bind(input.operation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(saved) = existing {
        // A release that omitted the tuple may have taken it from the receipt.
        if saved["hold_id"] == json!(input.hold_id)
            && saved["result_id"] == json!(input.result_id)
            && (omitted
                || (saved["pull_request"] == json!(current.pull_request)
                    && saved["published_head"] == json!(current.published_head)))
            && saved["evidence"] == input.evidence
            && saved["actor"] == actor
        {
            return Ok(Json(saved));
        }
        return Err(conflict("operation ID reused with changed release"));
    }
    let mut revision = task.revision(&mut tx).await.map_err(db)?;
    // Task 44e974bc: once the held PR merged outside AQ there is no open
    // published revision, and a hold recorded before publication never
    // matches the merged tuple. The exact external merge receipt names the
    // revision a queue release can approve (or supplies it when omitted).
    let unpublished = revision.pull_request.is_none() && revision.published_head.is_none();
    if mode == "queue"
        && revision.result_id == Some(input.result_id)
        && (unpublished || omitted)
        && let Some(merged) = task
            .merged_revision(&mut tx, input.result_id)
            .await
            .map_err(db)?
    {
        let receipt = (
            Some(merged.receipt.pull_request),
            Some(merged.identity.head),
        );
        if unpublished {
            (revision.pull_request, revision.published_head) = receipt.clone();
        }
        if omitted && (revision.pull_request, revision.published_head.clone()) == receipt {
            (current.pull_request, current.published_head) = receipt;
        }
    }
    if revision.result_id != Some(input.result_id)
        && let Some(retained) = task.retained(&mut tx).await.map_err(db)?
        && retained.result_id == input.result_id
    {
        return Err(retained_refusal(&retained));
    }
    if revision != current {
        return Err(conflict(
            "delivery revision changed; inspect the hold and approve the current revision",
        ));
    }
    if mode == "queue" && current.pull_request.is_none() {
        let pr_delivery: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM profiled_result_reports r
               JOIN delivery_git_grants g USING(attempt_id) WHERE r.report_id=$1)",
        )
        .bind(input.result_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if pr_delivery {
            return Err(conflict(
                "queue approval requires the current pull request and published head",
            ));
        }
    }
    let saved: Value = sqlx::query_scalar(
        "INSERT INTO delivery_admission_releases AS r
         (operation_id,hold_id,result_id,pull_request,published_head,evidence,actor,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING to_jsonb(r)",
    )
    .bind(input.operation_id)
    .bind(input.hold_id)
    .bind(input.result_id)
    .bind(current.pull_request)
    .bind(current.published_head)
    .bind(input.evidence)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    sqlx::query(
        "UPDATE playbook_host_operations SET observed_at_ms=NULL
         WHERE subject_id=$1::uuid::text AND status='running' AND request->>'project'=$2
           AND request#>>'{result_ready,result_id}'=$3",
    )
    .bind(task.task)
    .bind(task.project.to_string())
    .bind(input.result_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    sqlx::query("UPDATE profiled_publication_waiters SET next_check_ms=$2 WHERE report_id=$1")
        .bind(input.result_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(saved))
}

/// Task aaa2b304: record that a hold's retained result, whose attempt no
/// longer holds the task, will not be delivered. It changes no branch, pull
/// request or retained source: the result's branch stays in custody. Retry
/// with the same operation ID to read the saved settlement.
async fn settle(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
    Json(input): Json<Settle>,
) -> Result<Json<Value>, AppError> {
    validate(input.operation_id, &[(&input.evidence, 2048)])?;
    let task = authorize(&state, key).await?;
    let mut tx = mutation(&state, task, input.operation_id).await?;
    let now = (state.clock)().timestamp_millis().max(1);
    let hold: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_admission_holds WHERE hold_id=$1 AND project_id=$2 AND task_id=$3)",
    )
    .bind(input.hold_id)
    .bind(task.project)
    .bind(task.task)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if !hold {
        return Err(AppError::NotFound("delivery hold for this task".into()));
    }
    let actor = actor(user.id);
    let existing: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(s) FROM delivery_admission_settlements s WHERE operation_id=$1",
    )
    .bind(input.operation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(saved) = existing {
        if saved["hold_id"] == json!(input.hold_id)
            && saved["result_id"] == json!(input.result_id)
            && saved["evidence"] == input.evidence
            && saved["actor"] == actor
        {
            return Ok(Json(saved));
        }
        return Err(conflict("operation ID reused with changed settlement"));
    }
    let revision = task.revision(&mut tx).await.map_err(db)?;
    if revision.result_id == Some(input.result_id) {
        return Err(AppError::DeliveryHoldRefused(
            RESULT_CURRENT,
            format!(
                "result {} is the task's current revision; approve it with task.delivery.release",
                input.result_id
            ),
        ));
    }
    let retained = task
        .retained(&mut tx)
        .await
        .map_err(db)?
        .filter(|r| r.result_id == input.result_id)
        .ok_or_else(|| {
            AppError::DeliveryHoldRefused(
                RESULT_NOT_RETAINED,
                format!(
                    "result {} is not this task's retained result; inspect task.delivery.show",
                    input.result_id
                ),
            )
        })?;
    let delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1)
             OR EXISTS(SELECT 1 FROM profiled_delivery_landings WHERE report_id=$1)",
    )
    .bind(input.result_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if delivered {
        return Err(AppError::DeliveryHoldRefused(
            RESULT_DELIVERED,
            format!("result {} already has merge evidence", input.result_id),
        ));
    }
    let settled: Option<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM delivery_admission_settlements WHERE hold_id=$1 AND result_id=$2",
    )
    .bind(input.hold_id)
    .bind(input.result_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(operation) = settled {
        return Err(AppError::DeliveryHoldRefused(
            RESULT_SETTLED,
            format!(
                "hold {} already settled result {} under operation {operation}",
                input.hold_id, input.result_id
            ),
        ));
    }
    let saved: Value = sqlx::query_scalar(
        "INSERT INTO delivery_admission_settlements AS s
         (operation_id,hold_id,result_id,attempt_id,evidence,actor,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING to_jsonb(s)",
    )
    .bind(input.operation_id)
    .bind(input.hold_id)
    .bind(input.result_id)
    .bind(retained.attempt_id)
    .bind(input.evidence)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(saved))
}
