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
        .route(
            "/api/projects/{project_id}/tasks/{task_id}/delivery-holds/withdraw",
            post(withdraw),
        )
}

/// Refusal codes for a hold whose result is retained but no longer current.
pub(crate) const RESULT_SUPERSEDED: &str = "delivery_result_superseded";
pub(crate) const RESULT_CURRENT: &str = "delivery_result_current";
pub(crate) const RESULT_NOT_RETAINED: &str = "delivery_result_not_retained";
pub(crate) const RESULT_DELIVERED: &str = "delivery_result_delivered";
pub(crate) const RESULT_SETTLED: &str = "delivery_result_already_settled";
/// Another attempt of the task holds it (an offer made after the retry), so
/// the retained result's attempt cannot take its claim back.
pub(crate) const RESULT_SUCCESSOR_OFFERED: &str = "delivery_result_successor_offered";
/// The hold no longer names the retained result, or was withdrawn.
pub(crate) const RESULT_NOT_HELD: &str = "delivery_result_not_held";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hold {
    operation_id: Uuid,
    /// The merge, deploy or task the hold waits for; AQ withdraws the hold when it has
    /// happened ([`ended`]).
    #[serde(default)]
    until: Option<aq_human_work::Until>,
    mode: Mode,
    reason: String,
    release_condition: String,
    partial_result_id: Option<Uuid>,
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
    let retained = task.retained(&mut tx).await.map_err(db)?;
    for hold in &mut holds {
        let hold_id = hold["hold_id"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
            .ok_or(AppError::Internal)?;
        // The newest claim this hold's release reclaimed for its result.
        let reclaimed: Option<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(r) FROM delivery_admission_reclaims r WHERE hold_id=$1
             ORDER BY recorded_at_ms DESC,claim_revision DESC LIMIT 1",
        )
        .bind(hold_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(reclaimed) = reclaimed {
            hold["custody_reclaimed"] = reclaimed;
        }
        let Some(retained) = &retained else {
            continue;
        };
        let settlement: Option<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(s) FROM delivery_admission_settlements s WHERE hold_id=$1 AND result_id=$2",
        )
        .bind(hold_id)
        .bind(retained.result_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        hold["retained_result"] = retained_view(retained, settlement);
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

/// The refusal for a release that names the task's retained result once a
/// newer attempt of the task has started.
fn superseded_refusal(retained: &aq_delivery::admission_holds::Retained) -> AppError {
    let (result, attempt) = (retained.result_id, retained.attempt_id);
    AppError::DeliveryHoldRefused(
        RESULT_SUPERSEDED,
        format!(
            "result {result} of attempt {attempt} is retained, but a newer attempt of the task has started; it can no longer be approved for delivery. Settle it with task.delivery.settle, or approve the newer attempt's result"
        ),
    )
}

async fn show(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, AppError> {
    authorize(&state, key).await?;
    Ok(Json(json!({
        "holds": inspect(&state, key.0, key.1).await?,
        "integration_recovery": integration_recovery(&state, key.1).await?,
    })))
}

/// The admitted integration attempt has not started yet; it waits on admission.
pub(crate) const INTEGRATION_ADMISSION_WAIT: &str = "integration_admission_wait";
/// The admitted integration attempt has not started yet; the next worker poll offers it.
pub(crate) const INTEGRATION_ADMISSION_PENDING: &str = "integration_admission_pending";

/// The integration attempt that `task.retry` admitted for a result delivery held on a
/// source conflict ([`aq_delivery::git_grant::source_conflict`], or a conflict the retry
/// verified itself, such as a migration number main already took, recorded as its
/// `source_conflict_integration` override) while it has not started: `source_conflict`
/// names that conflict and the override's recorded reason. The task's latest attempt is that released predecessor and none holds the task. With an
/// admission wait recorded by the scheduler (for example `swarm_concurrency_limit_reached`)
/// it names that wait as `reason`. The scheduler offers the attempt by itself once the wait
/// ends; no further retry is needed. `None` otherwise.
pub(crate) async fn integration_recovery(
    state: &AppState,
    task: Uuid,
) -> Result<Option<Value>, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let latest = aq_machine_control::holds::latest_attempt(&mut conn, task)
        .await
        .map_err(|_| AppError::Internal)?;
    let Some(predecessor) = latest else {
        return Ok(None);
    };
    let held: Option<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT h.report_id,d.reason,(SELECT o.reason FROM task_limit_overrides o
           WHERE o.task_id=r.task_id AND o.attempt_id=r.attempt_id AND o.hold_code=$3
             AND o.recorded_at_ms>=d.decided_at_ms ORDER BY o.recorded_at_ms DESC LIMIT 1)
         FROM profiled_replacement_releases r
         JOIN execution_attempts a ON a.attempt_id=r.attempt_id AND a.task_id=r.task_id AND NOT a.holds_task
         JOIN profiled_result_heads h ON h.attempt_id=r.attempt_id
         JOIN delivery_decisions d ON d.result_id=h.report_id AND d.task_id=r.task_id AND d.decision='held'
         WHERE r.attempt_id=$1 AND r.task_id=$2",
    )
    .bind(predecessor)
    .bind(task)
    .bind(aq_machine_control::holds::SOURCE_CONFLICT_INTEGRATION)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    let Some((result, hold, verified)) = held else {
        return Ok(None);
    };
    let recorded = aq_delivery::git_grant::source_conflict(&mut *conn, task, result)
        .await
        .map_err(db)?;
    let conflict = match (recorded, verified) {
        (true, detail) => json!({"kind": "pull_request_conflict", "detail": detail}),
        (false, Some(detail)) => json!({"kind": "verified_by_retry", "detail": detail}),
        (false, None) => return Ok(None),
    };
    let now = (state.clock)().timestamp_millis();
    let wait = aq_swarm_settings::admission::task_wait(&mut conn, task, now)
        .await
        .map_err(db)?;
    let admitted = format!(
        "task.retry admitted one integration attempt for held result {result} from the retained task branch head of attempt {predecessor}. It has not started."
    );
    Ok(Some(match wait {
        Some(wait) => {
            let reason = wait.view();
            let detail = reason["message"].as_str().unwrap_or_default();
            json!({"code": INTEGRATION_ADMISSION_WAIT, "predecessor_attempt_id": predecessor,
                "result_id": result, "hold_reason": hold, "reason": reason,
                "source_conflict": conflict,
                "blocker_owner": "aq_scheduler", "wake_condition": "admission_capacity",
                "message": format!("{admitted} {detail} No further task.retry is needed.")})
        }
        None => {
            json!({"code": INTEGRATION_ADMISSION_PENDING, "predecessor_attempt_id": predecessor,
            "result_id": result, "hold_reason": hold, "reason": null,
            "source_conflict": conflict,
            "blocker_owner": "aq_scheduler", "wake_condition": "worker_poll",
            "message": format!("{admitted} AQ offers it on the next worker poll.")})
        }
    }))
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
    let ends_on = match &input.until {
        Some(until) => Some(until.stored(key.0, key.1).ok_or_else(|| {
            AppError::BadRequest(
                "until must name one merge, deploy or task the hold can wait for".into(),
            )
        })?),
        None => None,
    };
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
    if existing
        .as_ref()
        .is_some_and(|saved| saved["ends_on"] != json!(ends_on))
    {
        return Err(conflict("operation ID reused with changed hold"));
    }
    if let Some(saved) = existing {
        if saved["project_id"] == json!(task.project)
            && saved["task_id"] == json!(task.task)
            && saved["mode"] == input.mode.as_str()
            && saved["reason"] == input.reason
            && saved["release_condition"] == input.release_condition
            && saved["partial_result_id"] == json!(input.partial_result_id)
            && saved["owner"] == owner
        {
            return Ok(Json(saved));
        }
        return Err(conflict("operation ID reused with changed hold"));
    }
    let revision = task.revision(&mut tx).await.map_err(db)?;
    if let Some(partial) = input.partial_result_id
        && revision.result_id != Some(partial)
    {
        return Err(conflict("partial result is no longer the current result"));
    }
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
         (hold_id,project_id,task_id,mode,reason,release_condition,owner,activation,recorded_at_ms,partial_result_id,ends_on)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING to_jsonb(h)",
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
    .bind(input.partial_result_id)
    .bind(ends_on)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(result) = input.partial_result_id {
        use crate::routing::result_reviews::{PARTIAL, record};
        record(&mut tx, result, PARTIAL, input.operation_id, now)
            .await
            .map_err(db)?;
    }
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
            return Ok(Json(with_reclaim(&mut tx, saved).await?));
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
    // Task aaa2b304 (owner decision c871db7f, option A): the hold's retained
    // result, whose attempt task.retry released, is approved by giving the
    // task claim back to that attempt first, while no newer attempt exists.
    // A refusal below rolls the reclaim back with the rest of the release.
    if revision.result_id != Some(input.result_id)
        && let Some(retained) = task.retained(&mut tx).await.map_err(db)?
        && retained.result_id == input.result_id
    {
        reclaim(
            &mut tx,
            task,
            (input.operation_id, input.hold_id),
            &retained,
            &actor,
            now,
        )
        .await?;
        revision = task.revision(&mut tx).await.map_err(db)?;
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
    let saved = with_reclaim(&mut tx, saved).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(saved))
}

/// A release that reclaimed the retained result's task claim reports it as
/// `custody_reclaimed`, also on a replay of the same operation.
async fn with_reclaim(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    mut saved: Value,
) -> Result<Value, AppError> {
    let operation = saved["operation_id"]
        .as_str()
        .and_then(|id| id.parse::<Uuid>().ok())
        .ok_or(AppError::Internal)?;
    let reclaimed: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM delivery_admission_reclaims r WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(reclaimed) = reclaimed {
        saved["custody_reclaimed"] = reclaimed;
    }
    Ok(saved)
}

/// Give the task claim back to the released attempt of the retained result
/// that the release `operation` of `hold` approves, so that delivery treats it as current again. Only
/// the hold that names it can, before a newer attempt has started or been
/// offered, and not once the result was settled as not deliverable. The
/// result's branch, pull request and retained source were kept in custody.
async fn reclaim(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task: Task,
    (operation, hold): (Uuid, Uuid),
    retained: &aq_delivery::admission_holds::Retained,
    actor: &Value,
    now: i64,
) -> Result<(), AppError> {
    let (result, attempt) = (retained.result_id, retained.attempt_id);
    if retained.superseded {
        return Err(superseded_refusal(retained));
    }
    let named: Option<(bool, bool)> = sqlx::query_as(
        "SELECT COALESCE(h.activation->>'result_id'=$2::text,FALSE),
           EXISTS(SELECT 1 FROM delivery_admission_withdrawals w WHERE w.hold_id=h.hold_id)
         FROM delivery_admission_holds h WHERE h.hold_id=$1",
    )
    .bind(hold)
    .bind(result.to_string())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    match named {
        Some((true, false)) => {}
        Some((_, true)) => {
            return Err(AppError::DeliveryHoldRefused(
                RESULT_NOT_HELD,
                format!("hold {hold} was withdrawn; it cannot approve retained result {result}"),
            ));
        }
        _ => {
            return Err(AppError::DeliveryHoldRefused(
                RESULT_NOT_HELD,
                format!(
                    "hold {hold} did not hold retained result {result} of attempt {attempt}; only the hold that names it can approve it"
                ),
            ));
        }
    }
    let settled: Option<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM delivery_admission_settlements WHERE result_id=$1 LIMIT 1",
    )
    .bind(result)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(operation) = settled {
        return Err(AppError::DeliveryHoldRefused(
            RESULT_SETTLED,
            format!(
                "retained result {result} was settled as not deliverable under operation {operation}"
            ),
        ));
    }
    aq_profiled_state::replacement_sql::lock_release(&mut *tx, task.task, attempt)
        .await
        .map_err(db)?;
    let (holder, claim_revision): (Option<Uuid>, Option<i64>) = sqlx::query_as(
        "SELECT (SELECT b.attempt_id FROM execution_attempts b WHERE b.task_id=$1 AND b.holds_task),
           (SELECT record_revision FROM execution_attempts WHERE attempt_id=$2 AND NOT holds_task)",
    )
    .bind(task.task)
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(successor) = holder.or(retained.successor_attempt_id) {
        return Err(AppError::DeliveryHoldRefused(
            RESULT_SUCCESSOR_OFFERED,
            format!(
                "attempt {successor} holds the task now, so attempt {attempt} cannot take back its claim to deliver retained result {result}. Settle the result with task.delivery.settle, or wait until that offer ends"
            ),
        ));
    }
    let claim_revision =
        claim_revision.ok_or_else(|| conflict("retained result's attempt claim changed"))?;
    sqlx::query(
        "INSERT INTO delivery_admission_reclaims
         (operation_id,hold_id,result_id,attempt_id,claim_revision,actor,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(operation)
    .bind(hold)
    .bind(result)
    .bind(attempt)
    .bind(claim_revision)
    .bind(actor)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let reacquired = sqlx::query(
        "UPDATE execution_attempts SET holds_task=TRUE WHERE attempt_id=$1 AND NOT holds_task",
    )
    .bind(attempt)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if reacquired.rows_affected() != 1 {
        return Err(conflict("retained result's attempt claim changed"));
    }
    tracing::info!(task = %task.task, %attempt, %result, hold = %hold,
        "a delivery hold release reclaimed a retried attempt's task claim");
    Ok(())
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Withdraw {
    operation_id: Uuid,
    hold_id: Uuid,
    reason: String,
}

async fn withdraw(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<(Uuid, Uuid)>,
    Json(input): Json<Withdraw>,
) -> Result<Json<Value>, AppError> {
    validate(input.operation_id, &[(&input.reason, 2048)])?;
    let task = authorize(&state, key).await?;
    let mut tx = mutation(&state, task, input.operation_id).await?;
    let owner: Value = sqlx::query_scalar(
        "SELECT owner FROM delivery_admission_holds WHERE hold_id=$1 AND project_id=$2 AND task_id=$3",
    ).bind(input.hold_id).bind(task.project).bind(task.task)
     .fetch_optional(&mut *tx).await.map_err(db)?
     .ok_or_else(|| AppError::NotFound("delivery hold for this task".into()))?;
    let actor = actor(user.id);
    let global = aq_supervisor_control::read::acting_supervisor()
        .is_some_and(|supervisor| supervisor.project_id.is_none());
    if (owner["kind"] != actor["kind"] || owner["id"] != actor["id"]) && !global {
        return Err(AppError::Forbidden(
            "only the hold owner or global supervisor can withdraw it".into(),
        ));
    }
    let existing: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(w) FROM delivery_admission_withdrawals w WHERE operation_id=$1 OR hold_id=$2",
    ).bind(input.operation_id).bind(input.hold_id).fetch_optional(&mut *tx).await.map_err(db)?;
    if let Some(saved) = existing {
        if saved["operation_id"] == json!(input.operation_id)
            && saved["hold_id"] == json!(input.hold_id)
            && saved["reason"] == input.reason
            && saved["actor"] == actor
        {
            return Ok(Json(saved));
        }
        return Err(conflict(
            "hold already withdrawn or operation ID reused with changed withdrawal",
        ));
    }
    let now = (state.clock)().timestamp_millis().max(1);
    let saved: Value = sqlx::query_scalar(
        "INSERT INTO delivery_admission_withdrawals AS w
         (operation_id,hold_id,reason,actor,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5) RETURNING to_jsonb(w)",
    )
    .bind(input.operation_id)
    .bind(input.hold_id)
    .bind(input.reason)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    look_again(&mut tx, task, now).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(saved))
}

/// Delivery looks at the task's result again now that a hold is gone.
async fn look_again(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task: Task,
    now: i64,
) -> Result<(), AppError> {
    sqlx::query("UPDATE playbook_host_operations SET observed_at_ms=NULL WHERE subject_id=$1::uuid::text AND status='running' AND request->>'project'=$2")
        .bind(task.task).bind(task.project.to_string()).execute(&mut **tx).await.map_err(db)?;
    sqlx::query("UPDATE profiled_publication_waiters SET next_check_ms=$2 WHERE report_id IN
        (SELECT r.report_id FROM profiled_result_reports r JOIN execution_attempts a USING(attempt_id) WHERE a.task_id=$1)")
        .bind(task.task).bind(now).execute(&mut **tx).await.map_err(db)?;
    Ok(())
}

/// Active holds that wait for an event: `(hold, project, task, ends_on)`.
pub(crate) async fn waiting(pool: &sqlx::PgPool) -> sqlx::Result<Vec<(Uuid, Uuid, Uuid, Value)>> {
    sqlx::query_as(
        "SELECT h.hold_id,h.project_id,h.task_id,h.ends_on FROM delivery_admission_holds h
         WHERE h.ends_on IS NOT NULL AND NOT EXISTS
           (SELECT 1 FROM delivery_admission_withdrawals w WHERE w.hold_id=h.hold_id)
         ORDER BY h.recorded_at_ms,h.hold_id",
    )
    .fetch_all(pool)
    .await
}

/// Withdraws `hold` because the merge, deploy or task its `ends_on` names has happened
/// (`happened`, in words), as AQ. Whether this call withdrew it.
pub(crate) async fn ended(
    state: &AppState,
    hold: Uuid,
    task: Task,
    happened: &str,
) -> Result<bool, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    task.lock(&mut tx).await.map_err(db)?;
    let now = (state.clock)().timestamp_millis().max(1);
    let withdrawn = sqlx::query(
        "INSERT INTO delivery_admission_withdrawals(operation_id,hold_id,reason,actor,recorded_at_ms)
         VALUES($1,$2,$3,'{\"kind\":\"aq\"}',$4) ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::new_v5(&hold, b"aq.delivery-hold-ended"))
    .bind(hold)
    .bind(format!("AQ: the hold ended by itself: {happened}."))
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if withdrawn.rows_affected() == 0 {
        return Ok(false);
    }
    look_again(&mut tx, task, now).await?;
    tx.commit().await.map_err(db)?;
    Ok(true)
}
