//! The shared completion owner checks the accepted correction's basis before
//! first dispatch. In-flight Graph work retains its frozen CAS and receipt.
use super::*;
use crate::profiled_execution::managed_review;
use aq_admission::TaskRevision;
use aq_delivery::main_sync::{self, Scope};

pub(in super::super) async fn receipt(
    tx: &mut PgConnection,
    report: Uuid,
) -> Result<Option<Value>> {
    aq_delivery::reviewed_revision::receipt(tx, report)
        .await
        .map_err(|_| unavailable())
}

pub(super) async fn check_basis(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    receipt: &Value,
) -> Result<()> {
    let basis = &receipt["basis"];
    let overlap = basis["integration"]["kind"] == "fast_forward_overlap";
    if overlap {
        reviewed_overlap_owner_gates(tx, r).await?;
    } else {
        reviewed_revision_owner_gates(tx, r).await?;
    }
    if managed_review::is_managed(receipt) {
        return check_managed_basis(state, tx, r, receipt).await;
    }
    let branch = basis["target"]["default_branch"]
        .as_str()
        .ok_or_else(conflict)?;
    let project = r.spec.lifecycle.project_id;
    let current = crate::project_bindings::current_locked(tx, project).await?;
    let binding = &current.binding;
    let generation = aq_delivery::git_grant::current_binding_generation(
        &mut **tx,
        r.spec.source.repository_id,
        r.spec.source.repository_binding_generation,
    )
    .await
    .map_err(db)?;
    if !binding.enabled
        || binding.repository_id != r.spec.source.repository_id
        || binding.repository_binding_generation != generation
        || binding.graph_workspace_id != r.spec.task.workspace_id
    {
        return Err(AppError::Conflict(
            "the project's delivery target differs from the retained repository".into(),
        ));
    }
    let target = aq_delivery::commands::onboarded_target(
        &mut **tx,
        project,
        aq_delivery::commands::GitTarget {
            repository_id: binding.repository_id,
            binding_generation: binding.repository_binding_generation,
        },
    )
    .await
    .map_err(db)?;
    if target.is_none_or(|t| t.default_branch != branch)
        || (overlap
            && binding.publication.as_ref().is_none_or(|p| {
                p.mode != aq_delivery::PublicationMode::FastForward
                    || p.target != format!("refs/heads/{branch}")
            }))
    {
        return Err(AppError::Conflict(
            "the project's delivery policy or target changed".into(),
        ));
    }
    let scope = Scope::new(
        project,
        r.spec.source.repository_id,
        generation,
        &format!("refs/heads/{branch}"),
    );
    if overlap {
        main_sync::lock_scope(tx, &scope)
            .await
            .map_err(|_| unavailable())?;
    }
    let main = main_sync::latest(&mut **tx, &scope)
        .await
        .map_err(|_| unavailable())?;
    if !main.is_some_and(|sync| {
        basis["integration"]["main_head"] == sync.head
            && (!overlap || basis["main_retention_handle"] == json!(sync.retention_handle))
    }) {
        return Err(AppError::Conflict(
            "the reviewed delivery basis changed before settlement".into(),
        ));
    }
    Ok(())
}

async fn check_managed_basis(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    receipt: &Value,
) -> Result<()> {
    let basis = &receipt["basis"];
    let id = managed_review::receipt_identity(tx, r, receipt).await?;
    aq_delivery::retained_publication::lock_publication(tx, id.report_id)
        .await
        .map_err(db)?;
    managed_review::unsettled_source(tx, &id).await?;
    if crate::task_workspace_delivery::has_scope(
        state,
        tx,
        id.attempt_id,
        id.project_id,
        id.task_id,
    )
    .await?
    {
        return Err(managed_review::refused(
            crate::task_workspace_delivery::TARGET_ACCEPTANCE_REQUIRED,
        ));
    }
    let project = crate::project_bindings::current_locked(tx, id.project_id).await?;
    let scope = managed_review::scope(tx, &id, &project.binding, r.spec.task.workspace_id).await?;
    main_sync::lock_scope(tx, &scope)
        .await
        .map_err(|_| unavailable())?;
    let main = main_sync::latest(&mut **tx, &scope)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(conflict)?;
    let base = aq_machine_control::lineage_base(tx, id.task_id, &r.spec.source.resolved_object.hex)
        .await?;
    if basis["target"]["default_branch"] != scope.reference["refs/heads/".len()..]
        || basis["integration"]["source_base"].as_str() != base.as_deref()
        || basis["integration"]["main_head"] != main.head
        || basis["main_retention_handle"] != json!(main.retention_handle)
        || basis["integration"]["host_ci_receipt"]
            != json!(managed_review::checks(state, &id, &main).await?)
    {
        return Err(managed_review::refused(
            "the reviewed delivery basis changed before settlement",
        ));
    }
    Ok(())
}

pub(crate) async fn observe_reviewed_overlap_task(
    state: &AppState,
    r: &results::RecordedResult,
) -> Result<TaskRevision> {
    let runtime = state.agent_access.as_deref().ok_or_else(unavailable)?;
    let pinned = &r.spec.task;
    let current = runtime
        .scheduling_context_latest(pinned, state)
        .await
        .map_err(|_| unavailable())?;
    if current.revision == *pinned {
        return Ok(current.revision);
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let original = rebase::retained_context(&mut tx, r).await;
    tx.rollback().await.map_err(db)?;
    original
        .and_then(|original| aq_profiled_state::task_content::rebased(pinned, &original, &current))
        .ok_or_else(|| {
            AppError::Conflict(
                "the task's pinned acceptance basis changed; decide from acceptance evidence at the current task version with result.delivery.independent.show (it re-pins with a recorded repin_reason)".into(),
            )
        })
}

pub(crate) async fn reviewed_overlap_owner_gates(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<()> {
    reviewed_revision_owner_gates(tx, r).await?;
    let attempt = r.report.binding.attempt_id;
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1)
           OR EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$2)
           OR EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                     WHERE s.report_id=$3 AND d.state='pending')
           OR EXISTS(SELECT 1 FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
                     WHERE i.predecessor=$1 AND i.released_at IS NULL
                       AND d.disposition IN ('pending','unknown'))",
    )
    .bind(attempt)
    .bind(r.spec.task.task_id)
    .bind(r.report.report_id)
    .fetch_one(&mut **tx)
    .await.map_err(db)?;
    if blocked
        || crate::hibernation::suspended_hold(tx, attempt)
            .await?
            .is_some()
        || aq_profiled_state::result_reads::owner_settled(tx, attempt)
            .await
            .map_err(db)?
    {
        return Err(AppError::Conflict(
            "an explicit owner decision or another settlement path is required".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn reviewed_revision_owner_gates(
    tx: &mut sqlx::PgConnection,
    r: &results::RecordedResult,
) -> Result<()> {
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM question_decisions WHERE attempt_id=$1 AND state='pending')
             OR EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                       WHERE s.report_id=$2 AND d.state='pending')",
    )
    .bind(r.report.binding.attempt_id)
    .bind(r.report.report_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if pending
        || crate::task_workspace_resume::checkpoint_required(tx, r.report.binding.attempt_id)
            .await?
        || r.outcome.review == aq_admission::outcome::ReviewRequirement::HumanOwner
    {
        return Err(AppError::Conflict(
            "an explicit owner decision is required".into(),
        ));
    }
    if r.launch_failed {
        return Err(AppError::Conflict(
            "the original attempt stopped before its agent's first turn".into(),
        ));
    }
    Ok(())
}
