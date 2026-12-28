//! Task 353e5757: a supervisor's audited completion of a verified exact merge
//! held on `graph_version_conflict` after an operator edit of the task.
//!
//! Live 2026-12-21 (task f7c06f8f, attempt 2b87668a): the attempt was admitted
//! at task v3, the supervisor narrowed only the title and acceptance criteria
//! (v4), and PR #1017 merged the exact retained head. The completion CAS
//! expected v3 and Graph refused it, so the claim could only be abandoned.
//!
//! Here the supervisor's `attempt.settle_external` prepares one new Graph
//! completion at the current version when the gap is an operator edit: the
//! title, body, acceptance criteria, labels or other Graph metadata. The
//! dependencies, the content type, the AQ workspace scope and the effective
//! role must be exactly those admitted; otherwise the hold stays and the
//! refusal names the conflict. The new operation records the one it
//! supersedes, both versions, the merge and the operator's reason, and is
//! dispatched and confirmed through the ordinary receipt path, which releases
//! the claim.
use super::*;
use aq_admission::TaskRevision;
use aq_profiled_state::task_content;

/// The supervisor's request, frozen by its `operation_id`.
pub(crate) struct Recovery<'a> {
    pub operation_id: Uuid,
    pub reason: &'a str,
    pub actor_id: Uuid,
    pub owner_id: Uuid,
}

pub(crate) enum Outcome {
    /// The result is not held on a Graph version conflict.
    NotApplicable,
    /// Dispatched with no Graph answer yet; a replay sends the same payload.
    Pending,
    /// Refused; the hold remains. The detail names the conflict.
    Refused(String),
    /// Confirmed by a validated Graph receipt; the claim is released.
    Completed(Value),
}

fn refused(code: &str, detail: impl std::fmt::Display) -> Outcome {
    Outcome::Refused(format!("{VERSION_CONFLICT}: {code}: {detail}"))
}

/// What the locked read admits, frozen for the Graph read outside the locks.
struct Frozen {
    superseded: Uuid,
    original: Value,
    merge: Value,
    admitted_role: Option<String>,
    /// The project's role for a task that names none.
    default_role: String,
}

/// Recovers `report_id` at the task's current Graph version, or replays the
/// recovery `rec.operation_id` already prepared.
pub(crate) async fn reconcile(
    state: &AppState,
    report_id: Uuid,
    rec: &Recovery<'_>,
) -> Result<Outcome> {
    let mut tx = begin(state).await?;
    let r = results::load_locked(state, &mut tx, report_id).await?;
    lock_settlement(&mut tx, report_id).await.map_err(db)?;
    let Some(row) = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?
    else {
        return Ok(Outcome::NotApplicable);
    };
    let s = status(&row)?;
    let recovery = &s.evidence["version_recovery"];
    if !recovery.is_null() && recovery["operation_id"] == json!(rec.operation_id) {
        if recovery["reason"] != rec.reason || recovery["actor_id"] != json!(rec.actor_id) {
            return Err(AppError::ExternalSettlementRefused(
                "operation_id_conflict",
                "operation id conflict".into(),
            ));
        }
        return Box::pin(answer(state, tx, &row, &r)).await;
    }
    if s.disposition != AutoDisposition::Held || s.reason.as_deref() != Some(VERSION_CONFLICT) {
        return Ok(Outcome::NotApplicable);
    }
    let frozen = match admit_locked(state, &mut tx, &r, &s).await? {
        Ok(frozen) => frozen,
        Err(refusal) => return Ok(refusal),
    };
    tx.rollback().await.map_err(db)?;

    // Graph and the binding are read outside all locks.
    let rt = state.agent_access.as_deref().ok_or_else(unavailable)?;
    let read = rt.scheduling_context_latest(&r.spec.task, state);
    let current = match tokio::time::timeout(std::time::Duration::from_secs(3), read).await {
        Ok(Ok(current)) => current,
        _ => return Err(unavailable()),
    };
    let pinned = &r.spec.task;
    if let Err(code) = task_content::operator_edit(pinned, &frozen.original, &current) {
        return Ok(refused(
            code,
            format_args!(
                "task v{} changed substantively since the admitted v{}; the hold remains",
                current.revision.version, pinned.version
            ),
        ));
    }
    let role = aq_role_settings::tasks::effective_role(
        &current.context["node"]["metadata"],
        &frozen.default_role,
    );
    // A launch whose manifest names no `role:` profile (older admissions)
    // keeps only a task that still names no role of its own.
    let same_role = match frozen.admitted_role.as_deref() {
        Some(admitted) => admitted == role.id,
        None => !role.from_task,
    };
    let role = role.id;
    if !same_role {
        return Ok(refused(
            "role_changed",
            format_args!(
                "the task's role is {role}, the attempt was admitted as {}; the hold remains",
                frozen.admitted_role.as_deref().unwrap_or("unknown")
            ),
        ));
    }

    let mut tx = begin(state).await?;
    let r = results::load_locked(state, &mut tx, report_id).await?;
    lock_settlement(&mut tx, report_id).await.map_err(db)?;
    let row = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?
        .ok_or_else(conflict)?;
    let s = status(&row)?;
    if s.disposition != AutoDisposition::Held
        || s.reason.as_deref() != Some(VERSION_CONFLICT)
        || s.operation_id != Some(frozen.superseded)
    {
        return Err(conflict());
    }
    match admit_locked(state, &mut tx, &r, &s).await? {
        Ok(again)
            if again.merge == frozen.merge
                && again.original == frozen.original
                && again.default_role == frozen.default_role
                && again.admitted_role == frozen.admitted_role => {}
        Ok(_) => return Err(conflict()),
        Err(refusal) => return Ok(refusal),
    }
    let row = prepare_current(state, &mut tx, &r, &row, &current.revision, &frozen, rec).await?;
    Box::pin(answer(state, tx, &row, &r)).await
}

