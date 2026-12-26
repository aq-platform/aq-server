//! Source failures are retryable observations, not permanent admission holds.
use super::*;
use aq_role_settings::refusals::{OfferRefusal, SourceFailure};

/// Minimum interval between automatic observations. The one-second housekeeping
/// sweep visits eight persisted waits per tick.
const RECHECK_MS: i64 = 30_000;

/// `true` means this was a source hold, even when the new observation still fails.
/// The action journal supplies operation-id replay for an owner's forced retry.
pub(super) async fn refresh(
    state: &AppState,
    binding: &crate::project_bindings::domain::ProjectBinding,
    task: Uuid,
    force: bool,
) -> Result<bool> {
    if !crate::role_settings::tables(state) {
        return Ok(false);
    }
    let pool = &state.store.pool;
    let row: Option<(Value, i64)> = sqlx::query_as(
        "SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2",
    )
    .bind(task)
    .bind(binding.project_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::error::db)?;
    let Some((value, recorded)) = row else {
        return Ok(false);
    };
    let Ok(OfferRefusal::SourceObservation {
        reason: previous,
        claim_id,
        stage,
        git_operation_id,
        git_refusal,
        retained_source,
    }) = serde_json::from_value(value.clone())
    else {
        return Ok(false);
    };
    // Reading the configured ref cannot prove that the selected export is retained.
    if previous != SourceFailure::RetentionInspectionUnavailable
        && stage.as_deref() == Some("retained source inspection")
    {
        return Ok(true);
    }
    let now = (state.clock)().timestamp_millis();
    if !force && now.saturating_sub(recorded) < RECHECK_MS {
        return Ok(true);
    }
    if previous == SourceFailure::RetentionInspectionUnavailable {
        // A ref observation says nothing about this transfer. Probe only the
        // recorded handle, even if the orphan reaper has released its quota.
        // A failed probe keeps the original actionable hold and evidence.
        let Some(operation) = git_operation_id else {
            return Ok(true);
        };
        let original = aq_profiled_state::source_export::stored::OriginalRequest::load(
            pool,
            operation,
            binding.project_id,
        )
        .await
        .map_err(crate::error::db)?;
        let Some(request) = original.and_then(|r| r.into_request(operation, binding.project_id))
        else {
            return Ok(true);
        };
        let healthy = crate::source_retention::profiled_base::probe_retention(state, &request)
            .await
            .is_ok();
        // An explicit owner retry may request one full recheck even if an
        // orphan's transfer handle has since been collected. Ordinary assembly
        // still verifies source and retention; this is no launch authority.
        if healthy || force {
            sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
                .bind(task).bind(binding.project_id).bind(value).bind(recorded)
                .execute(pool).await.map_err(crate::error::db)?;
        } else {
            sqlx::query("UPDATE task_offer_refusals SET recorded_at_ms=$5 WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
                .bind(task).bind(binding.project_id).bind(value).bind(recorded).bind(now)
                .execute(pool).await.map_err(crate::error::db)?;
        }
        return Ok(true);
    }
    // Bounded I/O also bounds one sweep page when Git is unavailable. Never
    // reserve, release or reconcile exports from a readiness read.
    let observation = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        crate::profiled_execution::source::reobserve_readiness(state, binding),
    )
    .await;
    let failure = match observation {
        Ok(Ok(())) => None,
        Ok(Err(AppError::SourceObservation(reason))) => Some(reason),
        Ok(Err(AppError::Internal)) => Some(SourceFailure::SourceDatabase),
        Ok(Err(_)) => Some(SourceFailure::InvalidObservation),
        Err(_) => Some(SourceFailure::GitReadBusy),
    };
    // A concurrent settings edit invalidates this observation. Let the next
    // poll evaluate current settings without retaining a revision-change hold.
    let current = crate::project_bindings::current(state, binding.project_id).await?;
    let failure = if serde_json::to_value(&current.binding).map_err(|_| unavailable())?
        != serde_json::to_value(binding).map_err(|_| unavailable())?
    {
        Some(SourceFailure::BindingChanged)
    } else {
        failure
    };
    if let Some(reason) = failure.filter(|r| {
        !matches!(
            r,
            SourceFailure::BindingChanged | SourceFailure::PolicyChanged
        )
    }) {
        let same_reason = reason == previous;
        let next = serde_json::to_value(OfferRefusal::SourceObservation {
            reason,
            claim_id: claim_id.filter(|_| same_reason),
            stage: stage.filter(|_| same_reason),
            git_operation_id: git_operation_id.filter(|_| same_reason),
            git_refusal: git_refusal.filter(|_| same_reason),
            retained_source: retained_source.filter(|_| same_reason),
        })
        .map_err(|_| unavailable())?;
        sqlx::query("UPDATE task_offer_refusals SET refusal=$5,recorded_at_ms=$6 WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(binding.project_id).bind(value).bind(recorded)
            .bind(next).bind((state.clock)().timestamp_millis())
            .execute(pool).await.map_err(crate::error::db)?;
    } else {
        sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(binding.project_id).bind(value).bind(recorded)
            .execute(pool).await.map_err(crate::error::db)?;
    }
    Ok(true)
}
