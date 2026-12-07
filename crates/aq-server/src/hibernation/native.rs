//! Attach only to a successor that already passed native admission.
use super::*;
use aq_admission_sandbox::sandbox::RunnerOperation;
use aq_lifecycle_api::server::ContinuationRequest;

pub(super) async fn attach(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::admin_api::ApiJson(request): crate::admin_api::ApiJson<ContinuationRequest>,
) -> Reply<Packet> {
    let node = crate::delegated_permits::runtime::authenticate_runner(
        &state,
        &headers,
        RunnerOperation::FetchExecutionMaterial,
        Some(request.successor.attempt_id),
    )
    .await?;
    let mut tx = begin(&state).await?;
    let view =
        crate::lifecycle_artifacts::view(&state, &mut tx, &node, request.successor.attempt_id)
            .await?;
    crate::execution::authority::load_attempt_locked(
        &state,
        &mut tx,
        node.id(),
        request.successor.attempt_id,
        crate::execution::authority::Policy::GraphActive,
    )
    .await
    .map_err(|_| conflict("successor has no live native admission"))?;
    let native = crate::profiled_execution::native_offer::load_original_offer_locked(
        &mut tx,
        request.successor.attempt_id,
    )
    .await?;
    let digest = lc::canonical_digest(&native.offered.offer).map_err(|_| AppError::Internal)?;
    if native.offered.lifecycle_binding != request.successor || digest != request.fresh_offer_digest
    {
        return Err(conflict(
            "native successor binding or offer digest mismatch",
        ));
    }
    let row = lock_suspension(&mut tx, request.continuation_id)
        .await?
        .ok_or_else(|| AppError::NotFound("suspension not found".into()))?;
    // Only the native successor that received the predecessor's task claim
    // (bound in its publication transaction) gets the continuation identity.
    if row.handoff_attempt_id != Some(request.successor.attempt_id) {
        return Err(conflict(
            "continuation is not handed off to this native successor",
        ));
    }
    if let Some(parking) = &row.parking {
        for receipt in &parking.central_receipts {
            let retained: Option<Value> = sqlx::query_scalar("SELECT receipt FROM retained_artifacts WHERE receipt_id=$1 AND state='retained' AND NOT released AND retained_until_ms>$2")
                .bind(receipt.receipt_id).bind(ms(now(&state))).fetch_optional(&mut *tx).await.map_err(db)?;
            if retained.as_ref() != Some(&to_json(receipt)?) {
                return Err(conflict("continuation retention receipt unavailable"));
            }
        }
    }
    // The exact same native attachment replays even as the budget clock advances.
    if let Some(packet) = &row.continuation_packet {
        let attachment = row.attachment.as_ref().ok_or(AppError::Internal)?;
        if attachment.successor != request.successor
            || attachment.fresh_offer_digest != digest
            || Some(attachment.admission_id) != view.grant_id
        {
            return Err(conflict(
                "continuation already attached to another native admission",
            ));
        }
        return Ok(no_store(packet.clone()));
    }
    let remaining = crate::agent_access::wakes::continuation_budget(
        &mut tx,
        row.wait_id,
        &row.intent.binding,
        now(&state),
    )
    .await
    .map_err(wait_err)?;
    let packet = attach_locked(
        &state,
        &mut tx,
        row,
        AttachmentTarget {
            node: node.id(),
            attempt: request.successor.attempt_id,
            admission_id: view
                .grant_id
                .ok_or_else(|| conflict("native grant missing"))?,
            fresh_offer_digest: digest,
            remaining,
        },
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(no_store(packet))
}
