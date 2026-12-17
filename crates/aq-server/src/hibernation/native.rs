//! Discover and attach continuations for a successor with a live native grant.
use super::*;
use aq_admission_sandbox::sandbox::RunnerOperation;
use aq_lifecycle_api::server::{ContinuationIdentity, ContinuationLookup, ContinuationRequest};

async fn admitted(
    state: &AppState,
    headers: &HeaderMap,
    successor: &Binding,
    offer_digest: &Digest,
) -> Result<(Transaction<'static, Postgres>, Uuid, Uuid)> {
    let node = crate::delegated_permits::runtime::authenticate_runner(
        state,
        headers,
        RunnerOperation::FetchExecutionMaterial,
        Some(successor.attempt_id),
    )
    .await?;
    let mut tx = begin(state).await?;
    let view =
        crate::lifecycle_artifacts::view(state, &mut tx, &node, successor.attempt_id).await?;
    crate::execution::authority::load_attempt_locked(
        state,
        &mut tx,
        node.id(),
        successor.attempt_id,
        crate::execution::authority::Policy::GraphActive,
    )
    .await
    .map_err(|_| conflict("successor has no live native admission"))?;
    let native = crate::profiled_execution::native_offer::load_original_offer_locked(
        &mut tx,
        successor.attempt_id,
    )
    .await?;
    let digest = lc::canonical_digest(&native.offered.offer).map_err(|_| AppError::Internal)?;
    if &native.offered.lifecycle_binding != successor || &digest != offer_digest {
        return Err(conflict(
            "native successor binding or offer digest mismatch",
        ));
    }
    let grant = view
        .grant_id
        .ok_or_else(|| conflict("native grant missing"))?;
    Ok((tx, node.id(), grant))
}

pub(super) async fn lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::admin_api::ApiJson(request): crate::admin_api::ApiJson<ContinuationLookup>,
) -> Reply<ContinuationIdentity> {
    let (mut tx, _, _) = admitted(
        &state,
        &headers,
        &request.successor,
        &request.fresh_offer_digest,
    )
    .await?;
    // Publication writes the handoff in the same transaction as the offer.
    // Its immutable, unique successor key is available before any attachment.
    let continuation_id = sqlx::query_scalar(
        "SELECT continuation_id FROM hibernation_suspensions WHERE handoff_attempt_id=$1",
    )
    .bind(request.successor.attempt_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(no_store(ContinuationIdentity { continuation_id }))
}

pub(super) async fn attach(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::admin_api::ApiJson(request): crate::admin_api::ApiJson<ContinuationRequest>,
) -> Reply<Packet> {
    let (mut tx, node, grant) = admitted(
        &state,
        &headers,
        &request.successor,
        &request.fresh_offer_digest,
    )
    .await?;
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
            || attachment.fresh_offer_digest != request.fresh_offer_digest
            || attachment.admission_id != grant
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
            node,
            attempt: request.successor.attempt_id,
            admission_id: grant,
            fresh_offer_digest: request.fresh_offer_digest,
            remaining,
        },
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(no_store(packet))
}
