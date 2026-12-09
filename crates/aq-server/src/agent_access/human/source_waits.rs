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
    operation: Option<Uuid>,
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
    if !matches!(
        serde_json::from_value::<OfferRefusal>(value.clone()),
        Ok(OfferRefusal::SourceObservation { .. })
    ) {
        return Ok(false);
    }
    let now = (state.clock)().timestamp_millis();
    if operation.is_none() && now.saturating_sub(recorded) < RECHECK_MS {
        return Ok(true);
    }
    // Bounded I/O also bounds one sweep page when Git is unavailable. Never
    // reserve, release or reconcile exports from a readiness read.
    let observation = tokio::time::timeout(
        std::time::Duration::from_secs(3),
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
    // Do not clear a failure for a different binding or a concurrent offer.
    let current = crate::project_bindings::current(state, binding.project_id).await?;
    let failure = if serde_json::to_value(&current.binding).map_err(|_| unavailable())?
        != serde_json::to_value(binding).map_err(|_| unavailable())?
    {
        Some(SourceFailure::BindingChanged)
    } else {
        failure
    };
    let mut tx = pool.begin().await.map_err(crate::error::db)?;
    // Save an explicit retry's receipt with the observation change. If the
    // process stops before actions::finish, replay must not check source again
    // or turn a successful refresh into task_has_no_attempt.
    use crate::dashboard_api::actions;
    let receipt = if let Some(operation) = operation {
        let original: sqlx::types::Json<actions::Operation> = sqlx::query_scalar(
            "SELECT response FROM dashboard_operations WHERE operation_id=$1 FOR UPDATE",
        )
        .bind(operation)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        if !original.disposition.unresolved() {
            return Ok(true);
        }
        let outcome = actions::Outcome::confirmed(
            vec![],
            vec![actions::existing::entity("task", task, None)],
        );
        Some(
            original
                .with_outcome(
                    outcome,
                    (state.clock)().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    aq_machine_control::holds::valid_code,
                )
                .ok_or(AppError::Internal)?,
        )
    } else {
        None
    };
    if let Some(reason) = failure {
        let next = serde_json::to_value(OfferRefusal::SourceObservation { reason })
            .map_err(|_| unavailable())?;
        sqlx::query("UPDATE task_offer_refusals SET refusal=$5,recorded_at_ms=$6 WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(binding.project_id).bind(value).bind(recorded)
            .bind(next).bind((state.clock)().timestamp_millis())
            .execute(&mut *tx).await.map_err(crate::error::db)?;
    } else {
        sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
            .bind(task).bind(binding.project_id).bind(value).bind(recorded)
            .execute(&mut *tx).await.map_err(crate::error::db)?;
    }
    if let Some(receipt) = receipt {
        sqlx::query("UPDATE dashboard_operations SET response=$2,disposition='confirmed',updated_at=GREATEST(updated_at,$3) WHERE operation_id=$1")
            .bind(receipt.operation_id).bind(json!(receipt)).bind((state.clock)())
            .execute(&mut *tx).await.map_err(crate::error::db)?;
    }
    tx.commit().await.map_err(crate::error::db)?;
    Ok(true)
}