/// The fences of a playbook completion and the recovery's own preconditions,
/// under the result, settlement and attempt locks.
async fn admit_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    s: &AutoSettlement,
) -> Result<std::result::Result<Frozen, Outcome>> {
    let view = locked_identity(state, tx, r).await?;
    let hot = lock_hot_state(tx, r.report.binding.attempt_id)
        .await
        .map_err(db)?;
    if !r.is_current_report_head
        || r.launch_failed
        || !view.holds_task
        || !view.stopped
        || !hot.stop.known_stopped()
        || view.revoked
        || view.cancellation_id.is_some()
    {
        return Ok(Err(refused(
            "attempt_not_settleable",
            "the attempt no longer holds the task with its current, stopped result",
        )));
    }
    if r.outcome.review == aq_admission::outcome::ReviewRequirement::HumanOwner {
        return Ok(Err(refused(
            "human_review_required",
            "the result requires owner review",
        )));
    }
    let superseded = s.operation_id.ok_or_else(conflict)?;
    let (task, report) = (r.spec.task.task_id, r.report.report_id);
    let merge = deliverable::merged_locked(tx, r).await?;
    let head = deliverable::source_locked(tx, r).await?;
    let Some(merge) = merge.filter(|m| head.is_some() && m["expected_head_sha"] == json!(head))
    else {
        return Ok(Err(refused(
            "exact_merge_required",
            "no verified merge of the exact retained head is recorded",
        )));
    };
    let verified = aq_playbook_domain::delivery_decisions::verified_merge(tx, task, report)
        .await
        .map_err(|_| unavailable())?;
    if verified.is_none() {
        return Ok(Err(refused(
            "exact_merge_required",
            "the recorded merge is not the verified merge of the retained result",
        )));
    }
    if !aq_playbook_domain::delivery_decisions::merge_holds_allow(tx, task, report)
        .await
        .map_err(|_| unavailable())?
    {
        return Ok(Err(refused(
            "owner_gate_pending",
            "an owner, scope or question hold still gates the task",
        )));
    }
    if let Some(cause) = deliverable::refusal(state, tx, r, false).await? {
        return Ok(Err(refused("not_deliverable", cause.as_str())));
    }
    let attempt = r.report.binding.attempt_id;
    let project = r.spec.lifecycle.project_id;
    if let Some(changed) =
        crate::task_workspace_resume::still_current(tx, project, task, attempt, true, true).await?
    {
        return Ok(Err(refused(
            "workspace_changed",
            format_args!("the task's workspace needs changed since admission ({changed})"),
        )));
    }
    let Some(original) = rebase::retained_context(tx, r).await else {
        return Ok(Err(refused(
            "retained_task_context_missing",
            "the attempt's admitted task projection cannot be read",
        )));
    };
    let admitted_role: Option<String> = sqlx::query_scalar(
        "SELECT launch_manifest#>>'{agent_profile,id}' FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    let admitted_role = admitted_role.and_then(|id| id.strip_prefix("role:").map(str::to_owned));
    let default_role: Option<String> = sqlx::query_scalar(
        "SELECT binding->>'default_role' FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(project)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    let default_role = default_role.unwrap_or_else(|| aq_project_policy::DEFAULT_ROLE.to_owned());
    Ok(Ok(Frozen {
        superseded,
        original,
        merge,
        admitted_role,
        default_role,
    }))
}

/// Replaces the refused completion with one at `current`, never dispatched.
async fn prepare_current(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    row: &sqlx::postgres::PgRow,
    current: &TaskRevision,
    frozen: &Frozen,
    rec: &Recovery<'_>,
) -> Result<sqlx::postgres::PgRow> {
    let pinned = &r.spec.task;
    let op = Uuid::new_v4();
    let time = now(state)?;
    let reason = format!(
        "Supervisor settled verified merge {} of retained result {} at task v{} (admitted v{}): {}",
        frozen.merge["merge_sha"].as_str().unwrap_or_default(),
        r.report.report_id,
        current.version,
        pinned.version,
        rec.reason
    );
    let reason: String = reason.chars().take(1024).collect();
    let payload = bytes(&json!({
        "idempotency_key": format!("aq-auto-settlement-v1:{op}"),
        "reason": reason,
        "operations": [{"op":"update_node","id":current.task_id,
            "expected_version":current.version,"patch":{"task_state":"completed"}}],
    }))?;
    if payload.len() > 8192 {
        return Err(unavailable());
    }
    let mut evidence: Value = row.get("evidence");
    evidence["expected_task"] = json!(current);
    evidence["version_recovery"] = json!({
        "operation_id": rec.operation_id,
        "reason": rec.reason,
        "actor_id": rec.actor_id,
        "owner_id": rec.owner_id,
        "superseded_operation_id": frozen.superseded,
        "admitted_role": frozen.admitted_role,
        "superseded_dispatch_count": row.get::<i32, _>("dispatch_count"),
        "admitted_task": pinned,
        "completed_task": current,
        "merge_sha": frozen.merge["merge_sha"],
        "merge_operation_id": frozen.merge["operation_id"],
        "pull_request": frozen.merge["pull_request"],
        "expected_head_sha": frozen.merge["expected_head_sha"],
        "recorded_at_ms": time,
    });
    sqlx::query(
        "UPDATE profiled_auto_settlements SET disposition='prepared',reason=NULL,evidence=$2,
           operation_id=$3,expected_version=$4,expected_content_revision=$5,payload_bytes=$6,
           dispatch_count=0,next_graph_check_at_ms=NULL,updated_at_ms=$7
         WHERE report_id=$1 AND disposition='held' AND reason=$8 AND operation_id=$9 RETURNING *",
    )
    .bind(r.report.report_id)
    .bind(evidence)
    .bind(op)
    .bind(i64::try_from(current.version).map_err(|_| conflict())?)
    .bind(i64::try_from(current.content_revision).map_err(|_| conflict())?)
    .bind(&payload)
    .bind(time)
    .bind(VERSION_CONFLICT)
    .bind(frozen.superseded)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .ok_or_else(conflict)
}

/// Dispatches or replays the recovery's completion and answers its state.
async fn answer(
    state: &AppState,
    tx: Transaction<'_, Postgres>,
    row: &sqlx::postgres::PgRow,
    r: &results::RecordedResult,
) -> Result<Outcome> {
    let s = match status(row)?.disposition {
        AutoDisposition::Prepared | AutoDisposition::Possible => {
            dispatch(state, tx, row, r).await?
        }
        _ => {
            let s = status(row)?;
            tx.commit().await.map_err(db)?;
            s
        }
    };
    let recovery = s.evidence["version_recovery"].clone();
    Ok(match (s.disposition, s.reason.as_deref()) {
        (AutoDisposition::Confirmed, _) => Outcome::Completed(recovery),
        (AutoDisposition::Prepared | AutoDisposition::Possible, _) => Outcome::Pending,
        (AutoDisposition::Held, Some(VERSION_CONFLICT)) => refused(
            "task_moved_again",
            "Graph refused the current version too; the task changed again",
        ),
        (_, reason) => Outcome::Refused(format!(
            "verified merge recovery held: {}",
            reason.unwrap_or("unknown")
        )),
    })
}
